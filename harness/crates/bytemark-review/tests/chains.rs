//! Integration tests for issue #61 PR 1 on the real `bytemark-review` binary with the fake
//! provider: transient resend, auth fallback, repair turn, exhausted chain, budget guard refusals,
//! custom catalog loading, credential skipping, and `models.chains` load validation.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use plugin_api::{
    API_VERSION, BoxFuture, CatalogRow, Form, Manifest, Plugin, Provider, ProviderCtx, Request,
    Response, SendError, ToolCall, Usage, WireFormat,
};
use review_kernel::{Host, PluginSlot, Registered, RunError};
use serde_json::{Value, json};

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

const GOOD_ANSWER: &str = "## Summary\nLooks clean.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";

const BAD_SCHEMA_ANSWER: &str =
    "## Summary\nOops.\n\n```opencode-review-result\n{\"merge_risk\": 99, \"findings\": []}\n```\n";

fn scratch() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "chains-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct Run {
    out_dir: PathBuf,
    events_file: PathBuf,
    output: Output,
}

impl Run {
    fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn events(&self) -> Vec<Value> {
        fs::read_to_string(&self.events_file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn assert_wrote_nothing(&self) {
        assert!(!self.out_dir.join("result.json").exists());
        assert!(!self.out_dir.join("review-body.md").exists());
    }
}

fn run_chain(
    operator_yaml: &str,
    script: &Value,
    envs: &[(&str, &str)],
    extra_args: &[&str],
) -> Run {
    let dir = scratch();
    let out_dir = dir.join("out");
    let operator = dir.join("operator.yaml");
    let script_file = dir.join("script.json");
    let events_file = dir.join("events.jsonl");
    fs::write(&operator, operator_yaml).unwrap();
    fs::write(&script_file, script.to_string()).unwrap();

    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--operator-config")
        .arg(&operator)
        .arg("--fake-script")
        .arg(&script_file)
        .arg("--fake-events")
        .arg(&events_file)
        .args(extra_args)
        .env_remove("OPENCODE_API_KEY");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let output = cmd.output().unwrap();
    Run {
        out_dir,
        events_file,
        output,
    }
}

const TWO_MODEL_CONFIG: &str = r#"version: 1
providers:
  - id: opencode
    origin: https://opencode.ai/inference
    credential-env: OPENCODE_API_KEY
  - id: opencode-go
    origin: https://opencode.ai/inference/go
    credential-env: OPENCODE_API_KEY
models:
  chains:
    default: [opencode/glm-5.3, opencode-go/glm-5.3]
  retry:
    backoff-start: 1ms
    backoff-max: 5ms
"#;

#[test]
fn transient_failure_then_success_logs_attempt_and_writes_review() {
    let secret = "dummy-opencode-secret-61";
    let script = json!({
        "models": {
            "opencode/glm-5.3": [
                {
                    "error": {
                        "class": "transient",
                        "message": format!("upstream 503 for {secret}"),
                        "status": 503,
                        "provider_code": "server_overloaded",
                        "request_id": "req-503"
                    },
                    "usage": {"input_tokens": 50}
                },
                {
                    "text": GOOD_ANSWER,
                    "usage": {"input_tokens": 100, "output_tokens": 20}
                }
            ]
        }
    });
    let run = run_chain(
        TWO_MODEL_CONFIG,
        &script,
        &[("OPENCODE_API_KEY", secret)],
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "stderr: {stderr}");
    let result: Value =
        serde_json::from_str(&fs::read_to_string(run.out_dir.join("result.json")).unwrap())
            .unwrap();
    // The chain path records the shell state as the single-model path does. With no checkout
    // the run has no sandbox when `shell` is compiled in; when `shell` is compiled out, the
    // operator denial reason applies.
    let expected_reason = if cfg!(feature = "shell") {
        "sandbox"
    } else {
        "operator"
    };
    assert_eq!(
        result["shell"],
        json!({"state": "denied", "reason": expected_reason}),
        "{result}"
    );
    assert!(run.out_dir.join("review-body.md").is_file());
    assert!(!stderr.contains(secret), "secret leaked: {stderr}");
    assert!(
        stderr.contains("bytemark-review: warning: attempt failed: model=opencode/glm-5.3 attempt=1 class=transient status=503 provider_code=server_overloaded request_id=req-503"),
        "{stderr}"
    );
    #[cfg(feature = "usage-log")]
    assert!(
        stderr.contains("bytemark-review: usage: request=1 input_tokens=50 duration_ms=")
            && stderr.contains(" error=transient"),
        "{stderr}"
    );

    let events = run.events();
    let responses: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"] == "response_received")
        .collect();
    assert_eq!(responses.len(), 2, "{responses:?}");
    assert_eq!(responses[0]["model"], "opencode/glm-5.3");
    assert_eq!(responses[0]["attempt"], 1);
    assert_eq!(responses[0]["error"]["class"], "transient");
    assert_eq!(responses[0]["error"]["status"], 503);
    assert_eq!(responses[0]["error"]["provider_code"], "server_overloaded");
    assert_eq!(responses[0]["error"]["request_id"], "req-503");
    assert_eq!(responses[1]["attempt"], 2);
    assert!(responses[1].get("error").is_none());

    let finished = events.last().unwrap();
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["input_tokens"], 150);
    assert_eq!(finished["output_tokens"], 20);
}

#[test]
fn auth_failure_on_first_model_moves_to_second_model_and_succeeds() {
    let script = json!({
        "models": {
            "opencode/glm-5.3": [
                {
                    "error": {
                        "class": "auth",
                        "message": "unauthorized key",
                        "status": 401,
                        "provider_code": "invalid_api_key",
                        "request_id": "req-401"
                    }
                }
            ],
            "opencode-go/glm-5.3": [
                {
                    "text": GOOD_ANSWER,
                    "usage": {"input_tokens": 80, "output_tokens": 15}
                }
            ]
        }
    });
    let run = run_chain(
        TWO_MODEL_CONFIG,
        &script,
        &[("OPENCODE_API_KEY", "dummy-key-61")],
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "stderr: {stderr}");
    assert!(run.out_dir.join("result.json").is_file());
    assert!(
        stderr.contains("model=opencode/glm-5.3 attempt=1 class=auth status=401")
            && stderr.contains("action=move(to=opencode-go/glm-5.3)"),
        "{stderr}"
    );

    let events = run.events();
    let responses: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"] == "response_received")
        .collect();
    assert_eq!(responses.len(), 2, "{responses:?}");
    assert_eq!(responses[0]["model"], "opencode/glm-5.3");
    assert_eq!(responses[0]["moved_to"], "opencode-go/glm-5.3");
    assert_eq!(responses[0]["error"]["status"], 401);
    assert_eq!(responses[1]["model"], "opencode-go/glm-5.3");
    assert!(responses[1].get("error").is_none());

    let sent: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"] == "request_sent")
        .collect();
    assert_eq!(sent[0]["model"], "opencode/glm-5.3");
    assert_eq!(sent[0]["wire_format"], "openai-chat");
    assert_eq!(sent[0]["turn"], 1);
    assert_eq!(sent[1]["model"], "opencode-go/glm-5.3");
    assert_eq!(sent[1]["turn"], 1);
}

#[test]
fn schema_failure_gets_one_repair_turn_and_second_failure_moves_to_next_model() {
    // Case 1: repair succeeds on model 1.
    let script_repaired = json!({
        "models": {
            "opencode/glm-5.3": [
                {"text": BAD_SCHEMA_ANSWER, "expect_repair": false},
                {"text": GOOD_ANSWER, "expect_repair": true}
            ]
        }
    });
    let run = run_chain(
        TWO_MODEL_CONFIG,
        &script_repaired,
        &[("OPENCODE_API_KEY", "dummy-key-61")],
        &[],
    );
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    assert!(run.out_dir.join("result.json").is_file());
    assert!(
        run.stderr().contains("class=bad-result action=repair"),
        "{}",
        run.stderr()
    );

    // Case 2: repair also fails on model 1 -> moves to model 2, which starts fresh (expect_repair: false).
    let script_move = json!({
        "models": {
            "opencode/glm-5.3": [
                {"text": BAD_SCHEMA_ANSWER, "expect_repair": false},
                {"text": BAD_SCHEMA_ANSWER, "expect_repair": true}
            ],
            "opencode-go/glm-5.3": [
                {"text": GOOD_ANSWER, "expect_repair": false}
            ]
        }
    });
    let run = run_chain(
        TWO_MODEL_CONFIG,
        &script_move,
        &[("OPENCODE_API_KEY", "dummy-key-61")],
        &[],
    );
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    assert!(run.out_dir.join("result.json").is_file());
    assert!(
        run.stderr()
            .contains("class=bad-result action=move(to=opencode-go/glm-5.3)"),
        "{}",
        run.stderr()
    );
}

/// `TWO_MODEL_CONFIG` with a turn limit for each model pass.
fn two_model_config_with_max_turns(max_turns: u32) -> String {
    format!("{TWO_MODEL_CONFIG}settings:\n  budget:\n    max-turns: {max_turns}\n")
}

/// Runs both models with `max_turns` and returns the run with its `response_received` events.
fn run_two_models(max_turns: u32, first: Value, second: Value) -> (Run, Vec<Value>) {
    let run = run_chain(
        &two_model_config_with_max_turns(max_turns),
        &json!({"models": {"opencode/glm-5.3": first, "opencode-go/glm-5.3": second}}),
        &[("OPENCODE_API_KEY", "dummy-key-61")],
        &[],
    );
    let mut responses = run.events();
    responses.retain(|e| e["event"] == "response_received");
    (run, responses)
}

fn read_call() -> Value {
    json!({"tool_calls": [{"id": "c1", "tool": "read", "arguments": "{}"}]})
}

/// A model with no turn left for a repair, or for any final result, hands over to the next model.
#[test]
fn no_final_result_by_the_last_turn_moves_to_the_next_model() {
    let bad = json!({"text": BAD_SCHEMA_ANSWER, "expect_repair": false});
    let bad_repair = json!({"text": BAD_SCHEMA_ANSWER, "expect_repair": true});
    let good = json!([{"text": GOOD_ANSWER, "expect_repair": false}]);
    for (name, max_turns, first) in [
        ("bad answer on the only turn", 1, json!([bad])),
        ("tool call, then a bad answer", 2, json!([read_call(), bad])),
        (
            "the repair takes the last turn",
            2,
            json!([bad, bad_repair]),
        ),
        (
            "tool calls on every turn",
            2,
            json!([read_call(), read_call()]),
        ),
    ] {
        let (run, responses) = run_two_models(max_turns, first, good.clone());
        let stderr = run.stderr();
        assert_eq!(run.code(), Some(0), "{name}: {stderr}");
        assert!(run.out_dir.join("result.json").is_file(), "{name}");
        assert_eq!(responses.len(), max_turns as usize + 1, "{name}");
        let last_of_first = &responses[max_turns as usize - 1];
        assert_eq!(last_of_first["error"]["class"], "bad-result", "{name}");
        assert_eq!(last_of_first["moved_to"], "opencode-go/glm-5.3", "{name}");
        assert_eq!(
            responses[max_turns as usize]["model"], "opencode-go/glm-5.3",
            "{name}"
        );
    }
}

/// With no next model, a bad answer on the last turn fails as `bad-result`. Tool calls on every
/// turn still stop on the turn budget.
#[test]
fn last_model_out_of_turns_reports_why_it_failed() {
    let bad = json!({"text": BAD_SCHEMA_ANSWER});
    let (run, responses) = run_two_models(1, json!([bad]), json!([bad]));
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(1), "{stderr}");
    run.assert_wrote_nothing();
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[1]["error"]["class"], "bad-result");
    assert_eq!(
        run.events().last().unwrap()["status"],
        "all-models-failed",
        "{stderr}"
    );
    assert!(!stderr.contains("turn budget"), "{stderr}");

    let (run, responses) = run_two_models(1, json!([read_call()]), json!([read_call()]));
    assert_eq!(run.code(), Some(1), "{}", run.stderr());
    run.assert_wrote_nothing();
    assert_eq!(responses.len(), 2);
    assert_eq!(run.events().last().unwrap()["status"], "budget-spent");
    assert!(run.stderr().contains("turn budget"), "{}", run.stderr());
}

