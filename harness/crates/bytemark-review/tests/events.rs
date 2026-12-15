//! Runs the real `bytemark-review` binary on the fake provider and checks the run events, the
//! `usage-log` lines, secret removal and observer failures.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");
const KEY_ENV: &str = "BYTEMARK_FAKE_PROVIDER_KEY";
/// A planted dummy provider key. It is shaped like no real provider's key.
const KEY: &str = "bytemark-dummy-key-58-not-a-secret";
const NINE: [&str; 9] = [
    "run_started",
    "plugin_loaded",
    "skill_loaded",
    "request_sent",
    "response_received",
    "tool_called",
    "tool_result",
    "finding_produced",
    "run_finished",
];

fn scratch() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "events-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[derive(Clone)]
enum Input {
    Answer(String),
    Script(String),
}

#[derive(Default)]
struct Opts<'a> {
    events: bool,
    /// The event file's path inside the scratch directory, in place of `events.jsonl`.
    events_at: Option<&'a str>,
    /// Runs on the scratch directory before the review.
    prepare: Option<fn(&Path)>,
    observers: Option<&'a str>,
    key: bool,
    /// The planted key's value, in place of `KEY`.
    key_text: Option<&'a str>,
    /// Write the attempt summary table to the scratch directory.
    summary: bool,
}

struct Run {
    out_dir: PathBuf,
    events_file: PathBuf,
    summary_file: PathBuf,
    output: Output,
}

impl Run {
    fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).into_owned()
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

    fn names(&self) -> Vec<String> {
        self.events()
            .iter()
            .map(|e| e["event"].as_str().unwrap().to_string())
            .collect()
    }

    /// The written review: `result.json` and `review-body.md`, or `None` for each one missing.
    fn outputs(&self) -> [Option<Vec<u8>>; 2] {
        ["result.json", "review-body.md"].map(|name| fs::read(self.out_dir.join(name)).ok())
    }

    fn usage_lines(&self) -> Vec<String> {
        self.stderr()
            .lines()
            .filter(|l| l.starts_with("bytemark-review: usage:"))
            .map(str::to_string)
            .collect()
    }

    fn summary(&self) -> String {
        fs::read_to_string(&self.summary_file).unwrap_or_default()
    }
}

fn review(input: &Input, opts: Opts) -> Run {
    let dir = scratch();
    let out_dir = dir.join("out");
    let events_file = dir.join(opts.events_at.unwrap_or("events.jsonl"));
    if let Some(prepare) = opts.prepare {
        prepare(&dir);
    }
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake"]);
    match input {
        Input::Answer(text) => {
            fs::write(dir.join("answer.md"), text).unwrap();
            cmd.arg("--fake-answer").arg(dir.join("answer.md"));
        }
        Input::Script(text) => {
            fs::write(dir.join("script.json"), text).unwrap();
            cmd.arg("--fake-script").arg(dir.join("script.json"));
        }
    }
    if opts.events {
        cmd.arg("--fake-events").arg(&events_file);
    }
    let summary_file = dir.join("summary.md");
    if opts.summary {
        cmd.arg("--attempt-summary").arg(&summary_file);
    }
    if let Some(mode) = opts.observers {
        cmd.args(["--fake-observers", mode]);
    }
    if let Some(key) = opts.key_text {
        cmd.env(KEY_ENV, key);
    } else if opts.key {
        cmd.env(KEY_ENV, KEY);
    } else {
        cmd.env_remove(KEY_ENV);
    }
    Run {
        out_dir,
        events_file,
        summary_file,
        output: cmd.output().unwrap(),
    }
}

/// A final answer whose one finding quotes the key in its title, summary and evidence.
fn answer_with_key(summary: &str) -> String {
    let block = json!({
        "merge_risk": 2,
        "max_severity": "low",
        "findings": [{"id": "F1", "file": "src/lib.rs", "line": 3, "severity": "low",
                      "title": format!("Key {KEY} in a log line"), "summary": summary,
                      "evidence": [format!("src/lib.rs:3 prints {KEY}")]}]
    });
    format!(
        "I read the diff.\n\n## Summary\nOne leak.\n\n```opencode-review-result\n{block}\n```\n"
    )
}

fn plain_answer() -> String {
    "## Summary\nFine.\n\n```opencode-review-result\n{\"merge_risk\":1}\n```\n".to_string()
}

