//! Run events through the kernel, with fixture plugins: what observers receive, the secrets the
//! kernel removes first, the text bound, and observers that fail.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use plugin_api::{
    API_VERSION, BoxFuture, EVENT_TEXT_LIMIT_BYTES, Form, Level, Manifest, Observer, Plugin,
    PluginError, Provider, ProviderCtx, Request, Response, Review, RunEvent, Sink, SinkCtx, Skill,
    Source, ToolCall, Usage,
};
use review_kernel::{Host, PluginSlot, REDACTED, Registered, Secrets};

const KEY: &str = "dummy-key-for-tests-58";

struct Scripted {
    manifest: Manifest,
    turns: Mutex<VecDeque<Result<Response, PluginError>>>,
}

impl Plugin for Scripted {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for Scripted {
    fn send<'a>(
        &'a self,
        _ctx: &'a ProviderCtx,
        _req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, PluginError>> {
        let next = self.turns.lock().unwrap().pop_front();
        Box::pin(async move { next.unwrap_or_else(|| Err(PluginError::Request("none".into()))) })
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Record,
    Error,
    Panic,
    PanicOnLevel,
}

struct Recorder {
    manifest: Manifest,
    level: Level,
    mode: Mode,
    seen: Arc<Mutex<Vec<RunEvent>>>,
}

impl Plugin for Recorder {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Observer for Recorder {
    fn level(&self) -> Level {
        if let Mode::PanicOnLevel = self.mode {
            panic!("no level for {KEY}");
        }
        self.level
    }

    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
        self.seen.lock().unwrap().push(event.clone());
        match self.mode {
            Mode::Record => Ok(()),
            Mode::Error => Err(PluginError::Transient(format!("broke holding {KEY}"))),
            Mode::Panic | Mode::PanicOnLevel => panic!("broke holding {KEY}"),
        }
    }
}

struct Keep(Arc<Mutex<Vec<Review>>>, Manifest);

impl Plugin for Keep {
    fn manifest(&self) -> &Manifest {
        &self.1
    }
}

impl Sink for Keep {
    fn write<'a>(
        &'a self,
        _ctx: &'a SinkCtx,
        review: &'a Review,
    ) -> BoxFuture<'a, Result<(), PluginError>> {
        self.0.lock().unwrap().push(review.clone());
        Box::pin(async { Ok(()) })
    }
}

type Seen = Arc<Mutex<Vec<RunEvent>>>;

fn observer(id: &str, level: Level, mode: Mode) -> (Registered, Seen) {
    let seen = Seen::default();
    let recorder = Recorder {
        manifest: Manifest::new(id, API_VERSION, []),
        level,
        mode,
        seen: Arc::clone(&seen),
    };
    (
        Registered::new(Form::BuiltIn, PluginSlot::Observer(Box::new(recorder))),
        seen,
    )
}

fn answer(summary: &str) -> String {
    let block = serde_json::json!({
        "merge_risk": 2,
        "findings": [{"id": "F1", "file": "src/lib.rs", "line": 3, "severity": "low",
                      "title": format!("Title {KEY}"), "summary": summary,
                      "evidence": [format!("src/lib.rs:3 {KEY}")]}]
    });
    format!("## Summary\nOk.\n\n```opencode-review-result\n{block}\n```\n")
}

/// Two turns: one tool call, then the final answer.
fn turns(summary: &str) -> Vec<Result<Response, PluginError>> {
    vec![
        Ok(Response::new("")
            .with_tool_calls(vec![ToolCall::new(
                "c1",
                "read",
                format!(r#"{{"path":"{KEY}"}}"#),
            )])
            .with_usage(Usage::new(Some(100), Some(10), Some(0.5)))),
        Ok(Response::new(answer(summary)).with_usage(Usage::new(Some(200), None, Some(0.25)))),
    ]
}

struct Run {
    result: Result<plugin_api::ReviewResult, review_kernel::RunError>,
    reviews: Vec<Review>,
}

fn run(turns: Vec<Result<Response, PluginError>>, observers: Vec<Registered>) -> Run {
    let reviews = Arc::new(Mutex::new(Vec::new()));
    let mut registry = vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(Scripted {
                manifest: Manifest::new("scripted", API_VERSION, []),
                turns: Mutex::new(turns.into()),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Sink(Box::new(Keep(
                Arc::clone(&reviews),
                Manifest::new("keep", API_VERSION, []),
            ))),
        ),
    ];
    registry.extend(observers);
    let host = Host::load(registry)
        .unwrap()
        .with_secrets(Secrets::new([KEY.to_string()]));
    let request = Request::new("review").with_skills(vec![Skill::new(
        "default",
        "blast-radius",
        Source::BuiltIn,
        format!("skill text {KEY}"),
    )]);
    let result = host.review("scripted", &request, Path::new("unused"));
    let reviews = reviews.lock().unwrap().clone();
    Run { result, reviews }
}

fn names(seen: &Seen) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|e| e.name().to_string())
        .collect()
}

fn json(seen: &Seen) -> Vec<serde_json::Value> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .collect()
}

