//! Plugin host checks with fixture plugins. The fixtures live here, in the kernel's tests, so no
//! plugin crate becomes a kernel dependency.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use plugin_api::{
    API_VERSION, Answer, BoxFuture, ContextPack, ContextPackCtx, Effect, Event, FilterCtx, Finding,
    FindingFilter, Form, Level, Manifest, Observer, Plugin, PluginError, Provider, ProviderCtx,
    Request, Response, Review, RunEvent, SandboxError, SandboxExec, SendError, Severity,
    ShellRequest, ShellResult, Sink, SinkCtx, Tool, ToolCall, ToolCtx, ToolOutcome, ToolOutput,
    ToolStatus,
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

/// FF-0003-12: only the built-in `shell` tool may declare `sandboxed-exec` (and only when a
/// sandbox handle is present), and only that built-in `shell` tool receives the sandbox handle in
/// its `ToolCtx`; every other built-in tool receives `ctx.sandbox().is_none()`.
#[test]
fn ff_0003_12_only_built_in_shell_gets_sandboxed_exec_and_handle() {
    struct StubSandbox;

    impl SandboxExec for StubSandbox {
        fn exec(&self, request: &ShellRequest) -> Result<ShellResult, SandboxError> {
            Ok(ShellResult::new(
                Some(0),
                format!("ran:{}", request.command),
                false,
                Duration::from_secs(120),
            ))
        }
    }

    struct InspectSandboxTool {
        manifest: Manifest,
        saw_sandbox: Arc<Mutex<Option<bool>>>,
    }

    impl Plugin for InspectSandboxTool {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Tool for InspectSandboxTool {
        fn call<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            _call: &'a ToolCall,
        ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
            *self.saw_sandbox.lock().unwrap() = Some(ctx.sandbox().is_some());
            let text = match ctx.sandbox() {
                Some(sb) => sb
                    .exec(&ShellRequest::new("probe"))
                    .map(|r| r.output)
                    .unwrap_or_else(|e| e.to_string()),
                None => "no-sandbox".to_string(),
            };
            Box::pin(async move { Ok(ToolOutput::ok(text)) })
        }
    }

    let sandbox: Arc<dyn SandboxExec> = Arc::new(StubSandbox);

    // (a) Manifest half: non-shell built-in tool declaring `sandboxed-exec` fails to load even
    // when a sandbox is present, and the error names the effect.
    let err = Host::load_with_sandbox(
        vec![Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(InspectSandboxTool {
                manifest: Manifest::new("grep", API_VERSION, [Effect::SandboxedExec]),
                saw_sandbox: Arc::new(Mutex::new(None)),
            })),
        )],
        Some(Arc::clone(&sandbox)),
    )
    .err()
    .expect("non-shell built-in tool with sandboxed-exec must fail");
    assert_eq!(
        err,
        LoadError::ForbiddenEffect {
            plugin: "grep".into(),
            effect: Effect::SandboxedExec,
        }
    );
    assert!(err.to_string().contains("`sandboxed-exec`"), "{err}");

    // A declarative plugin named `shell` declaring `sandboxed-exec` fails to load even with a
    // sandbox present.
    let err = Host::load_with_sandbox(
        vec![Registered::new(
            Form::Declarative,
            PluginSlot::Tool(Box::new(InspectSandboxTool {
                manifest: Manifest::new("shell", API_VERSION, [Effect::SandboxedExec]),
                saw_sandbox: Arc::new(Mutex::new(None)),
            })),
        )],
        Some(Arc::clone(&sandbox)),
    )
    .err()
    .expect("declarative shell tool with sandboxed-exec must fail");
    assert_eq!(
        err,
        LoadError::ForbiddenEffect {
            plugin: "shell".into(),
            effect: Effect::SandboxedExec,
        }
    );
    assert!(err.to_string().contains("`sandboxed-exec`"), "{err}");

    // A built-in non-tool plugin named `shell` declaring `sandboxed-exec` fails to load.
    let err = Host::load_with_sandbox(
        vec![Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(Fixture::new(
                "shell",
                API_VERSION,
                &[Effect::SandboxedExec],
            ))),
        )],
        Some(Arc::clone(&sandbox)),
    )
    .err()
    .expect("built-in provider named shell with sandboxed-exec must fail");
    assert_eq!(
        err,
        LoadError::ForbiddenEffect {
            plugin: "shell".into(),
            effect: Effect::SandboxedExec,
        }
    );

    // `sandboxed-exec` on built-in `shell` still fails when another forbidden effect appears
    // before or after it, and fails when no sandbox handle is attached.
    for effects in [
        vec![Effect::SandboxedExec, Effect::Write],
        vec![Effect::Net, Effect::SandboxedExec],
    ] {
        let err = Host::load_with_sandbox(
            vec![Registered::new(
                Form::BuiltIn,
                PluginSlot::Tool(Box::new(InspectSandboxTool {
                    manifest: Manifest::new("shell", API_VERSION, effects),
                    saw_sandbox: Arc::new(Mutex::new(None)),
                })),
            )],
            Some(Arc::clone(&sandbox)),
        )
        .err()
        .expect("shell with write or net must fail");
        assert!(matches!(err, LoadError::ForbiddenEffect { .. }), "{err}");
    }
    let err = Host::load(vec![Registered::new(
        Form::BuiltIn,
        PluginSlot::Tool(Box::new(InspectSandboxTool {
            manifest: Manifest::new("shell", API_VERSION, [Effect::SandboxedExec]),
            saw_sandbox: Arc::new(Mutex::new(None)),
        })),
    )])
    .err()
    .expect("built-in shell must fail to load when no sandbox is present");
    assert_eq!(
        err,
        LoadError::ForbiddenEffect {
            plugin: "shell".into(),
            effect: Effect::SandboxedExec,
        }
    );

    // (b) ToolCtx handle half: a built-in fixture tool that does not declare `sandboxed-exec`
    // receives `ctx.sandbox().is_none()`, while the built-in `shell` tool receives the handle.
    let other_saw = Arc::new(Mutex::new(None));
    let shell_saw = Arc::new(Mutex::new(None));
    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![
                ToolCall::new("c-other", "inspector", "{}"),
                ToolCall::new("c-shell", "shell", "{}"),
            ]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&seen_outcomes),
    };
    let host = Host::load_with_sandbox(
        vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Tool(Box::new(InspectSandboxTool {
                    manifest: Manifest::new("inspector", API_VERSION, []),
                    saw_sandbox: Arc::clone(&other_saw),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Tool(Box::new(InspectSandboxTool {
                    manifest: Manifest::new("shell", API_VERSION, [Effect::SandboxedExec]),
                    saw_sandbox: Arc::clone(&shell_saw),
                })),
            ),
        ],
        Some(sandbox),
    )
    .expect("built-in shell with sandbox and plain built-in tool must load");

    host.review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(
        *other_saw.lock().unwrap(),
        Some(false),
        "non-shell built-in tool must not receive a sandbox handle"
    );
    assert_eq!(
        *shell_saw.lock().unwrap(),
        Some(true),
        "built-in shell tool must receive the sandbox handle"
    );
    let outcomes = &seen_outcomes.lock().unwrap()[1];
    assert_eq!(outcomes[0].output, "no-sandbox");
    assert_eq!(outcomes[1].output, "ran:probe");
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

struct TurnProvider {
    manifest: Manifest,
    responses: Mutex<VecDeque<Response>>,
    seen_outcomes: Arc<Mutex<Vec<Vec<ToolOutcome>>>>,
}

impl Plugin for TurnProvider {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for TurnProvider {
    fn send<'a>(
        &'a self,
        _ctx: &'a ProviderCtx,
        req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        self.seen_outcomes
            .lock()
            .unwrap()
            .push(req.tool_results.clone());
        let next = self.responses.lock().unwrap().pop_front().unwrap();
        Box::pin(async move { Ok(next) })
    }
}

struct EchoTool {
    manifest: Manifest,
    payload: String,
    ask_max_bytes: Option<u64>,
    fail_with_plugin_error: bool,
    seen_bound: Arc<Mutex<Option<u64>>>,
}

impl Plugin for EchoTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for EchoTool {
    fn call<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
        *self.seen_bound.lock().unwrap() = Some(ctx.output_bound());
        if self.fail_with_plugin_error {
            return Box::pin(async { Err(PluginError::Transient("tool exploded".into())) });
        }
        let mut out = ToolOutput::ok(self.payload.clone());
        if let Some(max_bytes) = self.ask_max_bytes {
            out = out.with_max_bytes(max_bytes);
        }
        Box::pin(async move { Ok(out) })
    }
}

