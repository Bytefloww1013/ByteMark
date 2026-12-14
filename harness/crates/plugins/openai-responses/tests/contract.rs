//! Recorded-response contract tests for `plugin-openai-responses` (no network I/O).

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
use plugin_openai_responses::OpenAiResponsesProvider;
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
    CatalogRow::new(model, WireFormat::OpenAiResponses, origin)
}

#[test]
fn success_parses_text_usage_effort_and_sends_bearer_auth() {
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![("x-request-id".into(), "req_resp_ok".into())],
            fixture("success_text.json"),
        ))],
    );
    let provider = OpenAiResponsesProvider::new();
    let ctx = ProviderCtx::new()
        .with_model(
            row("openai/gpt-5:2026#medium", "https://api.openai.com")
                .with_limits(ModelLimits::new().with_max_output_tokens(8192)),
        )
        .with_remaining_budget(Duration::from_secs(75))
        .with_transport(transport.clone());

    let req = Request::new("Review this patch.")
        .with_system_prompt("Focus on safety.")
        .with_skills(vec![Skill::new(
            "default",
            "audit",
            Source::BuiltIn,
            "Verify origin boundaries.",
        )])
        .with_tools(vec![ToolDefinition::new(
            "diff",
            "Show diff hunks.",
            r#"{"type":"object","properties":{"path":{"type":"string"}}}"#,
        )]);

    let resp = block_now(provider.send(&ctx, &req)).unwrap();
    assert!(resp.text.contains("## Summary\nClean patch."));
    assert!(resp.tool_calls.is_empty());
    let usage = resp.usage.expect("usage present");
    assert_eq!(usage.input_tokens, Some(1400));
    assert_eq!(usage.output_tokens, Some(110));
    assert_eq!(usage.cached_input_tokens, Some(500));
    assert_eq!(usage.reasoning_tokens, Some(45));

    let sent = transport.take_requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, HttpMethod::Post);
    assert_eq!(sent[0].path, "/v1/responses");
    assert_eq!(sent[0].auth, HttpAuth::Bearer);
    assert_eq!(sent[0].timeout, Some(Duration::from_secs(75)));

    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["model"], "gpt-5:2026");
    assert_eq!(body["max_output_tokens"], 8192);
    assert_eq!(body["reasoning"]["effort"], "medium");
    assert!(
        body["instructions"]
            .as_str()
            .unwrap()
            .contains("Focus on safety.")
    );
    assert!(
        body["instructions"]
            .as_str()
            .unwrap()
            .contains("Verify origin boundaries.")
    );
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["name"], "diff");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["input"][0]["content"], "Review this patch.");
}

#[test]
fn parses_function_call_and_serializes_multi_turn_history_and_repair_feedback() {
    let transport = MockTransport::new(
        "https://opencode.ai/inference/go",
        vec![
            Ok(HttpResponse::new(200, vec![], fixture("tool_call.json"))),
            Ok(HttpResponse::new(200, vec![], fixture("success_text.json"))),
        ],
    );
    let provider = OpenAiResponsesProvider::new();
    let model = row(
        "opencode-go/muse-ember-1.1-free",
        "https://opencode.ai/inference/go",
    )
    .with_limits(ModelLimits::new().with_quirks(["requires-session-header"]));
    let ctx = ProviderCtx::new()
        .with_model(model)
        .with_session_id("go-resp-session-9")
        .with_transport(transport.clone());

    let turn1 = block_now(provider.send(&ctx, &Request::new("Check diff"))).unwrap();
    assert_eq!(turn1.text, "Reading the diff.");
    assert_eq!(turn1.tool_calls.len(), 1);
    assert_eq!(turn1.tool_calls[0].id, "call_diff_1");
    assert_eq!(turn1.tool_calls[0].tool, "diff");
    assert_eq!(turn1.tool_calls[0].arguments, "{\"path\":\"src/lib.rs\"}");

    let outcome = ToolOutcome::new("call_diff_1", ToolStatus::Ok, "+fn fixed() {}");
    let req2 = Request::new("Check diff")
        .with_history(vec![PriorTurn::new(
            turn1.text.clone(),
            turn1.tool_calls.clone(),
            vec![outcome.clone()],
        )])
        .with_tool_results(vec![outcome])
        .with_repair(RepairFeedback::new(
            "## Summary\nInvalid JSON",
            "the result block breaks the shared result-block schema",
        ));

    block_now(provider.send(&ctx, &req2)).unwrap();
    let sent = transport.take_requests();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].path, "/openai/v1/responses");
    assert!(
        sent[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-opencode-session" && v == "go-resp-session-9")
    );

    let body2: Value = serde_json::from_slice(&sent[1].body).unwrap();
    let input = body2["input"].as_array().unwrap();
    // user prompt, assistant text, function_call, function_call_output (no duplicate), assistant failed, user repair
    assert_eq!(input.len(), 6, "{body2}");
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[1]["role"], "assistant");
    assert_eq!(input[1]["content"], "Reading the diff.");
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[2]["call_id"], "call_diff_1");
    assert_eq!(input[3]["type"], "function_call_output");
    assert_eq!(input[3]["call_id"], "call_diff_1");
    assert_eq!(input[4]["role"], "assistant");
    assert_eq!(input[5]["role"], "user");
    assert!(
        input[5]["content"]
            .as_str()
            .unwrap()
            .contains("the result block breaks the shared result-block schema")
    );
}