/// A scripted review: one skill, a turn that calls a tool, then the final answer.
fn script(final_answer: &str) -> Input {
    Input::Script(
        json!({
            "skills": [{"profile": "default", "name": "blast-radius",
                        "text": format!("Never print {KEY}.")}],
            "turns": [
                {"tool_calls": [{"id": "c1", "tool": "read",
                                 "arguments": format!(r#"{{"path":"src/lib.rs","token":"{KEY}"}}"#)}],
                 "usage": {"input_tokens": 1200, "output_tokens": 80, "cost": 0.0042}},
                {"text": final_answer, "usage": {"input_tokens": 1500, "output_tokens": 300}}
            ]
        })
        .to_string(),
    )
}

/// A scripted review whose second request fails with the key in the provider's message.
fn failing_script() -> Input {
    Input::Script(
        json!({
            "turns": [
                {"tool_calls": [{"id": "c1", "tool": "grep", "arguments": "{}"}],
                 "usage": {"input_tokens": 900, "cost": 0.001}},
                {"error": {"class": "transient", "message": format!("upstream reset for {KEY}"), "should_retry": false}}
            ]
        })
        .to_string(),
    )
}

#[test]
fn a_scripted_review_emits_the_nine_events_in_seq_order() {
    let run = review(
        &script(&answer_with_key("Short.")),
        Opts {
            events: true,
            ..Opts::default()
        },
    );
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let events = run.events();
    let names = run.names();
    assert_eq!(names.first().map(String::as_str), Some("run_started"));
    assert_eq!(names.last().map(String::as_str), Some("run_finished"));
    for name in NINE {
        assert!(names.iter().any(|n| n == name), "no {name} in {names:?}");
    }
    // Each event's first place follows the lifecycle order.
    let first: Vec<usize> = NINE
        .iter()
        .map(|name| names.iter().position(|n| n == name).unwrap())
        .collect();
    assert!(first.is_sorted(), "{names:?}");
    let run_id = &events[0]["run_id"];
    for (i, event) in events.iter().enumerate() {
        let keys: Vec<&str> = event
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        for key in ["schema_version", "run_id", "seq", "time", "event"] {
            assert!(keys.contains(&key), "{key} missing from {event}");
        }
        assert_eq!(event["schema_version"], 1);
        assert_eq!(&event["run_id"], run_id);
        assert_eq!(event["seq"], (i + 1) as u64, "{event}");
    }
    let plugins: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"] == "plugin_loaded")
        .collect();
    let ids: Vec<&str> = plugins
        .iter()
        .map(|e| e["plugin"].as_str().unwrap())
        .collect();
    let expected_ids: Vec<&str> = [
        cfg!(feature = "read").then_some("read"),
        cfg!(feature = "scan-read").then_some("scan-read"),
        cfg!(feature = "grep").then_some("grep"),
        cfg!(feature = "find").then_some("find"),
        cfg!(feature = "jq").then_some("jq"),
        cfg!(feature = "diff").then_some("diff"),
        cfg!(feature = "git-log").then_some("git-log"),
        cfg!(feature = "git-blame").then_some("git-blame"),
        cfg!(feature = "github-pr").then_some("github-pr"),
        Some("anthropic-messages"),
        Some("openai-chat"),
        Some("openai-responses"),
        cfg!(feature = "pr-context").then_some("pr-context"),
        Some("budget"),
        Some("opencode"),
        Some("opencode-go"),
        Some("custom"),
        Some("schema"),
        cfg!(feature = "in-diff").then_some("in-diff"),
        Some("json-file"),
        cfg!(feature = "usage-log").then_some("usage-log"),
        Some("fake"),
        Some("fake-event-recorder"),
        Some("markdown"),
    ]
    .into_iter()
    .flatten()
    .collect();
    assert_eq!(ids, expected_ids);
    for plugin in plugins {
        assert_eq!(plugin["form"], "built-in");
        assert_eq!(plugin["source"], "built-in");
    }
    let finding = events
        .iter()
        .find(|e| e["event"] == "finding_produced")
        .unwrap();
    assert_eq!(finding["summary"], "Short.");
    assert!(finding.get("body").is_none());
    let finished = events.last().unwrap();
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["input_tokens"], 2700);
    assert_eq!(finished["output_tokens"], 380);
    assert_eq!(finished["cost"], 0.0042);
    assert_eq!(finished["findings_kept"], 1);
    let mut expected_dropped = serde_json::Map::new();
    expected_dropped.insert("schema".into(), json!(0));
    #[cfg(feature = "in-diff")]
    expected_dropped.insert("in-diff".into(), json!(0));
    assert_eq!(
        finished["findings_dropped"],
        Value::Object(expected_dropped)
    );
}

#[test]
fn a_plain_review_emits_no_skill_or_tool_event() {
    let run = review(
        &Input::Answer(plain_answer()),
        Opts {
            events: true,
            ..Opts::default()
        },
    );
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let names = run.names();
    for name in [
        "skill_loaded",
        "tool_called",
        "tool_result",
        "finding_produced",
    ] {
        assert!(!names.iter().any(|n| n == name), "{name} in {names:?}");
    }
    assert_eq!(names.last().map(String::as_str), Some("run_finished"));
}

/// The inputs that the observer checks run: good and failed reviews, plain and scripted.
fn inputs() -> Vec<Input> {
    vec![
        script(&answer_with_key("Short.")),
        Input::Answer(plain_answer()),
        Input::Answer("## Summary\nNo block.\n".to_string()),
        failing_script(),
    ]
}

#[test]
fn every_observer_on_or_none_gives_the_same_review_and_status() {
    for input in inputs() {
        let on = review(
            &input,
            Opts {
                events: true,
                ..Opts::default()
            },
        );
        let off = review(
            &input,
            Opts {
                observers: Some("none"),
                ..Opts::default()
            },
        );
        assert_eq!(on.code(), off.code(), "stderr: {}", on.stderr());
        assert_eq!(on.outputs(), off.outputs());
        #[cfg(feature = "usage-log")]
        assert!(!on.usage_lines().is_empty());
        assert!(off.usage_lines().is_empty(), "{}", off.stderr());
        assert_eq!(on.names().last().map(String::as_str), Some("run_finished"));
    }
}

#[test]
fn a_full_observer_never_receives_the_planted_key() {
    for input in [
        script(&answer_with_key(&format!("It prints {KEY}."))),
        failing_script(),
    ] {
        let run = review(
            &input,
            Opts {
                events: true,
                key: true,
                ..Opts::default()
            },
        );
        let events = fs::read_to_string(&run.events_file).unwrap();
        assert!(!events.contains(KEY), "an event holds the key: {events}");
        assert!(
            events.contains("[REDACTED]"),
            "the key was never planted: {events}"
        );
        assert!(!run.stdout().contains(KEY), "{}", run.stdout());
        assert!(!run.stderr().contains(KEY), "{}", run.stderr());
    }
}

#[test]
fn a_failing_observer_changes_neither_the_review_nor_the_status() {
    for input in inputs() {
        let baseline = review(
            &input,
            Opts {
                observers: Some("none"),
                key: true,
                ..Opts::default()
            },
        );
        for mode in ["panic", "error"] {
            let run = review(
                &input,
                Opts {
                    events: true,
                    observers: Some(mode),
                    key: true,
                    ..Opts::default()
                },
            );
            assert_eq!(run.code(), baseline.code(), "{mode}: {}", run.stderr());
            assert_eq!(run.outputs(), baseline.outputs(), "{mode}");
            let stderr = run.stderr();
            assert!(
                stderr.contains(
                    "warning: observer `fake-failing-observer` failed and gets no more events"
                ),
                "{mode}: {stderr}"
            );
            assert!(!stderr.contains(KEY), "{mode}: {stderr}");
            assert!(stderr.contains("[REDACTED]"), "{mode}: {stderr}");
            if mode == "panic" {
                assert!(
                    stderr.contains("bytemark-review: internal error at "),
                    "{stderr}"
                );
            }
            // The observers after it still get every event.
            assert_eq!(run.names().last().map(String::as_str), Some("run_finished"));
            #[cfg(feature = "usage-log")]
            assert!(!run.usage_lines().is_empty(), "{mode}: {stderr}");
        }
    }
}

#[cfg(feature = "usage-log")]
#[test]
fn usage_log_writes_one_line_per_attempt() {
    let run = review(&script(&answer_with_key("Short.")), Opts::default());
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let lines = run.usage_lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].starts_with(
            "bytemark-review: usage: request=1 input_tokens=1200 output_tokens=80 cost_usd=0.0042 duration_ms="
        ),
        "{lines:?}"
    );
    assert!(
        lines[1].starts_with(
            "bytemark-review: usage: request=2 input_tokens=1500 output_tokens=300 duration_ms="
        ),
        "{lines:?}"
    );
    assert!(!lines.iter().any(|l| l.contains("error=")), "{lines:?}");

    let run = review(&failing_script(), Opts::default());
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    let lines = run.usage_lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains(" input_tokens=900 cost_usd=0.001 "),
        "{lines:?}"
    );
    assert!(!lines[0].contains("output_tokens"), "{lines:?}");
    assert!(lines[1].ends_with(" error=transient"), "{lines:?}");
}

