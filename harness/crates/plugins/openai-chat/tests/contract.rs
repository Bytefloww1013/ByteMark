//! Recorded-response contract tests for `plugin-openai-chat` (no network I/O).

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use plugin_api::{
    BoxFuture, CatalogRow, HttpAuth, HttpMethod, HttpRequest, HttpResponse, HttpTransport,
    ModelLimits, PluginError, PriorTurn, Provider, ProviderCtx, RepairFeedback, Request, Skill,
    Source, ToolDefinition, ToolOutcome, ToolStatus, WireFormat,
};
use plugin_openai_chat::OpenAiChatProvider;
use serde_json::Value;

fn block_now<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("contract test future yielded Pending"),
    }
}

struct MockTransport {
    origin: String,
    responses: Mutex<VecDeque<Result<HttpResponse, PluginError>>>,
    recorded: Mutex<Vec<HttpRequest>>,
}

impl MockTransport {
    fn new(origin: &str, responses: Vec<Result<HttpResponse, PluginError>>) -> Arc<Self> {
        Arc::new(MockTransport {
            origin: origin.to_string(),
            responses: Mutex::new(VecDeque::from(responses)),
            recorded: Mutex::new(Vec::new()),
        })
    }

    fn take_requests(&self) -> Vec<HttpRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl HttpTransport for MockTransport {
    fn origin(&self) -> &str {
        &self.origin
    }

    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, PluginError>> {
        self.recorded.lock().unwrap().push(request);
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(PluginError::Transient("unexpected extra request".into())));
        Box::pin(async move { next })
    }
}

fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("failed to read {path}: {e}"))
}

fn row(model: &str, origin: &str) -> CatalogRow {
    CatalogRow::new(model, WireFormat::OpenAiChat, origin)
}

#[test]
fn success_parses_text_usage_effort_and_sends_bearer_auth() {
    let transport = MockTransport::new(
        "https://opencode.ai/inference",
        vec![Ok(HttpResponse::new(
            200,
            vec![("x-request-id".into(), "req_chat_ok".into())],
            fixture("success_text.json"),
        ))],
    );
    let provider = OpenAiChatProvider::new();
    let ctx = ProviderCtx::new()
        .with_model(
            row("opencode/glm-5.3#high", "https://opencode.ai/inference")
                .with_limits(ModelLimits::new().with_max_output_tokens(4096)),
        )
        .with_remaining_budget(Duration::from_secs(60))
        .with_transport(transport.clone());

    let req = Request::new("Review this diff.")
        .with_system_prompt("Be concise.")
        .with_skills(vec![Skill::new(
            "default",
            "rust",
            Source::BuiltIn,
            "Check unwrap usage.",
        )])
        .with_tools(vec![ToolDefinition::new(
            "read",
            "Read a file.",
            r#"{"type":"object","properties":{"path":{"type":"string"}}}"#,
        )]);

    let resp = block_now(provider.send(&ctx, &req)).unwrap();
    assert!(resp.text.contains("## Summary\nAll good."));
    let usage = resp.usage.expect("usage present");
    assert_eq!(usage.input_tokens, Some(1150));
    assert_eq!(usage.output_tokens, Some(92));
    assert_eq!(usage.cached_input_tokens, Some(400));
    assert_eq!(usage.reasoning_tokens, Some(24));

    let sent = transport.take_requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, HttpMethod::Post);
    assert_eq!(sent[0].path, "/openai/v1/chat/completions");
    assert_eq!(sent[0].auth, HttpAuth::Bearer);
    assert_eq!(sent[0].timeout, Some(Duration::from_secs(60)));

    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["model"], "glm-5.3");
    assert_eq!(body["max_tokens"], 4096);
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "read");
    assert_eq!(body["messages"][0]["role"], "system");
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Be concise.")
    );
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Check unwrap usage.")
    );
    assert_eq!(body["messages"][1]["role"], "user");
    assert_eq!(body["messages"][1]["content"], "Review this diff.");
}