#[test]
fn maps_error_fixtures_incomplete_responses_and_truncated_body_to_45_classes() {
    let provider = OpenAiResponsesProvider::new();

    // 1. 401 -> Auth
    let transport = MockTransport::new(
        "https://opencode.ai/inference/go",
        vec![Ok(HttpResponse::new(
            401,
            vec![("x-request-id".into(), "req_go_401".into())],
            fixture("error_401_auth.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "opencode-go/muse-ember-1.1-free",
            "https://opencode.ai/inference/go",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Auth(_)), "{err:?}");
    let detail = err.detail().unwrap();
    assert_eq!(detail.status, Some(401));
    assert_eq!(detail.provider_code.as_deref(), Some("invalid_api_key"));
    assert_eq!(detail.request_id.as_deref(), Some("req_go_401"));

    // 2. 429 rate-limit with retry-after-ms -> Transient
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![("retry-after-ms".into(), "1500".into())],
            fixture("error_429_rate_limit.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(
        err.detail().unwrap().retry_after,
        Some(Duration::from_millis(1500))
    );

    // 3. 429 with credit_balance_exhausted -> Quota
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![],
            fixture("error_429_quota.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(
            row("openai/gpt-5", "https://api.openai.com")
                .with_quota_codes(["credit_balance_exhausted"]),
        )
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    assert_eq!(
        err.detail().unwrap().provider_code.as_deref(),
        Some("credit_balance_exhausted")
    );

    // 4. 502 -> Transient
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            502,
            vec![("x-should-retry".into(), "true".into())],
            fixture("error_502_transient.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(err.detail().unwrap().status, Some(502));
    assert_eq!(err.detail().unwrap().should_retry, Some(true));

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
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Request(_)), "{err:?}");
    assert_eq!(
        err.detail().unwrap().provider_code.as_deref(),
        Some("model_not_found")
    );

    // 6. HTTP 200 with status="incomplete" -> Transient with no partial output, keeping usage
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![],
            fixture("incomplete_response.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    let usage = err.usage.expect("usage preserved on incomplete response");
    assert_eq!(usage.input_tokens, Some(500));
    assert_eq!(usage.output_tokens, Some(4096));

    // 7. Truncated HTTP 200 JSON -> Transient with no partial output
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![],
            fixture("truncated_body.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(err.detail().unwrap().status, Some(200));
}

#[test]
fn discards_incomplete_tool_calls_preserves_http_200_retry_headers_and_handles_overflow() {
    let provider = OpenAiResponsesProvider::new();

    // 1. status=in_progress with a valid first function_call and incomplete second function_call -> Transient + usage
    let body = br#"{"status":"in_progress","output":[{"type":"function_call","call_id":"c1","name":"read","arguments":"{\"path\":\"a.rs\"}"},{"type":"function_call","call_id":"c2","name":"read","arguments":"{"}],"usage":{"input_tokens":55,"output_tokens":9}}"#;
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
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    let usage = err.usage.as_ref().expect("usage preserved");
    assert_eq!(usage.input_tokens, Some(55));
    assert_eq!(usage.output_tokens, Some(9));
    assert_eq!(err.detail().unwrap().should_retry, Some(false));
    assert_eq!(
        err.detail().unwrap().retry_after,
        Some(Duration::from_secs(8))
    );

    // 2. status=completed with valid first function_call and partial JSON second function_call -> Transient + usage
    let body = br#"{"status":"completed","output":[{"type":"function_call","call_id":"c1","name":"read","arguments":"{\"path\":\"a.rs\"}"},{"type":"function_call","call_id":"c2","name":"read","arguments":"{"}],"usage":{"input_tokens":55,"output_tokens":9}}"#;
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(200, vec![], body.to_vec()))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(err.usage.as_ref().and_then(|u| u.input_tokens), Some(55));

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
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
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
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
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
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    assert!(err.detail().unwrap().known_quota);
}

#[test]
fn missing_call_id_and_wrong_type_arguments_reject_turn_and_preserve_usage() {
    let provider = OpenAiResponsesProvider::new();

    // 1. Valid first call followed by function_call with only item `id` (missing `call_id`)
    let body_missing_call_id = r#"{
        "status": "completed",
        "output": [
            {"type": "function_call", "id": "fc_1", "call_id": "call_1", "status": "completed", "name": "read", "arguments": "{}"},
            {"type": "function_call", "id": "fc_item", "status": "completed", "name": "read", "arguments": "{}"}
        ],
        "usage": {"input_tokens": 77, "output_tokens": 5}
    }"#;
    let transport = MockTransport::new(
        "https://api.openai.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![("x-should-retry".into(), "false".into())],
            body_missing_call_id.as_bytes().to_vec(),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    let usage = err
        .usage
        .as_ref()
        .expect("usage preserved on missing call_id");
    assert_eq!(usage.input_tokens, Some(77));
    assert_eq!(usage.output_tokens, Some(5));
    assert_eq!(err.detail().unwrap().should_retry, Some(false));

    // 2. Wrong-type `arguments` (JSON object instead of string) still preserves usage and retry hints
    let body_wrong_type = r#"{
        "status": "completed",
        "output": [
            {"type": "function_call", "id": "fc_1", "call_id": "call_1", "status": "completed", "name": "read", "arguments": {"path": "a.rs"}}
        ],
        "usage": {"input_tokens": 77, "output_tokens": 5}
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
        .with_model(row("openai/gpt-5", "https://api.openai.com"))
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
