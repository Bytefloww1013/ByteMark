//! Recorded-response contract tests for `plugin-anthropic-messages` (no network I/O).

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use plugin_anthropic_messages::{ANTHROPIC_VERSION, AnthropicMessagesProvider};
use plugin_api::{
    BoxFuture, CatalogRow, HttpAuth, HttpMethod, HttpRequest, HttpResponse, HttpTransport,
    ModelLimits, PluginError, PriorTurn, Provider, ProviderCtx, RepairFeedback, Request, Skill,
    Source, ToolCall, ToolDefinition, ToolOutcome, ToolStatus, WireFormat,
};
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
    CatalogRow::new(model, WireFormat::AnthropicMessages, origin)
}

#[test]
fn success_parses_text_usage_effort_and_sends_x_api_key_auth() {
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![("request-id".into(), "req_ok".into())],
            fixture("success_text.json"),
        ))],
    );
    let provider = AnthropicMessagesProvider::new();
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-5-5#high",
            "https://api.anthropic.com",
        ))
        .with_remaining_budget(Duration::from_secs(90))
        .with_transport(transport.clone());

    let req = Request::new("Review this PR.")
        .with_system_prompt("You are a careful code reviewer.")
        .with_skills(vec![Skill::new(
            "default",
            "security",
            Source::BuiltIn,
            "Check auth boundaries.",
        )])
        .with_tools(vec![ToolDefinition::new(
            "read",
            "Read a repository file.",
            r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#,
        )]);

    let resp = block_now(provider.send(&ctx, &req)).unwrap();
    assert!(resp.text.contains("## Summary\nLooks clean."));
    assert!(resp.tool_calls.is_empty());
    assert_eq!(resp.provider_blocks.len(), 1);
    let captured_thinking: Value = serde_json::from_str(&resp.provider_blocks[0]).unwrap();
    assert_eq!(captured_thinking["type"], "thinking");
    assert_eq!(
        captured_thinking["thinking"],
        "Checking the diff for error handling issues."
    );
    let usage = resp.usage.expect("usage present");
    // 1240 uncached + 600 cache_read_input_tokens = 1840 total input tokens.
    assert_eq!(usage.input_tokens, Some(1840));
    assert_eq!(usage.output_tokens, Some(85));
    assert_eq!(usage.cached_input_tokens, Some(600));
    assert_eq!(usage.cache_creation_input_tokens, Some(0));

    let sent = transport.take_requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, HttpMethod::Post);
    assert_eq!(sent[0].path, "/v1/messages");
    assert_eq!(sent[0].auth, HttpAuth::XApiKey);
    assert_eq!(sent[0].timeout, Some(Duration::from_secs(90)));
    assert!(
        sent[0]
            .headers
            .iter()
            .any(|(k, v)| k == "anthropic-version" && v == ANTHROPIC_VERSION)
    );

    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["model"], "claude-sonnet-5-5");
    assert_eq!(body["thinking"], serde_json::json!({ "type": "adaptive" }));
    assert!(body["thinking"].get("budget_tokens").is_none());
    assert_eq!(
        body["output_config"],
        serde_json::json!({ "effort": "high" })
    );
    assert!(body["max_tokens"].as_u64().unwrap() >= 20480);
    assert_eq!(body["system"].as_array().unwrap().len(), 1);
    assert_eq!(body["system"][0]["type"], "text");
    assert_eq!(
        body["system"][0]["cache_control"],
        serde_json::json!({ "type": "ephemeral" })
    );
    assert!(
        body["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("You are a careful code reviewer.")
    );
    assert!(
        body["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Check auth boundaries.")
    );
    assert_eq!(body["tools"][0]["name"], "read");
    assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    assert_eq!(
        body["tools"][0]["cache_control"],
        serde_json::json!({ "type": "ephemeral" })
    );
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(
        body["messages"][0]["content"],
        serde_json::json!([{
            "type": "text",
            "text": "Review this PR.",
            "cache_control": { "type": "ephemeral" }
        }])
    );
}

