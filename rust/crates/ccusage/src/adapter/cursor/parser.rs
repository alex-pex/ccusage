use std::{collections::HashMap, sync::Arc};

use jiff::tz::TimeZone as JiffTimeZone;
use serde_json::Value;

use crate::{
    LoadedEntry, PricingMap, TimestampMs, TokenUsageRaw, UsageEntry, UsageMessage,
    calculate_cost_for_usage, cli::CostMode, format_date_tz, missing_pricing_model_for_usage,
};

#[derive(Debug, Clone)]
pub(super) struct ComposerSession {
    pub composer_id: String,
    pub model: Option<String>,
    pub workspace_path: Option<String>,
    pub created_at: TimestampMs,
    pub usage_cost_usd: Option<f64>,
}

#[derive(Debug, Clone)]
pub(super) struct CursorBubble {
    pub composer_id: String,
    pub bubble_id: String,
    pub request_id: Option<String>,
    pub model: Option<String>,
    pub timestamp: TimestampMs,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ConversationModelLookup {
    pub models: HashMap<String, String>,
    pub paths: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub(super) struct CursorUsageEvent {
    pub timestamp: TimestampMs,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: Option<f64>,
    pub event_id: String,
}

pub(super) fn decode_cursor_json(value: &[u8]) -> Option<Value> {
    if value.is_empty() {
        return None;
    }
    if let Ok(text) = std::str::from_utf8(value) {
        return serde_json::from_str(text).ok();
    }
    String::from_utf8(value.to_vec())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

pub(super) fn parse_composer_session(key: &str, value: &[u8]) -> Option<ComposerSession> {
    let composer_id = key.strip_prefix("composerData:")?.to_string();
    let value = decode_cursor_json(value)?;
    let unified_mode = value.get("unifiedMode").and_then(Value::as_str);
    if unified_mode != Some("agent") {
        return None;
    }
    let model = value
        .get("modelConfig")
        .and_then(|config| config.get("modelName"))
        .and_then(Value::as_str)
        .map(normalize_cursor_model_name);
    let created_at = parse_cursor_timestamp(value.get("createdAt").or_else(|| {
        value
            .get("lastUpdatedAt")
            .or_else(|| value.get("conversationCheckpointLastUpdatedAt"))
    }))?;
    let usage_cost_usd = value
        .get("usageData")
        .and_then(|usage| usage.get("default"))
        .and_then(|default| default.get("costInCents"))
        .and_then(Value::as_f64)
        .map(|cents| cents / 100.0);
    let workspace_path = workspace_path_from_composer(&value);
    Some(ComposerSession {
        composer_id,
        model,
        workspace_path,
        created_at,
        usage_cost_usd,
    })
}

pub(super) fn parse_bubble(key: &str, value: &[u8]) -> Option<CursorBubble> {
    let rest = key.strip_prefix("bubbleId:")?;
    let (composer_id, bubble_id) = rest.split_once(':')?;
    let value = decode_cursor_json(value)?;
    let bubble_type = value.get("type").and_then(Value::as_i64).unwrap_or(0);
    if bubble_type == 1 {
        return None;
    }
    let token_count = value.get("tokenCount")?;
    let input_tokens = token_count
        .get("inputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = token_count
        .get("outputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if input_tokens == 0 && output_tokens == 0 {
        return None;
    }
    let model = value
        .get("modelInfo")
        .and_then(|info| info.get("modelName"))
        .and_then(Value::as_str)
        .map(normalize_cursor_model_name);
    let timestamp = parse_cursor_timestamp(
        value
            .get("createdAt")
            .or_else(|| value.get("timestamp")),
    )?;
    let request_id = value
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    Some(CursorBubble {
        composer_id: composer_id.to_string(),
        bubble_id: bubble_id.to_string(),
        request_id,
        model,
        timestamp,
        input_tokens,
        output_tokens,
    })
}

pub(super) fn bubble_to_loaded_entry(
    bubble: CursorBubble,
    session: &ComposerSession,
    lookup: &ConversationModelLookup,
    tz: Option<&JiffTimeZone>,
    mode: CostMode,
    pricing: &PricingMap,
    project_path: &str,
) -> LoadedEntry {
    let model = resolve_model(&bubble, session, lookup);
    build_cursor_loaded_entry(
        &session.composer_id,
        project_path,
        bubble.timestamp,
        model,
        TokenUsageRaw {
            input_tokens: bubble.input_tokens,
            output_tokens: bubble.output_tokens,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            speed: None,
            cache_creation: None,
        },
        None,
        Some(bubble.bubble_id),
        bubble.request_id,
        tz,
        mode,
        Some(pricing),
    )
}

pub(super) fn session_cost_to_loaded_entry(
    session: &ComposerSession,
    lookup: &ConversationModelLookup,
    tz: Option<&JiffTimeZone>,
    mode: CostMode,
    project_path: &str,
) -> Option<LoadedEntry> {
    let cost_usd = session.usage_cost_usd?;
    if cost_usd <= 0.0 {
        return None;
    }
    let model = session
        .model
        .clone()
        .or_else(|| lookup.models.get(&session.composer_id).cloned())
        .unwrap_or_else(|| "cursor-auto".to_string());
    Some(build_cursor_loaded_entry(
        &session.composer_id,
        project_path,
        session.created_at,
        model,
        TokenUsageRaw::default(),
        Some(cost_usd),
        Some(format!("{}:usage", session.composer_id)),
        None,
        tz,
        mode,
        None,
    ))
}

pub(super) fn parse_usage_event(value: &Value) -> Option<CursorUsageEvent> {
    let timestamp = parse_cursor_timestamp(value.get("timestamp"))?;
    let model = value
        .get("model")
        .and_then(Value::as_str)
        .map(normalize_cursor_model_name)
        .unwrap_or_else(|| "cursor-auto".to_string());
    let token_usage = value.get("tokenUsage");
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
            value
                .get("chargedCents")
                .and_then(Value::as_f64)
                .map(|cents| cents / 100.0)
        });
    let total_tokens = input_tokens + output_tokens + cache_read_tokens;
    if total_tokens == 0 && cost_usd.unwrap_or(0.0) <= 0.0 {
        return None;
    }
    Some(CursorUsageEvent {
        timestamp,
        model,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cost_usd,
        event_id: format!("cursor-api:{}", timestamp.as_millis()),
    })
}

pub(super) fn usage_event_to_loaded_entry(
    event: CursorUsageEvent,
    tz: Option<&JiffTimeZone>,
    mode: CostMode,
    pricing: &PricingMap,
) -> LoadedEntry {
    let event_id = event.event_id;
    build_cursor_loaded_entry(
        &event_id,
        "Cursor",
        event.timestamp,
        event.model,
        TokenUsageRaw {
            input_tokens: event.input_tokens,
            output_tokens: event.output_tokens,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: event.cache_read_tokens,
            speed: None,
            cache_creation: None,
        },
        event.cost_usd,
        Some(event_id.clone()),
        Some(event_id.clone()),
        tz,
        mode,
        event.cost_usd.is_none().then_some(pricing),
    )
}

pub(super) fn session_token_from_access_token(token: &str) -> Option<String> {
    let token = token.trim();
    if token.len() < 20 {
        return None;
    }
    let user_id = jwt_subject_user_id(token)?;
    Some(format!("{user_id}%3A%3A{token}"))
}

pub(super) fn resolve_project_path(
    session: &ComposerSession,
    transcript_paths: &HashMap<String, String>,
    lookup: &ConversationModelLookup,
) -> String {
    if let Some(path) = session.workspace_path.as_deref().filter(|path| !path.is_empty()) {
        return path.to_string();
    }
    if let Some(path) = transcript_paths.get(&session.composer_id) {
        return path.clone();
    }
    if let Some(path) = lookup.paths.get(&session.composer_id) {
        return path.clone();
    }
    "Cursor".to_string()
}

pub(super) fn normalize_cursor_model_name(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return "cursor-auto".to_string();
    }
    match trimmed {
        "composer-2.5" | "composer-2.5-fast" => "composer-2.5".to_string(),
        "cursor-small" => "cursor-small".to_string(),
        other => other.to_string(),
    }
}

pub(super) fn decode_project_folder_name(name: &str) -> Option<String> {
    let rest = name.strip_prefix("Users-")?;
    let mut parts = rest.split('-');
    let user = parts.next()?;
    let path_parts: Vec<_> = parts.collect();
    if path_parts.is_empty() {
        return None;
    }
    Some(format!("/Users/{user}/{}", path_parts.join("/")))
}

fn resolve_model(
    bubble: &CursorBubble,
    session: &ComposerSession,
    lookup: &ConversationModelLookup,
) -> String {
    bubble
        .model
        .clone()
        .or_else(|| session.model.clone())
        .or_else(|| lookup.models.get(&session.composer_id).cloned())
        .unwrap_or_else(|| "cursor-auto".to_string())
}

fn workspace_path_from_composer(value: &Value) -> Option<String> {
    if let Some(uri) = value
        .get("allAttachedFileCodeChunksUris")
        .and_then(Value::as_array)
        .and_then(|uris| uris.first())
        .and_then(Value::as_str)
    {
        return file_uri_to_path(uri);
    }
    value
        .get("codeBlockData")
        .and_then(Value::as_object)
        .and_then(|blocks| blocks.keys().next())
        .and_then(|path| file_uri_to_path(path))
}

fn file_uri_to_path(raw: &str) -> Option<String> {
    raw.strip_prefix("file://")
        .map(str::to_string)
        .or_else(|| Some(raw.to_string()))
}

fn parse_cursor_timestamp(value: Option<&Value>) -> Option<TimestampMs> {
    let value = value?;
    if let Some(text) = value.as_str() {
        return text
            .parse::<i64>()
            .ok()
            .map(TimestampMs::from_millis)
            .or_else(|| crate::parse_ts_timestamp(text));
    }
    value
        .as_i64()
        .or_else(|| value.as_u64().map(|value| value as i64))
        .map(TimestampMs::from_millis)
}

fn build_cursor_loaded_entry(
    session_id: &str,
    project_path: &str,
    timestamp: TimestampMs,
    model: String,
    usage: TokenUsageRaw,
    cost_usd: Option<f64>,
    message_id: Option<String>,
    request_id: Option<String>,
    tz: Option<&JiffTimeZone>,
    mode: CostMode,
    pricing: Option<&PricingMap>,
) -> LoadedEntry {
    let timestamp_text = crate::format_rfc3339_millis(timestamp);
    let data = UsageEntry {
        session_id: Some(session_id.to_string()),
        timestamp: timestamp_text,
        version: None,
        message: UsageMessage {
            usage,
            model: Some(model.clone()),
            id: message_id,
        },
        cost_usd,
        request_id,
        is_api_error_message: None,
        is_sidechain: None,
    };
    let cost = calculate_cost_for_usage(Some(&model), usage, cost_usd, mode, pricing);
    let missing_pricing_model = if cost_usd.is_some() {
        None
    } else {
        missing_pricing_model_for_usage(Some(&model), usage, cost_usd, mode, pricing)
    };
    LoadedEntry {
        date: format_date_tz(timestamp, tz),
        timestamp,
        project: Arc::from("cursor"),
        session_id: Arc::from(session_id),
        project_path: Arc::from(project_path),
        cost,
        extra_total_tokens: 0,
        credits: None,
        message_count: None,
        model: Some(model),
        data,
        usage_limit_reset_time: None,
        missing_pricing_model,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agent_composer_session_with_usage_cost() {
        let json = r#"{
            "composerId": "abc-123",
            "unifiedMode": "agent",
            "createdAt": 1750000000000,
            "modelConfig": { "modelName": "composer-2.5" },
            "usageData": { "default": { "costInCents": 12.5 } }
        }"#;
        let session =
            parse_composer_session("composerData:abc-123", json.as_bytes()).expect("session");

        assert_eq!(session.composer_id, "abc-123");
        assert_eq!(session.model.as_deref(), Some("composer-2.5"));
        assert_eq!(session.usage_cost_usd, Some(0.125));
    }

    #[test]
    fn ignores_non_agent_composer_sessions() {
        let json = r#"{ "unifiedMode": "chat", "createdAt": 1750000000000 }"#;
        assert!(parse_composer_session("composerData:abc", json.as_bytes()).is_none());
    }

    #[test]
    fn parses_bubble_with_iso_timestamp_and_tokens() {
        let json = r#"{
            "type": 2,
            "createdAt": "2026-05-20T19:57:53.380Z",
            "tokenCount": { "inputTokens": 412, "outputTokens": 188 },
            "modelInfo": { "modelName": "composer-2.5" },
            "requestId": "req-1"
        }"#;
        let bubble = parse_bubble(
            "bubbleId:composer-1:bubble-1",
            json.as_bytes(),
        )
        .expect("bubble");

        assert_eq!(bubble.input_tokens, 412);
        assert_eq!(bubble.output_tokens, 188);
        assert_eq!(bubble.request_id.as_deref(), Some("req-1"));
    }

