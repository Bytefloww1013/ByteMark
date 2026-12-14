//! The `anthropic-messages` Provider plugin: speaks the Anthropic Messages JSON API over the
//! kernel's origin-bound [`plugin_api::HttpTransport`].
//!
//! Declares zero effects (`[]`) and never sees credentials. The kernel injects `x-api-key` from
//! its secret store when [`HttpAuth::XApiKey`] is selected.
//!
//! # Streaming choice
//!
//! This implementation sends non-streaming JSON requests (`stream` omitted). Any truncated,
//! empty, or unparseable HTTP 200 response body maps to [`PluginError::Transient`] with no
//! partial output, matching the #45 partial-response contract.
//!
//! # Model ID and `#effort` suffix mapping
//!
//! Catalog identifiers use `<catalog>/<wire-model>[#<effort>]` (for example
//! `opencode/claude-sonnet-4-5` or `anthropic/claude-sonnet-5-5#high`). The provider strips any
//! `#<effort>` suffix and the leading `<catalog>/` namespace before sending `"model"`. Recognized
//! effort suffixes map to Anthropic extended-thinking budgets:
//! - `low` -> `thinking: { type: "enabled", budget_tokens: 2048 }`
//! - `medium` -> `thinking: { type: "enabled", budget_tokens: 8192 }`
//! - `high` | `xhigh` | `max` -> `thinking: { type: "enabled", budget_tokens: 16384 }`
//! - `none` | `minimal` or unrecognized -> `thinking` omitted.
//!
//! When `thinking` is enabled, `max_tokens` is guaranteed strictly greater than `budget_tokens`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use plugin_api::{
    API_VERSION, BoxFuture, CatalogRow, Effect, FailureDetail, HttpAuth, HttpMethod, HttpRequest,
    HttpResponse, Manifest, Plugin, PluginError, Provider, ProviderCtx, Request, Response,
    SendError, ToolCall, ToolStatus, Usage, WireFormat,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const ID: &str = "anthropic-messages";
pub const EFFECTS: &[Effect] = &[];
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u64 = 8192;
const SESSION_QUIRK: &str = "requires-session-header";
const RETRY_AFTER_QUOTA_THRESHOLD: Duration = Duration::from_secs(60);
const MAX_ERROR_MESSAGE_BYTES: usize = 1024;
const BUILT_IN_QUOTA_CODES: &[&str] = &[
    "enforced_spend_limit_reached",
    "credit_balance_exhausted",
    "FreeUsageLimitError",
];

pub struct AnthropicMessagesProvider {
    manifest: Manifest,
}

impl AnthropicMessagesProvider {
    pub fn new() -> Self {
        AnthropicMessagesProvider {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for AnthropicMessagesProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for AnthropicMessagesProvider {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for AnthropicMessagesProvider {
    fn wire_format(&self) -> Option<WireFormat> {
        Some(WireFormat::AnthropicMessages)
    }

    fn send<'a>(
        &'a self,
        ctx: &'a ProviderCtx,
        req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        Box::pin(async move { send_request(ctx, req).await })
    }
}

async fn send_request(ctx: &ProviderCtx, req: &Request) -> Result<Response, SendError> {
    let row = ctx.model.as_ref().ok_or_else(|| {
        SendError::new(PluginError::Config(
            "anthropic-messages provider requires a catalog row in ProviderCtx".into(),
        ))
    })?;
    let transport = ctx.transport().ok_or_else(|| {
        SendError::new(PluginError::Config(
            "anthropic-messages provider requires an HttpTransport in ProviderCtx".into(),
        ))
    })?;

    let path = endpoint_path(transport.origin());
    let payload = build_request_body(row, req);
    let body = serde_json::to_vec(&payload).map_err(|e| {
        SendError::new(PluginError::Request(format!(
            "failed to serialize Anthropic Messages request: {e}"
        )))
    })?;

    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".to_string(), "application/json".to_string()),
        (
            "anthropic-version".to_string(),
            ANTHROPIC_VERSION.to_string(),
        ),
    ];
    if row.limits.quirks.iter().any(|q| q == SESSION_QUIRK) {
        let session = ctx
            .session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("bytemark-review");
        headers.push(("x-opencode-session".to_string(), session.to_string()));
    }

    let mut http_req = HttpRequest::new(HttpMethod::Post, path)
        .with_auth(HttpAuth::XApiKey)
        .with_headers(headers)
        .with_body(body);
    if let Some(remaining) = ctx.remaining_budget {
        http_req = http_req.with_timeout(remaining);
    }

    let http_resp = transport.send(http_req).await.map_err(SendError::from)?;
    parse_http_response(row, &http_resp)
}

/// Resolves the relative Anthropic Messages endpoint path for `origin`.
pub fn endpoint_path(origin: &str) -> &'static str {
    let trimmed = origin.trim_end_matches('/');
    if trimmed.ends_with("/inference") || trimmed.ends_with("/inference/go") {
        "/anthropic/v1/messages"
    } else if trimmed.ends_with("/v1") {
        "/messages"
    } else {
        "/v1/messages"
    }
}

/// Splits a catalog model id into `(wire_model, optional_effort_variant)`.
pub fn split_model_and_effort(catalog_model: &str) -> (&str, Option<&str>) {
    let (without_variant, effort) = match catalog_model.split_once('#') {
        Some((base, suffix)) if !suffix.is_empty() => (base, Some(suffix)),
        Some((base, _)) => (base, None),
        None => (catalog_model, None),
    };
    let wire_model = without_variant
        .split_once('/')
        .map_or(without_variant, |(_, wire)| wire);
    (wire_model, effort)
}

fn effort_thinking_budget(effort: &str) -> Option<u64> {
    match effort.to_ascii_lowercase().as_str() {
        "low" => Some(2048),
        "medium" => Some(8192),
        "high" | "xhigh" | "max" => Some(16384),
        _ => None,
    }
}

#[derive(Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool>,
    messages: Vec<AnthropicMessage>,
}