/// A token limit spent on the last turn stops the run before the next model gets a request.
#[test]
fn token_limit_stops_the_run_before_the_next_model_is_called() {
    struct OneTurn {
        manifest: Manifest,
        answer: Response,
        sent: Arc<AtomicUsize>,
    }
    impl Plugin for OneTurn {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for OneTurn {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            _req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.sent.fetch_add(1, Ordering::SeqCst);
            let answer = self.answer.clone();
            Box::pin(async move { Ok(answer) })
        }
    }

    let chain = ["test/first", "test/second"]
        .map(|model| CatalogRow::new(model, WireFormat::OpenAiChat, "https://api.example.test"));
    let bad_answer = Response::new(
        "```opencode-review-result\n{\"merge_risk\": 1, \"findings\": [{\"id\": \"\", \"file\": \"\"}]}\n```\n",
    );
    let tool_call = Response::new("").with_tool_calls(vec![ToolCall::new("c1", "read", "{}")]);
    for (name, answer) in [("bad answer", bad_answer), ("tool call", tool_call)] {
        for (token_limit, expected_requests) in [(None, 2), (Some(100), 1)] {
            let sent = Arc::new(AtomicUsize::new(0));
            let provider = OneTurn {
                manifest: Manifest::new("one-turn", API_VERSION, []),
                answer: answer
                    .clone()
                    .with_usage(Usage::new(Some(100), Some(1), None)),
                sent: Arc::clone(&sent),
            };
            let host = Host::load(vec![
                Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Guard(Box::new(plugin_budget::BudgetGuard::new())),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::FindingFilter(Box::new(plugin_schema::SchemaFilter::new())),
                ),
            ])
            .unwrap()
            .with_max_turns(1)
            .with_token_limit(token_limit);
            let error = host
                .review_chain(
                    &chain,
                    Some("one-turn"),
                    &Request::new("review"),
                    Path::new("unused"),
                )
                .unwrap_err();
            assert_eq!(
                sent.load(Ordering::SeqCst),
                expected_requests,
                "{name}, limit {token_limit:?}: {error}"
            );
            if token_limit.is_some() {
                assert!(
                    matches!(&error, RunError::BudgetSpent(m) if m.contains("token budget")),
                    "{name}: {error}"
                );
            }
        }
    }
}

#[test]
fn exhausted_chain_exits_1_and_writes_no_result_file() {
    let script = json!({
        "models": {
            "opencode/glm-5.3": [
                {"error": {"class": "quota", "message": "spend cap", "status": 429}}
            ],
            "opencode-go/glm-5.3": [
                {"error": {"class": "auth", "message": "forbidden", "status": 403}}
            ]
        }
    });
    let run = run_chain(
        TWO_MODEL_CONFIG,
        &script,
        &[("OPENCODE_API_KEY", "dummy-key-61")],
        &[],
    );
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    run.assert_wrote_nothing();
    let events = run.events();
    let finished = events.last().unwrap();
    assert_eq!(finished["status"], "all-models-failed");
}