#[test]
fn parses_tool_use_and_serializes_multi_turn_history_and_repair_feedback() {
    let transport = MockTransport::new(
        "https://opencode.ai/inference/go",
        vec![
            Ok(HttpResponse::new(200, vec![], fixture("tool_use.json"))),
            Ok(HttpResponse::new(200, vec![], fixture("success_text.json"))),
        ],
    );
    let provider = AnthropicMessagesProvider::new();
    let model = row(
        "opencode-go/claude-sonnet-4-5",
        "https://opencode.ai/inference/go",
    )
    .with_limits(ModelLimits::new().with_quirks(["requires-session-header"]));
    let ctx = ProviderCtx::new()
        .with_model(model)
        .with_session_id("session-abc-123")
        .with_transport(transport.clone());

    let turn1 = block_now(provider.send(&ctx, &Request::new("Inspect src/lib.rs"))).unwrap();
    assert_eq!(turn1.text, "Let me inspect the source file.");
    assert_eq!(turn1.tool_calls.len(), 1);
    assert_eq!(turn1.tool_calls[0].id, "toolu_01A09q90qw90lq917835lq9");
    assert_eq!(turn1.tool_calls[0].tool, "read");
    let args: Value = serde_json::from_str(&turn1.tool_calls[0].arguments).unwrap();
    assert_eq!(args["path"], "src/lib.rs");
    let turn1_usage = turn1.usage.expect("usage present");
    assert_eq!(turn1_usage.cached_input_tokens, None);
    assert_eq!(turn1_usage.cache_creation_input_tokens, None);

    // Multi-turn + repair request shape check
    let outcome = ToolOutcome::new(&turn1.tool_calls[0].id, ToolStatus::Ok, "fn main() {}");
    let req2 = Request::new("Inspect src/lib.rs")
        .with_history(vec![PriorTurn::new(
            turn1.text.clone(),
            turn1.tool_calls.clone(),
            vec![outcome.clone()],
        )])
        .with_tool_results(vec![outcome])
        .with_repair(RepairFeedback::new(
            "## Summary\nMissing block.",
            "the final answer holds no parsed result block",
        ));

    block_now(provider.send(&ctx, &req2)).unwrap();
    let sent = transport.take_requests();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].path, "/anthropic/v1/messages");
    assert!(
        sent[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-opencode-session" && v == "session-abc-123")
    );

    let body2: Value = serde_json::from_slice(&sent[1].body).unwrap();
    let msgs = body2["messages"].as_array().unwrap();
    // user prompt, assistant tool_use, user tool_result (NOT duplicated!), assistant failed answer, user repair
    assert_eq!(msgs.len(), 5, "{body2}");
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["content"][0]["type"], "text");
    assert_eq!(msgs[0]["content"][0]["text"], "Inspect src/lib.rs");
    assert!(msgs[0]["content"].is_array(), "{body2}");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["content"][1]["type"], "tool_use");
    assert_eq!(msgs[2]["role"], "user");
    assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
    assert_eq!(
        msgs[2]["content"][0]["tool_use_id"],
        "toolu_01A09q90qw90lq917835lq9"
    );
    assert_eq!(msgs[3]["role"], "assistant");
    assert_eq!(msgs[3]["content"], "## Summary\nMissing block.");
    assert_eq!(msgs[4]["role"], "user");
    assert_eq!(msgs[4]["content"][0]["type"], "text");
    assert_eq!(
        msgs[4]["content"][0]["cache_control"],
        serde_json::json!({ "type": "ephemeral" })
    );
    assert!(
        msgs[4]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("the final answer holds no parsed result block")
    );
}