#[derive(Serialize)]
struct ThinkingConfig {
    #[serde(rename = "type")]
    kind: &'static str,
    budget_tokens: u64,
}

#[derive(Serialize)]
struct AnthropicTool {
    name: String,
    description: String,
    input_schema: Value,
}

#[derive(Serialize)]
struct AnthropicMessage {
    role: &'static str,
    content: Value,
}

fn build_system(req: &Request) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(sys) = req.system_prompt.as_deref()
        && !sys.trim().is_empty()
    {
        parts.push(sys.to_string());
    }
    for skill in &req.skills {
        if !skill.text.trim().is_empty() {
            parts.push(format!("# Skill: {}\n\n{}", skill.name, skill.text));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn parse_json_object(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Value::Object(Map::new());
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(obj @ Value::Object(_)) => obj,
        Ok(other) => {
            let mut map = Map::new();
            map.insert("value".to_string(), other);
            Value::Object(map)
        }
        Err(_) => {
            let mut map = Map::new();
            map.insert("raw".to_string(), Value::String(raw.to_string()));
            Value::Object(map)
        }
    }
}

fn parse_tool_schema(raw: &str) -> Value {
    match serde_json::from_str::<Value>(raw) {
        Ok(obj @ Value::Object(_)) => obj,
        _ => serde_json::json!({"type": "object", "properties": {}}),
    }
}

fn build_request_body(row: &CatalogRow, req: &Request) -> AnthropicRequest {
    let (wire_model, effort) = split_model_and_effort(&row.model);
    let mut max_tokens = row.limits.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    let thinking = effort.and_then(effort_thinking_budget).and_then(|budget| {
        if let Some(cap) = row.limits.max_output_tokens {
            if cap <= 1024 {
                return None;
            }
            let clamped = budget.min(cap.saturating_sub(1024)).max(1024);
            Some(ThinkingConfig {
                kind: "enabled",
                budget_tokens: clamped,
            })
        } else {
            max_tokens = max_tokens.max(budget.saturating_add(4096));
            Some(ThinkingConfig {
                kind: "enabled",
                budget_tokens: budget,
            })
        }
    });

    let mut messages = vec![AnthropicMessage {
        role: "user",
        content: Value::String(req.prompt.clone()),
    }];

    for turn in &req.history {
        let mut assistant_blocks = Vec::new();
        if !turn.assistant_text.is_empty() {
            assistant_blocks.push(serde_json::json!({
                "type": "text",
                "text": turn.assistant_text,
            }));
        }
        for call in &turn.tool_calls {
            assistant_blocks.push(serde_json::json!({
                "type": "tool_use",
                "id": call.id,
                "name": call.tool,
                "input": parse_json_object(&call.arguments),
            }));
        }
        if !assistant_blocks.is_empty() {
            messages.push(AnthropicMessage {
                role: "assistant",
                content: Value::Array(assistant_blocks),
            });
        }
        if !turn.tool_results.is_empty() {
            let result_blocks: Vec<Value> = turn
                .tool_results
                .iter()
                .map(|outcome| {
                    serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": outcome.call,
                        "content": outcome.output,
                        "is_error": outcome.status != ToolStatus::Ok,
                    })
                })
                .collect();
            messages.push(AnthropicMessage {
                role: "user",
                content: Value::Array(result_blocks),
            });
        }
    }

    if req.history.is_empty() && !req.tool_results.is_empty() {
        let result_blocks: Vec<Value> = req
            .tool_results
            .iter()
            .map(|outcome| {
                serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": outcome.call,
                    "content": outcome.output,
                    "is_error": outcome.status != ToolStatus::Ok,
                })
            })
            .collect();
        messages.push(AnthropicMessage {
            role: "user",
            content: Value::Array(result_blocks),
        });
    }

    if let Some(repair) = &req.repair {
        if !repair.failed_answer.is_empty() {
            messages.push(AnthropicMessage {
                role: "assistant",
                content: Value::String(repair.failed_answer.clone()),
            });
        }
        messages.push(AnthropicMessage {
            role: "user",
            content: Value::String(format!(
                "Your previous final answer failed validation: {}\n\nPlease correct your response and output a valid review with a valid result block.",
                repair.reason
            )),
        });
    }

    let tools = req
        .tools
        .iter()
        .map(|tool| AnthropicTool {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: parse_tool_schema(&tool.parameters),
        })
        .collect();

    AnthropicRequest {
        model: wire_model.to_string(),
        max_tokens,
        system: build_system(req),
        thinking,
        tools,
        messages,
    }
}