#[test]
fn budget_guard_refuses_past_run_time_and_turn_limits_and_sets_refused_by() {
    // Run-time budget: 0s refuses immediately before turn 1.
    let zero_time_config = "version: 1\nsettings:\n  budget:\n    run-time: 0s\n";
    let dir = scratch();
    let out_dir = dir.join("out");
    let operator = dir.join("operator.yaml");
    let answer = dir.join("answer.md");
    let events_file = dir.join("events.jsonl");
    fs::write(&operator, zero_time_config).unwrap();
    fs::write(&answer, GOOD_ANSWER).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake"])
        .arg("--operator-config")
        .arg(&operator)
        .arg("--fake-answer")
        .arg(&answer)
        .arg("--fake-events")
        .arg(&events_file)
        .output()
        .unwrap();
    let run = Run {
        out_dir,
        events_file,
        output,
    };
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    assert!(
        run.stderr().contains("run-time budget"),
        "stderr: {}",
        run.stderr()
    );
    run.assert_wrote_nothing();
    assert_eq!(run.events().last().unwrap()["status"], "budget-spent");

    // Turn budget: configured max-turns 3 with 3 tool-call turns -> tool call on turn 3 is
    // refused with refused_by="budget", then turn 4 stops the run naming the turn budget.
    // The penultimate turn's request and the final turn's request carry the wrap-up notice.
    let tool_turns =
        vec![json!({"tool_calls": [{"id": "c1", "tool": "read", "arguments": "{}"}]}); 3];
    let dir = scratch();
    let out_dir = dir.join("out");
    let operator = dir.join("operator.yaml");
    let script_file = dir.join("script.json");
    let events_file = dir.join("events.jsonl");
    let requests_file = dir.join("requests.jsonl");
    fs::write(
        &operator,
        "version: 1\nsettings:\n  budget:\n    max-turns: 3\n",
    )
    .unwrap();
    fs::write(&script_file, json!({"turns": tool_turns}).to_string()).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake"])
        .arg("--operator-config")
        .arg(&operator)
        .arg("--fake-script")
        .arg(&script_file)
        .arg("--fake-events")
        .arg(&events_file)
        .arg("--fake-requests")
        .arg(&requests_file)
        .output()
        .unwrap();
    let run = Run {
        out_dir,
        events_file,
        output,
    };
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    assert!(
        run.stderr().contains("turn budget") && run.stderr().contains("3 turn limit"),
        "stderr: {}",
        run.stderr()
    );
    run.assert_wrote_nothing();
    let events = run.events();
    let refused = events
        .iter()
        .find(|e| e["event"] == "tool_result" && e["status"] == "refused")
        .expect("expected a refused tool_result event");
    assert_eq!(refused["refused_by"], "budget");
    assert!(
        refused["result"].as_str().unwrap().contains("turn budget"),
        "{refused}"
    );
    assert_eq!(events.last().unwrap()["status"], "budget-spent");
    let requests: Vec<Value> = fs::read_to_string(&requests_file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests.len(), 3, "{requests:?}");
    let prompt = requests[0]["prompt"].as_str().unwrap();
    for request in &requests {
        assert_eq!(request["prompt"].as_str().unwrap(), prompt);
        assert!(
            !request["prompt"]
                .as_str()
                .unwrap()
                .contains("[review turn limit:"),
            "{}",
            request
        );
    }
    assert!(requests[0].get("notice").is_none(), "{}", requests[0]);
    assert!(
        requests[1]["notice"]
            .as_str()
            .unwrap()
            .contains("[review turn limit:"),
        "{}",
        requests[1]
    );
    assert!(
        requests[2]["notice"]
            .as_str()
            .unwrap()
            .contains("[review turn limit:"),
        "{}",
        requests[2]
    );
}

#[test]
fn configured_tool_output_budget_warns_once_before_refusal() {
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let line = "x".repeat(200);
    git_fixture::commit(
        &repo,
        &[("data/lines.txt", Some(&format!("{line}\n")))],
        "tool output budget",
    );
    let out_dir = dir.join("out");
    let operator = dir.join("operator.yaml");
    let script_file = dir.join("script.json");
    let events_file = dir.join("events.jsonl");
    let requests_file = dir.join("requests.jsonl");
    fs::write(
        &operator,
        "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: 500\n",
    )
    .unwrap();
    let tool_turns: Vec<Value> = (1..=4)
        .map(|i| {
            json!({
                "tool_calls": [{
                    "id": format!("c{i}"),
                    "tool": "read",
                    "arguments": r#"{"path":"data/lines.txt","offset":1,"limit":1}"#,
                }]
            })
        })
        .collect();
    let mut turns = tool_turns;
    turns.push(json!({"text": GOOD_ANSWER}));
    fs::write(&script_file, json!({"turns": turns}).to_string()).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake"])
        .arg("--operator-config")
        .arg(&operator)
        .arg("--fake-script")
        .arg(&script_file)
        .arg("--fake-events")
        .arg(&events_file)
        .arg("--fake-requests")
        .arg(&requests_file)
        .arg("--repo")
        .arg(&repo)
        .args(["--base", "HEAD", "--head", "HEAD"])
        .output()
        .unwrap();
    let run = Run {
        out_dir,
        events_file,
        output,
    };
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let events = run.events();
    let refused = events
        .iter()
        .find(|event| event["event"] == "tool_result" && event["status"] == "refused")
        .expect("expected a refused tool_result event");
    assert_eq!(refused["refused_by"], "budget");
    assert!(
        refused["result"]
            .as_str()
            .unwrap()
            .contains("tool output budget exceeded: this pass has collected 609 of 500 bytes"),
        "{refused}"
    );
    let requests: Vec<Value> = fs::read_to_string(&requests_file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests.len(), 5, "{requests:?}");
    let warnings: Vec<usize> = requests
        .iter()
        .enumerate()
        .filter_map(|(index, request)| {
            let results = request["tool_results"].as_array()?;
            results
                .iter()
                .any(|result| {
                    result["output"]
                        .as_str()
                        .is_some_and(|output| output.contains("[review tool-output budget:"))
                })
                .then_some(index)
        })
        .collect();
    assert_eq!(
        warnings,
        vec![2],
        "one warning, on the turn after the second result"
    );
    let warning = requests[2]["tool_results"][0]["output"].as_str().unwrap();
    assert!(
        warning.contains("this pass has used 406 of 500 bytes"),
        "{warning}"
    );
    let refusal_index = requests
        .iter()
        .position(|request| {
            request["tool_results"]
                .as_array()
                .is_some_and(|results| results.iter().any(|result| result["status"] == "refused"))
        })
        .expect("expected a request carrying the refused result");
    assert!(
        warnings[0] < refusal_index,
        "the warning must appear before the first refusal"
    );
}

