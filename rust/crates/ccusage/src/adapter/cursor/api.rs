use std::{
    path::Path,
    sync::Arc,
    time::Duration,
};

use jiff::tz::TimeZone as JiffTimeZone;
use serde_json::Value;

use crate::{
    LoadedEntry, PricingMap, Result, TimestampMs, TokenUsageRaw, UsageEntry, UsageMessage,
    calculate_cost_for_usage, cli::{CostMode, SharedArgs}, debug_log, format_date_tz,
    missing_pricing_model_for_usage,
};

use super::parser::normalize_cursor_model_name;

const USAGE_EVENTS_URL: &str = "https://cursor.com/api/dashboard/get-filtered-usage-events";
const ACCESS_TOKEN_KEY: &str = "cursorAuth/accessToken";
const PAGE_SIZE: u64 = 100;
const MAX_PAGES: u64 = 100;
const FETCH_TIMEOUT_SECONDS: u64 = 30;
const FETCH_MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(super) struct CursorSessionAuth {
    pub session_token: String,
}

pub(super) fn read_auth_from_state_db(
    db_path: &Path,
    shared: &SharedArgs,
) -> Option<CursorSessionAuth> {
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
        Ok(sqlite::State::Row) => read_token_value(&statement, 0)?,
        _ => return None,
    };
    build_session_auth(&token, shared)
}

pub(super) fn load_entries_from_api(
    auth: &CursorSessionAuth,
    tz: Option<&JiffTimeZone>,
    shared: &SharedArgs,
    pricing: &PricingMap,
) -> Result<Vec<LoadedEntry>> {
    let events = fetch_usage_events(auth, shared)?;
    let mut entries = Vec::with_capacity(events.len());
    for event in events {
        if let Some(entry) = usage_event_to_loaded_entry(event, tz, shared.mode, pricing) {
            entries.push(entry);
        }
    }
    entries.sort_by_key(|entry| entry.timestamp);
    Ok(entries)
}

fn build_session_auth(token: &str, shared: &SharedArgs) -> Option<CursorSessionAuth> {
    let token = token.trim();
    if token.len() < 20 {
        return None;
    }
    let user_id = jwt_subject_user_id(token)?;
    let session_token = format!("{user_id}%3A%3A{token}");
    debug_log(
        shared,
        format!("Loaded Cursor session auth for user {user_id}"),
    );
    Some(CursorSessionAuth { session_token })
}

fn jwt_subject_user_id(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let decoded = decode_base64_url(payload)?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    let subject = value.get("sub")?.as_str()?;
    subject
        .split('|')
        .nth(1)
        .map(str::to_string)
        .or_else(|| Some(subject.to_string()))
}

fn decode_base64_url(input: &str) -> Option<Vec<u8>> {
    let mut normalized = input.replace('-', "+").replace('_', "/");
    let pad = (4 - normalized.len() % 4) % 4;
    normalized.extend(std::iter::repeat_n('=', pad));
    let mut output = Vec::with_capacity(normalized.len() * 3 / 4);
    let mut buffer = 0_u32;
    let mut bits = 0_u32;
    for byte in normalized.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(output)
}