#[cfg(feature = "usage-log")]
#[test]
fn cached_and_reasoning_tokens_flow_to_usage_log_events_and_attempt_summary() {
    let input = Input::Script(
        json!({
            "turns": [{
                "text": plain_answer(),
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cost": 0.1,
                    "cached_input_tokens": 60,
                    "cache_creation_input_tokens": 25,
                    "reasoning_tokens": 4
                }
            }]
        })
        .to_string(),
    );
    let run = review(
        &input,
        Opts {
            events: true,
            summary: true,
            ..Opts::default()
        },
    );
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let lines = run.usage_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with(
            "bytemark-review: usage: request=1 input_tokens=100 output_tokens=20 cached_input_tokens=60 cache_creation_input_tokens=25 reasoning_tokens=4 cost_usd=0.1 duration_ms="
        ),
        "{lines:?}"
    );
    let events = run.events();
    let response = events
        .iter()
        .find(|e| e["event"] == "response_received")
        .unwrap();
    assert_eq!(response["cached_input_tokens"], 60);
    assert_eq!(response["cache_creation_input_tokens"], 25);
    assert_eq!(response["reasoning_tokens"], 4);
    let finished = events.last().unwrap();
    assert_eq!(finished["cached_input_tokens"], 60);
    assert_eq!(finished["cache_creation_input_tokens"], 25);
    assert_eq!(finished["reasoning_tokens"], 4);
    let summary = run.summary();
    assert!(
        summary.contains(
            "100 in / 20 out, cached_input_tokens=60, cache_creation_input_tokens=25, reasoning_tokens=4,"
        ),
        "{summary}"
    );

    let uncached = review(
        &script(&plain_answer()),
        Opts {
            events: true,
            summary: true,
            ..Opts::default()
        },
    );
    assert_eq!(uncached.code(), Some(0), "stderr: {}", uncached.stderr());
    let events = uncached.events();
    let response = events
        .iter()
        .find(|e| e["event"] == "response_received")
        .unwrap();
    for key in [
        "cached_input_tokens",
        "cache_creation_input_tokens",
        "reasoning_tokens",
    ] {
        assert!(response.get(key).is_none(), "{key} in {response}");
        assert!(
            events.last().unwrap().get(key).is_none(),
            "{key} in run_finished"
        );
        assert!(
            !uncached.usage_lines()[0].contains(key),
            "{:?}",
            uncached.usage_lines()
        );
        assert!(!uncached.summary().contains(key), "{}", uncached.summary());
    }
}

