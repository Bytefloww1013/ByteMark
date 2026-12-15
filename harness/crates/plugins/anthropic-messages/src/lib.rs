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
//! effort suffixes enable Anthropic adaptive thinking with `output_config.effort`:
//! - `low` -> `thinking: { type: "adaptive" }`, `output_config: { effort: "low" }`
//! - `medium` -> `thinking: { type: "adaptive" }`, `output_config: { effort: "medium" }`
//! - `high` -> `thinking: { type: "adaptive" }`, `output_config: { effort: "high" }`
//! - `xhigh` -> `thinking: { type: "adaptive" }`, `output_config: { effort: "xhigh" }`
//! - `max` -> `thinking: { type: "adaptive" }`, `output_config: { effort: "max" }`
//! - `none` | `minimal`, absent, or unrecognized -> both `thinking` and `output_config` omitted.
//!
//! When adaptive thinking is active and `max_output_tokens` is unset, `max_tokens` is bumped to
//! at least `20480` because thinking tokens count toward `max_tokens`. When `max_output_tokens`
//! is configured on the catalog row, that cap is respected directly.
//!
//! # Multi-turn thinking blocks and prompt caching
//!
//! `thinking` (including `signature`) and `redacted_thinking` assistant content blocks are
//! preserved verbatim through [`Response::provider_blocks`] / [`plugin_api::PriorTurn::provider_blocks`]
//! and replayed ahead of `text` and `tool_use` blocks on subsequent turns. Requests attach up to
//! three ephemeral `cache_control` breakpoints (system prompt, last tool definition, and the last
//! content block of the latest user turn), staying within Anthropic's four-breakpoint limit.

use std::time::Duration;

use plugin_api::{
    API_VERSION, BoxFuture, CatalogRow, Effect, HttpAuth, HttpMethod, HttpRequest, HttpResponse,
    Manifest, Plugin, PluginError, Provider, ProviderCtx, Request, Response, SendError, ToolCall,
    ToolStatus, Usage, WireFormat, failure_detail_from_http, parse_retry_after, parse_should_retry,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const ID: &str = "anthropic-messages";
pub const EFFECTS: &[Effect] = &[];
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u64 = 8192;
const ADAPTIVE_THINKING_MIN_MAX_TOKENS: u64 = 20480;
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

fn adaptive_effort(effort: &str) -> Option<&'static str> {
    match effort.to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

#[derive(Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<SystemTextBlock>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool>,
    messages: Vec<AnthropicMessage>,
}

#[derive(Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

impl CacheControl {
    const fn ephemeral() -> Self {
        CacheControl { kind: "ephemeral" }
    }
}

#[derive(Serialize)]
struct SystemTextBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
    cache_control: CacheControl,
}

#[derive(Serialize)]
struct ThinkingConfig {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct OutputConfig {
    effort: &'static str,
}

#[derive(Serialize)]
struct AnthropicTool {
    name: String,
    description: String,
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
struct AnthropicMessage {
    role: &'static str,
    content: Value,
}

fn build_system(req: &Request) -> Option<Vec<SystemTextBlock>> {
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
        Some(vec![SystemTextBlock {
            kind: "text",
            text: parts.join("\n\n"),
            cache_control: CacheControl::ephemeral(),
        }])
    }
}

fn is_cacheable_block(block: &Map<String, Value>) -> bool {
    if block.get("type").and_then(Value::as_str) == Some("text") {
        return block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty());
    }
    true
}

fn append_trailing_notice(messages: &mut Vec<AnthropicMessage>, notice: &str) {
    let Some(index) = messages.iter().rposition(|message| message.role == "user") else {
        messages.push(AnthropicMessage {
            role: "user",
            content: Value::String(notice.to_string()),
        });
        return;
    };
    if index == 0 {
        // Keep the initial prompt message unchanged so its cached prefix stays valid.
        messages.push(AnthropicMessage {
            role: "user",
            content: serde_json::json!([{ "type": "text", "text": notice }]),
        });
        return;
    }
    let block = serde_json::json!({ "type": "text", "text": notice });
    let content = std::mem::replace(&mut messages[index].content, Value::Null);
    messages[index].content = match content {
        Value::Array(mut blocks) => {
            blocks.push(block);
            Value::Array(blocks)
        }
        Value::String(text) => serde_json::json!([
            { "type": "text", "text": text },
            block,
        ]),
        other => Value::Array(vec![other, block]),
    };
}