fn read_token_value(statement: &sqlite::Statement<'_>, index: usize) -> Option<String> {
    if let Ok(value) = statement.read::<String, _>(index) {
        return Some(value);
    }
    statement
        .read::<Vec<u8>, _>(index)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

fn fetch_usage_events(auth: &CursorSessionAuth, shared: &SharedArgs) -> Result<Vec<Value>> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(FETCH_TIMEOUT_SECONDS)))
        .build()
        .new_agent();
    let mut events = Vec::new();
    let mut page = 1_u64;
    loop {
        if page > MAX_PAGES {
            debug_log(
                shared,
                format!("Stopped Cursor usage fetch after {MAX_PAGES} pages"),
            );
            break;
        }
        let body = serde_json::json!({
            "page": page,
            "pageSize": PAGE_SIZE,
            "startDate": "0",
        });
        let body = serde_json::to_string(&body)
            .map_err(|error| crate::cli_error(error.to_string()))?;
        let response = agent
            .post(USAGE_EVENTS_URL)
            .header("Cookie", format!("WorkosCursorSessionToken={}", auth.session_token))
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
            .limit(FETCH_MAX_BYTES)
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
        if page_len < PAGE_SIZE as usize {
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

fn usage_event_to_loaded_entry(
    event: Value,
    tz: Option<&JiffTimeZone>,
    mode: CostMode,
    pricing: &PricingMap,
) -> Option<LoadedEntry> {
    let timestamp_raw = event.get("timestamp")?;
    let timestamp_ms = parse_event_timestamp(timestamp_raw)?;
    let model = event
        .get("model")
        .and_then(Value::as_str)
        .map(normalize_cursor_model_name)
        .unwrap_or_else(|| "cursor-auto".to_string());
    let token_usage = event.get("tokenUsage");
    let input_tokens = token_usage
        .and_then(|usage| usage.get("inputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = token_usage
        .and_then(|usage| usage.get("outputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_tokens = token_usage
        .and_then(|usage| usage.get("cacheReadTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cost_usd = token_usage
        .and_then(|usage| usage.get("totalCents"))
        .and_then(Value::as_f64)
        .map(|cents| cents / 100.0)
        .or_else(|| {
            event
                .get("chargedCents")
                .and_then(Value::as_f64)
                .map(|cents| cents / 100.0)
        });
    let total_tokens = input_tokens + output_tokens + cache_read_tokens;
    if total_tokens == 0 && cost_usd.unwrap_or(0.0) <= 0.0 {
        return None;
    }
    let session_id = format!("cursor-api:{}", timestamp_ms.as_millis());
    let request_id = session_id.clone();
    let usage = TokenUsageRaw {
        input_tokens,
        output_tokens,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: cache_read_tokens,
        speed: None,
        cache_creation: None,
    };
    let timestamp_text = crate::format_rfc3339_millis(timestamp_ms);
    let data = UsageEntry {
        session_id: Some(session_id.clone()),
        timestamp: timestamp_text,
        version: None,
        message: UsageMessage {
            usage,
            model: Some(model.clone()),
            id: Some(request_id.clone()),
        },
        cost_usd,
        request_id: Some(request_id),
        is_api_error_message: None,
        is_sidechain: None,
    };
    let cost = calculate_cost_for_usage(
        Some(&model),
        usage,
        cost_usd,
        mode,
        cost_usd.is_none().then_some(pricing),
    );
    let missing_pricing_model = missing_pricing_model_for_usage(
        Some(&model),
        usage,
        cost_usd,
        mode,
        cost_usd.is_none().then_some(pricing),
    );
    Some(LoadedEntry {
        date: format_date_tz(timestamp_ms, tz),
        timestamp: timestamp_ms,
        project: Arc::from("cursor"),
        session_id: Arc::from(session_id.as_str()),
        project_path: Arc::from("Cursor"),
        cost,
        extra_total_tokens: 0,
        credits: None,
        message_count: None,
        model: Some(model),
        data,
        usage_limit_reset_time: None,
        missing_pricing_model,
    })
}

fn parse_event_timestamp(value: &Value) -> Option<TimestampMs> {
    if let Some(text) = value.as_str() {
        return text
            .parse::<i64>()
            .ok()
            .map(TimestampMs::from_millis);
    }
    value
        .as_i64()
        .or_else(|| value.as_u64().map(|value| value as i64))
        .map(TimestampMs::from_millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_jwt() -> String {
        let header = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";
        let payload = "eyJzdWIiOiJnaXRodWJ8dXNlcl8wMUpYRktFM1BTOFk4RlYyRkZFWTc2NzZCRyJ9";
        format!("{header}.{payload}.signature")
    }

    #[test]
    fn extracts_user_id_from_cursor_access_token() {
        let auth = build_session_auth(&sample_jwt(), &SharedArgs::default()).expect("auth");
        assert!(auth.session_token.contains("user_01JXFKE3PS8Y8FV2FFEY7676BG"));
        assert!(auth.session_token.contains("%3A%3A"));
    }

    #[test]
    fn parses_usage_event_with_tokens_and_cost() {
        let event = serde_json::json!({
            "timestamp": "1750000100000",
            "model": "composer-2.5-fast",
            "tokenUsage": {
                "inputTokens": 100,
                "outputTokens": 25,
                "cacheReadTokens": 50,
                "totalCents": 12.5
            }
        });
        let entry = usage_event_to_loaded_entry(
            event,
            Some(&jiff::tz::TimeZone::UTC),
            CostMode::Auto,
            &PricingMap::load_embedded(),
        )
        .expect("entry");

        assert_eq!(entry.data.message.usage.input_tokens, 100);
        assert_eq!(entry.data.message.usage.output_tokens, 25);
        assert_eq!(entry.data.message.usage.cache_read_input_tokens, 50);
        assert_eq!(entry.data.cost_usd, Some(0.125));
        assert_eq!(entry.model.as_deref(), Some("composer-2.5"));
    }

    #[test]
    fn skips_usage_events_without_tokens_or_cost() {
        let event = serde_json::json!({
            "timestamp": "1750000100000",
            "model": "composer-2.5-fast",
            "tokenUsage": { "inputTokens": 0, "outputTokens": 0 }
        });
        assert!(usage_event_to_loaded_entry(
            event,
            None,
            CostMode::Auto,
            &PricingMap::load_embedded(),
        )
        .is_none());
    }

    #[test]
    fn parses_fixture_usage_events_response() {
        let payload: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/cursor/usage-events-response.json"
        ))
        .expect("fixture");
        let events = payload
            .get("usageEventsDisplay")
            .and_then(Value::as_array)
            .expect("events");
        assert!(!events.is_empty());
        let parsed = events
            .iter()
            .cloned()
            .filter_map(|event| {
                usage_event_to_loaded_entry(
                    event,
                    Some(&jiff::tz::TimeZone::UTC),
                    CostMode::Auto,
                    &PricingMap::load_embedded(),
                )
            })
            .count();
        assert!(parsed > 0);
    }

    #[test]
    fn reads_access_token_from_item_table() {
        use ccusage_test_support::fs_fixture;

        let fixture = fs_fixture!({});
        let db_path = fixture.path("state.vscdb");
        let db = sqlite::open(&db_path).unwrap();
        db.execute("CREATE TABLE ItemTable (key TEXT UNIQUE, value TEXT);")
            .unwrap();
        let mut statement = db
            .prepare("INSERT INTO ItemTable (key, value) VALUES (?1, ?2)")
            .unwrap();
        statement.bind((1, ACCESS_TOKEN_KEY)).unwrap();
        let jwt = sample_jwt();
        statement.bind((2, jwt.as_str())).unwrap();
        statement.next().unwrap();

        let auth = read_auth_from_state_db(&db_path, &SharedArgs::default()).expect("auth");
        assert!(auth.session_token.contains("user_01JXFKE3PS8Y8FV2FFEY7676BG"));
    }
}
