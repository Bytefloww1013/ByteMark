//! Run events through the kernel, with fixture plugins: what observers receive, the secrets the
//! kernel removes first, the text bound, and observers that fail.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use plugin_api::{
    API_VERSION, Answer, BoxFuture, EVENT_TEXT_LIMIT_BYTES, FilterCtx, FindingFilter, Form, Level,
    Manifest, Observer, Plugin, PluginError, Provider, ProviderCtx, Request, Response, Review,
    RunEvent, SendError, Sink, SinkCtx, Skill, Source, ToolCall, Usage,
};
use review_kernel::{AttemptRecord, Host, PluginSlot, REDACTED, Registered, RunError, Secrets};

const KEY: &str = "dummy-key-for-tests-58";

struct Scripted {
    manifest: Manifest,
    turns: Mutex<VecDeque<Result<Response, SendError>>>,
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
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        let next = self.turns.lock().unwrap().pop_front();
        Box::pin(
            async move { next.unwrap_or_else(|| Err(PluginError::Request("none".into()).into())) },
        )
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Record,
    Error,
    Panic,
    PanicOnLevel,
    PanicOnManifest,
}

struct Recorder {
    manifest: Manifest,
    level: Level,
    mode: Mode,
    seen: Arc<Mutex<Vec<RunEvent>>>,
}