fn attach_last_user_cache_control(messages: &mut [AnthropicMessage]) {
    let Some(last_user) = messages.iter_mut().rev().find(|m| m.role == "user") else {
        return;
    };
    let cache_control = serde_json::json!({ "type": "ephemeral" });
    match &mut last_user.content {
        Value::Array(blocks) => {
            if let Some(Value::Object(block)) = blocks
                .iter_mut()
                .rev()
                .find(|entry| matches!(entry, Value::Object(map) if is_cacheable_block(map)))
            {
                block.insert("cache_control".to_string(), cache_control);
            }
        }
        Value::String(text) => {
            if text.trim().is_empty() {
                return;
            }
            let owned = std::mem::take(text);
            last_user.content = serde_json::json!([{
                "type": "text",
                "text": owned,
                "cache_control": cache_control,
            }]);
        }
        _ => {}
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

fn thinking_blocks(raw_blocks: &[String]) -> Vec<Value> {
    let mut blocks = Vec::new();
    for raw_block in raw_blocks {
        if let Ok(obj @ Value::Object(_)) = serde_json::from_str::<Value>(raw_block)
            && matches!(
                obj.get("type").and_then(Value::as_str),
                Some("thinking" | "redacted_thinking")
            )
        {
            blocks.push(obj);
        }
    }
    blocks
}

fn build_request_body(row: &CatalogRow, req: &Request) -> AnthropicRequest {
    let (wire_model, effort) = split_model_and_effort(&row.model);
    let (thinking, output_config) = match effort.and_then(adaptive_effort) {
        Some(level) => (
            Some(ThinkingConfig { kind: "adaptive" }),
            Some(OutputConfig { effort: level }),
        ),
        None => (None, None),
    };
    let max_tokens = match row.limits.max_output_tokens {
        Some(cap) => cap,
        None if thinking.is_some() => DEFAULT_MAX_TOKENS.max(ADAPTIVE_THINKING_MIN_MAX_TOKENS),
        None => DEFAULT_MAX_TOKENS,
    };

    let mut messages = vec![AnthropicMessage {
        role: "user",
        content: serde_json::json!([{
            "type": "text",
            "text": req.prompt.clone(),
        }]),
    }];

    for turn in &req.history {
        let mut assistant_blocks = thinking_blocks(&turn.provider_blocks);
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
            let mut assistant_blocks = thinking_blocks(&repair.provider_blocks);
            if assistant_blocks.is_empty() {
                messages.push(AnthropicMessage {
                    role: "assistant",
                    content: Value::String(repair.failed_answer.clone()),
                });
            } else {
                assistant_blocks.push(serde_json::json!({
                    "type": "text",
                    "text": repair.failed_answer,
                }));
                messages.push(AnthropicMessage {
                    role: "assistant",
                    content: Value::Array(assistant_blocks),
                });
            }
        }
        messages.push(AnthropicMessage {
            role: "user",
            content: Value::String(format!(
                "Your previous final answer failed validation: {}\n\nPlease correct your response and output a valid review with a valid result block.",
                repair.reason
            )),
        });
    }

    // Mark the cache breakpoint before the notice, so the next turn can reuse this prefix.
    attach_last_user_cache_control(&mut messages);

    if let Some(notice) = req.notice.as_deref().filter(|notice| !notice.is_empty()) {
        append_trailing_notice(&mut messages, notice);
    }

    let mut tools: Vec<AnthropicTool> = req
        .tools
        .iter()
        .map(|tool| AnthropicTool {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: parse_tool_schema(&tool.parameters),
            cache_control: None,
        })
        .collect();
    if let Some(last_tool) = tools.last_mut() {
        last_tool.cache_control = Some(CacheControl::ephemeral());
    }

    AnthropicRequest {
        model: wire_model.to_string(),
        max_tokens,
        system: build_system(req),
        thinking,
        output_config,
        tools,
        messages,
    }
}

#[derive(Deserialize)]
struct RawAnthropicResponse {
    #[serde(rename = "type")]
    kind: Option<String>,
    stop_reason: Option<String>,
    #[serde(default)]
    content: Vec<Value>,
    usage: Option<RawUsage>,
    error: Option<RawErrorBody>,
    request_id: Option<String>,
}

#[derive(Deserialize)]
struct RawUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}

