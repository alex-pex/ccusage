use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use jiff::tz::TimeZone as JiffTimeZone;

use crate::{LoadedEntry, PricingMap, Result, cli::SharedArgs, debug_log, parse_tz};

use super::{
    api::{load_entries_from_api, read_auth_from_state_db},
    parser::{
        ConversationModelLookup, CursorBubble, ComposerSession, bubble_to_loaded_entry,
        decode_project_folder_name, parse_bubble, parse_composer_session,
        resolve_project_path, session_cost_to_loaded_entry,
    },
    paths::{ai_tracking_db_paths, cursor_data_dirs, state_vscdb_paths},
};

pub(crate) fn load_entries(shared: &SharedArgs, pricing: &PricingMap) -> Result<Vec<LoadedEntry>> {
    crate::progress::track_usage_load(crate::progress::UsageLoadAgent::Cursor, shared.json, || {
        load_entries_inner(shared, pricing)
    })
}

fn load_entries_inner(shared: &SharedArgs, pricing: &PricingMap) -> Result<Vec<LoadedEntry>> {
    let tz = parse_tz(shared.timezone.as_deref());
    let data_dirs = cursor_data_dirs()?;
    let lookup = load_conversation_lookup(&ai_tracking_db_paths(&data_dirs), shared);
    let transcript_paths = discover_transcript_project_paths(&data_dirs);
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for db_path in state_vscdb_paths()? {
        entries.extend(load_entries_from_db(
            &db_path,
            &transcript_paths,
            &lookup,
            tz.as_ref(),
            shared,
            pricing,
            &mut seen,
        )?);
    }
    if entries.is_empty() && !shared.offline {
        entries = load_api_fallback_entries(tz.as_ref(), shared, pricing)?;
    }
    entries.sort_by_key(|entry| entry.timestamp);
    Ok(entries)
}

fn load_api_fallback_entries(
    tz: Option<&JiffTimeZone>,
    shared: &SharedArgs,
    pricing: &PricingMap,
) -> Result<Vec<LoadedEntry>> {
    for db_path in state_vscdb_paths()? {
        let Some(auth) = read_auth_from_state_db(&db_path, shared) else {
            continue;
        };
        let api_entries = load_entries_from_api(&auth, tz, shared, pricing)?;
        if !api_entries.is_empty() {
            debug_log(
                shared,
                format!(
                    "Loaded {} Cursor usage entries from dashboard API fallback",
                    api_entries.len()
                ),
            );
            return Ok(api_entries);
        }
    }
    Ok(Vec::new())
}

fn load_entries_from_db(
    db_path: &Path,
    transcript_paths: &HashMap<String, String>,
    lookup: &ConversationModelLookup,
    tz: Option<&JiffTimeZone>,
    shared: &SharedArgs,
    pricing: &PricingMap,
    seen: &mut HashSet<String>,
) -> Result<Vec<LoadedEntry>> {
    let Ok(connection) =
        sqlite::Connection::open_with_flags(db_path, sqlite::OpenFlags::new().with_read_only())
    else {
        debug_log(
            shared,
            format!("Failed to open Cursor database: {}", db_path.display()),
        );
        return Ok(Vec::new());
    };

    let sessions = load_agent_sessions(&connection, shared);
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    let session_ids: HashSet<_> = sessions.keys().cloned().collect();
    let bubbles = load_bubbles(&connection, &session_ids, shared);
    let mut entries = Vec::new();
    let mut composers_with_bubbles = HashSet::new();

    for bubble in dedupe_bubbles(bubbles) {
        let Some(session) = sessions.get(&bubble.composer_id) else {
            continue;
        };
        composers_with_bubbles.insert(session.composer_id.clone());
        let project_path = resolve_project_path(session, transcript_paths, lookup);
        let entry = bubble_to_loaded_entry(
            bubble,
            session,
            lookup,
            tz,
            shared.mode,
            pricing,
            &project_path,
        );
        let dedup_key = entry
            .data
            .request_id
            .clone()
            .or_else(|| entry.data.message.id.clone())
            .unwrap_or_else(|| entry.session_id.to_string());
        if seen.insert(dedup_key) {
            entries.push(entry);
        }
    }

    for session in sessions.values() {
        if composers_with_bubbles.contains(&session.composer_id) {
            continue;
        }
        let project_path = resolve_project_path(session, transcript_paths, lookup);
        let Some(entry) = session_cost_to_loaded_entry(
            session,
            lookup,
            tz,
            shared.mode,
            &project_path,
        ) else {
            continue;
        };
        let dedup_key = format!("{}:usage", session.composer_id);
        if seen.insert(dedup_key) {
            entries.push(entry);
        }
    }

    Ok(entries)
}