#[derive(Deserialize)]
struct RawAnthropicResponse {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    content: Vec<RawContentBlock>,
    usage: Option<RawUsage>,
    error: Option<RawErrorBody>,
    request_id: Option<String>,
}

#[derive(Deserialize)]
struct RawContentBlock {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
    id: Option<String>,
    name: Option<String>,
    input: Option<Value>,
}

#[derive(Deserialize)]
struct RawUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct RawErrorEnvelope {
    error: Option<RawErrorBody>,
    request_id: Option<String>,
}

#[derive(Deserialize)]
struct RawErrorBody {
    #[serde(rename = "type")]
    kind: Option<String>,
    code: Option<String>,
    message: Option<String>,
}

fn parse_http_response(row: &CatalogRow, resp: &HttpResponse) -> Result<Response, SendError> {
    if !(200..300).contains(&resp.status) {
        return Err(classify_error(row, resp));
    }

    let request_id = extract_request_id(resp, None);
    let body_text = std::str::from_utf8(&resp.body).map_err(|_| {
        let mut detail = FailureDetail::new().with_status(resp.status);
        if let Some(id) = request_id.clone() {
            detail = detail.with_request_id(id);
        }
        SendError::new(PluginError::Transient(
            "Anthropic Messages response body was not valid UTF-8".into(),
        ))
        .with_detail(detail)
    })?;

    if body_text.trim().is_empty() {
        let mut detail = FailureDetail::new().with_status(resp.status);
        if let Some(id) = request_id {
            detail = detail.with_request_id(id);
        }
        return Err(SendError::new(PluginError::Transient(
            "Anthropic Messages returned an empty HTTP 200 body".into(),
        ))
        .with_detail(detail));
    }

    let parsed: RawAnthropicResponse = serde_json::from_str(body_text).map_err(|e| {
        let mut detail = FailureDetail::new().with_status(resp.status);
        if let Some(id) = request_id.clone() {
            detail = detail.with_request_id(id);
        }
        SendError::new(PluginError::Transient(bound_message(&format!(
            "Anthropic Messages returned a truncated or malformed JSON body: {e}"
        ))))
        .with_detail(detail)
    })?;

    if parsed.kind.as_deref() == Some("error") || parsed.error.is_some() {
        return Err(classify_inline_error(
            row,
            resp,
            parsed.error.as_ref(),
            parsed.request_id.as_deref(),
        ));
    }

    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    for block in parsed.content {
        match block.kind.as_str() {
            "text" => {
                if let Some(text) = block.text
                    && !text.is_empty()
                {
                    text_parts.push(text);
                }
            }
            "tool_use" => {
                let Some(id) = block.id.filter(|s| !s.is_empty()) else {
                    return Err(SendError::new(PluginError::Transient(
                        "Anthropic Messages tool_use block lacked an id".into(),
                    ))
                    .with_detail(FailureDetail::new().with_status(resp.status)));
                };
                let Some(name) = block.name.filter(|s| !s.is_empty()) else {
                    return Err(SendError::new(PluginError::Transient(
                        "Anthropic Messages tool_use block lacked a name".into(),
                    ))
                    .with_detail(FailureDetail::new().with_status(resp.status)));
                };
                let args = match block.input {
                    Some(v) => serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string()),
                    None => "{}".to_string(),
                };
                tool_calls.push(ToolCall::new(id, name, args));
            }
            _ => {}
        }
    }

    let mut response = Response::new(text_parts.join("\n"));
    if !tool_calls.is_empty() {
        response = response.with_tool_calls(tool_calls);
    }
    if let Some(raw_usage) = parsed.usage {
        let usage = Usage::new(raw_usage.input_tokens, raw_usage.output_tokens, None)
            .with_cached_input_tokens(raw_usage.cache_read_input_tokens);
        response = response.with_usage(usage);
    }
    Ok(response)
}

