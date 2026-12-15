//! The `openai-chat` Provider plugin: speaks the OpenAI Chat Completions JSON API over the
//! kernel's origin-bound [`plugin_api::HttpTransport`].
//!
//! Declares zero effects (`[]`) and never sees credentials. The kernel injects
//! `Authorization: Bearer <secret>` from its secret store when [`HttpAuth::Bearer`] is selected.
//!
//! # Streaming choice
//!
//! This implementation sends non-streaming JSON requests (`stream` omitted). Any truncated,
//! empty, or unparseable HTTP 200 response body (or empty `choices` array) maps to
//! [`PluginError::Transient`] with no partial output, matching the #45 partial-response contract.
//!
//! # Model ID and `#effort` suffix mapping
//!
//! Catalog identifiers use `<catalog>/<wire-model>[#<effort>]` (for example `opencode/glm-5.3` or
//! `openai/gpt-5:2026#medium`). The provider strips any `#<effort>` suffix and the leading
//! `<catalog>/` namespace before sending `"model"`. Recognized effort suffixes map to OpenAI Chat
//! `"reasoning_effort"`:
//! - `none` -> `"none"`
//! - `minimal` -> `"minimal"`
//! - `low` -> `"low"`
//! - `medium` -> `"medium"`
//! - `high` | `xhigh` | `max` -> `"high"`
//! - unrecognized -> `"reasoning_effort"` omitted.

use std::time::Duration;

use plugin_api::{
    API_VERSION, BoxFuture, CatalogRow, Effect, HttpAuth, HttpMethod, HttpRequest, HttpResponse,
    Manifest, Plugin, PluginError, Provider, ProviderCtx, Request, Response, SendError, ToolCall,
    Usage, WireFormat, failure_detail_from_http, parse_retry_after, parse_should_retry,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const ID: &str = "openai-chat";
pub const EFFECTS: &[Effect] = &[];
const SESSION_QUIRK: &str = "requires-session-header";
const RETRY_AFTER_QUOTA_THRESHOLD: Duration = Duration::from_secs(60);
const MAX_ERROR_MESSAGE_BYTES: usize = 1024;
const BUILT_IN_QUOTA_CODES: &[&str] = &[
    "insufficient_quota",
    "billing_hard_limit_reached",
    "credit_balance_exhausted",
    "enforced_spend_limit_reached",
    "FreeUsageLimitError",
];

pub struct OpenAiChatProvider {
    manifest: Manifest,
}

impl OpenAiChatProvider {
    pub fn new() -> Self {
        OpenAiChatProvider {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for OpenAiChatProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for OpenAiChatProvider {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for OpenAiChatProvider {
    fn wire_format(&self) -> Option<WireFormat> {
        Some(WireFormat::OpenAiChat)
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
            "openai-chat provider requires a catalog row in ProviderCtx".into(),
        ))
    })?;
    let transport = ctx.transport().ok_or_else(|| {
        SendError::new(PluginError::Config(
            "openai-chat provider requires an HttpTransport in ProviderCtx".into(),
        ))
    })?;

    let path = endpoint_path(transport.origin());
    let payload = build_request_body(row, req);
    let body = serde_json::to_vec(&payload).map_err(|e| {
        SendError::new(PluginError::Request(format!(
            "failed to serialize OpenAI Chat request: {e}"
        )))
    })?;

    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".to_string(), "application/json".to_string()),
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
        .with_auth(HttpAuth::Bearer)
        .with_headers(headers)
        .with_body(body);
    if let Some(remaining) = ctx.remaining_budget {
        http_req = http_req.with_timeout(remaining);
    }

    let http_resp = transport.send(http_req).await.map_err(SendError::from)?;
    parse_http_response(row, &http_resp)
}

/// Resolves the relative OpenAI Chat Completions endpoint path for `origin`.
pub fn endpoint_path(origin: &str) -> &'static str {
    let trimmed = origin.trim_end_matches('/');
    if trimmed.ends_with("/inference") || trimmed.ends_with("/inference/go") {
        "/openai/v1/chat/completions"
    } else if trimmed.ends_with("/v1") {
        "/chat/completions"
    } else {
        "/v1/chat/completions"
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

fn map_reasoning_effort(effort: &str) -> Option<&'static str> {
    match effort.to_ascii_lowercase().as_str() {
        "none" => Some("none"),
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" | "xhigh" | "max" => Some("high"),
        _ => None,
    }
}

#[derive(Serialize)]
struct ChatRequest {
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ChatTool>,
    messages: Vec<ChatMessage>,
}

#[derive(Serialize)]
struct ChatTool {
    #[serde(rename = "type")]
    kind: &'static str,
    function: ChatFunctionDef,
}

#[derive(Serialize)]
struct ChatFunctionDef {
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Serialize)]
struct ChatMessage {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ChatToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(Serialize)]
struct ChatToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    function: ChatFunctionCall,
}