impl Plugin for Recorder {
    fn manifest(&self) -> &Manifest {
        if let Mode::PanicOnManifest = self.mode {
            panic!("no manifest for {KEY}");
        }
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
            Mode::Record | Mode::PanicOnManifest => Ok(()),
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
fn turns(summary: &str) -> Vec<Result<Response, SendError>> {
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
    attempts: Vec<AttemptRecord>,
    attempt_summary: Option<String>,
}

fn run(turns: Vec<Result<Response, SendError>>, observers: Vec<Registered>) -> Run {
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
    let attempts = host.last_attempts();
    let attempt_summary = host.attempt_summary_markdown();
    let reviews = reviews.lock().unwrap().clone();
    Run {
        result,
        reviews,
        attempts,
        attempt_summary,
    }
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
fn cached_cache_creation_and_reasoning_tokens_flow_to_events_totals_and_attempt_summary() {
    let (registered, seen) = observer("full", Level::Full, Mode::Record);
    let turns = vec![
        Ok(Response::new("")
            .with_tool_calls(vec![ToolCall::new("c1", "read", "{}")])
            .with_usage(
                Usage::new(Some(100), Some(10), Some(0.5))
                    .with_cached_input_tokens(Some(60))
                    .with_cache_creation_input_tokens(Some(25))
                    .with_reasoning_tokens(Some(3)),
            )),
        Ok(Response::new(answer("Short.")).with_usage(
            Usage::new(Some(200), None, Some(0.25)).with_cached_input_tokens(Some(150)),
        )),
    ];
    let run = run(turns, vec![registered]);
    assert!(run.result.is_ok(), "{:?}", run.result);
    let events = json(&seen);
    let responses: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["event"] == "response_received")
        .collect();
    assert_eq!(responses[0]["cached_input_tokens"], 60);
    assert_eq!(responses[0]["cache_creation_input_tokens"], 25);
    assert_eq!(responses[0]["reasoning_tokens"], 3);
    assert_eq!(responses[1]["cached_input_tokens"], 150);
    assert!(responses[1].get("cache_creation_input_tokens").is_none());
    assert!(responses[1].get("reasoning_tokens").is_none());
    let finished = events.last().unwrap();
    assert_eq!(finished["cached_input_tokens"], 210);
    assert_eq!(finished["cache_creation_input_tokens"], 25);
    assert_eq!(finished["reasoning_tokens"], 3);
    assert_eq!(run.attempts.len(), 2);
    assert_eq!(run.attempts[0].cached_input_tokens, Some(60));
    assert_eq!(run.attempts[0].cache_creation_input_tokens, Some(25));
    assert_eq!(run.attempts[0].reasoning_tokens, Some(3));
    assert_eq!(run.attempts[1].cached_input_tokens, Some(150));
    assert_eq!(run.attempts[1].cache_creation_input_tokens, None);
    assert_eq!(run.attempts[1].reasoning_tokens, None);
    let summary = run.attempt_summary.expect("attempt summary");
    assert!(
        summary
            .contains("cached_input_tokens=60, cache_creation_input_tokens=25, reasoning_tokens=3"),
        "{summary}"
    );
    assert!(summary.contains("cached_input_tokens=150"), "{summary}");
}

#[test]
fn no_observer_sees_a_secret_and_summary_observers_get_no_text() {
    let (full, full_seen) = observer("full", Level::Full, Mode::Record);
    let (summary, summary_seen) = observer("terse", Level::Summary, Mode::Record);
    let mut turns = turns("Leaks the key: dummy-key-for-tests-58.");
    turns.push(Err(PluginError::Auth(format!("bad key {KEY}")).into()));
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
        vec![Err(PluginError::Quota(format!("spend cap {KEY}")).into())],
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

#[test]
fn an_observer_whose_manifest_panics_is_skipped_and_the_review_goes_on() {
    let baseline = run(turns("Short."), vec![]);
    let (panicking, panicking_seen) = observer("broken", Level::Full, Mode::PanicOnManifest);
    let (after, after_seen) = observer("after", Level::Full, Mode::Record);
    let run = run(turns("Short."), vec![panicking, after]);
    assert_eq!(run.result, baseline.result);
    assert_eq!(run.reviews, baseline.reviews);
    assert!(panicking_seen.lock().unwrap().is_empty());
    let loaded: Vec<serde_json::Value> = json(&after_seen)
        .into_iter()
        .filter(|e| e["event"] == "plugin_loaded")
        .map(|e| e["plugin"].clone())
        .collect();
    assert_eq!(loaded, ["scripted", "keep", "after"]);
    assert_eq!(names(&after_seen).last().unwrap(), "run_finished");
}

#[test]
fn a_declarative_observer_is_refused_even_when_its_manifest_panics() {
    let (mut entry, _) = observer("external", Level::Full, Mode::PanicOnManifest);
    entry.form = Form::Declarative;
    let Err(error) = Host::load(vec![entry]) else {
        panic!("a declarative observer loaded");
    };
    assert!(error.to_string().contains("built-in"), "{error}");
}

#[test]
fn a_failed_attempt_keeps_the_usage_it_reported() {
    let (registered, seen) = observer("full", Level::Full, Mode::Record);
    let mut turns = turns("Short.");
    turns.truncate(1);
    turns.push(Err(SendError::new(PluginError::Quota("spend cap".into()))
        .with_usage(Usage::new(Some(12), None, Some(0.25)))));
    let run = run(turns, vec![registered]);
    assert!(run.result.is_err());
    let events = json(&seen);
    let failed = events
        .iter()
        .filter(|e| e["event"] == "response_received")
        .nth(1)
        .unwrap();
    assert_eq!(failed["error"]["class"], "quota");
    assert_eq!(failed["input_tokens"], 12);
    assert_eq!(failed["cost"], 0.25);
    assert!(failed.get("output_tokens").is_none(), "{failed}");
    let finished = events.last().unwrap();
    assert_eq!(finished["status"], "failed");
    assert_eq!(finished["input_tokens"], 112);
    assert_eq!(finished["output_tokens"], 10);
    assert_eq!(finished["cost"], 0.75);
}

#[test]
fn a_token_total_past_u64_max_is_left_off_and_the_review_goes_on() {
    let baseline = run(turns("Short."), vec![]);
    let (registered, seen) = observer("full", Level::Full, Mode::Record);
    let mut turns = turns("Short.");
    let call = |usage| {
        Ok(Response::new("")
            .with_tool_calls(vec![ToolCall::new("c", "read", "{}")])
            .with_usage(usage))
    };
    turns.insert(0, call(Usage::new(Some(u64::MAX), None, Some(f64::NAN))));
    turns.insert(1, call(Usage::new(Some(1), Some(1), None)));
    let run = run(turns, vec![registered]);
    assert!(run.result.is_ok(), "{:?}", run.result);
    assert_eq!(run.reviews.len(), 1);
    assert_eq!(run.reviews[0].result, baseline.reviews[0].result);
    let events = json(&seen);
    let attempts: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["event"] == "response_received")
        .collect();
    // Each attempt keeps its own count; a cost that is not finite is left off.
    assert_eq!(attempts[0]["input_tokens"], u64::MAX);
    assert!(attempts[0].get("cost").is_none(), "{}", attempts[0]);
    assert_eq!(attempts[1]["input_tokens"], 1);
    assert_eq!(attempts[3]["input_tokens"], 200);
    let finished = events.last().unwrap();
    assert_eq!(finished["status"], "ok");
    // The later valid counts do not bring back the lost totals.
    assert!(finished.get("input_tokens").is_none(), "{finished}");
    assert!(finished.get("cost").is_none(), "{finished}");
    assert_eq!(finished["output_tokens"], 11);
}

/// A plugin that counts how often its manifest is read. Implemented for every slot kind.
struct Counting {
    manifest: Manifest,
    reads: Arc<std::sync::atomic::AtomicUsize>,
    answer: String,
    fail: bool,
    drop_findings: bool,
}

impl Counting {
    fn new(id: &str) -> (Self, Arc<std::sync::atomic::AtomicUsize>) {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Counting {
                manifest: Manifest::new(id, API_VERSION, []),
                reads: Arc::clone(&reads),
                answer: String::new(),
                fail: false,
                drop_findings: false,
            },
            reads,
        )
    }
}

impl Plugin for Counting {
    fn manifest(&self) -> &Manifest {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        &self.manifest
    }
}

impl Provider for Counting {
    fn send<'a>(
        &'a self,
        _ctx: &'a ProviderCtx,
        _req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        let text = self.answer.clone();
        Box::pin(async move { Ok(Response::new(text)) })
    }
}