struct EventCollector {
    manifest: Manifest,
    events: Arc<Mutex<Vec<RunEvent>>>,
}

impl Plugin for EventCollector {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Observer for EventCollector {
    fn level(&self) -> Level {
        Level::Full
    }

    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

fn run_tool_case(
    tool: EchoTool,
    bounds: BTreeMap<String, u64>,
) -> (Vec<ToolOutcome>, Vec<RunEvent>) {
    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![ToolCall::new("c1", "echo", "{}")]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&seen_outcomes),
    };
    let registry = vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(Form::BuiltIn, PluginSlot::Tool(Box::new(tool))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Observer(Box::new(EventCollector {
                manifest: Manifest::new("collector", API_VERSION, []),
                events: Arc::clone(&events),
            })),
        ),
    ];
    let host = Host::load(registry).unwrap().with_output_bounds(bounds);
    host.review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    let outcomes = seen_outcomes.lock().unwrap()[1].clone();
    let events = events.lock().unwrap().clone();
    (outcomes, events)
}

#[test]
fn tool_output_bound_enforces_min_of_effective_and_tool_ask_and_records_bytes_cut() {
    // Effective bound 20, tool asks 100 (cannot raise it) -> cut at 20.
    let seen_bound = Arc::new(Mutex::new(None));
    let (outcomes, events) = run_tool_case(
        EchoTool {
            manifest: Manifest::new("echo", API_VERSION, []),
            payload: "a".repeat(50),
            ask_max_bytes: Some(100),
            fail_with_plugin_error: false,
            seen_bound: Arc::clone(&seen_bound),
        },
        BTreeMap::from([("echo".into(), 20)]),
    );
    assert_eq!(*seen_bound.lock().unwrap(), Some(20));
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, ToolStatus::Ok);
    assert!(outcomes[0].output.starts_with(&"a".repeat(20)));
    assert!(
        outcomes[0]
            .output
            .contains("[output truncated for `echo` at the 20-byte bound; 30 bytes omitted]"),
        "{}",
        outcomes[0].output
    );
    let result_event = events
        .iter()
        .find_map(|e| match &e.event {
            Event::ToolResult {
                bytes,
                bytes_cut,
                status,
                ..
            } => Some((*bytes, *bytes_cut, *status)),
            _ => None,
        })
        .unwrap();
    assert_eq!(result_event, (50, 30, ToolStatus::Ok));

    // Effective bound 100, tool asks 10 (can lower it) -> cut at 10.
    let (outcomes, events) = run_tool_case(
        EchoTool {
            manifest: Manifest::new("echo", API_VERSION, []),
            payload: "b".repeat(25),
            ask_max_bytes: Some(10),
            fail_with_plugin_error: false,
            seen_bound: Arc::new(Mutex::new(None)),
        },
        BTreeMap::from([("echo".into(), 100)]),
    );
    assert!(
        outcomes[0]
            .output
            .contains("[output truncated for `echo` at the 10-byte bound; 15 bytes omitted]"),
        "{}",
        outcomes[0].output
    );
    let cut = events.iter().find_map(|e| match &e.event {
        Event::ToolResult { bytes_cut, .. } => Some(*bytes_cut),
        _ => None,
    });
    assert_eq!(cut, Some(15));

    // Exact match at bound -> no cut and no note.
    let (outcomes, events) = run_tool_case(
        EchoTool {
            manifest: Manifest::new("echo", API_VERSION, []),
            payload: "c".repeat(20),
            ask_max_bytes: None,
            fail_with_plugin_error: false,
            seen_bound: Arc::new(Mutex::new(None)),
        },
        BTreeMap::from([("echo".into(), 20)]),
    );
    assert_eq!(outcomes[0].output, "c".repeat(20));
    let cut = events.iter().find_map(|e| match &e.event {
        Event::ToolResult { bytes_cut, .. } => Some(*bytes_cut),
        _ => None,
    });
    assert_eq!(cut, Some(0));
}