#[test]
fn a_run_publishes_the_nine_events_in_seq_order() {
    let (registered, seen) = observer("full", Level::Full, Mode::Record);
    let run = run(turns("Short."), vec![registered]);
    assert!(run.result.is_ok(), "{:?}", run.result);
    assert_eq!(
        names(&seen),
        [
            "run_started",
            "plugin_loaded",
            "plugin_loaded",
            "plugin_loaded",
            "skill_loaded",
            "request_sent",
            "response_received",
            "tool_called",
            "tool_result",
            "request_sent",
            "response_received",
            "finding_produced",
            "run_finished"
        ]
    );
    let events = json(&seen);
    let run_id = events[0]["run_id"].clone();
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], (i + 1) as u64, "{event}");
        assert_eq!(event["schema_version"], 1, "{event}");
        assert_eq!(event["run_id"], run_id, "{event}");
        assert!(event["time"].as_str().unwrap().ends_with('Z'), "{event}");
    }
    assert_eq!(events[1]["point"], "provider");
    assert_eq!(events[3]["point"], "observer");
    assert_eq!(events[3]["form"], "built-in");
    assert_eq!(events[3]["source"], "built-in");
    assert_eq!(events[8]["status"], "error");
    let finished = events.last().unwrap();
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["input_tokens"], 300);
    assert_eq!(finished["output_tokens"], 10);
    assert_eq!(finished["cost"], 0.75);
    assert_eq!(finished["findings_kept"], 1);
}

#[test]
fn no_observer_sees_a_secret_and_summary_observers_get_no_text() {
    let (full, full_seen) = observer("full", Level::Full, Mode::Record);
    let (summary, summary_seen) = observer("terse", Level::Summary, Mode::Record);
    let mut turns = turns("Leaks the key: dummy-key-for-tests-58.");
    turns.push(Err(PluginError::Auth(format!("bad key {KEY}"))));
    run(turns, vec![full, summary]);
    let full_text = serde_json::to_string(&json(&full_seen)).unwrap();
    let summary_text = serde_json::to_string(&json(&summary_seen)).unwrap();
    for text in [&full_text, &summary_text] {
        assert!(!text.contains(KEY), "an event holds the key: {text}");
    }
    // The key sat in the skill text, the tool arguments and the finding, so the full observer
    // saw redacted text, not an absent field.
    assert!(full_text.contains(REDACTED), "{full_text}");
    assert!(full_text.contains(r#""arguments":"{\"path\":\"[REDACTED]\"}""#));
    for key in ["\"arguments\"", "\"result\"", "\"summary\"", "\"evidence\""] {
        assert!(full_text.contains(key), "{key}");
        assert!(
            !summary_text.contains(key),
            "{key} reached a summary observer"
        );
    }
    assert_eq!(names(&full_seen), names(&summary_seen));
}

#[test]
fn a_failed_attempt_is_published_and_the_run_finishes_failed() {
    let (registered, seen) = observer("full", Level::Full, Mode::Record);
    let run = run(
        vec![Err(PluginError::Quota(format!("spend cap {KEY}")))],
        vec![registered],
    );
    assert!(run.result.is_err());
    let events = json(&seen);
    let response = events
        .iter()
        .find(|e| e["event"] == "response_received")
        .unwrap();
    assert_eq!(response["error"]["class"], "quota");
    assert_eq!(response["error"]["message"], "spend cap [REDACTED]");
    let finished = events.last().unwrap();
    assert_eq!(finished["event"], "run_finished");
    assert_eq!(finished["status"], "failed");
    assert_eq!(finished["findings_kept"], 0);
    assert!(!finished["error"].as_str().unwrap().contains(KEY));
}

#[test]
fn a_failing_observer_changes_nothing_and_the_others_go_on() {
    let baseline = run(turns("Short."), vec![]);
    for (mode, events_seen) in [(Mode::Error, 1), (Mode::Panic, 1), (Mode::PanicOnLevel, 0)] {
        let (failing, failing_seen) = observer("failing", Level::Full, mode);
        let (after, after_seen) = observer("after", Level::Summary, Mode::Record);
        let run = run(turns("Short."), vec![failing, after]);
        assert_eq!(run.result, baseline.result);
        assert_eq!(run.reviews, baseline.reviews);
        assert_eq!(
            failing_seen.lock().unwrap().len(),
            events_seen,
            "it got events after it failed"
        );
        assert_eq!(names(&after_seen).last().unwrap(), "run_finished");
    }
}

#[test]
fn the_bound_cuts_event_text_and_never_the_review() {
    let long = "é".repeat(EVENT_TEXT_LIMIT_BYTES); // twice the limit in bytes
    let (registered, seen) = observer("full", Level::Full, Mode::Record);
    let run = run(turns(&long), vec![registered]);
    assert_eq!(run.reviews[0].result.findings()[0].summary, long);
    let events = json(&seen);
    let finding = events
        .iter()
        .find(|e| e["event"] == "finding_produced")
        .unwrap();
    assert_eq!(
        finding["summary"].as_str().unwrap().len(),
        EVENT_TEXT_LIMIT_BYTES
    );
    assert_eq!(finding["text_cut"]["summary"], EVENT_TEXT_LIMIT_BYTES);
    let finished = events.last().unwrap();
    assert_eq!(finished["text_fields_cut"], 1);
    assert_eq!(finished["text_bytes_cut"], EVENT_TEXT_LIMIT_BYTES);
}

#[test]
fn only_built_in_observers_can_subscribe() {
    let (mut entry, _) = observer("external", Level::Full, Mode::Record);
    entry.form = Form::Declarative;
    let Err(error) = Host::load(vec![entry]) else {
        panic!("a declarative observer loaded");
    };
    let message = error.to_string();
    assert!(
        message.contains("external") && message.contains("built-in"),
        "{message}"
    );
}