#[test]
fn adaptive_thinking_repair_turn_replays_thinking_and_redacted_thinking_blocks_over_http() {
    let first_body = serde_json::json!({
        "id": "msg_thinking_repair",
        "type": "message",
        "role": "assistant",
        "stop_reason": "end_turn",
        "content": [
            {
                "type": "thinking",
                "thinking": "I missed the result block.",
                "signature": "sig_repair_exact",
                "extra_meta": "keep"
            },
            {
                "type": "redacted_thinking",
                "data": "opaque_repair_payload"
            },
            {
                "type": "text",
                "text": "## Summary\nBad answer."
            }
        ],
        "usage": { "input_tokens": 100, "output_tokens": 20 }
    })
    .to_string();
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![
            Ok(HttpResponse::new(200, vec![], first_body.into_bytes())),
            Ok(HttpResponse::new(200, vec![], fixture("success_text.json"))),
        ],
    );
    let provider = AnthropicMessagesProvider::new();
    let model = row(
        "anthropic/claude-sonnet-5-5#high",
        "https://api.anthropic.com",
    );
    let ctx = ProviderCtx::new()
        .with_model(model)
        .with_transport(transport.clone());

    let bad = block_now(provider.send(&ctx, &Request::new("Review this PR."))).unwrap();
    assert_eq!(bad.text, "## Summary\nBad answer.");
    assert_eq!(bad.provider_blocks.len(), 2);

    let repair = Request::new("Review this PR.").with_repair(
        RepairFeedback::new(bad.text, "missing result block")
            .with_provider_blocks(bad.provider_blocks),
    );
    let fixed = block_now(provider.send(&ctx, &repair)).unwrap();
    assert!(fixed.text.contains("Looks clean."));

    let sent = transport.take_requests();
    assert_eq!(sent.len(), 2);
    let body: Value = serde_json::from_slice(&sent[1].body).unwrap();
    assert_eq!(body["thinking"], serde_json::json!({ "type": "adaptive" }));
    assert_eq!(
        body["output_config"],
        serde_json::json!({ "effort": "high" })
    );
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "{body}");
    assert_eq!(messages[1]["role"], "assistant");
    let blocks = messages[1]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 3, "{body}");
    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[0]["thinking"], "I missed the result block.");
    assert_eq!(blocks[0]["signature"], "sig_repair_exact");
    assert_eq!(blocks[0]["extra_meta"], "keep");
    assert_eq!(blocks[1]["type"], "redacted_thinking");
    assert_eq!(blocks[1]["data"], "opaque_repair_payload");
    assert_eq!(blocks[2]["type"], "text");
    assert_eq!(blocks[2]["text"], "## Summary\nBad answer.");
    assert_eq!(messages[2]["role"], "user");
    assert!(
        messages[2]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("missing result block")
    );
}