#[test]
fn tool_plugin_error_maps_to_tool_error_without_stopping_review() {
    let (outcomes, _) = run_tool_case(
        EchoTool {
            manifest: Manifest::new("echo", API_VERSION, []),
            payload: String::new(),
            ask_max_bytes: None,
            fail_with_plugin_error: true,
            seen_bound: Arc::new(Mutex::new(None)),
        },
        BTreeMap::new(),
    );
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, ToolStatus::Error);
    assert!(outcomes[0].output.contains("tool exploded"));
}

#[test]
fn unavailable_tool_errors_obey_kernel_output_bounds() {
    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let huge_name = "q".repeat(20_000);
    let provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![
                ToolCall::new("c-unknown", huge_name, "{}"),
                ToolCall::new("c-disabled", "read", "{}"),
            ]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&seen_outcomes),
    };
    let registry = vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Observer(Box::new(EventCollector {
                manifest: Manifest::new("collector", API_VERSION, []),
                events: Arc::clone(&events),
            })),
        ),
    ];
    let host = Host::load(registry)
        .unwrap()
        .with_output_bounds(BTreeMap::from([("read".into(), 20)]));
    host.review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();

    let outcomes = &seen_outcomes.lock().unwrap()[1];
    assert_eq!(outcomes.len(), 2);

    // 20,000-byte unknown tool name is cut at DEFAULT_OUTPUT_BOUND and omits the untrusted name
    // from the truncation note.
    let unknown = &outcomes[0];
    assert_eq!(unknown.call, "c-unknown");
    assert_eq!(unknown.status, ToolStatus::Error);
    let default_bound = config::DEFAULT_OUTPUT_BOUND as usize;
    assert!(
        unknown.output.len() < default_bound + 128,
        "unknown tool output was not bounded: {} bytes",
        unknown.output.len()
    );
    assert!(
        unknown.output.contains(&format!(
            "[output truncated at the {default_bound}-byte bound;"
        )),
        "{}",
        &unknown.output[unknown.output.len().saturating_sub(120)..]
    );

    // Disabled known tool uses its configured 20-byte bound.
    let disabled = &outcomes[1];
    assert_eq!(disabled.call, "c-disabled");
    assert_eq!(disabled.status, ToolStatus::Error);
    assert!(
        disabled
            .output
            .contains("[output truncated for `read` at the 20-byte bound;"),
        "{}",
        disabled.output
    );

    let events = events.lock().unwrap();
    let unknown_event = events
        .iter()
        .find_map(|e| match &e.event {
            Event::ToolResult {
                call,
                bytes,
                bytes_cut,
                status,
                ..
            } if call == "c-unknown" => Some((*bytes, *bytes_cut, *status)),
            _ => None,
        })
        .unwrap();
    assert!(unknown_event.0 > config::DEFAULT_OUTPUT_BOUND);
    assert_eq!(
        unknown_event.1,
        unknown_event.0 - config::DEFAULT_OUTPUT_BOUND
    );
    assert_eq!(unknown_event.2, ToolStatus::Error);

    let disabled_event = events
        .iter()
        .find_map(|e| match &e.event {
            Event::ToolResult {
                call,
                bytes,
                bytes_cut,
                status,
                ..
            } if call == "c-disabled" => Some((*bytes, *bytes_cut, *status)),
            _ => None,
        })
        .unwrap();
    assert!(disabled_event.0 > 20);
    assert_eq!(disabled_event.1, disabled_event.0 - 20);
    assert_eq!(disabled_event.2, ToolStatus::Error);
}