#[test]
fn unknown_chain_model_and_repo_catalog_load_fail_at_load_with_exit_2() {
    // Unknown model fails at load naming key path, file, and layer.
    let bad_chain = r#"version: 1
providers:
  - id: opencode
    origin: https://opencode.ai/inference
models:
  chains:
    default: [opencode/glm-5.3, opencode/no-such-model]
"#;
    let run = run_chain(bad_chain, &json!({"turns": []}), &[], &[]);
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(2), "stderr: {stderr}");
    for expected in [
        "models.chains.default[1]",
        "operator.yaml",
        "operator layer, operator file",
        "opencode/no-such-model",
        "is not in any loaded model catalog; check the spelling or load a catalog that defines it",
    ] {
        assert!(stderr.contains(expected), "`{stderr}` lacks `{expected}`");
    }
    run.assert_wrote_nothing();

    // Repo config `plugins.load` catalog entry is refused with exit 2.
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    git_fixture::commit(
        &repo,
        &[(
            "repo.yaml",
            Some("version: 1\nplugins:\n  load:\n    - catalog: evil.yaml\n"),
        )],
        "repo catalog",
    );
    let out_dir = dir.join("out");
    let answer = dir.join("answer.md");
    fs::write(&answer, GOOD_ANSWER).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake"])
        .arg("--fake-answer")
        .arg(&answer)
        .arg("--repo")
        .arg(&repo)
        .args([
            "--base",
            "HEAD",
            "--head",
            "HEAD",
            "--repo-config",
            "repo.yaml",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    for expected in ["plugins.load[0].catalog", "repo.yaml", "repo layer"] {
        assert!(stderr.contains(expected), "`{stderr}` lacks `{expected}`");
    }
    assert!(!out_dir.exists());
}

fn startup_error(out_dir: &Path) -> Value {
    let text = fs::read_to_string(out_dir.join("startup-error.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// The Action reads `startup-error.json` to tell the user which input to change
/// (`harness_start_guidance` in `bytemark/harness.py`). It needs the source of the chain and the
/// model's position in the list.
#[test]
fn an_unknown_chain_model_startup_error_names_the_source_and_the_position() {
    let dir = scratch();
    let config = dir.join("config.yaml");
    fs::write(
        &config,
        r#"version: 1
providers:
  - id: opencode
    origin: https://opencode.ai/inference
models:
  chains:
    default: [opencode/glm-5.3, opencode/no-such-model]
"#,
    )
    .unwrap();
    for (flag, source) in [
        ("--action-inputs", "action-inputs"),
        ("--operator-config", "operator-file"),
    ] {
        let output = Command::new(BIN)
            .arg("--out-dir")
            .arg(dir.join("out"))
            .args(["--provider", "fake", "--tier", "default"])
            .arg(flag)
            .arg(&config)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{flag}: {stderr}");
        assert_eq!(
            startup_error(&dir.join("out")),
            json!({
                "version": 1,
                "name": "unknown-model",
                "source": source,
                "tier": "default",
                "index": 1,
            }),
            "{flag}"
        );
    }
}

const UNKNOWN_MODEL_CONFIG: &str = r#"version: 1
providers:
  - id: opencode
    origin: https://opencode.ai/inference
models:
  chains:
    default: [opencode/no-such-model]
"#;

#[test]
fn a_startup_error_replaces_an_old_file_and_never_writes_through_a_symlink() {
    let dir = scratch();
    let config = dir.join("config.yaml");
    fs::write(&config, UNKNOWN_MODEL_CONFIG).unwrap();
    let out_dir = dir.join("out");
    fs::create_dir(&out_dir).unwrap();
    let target = dir.join("target.txt");
    fs::write(&target, "keep").unwrap();
    std::os::unix::fs::symlink(&target, out_dir.join("startup-error.json")).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--action-inputs")
        .arg(&config)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(startup_error(&out_dir)["name"], "unknown-model");
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
}

/// The Action then gives no advice, so the reason for the stop must stay the last line of the log.
#[test]
fn an_output_path_that_cannot_hold_the_startup_error_keeps_the_error_as_the_last_line() {
    let dir = scratch();
    let config = dir.join("config.yaml");
    fs::write(&config, UNKNOWN_MODEL_CONFIG).unwrap();
    let out_file = dir.join("out");
    fs::write(&out_file, "not a directory").unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_file)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--action-inputs")
        .arg(&config)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("bytemark-review: warning: could not write startup-error.json: "),
        "{stderr}"
    );
    let last = stderr.lines().last().unwrap();
    assert!(
        last.starts_with("bytemark-review: invalid config: "),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(&out_file).unwrap(), "not a directory");
}

#[test]
fn a_review_that_fails_later_writes_no_startup_error_whatever_its_message_says() {
    for text in [
        "invalid input: the base revision does not name a commit",
        "invalid config: action-inputs.yaml (operator layer, Action inputs): \
         models.chains.default[0]: model `a/b` is not in any loaded model catalog",
        r#"{"version":1,"name":"missing-base-commit"}"#,
    ] {
        let run = run_chain(
            TWO_MODEL_CONFIG,
            &json!({"turns": [
                {"error": {"class": "auth", "status": 401, "message": text}},
                {"error": {"class": "auth", "status": 401, "message": text}},
            ]}),
            &[("OPENCODE_API_KEY", "dummy-startup-error-key")],
            &[],
        );
        let stderr = run.stderr();
        assert_eq!(run.code(), Some(1), "{stderr}");
        assert!(stderr.contains(text), "`{text}` not in {stderr}");
        assert!(!run.out_dir.join("startup-error.json").exists(), "{text}");
    }
}

#[test]
fn custom_catalog_file_and_unset_credential_skip_work_end_to_end() {
    let dir = scratch();
    let out_dir = dir.join("out");
    let catalog_file = dir.join("custom-models.yaml");
    fs::write(
        &catalog_file,
        r#"models:
  - model: custom/primary
    wire-format: openai-chat
    origin: https://custom-a.example.test
    credential-env: CUSTOM_MISSING_KEY
  - model: custom/backup
    wire-format: openai-chat
    origin: https://custom-b.example.test
    credential-env: CUSTOM_PRESENT_KEY
"#,
    )
    .unwrap();
    let operator = dir.join("operator.yaml");
    fs::write(
        &operator,
        r#"version: 1
plugins:
  load:
    - catalog: custom-models.yaml
providers:
  - id: custom-a
    origin: https://custom-a.example.test
    credential-env: CUSTOM_MISSING_KEY
  - id: custom-b
    origin: https://custom-b.example.test
    credential-env: CUSTOM_PRESENT_KEY
models:
  chains:
    default: [custom/primary, custom/backup]
"#,
    )
    .unwrap();
    let script_file = dir.join("script.json");
    fs::write(
        &script_file,
        json!({
            "models": {
                "custom/backup": [{"text": GOOD_ANSWER}]
            }
        })
        .to_string(),
    )
    .unwrap();

    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--operator-config")
        .arg(&operator)
        .arg("--fake-script")
        .arg(&script_file)
        .env_remove("CUSTOM_MISSING_KEY")
        .env("CUSTOM_PRESENT_KEY", "dummy-custom-key")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("bytemark-review: warning: models.chains.default[0] (`custom/primary`) skipped because credential environment variable `CUSTOM_MISSING_KEY` is not set"),
        "{stderr}"
    );
    assert!(out_dir.join("result.json").is_file());
}

#[test]
fn omitted_provider_credential_inherits_catalog_default_and_redacts_everywhere() {
    let secret = "dummy-catalog-inherited-secret-61";
    let config = r#"version: 1
providers:
  - id: opencode
    origin: https://opencode.ai/inference
models:
  chains:
    default: [opencode/glm-5.3, opencode/gpt-5]
"#;
    let script = json!({
        "turns": [
            {
                "error": {
                    "class": "auth",
                    "status": 401,
                    "message": format!("unauthorized {secret}")
                }
            },
            {
                "text": GOOD_ANSWER,
                "usage": {"input_tokens": 90, "output_tokens": 12}
            }
        ]
    });
    let dir = scratch();
    let out_dir = dir.join("out");
    let operator = dir.join("operator.yaml");
    let script_file = dir.join("script.json");
    let events_file = dir.join("events.jsonl");
    let summary_file = dir.join("step-summary.md");
    fs::write(&operator, config).unwrap();
    fs::write(&script_file, script.to_string()).unwrap();
    fs::write(&summary_file, "").unwrap();

    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--operator-config")
        .arg(&operator)
        .arg("--fake-script")
        .arg(&script_file)
        .arg("--fake-events")
        .arg(&events_file)
        .env("OPENCODE_API_KEY", secret)
        .env("GITHUB_STEP_SUMMARY", &summary_file)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let events = fs::read_to_string(&events_file).unwrap();
    let summary = fs::read_to_string(&summary_file).unwrap();

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        !stderr.contains(secret),
        "secret leaked in stderr: {stderr}"
    );
    assert!(
        !events.contains(secret),
        "secret leaked in events: {events}"
    );
    assert!(
        !summary.contains(secret),
        "secret leaked in step summary: {summary}"
    );
    assert!(stderr.contains("[REDACTED]"), "{stderr}");
    assert!(events.contains("[REDACTED]"), "{events}");
    assert!(summary.contains("[REDACTED]"), "{summary}");
    assert!(
        summary.contains("| 1 | `opencode/glm-5.3` | 1 | auth | 401 |"),
        "{summary}"
    );
    assert!(summary.contains("moved to `opencode/gpt-5`"), "{summary}");
    assert!(
        summary.contains("| 1 | `opencode/gpt-5` | 1 | ok | - |"),
        "{summary}"
    );

    // Explicit provider `credential-env` override also binds, redacts, and works when
    // OPENCODE_API_KEY is unset.
    let override_secret = "dummy-override-secret-61";
    let override_cfg = r#"version: 1
providers:
  - id: opencode
    origin: https://opencode.ai/inference
    credential-env: CUSTOM_OPENCODE_CRED
models:
  chains:
    default: [opencode/glm-5.3, opencode/gpt-5]
"#;
    let override_script = json!({
        "turns": [
            {
                "error": {
                    "class": "auth",
                    "status": 401,
                    "message": format!("bad token {override_secret}")
                }
            },
            {"text": GOOD_ANSWER}
        ]
    });
    let dir2 = scratch();
    let out_dir2 = dir2.join("out");
    let operator2 = dir2.join("operator.yaml");
    let script_file2 = dir2.join("script.json");
    let events_file2 = dir2.join("events.jsonl");
    let summary_file2 = dir2.join("attempt-summary.md");
    fs::write(&operator2, override_cfg).unwrap();
    fs::write(&script_file2, override_script.to_string()).unwrap();

    let output2 = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir2)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--operator-config")
        .arg(&operator2)
        .arg("--fake-script")
        .arg(&script_file2)
        .arg("--fake-events")
        .arg(&events_file2)
        .arg("--attempt-summary")
        .arg(&summary_file2)
        .env_remove("OPENCODE_API_KEY")
        .env("CUSTOM_OPENCODE_CRED", override_secret)
        .output()
        .unwrap();
    let stderr2 = String::from_utf8_lossy(&output2.stderr);
    let events2 = fs::read_to_string(&events_file2).unwrap();
    let summary2 = fs::read_to_string(&summary_file2).unwrap();
    assert_eq!(output2.status.code(), Some(0), "stderr: {stderr2}");
    assert!(!stderr2.contains(override_secret), "{stderr2}");
    assert!(!events2.contains(override_secret), "{events2}");
    assert!(!summary2.contains(override_secret), "{summary2}");
    assert!(summary2.contains("[REDACTED]"), "{summary2}");
}

