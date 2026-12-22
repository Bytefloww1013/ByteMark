//! The `openai-responses` Provider plugin: speaks the OpenAI Responses JSON API over the kernel's
//! origin-bound [`plugin_api::HttpTransport`].
//!
//! Declares zero effects (`[]`) and never sees credentials. The kernel injects
//! `Authorization: Bearer <secret>` from its secret store when [`HttpAuth::Bearer`] is selected.
//!
//! # Streaming choice
//!
//! This implementation sends non-streaming JSON requests (`stream` omitted). Any truncated,
//! empty, or unparseable HTTP 200 response body — as well as a Responses payload with
//! `"status": "incomplete"` — maps to [`PluginError::Transient`] with no partial output, matching
//! the #45 partial-response contract.
//!
//! # Model ID and `#effort` suffix mapping
//!
//! Catalog identifiers use `<catalog>/<wire-model>[#<effort>]` (for example
//! `opencode/gpt-5`, `opencode-go/subq-savant-1.4-free`, or `openai/gpt-5:2026#medium`). The
//! provider strips any `#<effort>` suffix and the leading `<catalog>/` namespace before sending
//! `"model"`. Recognized effort suffixes map to `"reasoning": { "effort": "<effort>" }`:
//! - `none` -> `"none"`
//! - `minimal` -> `"minimal"`
//! - `low` -> `"low"`
//! - `medium` -> `"medium"`
//! - `high` | `max` -> `"high"`
//! - `xhigh` -> `"xhigh"`
//! - unrecognized -> `"reasoning"` omitted.

use std::time::Duration;