#[test]
fn notice_is_trailing_user_content_and_leaves_messages_0_byte_identical() {
    let notice = "[review turn limit: stop calling tools and return the final review]";
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![
            Ok(HttpResponse::new(200, vec![], fixture("success_text.json"))),
            Ok(HttpResponse::new(200, vec![], fixture("success_text.json"))),
            Ok(HttpResponse::new(200, vec![], fixture("success_text.json"))),
            Ok(HttpResponse::new(200, vec![], fixture("success_text.json"))),
        ],
    );
    let provider = AnthropicMessagesProvider::new();
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-5-5#high",
            "https://api.anthropic.com",
        ))
        .with_transport(transport.clone());

    let turn1 = PriorTurn::new(
        "First.",
        vec![ToolCall::new("t1", "read", r#"{"path":"a.rs"}"#)],
        vec![ToolOutcome::new("t1", ToolStatus::Ok, "a")],
    );
    let turn2 = PriorTurn::new(
        "Second.",
        vec![ToolCall::new("t2", "read", r#"{"path":"b.rs"}"#)],
        vec![ToolOutcome::new("t2", ToolStatus::Ok, "b")],
    );
    let before = Request::new("Review this PR.").with_history(vec![turn1.clone()]);
    let after = Request::new("Review this PR.")
        .with_history(vec![turn1, turn2])
        .with_notice(notice);
    let repair = Request::new("Review this PR.")
        .with_repair(RepairFeedback::new("## Summary", "missing result block"))
        .with_notice(notice);
    let no_history = Request::new("Review this PR.").with_notice(notice);

    for req in [&before, &after, &repair, &no_history] {
        block_now(provider.send(&ctx, req)).unwrap();
    }

    let sent = transport.take_requests();
    assert_eq!(sent.len(), 4);
    let bodies: Vec<Value> = sent
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    let first_before = serde_json::to_vec(&bodies[0]["messages"][0]).unwrap();
    // With history, the notice never touches messages[0].
    for body in &bodies[1..3] {
        let first = serde_json::to_vec(&body["messages"][0]).unwrap();
        assert_eq!(first, first_before, "{body}");
        assert_eq!(
            body["messages"][0]["content"],
            serde_json::json!([{"type": "text", "text": "Review this PR."}]),
            "{body}"
        );
    }

    let last_text = |body: &Value| -> String {
        let messages = body["messages"].as_array().unwrap();
        let last_user = messages
            .iter()
            .rev()
            .find(|message| message["role"] == "user")
            .expect("last user message");
        let blocks = last_user["content"]
            .as_array()
            .expect("user content blocks");
        let last = blocks.last().expect("a trailing block");
        assert_eq!(last["type"], "text", "{body}");
        last["text"].as_str().unwrap().to_string()
    };
    // Without history, messages[0] is the turn-1 prompt with its cache breakpoint, and the notice
    // follows in its own message.
    assert_eq!(
        bodies[3]["messages"][0]["content"],
        serde_json::json!([{"type": "text", "text": "Review this PR.", "cache_control": {"type": "ephemeral"}}]),
        "{}",
        bodies[3]
    );
    // The cache breakpoint sits before the notice, so the next turn can reuse this prefix.
    for body in &bodies[1..] {
        let messages = body["messages"].as_array().unwrap();
        let blocks = messages.last().unwrap()["content"].as_array().unwrap();
        assert!(
            blocks.last().unwrap().get("cache_control").is_none(),
            "{body}"
        );
        assert!(
            messages
                .iter()
                .flat_map(|m| m["content"].as_array().into_iter().flatten())
                .any(|b| b.get("cache_control").is_some()),
            "{body}"
        );
    }
    assert_eq!(last_text(&bodies[1]), notice);
    assert_eq!(last_text(&bodies[2]), notice);
    assert_eq!(last_text(&bodies[3]), notice);
    let repair_messages = bodies[2]["messages"].as_array().unwrap();
    let repair_user = repair_messages.last().unwrap();
    let repair_blocks = repair_user["content"].as_array().unwrap();
    assert_eq!(repair_blocks.len(), 2, "{}", bodies[2]);
    assert!(
        repair_blocks[0]["text"]
            .as_str()
            .unwrap()
            .contains("missing result block"),
        "{}",
        bodies[2]
    );
}

#[test]
fn maps_error_fixtures_headers_quota_codes_and_truncated_body_to_45_classes() {
    let provider = AnthropicMessagesProvider::new();

    // 1. 401 -> Auth
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            401,
            vec![("request-id".into(), "req_hdr_401".into())],
            fixture("error_401_auth.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Auth(_)), "{err:?}");
    let detail = err.detail().expect("detail");
    assert_eq!(detail.status, Some(401));
    assert_eq!(
        detail.provider_code.as_deref(),
        Some("authentication_error")
    );
    assert_eq!(detail.request_id.as_deref(), Some("req_hdr_401"));

    // 2. 429 rate-limit with retry-after <= 60s and x-should-retry: true -> Transient
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![
                ("Retry-After".into(), "12".into()),
                ("X-Should-Retry".into(), "true".into()),
            ],
            fixture("error_429_rate_limit.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    let detail = err.detail().expect("detail");
    assert_eq!(detail.status, Some(429));
    assert_eq!(detail.retry_after, Some(Duration::from_secs(12)));
    assert_eq!(detail.should_retry, Some(true));
    assert_eq!(detail.request_id.as_deref(), Some("req_01RateLimit"));

    // 3. 429 with retry-after > 60s -> Quota even when x-should-retry: true
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![
                ("retry-after".into(), "120".into()),
                ("x-should-retry".into(), "true".into()),
            ],
            fixture("error_429_rate_limit.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    assert_eq!(
        err.detail().unwrap().retry_after,
        Some(Duration::from_secs(120))
    );

    // 4. 429 with known quota code (enforced_spend_limit_reached) -> Quota
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![("x-should-retry".into(), "true".into())],
            fixture("error_429_quota.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(
            row("anthropic/claude-sonnet-4-5", "https://api.anthropic.com")
                .with_quota_codes(["enforced_spend_limit_reached"]),
        )
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    assert_eq!(
        err.detail().unwrap().provider_code.as_deref(),
        Some("enforced_spend_limit_reached")
    );

    // 5. 529 overloaded with x-should-retry: false -> Transient class, detail.should_retry = Some(false)
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            529,
            vec![("x-should-retry".into(), "false".into())],
            fixture("error_529_overloaded.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(err.detail().unwrap().status, Some(529));
    assert_eq!(err.detail().unwrap().should_retry, Some(false));

    // 6. 400 -> Request
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            400,
            vec![],
            fixture("error_400_request.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Request(_)), "{err:?}");
    assert_eq!(err.detail().unwrap().status, Some(400));

    // 7. Truncated HTTP 200 JSON -> Transient with no partial output
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![],
            fixture("truncated_body.json"),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(err.detail().unwrap().status, Some(200));

    // 8. Missing transport -> Config
    let ctx = ProviderCtx::new().with_model(row(
        "anthropic/claude-sonnet-4-5",
        "https://api.anthropic.com",
    ));
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Config(_)), "{err:?}");
}

#[test]
fn discards_incomplete_tool_calls_preserves_http_200_retry_headers_and_counts_cached_tokens() {
    let provider = AnthropicMessagesProvider::new();

    // 1. stop_reason=max_tokens with a valid first tool_use and incomplete second tool_use -> Transient + preserved usage (10 + 80 + 500 = 590)
    let body = br#"{"stop_reason":"max_tokens","content":[{"type":"tool_use","id":"c1","name":"read","input":{"path":"a.rs"}},{"type":"tool_use","id":"c2","name":"read"}],"usage":{"input_tokens":10,"output_tokens":3,"cache_creation_input_tokens":80,"cache_read_input_tokens":500}}"#;
    let transport = MockTransport::new(
        "https://api.anthropic.com",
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
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    let usage = err.usage().expect("usage preserved on truncated response");
    assert_eq!(usage.input_tokens, Some(590));
    assert_eq!(usage.output_tokens, Some(3));
    assert_eq!(usage.cached_input_tokens, Some(500));
    assert_eq!(usage.cache_creation_input_tokens, Some(80));
    let detail = err.detail().expect("detail");
    assert_eq!(detail.should_retry, Some(false));
    assert_eq!(detail.retry_after, Some(Duration::from_secs(8)));

    // 2. Valid first tool_use followed by incomplete second tool_use (missing input) even with stop_reason=tool_use -> Transient + usage
    let body = br#"{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"c1","name":"read","input":{"path":"a.rs"}},{"type":"tool_use","id":"c2","name":"read"}],"usage":{"input_tokens":10,"output_tokens":3,"cache_creation_input_tokens":80,"cache_read_input_tokens":500}}"#;
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(200, vec![], body.to_vec()))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    assert_eq!(err.usage().and_then(|u| u.input_tokens), Some(590));

    // 3. Inline HTTP 200 error preserves x-should-retry: false and retry-after > 60s
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            200,
            vec![
                ("x-should-retry".into(), "false".into()),
                ("retry-after".into(), "120".into()),
            ],
            br#"{"type":"error","error":{"type":"server_error","message":"busy"}}"#.to_vec(),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Transient(_)), "{err:?}");
    let detail = err.detail().expect("detail");
    assert_eq!(detail.should_retry, Some(false));
    assert_eq!(detail.retry_after, Some(Duration::from_secs(120)));

    // 4. Overflowing Retry-After does not panic and saturates above ceiling
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![("retry-after".into(), "18446744073709551616".into())],
            vec![],
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    assert_eq!(err.detail().unwrap().retry_after, Some(Duration::MAX));

    // 5. Built-in quota code sets known_quota even when x-should-retry: true is present
    let transport = MockTransport::new(
        "https://api.anthropic.com",
        vec![Ok(HttpResponse::new(
            429,
            vec![("x-should-retry".into(), "true".into())],
            br#"{"type":"error","error":{"type":"credit_balance_exhausted","code":"rate_limit","message":"out of credits"}}"#.to_vec(),
        ))],
    );
    let ctx = ProviderCtx::new()
        .with_model(row(
            "anthropic/claude-sonnet-4-5",
            "https://api.anthropic.com",
        ))
        .with_transport(transport);
    let err = block_now(provider.send(&ctx, &Request::new("hi"))).unwrap_err();
    assert!(matches!(err.error, PluginError::Quota(_)), "{err:?}");
    assert!(err.detail().unwrap().known_quota);
}