#[test]
fn a_long_summary_is_cut_in_the_event_and_kept_whole_in_the_result() {
    let long = "é".repeat(4096);
    let run = review(
        &script(&answer_with_key(&long)),
        Opts {
            events: true,
            ..Opts::default()
        },
    );
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let result: Value =
        serde_json::from_slice(&fs::read(run.out_dir.join("result.json")).unwrap()).unwrap();
    assert_eq!(result["findings"][0]["summary"], long);
    let events = run.events();
    let finding = events
        .iter()
        .find(|e| e["event"] == "finding_produced")
        .unwrap();
    assert_eq!(finding["summary"].as_str().unwrap().len(), 4096);
    assert_eq!(finding["text_cut"], json!({"summary": 4096}));
    assert_eq!(events.last().unwrap()["text_fields_cut"], 1);
}

#[test]
fn a_script_and_an_answer_together_are_invalid_input() {
    let dir = scratch();
    fs::write(dir.join("a"), "x").unwrap();
    for args in [
        vec!["--fake-answer", "a", "--fake-script", "a"],
        vec!["--fake-answer", "a", "--fake-observers", "some"],
    ] {
        let output = Command::new(BIN)
            .current_dir(&dir)
            .args(["--out-dir", "out", "--provider", "fake"])
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn invalid_arguments_never_echo_values_before_credentials_are_known() {
    for args in [vec![KEY], vec!["--fake-observers", KEY]] {
        let output = Command::new(BIN)
            .env_remove(KEY_ENV)
            .args(["--out-dir", "x", "--provider", "fake"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("argument") || stderr.contains("takes none"),
            "{stderr}"
        );
        assert!(!stderr.contains(KEY), "{stderr}");
    }
}

#[test]
fn cut_totals_include_the_final_error() {
    let input = Input::Script(
        json!({
            "turns": [{"error": {"class": "transient", "message": "文".repeat(5000), "should_retry": false}}]
        })
        .to_string(),
    );
    let run = review(
        &input,
        Opts {
            events: true,
            ..Opts::default()
        },
    );
    assert_eq!(run.code(), Some(1));
    let events = run.events();
    let finished = events.last().unwrap();
    let cuts: Vec<_> = events
        .iter()
        .filter_map(|event| event["text_cut"].as_object())
        .flat_map(|fields| fields.values())
        .map(|v| v.as_u64().unwrap())
        .collect();
    assert_eq!(cuts.len(), 2);
    assert_eq!(finished["text_fields_cut"], cuts.len());
    assert_eq!(finished["text_bytes_cut"], cuts.iter().sum::<u64>());
}

#[test]
fn a_recorder_that_cannot_start_leaves_the_review_as_with_no_observer() {
    let input = script(&plain_answer());
    let off = review(
        &input,
        Opts {
            observers: Some("none"),
            ..Opts::default()
        },
    );
    assert_eq!(off.code(), Some(0), "stderr: {}", off.stderr());
    fn existing(dir: &Path) {
        fs::write(dir.join("existing.jsonl"), "unrelated\n").unwrap();
    }
    fn linked(dir: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("out"), dir.join("link")).unwrap();
        #[cfg(not(unix))]
        let _ = dir;
    }
    // Each case: the event path, and what to set up before the run.
    type Case = (&'static str, Option<fn(&Path)>);
    let mut cases: Vec<Case> = vec![
        ("missing/events.jsonl", None),
        ("out/result.json", None),
        ("out/review-body.md", None),
        ("out/../out/result.json", None),
        ("out/RESULT.JSON", None),
        ("out", None),
        ("existing.jsonl", Some(existing)),
    ];
    if cfg!(unix) {
        cases.push(("link/result.json", Some(linked)));
    }
    for (events_at, prepare) in cases {
        let on = review(
            &input,
            Opts {
                events: true,
                events_at: Some(events_at),
                prepare,
                ..Opts::default()
            },
        );
        assert_eq!(on.code(), off.code(), "{events_at}: {}", on.stderr());
        assert_eq!(on.outputs(), off.outputs(), "{events_at}");
        assert!(
            on.stderr().contains(
                "warning: the event recorder is off for this run, and the review goes on"
            ),
            "{events_at}: {}",
            on.stderr()
        );
        // The other observers still run.
        #[cfg(feature = "usage-log")]
        assert_eq!(on.usage_lines().len(), 2, "{events_at}: {}", on.stderr());
    }
    let run = review(
        &input,
        Opts {
            events: true,
            events_at: Some("existing.jsonl"),
            prepare: Some(existing),
            ..Opts::default()
        },
    );
    assert_eq!(fs::read_to_string(&run.events_file).unwrap(), "unrelated\n");
}

#[test]
fn a_failed_request_logs_and_publishes_the_usage_it_reported() {
    let input = Input::Script(
        json!({
            "turns": [
                {"tool_calls": [{"id": "c1", "tool": "grep", "arguments": "{}"}],
                 "usage": {"input_tokens": 900, "cost": 0.5}},
                {"error": {"class": "quota", "message": "spend cap"},
                 "usage": {"input_tokens": 12, "cost": 0.25}}
            ]
        })
        .to_string(),
    );
    let run = review(
        &input,
        Opts {
            events: true,
            ..Opts::default()
        },
    );
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    #[cfg(feature = "usage-log")]
    {
        let lines = run.usage_lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[1].starts_with(
                "bytemark-review: usage: request=2 input_tokens=12 cost_usd=0.25 duration_ms="
            ),
            "{lines:?}"
        );
        assert!(lines[1].ends_with(" error=quota"), "{lines:?}");
        assert!(!lines[1].contains("spend cap"), "{lines:?}");
    }
    let events = run.events();
    let failed = &events[events.len() - 2];
    assert_eq!(failed["event"], "response_received");
    assert_eq!(failed["input_tokens"], 12);
    assert_eq!(failed["cost"], 0.25);
    let finished = events.last().unwrap();
    assert_eq!(finished["input_tokens"], 912);
    assert_eq!(finished["cost"], 0.75);
}

#[test]
fn a_token_total_past_u64_max_does_not_stop_the_review() {
    let turn = |tokens: u64| {
        json!({"tool_calls": [{"id": "c", "tool": "read", "arguments": "{}"}],
               "usage": {"input_tokens": tokens}})
    };
    let input = Input::Script(
        json!({"turns": [turn(u64::MAX), turn(1),
                         {"text": plain_answer(), "usage": {"input_tokens": 5}}]})
        .to_string(),
    );
    let off = review(
        &input,
        Opts {
            observers: Some("none"),
            ..Opts::default()
        },
    );
    let on = review(
        &input,
        Opts {
            events: true,
            ..Opts::default()
        },
    );
    assert_eq!(off.code(), Some(0), "stderr: {}", off.stderr());
    assert_eq!(on.code(), Some(0), "stderr: {}", on.stderr());
    assert_eq!(on.outputs(), off.outputs());
    #[cfg(feature = "usage-log")]
    {
        let lines = on.usage_lines();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[0].contains(&format!(" input_tokens={} ", u64::MAX)),
            "{lines:?}"
        );
        assert!(lines[2].contains(" input_tokens=5 "), "{lines:?}");
    }
    let finished = on.events().pop().unwrap();
    assert_eq!(finished["status"], "ok");
    assert!(finished.get("input_tokens").is_none(), "{finished}");
}

#[test]
fn a_key_inside_the_redaction_marker_never_reaches_an_event_or_the_log() {
    let key = "REDACTED";
    let input = Input::Script(
        json!({"turns": [{"error": {"class": "quota", "message": format!("cap for {key}")}}]})
            .to_string(),
    );
    for observers in ["panic", "error"] {
        let run = review(
            &input,
            Opts {
                events: true,
                observers: Some(observers),
                key_text: Some(key),
                ..Opts::default()
            },
        );
        assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
        let events = fs::read_to_string(&run.events_file).unwrap();
        assert!(!events.contains(key), "{events}");
        assert!(!run.stderr().contains(key), "{}", run.stderr());
        assert_eq!(run.names().last().map(String::as_str), Some("run_finished"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_observer_hitting_the_file_size_limit_cannot_stop_the_review() {
    let mut turns = vec![
        json!({"tool_calls": [{"id": "c", "tool": "read", "arguments": "{}"}],
               "usage": {"input_tokens": 8, "output_tokens": 9, "cost": 0.009}});
        14
    ];
    turns.push(json!({"text": plain_answer()}));
    let script = json!({"turns": turns}).to_string();
    let off = review(
        &Input::Script(script.clone()),
        Opts {
            observers: Some("none"),
            ..Opts::default()
        },
    );
    assert_eq!(off.code(), Some(0));
    let modes: &[bool] = if cfg!(feature = "usage-log") {
        &[true, false]
    } else {
        &[true]
    };
    for &recorder in modes {
        let dir = scratch();
        fs::write(dir.join("script"), &script).unwrap();
        // Both review files fit. Only the event recording or the redirected job log fills up.
        let mut cmd = Command::new("prlimit");
        cmd.current_dir(&dir)
            .args(["--core=0", "--fsize=1024", "--", BIN])
            .args([
                "--out-dir",
                "out",
                "--provider",
                "fake",
                "--fake-script",
                "script",
            ]);
        let limited_file = dir.join("limited");
        if recorder {
            cmd.arg("--fake-events").arg(&limited_file);
        } else {
            cmd.stderr(fs::File::create(&limited_file).unwrap());
        }
        let run = Run {
            out_dir: dir.join("out"),
            events_file: limited_file.clone(),
            summary_file: dir.join("summary.md"),
            output: cmd.output().unwrap(),
        };
        assert_eq!(run.code(), Some(0), "recorder={recorder}: {:?}", run.output);
        assert_eq!(fs::metadata(limited_file).unwrap().len(), 1024);
        assert_eq!(run.outputs(), off.outputs());
    }
}