impl FindingFilter for Counting {
    fn filter<'a>(
        &'a self,
        _ctx: &'a FilterCtx,
        mut answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>> {
        if self.fail {
            return Box::pin(async { Err(PluginError::BadResult("filter failed".into())) });
        }
        if self.drop_findings
            && let Some(result) = answer.result.as_mut()
            && let Some(findings) = result.findings.as_mut()
        {
            findings.clear();
        }
        Box::pin(async move { Ok(answer) })
    }
}

impl Sink for Counting {
    fn write<'a>(
        &'a self,
        _ctx: &'a SinkCtx,
        _review: &'a Review,
    ) -> BoxFuture<'a, Result<(), PluginError>> {
        if self.fail {
            return Box::pin(async { Err(PluginError::Config("sink failed".into())) });
        }
        Box::pin(async { Ok(()) })
    }
}

impl Observer for Counting {
    fn level(&self) -> Level {
        Level::Summary
    }

    fn on_event(&self, _event: &RunEvent) -> Result<(), PluginError> {
        Ok(())
    }
}

#[test]
fn a_run_reads_each_plugin_manifest_once_across_all_slots_and_failures() {
    use review_kernel::config::{Config, PluginIds, PluginKind};
    use std::sync::atomic::Ordering;

    // Normal run: provider lookup/send, filter drop counting, sink write, observer recording.
    let (mut provider, provider_reads) = Counting::new("counting-provider");
    provider.answer = answer("Short.");
    let (mut filter, filter_reads) = Counting::new("counting-filter");
    filter.drop_findings = true;
    let (sink, sink_reads) = Counting::new("counting-sink");
    let (obs, observer_reads) = Counting::new("counting-observer");

    let provider_entry = Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider)));
    let filter_entry = Registered::new(Form::BuiltIn, PluginSlot::FindingFilter(Box::new(filter)));
    let sink_entry = Registered::new(Form::BuiltIn, PluginSlot::Sink(Box::new(sink)));
    let obs_entry = Registered::new(Form::BuiltIn, PluginSlot::Observer(Box::new(obs)));
    let (recorder, seen) = observer("after", Level::Full, Mode::Record);
    // An observer whose manifest panics has no id. `active` keeps it, and the host skips it.
    let (broken, broken_seen) = observer("broken", Level::Full, Mode::PanicOnManifest);
    assert_eq!(broken.id(), None);
    let mut plugin_ids = PluginIds::default();
    for entry in [&filter_entry, &sink_entry, &obs_entry, &recorder] {
        let (kind, id) = entry.config_kind().zip(entry.id()).unwrap();
        plugin_ids.add(kind, id);
    }
    assert_eq!(obs_entry.config_kind(), Some(PluginKind::Observers));
    let config = Config::defaults(&plugin_ids);
    let registry = review_kernel::active(
        vec![
            provider_entry,
            filter_entry,
            sink_entry,
            obs_entry,
            broken,
            recorder,
        ],
        &config,
    );
    assert_eq!(registry.len(), 6);
    let host = Host::load(registry)
        .unwrap()
        .with_secrets(Secrets::new([KEY.to_string()]));
    host.review(
        "counting-provider",
        &Request::new("review"),
        Path::new("unused"),
    )
    .unwrap();
    assert!(broken_seen.lock().unwrap().is_empty());
    let events = json(&seen);
    let loaded: Vec<serde_json::Value> = events
        .iter()
        .filter(|e| e["event"] == "plugin_loaded")
        .map(|e| e["plugin"].clone())
        .collect();
    assert_eq!(
        loaded,
        [
            "counting-provider",
            "counting-filter",
            "counting-sink",
            "counting-observer",
            "after"
        ]
    );
    let finished = events.last().unwrap();
    assert_eq!(finished["findings_dropped"]["counting-filter"], 1);
    assert_eq!(provider_reads.load(Ordering::SeqCst), 1);
    assert_eq!(filter_reads.load(Ordering::SeqCst), 1);
    assert_eq!(sink_reads.load(Ordering::SeqCst), 1);
    assert_eq!(observer_reads.load(Ordering::SeqCst), 1);

    // Failed filter and failed sink must report their stored id without reading `manifest()` again.
    for (fail_filter, fail_sink, expect_plugin) in [
        (true, false, "counting-filter"),
        (false, true, "counting-sink"),
    ] {
        let (mut provider, p_reads) = Counting::new("counting-provider");
        provider.answer = answer("Short.");
        let (mut filter, f_reads) = Counting::new("counting-filter");
        filter.fail = fail_filter;
        let (mut sink, s_reads) = Counting::new("counting-sink");
        sink.fail = fail_sink;
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(Form::BuiltIn, PluginSlot::FindingFilter(Box::new(filter))),
            Registered::new(Form::BuiltIn, PluginSlot::Sink(Box::new(sink))),
        ])
        .unwrap();
        let err = host
            .review(
                "counting-provider",
                &Request::new("review"),
                Path::new("unused"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, RunError::Plugin { plugin, .. } if plugin == expect_plugin),
            "{err}"
        );
        assert_eq!(p_reads.load(Ordering::SeqCst), 1);
        assert_eq!(f_reads.load(Ordering::SeqCst), 1);
        assert_eq!(s_reads.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn a_filter_drop_emits_an_attributed_event_and_runs_finish_dropped() {
    let (full, full_seen) = observer("full", Level::Full, Mode::Record);
    let (summary, summary_seen) = observer("terse", Level::Summary, Mode::Record);
    let (mut provider, _) = Counting::new("counting-provider");
    provider.answer = answer("Short.");
    let (mut filter, _) = Counting::new("counting-filter");
    filter.drop_findings = true;
    let host = Host::load(vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(Form::BuiltIn, PluginSlot::FindingFilter(Box::new(filter))),
        full,
        summary,
    ])
    .unwrap()
    .with_secrets(Secrets::new([KEY.to_string()]));
    host.review(
        "counting-provider",
        &Request::new("review"),
        Path::new("unused"),
    )
    .unwrap();

    let events = json(&full_seen);
    let dropped = events
        .iter()
        .find(|e| e["event"] == "finding_dropped")
        .expect("finding_dropped event");
    assert_eq!(dropped["filter"], "counting-filter");
    assert_eq!(dropped["finding"], "F1");
    assert_eq!(dropped["file"], "src/lib.rs");
    assert_eq!(dropped["line"], 3);
    assert_eq!(dropped["severity"], "low");
    assert_eq!(dropped["title"], "Title [REDACTED]");
    assert!(
        !events.iter().any(|e| e["event"] == "finding_produced"),
        "{events:?}"
    );
    let finished = events.last().unwrap();
    assert_eq!(finished["event"], "run_finished");
    assert_eq!(finished["findings_dropped"]["counting-filter"], 1);
    assert_eq!(finished["findings_kept"], 0);

    let summary_json = json(&summary_seen);
    let summary_dropped = summary_json
        .iter()
        .find(|e| e["event"] == "finding_dropped")
        .expect("summary finding_dropped event");
    assert_eq!(summary_dropped["filter"], "counting-filter");
    assert!(summary_dropped.get("title").is_none());
    assert_eq!(names(&full_seen), names(&summary_seen));
}