    #[test]
    fn skips_zero_token_bubbles_and_user_bubbles() {
        let user = r#"{ "type": 1, "createdAt": 1, "tokenCount": { "inputTokens": 10, "outputTokens": 0 } }"#;
        let zero = r#"{ "type": 2, "createdAt": 1, "tokenCount": { "inputTokens": 0, "outputTokens": 0 } }"#;
        assert!(parse_bubble("bubbleId:c:b1", user.as_bytes()).is_none());
        assert!(parse_bubble("bubbleId:c:b2", zero.as_bytes()).is_none());
    }

    #[test]
    fn decodes_utf8_blob_json_values() {
        let json = br#"{"type":2,"createdAt":1000,"tokenCount":{"inputTokens":3,"outputTokens":4}}"#;
        let bubble = parse_bubble("bubbleId:c:b", json).expect("blob bubble");
        assert_eq!(bubble.input_tokens, 3);
    }

    #[test]
    fn normalizes_default_model_names_to_cursor_auto() {
        assert_eq!(normalize_cursor_model_name("default"), "cursor-auto");
        assert_eq!(normalize_cursor_model_name("composer-2.5"), "composer-2.5");
    }

    #[test]
    fn parses_fixture_bubble_with_tokens() {
        let json = include_str!("../../../tests/fixtures/cursor/bubble-with-tokens.json");
        let bubble = parse_bubble("bubbleId:composer-1:bubble-1", json.as_bytes()).expect("bubble");
        assert_eq!(bubble.input_tokens, 412);
        assert_eq!(bubble.output_tokens, 188);
    }