#[derive(Serialize)]
struct ChatFunctionCall {
    name: String,
    arguments: String,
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

fn parse_tool_schema(raw: &str) -> Value {
    match serde_json::from_str::<Value>(raw) {
        Ok(obj @ Value::Object(_)) => obj,
        _ => serde_json::json!({"type": "object", "properties": {}}),
    }
}

fn build_request_body(row: &CatalogRow, req: &Request) -> ChatRequest {
    let (wire_model, effort) = split_model_and_effort(&row.model);
    let mut messages = Vec::new();
    if let Some(system) = build_system(req) {
        messages.push(ChatMessage {
            role: "system",
            content: Some(system),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }
    messages.push(ChatMessage {
        role: "user",
        content: Some(req.prompt.clone()),
        tool_calls: Vec::new(),
        tool_call_id: None,
    });

    for turn in &req.history {
        let tool_calls: Vec<ChatToolCall> = turn
            .tool_calls
            .iter()
            .map(|call| ChatToolCall {
                id: call.id.clone(),
                kind: "function",
                function: ChatFunctionCall {
                    name: call.tool.clone(),
                    arguments: call.arguments.clone(),
                },
            })
            .collect();
        let content = if turn.assistant_text.is_empty() && !tool_calls.is_empty() {
            None
        } else {
            Some(turn.assistant_text.clone())
        };
        if content.is_some() || !tool_calls.is_empty() {
            messages.push(ChatMessage {
                role: "assistant",
                content,
                tool_calls,
                tool_call_id: None,
            });
        }
        for outcome in &turn.tool_results {
            messages.push(ChatMessage {
                role: "tool",
                content: Some(outcome.output.clone()),
                tool_calls: Vec::new(),
                tool_call_id: Some(outcome.call.clone()),
            });
        }
    }

    if req.history.is_empty() {
        for outcome in &req.tool_results {
            messages.push(ChatMessage {
                role: "tool",
                content: Some(outcome.output.clone()),
                tool_calls: Vec::new(),
                tool_call_id: Some(outcome.call.clone()),
            });
        }
    }

    if let Some(repair) = &req.repair {
        if !repair.failed_answer.is_empty() {
            messages.push(ChatMessage {
                role: "assistant",
                content: Some(repair.failed_answer.clone()),
                tool_calls: Vec::new(),
                tool_call_id: None,
            });
        }
        messages.push(ChatMessage {
            role: "user",
            content: Some(format!(
                "Your previous final answer failed validation: {}\n\nPlease correct your response and output a valid review with a valid result block.",
                repair.reason
            )),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }

    if let Some(notice) = req.notice.as_deref().filter(|notice| !notice.is_empty()) {
        messages.push(ChatMessage {
            role: "user",
            content: Some(notice.to_string()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }

    let tools = req
        .tools
        .iter()
        .map(|tool| ChatTool {
            kind: "function",
            function: ChatFunctionDef {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: parse_tool_schema(&tool.parameters),
            },
        })
        .collect();

    ChatRequest {
        model: wire_model.to_string(),
        max_tokens: row.limits.max_output_tokens,
        reasoning_effort: effort.and_then(map_reasoning_effort),
        tools,
        messages,
    }
}

#[derive(Deserialize)]
struct RawChatResponse {
    #[serde(default)]
    choices: Vec<RawChoice>,
    usage: Option<RawUsage>,
    error: Option<RawErrorBody>,
}

#[derive(Deserialize)]
struct RawChoice {
    finish_reason: Option<String>,
    message: Option<RawAssistantMessage>,
}

#[derive(Deserialize)]
struct RawAssistantMessage {
    content: Option<Value>,
    #[serde(default)]
    tool_calls: Vec<RawToolCall>,
}

#[derive(Deserialize)]
struct RawToolCall {
    id: Option<String>,
    function: Option<RawFunctionCall>,
}

#[derive(Deserialize)]
struct RawFunctionCall {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct RawUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_tokens_details: Option<RawPromptDetails>,
    completion_tokens_details: Option<RawCompletionDetails>,
}

#[derive(Deserialize)]
struct RawPromptDetails {
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct RawCompletionDetails {
    reasoning_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct RawErrorEnvelope {
    error: Option<RawErrorBody>,
}

#[derive(Deserialize)]
struct RawErrorBody {
    #[serde(rename = "type")]
    kind: Option<String>,
    code: Option<String>,
    message: Option<String>,
}

fn extract_content_text(value: Option<Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s,
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str).map(str::to_string))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(_) => String::new(),
    }
}

fn to_usage(raw: &RawUsage) -> Usage {
    Usage::new(raw.prompt_tokens, raw.completion_tokens, None)
        .with_cached_input_tokens(
            raw.prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens),
        )
        .with_reasoning_tokens(
            raw.completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens),
        )
}

#[derive(Deserialize)]
struct RawUsageEnvelope {
    usage: Option<RawUsage>,
}

fn extract_fallback_usage(body_text: &str) -> Option<Usage> {
    serde_json::from_str::<RawUsageEnvelope>(body_text)
        .ok()
        .and_then(|env| env.usage.as_ref().map(to_usage))
}

fn attach_usage(err: SendError, usage: Option<Usage>) -> SendError {
    match usage {
        Some(u) => err.with_usage(u),
        None => err,
    }
}

fn parse_http_response(row: &CatalogRow, resp: &HttpResponse) -> Result<Response, SendError> {
    if !(200..300).contains(&resp.status) {
        return Err(classify_error(row, resp));
    }

    let request_id = extract_request_id(resp);
    let body_text = std::str::from_utf8(&resp.body).map_err(|_| {
        SendError::new(PluginError::Transient(
            "OpenAI Chat response body was not valid UTF-8".into(),
        ))
        .with_detail(failure_detail_from_http(resp, request_id.clone()))
    })?;

    if body_text.trim().is_empty() {
        return Err(SendError::new(PluginError::Transient(
            "OpenAI Chat returned an empty HTTP 200 body".into(),
        ))
        .with_detail(failure_detail_from_http(resp, request_id)));
    }

    let parsed: RawChatResponse = serde_json::from_str(body_text).map_err(|e| {
        attach_usage(
            SendError::new(PluginError::Transient(bound_message(&format!(
                "OpenAI Chat returned a truncated or malformed JSON body: {e}"
            ))))
            .with_detail(failure_detail_from_http(resp, request_id.clone())),
            extract_fallback_usage(body_text),
        )
    })?;

    let usage = parsed.usage.as_ref().map(to_usage);

    if let Some(err) = parsed.error.as_ref() {
        return Err(attach_usage(classify_inline_error(row, resp, err), usage));
    }

    let Some(choice) = parsed.choices.into_iter().next() else {
        return Err(attach_usage(
            SendError::new(PluginError::Transient(
                "OpenAI Chat response contained no choices".into(),
            ))
            .with_detail(failure_detail_from_http(resp, request_id)),
            usage,
        ));
    };

    if choice.finish_reason.as_deref() == Some("length") {
        return Err(attach_usage(
            SendError::new(PluginError::Transient(
                "OpenAI Chat response was truncated (finish_reason: length)".into(),
            ))
            .with_detail(failure_detail_from_http(resp, request_id)),
            usage,
        ));
    }

    let Some(message) = choice.message else {
        return Err(attach_usage(
            SendError::new(PluginError::Transient(
                "OpenAI Chat choice contained no message".into(),
            ))
            .with_detail(failure_detail_from_http(resp, request_id)),
            usage,
        ));
    };

    let text = extract_content_text(message.content);
    let mut tool_calls = Vec::new();
    for raw_call in message.tool_calls {
        let Some(id) = raw_call.id.filter(|s| !s.is_empty()) else {
            return Err(attach_usage(
                SendError::new(PluginError::Transient(
                    "OpenAI Chat tool call lacked an id".into(),
                ))
                .with_detail(failure_detail_from_http(resp, request_id)),
                usage,
            ));
        };
        let Some(func) = raw_call.function else {
            return Err(attach_usage(
                SendError::new(PluginError::Transient(
                    "OpenAI Chat tool call lacked a function object".into(),
                ))
                .with_detail(failure_detail_from_http(resp, request_id)),
                usage,
            ));
        };
        let Some(name) = func.name.filter(|s| !s.is_empty()) else {
            return Err(attach_usage(
                SendError::new(PluginError::Transient(
                    "OpenAI Chat tool call lacked a function name".into(),
                ))
                .with_detail(failure_detail_from_http(resp, request_id)),
                usage,
            ));
        };
        let Some(arguments) = func.arguments else {
            return Err(attach_usage(
                SendError::new(PluginError::Transient(
                    "OpenAI Chat tool call lacked function arguments".into(),
                ))
                .with_detail(failure_detail_from_http(resp, request_id)),
                usage,
            ));
        };
        if !matches!(
            serde_json::from_str::<Value>(&arguments),
            Ok(Value::Object(_))
        ) {
            return Err(attach_usage(
                SendError::new(PluginError::Transient(
                    "OpenAI Chat tool call had incomplete or non-object JSON arguments".into(),
                ))
                .with_detail(failure_detail_from_http(resp, request_id)),
                usage,
            ));
        }
        tool_calls.push(ToolCall::new(id, name, arguments));
    }

    let mut response = Response::new(text);
    if !tool_calls.is_empty() {
        response = response.with_tool_calls(tool_calls);
    }
    if let Some(usage) = usage {
        response = response.with_usage(usage);
    }
    Ok(response)
}

fn classify_inline_error(row: &CatalogRow, resp: &HttpResponse, err: &RawErrorBody) -> SendError {
    let code = err.code.as_deref().filter(|s| !s.is_empty());
    let kind = err.kind.as_deref().filter(|s| !s.is_empty());
    let provider_code = code.or(kind);
    let message = bound_message(
        err.message
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("OpenAI Chat returned an inline error payload"),
    );
    let is_quota = is_quota_code(row, code) || is_quota_code(row, kind);
    let plugin_error = if is_quota {
        PluginError::Quota(message)
    } else {
        match provider_code {
            Some("invalid_api_key" | "authentication_error" | "AuthError") => {
                PluginError::Auth(message)
            }
            Some("invalid_request_error" | "context_length_exceeded" | "model_not_found") => {
                PluginError::Request(message)
            }
            _ => PluginError::Transient(message),
        }
    };
    let mut detail = failure_detail_from_http(resp, extract_request_id(resp));
    if let Some(c) = provider_code {
        detail = detail.with_provider_code(c);
    }
    if is_quota {
        detail = detail.with_known_quota(true);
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
    let request_id = extract_request_id(resp);

    let raw_message = err_body
        .and_then(|e| e.message.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("OpenAI Chat request failed with HTTP {}", resp.status));
    let message = bound_message(&raw_message);

    let is_quota = is_quota_code(row, code) || is_quota_code(row, kind);
    let over_ceiling = retry_after.is_some_and(|d| d > RETRY_AFTER_QUOTA_THRESHOLD);

    let plugin_error = if is_quota {
        PluginError::Quota(message)
    } else if should_retry == Some(true) && !over_ceiling {
        PluginError::Transient(message)
    } else {
        match resp.status {
            402 => PluginError::Quota(message),
            401 | 403 => PluginError::Auth(message),
            408 | 409 | 500..=599 => PluginError::Transient(message),
            429 => {
                if over_ceiling {
                    PluginError::Quota(message)
                } else {
                    PluginError::Transient(message)
                }
            }
            _ => PluginError::Request(message),
        }
    };

    let mut detail = failure_detail_from_http(resp, request_id);
    if let Some(c) = provider_code {
        detail = detail.with_provider_code(c);
    }
    if is_quota {
        detail = detail.with_known_quota(true);
    }
    SendError::new(plugin_error).with_detail(detail)
}

fn is_quota_code(row: &CatalogRow, candidate: Option<&str>) -> bool {
    let Some(code) = candidate else {
        return false;
    };
    row.quota_codes.iter().any(|c| c == code) || BUILT_IN_QUOTA_CODES.contains(&code)
}

fn extract_request_id(resp: &HttpResponse) -> Option<String> {
    resp.header("x-request-id")
        .or_else(|| resp.header("request-id"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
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
        let provider = OpenAiChatProvider::new();
        assert_eq!(provider.manifest().id, ID);
        assert_eq!(provider.manifest().api, API_VERSION);
        assert!(provider.manifest().effects.is_empty());
        assert_eq!(provider.wire_format(), Some(WireFormat::OpenAiChat));
    }

    #[test]
    fn splits_catalog_prefix_and_effort_suffix() {
        assert_eq!(
            split_model_and_effort("opencode/glm-5.3#high"),
            ("glm-5.3", Some("high"))
        );
        assert_eq!(
            split_model_and_effort("custom/org/model-v1#medium"),
            ("org/model-v1", Some("medium"))
        );
        assert_eq!(split_model_and_effort("gpt-4.1"), ("gpt-4.1", None));
    }

    #[test]
    fn resolves_endpoint_paths_for_native_opencode_and_v1_origins() {
        assert_eq!(
            endpoint_path("https://api.openai.com"),
            "/v1/chat/completions"
        );
        assert_eq!(
            endpoint_path("https://api.example.test/v1"),
            "/chat/completions"
        );
        assert_eq!(
            endpoint_path("https://opencode.ai/inference"),
            "/openai/v1/chat/completions"
        );
        assert_eq!(
            endpoint_path("https://opencode.ai/inference/go"),
            "/openai/v1/chat/completions"
        );
    }

    #[test]
    fn renders_notice_as_a_trailing_user_message_without_changing_messages_0() {
        let row = CatalogRow::new(
            "openai/gpt-4.1",
            WireFormat::OpenAiChat,
            "https://api.openai.com",
        );
        let history = vec![plugin_api::PriorTurn::new(
            "Step.",
            vec![ToolCall::new("t1", "read", "{}")],
            vec![plugin_api::ToolOutcome::new(
                "t1",
                plugin_api::ToolStatus::Ok,
                "a",
            )],
        )];
        let req = Request::new("Review this PR.")
            .with_history(history)
            .with_notice("wrap up");
        let body = serde_json::to_value(build_request_body(&row, &req)).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "Review this PR.");
        let last = messages.last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], "wrap up");
    }
}