#[test]
fn a_pass_rejected_after_a_drop_emits_no_finding_dropped_events() {
    let (full, seen) = observer("full", Level::Full, Mode::Record);
    let (mut provider, _) = Counting::new("counting-provider");
    provider.answer = answer("Short.");
    let (mut drop_filter, _) = Counting::new("drop-filter");
    drop_filter.drop_findings = true;
    let (mut fail_filter, _) = Counting::new("fail-filter");
    fail_filter.fail = true;
    let host = Host::load(vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::FindingFilter(Box::new(drop_filter)),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::FindingFilter(Box::new(fail_filter)),
        ),
        full,
    ])
    .unwrap()
    .with_secrets(Secrets::new([KEY.to_string()]));
    let err = host
        .review(
            "counting-provider",
            &Request::new("review"),
            Path::new("unused"),
        )
        .unwrap_err();
    assert!(
        matches!(&err, RunError::Plugin { plugin, .. } if plugin == "fail-filter"),
        "{err}"
    );

    let events = json(&seen);
    assert!(
        !events.iter().any(|e| e["event"] == "finding_dropped"),
        "{events:?}"
    );
    let requests = events
        .iter()
        .filter(|e| e["event"] == "request_sent")
        .count();
    assert_eq!(requests, 2, "{events:?}");
    let finished = events.last().unwrap();
    assert_eq!(finished["event"], "run_finished");
    assert_eq!(finished["status"], "failed");
    assert_eq!(finished["findings_dropped"], serde_json::json!({}));
}