fn classify_inline_error(
    row: &CatalogRow,
    resp: &HttpResponse,
    err: Option<&RawErrorBody>,
    body_req_id: Option<&str>,
) -> SendError {
    let code = err
        .and_then(|e| e.code.as_deref())
        .filter(|s| !s.is_empty());
    let kind = err
        .and_then(|e| e.kind.as_deref())
        .filter(|s| !s.is_empty());
    let provider_code = code.or(kind);
    let message = err
        .and_then(|e| e.message.as_deref())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Anthropic Messages returned an inline error payload");
    let message = bound_message(message);
    let is_quota = is_quota_code(row, code) || is_quota_code(row, kind);
    let plugin_error = if is_quota {
        PluginError::Quota(message)
    } else {
        match provider_code {
            Some("authentication_error" | "permission_error") => PluginError::Auth(message),
            Some("invalid_request_error" | "not_found_error" | "request_too_large") => {
                PluginError::Request(message)
            }
            _ => PluginError::Transient(message),
        }
    };
    let mut detail = FailureDetail::new().with_status(resp.status);
    if let Some(c) = provider_code {
        detail = detail.with_provider_code(c);
    }
    if let Some(id) = extract_request_id(resp, body_req_id) {
        detail = detail.with_request_id(id);
    }
    SendError::new(plugin_error).with_detail(detail)
}

fn classify_error(row: &CatalogRow, resp: &HttpResponse) -> SendError {
    let retry_after = parse_retry_after(resp);
    let should_retry = parse_should_retry(resp);
    let parsed = std::str::from_utf8(&resp.body)
        .ok()
        .and_then(|s| serde_json::from_str::<RawErrorEnvelope>(s).ok());
    let err_body = parsed.as_ref().and_then(|e| e.error.as_ref());
    let code = err_body
        .and_then(|e| e.code.as_deref())
        .filter(|s| !s.is_empty());
    let kind = err_body
        .and_then(|e| e.kind.as_deref())
        .filter(|s| !s.is_empty());
    let provider_code = code.or(kind);
    let request_id =
        extract_request_id(resp, parsed.as_ref().and_then(|e| e.request_id.as_deref()));

    let raw_message = err_body
        .and_then(|e| e.message.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "Anthropic Messages request failed with HTTP {}",
                resp.status
            )
        });
    let message = bound_message(&raw_message);

    let is_quota = is_quota_code(row, code) || is_quota_code(row, kind);
    let over_ceiling = retry_after.is_some_and(|d| d > RETRY_AFTER_QUOTA_THRESHOLD);

    let plugin_error = if is_quota && resp.status == 429 {
        PluginError::Quota(message)
    } else if should_retry == Some(true) && !is_quota && !over_ceiling {
        PluginError::Transient(message)
    } else {
        match resp.status {
            402 => PluginError::Quota(message),
            401 | 403 => PluginError::Auth(message),
            408 | 409 | 500..=599 => PluginError::Transient(message),
            429 => {
                if is_quota || over_ceiling {
                    PluginError::Quota(message)
                } else {
                    PluginError::Transient(message)
                }
            }
            _ => PluginError::Request(message),
        }
    };

    let mut detail = FailureDetail::new().with_status(resp.status);
    if let Some(c) = provider_code {
        detail = detail.with_provider_code(c);
    }
    if let Some(id) = request_id {
        detail = detail.with_request_id(id);
    }
    if let Some(wait) = retry_after {
        detail = detail.with_retry_after(wait);
    }
    if let Some(flag) = should_retry {
        detail = detail.with_should_retry(flag);
    }
    SendError::new(plugin_error).with_detail(detail)
}