fn read_kv_bytes(statement: &sqlite::Statement<'_>, index: usize) -> Option<Vec<u8>> {
    if let Ok(value) = statement.read::<Vec<u8>, _>(index) {
        return Some(value);
    }
    statement
        .read::<String, _>(index)
        .ok()
        .map(|value| value.into_bytes())
}

fn load_agent_sessions(
    connection: &sqlite::Connection,
    shared: &SharedArgs,
) -> HashMap<String, ComposerSession> {
    let Ok(mut statement) = connection.prepare(
        "SELECT key, value FROM cursorDiskKV WHERE key LIKE 'composerData:%'",
    ) else {
        debug_log(shared, "Failed to read Cursor composer sessions");
        return HashMap::new();
    };
    let mut sessions = HashMap::new();
    loop {
        match statement.next() {
            Ok(sqlite::State::Row) => {
                let Some(key_bytes) = read_kv_bytes(&statement, 0) else {
                    continue;
                };
                let Some(value) = read_kv_bytes(&statement, 1) else {
                    continue;
                };
                let key = String::from_utf8_lossy(&key_bytes);
                if let Some(session) = parse_composer_session(&key, &value) {
                    sessions.insert(session.composer_id.clone(), session);
                }
            }
            Ok(sqlite::State::Done) => break,
            Err(_) => {
                debug_log(shared, "Failed to query Cursor composer sessions");
                break;
            }
        }
    }
    sessions
}

fn load_bubbles(
    connection: &sqlite::Connection,
    session_ids: &HashSet<String>,
    shared: &SharedArgs,
) -> Vec<CursorBubble> {
    let Ok(mut statement) =
        connection.prepare("SELECT key, value FROM cursorDiskKV WHERE key LIKE 'bubbleId:%'")
    else {
        debug_log(shared, "Failed to read Cursor bubbles");
        return Vec::new();
    };
    let mut bubbles = Vec::new();
    loop {
        match statement.next() {
            Ok(sqlite::State::Row) => {
                let Some(key_bytes) = read_kv_bytes(&statement, 0) else {
                    continue;
                };
                let Some(value) = read_kv_bytes(&statement, 1) else {
                    continue;
                };
                let key = String::from_utf8_lossy(&key_bytes);
                let Some(composer_id) = key
                    .strip_prefix("bubbleId:")
                    .and_then(|rest| rest.split(':').next())
                else {
                    continue;
                };
                if !session_ids.contains(composer_id) {
                    continue;
                }
                if let Some(bubble) = parse_bubble(&key, &value) {
                    bubbles.push(bubble);
                }
            }
            Ok(sqlite::State::Done) => break,
            Err(_) => {
                debug_log(shared, "Failed to query Cursor bubbles");
                break;
            }
        }
    }
    bubbles
}

fn dedupe_bubbles(bubbles: Vec<CursorBubble>) -> Vec<CursorBubble> {
    let mut best_by_key = HashMap::<String, CursorBubble>::new();
    for bubble in bubbles {
        let key = bubble
            .request_id
            .clone()
            .unwrap_or_else(|| format!("{}:{}", bubble.composer_id, bubble.bubble_id));
        let total = bubble.input_tokens + bubble.output_tokens;
        best_by_key
            .entry(key)
            .and_modify(|existing| {
                let existing_total = existing.input_tokens + existing.output_tokens;
                if total > existing_total {
                    *existing = bubble.clone();
                }
            })
            .or_insert(bubble);
    }
    best_by_key.into_values().collect()
}

fn discover_transcript_project_paths(data_dirs: &[PathBuf]) -> HashMap<String, String> {
    let mut paths = HashMap::new();
    for dir in data_dirs {
        let projects_dir = dir.join("projects");
        let Ok(entries) = std::fs::read_dir(&projects_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let project_dir = entry.path();
            let Some(folder_name) = project_dir.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let project_path = decode_project_folder_name(folder_name)
                .unwrap_or_else(|| folder_name.to_string());
            let transcripts_dir = project_dir.join("agent-transcripts");
            let Ok(transcript_entries) = std::fs::read_dir(&transcripts_dir) else {
                continue;
            };
            for transcript_entry in transcript_entries.flatten() {
                let composer_id = transcript_entry.file_name();
                let composer_id = composer_id.to_string_lossy().to_string();
                paths.insert(composer_id, project_path.clone());
            }
        }
    }
    paths
}

fn load_conversation_lookup(db_paths: &[PathBuf], shared: &SharedArgs) -> ConversationModelLookup {
    let mut lookup = ConversationModelLookup::default();
    for db_path in db_paths {
        load_conversation_lookup_from_db(db_path, &mut lookup, shared);
    }
    lookup
}