#[test]
fn parses_tool_calls_and_serializes_multi_turn_history_and_repair_feedback() {
    let transport = MockTransport::new(
        "https://opencode.ai/inference/go",
        vec![
            Ok(HttpResponse::new(200, vec![], fixture("tool_call.json"))),
            Ok(HttpResponse::new(200, vec![], fixture("success_text.json"))),
        ],
    );
    let provider = OpenAiChatProvider::new();
    let model = row("opencode-go/glm-5.3", "https://opencode.ai/inference/go")
        .with_limits(ModelLimits::new().with_quirks(["requires-session-header"]));
    let ctx = ProviderCtx::new()
        .with_model(model)
        .with_session_id("go-session-42")
        .with_transport(transport.clone());

    let turn1 = block_now(provider.send(&ctx, &Request::new("Check main.rs"))).unwrap();
    assert!(turn1.text.is_empty());
    assert_eq!(turn1.tool_calls.len(), 1);
    assert_eq!(turn1.tool_calls[0].id, "call_read_1");
    assert_eq!(turn1.tool_calls[0].tool, "read");
    assert_eq!(turn1.tool_calls[0].arguments, "{\"path\":\"src/main.rs\"}");

    let outcome = ToolOutcome::new("call_read_1", ToolStatus::Ok, "fn main() {}");
    let req2 = Request::new("Check main.rs")
        .with_history(vec![PriorTurn::new(
            turn1.text.clone(),
            turn1.tool_calls.clone(),
            vec![outcome.clone()],
        )])
        .with_tool_results(vec![outcome])
        .with_repair(RepairFeedback::new(
            "bad output",
            "schema validation failed: merge_risk out of range",
        ));

    block_now(provider.send(&ctx, &req2)).unwrap();
    let sent = transport.take_requests();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].path, "/openai/v1/chat/completions");
    assert!(
        sent[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-opencode-session" && v == "go-session-42")
    );

    let body2: Value = serde_json::from_slice(&sent[1].body).unwrap();
    let msgs = body2["messages"].as_array().unwrap();
    // user prompt, assistant tool_calls, tool outcome (no duplicate), assistant failed, user repair
    assert_eq!(msgs.len(), 5, "{body2}");
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["tool_calls"][0]["id"], "call_read_1");
    assert_eq!(msgs[2]["role"], "tool");
    assert_eq!(msgs[2]["tool_call_id"], "call_read_1");
    assert_eq!(msgs[3]["role"], "assistant");
    assert_eq!(msgs[3]["content"], "bad output");
    assert_eq!(msgs[4]["role"], "user");
    assert!(
        msgs[4]["content"]
            .as_str()
            .unwrap()
            .contains("merge_risk out of range")
    );
}

