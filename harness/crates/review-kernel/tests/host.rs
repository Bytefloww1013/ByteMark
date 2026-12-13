//! Plugin host checks with fixture plugins. The fixtures live here, in the kernel's tests, so no
//! plugin crate becomes a kernel dependency.

use std::path::Path;
use std::sync::Mutex;

use plugin_api::{
    API_VERSION, Answer, BoxFuture, Effect, FilterCtx, Finding, FindingFilter, Form, Manifest,
    Plugin, PluginError, Provider, ProviderCtx, Request, Response, Review, SendError, Severity,
    Sink, SinkCtx,
};
use review_kernel::config::{self, Catalog, Sources};
use review_kernel::{Host, LoadError, PluginSlot, Registered, RunError};

struct Fixture {
    manifest: Manifest,
    answer: String,
    sink_calls: Mutex<Vec<Review>>,
}

impl Fixture {
    fn new(id: &str, api: u32, effects: &[Effect]) -> Self {
        Fixture {
            manifest: Manifest::new(id, api, effects.iter().copied()),
            answer: String::new(),
            sink_calls: Mutex::new(Vec::new()),
        }
    }

    fn answering(answer: &str) -> Self {
        let mut fixture = Fixture::new("fixture-provider", API_VERSION, &[]);
        fixture.answer = answer.to_string();
        fixture
    }
}

impl Plugin for Fixture {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for Fixture {
    fn send<'a>(
        &'a self,
        _ctx: &'a ProviderCtx,
        _req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        Box::pin(async move { Ok(Response::new(self.answer.clone())) })
    }
}

impl Sink for &'static Fixture {
    fn write<'a>(
        &'a self,
        _ctx: &'a SinkCtx,
        review: &'a Review,
    ) -> BoxFuture<'a, Result<(), PluginError>> {
        self.sink_calls.lock().unwrap().push(review.clone());
        Box::pin(async { Ok(()) })
    }
}

impl Plugin for &'static Fixture {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

/// A filter that records whether it ran and, optionally, adds a finding that breaks the contract.
struct FixtureFilter {
    manifest: Manifest,
    plant: Option<Finding>,
    calls: &'static Mutex<usize>,
}

/// A finding whose `end_line` is lower than its `line`.
fn backwards_finding() -> Finding {
    let mut finding = Finding::new("F9", "a.rs", Severity::Low, "T", "S.");
    finding.line = Some(5);
    finding.end_line = Some(2);
    finding
}

impl Plugin for FixtureFilter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl FindingFilter for FixtureFilter {
    fn filter<'a>(
        &'a self,
        _ctx: &'a FilterCtx,
        mut answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>> {
        *self.calls.lock().unwrap() += 1;
        if let (Some(finding), Some(result)) = (&self.plant, answer.result.as_mut()) {
            result
                .findings
                .get_or_insert_with(Vec::new)
                .push(finding.clone());
        }
        Box::pin(async move { Ok(answer) })
    }
}

fn load_one(form: Form, id: &str, api: u32, effects: &[Effect]) -> Result<Host, LoadError> {
    Host::load(vec![Registered::new(
        form,
        PluginSlot::Provider(Box::new(Fixture::new(id, api, effects))),
    )])
}

fn load_error(form: Form, id: &str, api: u32, effects: &[Effect]) -> String {
    match load_one(form, id, api, effects) {
        Ok(_) => panic!("plugin `{id}` loaded"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn a_matching_manifest_loads() {
    assert!(load_one(Form::BuiltIn, "ok", API_VERSION, &[]).is_ok());
    assert!(load_one(Form::Declarative, "data", API_VERSION, &[]).is_ok());
}

#[test]
fn a_mismatched_api_names_the_plugin_and_both_numbers() {
    let message = load_error(Form::BuiltIn, "old-provider", API_VERSION + 6, &[]);
    assert_eq!(
        message,
        format!(
            "plugin `old-provider` declares plugin API {}, but this harness supports plugin API {API_VERSION}",
            API_VERSION + 6
        )
    );
}

#[test]
fn write_exec_and_net_fail_to_load_in_every_form() {
    for form in [Form::BuiltIn, Form::Declarative] {
        for effect in [Effect::Write, Effect::Exec, Effect::Net] {
            let message = load_error(form, "greedy", API_VERSION, &[effect]);
            assert_eq!(
                message,
                format!(
                    "plugin `greedy` declares the effect `{effect}`, which the harness refuses"
                )
            );
        }
    }
}

/// FF-0003-12, manifest half: a declarative plugin that declares `sandboxed-exec` fails to load,
/// and the error names the effect.
#[test]
fn ff_0003_12_a_declarative_plugin_with_sandboxed_exec_fails_to_load() {
    let message = load_error(
        Form::Declarative,
        "shell",
        API_VERSION,
        &[Effect::SandboxedExec],
    );
    assert!(message.contains("`sandboxed-exec`"), "{message}");
    assert!(message.starts_with("plugin `shell` declares"), "{message}");
}

#[test]
fn every_sandboxed_exec_declaration_fails_while_no_sandbox_exists() {
    for (form, id) in [(Form::BuiltIn, "shell"), (Form::BuiltIn, "grep")] {
        let message = load_error(form, id, API_VERSION, &[Effect::SandboxedExec]);
        assert!(message.contains("`sandboxed-exec`"), "{message}");
    }
}

#[test]
fn one_refused_plugin_refuses_the_whole_load() {
    let result = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(Fixture::new("fine", API_VERSION, &[]))),
        ),
        Registered::new(
            Form::Declarative,
            PluginSlot::Provider(Box::new(Fixture::new("bad", API_VERSION, &[Effect::Net]))),
        ),
    ]);
    assert!(matches!(result, Err(LoadError::ForbiddenEffect { plugin, .. }) if plugin == "bad"));
}