fn load_conversation_lookup_from_db(
    db_path: &Path,
    lookup: &mut ConversationModelLookup,
    shared: &SharedArgs,
) {
    let Ok(connection) =
        sqlite::Connection::open_with_flags(db_path, sqlite::OpenFlags::new().with_read_only())
    else {
        debug_log(
            shared,
            format!(
                "Failed to open Cursor ai-tracking database: {}",
                db_path.display()
            ),
        );
        return;
    };
    let Ok(mut statement) = connection.prepare(
        "SELECT conversationId, model, fileName FROM ai_code_hashes WHERE conversationId IS NOT NULL",
    ) else {
        return;
    };
    loop {
        match statement.next() {
            Ok(sqlite::State::Row) => {
                let Ok(conversation_id) = statement.read::<String, _>(0) else {
                    continue;
                };
                if let Ok(model) = statement.read::<String, _>(1) {
                    let model = super::parser::normalize_cursor_model_name(&model);
                    lookup.models.entry(conversation_id.clone()).or_insert(model);
                }
                if let Ok(file_name) = statement.read::<String, _>(2) {
                    lookup
                        .paths
                        .entry(conversation_id)
                        .or_insert(file_name);
                }
            }
            Ok(sqlite::State::Done) => break,
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use ccusage_test_support::fs_fixture;

    fn create_cursor_db(path: &Path) {
        let db = sqlite::open(path).unwrap();
        db.execute(
            "CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB);",
        )
        .unwrap();
    }

    fn insert_kv(db_path: &Path, key: &str, value: &str) {
        let db = sqlite::open(db_path).unwrap();
        let mut statement = db
            .prepare("INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)")
            .unwrap();
        statement.bind((1, key)).unwrap();
        statement.bind((2, value.as_bytes())).unwrap();
        statement.next().unwrap();
    }

    #[test]
    fn loads_agent_bubbles_from_cursor_state_db() {
        let fixture = fs_fixture!({});
        let db_path = fixture.path("state.vscdb");
        create_cursor_db(&db_path);
        insert_kv(
            &db_path,
            "composerData:session-1",
            r#"{
                "composerId": "session-1",
                "unifiedMode": "agent",
                "createdAt": 1750000000000,
                "modelConfig": { "modelName": "composer-2.5" }
            }"#,
        );
        insert_kv(
            &db_path,
            "bubbleId:session-1:bubble-1",
            r#"{
                "type": 2,
                "createdAt": 1750000100000,
                "tokenCount": { "inputTokens": 100, "outputTokens": 25 },
                "modelInfo": { "modelName": "composer-2.5" },
                "requestId": "req-1"
            }"#,
        );

        let pricing = PricingMap::load_embedded();
        let shared = SharedArgs::default();
        let mut seen = HashSet::new();
        let entries = load_entries_from_db(
            &db_path,
            &HashMap::new(),
            &ConversationModelLookup::default(),
            Some(&jiff::tz::TimeZone::UTC),
            &shared,
            &pricing,
            &mut seen,
        )
        .unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].session_id.as_ref(), "session-1");
        assert_eq!(entries[0].data.message.usage.input_tokens, 100);
        assert_eq!(entries[0].data.message.usage.output_tokens, 25);
    }

    #[test]
    fn falls_back_to_session_cost_when_bubbles_have_no_tokens() {
        let fixture = fs_fixture!({});
        let db_path = fixture.path("state.vscdb");
        create_cursor_db(&db_path);
        insert_kv(
            &db_path,
            "composerData:session-2",
            r#"{
                "composerId": "session-2",
                "unifiedMode": "agent",
                "createdAt": 1750000000000,
                "modelConfig": { "modelName": "composer-2.5" },
                "usageData": { "default": { "costInCents": 50.0 } }
            }"#,
        );

        let shared = SharedArgs::default();
        let mut seen = HashSet::new();
        let entries = load_entries_from_db(
            &db_path,
            &HashMap::new(),
            &ConversationModelLookup::default(),
            Some(&jiff::tz::TimeZone::UTC),
            &shared,
            &PricingMap::load_embedded(),
            &mut seen,
        )
        .unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].cost, 0.5);
        assert_eq!(entries[0].data.cost_usd, Some(0.5));
    }

    #[test]
    #[ignore = "requires local Cursor state.vscdb"]
    fn smoke_loads_local_cursor_state_db_when_present() {
        let pricing = PricingMap::load_embedded();
        let shared = SharedArgs::default();
        let entries = load_entries(&shared, &pricing).unwrap();
        eprintln!("loaded {} cursor entries from local data", entries.len());
    }
}