#[test]
fn maps_error_fixtures_headers_quota_codes_and_truncated_body_to_45_classes() {
    let provider = OpenAiChatProvider::new();

    // 1. 401 -> Auth
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            401,
            vec![("x-request-id".into(), "req_401".into())],
            fixture("error_401_auth.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Auth(_)), "{err:?}");
    let detail = err.detail().unwrap();
    assert_eq!(detail.status, Some(401));
    assert_eq!(detail.provider_code.as_deref(), Some("invalid_api_key"));
    assert_eq!(detail.request_id.as_deref(), Some("req_401"));

    // 2. 429 rate-limit with retry-after 5s -> Transient
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![("Retry-After".into(), "5".into())],
            fixture("error_429_rate_limit.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(
        err.detail().unwrap().retry_after,
        Some(Duration::from_secs(5))
    );

    // 3. 429 OpenCode FreeUsageLimitError with retry-after 73574 -> Quota
    let transport = MockTransport::new(
        "https://opencode.ai/inference",
        vec![Ok(HttpResponse::new(
            429,
            vec![("retry-after".into(), "73574".into())],
            fixture("error_429_quota.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(
            row("opencode/big-pickle", "https://opencode.ai/inference")
                .with_quota_codes(["FreeUsageLimitError"]),
        )
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    let detail = err.detail().unwrap();
    assert_eq!(detail.status, Some(429));
    assert_eq!(detail.provider_code.as_deref(), Some("FreeUsageLimitError"));
    assert_eq!(detail.retry_after, Some(Duration::from_secs(73574)));

    // 4. 503 -> Transient
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            503,
            vec![("x-should-retry".into(), "false".into())],
            fixture("error_503_transient.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(err.detail().unwrap().status, Some(503));
    assert_eq!(err.detail().unwrap().should_retry, Some(false));

    // 5. 400 -> Request
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            400,
            vec![],
            fixture("error_400_request.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Request(_)), "{err:?}");
    assert_eq!(
        err.detail().unwrap().provider_code.as_deref(),
        Some("context_length_exceeded")
    );

    // 6. Truncated HTTP 200 JSON -> Transient with no partial output
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![],
            fixture("truncated_body.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(err.detail().unwrap().status, Some(200));

    // 7. Custom catalog quota code overrides 429 into Quota
    let transport = MockTransport::new(
        "https://api.example.test/v1",
        vec![Ok(HttpResponse::new(
            429,
            vec![],
            br#"{"error":{"code":"custom_monthly_cap","message":"Monthly spend reached."}}"#
                .to_vec(),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(
            row("custom/my-model", "https://api.example.test/v1")
                .with_quota_codes(["custom_monthly_cap"]),
        )
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    assert_eq!(
        err.detail().unwrap().provider_code.as_deref(),
        Some("custom_monthly_cap")
    );
    assert!(err.detail().unwrap().known_quota);
}

#[test]
fn discards_incomplete_tool_calls_preserves_http_200_retry_headers_and_handles_overflow() {
    let provider = OpenAiChatProvider::new();

    // 1. finish_reason=length with a valid first tool call and incomplete second tool call -> Transient + usage
    let body = br#"{"choices":[{"finish_reason":"length","message":{"tool_calls":[{"id":"c1","function":{"name":"read","arguments":"{\"path\":\"a.rs\"}"}},{"id":"c2","function":{"name":"read","arguments":"{"}}]}}],"usage":{"prompt_tokens":40,"completion_tokens":12}}"#;
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![
                ("x-should-retry".into(), "false".into()),
                ("retry-after".into(), "8".into()),
            ],
            body.to_vec(),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    let usage = err.usage.as_ref().expect("usage preserved");
    assert_eq!(usage.input_tokens, Some(40));
    assert_eq!(usage.output_tokens, Some(12));
    assert_eq!(err.detail().unwrap().should_retry, Some(false));
    assert_eq!(
        err.detail().unwrap().retry_after,
        Some(Duration::from_secs(8))
    );

    // 2. finish_reason=tool_calls with valid first call and partial JSON second call -> Transient + usage
    let body = br#"{"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[{"id":"c1","function":{"name":"read","arguments":"{\"path\":\"a.rs\"}"}},{"id":"c2","function":{"name":"read","arguments":"{"}}]}}],"usage":{"prompt_tokens":40,"completion_tokens":12}}"#;
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(200, vec![], body.to_vec()))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(err.usage.as_ref().and_then(|u| u.input_tokens), Some(40));

    // 3. Inline HTTP 200 error preserves x-should-retry: false and retry-after > 60s
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![
                ("x-should-retry".into(), "false".into()),
                ("retry-after".into(), "120".into()),
            ],
            br#"{"error":{"type":"server_error","message":"busy"}}"#.to_vec(),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    let detail = err.detail().unwrap();
    assert_eq!(detail.should_retry, Some(false));
    assert_eq!(detail.retry_after, Some(Duration::from_secs(120)));

    // 4. Overflowing Retry-After does not panic and saturates above ceiling
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![("retry-after".into(), "18446744073709551616".into())],
            vec![],
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    assert_eq!(err.detail().unwrap().retry_after, Some(Duration::MAX));

    // 5. Built-in insufficient_quota with x-should-retry: true sets known_quota=true
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![("x-should-retry".into(), "true".into())],
            br#"{"error":{"type":"insufficient_quota","code":"rate_limit_exceeded","message":"quota"}}"#.to_vec(),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    assert!(err.detail().unwrap().known_quota);
}

#[test]
fn wrong_type_tool_arguments_reject_turn_and_preserve_usage_and_retry_hints() {
    let provider = OpenAiChatProvider::new();
    let body_wrong_type = r#"{
        "choices": [{
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "read", "arguments": {"path": "a.rs"}}
                }]
            }
        }],
        "usage": {"prompt_tokens": 77, "completion_tokens": 5}
    }"#;
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![
                ("x-should-retry".into(), "false".into()),
                ("retry-after".into(), "8".into()),
            ],
            body_wrong_type.as_bytes().to_vec(),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-4.1", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    let usage = err
        .usage
        .as_ref()
        .expect("usage preserved on typed decode failure");
    assert_eq!(usage.input_tokens, Some(77));
    assert_eq!(usage.output_tokens, Some(5));
    let detail = err.detail().unwrap();
    assert_eq!(detail.should_retry, Some(false));
    assert_eq!(detail.retry_after, Some(Duration::from_secs(8)));
}