#[test]
fn two_plugins_with_one_id_fail_to_load() {
    let result = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(Fixture::new("twin", API_VERSION, &[]))),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(Fixture::new("twin", API_VERSION, &[]))),
        ),
    ]);
    assert_eq!(
        result.err(),
        Some(LoadError::DuplicateId {
            plugin: "twin".into()
        })
    );
}

fn answer_with(block: &str) -> String {
    format!("## Summary\nOk.\n\n```opencode-review-result\n{block}\n```\n")
}

fn filter(id: &str, plant: Option<Finding>, calls: &'static Mutex<usize>) -> Registered {
    Registered::new(
        Form::BuiltIn,
        PluginSlot::FindingFilter(Box::new(FixtureFilter {
            manifest: Manifest::new(id, API_VERSION, []),
            plant,
            calls,
        })),
    )
}

/// A host with the fixture provider, the given filters in order and a recording sink.
fn host_with_filters(answer: &str, filters: Vec<Registered>) -> (Host, &'static Fixture) {
    let sink: &'static Fixture =
        Box::leak(Box::new(Fixture::new("fixture-sink", API_VERSION, &[])));
    let mut registry = vec![Registered::new(
        Form::BuiltIn,
        PluginSlot::Provider(Box::new(Fixture::answering(answer))),
    )];
    registry.extend(filters);
    registry.push(Registered::new(
        Form::BuiltIn,
        PluginSlot::Sink(Box::new(sink)),
    ));
    (Host::load(registry).unwrap(), sink)
}

fn host_with(
    answer: &str,
    plant_bad_finding: bool,
    filter_calls: &'static Mutex<usize>,
) -> (Host, &'static Fixture) {
    let plant = plant_bad_finding.then(backwards_finding);
    host_with_filters(answer, vec![filter("fixture-filter", plant, filter_calls)])
}

#[test]
fn the_contract_check_runs_before_any_filter_or_sink() {
    static CALLS: Mutex<usize> = Mutex::new(0);
    let block = r#"{"merge_risk":1,"findings":[{"id":"F1","file":"a.rs","line":3,"end_line":2,"severity":"low","title":"T","summary":"S."}]}"#;
    let (host, sink) = host_with(&answer_with(block), false, &CALLS);
    let err = host
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap_err();
    assert!(matches!(err, RunError::Contract(_)), "{err}");
    assert_eq!(
        *CALLS.lock().unwrap(),
        0,
        "a filter saw a finding that breaks the contract"
    );
    assert!(sink.sink_calls.lock().unwrap().is_empty());
}

