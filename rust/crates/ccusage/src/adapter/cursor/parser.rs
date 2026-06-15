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
    let usage = TokenUsageRaw {
        input_tokens: bubble.input_tokens,
        output_tokens: bubble.output_tokens,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        speed: None,
        cache_creation: None,
    };
    let timestamp_text = crate::format_rfc3339_millis(bubble.timestamp);
    let data = UsageEntry {
        session_id: Some(session.composer_id.clone()),
        timestamp: timestamp_text,
        version: None,
        message: UsageMessage {
            usage,
            model: Some(model.clone()),
            id: Some(bubble.bubble_id.clone()),
        },
        cost_usd: None,
        request_id: bubble.request_id.clone(),
        is_api_error_message: None,
        is_sidechain: None,
    };
    let cost = calculate_cost_for_usage(Some(&model), usage, None, mode, Some(pricing));
    let missing_pricing_model =
        missing_pricing_model_for_usage(Some(&model), usage, None, mode, Some(pricing));
    LoadedEntry {
        date: format_date_tz(bubble.timestamp, tz),
        timestamp: bubble.timestamp,
        project: Arc::from("cursor"),
        session_id: Arc::from(session.composer_id.as_str()),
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
    let usage = TokenUsageRaw::default();
    let timestamp_text = crate::format_rfc3339_millis(session.created_at);
    let data = UsageEntry {
        session_id: Some(session.composer_id.clone()),
        timestamp: timestamp_text,
        version: None,
        message: UsageMessage {
            usage,
            model: Some(model.clone()),
            id: Some(format!("{}:usage", session.composer_id)),
        },
        cost_usd: Some(cost_usd),
        request_id: None,
        is_api_error_message: None,
        is_sidechain: None,
    };
    let cost = calculate_cost_for_usage(Some(&model), usage, Some(cost_usd), mode, None);
    Some(LoadedEntry {
        date: format_date_tz(session.created_at, tz),
        timestamp: session.created_at,
        project: Arc::from("cursor"),
        session_id: Arc::from(session.composer_id.as_str()),
        project_path: Arc::from(project_path),
        cost,
        extra_total_tokens: 0,
        credits: None,
        message_count: None,
        model: Some(model),
        data,
        usage_limit_reset_time: None,
        missing_pricing_model: None,
    })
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
        return crate::parse_ts_timestamp(text);
    }
    value
        .as_i64()
        .or_else(|| value.as_u64().map(|value| value as i64))
        .map(TimestampMs::from_millis)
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
}