#[test]
fn run_started_lists_the_grants_that_the_host_was_given() {
    let (registered, seen) = observer("full", Level::Full, Mode::Record);
    let reviews = Arc::new(Mutex::new(Vec::new()));
    let host = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(Scripted {
                manifest: Manifest::new("scripted", API_VERSION, []),
                turns: Mutex::new(turns("Short.").into()),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Sink(Box::new(Keep(
                Arc::clone(&reviews),
                Manifest::new("keep", API_VERSION, []),
            ))),
        ),
        registered,
    ])
    .unwrap()
    .with_grants(vec!["grants.env-allowlist.RUST_LOG".to_string()]);
    host.review("scripted", &Request::new("review"), Path::new("unused"))
        .unwrap();
    let first = json(&seen).into_iter().next().unwrap();
    assert_eq!(first["event"], "run_started");
    assert_eq!(
        first["grants"],
        serde_json::json!(["grants.env-allowlist.RUST_LOG"])
    );
}

#[test]
fn issue_83_tool_bound_and_event_truncation_redact_before_cutting() {
    use std::collections::BTreeMap;

    use plugin_api::{Tool, ToolCtx, ToolDefinition, ToolOutput};

    struct PayloadTool {
        manifest: Manifest,
        payload: String,
    }
    impl Plugin for PayloadTool {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Tool for PayloadTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition::new("payload", "Returns a fixed payload", "{}")
        }
        fn call<'a>(
            &'a self,
            _ctx: &'a ToolCtx,
            _call: &'a ToolCall,
        ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
            let payload = self.payload.clone();
            Box::pin(async move { Ok(ToolOutput::ok(payload)) })
        }
    }

    let big_secret = format!("planted-{}", "Q".repeat(7_000));
    let normal_secret = "sk-normal-secret-value-1234567890".to_string();

    for (label, secret) in [("big-7008", big_secret), ("normal", normal_secret)] {
        // Test both tool output bound truncation (small bound = 128) and event text limit
        // truncation (EVENT_TEXT_LIMIT_BYTES = 4096) at 1-byte, 8-byte, and half-length offsets.
        for (mode, cap, tool_bound) in [
            ("tool-bound", 128usize, 128u64),
            ("event-limit", EVENT_TEXT_LIMIT_BYTES, 64_000u64),
        ] {
            for cut_into in [1usize, 8, secret.len() / 2] {
                let prefix_len = cap.saturating_sub(cut_into);
                let payload = format!("{}{secret}-tail", "a".repeat(prefix_len));
                let (registered, seen) = observer("full", Level::Full, Mode::Record);
                let reviews = Arc::new(Mutex::new(Vec::new()));
                let host = Host::load(vec![
                    Registered::new(
                        Form::BuiltIn,
                        PluginSlot::Provider(Box::new(Scripted {
                            manifest: Manifest::new("scripted", API_VERSION, []),
                            turns: Mutex::new(
                                vec![
                                    Ok(Response::new("").with_tool_calls(vec![ToolCall::new(
                                        "c1", "payload", "{}",
                                    )])),
                                    Ok(Response::new(answer("Short."))),
                                ]
                                .into(),
                            ),
                        })),
                    ),
                    Registered::new(
                        Form::BuiltIn,
                        PluginSlot::Tool(Box::new(PayloadTool {
                            manifest: Manifest::new("payload", API_VERSION, []),
                            payload,
                        })),
                    ),
                    Registered::new(
                        Form::BuiltIn,
                        PluginSlot::Sink(Box::new(Keep(
                            Arc::clone(&reviews),
                            Manifest::new("keep", API_VERSION, []),
                        ))),
                    ),
                    registered,
                ])
                .unwrap()
                .with_secrets(Secrets::new([secret.clone()]))
                .with_output_bounds(BTreeMap::from([("payload".to_string(), tool_bound)]));

                host.review("scripted", &Request::new("review"), Path::new("unused"))
                    .unwrap();

                let events = json(&seen);
                let tool_event = events
                    .iter()
                    .find(|e| e["event"] == "tool_result" && e["call"] == "c1")
                    .expect("tool_result event");
                let text = tool_event["result"].as_str().unwrap();
                assert_eq!(
                    &text[..prefix_len],
                    &"a".repeat(prefix_len),
                    "{label}/{mode} cut={cut_into}"
                );
                let after = &text[prefix_len..];
                assert!(
                    !after.starts_with(&secret[..1]),
                    "{label}/{mode} cut={cut_into}: leaked secret prefix in `{after}`"
                );
                if cut_into >= REDACTED.len() {
                    assert!(
                        after.starts_with(REDACTED),
                        "{label}/{mode} cut={cut_into}: expected [REDACTED], got `{after}`"
                    );
                } else {
                    assert!(
                        after.starts_with(&REDACTED[..cut_into]),
                        "{label}/{mode} cut={cut_into}: expected REDACTED prefix, got `{after}`"
                    );
                }
            }
        }
    }
}
