use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use jiff::tz::TimeZone as JiffTimeZone;
use serde_json::Value;

use crate::{LoadedEntry, PricingMap, Result, cli::SharedArgs, debug_log, parse_tz};

use super::{
    parser::{
        ConversationModelLookup, CursorBubble, ComposerSession, bubble_to_loaded_entry,
        decode_project_folder_name, parse_bubble, parse_composer_session, parse_usage_event,
        resolve_project_path, session_cost_to_loaded_entry, session_token_from_access_token,
        usage_event_to_loaded_entry,
    },
    paths::{ai_tracking_db_paths, cursor_data_dirs, state_vscdb_paths},
};

const ACCESS_TOKEN_KEY: &str = "cursorAuth/accessToken";
const USAGE_EVENTS_URL: &str = "https://cursor.com/api/dashboard/get-filtered-usage-events";
const USAGE_PAGE_SIZE: u64 = 100;
const USAGE_MAX_PAGES: u64 = 100;
const USAGE_FETCH_TIMEOUT_SECONDS: u64 = 30;
const USAGE_FETCH_MAX_BYTES: u64 = 16 * 1024 * 1024;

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
        entries.extend(load_dashboard_entries(tz.as_ref(), shared, pricing)?);
    }
    entries.sort_by_key(|entry| entry.timestamp);
    Ok(entries)
}

fn load_dashboard_entries(
    tz: Option<&JiffTimeZone>,
    shared: &SharedArgs,
    pricing: &PricingMap,
) -> Result<Vec<LoadedEntry>> {
    for db_path in state_vscdb_paths()? {
        let Some(session_token) = read_session_token(&db_path) else {
            continue;
        };
        let events = fetch_dashboard_usage_events(&session_token, shared)?;
        let entries = events
            .iter()
            .filter_map(|event| parse_usage_event(event))
            .map(|event| usage_event_to_loaded_entry(event, tz, shared.mode, pricing))
            .collect::<Vec<_>>();
        if !entries.is_empty() {
            debug_log(
                shared,
                format!(
                    "Loaded {} Cursor usage entries from dashboard API fallback",
                    entries.len()
                ),
            );
            return Ok(entries);
        }
    }
    Ok(Vec::new())
}

fn read_session_token(db_path: &Path) -> Option<String> {
    let connection = sqlite::Connection::open_with_flags(
        db_path,
        sqlite::OpenFlags::new().with_read_only(),
    )
    .ok()?;
    let mut statement = connection
        .prepare("SELECT value FROM ItemTable WHERE key = ?1")
        .ok()?;
    statement.bind((1, ACCESS_TOKEN_KEY)).ok()?;
    let token = match statement.next() {
        Ok(sqlite::State::Row) => read_sqlite_text(&statement, 0)?,
        _ => return None,
    };
    session_token_from_access_token(&token)
}

fn fetch_dashboard_usage_events(
    session_token: &str,
    shared: &SharedArgs,
) -> Result<Vec<Value>> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(USAGE_FETCH_TIMEOUT_SECONDS)))
        .build()
        .new_agent();
    let mut events = Vec::new();
    let mut page = 1_u64;
    loop {
        if page > USAGE_MAX_PAGES {
            debug_log(
                shared,
                format!("Stopped Cursor usage fetch after {USAGE_MAX_PAGES} pages"),
            );
            break;
        }
        let body = serde_json::to_string(&serde_json::json!({
            "page": page,
            "pageSize": USAGE_PAGE_SIZE,
            "startDate": "0",
        }))
        .map_err(|error| crate::cli_error(error.to_string()))?;
        let response = agent
            .post(USAGE_EVENTS_URL)
            .header("Cookie", format!("WorkosCursorSessionToken={session_token}"))
            .header("Origin", "https://cursor.com")
            .header("Content-Type", "application/json")
            .send(body.as_bytes());
        let mut response = match response {
            Ok(response) => response,
            Err(error) => {
                debug_log(
                    shared,
                    format!("Cursor usage API request failed on page {page}: {error}"),
                );
                break;
            }
        };
        if response.status().as_u16() != 200 {
            debug_log(
                shared,
                format!(
                    "Cursor usage API returned HTTP {} on page {page}",
                    response.status().as_u16()
                ),
            );
            break;
        }
        let payload_text = response
            .body_mut()
            .with_config()
            .limit(USAGE_FETCH_MAX_BYTES)
            .read_to_string()
            .map_err(|error| crate::cli_error(error.to_string()))?;
        let payload: Value = serde_json::from_str(&payload_text)
            .map_err(|error| crate::cli_error(error.to_string()))?;
        let page_events = payload
            .get("usageEventsDisplay")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if page_events.is_empty() {
            break;
        }
        let page_len = page_events.len();
        events.extend(page_events);
        let total = payload
            .get("totalUsageEventsCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if total > 0 && events.len() as u64 >= total {
            break;
        }
        if page_len < USAGE_PAGE_SIZE as usize {
            break;
        }
        page += 1;
    }
    debug_log(
        shared,
        format!("Fetched {} Cursor usage events from dashboard API", events.len()),
    );
    Ok(events)
}

fn read_sqlite_text(statement: &sqlite::Statement<'_>, index: usize) -> Option<String> {
    if let Ok(value) = statement.read::<String, _>(index) {
        return Some(value);
    }
    statement
        .read::<Vec<u8>, _>(index)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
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

    #[test]
    fn reads_session_token_from_item_table() {
        let fixture = fs_fixture!({});
        let db_path = fixture.path("state.vscdb");
        let db = sqlite::open(&db_path).unwrap();
        db.execute("CREATE TABLE ItemTable (key TEXT UNIQUE, value TEXT);")
            .unwrap();
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJnaXRodWJ8dXNlcl8wMUpYRktFM1BTOFk4RlYyRkZFWTc2NzZCRyJ9.signature";
        let mut statement = db
            .prepare("INSERT INTO ItemTable (key, value) VALUES (?1, ?2)")
            .unwrap();
        statement.bind((1, ACCESS_TOKEN_KEY)).unwrap();
        statement.bind((2, jwt)).unwrap();
        statement.next().unwrap();

        let token = read_session_token(&db_path).expect("token");
        assert!(token.contains("user_01JXFKE3PS8Y8FV2FFEY7676BG"));
    }
}