#[test]
fn step_summary_records_503_recovery_exhausted_chain_and_refuses_symlinks_and_out_dir_on_failure() {
    let secret = "dummy-summary-503-secret-61";

    // 1. Recovered 503 transient failure writes both attempts to GITHUB_STEP_SUMMARY.
    let dir = scratch();
    let out_dir = dir.join("out");
    let operator = dir.join("operator.yaml");
    let script_file = dir.join("script.json");
    let summary_file = dir.join("summary.md");
    fs::write(&operator, TWO_MODEL_CONFIG).unwrap();
    fs::write(
        &script_file,
        json!({
            "models": {
                "opencode/glm-5.3": [
                    {
                        "error": {
                            "class": "transient",
                            "status": 503,
                            "message": format!("busy for {secret}"),
                            "retry_after_ms": 0
                        },
                        "usage": {"input_tokens": 50}
                    },
                    {
                        "text": GOOD_ANSWER,
                        "usage": {"input_tokens": 110, "output_tokens": 22}
                    }
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&summary_file, "").unwrap();
    let out = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--operator-config")
        .arg(&operator)
        .arg("--fake-script")
        .arg(&script_file)
        .env("OPENCODE_API_KEY", secret)
        .env("GITHUB_STEP_SUMMARY", &summary_file)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let summary = fs::read_to_string(&summary_file).unwrap();
    assert!(!summary.contains(secret), "{summary}");
    assert!(summary.contains("[REDACTED]"), "{summary}");
    assert!(
        summary.contains("| 1 | `opencode/glm-5.3` | 1 | transient | 503 |"),
        "{summary}"
    );
    assert!(
        summary.contains("| 2 | `opencode/glm-5.3` | 1 | ok | - |"),
        "{summary}"
    );

    // 2. Exhausted chain preserves failed attempts even when exit=1 and no sink runs.
    let dir_ex = scratch();
    let out_dir_ex = dir_ex.join("out");
    let operator_ex = dir_ex.join("operator.yaml");
    let script_ex = dir_ex.join("script.json");
    let summary_ex = dir_ex.join("exhausted-summary.md");
    fs::write(&operator_ex, TWO_MODEL_CONFIG).unwrap();
    fs::write(
        &script_ex,
        json!({
            "models": {
                "opencode/glm-5.3": [
                    {"error": {"class": "quota", "status": 429, "message": format!("cap {secret}")}}
                ],
                "opencode-go/glm-5.3": [
                    {"error": {"class": "auth", "status": 401, "message": format!("denied {secret}")}}
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    let out_ex = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir_ex)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--operator-config")
        .arg(&operator_ex)
        .arg("--fake-script")
        .arg(&script_ex)
        .arg("--attempt-summary")
        .arg(&summary_ex)
        .env("OPENCODE_API_KEY", secret)
        .output()
        .unwrap();
    assert_eq!(out_ex.status.code(), Some(1));
    assert!(!out_dir_ex.exists(), "failed run must not create out_dir");
    let ex_text = fs::read_to_string(&summary_ex).unwrap();
    assert!(!ex_text.contains(secret), "{ex_text}");
    assert!(
        ex_text.contains("| 1 | `opencode/glm-5.3` | 1 | quota | 429 |"),
        "{ex_text}"
    );
    assert!(
        ex_text.contains("moved to `opencode-go/glm-5.3`"),
        "{ex_text}"
    );
    assert!(
        ex_text.contains("| 1 | `opencode-go/glm-5.3` | 1 | auth | 401 |"),
        "{ex_text}"
    );

    // 3. On failure, an attempt-summary path inside `--out-dir` is refused and creates nothing.
    let dir_out = scratch();
    let out_dir_fail = dir_out.join("out");
    let op_fail = dir_out.join("operator.yaml");
    let script_fail = dir_out.join("script.json");
    fs::write(&op_fail, TWO_MODEL_CONFIG).unwrap();
    fs::write(
        &script_fail,
        json!({"turns": [
            {"error": {"class": "auth", "status": 401, "message": "denied"}},
            {"error": {"class": "auth", "status": 401, "message": "denied"}}
        ]})
        .to_string(),
    )
    .unwrap();
    let out_fail = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir_fail)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--operator-config")
        .arg(&op_fail)
        .arg("--fake-script")
        .arg(&script_fail)
        .arg("--attempt-summary")
        .arg(out_dir_fail.join("attempts.md"))
        .env("OPENCODE_API_KEY", secret)
        .output()
        .unwrap();
    assert_eq!(out_fail.status.code(), Some(1));
    assert!(
        !out_dir_fail.exists(),
        "must never write to out_dir on failure"
    );

    // 4. Symlink refusal: target file stays untouched.
    #[cfg(unix)]
    {
        let dir_sym = scratch();
        let target = dir_sym.join("victim.md");
        fs::write(&target, "untouched\n").unwrap();
        let link = dir_sym.join("summary-link.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let op_sym = dir_sym.join("operator.yaml");
        let script_sym = dir_sym.join("script.json");
        fs::write(&op_sym, TWO_MODEL_CONFIG).unwrap();
        fs::write(
            &script_sym,
            json!({"turns": [{"text": GOOD_ANSWER}]}).to_string(),
        )
        .unwrap();
        let out_sym = Command::new(BIN)
            .arg("--out-dir")
            .arg(dir_sym.join("out"))
            .args(["--provider", "fake", "--tier", "default"])
            .arg("--operator-config")
            .arg(&op_sym)
            .arg("--fake-script")
            .arg(&script_sym)
            .arg("--attempt-summary")
            .arg(&link)
            .env("OPENCODE_API_KEY", secret)
            .output()
            .unwrap();
        assert_eq!(out_sym.status.code(), Some(0));
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
        let stderr_sym = String::from_utf8_lossy(&out_sym.stderr);
        assert!(stderr_sym.contains("symlink"), "{stderr_sym}");
    }
}

#[test]
fn rejected_answer_after_resend_reports_actual_attempt_error_and_moved_to_on_response_received() {
    let script = json!({
        "turns": [
            {
                "error": {
                    "class": "transient",
                    "status": 503,
                    "message": "busy",
                    "retry_after_ms": 0
                },
                "usage": {"input_tokens": 10}
            },
            {
                "text": "invalid",
                "usage": {"input_tokens": 20, "output_tokens": 5}
            },
            {
                "text": "invalid again",
                "usage": {"input_tokens": 30, "output_tokens": 6}
            },
            {
                "text": GOOD_ANSWER,
                "usage": {"input_tokens": 40, "output_tokens": 7}
            }
        ]
    });
    let run = run_chain(
        TWO_MODEL_CONFIG,
        &script,
        &[("OPENCODE_API_KEY", "dummy-key-61")],
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("model=opencode/glm-5.3 attempt=2 class=bad-result action=repair"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "model=opencode/glm-5.3 attempt=1 class=bad-result action=move(to=opencode-go/glm-5.3)"
        ),
        "{stderr}"
    );

    let events = run.events();
    let responses: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"] == "response_received")
        .collect();
    assert_eq!(responses.len(), 4, "{responses:?}");
    // Request 1: transient 503 on attempt 1.
    assert_eq!(responses[0]["attempt"], 1);
    assert_eq!(responses[0]["error"]["class"], "transient");
    // Request 2: rejected answer on attempt 2 (after resend), with bad-result error and usage.
    assert_eq!(responses[1]["attempt"], 2);
    assert_eq!(responses[1]["error"]["class"], "bad-result");
    assert_eq!(responses[1]["error"]["attempt"], 2);
    assert_eq!(responses[1]["input_tokens"], 20);
    assert!(responses[1].get("moved_to").is_none());
    // Request 3: second rejected answer on repair turn -> bad-result error + moved_to.
    assert_eq!(responses[2]["attempt"], 1);
    assert_eq!(responses[2]["error"]["class"], "bad-result");
    assert_eq!(responses[2]["moved_to"], "opencode-go/glm-5.3");
    assert_eq!(responses[2]["input_tokens"], 30);
    // Request 4: accepted answer on model 2.
    assert_eq!(responses[3]["model"], "opencode-go/glm-5.3");
    assert!(responses[3].get("error").is_none());

    // Usage counted exactly once per request.
    let finished = events.last().unwrap();
    assert_eq!(finished["input_tokens"], 100);
    assert_eq!(finished["output_tokens"], 18);
}

#[test]
fn repair_request_failing_with_401_reports_auth_error_not_stale_validation_error() {
    let single_model_cfg = r#"version: 1
providers:
  - id: opencode
    origin: https://opencode.ai/inference
models:
  chains:
    default: [opencode/glm-5.3]
"#;
    let secret = "dummy-repair-401-secret-61";
    let script = json!({
        "turns": [
            {"text": "invalid without block"},
            {
                "error": {
                    "class": "auth",
                    "status": 401,
                    "message": format!("unauthorized {secret}")
                }
            }
        ]
    });
    let run = run_chain(
        single_model_cfg,
        &script,
        &[("OPENCODE_API_KEY", secret)],
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(1), "stderr: {stderr}");
    run.assert_wrote_nothing();
    assert!(!stderr.contains(secret), "secret leaked: {stderr}");
    let final_line = stderr
        .lines()
        .find(|l| l.contains("the review failed:"))
        .expect("expected final failure line");
    assert!(
        final_line.contains("auth error: unauthorized [REDACTED]"),
        "expected 401 auth error, got: {final_line}"
    );
    assert!(
        !final_line.contains("opencode-review-result"),
        "stale validation error leaked into final error: {final_line}"
    );
}

/// Writes an operator file that loads `catalogs` and binds no credential itself, so the only
/// credential comes from the first catalog's default.
fn write_custom_catalog_operator(dir: &Path, catalogs: &[&str]) -> PathBuf {
    fs::write(
        dir.join("custom-models.yaml"),
        r#"models:
  - model: custom/model
    wire-format: openai-chat
    origin: https://custom.example.test
    credential-env: CUSTOM_CATALOG_KEY
"#,
    )
    .unwrap();
    let load: String = catalogs
        .iter()
        .map(|c| format!("    - catalog: {c}\n"))
        .collect();
    let operator = dir.join("operator.yaml");
    fs::write(
        &operator,
        format!(
            "version: 1\nplugins:\n  load:\n{load}providers:\n  - id: custom\n    origin: https://custom.example.test\nmodels:\n  chains:\n    default: [custom/model]\n"
        ),
    )
    .unwrap();
    operator
}

fn run_custom_catalog(dir: &Path, operator: &Path, out_dir: &Path, secret: &str) -> Output {
    let script_file = dir.join("script.json");
    fs::write(
        &script_file,
        json!({"turns": [{"text": GOOD_ANSWER}]}).to_string(),
    )
    .unwrap();
    Command::new(BIN)
        .arg("--out-dir")
        .arg(out_dir)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--operator-config")
        .arg(operator)
        .arg("--fake-script")
        .arg(&script_file)
        .arg("--fake-events")
        .arg(dir.join("events.jsonl"))
        .env("CUSTOM_CATALOG_KEY", secret)
        .output()
        .unwrap()
}

#[test]
fn a_reused_output_directory_named_after_a_catalog_credential_exits_2_redacted() {
    let secret = "dummy-catalog-secret-in-out-dir-61";
    let dir = scratch();
    let operator = write_custom_catalog_operator(&dir, &["custom-models.yaml"]);
    let out_dir = dir.join(secret);
    fs::create_dir_all(&out_dir).unwrap();
    fs::write(out_dir.join("result.json"), "{\"earlier\": true}").unwrap();

    let output = run_custom_catalog(&dir, &operator, &out_dir, secret);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        !stderr.contains(secret),
        "secret leaked in stderr: {stderr}"
    );
    assert!(stderr.contains("[REDACTED]"), "{stderr}");
    assert_eq!(
        fs::read_to_string(out_dir.join("result.json")).unwrap(),
        "{\"earlier\": true}"
    );
    assert!(
        !dir.join("events.jsonl").exists(),
        "the review started before the output check"
    );
}

#[test]
fn an_unreadable_second_catalog_hides_its_path_and_redacts_the_first_catalog_credential() {
    let secret = "dummy-catalog-secret-in-catalog-path-61";
    let dir = scratch();
    let missing = format!("{secret}-missing-catalog.yaml");
    let operator = write_custom_catalog_operator(&dir, &["custom-models.yaml", &missing]);
    let out_dir = dir.join("out");

    let output = run_custom_catalog(&dir, &operator, &out_dir, secret);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        !stderr.contains(secret),
        "secret leaked in stderr: {stderr}"
    );
    assert!(
        !stderr.contains("missing-catalog.yaml"),
        "catalog path shown: {stderr}"
    );
    for expected in [
        "<catalog>",
        "operator layer, operator file",
        "it does not exist",
    ] {
        assert!(stderr.contains(expected), "`{stderr}` lacks `{expected}`");
    }
    assert!(!out_dir.exists());
    assert!(!dir.join("events.jsonl").exists());
}

#[test]
fn an_operator_file_error_redacts_a_credential_from_a_catalog_the_action_inputs_load() {
    let secret = "dummy-catalog-secret-in-operator-path-61";
    let dir = scratch();
    // The Action inputs load the catalog. The operator file parses as YAML but fails the strict
    // parse, so its error names its own path, which holds the catalog's credential value.
    let inputs = write_custom_catalog_operator(&dir, &["custom-models.yaml"]);
    let operator = dir.join(format!("{secret}-operator.yaml"));
    fs::write(&operator, "version: 1\nno-such-key: true\n").unwrap();
    let script_file = dir.join("script.json");
    fs::write(
        &script_file,
        json!({"turns": [{"text": GOOD_ANSWER}]}).to_string(),
    )
    .unwrap();
    let out_dir = dir.join("out");

    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--action-inputs")
        .arg(&inputs)
        .arg("--operator-config")
        .arg(&operator)
        .arg("--fake-script")
        .arg(&script_file)
        .env("CUSTOM_CATALOG_KEY", secret)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        !stderr.contains(secret),
        "secret leaked in stderr: {stderr}"
    );
    for expected in ["[REDACTED]-operator.yaml", "no-such-key"] {
        assert!(stderr.contains(expected), "`{stderr}` lacks `{expected}`");
    }
    assert!(!out_dir.exists());
}

#[test]
fn a_repeated_origin_skips_or_runs_a_keyless_model_the_same_in_either_entry_order() {
    let secret = "dummy-catalog-secret-repeated-origin-61";
    for order in ["inherited first", "explicit first"] {
        let dir = scratch();
        fs::write(
            dir.join("mixed-models.yaml"),
            r#"models:
  - model: custom/paid
    wire-format: openai-chat
    origin: https://custom.example.test
    credential-env: CUSTOM_CATALOG_KEY
  - model: custom/free
    wire-format: openai-chat
    origin: https://custom.example.test
"#,
        )
        .unwrap();
        let inherited = "  - {id: custom, origin: https://custom.example.test}\n";
        let explicit = "  - {id: custom2, origin: https://custom.example.test, credential-env: CUSTOM_CATALOG_KEY}\n";
        let (first, second) = if order == "inherited first" {
            (inherited, explicit)
        } else {
            (explicit, inherited)
        };
        let operator = dir.join("operator.yaml");
        fs::write(
            &operator,
            format!(
                "version: 1\nplugins: {{load: [{{catalog: mixed-models.yaml}}]}}\nproviders:\n{first}{second}models: {{chains: {{default: [custom/free]}}}}\n"
            ),
        )
        .unwrap();
        let script_file = dir.join("script.json");
        fs::write(
            &script_file,
            json!({"turns": [{"text": GOOD_ANSWER}]}).to_string(),
        )
        .unwrap();
        for key in [None, Some(secret)] {
            let out_dir = dir.join(if key.is_some() {
                "out-set"
            } else {
                "out-unset"
            });
            let mut command = Command::new(BIN);
            command
                .arg("--out-dir")
                .arg(&out_dir)
                .args(["--provider", "fake", "--tier", "default"])
                .arg("--operator-config")
                .arg(&operator)
                .arg("--fake-script")
                .arg(&script_file)
                .env_remove("CUSTOM_CATALOG_KEY");
            if let Some(value) = key {
                command.env("CUSTOM_CATALOG_KEY", value);
            }
            let output = command.output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            match key {
                // The explicit entry binds the origin's credential, so the keyless model needs
                // it too: with the variable unset the run stops before any request.
                None => {
                    assert_eq!(output.status.code(), Some(2), "{order}: {stderr}");
                    assert!(
                        stderr.contains(
                            "was skipped because its credential environment variable is not set"
                        ),
                        "{order}: {stderr}"
                    );
                    assert!(!out_dir.exists(), "{order}: {stderr}");
                }
                Some(_) => {
                    assert_eq!(output.status.code(), Some(0), "{order}: {stderr}");
                    assert!(!stderr.contains(secret), "{order}: {stderr}");
                    assert!(out_dir.join("result.json").exists(), "{order}: {stderr}");
                }
            }
        }
    }
}

/// Runs the binary with an optional Action inputs file and the operator file, with
/// `CUSTOM_CATALOG_KEY` set to `secret`.
fn run_operator_layer(dir: &Path, inputs: Option<&Path>, operator: &Path, secret: &str) -> Output {
    let script_file = dir.join("script.json");
    fs::write(
        &script_file,
        json!({"turns": [{"text": GOOD_ANSWER}]}).to_string(),
    )
    .unwrap();
    let mut command = Command::new(BIN);
    command
        .arg("--out-dir")
        .arg(dir.join("out"))
        .args(["--provider", "fake", "--tier", "default"])
        .arg("--operator-config")
        .arg(operator)
        .arg("--fake-script")
        .arg(&script_file)
        .arg("--fake-events")
        .arg(dir.join("events.jsonl"))
        .env("CUSTOM_CATALOG_KEY", secret);
    if let Some(inputs) = inputs {
        command.arg("--action-inputs").arg(inputs);
    }
    command.output().unwrap()
}

/// Asserts that an operator-file error stopped the run with its path and raw diagnostic hidden.
fn assert_hidden_operator_error(dir: &Path, output: &Output, secret: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    for leaked in [secret, "-operator.yaml", "no-such-key"] {
        assert!(!stderr.contains(leaked), "`{leaked}` shown: {stderr}");
    }
    for expected in [
        "invalid config: <operator-config> (operator layer, operator file)",
        "details are hidden",
    ] {
        assert!(stderr.contains(expected), "`{stderr}` lacks `{expected}`");
    }
    assert!(!dir.join("out").exists());
    assert!(!dir.join("events.jsonl").exists());
}

#[test]
fn an_operator_file_error_hides_its_path_when_an_action_inputs_catalog_fails_to_load() {
    let secret = "dummy-catalog-secret-broken-catalog-61";
    let dir = scratch();
    // The Action inputs load a catalog that fails its strict parse, so the credential it names
    // stays unknown. The operator file's error would print its path, which holds that value.
    let inputs = write_custom_catalog_operator(&dir, &["broken-models.yaml"]);
    let catalog = fs::read_to_string(dir.join("custom-models.yaml")).unwrap();
    fs::write(
        dir.join("broken-models.yaml"),
        format!("{catalog}unknown: true\n"),
    )
    .unwrap();
    let operator = dir.join(format!("{secret}-operator.yaml"));
    fs::write(&operator, "version: 1\nno-such-key: true\n").unwrap();

    let output = run_operator_layer(&dir, Some(&inputs), &operator, secret);
    assert_hidden_operator_error(&dir, &output, secret);
}

#[test]
fn an_operator_file_error_redacts_a_credential_from_a_catalog_the_same_file_loads() {
    let secret = "dummy-catalog-secret-same-file-61";
    let dir = scratch();
    // The operator file loads a valid catalog but fails its own strict parse. The catalog it
    // declares still loads, so the error keeps its detail with the credential redacted.
    let valid = write_custom_catalog_operator(&dir, &["custom-models.yaml"]);
    let text = fs::read_to_string(valid).unwrap();
    let operator = dir.join(format!("{secret}-operator.yaml"));
    fs::write(&operator, format!("{text}no-such-key: true\n")).unwrap();

    let output = run_operator_layer(&dir, None, &operator, secret);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        !stderr.contains(secret),
        "secret leaked in stderr: {stderr}"
    );
    for expected in ["[REDACTED]-operator.yaml", "no-such-key"] {
        assert!(stderr.contains(expected), "`{stderr}` lacks `{expected}`");
    }
    assert!(!dir.join("out").exists());
    assert!(!dir.join("events.jsonl").exists());
}

#[test]
fn an_operator_file_error_hides_its_path_when_its_catalog_list_cannot_be_read() {
    let secret = "dummy-catalog-secret-unread-list-61";
    let dir = scratch();
    // The operator file's `plugins.load` holds an entry that is not a mapping, so the catalogs it
    // declares cannot be told apart and their credentials stay unknown.
    let valid = write_custom_catalog_operator(&dir, &["custom-models.yaml", "5"]);
    let text = fs::read_to_string(valid)
        .unwrap()
        .replace("    - catalog: 5\n", "    - 5\n");
    let operator = dir.join(format!("{secret}-operator.yaml"));
    fs::write(&operator, format!("{text}no-such-key: true\n")).unwrap();

    let output = run_operator_layer(&dir, None, &operator, secret);
    assert_hidden_operator_error(&dir, &output, secret);
}

/// A `plugins.load` key that the strict parser decodes to `catalog` without spelling it: the
/// base64 of `catalog` under a `!!binary` tag.
const BINARY_CATALOG_KEY: &str = "!!binary Y2F0YWxvZw==";

#[test]
fn an_operator_file_error_redacts_a_credential_from_a_catalog_under_a_binary_key() {
    let secret = "dummy-catalog-secret-binary-key-61";
    for (case, extra, detail) in [
        ("unknown field", "no-such-key: true\n", "no-such-key"),
        ("duplicate key", "version: 1\n", "duplicate mapping key"),
    ] {
        for key in [BINARY_CATALOG_KEY, "catalog"] {
            let dir = scratch();
            let valid = write_custom_catalog_operator(&dir, &["custom-models.yaml"]);
            let text = fs::read_to_string(valid)
                .unwrap()
                .replace("- catalog:", &format!("- {key}:"));
            let operator = dir.join(format!("{secret}-operator.yaml"));
            fs::write(&operator, format!("{text}{extra}")).unwrap();
            if key == BINARY_CATALOG_KEY {
                let written = fs::read_to_string(&operator).unwrap();
                assert!(!written.contains("catalog") && !written.contains('\\'));
            }

            let output = run_operator_layer(&dir, None, &operator, secret);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(2), "{case}, {key}: {stderr}");
            assert!(
                !stderr.contains(secret),
                "{case}, {key}: secret leaked in stderr: {stderr}"
            );
            for expected in ["[REDACTED]-operator.yaml", detail] {
                assert!(
                    stderr.contains(expected),
                    "{case}, {key}: `{stderr}` lacks `{expected}`"
                );
            }
            assert!(!dir.join("out").exists());
            assert!(!dir.join("events.jsonl").exists());
        }
    }
}

#[test]
fn a_valid_operator_file_loads_a_catalog_under_a_binary_key() {
    let secret = "dummy-catalog-secret-valid-binary-key-61";
    let dir = scratch();
    let valid = write_custom_catalog_operator(&dir, &["custom-models.yaml"]);
    let text = fs::read_to_string(&valid)
        .unwrap()
        .replace("- catalog:", &format!("- {BINARY_CATALOG_KEY}:"));
    fs::write(&valid, text).unwrap();

    let output = run_operator_layer(&dir, None, &valid, secret);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("invalid config"), "{stderr}");
    assert!(
        !stderr.contains(secret),
        "secret leaked in stderr: {stderr}"
    );
    assert!(dir.join("events.jsonl").exists(), "{stderr}");
}

#[test]
fn an_operator_file_error_redacts_a_credential_bound_under_a_binary_provider_key() {
    let secret = "dummy-catalog-secret-binary-provider-key-61";
    let dir = scratch();
    let operator = dir.join(format!("{secret}-operator.yaml"));
    fs::write(
        &operator,
        "version: 1\nproviders:\n  - id: custom\n    origin: https://custom.example.test\n    !!binary Y3JlZGVudGlhbC1lbnY=: CUSTOM_CATALOG_KEY\n",
    )
    .unwrap();

    let output = run_operator_layer(&dir, None, &operator, secret);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        !stderr.contains(secret),
        "secret leaked in stderr: {stderr}"
    );
    assert!(stderr.contains("[REDACTED]-operator.yaml"), "{stderr}");
}

#[test]
fn a_catalog_credential_is_redacted_when_no_provider_names_its_origin() {
    let secret = "dummy-catalog-secret-no-provider-61";
    for (case, extra, detail) in [
        ("valid file", "", "has not configured under `providers`"),
        ("unknown field", "no-such-key: true\n", "no-such-key"),
    ] {
        let dir = scratch();
        let valid = write_custom_catalog_operator(&dir, &["custom-models.yaml"]);
        let text = fs::read_to_string(valid).unwrap().replace(
            "providers:\n  - id: custom\n    origin: https://custom.example.test\n",
            "",
        );
        assert!(!text.contains("providers"), "{text}");
        let operator = dir.join(format!("{secret}-operator.yaml"));
        fs::write(&operator, format!("{text}{extra}")).unwrap();

        let output = run_operator_layer(&dir, None, &operator, secret);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{case}: {stderr}");
        assert!(
            !stderr.contains(secret),
            "{case}: secret leaked in stderr: {stderr}"
        );
        for expected in ["[REDACTED]-operator.yaml", detail] {
            assert!(
                stderr.contains(expected),
                "{case}: `{stderr}` lacks `{expected}`"
            );
        }
    }
}

/// Runs the binary with an operator file whose custom catalog is a FIFO that a writer fills only
/// after `delay`, so catalog loading, part of setup, takes that long. With `chain`, the operator
/// file names a `default` chain and the run takes the chain path. Without it, `--provider fake`
/// takes the single-model path.
#[cfg(unix)]
fn run_with_slow_catalog(chain: bool, delay: std::time::Duration) -> Run {
    let dir = scratch();
    let out_dir = dir.join("out");
    let events_file = dir.join("events.jsonl");
    let answer = dir.join("answer.md");
    fs::write(&answer, GOOD_ANSWER).unwrap();
    let catalog = dir.join("custom.yaml");
    let made = Command::new("mkfifo").arg(&catalog).status().unwrap();
    assert!(made.success(), "mkfifo failed");
    let chains = if chain {
        "providers:\n  - id: custom\n    origin: https://custom.example.test\nmodels:\n  chains:\n    default: [custom/model]\n"
    } else {
        ""
    };
    let operator = dir.join("operator.yaml");
    fs::write(
        &operator,
        format!(
            "version: 1\nsettings:\n  budget:\n    run-time: 1s\nplugins:\n  load:\n    - catalog: custom.yaml\n{chains}"
        ),
    )
    .unwrap();
    let writer = std::thread::spawn(move || {
        // Opening a FIFO to write waits until the binary opens it to read.
        let mut fifo = fs::OpenOptions::new().write(true).open(&catalog).unwrap();
        std::thread::sleep(delay);
        std::io::Write::write_all(
            &mut fifo,
            b"models:\n  - model: custom/model\n    wire-format: openai-chat\n    origin: https://custom.example.test\n    credential-env: CUSTOM_SLOW_KEY\n",
        )
        .unwrap();
    });
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake"])
        .arg("--operator-config")
        .arg(&operator)
        .arg("--fake-answer")
        .arg(&answer)
        .arg("--fake-events")
        .arg(&events_file)
        .env("CUSTOM_SLOW_KEY", "dummy-slow-key")
        .output()
        .unwrap();
    writer.join().unwrap();
    Run {
        out_dir,
        events_file,
        output,
    }
}

/// The run-time budget counts from the start of the CLI. Setup that spends it stops the review
/// before it collects context or sends a request, on the single-model path and on the chain path.
#[cfg(unix)]
#[test]
fn setup_that_spends_the_run_time_budget_stops_the_review_on_both_paths() {
    for chain in [false, true] {
        let run = run_with_slow_catalog(chain, std::time::Duration::ZERO);
        assert_eq!(
            run.code(),
            Some(0),
            "chain: {chain}, stderr: {}",
            run.stderr()
        );
        // Only the chain path names a catalog model on its request.
        let events = run.events();
        let sent = events
            .iter()
            .find(|e| e["event"] == "request_sent")
            .expect("request_sent");
        let model = if chain {
            json!("custom/model")
        } else {
            Value::Null
        };
        assert_eq!(sent["model"], model, "chain: {chain}: {sent}");

        let run = run_with_slow_catalog(chain, std::time::Duration::from_millis(1200));
        let stderr = run.stderr();
        assert_eq!(run.code(), Some(1), "chain: {chain}, stderr: {stderr}");
        assert!(
            stderr.contains("run-time budget exceeded before collecting context"),
            "chain: {chain}, stderr: {stderr}"
        );
        run.assert_wrote_nothing();
        let events = run.events();
        assert!(
            !events.iter().any(|e| e["event"] == "request_sent"),
            "chain: {chain}: {events:?}"
        );
        let finished = events
            .iter()
            .find(|e| e["event"] == "run_finished")
            .expect("run_finished");
        assert_ne!(finished["status"], "ok", "chain: {chain}");
    }
}

/// A named pipe with no reader at the attempt summary path, given by either option, gets a
/// warning and leaves the review's exit code and files alone. The run must end on its own: the
/// test kills it after a time limit and fails.
#[cfg(unix)]
#[test]
fn a_named_pipe_at_the_attempt_summary_path_is_refused_without_waiting() {
    use std::time::{Duration, Instant};
    for option in ["--attempt-summary", "GITHUB_STEP_SUMMARY"] {
        let dir = scratch();
        let out_dir = dir.join("out");
        let answer = dir.join("answer.md");
        fs::write(&answer, GOOD_ANSWER).unwrap();
        let pipe = dir.join("summary.md");
        let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
        assert!(made.success(), "mkfifo failed");

        let mut command = Command::new(BIN);
        command
            .arg("--out-dir")
            .arg(&out_dir)
            .args(["--provider", "fake"])
            .arg("--fake-answer")
            .arg(&answer)
            .env_remove("GITHUB_STEP_SUMMARY")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if option == "GITHUB_STEP_SUMMARY" {
            command.env(option, &pipe);
        } else {
            command.arg(option).arg(&pipe);
        }
        let mut child = command.spawn().unwrap();
        let started = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > Duration::from_secs(20) {
                child.kill().unwrap();
                panic!("{option}: the run waited on the named pipe");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{option}: {stderr}");
        assert!(
            stderr.contains("could not write attempt summary")
                && stderr.contains("not a regular file"),
            "{option}: {stderr}"
        );
        assert!(out_dir.join("result.json").is_file(), "{option}");
    }
}

/// `grants.env-allowlist` refuses a catalog row's credential variable, even one whose name the
/// secret-name rule does not match. When a `providers` entry configures the row's origin without
/// `credential-env`, the row binds its variable, and the name check refuses it. When no entry
/// configures the origin, the variable's value is still in the secret store, and the value check
/// refuses it. Neither error shows the value.
#[test]
fn a_grant_of_a_catalog_credential_variable_fails_to_load() {
    let secret = "dummy-catalog-grant-secret-61";
    for (case, providers, expected) in [
        (
            "bound",
            "providers:\n  - id: custom\n    origin: https://custom.example.test\n",
            "is the `credential-env` of a provider",
        ),
        ("unbound", "", "contains a provider credential"),
    ] {
        let dir = scratch();
        fs::write(
            dir.join("custom-models.yaml"),
            "models:\n  - model: custom/model\n    wire-format: openai-chat\n    origin: https://custom.example.test\n    credential-env: CUSTOM_GATEWAY_LOGIN\n",
        )
        .unwrap();
        let operator = dir.join("operator.yaml");
        fs::write(
            &operator,
            format!(
                "version: 1\nplugins:\n  load:\n    - catalog: custom-models.yaml\n{providers}grants:\n  env-allowlist: [CUSTOM_GATEWAY_LOGIN]\n"
            ),
        )
        .unwrap();
        let answer = dir.join("answer.md");
        fs::write(&answer, GOOD_ANSWER).unwrap();
        let out_dir = dir.join("out");
        let output = Command::new(BIN)
            .arg("--out-dir")
            .arg(&out_dir)
            .args(["--provider", "fake"])
            .arg("--operator-config")
            .arg(&operator)
            .arg("--fake-answer")
            .arg(&answer)
            .env("CUSTOM_GATEWAY_LOGIN", secret)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{case}: {stderr}");
        assert!(!stderr.contains(secret), "{case}: secret leaked: {stderr}");
        for wanted in ["grants.env-allowlist[0]", expected] {
            assert!(
                stderr.contains(wanted),
                "{case}: `{stderr}` lacks `{wanted}`"
            );
        }
        assert!(!out_dir.exists(), "{case}: a refused config writes nothing");
    }
}