use plugin_api::{
    API_VERSION, BoxFuture, CatalogRow, Effect, HttpAuth, HttpMethod, HttpRequest, HttpResponse,
    Manifest, Plugin, PluginError, Provider, ProviderCtx, Request, Response, SendError, ToolCall,
    Usage, WireFormat, failure_detail_from_http, parse_retry_after, parse_should_retry,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const ID: &str = "openai-responses";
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

pub struct OpenAiResponsesProvider {
    manifest: Manifest,
}

impl OpenAiResponsesProvider {
    pub fn new() -> Self {
        OpenAiResponsesProvider {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for OpenAiResponsesProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for OpenAiResponsesProvider {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for OpenAiResponsesProvider {
    fn wire_format(&self) -> Option<WireFormat> {
        Some(WireFormat::OpenAiResponses)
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
            "openai-responses provider requires a catalog row in ProviderCtx".into(),
        ))
    })?;
    let transport = ctx.transport().ok_or_else(|| {
        SendError::new(PluginError::Config(
            "openai-responses provider requires an HttpTransport in ProviderCtx".into(),
        ))
    })?;

    let path = endpoint_path(transport.origin());
    let payload = build_request_body(row, req);
    let body = serde_json::to_vec(&payload).map_err(|e| {
        SendError::new(PluginError::Request(format!(
            "failed to serialize OpenAI Responses request: {e}"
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

/// Resolves the relative OpenAI Responses endpoint path for `origin`.
pub fn endpoint_path(origin: &str) -> &'static str {
    let trimmed = origin.trim_end_matches('/');
    if trimmed.ends_with("/inference") || trimmed.ends_with("/inference/go") {
        "/openai/v1/responses"
    } else if trimmed.ends_with("/v1") {
        "/responses"
    } else {
        "/v1/responses"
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
        "high" | "max" => Some("high"),
        "xhigh" => Some("xhigh"),
        _ => None,
    }
}

#[derive(Serialize)]
struct ResponsesRequest {
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ResponsesTool>,
    input: Vec<Value>,
}

#[derive(Serialize)]
struct ReasoningConfig {
    effort: &'static str,
}

#[derive(Serialize)]
struct ResponsesTool {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    description: String,
    parameters: Value,
}

fn build_instructions(req: &Request) -> Option<String> {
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

fn build_request_body(row: &CatalogRow, req: &Request) -> ResponsesRequest {
    let (wire_model, effort) = split_model_and_effort(&row.model);
    let mut input = vec![serde_json::json!({
        "role": "user",
        "content": req.prompt,
    })];

    for turn in &req.history {
        if !turn.assistant_text.is_empty() {
            input.push(serde_json::json!({
                "role": "assistant",
                "content": turn.assistant_text,
            }));
        }
        for call in &turn.tool_calls {
            input.push(serde_json::json!({
                "type": "function_call",
                "call_id": call.id,
                "name": call.tool,
                "arguments": call.arguments,
            }));
        }
        for outcome in &turn.tool_results {
            input.push(serde_json::json!({
                "type": "function_call_output",
                "call_id": outcome.call,
                "output": outcome.output,
            }));
        }
    }

    if req.history.is_empty() {
        for outcome in &req.tool_results {
            input.push(serde_json::json!({
                "type": "function_call_output",
                "call_id": outcome.call,
                "output": outcome.output,
            }));
        }
    }

    if let Some(repair) = &req.repair {
        if !repair.failed_answer.is_empty() {
            input.push(serde_json::json!({
                "role": "assistant",
                "content": repair.failed_answer,
            }));
        }
        input.push(serde_json::json!({
            "role": "user",
            "content": format!(
                "Your previous final answer failed validation: {}\n\nPlease correct your response and output a valid review with a valid result block.",
                repair.reason
            ),
        }));
    }

    if let Some(notice) = req.notice.as_deref().filter(|notice| !notice.is_empty()) {
        input.push(serde_json::json!({
            "role": "user",
            "content": notice,
        }));
    }

    let tools = req
        .tools
        .iter()
        .map(|tool| ResponsesTool {
            kind: "function",
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: parse_tool_schema(&tool.parameters),
        })
        .collect();

    ResponsesRequest {
        model: wire_model.to_string(),
        instructions: build_instructions(req),
        max_output_tokens: row.limits.max_output_tokens,
        reasoning: effort
            .and_then(map_reasoning_effort)
            .map(|e| ReasoningConfig { effort: e }),
        tools,
        input,
    }
}

#[derive(Deserialize)]
struct RawResponsesBody {
    status: Option<String>,
    #[serde(default)]
    output: Vec<RawOutputItem>,
    output_text: Option<String>,
    usage: Option<RawUsage>,
    error: Option<RawErrorBody>,
    incomplete_details: Option<RawIncompleteDetails>,
}

#[derive(Deserialize)]
struct RawIncompleteDetails {
    reason: Option<String>,
}

#[derive(Deserialize)]
struct RawOutputItem {
    #[serde(rename = "type")]
    kind: String,
    status: Option<String>,
    #[serde(default)]
    content: Vec<RawContentPart>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct RawContentPart {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize)]
struct RawUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    input_tokens_details: Option<RawInputDetails>,
    output_tokens_details: Option<RawOutputDetails>,
}

#[derive(Deserialize)]
struct RawInputDetails {
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct RawOutputDetails {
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

fn to_usage(raw: &RawUsage) -> Usage {
    Usage::new(raw.input_tokens, raw.output_tokens, None)
        .with_cached_input_tokens(
            raw.input_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens),
        )
        .with_reasoning_tokens(
            raw.output_tokens_details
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
            "OpenAI Responses body was not valid UTF-8".into(),
        ))
        .with_detail(failure_detail_from_http(resp, request_id.clone()))
    })?;

    if body_text.trim().is_empty() {
        return Err(SendError::new(PluginError::Transient(
            "OpenAI Responses returned an empty HTTP 200 body".into(),
        ))
        .with_detail(failure_detail_from_http(resp, request_id)));
    }

    let parsed: RawResponsesBody = serde_json::from_str(body_text).map_err(|e| {
        attach_usage(
            SendError::new(PluginError::Transient(bound_message(&format!(
                "OpenAI Responses returned a truncated or malformed JSON body: {e}"
            ))))
            .with_detail(failure_detail_from_http(resp, request_id.clone())),
            extract_fallback_usage(body_text),
        )
    })?;

    let usage = parsed.usage.as_ref().map(to_usage);

    if parsed.error.is_some() || parsed.status.as_deref() == Some("failed") {
        return Err(attach_usage(
            classify_inline_error(row, resp, parsed.error.as_ref()),
            usage,
        ));
    }

    if let Some(status) = parsed.status.as_deref()
        && status != "completed"
    {
        let message = if status == "incomplete" {
            let reason = parsed
                .incomplete_details
                .as_ref()
                .and_then(|d| d.reason.as_deref())
                .unwrap_or("unknown");
            format!("OpenAI Responses returned an incomplete response (reason: {reason})")
        } else {
            format!("OpenAI Responses returned a non-completed status: {status}")
        };
        return Err(attach_usage(
            SendError::new(PluginError::Transient(message))
                .with_detail(failure_detail_from_http(resp, request_id)),
            usage,
        ));
    }

    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    for item in parsed.output {
        match item.kind.as_str() {
            "message" => {
                for part in item.content {
                    if matches!(part.kind.as_deref(), None | Some("output_text" | "text"))
                        && let Some(text) = part.text
                        && !text.is_empty()
                    {
                        text_parts.push(text);
                    }
                }
            }
            "function_call" => {
                if let Some(item_status) = item.status.as_deref()
                    && item_status != "completed"
                {
                    return Err(attach_usage(
                        SendError::new(PluginError::Transient(format!(
                            "OpenAI Responses function_call item had non-completed status: {item_status}"
                        )))
                        .with_detail(failure_detail_from_http(resp, request_id)),
                        usage,
                    ));
                }
                let Some(id) = item.call_id.filter(|s| !s.is_empty()) else {
                    return Err(attach_usage(
                        SendError::new(PluginError::Transient(
                            "OpenAI Responses function_call item lacked a call_id".into(),
                        ))
                        .with_detail(failure_detail_from_http(resp, request_id)),
                        usage,
                    ));
                };
                let Some(name) = item.name.filter(|s| !s.is_empty()) else {
                    return Err(attach_usage(
                        SendError::new(PluginError::Transient(
                            "OpenAI Responses function_call item lacked a name".into(),
                        ))
                        .with_detail(failure_detail_from_http(resp, request_id)),
                        usage,
                    ));
                };
                let Some(arguments) = item.arguments else {
                    return Err(attach_usage(
                        SendError::new(PluginError::Transient(
                            "OpenAI Responses function_call item lacked arguments".into(),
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
                            "OpenAI Responses function_call item had incomplete or non-object JSON arguments"
                                .into(),
                        ))
                        .with_detail(failure_detail_from_http(resp, request_id)),
                        usage,
                    ));
                }
                tool_calls.push(ToolCall::new(id, name, arguments));
            }
            _ => {}
        }
    }

    let text = if !text_parts.is_empty() {
        text_parts.join("\n")
    } else {
        parsed.output_text.unwrap_or_default()
    };

    let mut response = Response::new(text);
    if !tool_calls.is_empty() {
        response = response.with_tool_calls(tool_calls);
    }
    if let Some(u) = usage {
        response = response.with_usage(u);
    }
    Ok(response)
}

fn classify_inline_error(
    row: &CatalogRow,
    resp: &HttpResponse,
    err: Option<&RawErrorBody>,
) -> SendError {
    let code = err
        .and_then(|e| e.code.as_deref())
        .filter(|s| !s.is_empty());
    let kind = err
        .and_then(|e| e.kind.as_deref())
        .filter(|s| !s.is_empty());
    let provider_code = code.or(kind);
    let message = bound_message(
        err.and_then(|e| e.message.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("OpenAI Responses returned a failed response"),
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
        .unwrap_or_else(|| format!("OpenAI Responses request failed with HTTP {}", resp.status));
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
        let provider = OpenAiResponsesProvider::new();
        assert_eq!(provider.manifest().id, ID);
        assert_eq!(provider.manifest().api, API_VERSION);
        assert!(provider.manifest().effects.is_empty());
        assert_eq!(provider.wire_format(), Some(WireFormat::OpenAiResponses));
    }

    #[test]
    fn splits_catalog_prefix_and_effort_suffix() {
        assert_eq!(
            split_model_and_effort("openai/gpt-5:2026#medium"),
            ("gpt-5:2026", Some("medium"))
        );
        assert_eq!(
            split_model_and_effort("opencode-go/muse-ember-1.1-free"),
            ("muse-ember-1.1-free", None)
        );
    }

    #[test]
    fn resolves_endpoint_paths_for_native_opencode_and_v1_origins() {
        assert_eq!(endpoint_path("https://api.openai.com"), "/v1/responses");
        assert_eq!(endpoint_path("https://api.openai.com/v1"), "/responses");
        assert_eq!(
            endpoint_path("https://opencode.ai/inference"),
            "/openai/v1/responses"
        );
        assert_eq!(
            endpoint_path("https://opencode.ai/inference/go"),
            "/openai/v1/responses"
        );
    }

    #[test]
    fn renders_notice_as_a_trailing_user_message_without_changing_input_0() {
        let row = CatalogRow::new(
            "openai/gpt-5",
            WireFormat::OpenAiResponses,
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
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"], "Review this PR.");
        let last = input.last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], "wrap up");
    }
}