fn is_quota_code(row: &CatalogRow, candidate: Option<&str>) -> bool {
    let Some(code) = candidate else {
        return false;
    };
    row.quota_codes.iter().any(|c| c == code) || BUILT_IN_QUOTA_CODES.contains(&code)
}

fn extract_request_id(resp: &HttpResponse, body_id: Option<&str>) -> Option<String> {
    resp.header("request-id")
        .or_else(|| resp.header("x-request-id"))
        .or(body_id)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_should_retry(resp: &HttpResponse) -> Option<bool> {
    let raw = resp.header("x-should-retry")?.trim();
    if raw.eq_ignore_ascii_case("true") {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

fn parse_retry_after(resp: &HttpResponse) -> Option<Duration> {
    if let Some(raw) = resp.header("retry-after") {
        let trimmed = raw.trim();
        if let Ok(secs) = trimmed.parse::<u64>() {
            return Some(Duration::from_secs(secs));
        }
        if let Ok(secs_f) = trimmed.parse::<f64>()
            && secs_f.is_finite()
            && secs_f >= 0.0
        {
            return Some(Duration::from_secs_f64(secs_f));
        }
        if let Some(wait) = parse_http_date_delta(trimmed) {
            return Some(wait);
        }
    }
    if let Some(raw_ms) = resp.header("retry-after-ms")
        && let Ok(ms) = raw_ms.trim().parse::<u64>()
    {
        return Some(Duration::from_millis(ms));
    }
    None
}

/// Parses an RFC 7231 IMF-fixdate (e.g. `Wed, 21 Oct 2026 07:28:00 GMT`) into a duration from now.
fn parse_http_date_delta(raw: &str) -> Option<Duration> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 6 || parts[5] != "GMT" {
        return None;
    }
    let day: u32 = parts[1].parse().ok()?;
    let month: u32 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let time_parts: Vec<&str> = parts[4].split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hour: u64 = time_parts[0].parse().ok()?;
    let min: u64 = time_parts[1].parse().ok()?;
    let sec: u64 = time_parts[2].parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse for UTC epoch seconds.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + (doe as i64) - 719_468;
    if days_since_epoch < 0 {
        return Some(Duration::ZERO);
    }
    let target_secs = (days_since_epoch as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + min * 60 + sec)?;
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(target_secs.saturating_sub(now_secs)))
}

fn bound_message(raw: &str) -> String {
    if raw.len() <= MAX_ERROR_MESSAGE_BYTES {
        return raw.to_string();
    }
    let mut end = MAX_ERROR_MESSAGE_BYTES;
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_declares_id_api_version_zero_effects_and_wire_format() {
        let provider = AnthropicMessagesProvider::new();
        assert_eq!(provider.manifest().id, ID);
        assert_eq!(provider.manifest().api, API_VERSION);
        assert!(provider.manifest().effects.is_empty());
        assert_eq!(provider.wire_format(), Some(WireFormat::AnthropicMessages));
    }

    #[test]
    fn splits_catalog_prefix_and_effort_suffix() {
        assert_eq!(
            split_model_and_effort("anthropic/claude-sonnet-5-5#high"),
            ("claude-sonnet-5-5", Some("high"))
        );
        assert_eq!(
            split_model_and_effort("opencode/claude-sonnet-4-5"),
            ("claude-sonnet-4-5", None)
        );
        assert_eq!(
            split_model_and_effort("claude-opus-4-5#medium"),
            ("claude-opus-4-5", Some("medium"))
        );
    }

    #[test]
    fn resolves_endpoint_paths_for_native_opencode_and_v1_origins() {
        assert_eq!(endpoint_path("https://api.anthropic.com"), "/v1/messages");
        assert_eq!(endpoint_path("https://api.anthropic.com/v1"), "/messages");
        assert_eq!(
            endpoint_path("https://opencode.ai/inference"),
            "/anthropic/v1/messages"
        );
        assert_eq!(
            endpoint_path("https://opencode.ai/inference/go"),
            "/anthropic/v1/messages"
        );
    }
}