#[test]
fn context_packs_run_before_first_request_scrub_secrets_and_bound_prompt_text() {
    struct CapturingProvider {
        manifest: Manifest,
        prompts: Arc<Mutex<Vec<String>>>,
    }

    impl Plugin for CapturingProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Provider for CapturingProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.prompts.lock().unwrap().push(req.prompt.clone());
            Box::pin(async {
                Ok(Response::new(
                    "## Summary\nOk.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n",
                ))
            })
        }
    }

    struct StubPack {
        manifest: Manifest,
        text: String,
    }

    impl Plugin for StubPack {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl ContextPack for StubPack {
        fn collect<'a>(
            &'a self,
            _ctx: &'a ContextPackCtx,
        ) -> BoxFuture<'a, Result<String, PluginError>> {
            let text = self.text.clone();
            Box::pin(async move { Ok(text) })
        }
    }

    // 1. Active pack scrubs secrets, cuts to effective bound, and appends a truncation note.
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let secret = "ghp_context_pack_secret_value";
    let pack_text = format!("diff_stats: {secret} {}", "x".repeat(200));
    let host = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(CapturingProvider {
                manifest: Manifest::new("cap", API_VERSION, []),
                prompts: Arc::clone(&prompts),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::ContextPack(Box::new(StubPack {
                manifest: Manifest::new("pr-context", API_VERSION, []),
                text: pack_text,
            })),
        ),
    ])
    .unwrap()
    .with_secrets(review_kernel::Secrets::new([secret.to_string()]))
    .with_output_bounds(BTreeMap::from([("pr-context".to_string(), 64)]));

    let req = Request::new("Review this PR.");
    host.review("cap", &req, Path::new("/unused")).unwrap();
    let captured = prompts.lock().unwrap();
    assert_eq!(captured.len(), 1);
    let prompt = &captured[0];
    assert!(
        prompt.starts_with("Review this PR.\n\ndiff_stats: [REDACTED] "),
        "{prompt}"
    );
    assert!(!prompt.contains(secret), "{prompt}");
    assert!(
        prompt.contains("[context pack `pr-context` truncated at the 64-byte bound;"),
        "{prompt}"
    );

    // 2. Empty pack or non-pack run leaves Request.prompt unchanged.
    let prompts2 = Arc::new(Mutex::new(Vec::new()));
    let host2 = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(CapturingProvider {
                manifest: Manifest::new("cap", API_VERSION, []),
                prompts: Arc::clone(&prompts2),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::ContextPack(Box::new(StubPack {
                manifest: Manifest::new("empty-pack", API_VERSION, []),
                text: String::new(),
            })),
        ),
    ])
    .unwrap();
    host2.review("cap", &req, Path::new("/unused")).unwrap();
    assert_eq!(prompts2.lock().unwrap().as_slice(), &["Review this PR."]);
}