#[test]
fn a_finding_that_a_filter_breaks_never_reaches_a_sink() {
    static CALLS: Mutex<usize> = Mutex::new(0);
    let (host, sink) = host_with(&answer_with(r#"{"merge_risk":1}"#), true, &CALLS);
    let err = host
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap_err();
    assert!(matches!(err, RunError::Contract(_)), "{err}");
    assert!(sink.sink_calls.lock().unwrap().is_empty());
}

#[test]
fn an_unparsed_answer_runs_no_sink_even_without_a_schema_filter() {
    static CALLS: Mutex<usize> = Mutex::new(0);
    let (host, sink) = host_with("## Summary\nNo block.\n", false, &CALLS);
    let err = host
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap_err();
    assert_eq!(err, RunError::NoResult);
    assert!(sink.sink_calls.lock().unwrap().is_empty());
}

#[test]
fn duplicate_ids_and_end_line_without_line_break_the_contract() {
    static CALLS: Mutex<usize> = Mutex::new(0);
    for block in [
        r#"{"merge_risk":1,"findings":[{"id":"F1","file":"a","severity":"low","title":"T","summary":"S."},{"id":"F1","file":"b","severity":"low","title":"T","summary":"S."}]}"#,
        r#"{"merge_risk":1,"findings":[{"id":"F1","file":"a","end_line":3,"severity":"low","title":"T","summary":"S."}]}"#,
        r#"{"merge_risk":1,"findings":[{"id":"F1","file":"a","line":0,"severity":"low","title":"T","summary":"S."}]}"#,
    ] {
        let (host, _) = host_with(&answer_with(block), false, &CALLS);
        let err = host
            .review("fixture-provider", &Request::default(), Path::new("unused"))
            .unwrap_err();
        assert!(matches!(err, RunError::Contract(_)), "{block}: {err}");
    }
}

#[test]
fn a_good_answer_reaches_the_sink_without_its_block() {
    static CALLS: Mutex<usize> = Mutex::new(0);
    let (host, sink) = host_with(&answer_with(r#"{"merge_risk":2}"#), false, &CALLS);
    let result = host
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(result.merge_risk, 2);
    let calls = sink.sink_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].markdown, "## Summary\nOk.\n");
}

#[test]
fn a_finding_file_must_be_a_path_from_the_repo_root() {
    static CALLS: Mutex<usize> = Mutex::new(0);
    for (file, problem) in [
        ("", "which is empty"),
        ("/tmp/file", "which is absolute"),
        ("../outside", "which has a `..` segment"),
        ("src/../../other", "which has a `..` segment"),
        ("src/..", "which has a `..` segment"),
        ("src/a\\u0000.rs", "which holds a NUL byte"),
    ] {
        let block = format!(
            r#"{{"merge_risk":1,"findings":[{{"id":"F1","file":"{file}","severity":"low","title":"T","summary":"S."}}]}}"#
        );
        let (host, sink) = host_with(&answer_with(&block), false, &CALLS);
        let err = host
            .review("fixture-provider", &Request::default(), Path::new("unused"))
            .unwrap_err();
        assert!(
            matches!(&err, RunError::Contract(reason) if reason.contains(problem)),
            "{file:?}: {err}"
        );
        assert!(sink.sink_calls.lock().unwrap().is_empty());
    }
    assert_eq!(
        *CALLS.lock().unwrap(),
        0,
        "a filter saw a finding with a bad file"
    );
}

#[test]
fn a_nul_byte_in_the_file_is_escaped_in_the_error() {
    static CALLS: Mutex<usize> = Mutex::new(0);
    let block = r#"{"merge_risk":1,"findings":[{"id":"F1","file":"a\u0000b","severity":"low","title":"T","summary":"S."}]}"#;
    let (host, _) = host_with(&answer_with(block), false, &CALLS);
    let err = host
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap_err()
        .to_string();
    assert!(!err.contains('\0'), "{err:?}");
    assert!(err.contains(r#""a\0b""#), "{err}");
}

#[test]
fn repo_relative_files_pass_the_contract() {
    static CALLS: Mutex<usize> = Mutex::new(0);
    for file in [
        "valid.rs",
        "src/lib.rs",
        ".github/workflows/ci.yml",
        "a/..b/c..",
        "./x.rs",
    ] {
        let block = format!(
            r#"{{"merge_risk":1,"findings":[{{"id":"F1","file":"{file}","severity":"low","title":"T","summary":"S."}}]}}"#
        );
        let (host, sink) = host_with(&answer_with(&block), false, &CALLS);
        let result = host.review("fixture-provider", &Request::default(), Path::new("unused"));
        assert!(result.is_ok(), "{file:?}: {result:?}");
        assert_eq!(sink.sink_calls.lock().unwrap().len(), 1);
    }
}

#[test]
fn a_finding_that_one_filter_breaks_never_reaches_the_next_filter() {
    static FIRST: Mutex<usize> = Mutex::new(0);
    static SECOND: Mutex<usize> = Mutex::new(0);
    for plant in [
        backwards_finding(),
        Finding::new("F9", "/etc/passwd", Severity::Low, "T", "S."),
        Finding::new("F9", "src/../../x", Severity::Low, "T", "S."),
    ] {
        let (host, sink) = host_with_filters(
            &answer_with(r#"{"merge_risk":1}"#),
            vec![
                filter("first-filter", Some(plant), &FIRST),
                filter("second-filter", None, &SECOND),
            ],
        );
        let err = host
            .review("fixture-provider", &Request::default(), Path::new("unused"))
            .unwrap_err();
        assert!(matches!(err, RunError::Contract(_)), "{err}");
        assert!(sink.sink_calls.lock().unwrap().is_empty());
    }
    assert_eq!(*FIRST.lock().unwrap(), 3);
    assert_eq!(
        *SECOND.lock().unwrap(),
        0,
        "the second filter saw a finding that the first filter broke"
    );
}

/// A filter that writes its id to a shared log when it runs.
struct OrderFilter {
    manifest: Manifest,
    ran: &'static Mutex<Vec<String>>,
}

impl Plugin for OrderFilter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl FindingFilter for OrderFilter {
    fn filter<'a>(
        &'a self,
        _ctx: &'a FilterCtx,
        answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>> {
        self.ran.lock().unwrap().push(self.manifest.id.clone());
        Box::pin(async move { Ok(answer) })
    }
}

/// The run order of two filters that the registry lists as `first`, `second`, under the given
/// operator `review.yaml`, through the loader, `active` and the host.
fn filter_run_order(operator: &str) -> Vec<String> {
    let ran: &'static Mutex<Vec<String>> = Box::leak(Box::new(Mutex::new(Vec::new())));
    let order_filter = |id: &str| {
        Registered::new(
            Form::BuiltIn,
            PluginSlot::FindingFilter(Box::new(OrderFilter {
                manifest: Manifest::new(id, API_VERSION, []),
                ran,
            })),
        )
    };
    let sink: &'static Fixture =
        Box::leak(Box::new(Fixture::new("fixture-sink", API_VERSION, &[])));
    let registry = vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(Fixture::answering(&answer_with(
                r#"{"merge_risk":1}"#,
            )))),
        ),
        order_filter("first"),
        order_filter("second"),
        Registered::new(Form::BuiltIn, PluginSlot::Sink(Box::new(sink))),
    ];
    let mut catalog = Catalog::default();
    for entry in &registry {
        if let Some((kind, id)) = entry.config_kind().zip(entry.id()) {
            catalog.add(kind, id);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("operator.yaml");
    std::fs::write(&file, operator).unwrap();
    let sources = Sources {
        operator_file: Some(file),
        ..Sources::default()
    };
    let config = config::load(&sources, None, &catalog)
        .config
        .unwrap_or_else(|e| panic!("{e}"));
    let host = Host::load(review_kernel::active(registry, &config)).unwrap();
    host.review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(sink.sink_calls.lock().unwrap().len(), 1);
    ran.lock().unwrap().clone()
}

#[test]
fn filters_run_in_the_configured_order() {
    assert_eq!(filter_run_order("version: 1\n"), ["first", "second"]);
    assert_eq!(
        filter_run_order("version: 1\nplugins:\n  filters:\n    order: [second, first]\n"),
        ["second", "first"]
    );
    assert_eq!(
        filter_run_order(
            "version: 1\nplugins:\n  filters:\n    disable: [first]\n    order: [second]\n"
        ),
        ["second"]
    );
}

#[test]
fn a_filter_order_moves_only_the_filters() {
    let ran: &'static Mutex<Vec<String>> = Box::leak(Box::new(Mutex::new(Vec::new())));
    let order_filter = |id: &str| {
        Registered::new(
            Form::BuiltIn,
            PluginSlot::FindingFilter(Box::new(OrderFilter {
                manifest: Manifest::new(id, API_VERSION, []),
                ran,
            })),
        )
    };
    let registry = vec![
        order_filter("first"),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Sink(Box::new(&*Box::leak(Box::new(Fixture::new(
                "fixture-sink",
                API_VERSION,
                &[],
            ))))),
        ),
        order_filter("second"),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(Fixture::answering("unused"))),
        ),
    ];
    let mut catalog = Catalog::default();
    for entry in &registry {
        if let Some((kind, id)) = entry.config_kind().zip(entry.id()) {
            catalog.add(kind, id);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("operator.yaml");
    std::fs::write(
        &file,
        "version: 1\nplugins:\n  filters:\n    order: [second, first]\n",
    )
    .unwrap();
    let sources = Sources {
        operator_file: Some(file),
        ..Sources::default()
    };
    let config = config::load(&sources, None, &catalog)
        .config
        .unwrap_or_else(|e| panic!("{e}"));
    let ids: Vec<String> = review_kernel::active(registry, &config)
        .iter()
        .map(|e| e.id().unwrap().to_string())
        .collect();
    assert_eq!(ids, ["second", "fixture-sink", "first", "fixture-provider"]);
}