    #[test]
    fn parses_fixture_composer_agent_session() {
        let json = include_str!("../../../tests/fixtures/cursor/composer-agent-session.json");
        let session =
            parse_composer_session("composerData:session-1", json.as_bytes()).expect("session");
        assert_eq!(session.composer_id, "session-1");
        assert_eq!(session.usage_cost_usd, Some(0.5));
    }

    #[test]
    fn decodes_cursor_project_folder_names() {
        assert_eq!(
            decode_project_folder_name("Users-alexandre-Sources-ccusage"),
            Some("/Users/alexandre/Sources/ccusage".to_string())
        );
    }

    fn sample_access_token() -> String {
        let header = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";
        let payload = "eyJzdWIiOiJnaXRodWJ8dXNlcl8wMUpYRktFM1BTOFk4RlYyRkZFWTc2NzZCRyJ9";
        format!("{header}.{payload}.signature")
    }

    #[test]
    fn builds_cursor_session_token_from_access_token() {
        let token = session_token_from_access_token(&sample_access_token()).expect("token");
        assert!(token.contains("user_01JXFKE3PS8Y8FV2FFEY7676BG"));
        assert!(token.contains("%3A%3A"));
    }

    #[test]
    fn parses_dashboard_usage_event_with_tokens_and_cost() {
        let event = parse_usage_event(&serde_json::json!({
            "timestamp": "1750000100000",
            "model": "composer-2.5-fast",
            "tokenUsage": {
                "inputTokens": 100,
                "outputTokens": 25,
                "cacheReadTokens": 50,
                "totalCents": 12.5
            }
        }))
        .expect("event");
        let entry = usage_event_to_loaded_entry(
            event,
            Some(&jiff::tz::TimeZone::UTC),
            CostMode::Auto,
            &PricingMap::load_embedded(),
        );

        assert_eq!(entry.data.message.usage.input_tokens, 100);
        assert_eq!(entry.data.message.usage.output_tokens, 25);
        assert_eq!(entry.data.message.usage.cache_read_input_tokens, 50);
        assert_eq!(entry.data.cost_usd, Some(0.125));
        assert_eq!(entry.model.as_deref(), Some("composer-2.5"));
    }

    #[test]
    fn skips_dashboard_usage_events_without_tokens_or_cost() {
        assert!(parse_usage_event(&serde_json::json!({
            "timestamp": "1750000100000",
            "model": "composer-2.5-fast",
            "tokenUsage": { "inputTokens": 0, "outputTokens": 0 }
        }))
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
        let parsed = events
            .iter()
            .filter_map(|event| parse_usage_event(event))
            .count();
        assert!(parsed > 0);
    }
}