fn to_usage(raw: &RawUsage) -> Usage {
    let total_input = if raw.input_tokens.is_some()
        || raw.cache_creation_input_tokens.is_some()
        || raw.cache_read_input_tokens.is_some()
    {
        Some(
            raw.input_tokens
                .unwrap_or(0)
                .saturating_add(raw.cache_creation_input_tokens.unwrap_or(0))
                .saturating_add(raw.cache_read_input_tokens.unwrap_or(0)),
        )
    } else {
        None
    };
    Usage::new(total_input, raw.output_tokens, None)
        .with_cached_input_tokens(raw.cache_read_input_tokens)
        .with_cache_creation_input_tokens(raw.cache_creation_input_tokens)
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
        SendError::new(PluginError::Transient(
            "Anthropic Messages response body was not valid UTF-8".into(),
        ))
        .with_detail(failure_detail_from_http(resp, request_id.clone()))
    })?;

    if body_text.trim().is_empty() {
        return Err(SendError::new(PluginError::Transient(
            "Anthropic Messages returned an empty HTTP 200 body".into(),
        ))
        .with_detail(failure_detail_from_http(resp, request_id)));
    }

    let parsed: RawAnthropicResponse = serde_json::from_str(body_text).map_err(|e| {
        attach_usage(
            SendError::new(PluginError::Transient(bound_message(&format!(
                "Anthropic Messages returned a truncated or malformed JSON body: {e}"
            ))))
            .with_detail(failure_detail_from_http(resp, request_id.clone())),
            extract_fallback_usage(body_text),
        )
    })?;

    let request_id = extract_request_id(resp, parsed.request_id.as_deref());
    let usage = parsed.usage.as_ref().map(to_usage);

    if parsed.kind.as_deref() == Some("error") || parsed.error.is_some() {
        return Err(attach_usage(
            classify_inline_error(
                row,
                resp,
                parsed.error.as_ref(),
                parsed.request_id.as_deref(),
            ),
            usage,
        ));
    }

    if parsed.stop_reason.as_deref() == Some("max_tokens") {
        return Err(attach_usage(
            SendError::new(PluginError::Transient(
                "Anthropic Messages response was truncated (stop_reason: max_tokens)".into(),
            ))
            .with_detail(failure_detail_from_http(resp, request_id)),
            usage,
        ));
    }

    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut provider_blocks = Vec::new();
    for block in parsed.content {
        let Some(kind) = block.get("type").and_then(Value::as_str) else {
            continue;
        };
        match kind {
            "thinking" | "redacted_thinking" => {
                let raw = serde_json::to_string(&block).map_err(|_| {
                    attach_usage(
                        SendError::new(PluginError::Transient(
                            "Anthropic Messages thinking block could not be serialized".into(),
                        ))
                        .with_detail(failure_detail_from_http(resp, request_id.clone())),
                        usage.clone(),
                    )
                })?;
                provider_blocks.push(raw);
            }
            "text" => {
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    text_parts.push(text.to_string());
                }
            }
            "tool_use" => {
                let Some(id) = block
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(attach_usage(
                        SendError::new(PluginError::Transient(
                            "Anthropic Messages tool_use block lacked an id".into(),
                        ))
                        .with_detail(failure_detail_from_http(resp, request_id)),
                        usage,
                    ));
                };
                let Some(name) = block
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(attach_usage(
                        SendError::new(PluginError::Transient(
                            "Anthropic Messages tool_use block lacked a name".into(),
                        ))
                        .with_detail(failure_detail_from_http(resp, request_id)),
                        usage,
                    ));
                };
                let Some(input @ Value::Object(_)) = block.get("input") else {
                    return Err(attach_usage(
                        SendError::new(PluginError::Transient(
                            "Anthropic Messages tool_use block lacked a complete object input"
                                .into(),
                        ))
                        .with_detail(failure_detail_from_http(resp, request_id)),
                        usage,
                    ));
                };
                let args = serde_json::to_string(input).map_err(|_| {
                    attach_usage(
                        SendError::new(PluginError::Transient(
                            "Anthropic Messages tool_use input could not be serialized".into(),
                        ))
                        .with_detail(failure_detail_from_http(resp, request_id.clone())),
                        usage.clone(),
                    )
                })?;
                tool_calls.push(ToolCall::new(id, name, args));
            }
            _ => {}
        }
    }

    let mut response = Response::new(text_parts.join("\n"));
    if !tool_calls.is_empty() {
        response = response.with_tool_calls(tool_calls);
    }
    if !provider_blocks.is_empty() {
        response = response.with_provider_blocks(provider_blocks);
    }
    if let Some(usage) = usage {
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
    let mut detail = failure_detail_from_http(resp, extract_request_id(resp, body_req_id));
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

fn extract_request_id(resp: &HttpResponse, body_id: Option<&str>) -> Option<String> {
    resp.header("request-id")
        .or_else(|| resp.header("x-request-id"))
        .or(body_id)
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
    use plugin_api::RepairFeedback;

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

    fn count_cache_control(value: &Value) -> usize {
        match value {
            Value::Object(map) => {
                let here = usize::from(map.contains_key("cache_control"));
                here + map.values().map(count_cache_control).sum::<usize>()
            }
            Value::Array(items) => items.iter().map(count_cache_control).sum(),
            _ => 0,
        }
    }

    #[test]
    fn maps_recognized_effort_suffixes_to_adaptive_thinking_and_output_config() {
        for (suffix, expected_effort) in [
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("HIGH", "high"),
            ("xhigh", "xhigh"),
            ("max", "max"),
        ] {
            let row = CatalogRow::new(
                format!("anthropic/claude-sonnet-5-5#{suffix}"),
                WireFormat::AnthropicMessages,
                "https://api.anthropic.com",
            );
            let body = serde_json::to_value(build_request_body(&row, &Request::new("hi"))).unwrap();
            assert_eq!(body["model"], "claude-sonnet-5-5", "suffix={suffix}");
            assert_eq!(
                body["thinking"],
                serde_json::json!({ "type": "adaptive" }),
                "suffix={suffix}"
            );
            assert!(
                body["thinking"].get("budget_tokens").is_none(),
                "suffix={suffix}"
            );
            assert_eq!(
                body["output_config"],
                serde_json::json!({ "effort": expected_effort }),
                "suffix={suffix}"
            );
            assert!(
                body["max_tokens"].as_u64().unwrap() >= ADAPTIVE_THINKING_MIN_MAX_TOKENS,
                "suffix={suffix}: max_tokens={}",
                body["max_tokens"]
            );
        }

        // Respects explicit max_output_tokens cap directly without disabling adaptive thinking.
        for cap in [1024u64, 4096, 32768] {
            let row = CatalogRow::new(
                "anthropic/claude-sonnet-5-5#high",
                WireFormat::AnthropicMessages,
                "https://api.anthropic.com",
            )
            .with_limits(plugin_api::ModelLimits::new().with_max_output_tokens(cap));
            let body = serde_json::to_value(build_request_body(&row, &Request::new("hi"))).unwrap();
            assert_eq!(body["max_tokens"], cap);
            assert_eq!(body["thinking"], serde_json::json!({ "type": "adaptive" }));
            assert_eq!(
                body["output_config"],
                serde_json::json!({ "effort": "high" })
            );
        }
    }

    #[test]
    fn omits_thinking_and_output_config_for_none_minimal_unrecognized_or_absent_effort() {
        for model in [
            "anthropic/claude-sonnet-5-5",
            "anthropic/claude-sonnet-5-5#none",
            "anthropic/claude-sonnet-5-5#minimal",
            "anthropic/claude-sonnet-5-5#MINIMAL",
            "anthropic/claude-sonnet-5-5#bogus",
        ] {
            let row = CatalogRow::new(
                model,
                WireFormat::AnthropicMessages,
                "https://api.anthropic.com",
            );
            let body = serde_json::to_value(build_request_body(&row, &Request::new("hi"))).unwrap();
            assert!(body.get("thinking").is_none(), "model={model}");
            assert!(body.get("output_config").is_none(), "model={model}");
            assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS, "model={model}");
        }
    }

    #[test]
    fn round_trips_thinking_and_redacted_thinking_blocks_verbatim_before_text_and_tool_use() {
        let row = CatalogRow::new(
            "anthropic/claude-sonnet-5-5#high",
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com",
        );
        let raw_resp = br#"{
            "id": "msg_think_1",
            "type": "message",
            "role": "assistant",
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "thinking",
                    "thinking": "Let me verify the lock ordering.",
                    "signature": "sig_12345_exact",
                    "extra_meta": "keep-me"
                },
                {
                    "type": "redacted_thinking",
                    "data": "EpAB_opaque_redacted_payload"
                },
                {
                    "type": "text",
                    "text": "Checking src/lib.rs."
                },
                {
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "read",
                    "input": { "path": "src/lib.rs" }
                }
            ],
            "usage": { "input_tokens": 100, "output_tokens": 50 }
        }"#;
        let parsed =
            parse_http_response(&row, &HttpResponse::new(200, vec![], raw_resp.to_vec())).unwrap();
        assert_eq!(parsed.provider_blocks.len(), 2);
        assert_eq!(parsed.text, "Checking src/lib.rs.");
        assert_eq!(parsed.tool_calls.len(), 1);

        let mut provider_blocks = parsed.provider_blocks.clone();
        // Defensively ensure malformed and non-object strings are silently skipped.
        provider_blocks.push("not-json".to_string());
        provider_blocks.push("123".to_string());
        provider_blocks.push(r#"["array"]"#.to_string());
        provider_blocks.push(r#"{"type":"reasoning","id":"rs_1"}"#.to_string());
        provider_blocks.push(r#"{"foo":"bar"}"#.to_string());

        let next_req = Request::new("Review this PR.").with_history(vec![
            plugin_api::PriorTurn::new(
                parsed.text,
                parsed.tool_calls,
                vec![plugin_api::ToolOutcome::new(
                    "toolu_1",
                    ToolStatus::Ok,
                    "fn main() {}",
                )],
            )
            .with_provider_blocks(provider_blocks),
        ]);

        let body = serde_json::to_value(build_request_body(&row, &next_req)).unwrap();
        let assistant_content = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant_content.len(), 4, "{body}");
        assert_eq!(assistant_content[0]["type"], "thinking");
        assert_eq!(
            assistant_content[0]["thinking"],
            "Let me verify the lock ordering."
        );
        assert_eq!(assistant_content[0]["signature"], "sig_12345_exact");
        assert_eq!(assistant_content[0]["extra_meta"], "keep-me");
        assert_eq!(assistant_content[1]["type"], "redacted_thinking");
        assert_eq!(assistant_content[1]["data"], "EpAB_opaque_redacted_payload");
        assert_eq!(assistant_content[2]["type"], "text");
        assert_eq!(assistant_content[2]["text"], "Checking src/lib.rs.");
        assert_eq!(assistant_content[3]["type"], "tool_use");
        assert_eq!(assistant_content[3]["id"], "toolu_1");
    }

    #[test]
    fn emits_ephemeral_cache_control_breakpoints_within_limit_on_turn_one_and_multi_turn() {
        let row = CatalogRow::new(
            "anthropic/claude-sonnet-5-5#high",
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com",
        );
        let tools = vec![
            plugin_api::ToolDefinition::new("read", "Read file", r#"{"type":"object"}"#),
            plugin_api::ToolDefinition::new("grep", "Search text", r#"{"type":"object"}"#),
        ];

        // Turn 1: system + 2 tools + initial user prompt -> 3 breakpoints total.
        let req1 = Request::new("Review PR")
            .with_system_prompt("System instructions")
            .with_tools(tools.clone());
        let body1 = serde_json::to_value(build_request_body(&row, &req1)).unwrap();
        assert_eq!(count_cache_control(&body1), 3, "{body1}");
        assert_eq!(
            body1["system"],
            serde_json::json!([{
                "type": "text",
                "text": "System instructions",
                "cache_control": { "type": "ephemeral" }
            }])
        );
        assert!(body1["tools"][0].get("cache_control").is_none());
        assert_eq!(
            body1["tools"][1]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
        assert_eq!(
            body1["messages"][0]["content"],
            serde_json::json!([{
                "type": "text",
                "text": "Review PR",
                "cache_control": { "type": "ephemeral" }
            }])
        );

        // Multi-turn: 2 prior turns with multiple tool results -> still <= 3 breakpoints total,
        // only on system, last tool, and last tool_result of the latest user turn.
        let req3 = Request::new("Review PR")
            .with_system_prompt("System instructions")
            .with_tools(tools)
            .with_history(vec![
                plugin_api::PriorTurn::new(
                    "Step 1",
                    vec![ToolCall::new("t1", "read", r#"{"path":"a.rs"}"#)],
                    vec![plugin_api::ToolOutcome::new("t1", ToolStatus::Ok, "a")],
                ),
                plugin_api::PriorTurn::new(
                    "Step 2",
                    vec![
                        ToolCall::new("t2", "read", r#"{"path":"b.rs"}"#),
                        ToolCall::new("t3", "grep", r#"{"pattern":"foo"}"#),
                    ],
                    vec![
                        plugin_api::ToolOutcome::new("t2", ToolStatus::Ok, "b"),
                        plugin_api::ToolOutcome::new("t3", ToolStatus::Ok, "c"),
                    ],
                ),
            ]);
        let body3 = serde_json::to_value(build_request_body(&row, &req3)).unwrap();
        assert_eq!(count_cache_control(&body3), 3, "{body3}");
        // Initial user prompt and earlier tool_result turn must NOT have cache_control.
        assert_eq!(
            body3["messages"][0]["content"],
            serde_json::json!([{ "type": "text", "text": "Review PR" }])
        );
        assert!(
            body3["messages"][2]["content"][0]
                .get("cache_control")
                .is_none()
        );
        // Only the last tool_result of the latest user turn has cache_control.
        assert!(
            body3["messages"][4]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            body3["messages"][4]["content"][1]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
    }

    #[test]
    fn repair_replays_thinking_and_redacted_thinking_blocks_before_the_failed_answer() {
        let row = CatalogRow::new(
            "anthropic/claude-sonnet-5-5#high",
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com",
        );
        let req = Request::new("Review this PR.").with_repair(
            RepairFeedback::new("## Summary\nMissing block.", "missing result block")
                .with_provider_blocks(vec![
                    r#"{"type":"thinking","thinking":"Check the lock order.","signature":"sig_exact","extra":"keep"}"#.to_string(),
                    r#"{"type":"redacted_thinking","data":"opaque_payload"}"#.to_string(),
                    "not-json".to_string(),
                    r#"{"type":"reasoning","id":"rs_1"}"#.to_string(),
                ]),
        );
        let body = serde_json::to_value(build_request_body(&row, &req)).unwrap();
        assert_eq!(body["thinking"], serde_json::json!({ "type": "adaptive" }));
        assert_eq!(
            body["output_config"],
            serde_json::json!({ "effort": "high" })
        );
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "{body}");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        let blocks = messages[1]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 3, "{body}");
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "Check the lock order.");
        assert_eq!(blocks[0]["signature"], "sig_exact");
        assert_eq!(blocks[0]["extra"], "keep");
        assert_eq!(blocks[1]["type"], "redacted_thinking");
        assert_eq!(blocks[1]["data"], "opaque_payload");
        assert_eq!(blocks[2]["type"], "text");
        assert_eq!(blocks[2]["text"], "## Summary\nMissing block.");
        assert_eq!(messages[2]["role"], "user");
        assert!(
            messages[2]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("missing result block")
        );
    }

    #[test]
    fn repair_with_no_failed_answer_never_sends_a_thinking_only_assistant_message() {
        let row = CatalogRow::new(
            "anthropic/claude-sonnet-5-5#high",
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com",
        );
        let req = Request::new("Review this PR.").with_repair(
            RepairFeedback::new("", "missing result block").with_provider_blocks(vec![
                r#"{"type":"thinking","thinking":"Only thinking.","signature":"sig_1"}"#
                    .to_string(),
                r#"{"type":"redacted_thinking","data":"opaque"}"#.to_string(),
            ]),
        );
        let body = serde_json::to_value(build_request_body(&row, &req)).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2, "{body}");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "user");
        assert!(
            messages[1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("missing result block")
        );
    }

    #[test]
    fn omits_cache_control_on_empty_or_whitespace_user_prompt() {
        let row = CatalogRow::new(
            "anthropic/claude-sonnet-5-5#high",
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com",
        );
        for prompt in ["", "   \n\t  "] {
            let req = Request::new(prompt).with_system_prompt("System instructions");
            let body = serde_json::to_value(build_request_body(&row, &req)).unwrap();
            assert_eq!(count_cache_control(&body), 1, "{body}");
            assert_eq!(
                body["messages"][0]["content"],
                serde_json::json!([{ "type": "text", "text": prompt }])
            );
        }
    }
}
