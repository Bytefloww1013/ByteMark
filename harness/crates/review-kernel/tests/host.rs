//! Plugin host checks with fixture plugins. The fixtures live here, in the kernel's tests, so no
//! plugin crate becomes a kernel dependency.

#[path = "support/git_fixture.rs"]
mod git_fixture;

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use plugin_api::{
    API_VERSION, Answer, BoxFuture, ContextPack, ContextPackCtx, EVENT_TEXT_LIMIT_BYTES, Effect,
    Event, FilterCtx, Finding, FindingFilter, Form, Level, Manifest, MaxSeverity, Observer, Plugin,
    PluginError, Provider, ProviderCtx, Request, Response, Review, RunEvent, RunStatus,
    SandboxError, SandboxExec, SendError, Severity, ShellRequest, ShellResult, Sink, SinkCtx, Tool,
    ToolCall, ToolCtx, ToolOutcome, ToolOutput, ToolStatus,
};
use review_kernel::config::{self, ModelCatalog, PluginIds, RepoConfigSource, Sources};
use review_kernel::{Git, Host, LoadError, PluginSlot, Registered, Repo, RunError};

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

/// A filter that removes every finding whose severity is listed.
struct DropFilter {
    manifest: Manifest,
    severities: Vec<Severity>,
}

impl Plugin for DropFilter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl FindingFilter for DropFilter {
    fn filter<'a>(
        &'a self,
        _ctx: &'a FilterCtx,
        mut answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>> {
        if let Some(result) = answer.result.as_mut()
            && let Some(findings) = result.findings.as_mut()
        {
            findings.retain(|finding| !self.severities.contains(&finding.severity));
        }
        Box::pin(async move { Ok(answer) })
    }
}

/// A scripted provider that records each request.
struct QueueProvider {
    manifest: Manifest,
    responses: Mutex<VecDeque<Response>>,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Plugin for QueueProvider {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for QueueProvider {
    fn send<'a>(
        &'a self,
        _ctx: &'a ProviderCtx,
        req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        self.requests.lock().unwrap().push(req.clone());
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted response");
        Box::pin(async move { Ok(next) })
    }
}

/// A filter that counts calls and optionally drops findings by severity or id.
struct CountingDropFilter {
    manifest: Manifest,
    drop_severity: Option<Severity>,
    drop_id: Option<&'static str>,
    calls: Arc<Mutex<usize>>,
}

impl Plugin for CountingDropFilter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl FindingFilter for CountingDropFilter {
    fn filter<'a>(
        &'a self,
        _ctx: &'a FilterCtx,
        mut answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>> {
        *self.calls.lock().unwrap() += 1;
        if let Some(result) = answer.result.as_mut()
            && let Some(findings) = result.findings.as_mut()
        {
            findings.retain(|finding| {
                self.drop_severity.as_ref() != Some(&finding.severity)
                    && self.drop_id != Some(finding.id.as_str())
            });
        }
        Box::pin(async move { Ok(answer) })
    }
}

/// A filter that drops one severity and adds a planted finding, which keeps the finding count
/// unchanged when one finding of `drop` is present.
struct ReplaceFilter {
    manifest: Manifest,
    drop: Severity,
    plant: Finding,
}

impl Plugin for ReplaceFilter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl FindingFilter for ReplaceFilter {
    fn filter<'a>(
        &'a self,
        _ctx: &'a FilterCtx,
        mut answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>> {
        if let Some(result) = answer.result.as_mut()
            && let Some(findings) = result.findings.as_mut()
        {
            findings.retain(|finding| finding.severity != self.drop);
            findings.push(self.plant.clone());
        }
        Box::pin(async move { Ok(answer) })
    }
}

/// A finding whose `end_line` is lower than its `line`.
fn backwards_finding() -> Finding {
    let mut finding = Finding::new("F9", "a.rs", Severity::Low, "T", "S.");
    finding.line = Some(5);
    finding.end_line = Some(2);
    finding
}

fn refute_markdown_candidates() -> plugin_api::SubagentStrategy {
    plugin_api::SubagentStrategy::RefuteCandidates(plugin_api::CandidateRule::new(
        ["md", "mdx"],
        true,
    ))
}

/// Runs a primary pass followed by one candidate-only refuter on both dispatch paths.
fn review_candidate_refuter(
    primary_body: &str,
    refuter_body: &str,
) -> Vec<plugin_api::ReviewResult> {
    use plugin_api::{CatalogRow, Door, ReviewPass, WireFormat};

    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];
    let mut results = Vec::new();
    for use_chain in [false, true] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider = QueueProvider {
            manifest: Manifest::new("refuter-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([
                Response::new(primary_body.to_string()),
                Response::new(refuter_body.to_string()),
            ])),
            requests: Arc::clone(&requests),
        };
        let host = Host::load(vec![Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(provider)),
        )])
        .unwrap();
        let req = Request::new("Review this PR.");
        let sub = ReviewPass::new("docs", "sys", "Verify claims.", "default", Door::TwoWayDoor)
            .with_reviewer("docs-refuter")
            .with_subagent_strategy(refute_markdown_candidates());
        let result = if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("refuter-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap()
        } else {
            host.review_with_subagents("refuter-provider", &req, &[sub], Path::new("unused"))
                .unwrap()
        };
        assert_eq!(requests.lock().unwrap().len(), 2, "use_chain={use_chain}");
        results.push(result);
    }
    results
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

/// FF-0003-1: only the built-in `grep` tool receives the kernel-owned ripgrep search handle in
/// its `ToolCtx`; every other built-in tool and a declarative plugin reusing the id `grep`
/// receive `ctx.search().is_none()`.
#[test]
fn only_built_in_grep_receives_text_search_handle() {
    struct InspectSearchTool {
        manifest: Manifest,
        saw_search: Arc<Mutex<Option<bool>>>,
    }

    impl Plugin for InspectSearchTool {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Tool for InspectSearchTool {
        fn call<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            _call: &'a ToolCall,
        ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
            let saw = ctx.search().is_some();
            *self.saw_search.lock().unwrap() = Some(saw);
            Box::pin(async move { Ok(ToolOutput::ok(if saw { "search" } else { "no-search" })) })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    git_fixture::init(&repo_dir);
    let sha = git_fixture::commit(&repo_dir, &[("src/a.txt", Some("needle\n"))], "base");
    let pinned = Repo::resolve(Git::open(&repo_dir).unwrap(), &sha, &sha).unwrap();

    let grep_saw = Arc::new(Mutex::new(None));
    let other_saw = Arc::new(Mutex::new(None));
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![
                ToolCall::new("c-grep", "grep", "{}"),
                ToolCall::new("c-other", "inspector", "{}"),
            ]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&outcomes),
    };
    let host = Host::load(vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(InspectSearchTool {
                manifest: Manifest::new("grep", API_VERSION, []),
                saw_search: Arc::clone(&grep_saw),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(InspectSearchTool {
                manifest: Manifest::new("inspector", API_VERSION, []),
                saw_search: Arc::clone(&other_saw),
            })),
        ),
    ])
    .expect("built-in tools load without effects")
    .with_repo(&pinned, RepoConfigSource::Base);

    host.review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(
        *grep_saw.lock().unwrap(),
        Some(true),
        "built-in grep must receive the search handle"
    );
    assert_eq!(
        *other_saw.lock().unwrap(),
        Some(false),
        "non-grep built-in tool must not receive the search handle"
    );
    let recorded = &outcomes.lock().unwrap()[1];
    assert_eq!(recorded[0].output, "search");
    assert_eq!(recorded[1].output, "no-search");

    // The second half of FF-0003-1: a declarative plugin reusing the `grep` id gets no handle.
    let declarative_saw = Arc::new(Mutex::new(None));
    let outcomes_decl = Arc::new(Mutex::new(Vec::new()));
    let decl_provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![ToolCall::new("c-decl", "grep", "{}")]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&outcomes_decl),
    };
    let decl_host = Host::load(vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(decl_provider))),
        Registered::new(
            Form::Declarative,
            PluginSlot::Tool(Box::new(InspectSearchTool {
                manifest: Manifest::new("grep", API_VERSION, []),
                saw_search: Arc::clone(&declarative_saw),
            })),
        ),
    ])
    .expect("declarative grep tool loads without effects")
    .with_repo(&pinned, RepoConfigSource::Base);
    decl_host
        .review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(
        *declarative_saw.lock().unwrap(),
        Some(false),
        "declarative grep must not receive the search handle"
    );
    let recorded_decl = &outcomes_decl.lock().unwrap()[1];
    assert_eq!(recorded_decl[0].output, "no-search");
}

/// Only the built-in `scan-read` tool receives the kernel-owned read-only scan handle in its
/// `ToolCtx`; other built-in tools and a declarative plugin reusing the id get `None`.
#[test]
fn only_built_in_scan_read_receives_scan_files_handle() {
    struct InspectScanTool {
        manifest: Manifest,
        saw_scan: Arc<Mutex<Option<bool>>>,
    }

    impl Plugin for InspectScanTool {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Tool for InspectScanTool {
        fn call<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            _call: &'a ToolCall,
        ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
            let saw = ctx.scan_files().is_some();
            *self.saw_scan.lock().unwrap() = Some(saw);
            Box::pin(async move { Ok(ToolOutput::ok(if saw { "scan" } else { "no-scan" })) })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let scan_root = dir.path().join("skills");
    fs::create_dir_all(scan_root.join("blast-radius/scan-results")).unwrap();
    fs::write(
        scan_root.join("blast-radius/scan-results/blast-scan.ndjson"),
        "{\"kind\":\"scan-result\"}\n",
    )
    .unwrap();
    let metadata = review_kernel::scan::parse_metadata(
        br#"{"version":1,"phase":"done","statuses":[{"skill":"blast-radius","scan":"blast-scan","outcome":"ok","exit_code":0,"seconds":0,"reason":"","records":{"emitted":0,"kept":0,"shortened":0,"over_budget":0,"oversize":0,"invalid":0}}]}"#,
    )
    .unwrap();
    let scan_context = review_kernel::scan::ScanContext::new(metadata, &scan_root);

    let scan_saw = Arc::new(Mutex::new(None));
    let other_saw = Arc::new(Mutex::new(None));
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![
                ToolCall::new("c-scan", "scan-read", "{}"),
                ToolCall::new("c-other", "inspector", "{}"),
            ]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&outcomes),
    };
    let host = Host::load(vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(InspectScanTool {
                manifest: Manifest::new("scan-read", API_VERSION, []),
                saw_scan: Arc::clone(&scan_saw),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(InspectScanTool {
                manifest: Manifest::new("inspector", API_VERSION, []),
                saw_scan: Arc::clone(&other_saw),
            })),
        ),
    ])
    .expect("built-in tools load without effects")
    .with_scan_context(scan_context);

    host.review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(*scan_saw.lock().unwrap(), Some(true));
    assert_eq!(*other_saw.lock().unwrap(), Some(false));
    let recorded = &outcomes.lock().unwrap()[1];
    assert_eq!(recorded[0].output, "scan");
    assert_eq!(recorded[1].output, "no-scan");

    let declarative_saw = Arc::new(Mutex::new(None));
    let outcomes_decl = Arc::new(Mutex::new(Vec::new()));
    let decl_provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![ToolCall::new("c-decl", "scan-read", "{}")]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&outcomes_decl),
    };
    let metadata =
        review_kernel::scan::parse_metadata(br#"{"version":1,"phase":"done","statuses":[]}"#)
            .unwrap();
    let decl_host = Host::load(vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(decl_provider))),
        Registered::new(
            Form::Declarative,
            PluginSlot::Tool(Box::new(InspectScanTool {
                manifest: Manifest::new("scan-read", API_VERSION, []),
                saw_scan: Arc::clone(&declarative_saw),
            })),
        ),
    ])
    .expect("declarative scan-read tool loads without effects")
    .with_scan_context(review_kernel::scan::ScanContext::new(metadata, &scan_root));
    decl_host
        .review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(*declarative_saw.lock().unwrap(), Some(false));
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

fn drop_filter(id: &str, severities: &[Severity]) -> Registered {
    Registered::new(
        Form::BuiltIn,
        PluginSlot::FindingFilter(Box::new(DropFilter {
            manifest: Manifest::new(id, API_VERSION, []),
            severities: severities.to_vec(),
        })),
    )
}

fn replace_filter(id: &str, drop: Severity, plant: Finding) -> Registered {
    Registered::new(
        Form::BuiltIn,
        PluginSlot::FindingFilter(Box::new(ReplaceFilter {
            manifest: Manifest::new(id, API_VERSION, []),
            drop,
            plant,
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

const SUMMARY_BLOCK: &str = r#"{
  "merge_risk": 2,
  "max_severity": "medium",
  "verdict": "MERGE_WITH_CAUTION",
  "risk_breakdown": {
    "blast_radius": 1,
    "finding_severity": 3,
    "reversibility": 1,
    "verification": 2,
    "scope_alignment": 1
  },
  "findings": [
    {"id": "F-low", "file": "a.rs", "line": 1, "severity": "low", "title": "Low", "summary": "Low."},
    {"id": "F-med", "file": "b.rs", "line": 2, "severity": "medium", "title": "Med", "summary": "Med."}
  ]
}"#;

#[test]
fn dropping_a_finding_recomputes_summary_severity_factor_and_verdict() {
    let (host, sink) = host_with_filters(
        &answer_with(SUMMARY_BLOCK),
        vec![drop_filter("drop-medium", &[Severity::Medium])],
    );
    let result = host
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(result.findings().len(), 1);
    assert_eq!(result.findings()[0].id, "F-low");
    assert_eq!(result.merge_risk, 2);
    assert_eq!(result.max_severity, Some(MaxSeverity::Low));
    assert_eq!(result.verdict.as_deref(), Some("MERGE_WITH_NOTES"));
    let breakdown = result.risk_breakdown.as_ref().unwrap();
    assert_eq!(breakdown["finding_severity"], 2);
    assert_eq!(breakdown["blast_radius"], 1);
    assert_eq!(breakdown["verification"], 2);
    let calls = sink.sink_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].result, result);
}

#[test]
fn sequential_filters_reconcile_summary_after_the_last_drop() {
    let (host, sink) = host_with_filters(
        &answer_with(SUMMARY_BLOCK),
        vec![
            drop_filter("drop-medium", &[Severity::Medium]),
            drop_filter("drop-low", &[Severity::Low]),
        ],
    );
    let result = host
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert!(result.findings().is_empty());
    assert_eq!(result.merge_risk, 2);
    assert_eq!(result.max_severity, Some(MaxSeverity::None));
    assert_eq!(result.verdict.as_deref(), Some("CLEAN"));
    let breakdown = result.risk_breakdown.as_ref().unwrap();
    assert_eq!(breakdown["finding_severity"], 1);
    assert_eq!(breakdown["blast_radius"], 1);
    assert_eq!(sink.sink_calls.lock().unwrap()[0].result, result);
}

#[test]
fn reconciled_verdict_follows_the_remaining_merge_risk() {
    for (risk, expected_verdict) in [
        (3, "MERGE_WITH_CAUTION"),
        (4, "FIX_BEFORE_MERGE"),
        (5, "BLOCK"),
    ] {
        let block = format!(
            r#"{{"merge_risk":{risk},"max_severity":"medium","verdict":"CLEAN","findings":[{{"id":"F1","file":"a.rs","line":1,"severity":"medium","title":"Med","summary":"Med."}}]}}"#
        );
        let (host, _) = host_with_filters(
            &answer_with(&block),
            vec![drop_filter("drop-medium", &[Severity::Medium])],
        );
        let result = host
            .review("fixture-provider", &Request::default(), Path::new("unused"))
            .unwrap();
        assert!(result.findings().is_empty(), "risk {risk}");
        assert_eq!(result.max_severity, Some(MaxSeverity::None), "risk {risk}");
        assert_eq!(
            result.verdict.as_deref(),
            Some(expected_verdict),
            "risk {risk}"
        );
        assert!(result.risk_breakdown.is_none(), "risk {risk}");
    }
}

#[test]
fn reconciled_verdict_applies_severity_floors_without_changing_merge_risk() {
    for (severity, expected_max, factor, expected_verdict) in [
        (Severity::High, MaxSeverity::High, 4, "FIX_BEFORE_MERGE"),
        (Severity::Critical, MaxSeverity::Critical, 5, "BLOCK"),
    ] {
        let block = format!(
            r#"{{"merge_risk":2,"max_severity":"low","verdict":"MERGE_WITH_NOTES","risk_breakdown":{{"finding_severity":2}},"findings":[{{"id":"F-low","file":"a.rs","line":1,"severity":"low","title":"Low","summary":"Low."}},{{"id":"F-keep","file":"a.rs","line":2,"severity":"{}","title":"Keep","summary":"Keep."}}]}}"#,
            severity.as_str()
        );
        let (host, _) = host_with_filters(
            &answer_with(&block),
            vec![drop_filter("drop-low", &[Severity::Low])],
        );
        let result = host
            .review("fixture-provider", &Request::default(), Path::new("unused"))
            .unwrap();
        let name = severity.as_str();
        assert_eq!(result.findings().len(), 1, "{name}");
        assert_eq!(result.merge_risk, 2, "{name}");
        assert_eq!(result.max_severity, Some(expected_max), "{name}");
        assert_eq!(result.verdict.as_deref(), Some(expected_verdict), "{name}");
        assert_eq!(
            result.risk_breakdown.as_ref().unwrap()["finding_severity"],
            factor,
            "{name}"
        );
    }
}

#[test]
fn a_same_count_replacement_reconciles_summary() {
    for (plant, expected_max, expected_factor, expected_verdict) in [
        (
            Finding::new("F1", "a.rs", Severity::Medium, "Med", "Med."),
            MaxSeverity::Medium,
            3,
            "MERGE_WITH_NOTES",
        ),
        (
            Finding::new("F2", "a.rs", Severity::High, "High", "High."),
            MaxSeverity::High,
            4,
            "FIX_BEFORE_MERGE",
        ),
    ] {
        let block = r#"{
          "merge_risk": 2,
          "max_severity": "low",
          "verdict": "MERGE_WITH_NOTES",
          "risk_breakdown": {"finding_severity": 2},
          "findings": [
            {"id": "F1", "file": "a.rs", "line": 1, "severity": "low", "title": "Low", "summary": "Low."}
          ]
        }"#;
        let (host, _) = host_with_filters(
            &answer_with(block),
            vec![replace_filter("replace-low", Severity::Low, plant)],
        );
        let result = host
            .review("fixture-provider", &Request::default(), Path::new("unused"))
            .unwrap();
        assert_eq!(result.findings().len(), 1);
        assert_eq!(result.merge_risk, 2);
        assert_eq!(result.max_severity, Some(expected_max));
        assert_eq!(result.verdict.as_deref(), Some(expected_verdict));
        assert_eq!(
            result.risk_breakdown.as_ref().unwrap()["finding_severity"],
            expected_factor
        );
    }
}

#[test]
fn a_declarative_drop_lowers_a_declared_max_severity() {
    let block = r#"{
      "merge_risk": 2,
      "max_severity": "high",
      "verdict": "FIX_BEFORE_MERGE",
      "risk_breakdown": {"finding_severity": 4},
      "findings": [
        {"id": "F-low", "file": "a.rs", "line": 1, "severity": "low", "title": "Low", "summary": "Low."},
        {"id": "F-med", "file": "b.rs", "line": 2, "severity": "medium", "title": "Med", "summary": "Med."}
      ]
    }"#;
    let (host, _) = host_with_filters(
        &answer_with(block),
        vec![drop_filter("drop-low", &[Severity::Low])],
    );
    let result = host
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(result.findings().len(), 1);
    assert_eq!(result.merge_risk, 2);
    assert_eq!(result.max_severity, Some(MaxSeverity::Medium));
    assert_eq!(result.verdict.as_deref(), Some("MERGE_WITH_NOTES"));
    assert_eq!(
        result.risk_breakdown.as_ref().unwrap()["finding_severity"],
        3
    );
}

#[test]
fn a_filter_that_removes_nothing_leaves_summary_claims_alone() {
    let block = r#"{
      "merge_risk": 2,
      "max_severity": "high",
      "verdict": "CUSTOM",
      "risk_breakdown": {"blast_radius": 1, "finding_severity": 5},
      "findings": [
        {"id": "F-low", "file": "a.rs", "line": 1, "severity": "low", "title": "Low", "summary": "Low."}
      ]
    }"#;
    let (host, _) = host_with_filters(
        &answer_with(block),
        vec![drop_filter("drop-critical", &[Severity::Critical])],
    );
    let result = host
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(result.max_severity, Some(MaxSeverity::High));
    assert_eq!(result.verdict.as_deref(), Some("CUSTOM"));
    assert_eq!(
        result.risk_breakdown.as_ref().unwrap()["finding_severity"],
        5
    );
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
    let mut plugin_ids = PluginIds::default();
    for entry in &registry {
        if let Some((kind, id)) = entry.config_kind().zip(entry.id()) {
            plugin_ids.add(kind, id);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("operator.yaml");
    std::fs::write(&file, operator).unwrap();
    let sources = Sources {
        operator_file: Some(file),
        ..Sources::default()
    };
    let config = config::load(&sources, None, &plugin_ids, &ModelCatalog::empty())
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
    let mut plugin_ids = PluginIds::default();
    for entry in &registry {
        if let Some((kind, id)) = entry.config_kind().zip(entry.id()) {
            plugin_ids.add(kind, id);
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
    let config = config::load(&sources, None, &plugin_ids, &ModelCatalog::empty())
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
    cuts: Vec<usize>,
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
        let mut out = ToolOutput::ok(self.payload.clone()).with_cuts(self.cuts.clone());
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

/// A tool's cuts reach an observer at the same place in the text, or not at all: the kernel's
/// redaction, its output bound, its note and the event text bound all change the text.
#[test]
fn a_cut_that_a_tool_reports_keeps_its_place_or_is_dropped() {
    let event_bound = EVENT_TEXT_LIMIT_BYTES;
    let long = "é".repeat(event_bound);
    // The payload, the cuts in it, the output bound, and the text before each cut that is left.
    let cases: [(&str, Vec<usize>, u64, Vec<&str>); 5] = [
        ("abc...def", vec![3], 100, vec!["abc"]),
        // Out of order, past the end, and in a character.
        (
            "é...é",
            vec![7, 2, 1, 8, usize::MAX],
            100,
            vec!["é...é", "é"],
        ),
        // The bound cuts at 6: a cut there stays, and one in the text that the note replaces goes.
        ("abc...def", vec![3, 6, 7, 9], 6, vec!["abc", "abc..."]),
        // The event text bound comes after the tool's bound.
        (
            &long,
            vec![2, event_bound, event_bound + 2, long.len()],
            100_000,
            vec!["é", &long[..event_bound]],
        ),
        ("", vec![0, 1], 100, vec![""]),
    ];
    for (payload, cuts, bound, want) in cases {
        let (outcomes, events) = run_tool_case(
            EchoTool {
                manifest: Manifest::new("echo", API_VERSION, []),
                payload: payload.into(),
                ask_max_bytes: None,
                cuts: cuts.clone(),
                fail_with_plugin_error: false,
                seen_bound: Arc::default(),
            },
            BTreeMap::from([("echo".into(), bound)]),
        );
        let event = events
            .iter()
            .find(|event| matches!(event.event, Event::ToolResult { .. }))
            .unwrap();
        let Event::ToolResult {
            result: Some(text),
            cuts: left,
            ..
        } = &event.event
        else {
            panic!("{event:?}");
        };
        let before: Vec<&str> = left.iter().map(|&cut| &text[..cut]).collect();
        assert_eq!(before, want, "{cuts:?}, bound {bound}");
        // The list is for observers only.
        let written = serde_json::to_value(event).unwrap();
        assert!(written.get("cuts").is_none(), "{written}");
        assert!(!format!("{:?}", outcomes[0]).contains("cuts"));
    }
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
            cuts: Vec::new(),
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
            cuts: Vec::new(),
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
            cuts: Vec::new(),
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
fn accumulated_tool_output_budget_refuses_further_calls_and_emits_events() {
    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![ToolCall::new("c1", "echo", "{}")]),
            Response::new("").with_tool_calls(vec![ToolCall::new("c2", "echo", "{}")]),
            Response::new("").with_tool_calls(vec![ToolCall::new("c3", "echo", "{}")]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&seen_outcomes),
    };
    let registry = vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(EchoTool {
                manifest: Manifest::new("echo", API_VERSION, []),
                payload: "a".repeat(200_000),
                ask_max_bytes: None,
                cuts: Vec::new(),
                fail_with_plugin_error: false,
                seen_bound: Arc::new(Mutex::new(None)),
            })),
        ),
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
        .with_output_bounds(BTreeMap::from([("echo".into(), 200_000)]));
    host.review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();
    let seen = seen_outcomes.lock().unwrap();
    assert_eq!(seen[1][0].status, ToolStatus::Ok);
    assert!(seen[1][0].output.starts_with(&"a".repeat(200_000)));
    assert_eq!(
        seen[1][0]
            .output
            .matches("[review tool-output budget:")
            .count(),
        1
    );
    assert!(
        seen[1][0]
            .output
            .contains("this pass has used 200000 of 262144 bytes"),
        "{}",
        seen[1][0].output
    );
    assert_eq!(seen[2][0].status, ToolStatus::Ok);
    assert!(!seen[2][0].output.contains("[review tool-output budget:"));
    assert_eq!(seen[3][0].status, ToolStatus::Refused);
    assert!(
        seen[3][0].output.contains("tool output budget exceeded"),
        "{}",
        seen[3][0].output
    );
    let events = events.lock().unwrap();
    let called = events
        .iter()
        .any(|event| matches!(&event.event, Event::ToolCalled { call, .. } if call == "c3"));
    let refused = events.iter().find_map(|event| match &event.event {
        Event::ToolResult {
            call,
            status,
            refused_by,
            ..
        } if call == "c3" => Some((*status, refused_by.clone())),
        _ => None,
    });
    assert!(called, "the refused call still emits tool_called");
    assert_eq!(
        refused,
        Some((ToolStatus::Refused, Some("budget".to_string())))
    );
}

#[test]
fn tool_plugin_error_maps_to_tool_error_without_stopping_review() {
    let (outcomes, _) = run_tool_case(
        EchoTool {
            manifest: Manifest::new("echo", API_VERSION, []),
            payload: String::new(),
            ask_max_bytes: None,
            cuts: Vec::new(),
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
fn configured_tool_output_budget_warns_once_before_refusal_and_reaches_guard_counters() {
    use plugin_api::{Guard, PlannedCall, RunCounters, Verdict};

    struct CaptureBudgetGuard {
        manifest: Manifest,
        seen_limits: Arc<Mutex<Vec<Option<u64>>>>,
    }
    impl Plugin for CaptureBudgetGuard {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Guard for CaptureBudgetGuard {
        fn gate(&self, _call: &PlannedCall, counters: &RunCounters) -> Verdict {
            self.seen_limits
                .lock()
                .unwrap()
                .push(counters.max_tool_output_bytes_per_pass);
            Verdict::allow()
        }
    }

    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let seen_limits = Arc::new(Mutex::new(Vec::new()));
    let provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![ToolCall::new("c1", "echo", "{}")]),
            Response::new("").with_tool_calls(vec![ToolCall::new("c2", "echo", "{}")]),
            Response::new("").with_tool_calls(vec![ToolCall::new("c3", "echo", "{}")]),
            Response::new("").with_tool_calls(vec![ToolCall::new("c4", "echo", "{}")]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&seen_outcomes),
    };
    let registry = vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(EchoTool {
                manifest: Manifest::new("echo", API_VERSION, []),
                payload: "a".repeat(200),
                ask_max_bytes: None,
                cuts: Vec::new(),
                fail_with_plugin_error: false,
                seen_bound: Arc::new(Mutex::new(None)),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Guard(Box::new(CaptureBudgetGuard {
                manifest: Manifest::new("capture-guard", API_VERSION, []),
                seen_limits: Arc::clone(&seen_limits),
            })),
        ),
    ];
    let host = Host::load(registry)
        .unwrap()
        .with_max_tool_output_bytes_per_pass(500)
        .with_output_bounds(BTreeMap::from([("echo".into(), 200)]));
    host.review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();

    let seen = seen_outcomes.lock().unwrap();
    assert_eq!(
        seen.len(),
        5,
        "five requests: four tool turns and the final turn"
    );
    assert_eq!(seen[1][0].status, ToolStatus::Ok);
    assert_eq!(seen[1][0].output, "a".repeat(200));
    assert_eq!(seen[2][0].status, ToolStatus::Ok);
    assert!(
        seen[2][0]
            .output
            .contains("[review tool-output budget: this pass has used 400 of 500 bytes"),
        "{}",
        seen[2][0].output
    );
    assert_eq!(
        seen[2][0]
            .output
            .matches("[review tool-output budget:")
            .count(),
        1
    );
    assert_eq!(seen[3][0].status, ToolStatus::Ok);
    assert!(seen[3][0].output.starts_with(&"a".repeat(200)));
    assert!(!seen[3][0].output.contains("[review tool-output budget:"));
    let refused = &seen[4][0];
    assert_eq!(refused.status, ToolStatus::Refused);
    assert!(
        refused.output.contains("tool output budget exceeded"),
        "{}",
        refused.output
    );
    let warnings: usize = seen
        .iter()
        .map(|turn| {
            turn.iter()
                .filter(|outcome| outcome.output.contains("[review tool-output budget:"))
                .count()
        })
        .sum();
    assert_eq!(warnings, 1, "the warning must appear once per pass");
    let seen_limits = seen_limits.lock().unwrap();
    assert!(!seen_limits.is_empty());
    assert!(
        seen_limits.iter().all(|limit| *limit == Some(500)),
        "{seen_limits:?}"
    );
}

#[test]
fn configured_max_turns_limits_the_pass_and_warns_on_the_penultimate_turn() {
    struct CaptureProvider {
        manifest: Manifest,
        requests: Arc<Mutex<Vec<Request>>>,
        responses: Mutex<VecDeque<Response>>,
    }
    impl Plugin for CaptureProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for CaptureProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            request: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.requests.lock().unwrap().push(request.clone());
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted response");
            Box::pin(async move { Ok(response) })
        }
    }

    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = CaptureProvider {
        manifest: Manifest::new("capture-provider", API_VERSION, []),
        requests: Arc::clone(&requests),
        responses: Mutex::new(VecDeque::from([
            Response::new("step 1").with_tool_calls(vec![ToolCall::new("c1", "missing", "{}")]),
            Response::new("step 2").with_tool_calls(vec![ToolCall::new("c2", "missing", "{}")]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
    };
    let host = Host::load(vec![Registered::new(
        Form::BuiltIn,
        PluginSlot::Provider(Box::new(provider)),
    )])
    .unwrap()
    .with_max_turns(3);
    host.review(
        "capture-provider",
        &Request::new("Review this PR."),
        Path::new("unused"),
    )
    .unwrap();
    let seen = requests.lock().unwrap();
    assert_eq!(seen.len(), 3);
    for request in seen.iter() {
        assert_eq!(request.prompt, "Review this PR.");
        assert!(
            !request.prompt.contains("[review turn limit:"),
            "{}",
            request.prompt
        );
    }
    assert!(seen[0].notice.is_none(), "{:?}", seen[0].notice);
    assert!(
        seen[1]
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("[review turn limit:")),
        "{:?}",
        seen[1].notice
    );
    assert!(
        seen[2]
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("[review turn limit:")),
        "{:?}",
        seen[2].notice
    );
}

#[test]
fn unavailable_tool_errors_obey_kernel_output_bounds() {
    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let huge_name = "q".repeat(60_000);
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

    // 60,000-byte unknown tool name is cut at DEFAULT_OUTPUT_BOUND and omits the untrusted name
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

#[test]
fn guard_refusal_on_token_budget_sets_refused_by_and_stops_run() {
    use plugin_api::{
        Event, Guard, Level, Observer, PlannedCall, RunCounters, RunEvent, ToolCall, ToolStatus,
        Usage, Verdict,
    };
    use std::collections::VecDeque;
    use std::sync::Arc;

    struct TokenGuard(Manifest);
    impl Plugin for TokenGuard {
        fn manifest(&self) -> &Manifest {
            &self.0
        }
    }
    impl Guard for TokenGuard {
        fn gate(&self, _call: &PlannedCall, counters: &RunCounters) -> Verdict {
            if let Some(limit) = counters.token_limit
                && let Some(used) = counters.total_tokens()
                && used >= limit
            {
                return Verdict::refuse(format!(
                    "token budget exceeded: used {used} tokens against the {limit} token limit"
                ));
            }
            Verdict::allow()
        }
    }

    struct ToolCaller {
        manifest: Manifest,
        turns: Mutex<VecDeque<Response>>,
    }
    impl Plugin for ToolCaller {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for ToolCaller {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            _req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            let resp = self.turns.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { Ok(resp) })
        }
    }

    struct Capture(Manifest, Arc<Mutex<Vec<RunEvent>>>);
    impl Plugin for Capture {
        fn manifest(&self) -> &Manifest {
            &self.0
        }
    }
    impl Observer for Capture {
        fn level(&self) -> Level {
            Level::Full
        }
        fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
            self.1.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let provider = ToolCaller {
        manifest: Manifest::new("caller", API_VERSION, []),
        turns: Mutex::new(VecDeque::from([Response::new("")
            .with_tool_calls(vec![ToolCall::new("c1", "read", "{}")])
            .with_usage(Usage::new(Some(80), Some(30), None))])),
    };
    let host = Host::load(vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Guard(Box::new(TokenGuard(Manifest::new(
                "budget",
                API_VERSION,
                [],
            )))),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Observer(Box::new(Capture(
                Manifest::new("cap", API_VERSION, []),
                Arc::clone(&events),
            ))),
        ),
    ])
    .unwrap()
    .with_token_limit(Some(100));

    let err = host
        .review("caller", &Request::new("review"), Path::new("unused"))
        .unwrap_err();
    assert!(
        matches!(&err, RunError::BudgetSpent(msg) if msg.contains("token budget")),
        "{err}"
    );
    let recorded = events.lock().unwrap();
    let refused = recorded.iter().find_map(|e| match &e.event {
        Event::ToolResult {
            status: ToolStatus::Refused,
            refused_by,
            result,
            ..
        } => Some((refused_by.clone(), result.clone())),
        _ => None,
    });
    let (refused_by, result) = refused.expect("expected refused ToolResult event");
    assert_eq!(refused_by.as_deref(), Some("budget"));
    assert!(result.unwrap().contains("token budget"));
}

#[test]
fn pending_provider_is_cancelled_when_whole_run_deadline_expires() {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};

    struct PendingFuture {
        dropped: Arc<AtomicBool>,
    }
    impl Future for PendingFuture {
        type Output = Result<Response, SendError>;
        fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Pending
        }
    }
    impl Drop for PendingFuture {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    struct StalledProvider {
        manifest: Manifest,
        dropped: Arc<AtomicBool>,
    }
    impl Plugin for StalledProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for StalledProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            _req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            Box::pin(PendingFuture {
                dropped: Arc::clone(&self.dropped),
            })
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let sink: &'static Fixture =
        Box::leak(Box::new(Fixture::new("stalled-sink", API_VERSION, &[])));
    let host = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(StalledProvider {
                manifest: Manifest::new("stalled", API_VERSION, []),
                dropped: Arc::clone(&dropped),
            })),
        ),
        Registered::new(Form::BuiltIn, PluginSlot::Sink(Box::new(sink))),
    ])
    .unwrap()
    .with_run_time(Duration::from_millis(30));

    let started = Instant::now();
    let err = host
        .review("stalled", &Request::new("review"), Path::new("unused"))
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        matches!(&err, RunError::BudgetSpent(_)),
        "expected BudgetSpent, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "stalled future took too long to cancel: {elapsed:?}"
    );
    assert!(
        dropped.load(Ordering::SeqCst),
        "pending provider future was not dropped on cancellation"
    );
    assert!(sink.sink_calls.lock().unwrap().is_empty());
    assert_eq!(host.last_attempts().len(), 1);
}

#[test]
fn late_returning_provider_past_deadline_never_reaches_filters_or_sinks() {
    use std::time::Duration;

    struct LateProvider {
        manifest: Manifest,
        delay: Duration,
        answer: String,
    }
    impl Plugin for LateProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for LateProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            _req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            let delay = self.delay;
            let answer = self.answer.clone();
            Box::pin(async move {
                std::thread::sleep(delay);
                Ok(Response::new(answer))
            })
        }
    }

    static LATE_FILTER_CALLS: Mutex<usize> = Mutex::new(0);
    let sink: &'static Fixture = Box::leak(Box::new(Fixture::new("late-sink", API_VERSION, &[])));
    let host = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(LateProvider {
                manifest: Manifest::new("late", API_VERSION, []),
                delay: Duration::from_millis(60),
                answer: answer_with(r#"{"merge_risk":1}"#),
            })),
        ),
        filter("late-filter", None, &LATE_FILTER_CALLS),
        Registered::new(Form::BuiltIn, PluginSlot::Sink(Box::new(sink))),
    ])
    .unwrap()
    .with_run_time(Duration::from_millis(20));

    let err = host
        .review("late", &Request::new("review"), Path::new("unused"))
        .unwrap_err();
    assert!(
        matches!(&err, RunError::BudgetSpent(_)),
        "expected BudgetSpent, got {err:?}"
    );
    assert_eq!(
        *LATE_FILTER_CALLS.lock().unwrap(),
        0,
        "late response reached a filter"
    );
    assert!(
        sink.sink_calls.lock().unwrap().is_empty(),
        "late response reached a sink"
    );
}

#[test]
fn transient_failure_hitting_token_limit_refuses_resend_and_sends_one_request() {
    use plugin_api::{Guard, PlannedCall, RunCounters, Usage, Verdict};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct TokenGuard(Manifest);
    impl Plugin for TokenGuard {
        fn manifest(&self) -> &Manifest {
            &self.0
        }
    }
    impl Guard for TokenGuard {
        fn gate(&self, _call: &PlannedCall, counters: &RunCounters) -> Verdict {
            if let Some(limit) = counters.token_limit
                && let Some(used) = counters.total_tokens()
                && used >= limit
            {
                return Verdict::refuse(format!(
                    "token budget exceeded: used {used} tokens against the {limit} token limit"
                ));
            }
            Verdict::allow()
        }
    }

    struct CountingTransient {
        manifest: Manifest,
        calls: Arc<AtomicUsize>,
    }
    impl Plugin for CountingTransient {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for CountingTransient {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            _req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Err(
                    SendError::new(PluginError::Transient("503".into())).with_usage(Usage::new(
                        Some(100),
                        None,
                        None,
                    )),
                )
            })
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let host = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(CountingTransient {
                manifest: Manifest::new("transient-only", API_VERSION, []),
                calls: Arc::clone(&calls),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Guard(Box::new(TokenGuard(Manifest::new(
                "budget",
                API_VERSION,
                [],
            )))),
        ),
    ])
    .unwrap()
    .with_token_limit(Some(100))
    .with_retry_limits(review_core::RetryLimits::new(
        2,
        6,
        Duration::from_millis(1),
        Duration::from_millis(2),
        Duration::from_secs(60),
    ));

    let err = host
        .review(
            "transient-only",
            &Request::new("review"),
            Path::new("unused"),
        )
        .unwrap_err();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "provider saw more than one request after token budget was exhausted"
    );
    assert!(
        matches!(&err, RunError::BudgetSpent(msg) if msg.contains("token budget") && msg.contains("100")),
        "{err}"
    );
}

#[test]
fn quota_code_matching_is_scoped_to_the_active_catalog_row() {
    use plugin_api::{CatalogRow, FailureDetail, WireFormat};
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct QueueProvider {
        manifest: Manifest,
        calls: Arc<AtomicUsize>,
        queue: Mutex<VecDeque<Result<Response, SendError>>>,
    }
    impl Plugin for QueueProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for QueueProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            _req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = self.queue.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { next })
        }
    }

    let make_err = || {
        Err(
            SendError::new(PluginError::Transient("limit".into())).with_detail(
                FailureDetail::new()
                    .with_status(429)
                    .with_provider_code("FreeUsageLimitError")
                    .with_should_retry(true),
            ),
        )
    };

    // 1. WITH catalog declaration: prevents resend even when x-should-retry: true.
    let calls_declared = Arc::new(AtomicUsize::new(0));
    let host_declared = Host::load(vec![Registered::new(
        Form::BuiltIn,
        PluginSlot::Provider(Box::new(QueueProvider {
            manifest: Manifest::new("q", API_VERSION, []),
            calls: Arc::clone(&calls_declared),
            queue: Mutex::new(VecDeque::from([
                make_err(),
                Ok(Response::new(answer_with(r#"{"merge_risk":1}"#))),
            ])),
        })),
    )])
    .unwrap()
    .with_retry_limits(review_core::RetryLimits::new(
        2,
        6,
        Duration::from_millis(1),
        Duration::from_millis(2),
        Duration::from_secs(60),
    ));
    let declared_row = CatalogRow::new("custom/declared", WireFormat::OpenAiChat, "https://c.test")
        .with_quota_codes(["FreeUsageLimitError"]);
    let err = host_declared
        .review_chain(
            &[declared_row],
            Some("q"),
            &Request::new("review"),
            Path::new("unused"),
        )
        .unwrap_err();
    assert!(matches!(err, RunError::AllModelsFailed { .. }), "{err}");
    assert_eq!(
        calls_declared.load(Ordering::SeqCst),
        1,
        "declared quota code must prevent resend even with x-should-retry: true"
    );

    // 2. WITHOUT catalog declaration: treated as transient and retried to success.
    let calls_undeclared = Arc::new(AtomicUsize::new(0));
    let host_undeclared = Host::load(vec![Registered::new(
        Form::BuiltIn,
        PluginSlot::Provider(Box::new(QueueProvider {
            manifest: Manifest::new("q", API_VERSION, []),
            calls: Arc::clone(&calls_undeclared),
            queue: Mutex::new(VecDeque::from([
                make_err(),
                Ok(Response::new(answer_with(r#"{"merge_risk":1}"#))),
            ])),
        })),
    )])
    .unwrap()
    .with_retry_limits(review_core::RetryLimits::new(
        2,
        6,
        Duration::from_millis(1),
        Duration::from_millis(2),
        Duration::from_secs(60),
    ));
    let undeclared_row = CatalogRow::new(
        "custom/undeclared",
        WireFormat::OpenAiChat,
        "https://c.test",
    );
    let res = host_undeclared
        .review_chain(
            &[undeclared_row],
            Some("q"),
            &Request::new("review"),
            Path::new("unused"),
        )
        .unwrap();
    assert_eq!(res.merge_risk, 1);
    assert_eq!(
        calls_undeclared.load(Ordering::SeqCst),
        2,
        "undeclared code must be treated as transient and retried"
    );
}

#[test]
fn a_chain_review_packs_the_prompt_once_for_every_model() {
    use plugin_api::{CatalogRow, FailureDetail, WireFormat};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RecordingProvider {
        manifest: Manifest,
        prompts: Arc<Mutex<Vec<String>>>,
        queue: Mutex<VecDeque<Result<Response, SendError>>>,
    }
    impl Plugin for RecordingProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for RecordingProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.prompts.lock().unwrap().push(req.prompt.clone());
            let next = self.queue.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { next })
        }
    }

    struct CountingPack {
        manifest: Manifest,
        calls: Arc<AtomicUsize>,
    }
    impl Plugin for CountingPack {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl ContextPack for CountingPack {
        fn collect<'a>(
            &'a self,
            _ctx: &'a ContextPackCtx,
        ) -> BoxFuture<'a, Result<String, PluginError>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("pr_title: chain context".to_string()) })
        }
    }

    // The first model refuses with a quota code that its catalog row declares, so the chain
    // moves to the second model without a resend.
    let quota = SendError::new(PluginError::Transient("limit".into())).with_detail(
        FailureDetail::new()
            .with_status(429)
            .with_provider_code("FreeUsageLimitError"),
    );
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let pack_calls = Arc::new(AtomicUsize::new(0));
    let host = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(RecordingProvider {
                manifest: Manifest::new("rec", API_VERSION, []),
                prompts: Arc::clone(&prompts),
                queue: Mutex::new(VecDeque::from([
                    Err(quota),
                    Ok(Response::new(answer_with(r#"{"merge_risk":1}"#))),
                ])),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::ContextPack(Box::new(CountingPack {
                manifest: Manifest::new("pr-context", API_VERSION, []),
                calls: Arc::clone(&pack_calls),
            })),
        ),
    ])
    .unwrap();
    let chain = [
        CatalogRow::new("custom/first", WireFormat::OpenAiChat, "https://a.test")
            .with_quota_codes(["FreeUsageLimitError"]),
        CatalogRow::new("custom/second", WireFormat::OpenAiChat, "https://b.test"),
    ];
    let result = host
        .review_chain(
            &chain,
            Some("rec"),
            &Request::new("Review this PR."),
            Path::new("unused"),
        )
        .unwrap();
    assert_eq!(result.merge_risk, 1);
    assert_eq!(pack_calls.load(Ordering::SeqCst), 1);
    let expected = "Review this PR.\n\npr_title: chain context";
    assert_eq!(prompts.lock().unwrap().as_slice(), &[expected, expected]);
}

/// A provider that counts its requests and accepts the first one.
struct CountingProvider {
    manifest: Manifest,
    sent: Arc<std::sync::atomic::AtomicUsize>,
}

impl Plugin for CountingProvider {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for CountingProvider {
    fn send<'a>(
        &'a self,
        _ctx: &'a ProviderCtx,
        _req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Ok(Response::new(answer_with(r#"{"merge_risk":1}"#))) })
    }
}

/// A context pack that blocks for `delay` before it returns, so it finishes on its first poll.
struct SlowPack {
    manifest: Manifest,
    delay: Duration,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl Plugin for SlowPack {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl ContextPack for SlowPack {
    fn collect<'a>(
        &'a self,
        _ctx: &'a ContextPackCtx,
    ) -> BoxFuture<'a, Result<String, PluginError>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(self.delay);
        Box::pin(async { Ok("pr_title: slow context".to_string()) })
    }
}

/// Runs one review on the single-model path, or on the chain path, against a host whose run
/// deadline the caller fixed. Returns the result, the requests sent and the pack calls.
fn review_with_deadline(
    chain: bool,
    deadline: std::time::Instant,
    pack_delay: Duration,
) -> (Result<(), RunError>, usize, usize) {
    use plugin_api::{CatalogRow, WireFormat};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sent = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let host = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(CountingProvider {
                manifest: Manifest::new("counting", API_VERSION, []),
                sent: Arc::clone(&sent),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::ContextPack(Box::new(SlowPack {
                manifest: Manifest::new("pr-context", API_VERSION, []),
                delay: pack_delay,
                calls: Arc::clone(&calls),
            })),
        ),
    ])
    .unwrap()
    .with_run_time(SHORT_RUN)
    .with_run_deadline(deadline);
    let request = Request::new("Review this PR.");
    let result = if chain {
        let rows = [CatalogRow::new(
            "custom/model",
            WireFormat::OpenAiChat,
            "https://a.test",
        )];
        host.review_chain(&rows, Some("counting"), &request, Path::new("unused"))
    } else {
        host.review("counting", &request, Path::new("unused"))
    };
    (
        result.map(|_| ()),
        sent.load(Ordering::SeqCst),
        calls.load(Ordering::SeqCst),
    )
}

#[test]
fn setup_that_spends_the_run_time_stops_the_review_before_its_context_or_request() {
    for chain in [false, true] {
        // The caller's setup used the whole budget: the deadline has passed.
        let past = std::time::Instant::now() - Duration::from_millis(1);
        let (result, sent, calls) = review_with_deadline(chain, past, Duration::ZERO);
        expect_budget_spent(result, "before collecting context");
        assert_eq!((sent, calls), (0, 0), "chain: {chain}");

        // Setup left a little time, and a context pack used the rest.
        let soon = std::time::Instant::now() + SHORT_RUN;
        let (result, sent, calls) =
            review_with_deadline(chain, soon, SHORT_RUN + Duration::from_millis(100));
        let expected = if chain {
            "before starting model `custom/model`"
        } else {
            "before sending the first request"
        };
        expect_budget_spent(result, expected);
        assert_eq!((sent, calls), (0, 1), "chain: {chain}");

        // A deadline that the setup left room for lets the review finish.
        let later = std::time::Instant::now() + SHORT_RUN;
        let (result, sent, calls) = review_with_deadline(chain, later, Duration::ZERO);
        result.unwrap();
        assert_eq!((sent, calls), (1, 1), "chain: {chain}");
    }
}

#[test]
fn an_unknown_single_provider_fails_before_context_packs_run() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sent = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let host = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(CountingProvider {
                manifest: Manifest::new("counting", API_VERSION, []),
                sent: Arc::clone(&sent),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::ContextPack(Box::new(SlowPack {
                manifest: Manifest::new("pr-context", API_VERSION, []),
                delay: Duration::ZERO,
                calls: Arc::clone(&calls),
            })),
        ),
    ])
    .unwrap();

    let err = host
        .review(
            "no-such-provider",
            &Request::new("Review this PR."),
            Path::new("unused"),
        )
        .unwrap_err();
    assert!(matches!(err, RunError::UnknownProvider(_)), "{err:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(sent.load(Ordering::SeqCst), 0);
}

/// Runs `review` on its own thread, so a wait that ignores the run deadline fails the test in
/// bounded time instead of hanging it. Returns the result and how long the review took.
fn within_limit<T: Send + 'static>(
    review: impl FnOnce() -> T + Send + 'static,
) -> (T, std::time::Duration) {
    let (tx, rx) = std::sync::mpsc::channel();
    let start = std::time::Instant::now();
    std::thread::spawn(move || {
        let _ = tx.send(review());
    });
    let out = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the review waited past its run-time deadline");
    (out, start.elapsed())
}

/// The run deadline in the pending-plugin tests: long enough that the plugin starts before it.
const SHORT_RUN: std::time::Duration = std::time::Duration::from_millis(200);

fn expect_budget_spent(result: Result<(), RunError>, expected: &str) {
    match result {
        Err(RunError::BudgetSpent(message)) => {
            assert!(message.contains(expected), "`{message}` lacks `{expected}`")
        }
        other => panic!("expected BudgetSpent, got {other:?}"),
    }
}

/// A tool whose call never finishes.
struct PendingTool {
    manifest: Manifest,
    entered: Arc<std::sync::atomic::AtomicUsize>,
}

impl Plugin for PendingTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for PendingTool {
    fn call<'a>(
        &'a self,
        _ctx: &'a ToolCtx,
        _call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
        self.entered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(std::future::pending())
    }
}

#[test]
fn a_pending_tool_stops_the_run_at_its_deadline() {
    let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let (tool_entered, sent, seen_events) = (
        Arc::clone(&entered),
        Arc::clone(&seen_outcomes),
        Arc::clone(&events),
    );
    let (result, elapsed) = within_limit(move || {
        let provider = TurnProvider {
            manifest: Manifest::new("turn-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([
                Response::new("").with_tool_calls(vec![
                    ToolCall::new("c1", "pending", "{}"),
                    ToolCall::new("c2", "pending", "{}"),
                ]),
                Response::new(answer_with(r#"{"merge_risk":1}"#)),
            ])),
            seen_outcomes: sent,
        };
        let registry = vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Tool(Box::new(PendingTool {
                    manifest: Manifest::new("pending", API_VERSION, []),
                    entered: tool_entered,
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Observer(Box::new(EventCollector {
                    manifest: Manifest::new("collector", API_VERSION, []),
                    events: seen_events,
                })),
            ),
        ];
        Host::load(registry)
            .unwrap()
            .with_run_time(SHORT_RUN)
            .review("turn-provider", &Request::default(), Path::new("unused"))
            .map(|_| ())
    });

    expect_budget_spent(result, "while running tool `pending`");
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
    // The first call started and timed out; the second call never started.
    assert_eq!(entered.load(std::sync::atomic::Ordering::SeqCst), 1);
    // No provider request follows the expired tool call.
    assert_eq!(seen_outcomes.lock().unwrap().len(), 1);
    let results: Vec<(String, ToolStatus, Option<String>)> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolResult {
                call,
                status,
                result,
                ..
            } => Some((call.clone(), *status, result.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].0, "c1");
    assert_eq!(results[0].1, ToolStatus::Error);
    let text = results[0].2.as_deref().unwrap_or_default();
    assert!(text.contains("run-time budget exceeded"), "{text}");
}

/// A sink whose write never finishes.
struct PendingSink {
    manifest: Manifest,
    entered: Arc<std::sync::atomic::AtomicUsize>,
}

impl Plugin for PendingSink {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Sink for PendingSink {
    fn write<'a>(
        &'a self,
        _ctx: &'a SinkCtx,
        _review: &'a Review,
    ) -> BoxFuture<'a, Result<(), PluginError>> {
        self.entered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(std::future::pending())
    }
}

#[test]
fn a_pending_sink_stops_the_run_at_its_deadline_before_the_next_sink() {
    let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sink_entered = Arc::clone(&entered);
    let recorder: &'static Fixture =
        Box::leak(Box::new(Fixture::new("recording-sink", API_VERSION, &[])));
    let (result, elapsed) = within_limit(move || {
        let registry = vec![
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Provider(Box::new(Fixture::answering(&answer_with(
                    r#"{"merge_risk":1}"#,
                )))),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(PendingSink {
                    manifest: Manifest::new("pending-sink", API_VERSION, []),
                    entered: sink_entered,
                })),
            ),
            Registered::new(Form::BuiltIn, PluginSlot::Sink(Box::new(recorder))),
        ];
        Host::load(registry)
            .unwrap()
            .with_run_time(SHORT_RUN)
            .review("fixture-provider", &Request::default(), Path::new("unused"))
            .map(|_| ())
    });

    expect_budget_spent(result, "while writing review to sink `pending-sink`");
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(entered.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(recorder.sink_calls.lock().unwrap().is_empty());
}

/// A filter that blocks its caller for `delay` before it returns a ready future.
struct SlowFilter {
    manifest: Manifest,
    delay: std::time::Duration,
}

impl Plugin for SlowFilter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl FindingFilter for SlowFilter {
    fn filter<'a>(
        &'a self,
        _ctx: &'a FilterCtx,
        answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>> {
        std::thread::sleep(self.delay);
        Box::pin(async move { Ok(answer) })
    }
}

#[test]
fn no_filter_starts_after_the_run_deadline() {
    static SECOND_CALLS: Mutex<usize> = Mutex::new(0);
    let (host, sink) = host_with_filters(
        &answer_with(r#"{"merge_risk":1}"#),
        vec![
            Registered::new(
                Form::BuiltIn,
                PluginSlot::FindingFilter(Box::new(SlowFilter {
                    manifest: Manifest::new("slow", API_VERSION, []),
                    delay: SHORT_RUN * 2,
                })),
            ),
            filter("second", None, &SECOND_CALLS),
        ],
    );
    let result = host
        .with_run_time(SHORT_RUN)
        .review("fixture-provider", &Request::default(), Path::new("unused"))
        .map(|_| ());

    expect_budget_spent(result, "before running filter `second`");
    assert_eq!(*SECOND_CALLS.lock().unwrap(), 0);
    assert!(sink.sink_calls.lock().unwrap().is_empty());
}

/// An observer that blocks for `delay` on the first event named `on` while `armed`, and records
/// every event.
struct SlowObserver {
    manifest: Manifest,
    on: &'static str,
    delay: Duration,
    armed: std::sync::atomic::AtomicBool,
    events: Arc<Mutex<Vec<RunEvent>>>,
}

impl Plugin for SlowObserver {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Observer for SlowObserver {
    fn level(&self) -> Level {
        Level::Full
    }

    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
        use std::sync::atomic::Ordering;
        if event.name() == self.on && self.armed.swap(false, Ordering::SeqCst) {
            std::thread::sleep(self.delay);
        }
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

/// A host with the counting provider, an observer that blocks once for longer than
/// [`SHORT_RUN`] on the first event named `on`, and a run time of [`SHORT_RUN`]. Returns the
/// host, the requests sent and the events.
fn host_with_slow_observer(
    on: &'static str,
    extra: Vec<Registered>,
) -> (
    Host,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<Mutex<Vec<RunEvent>>>,
) {
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut registry = vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(CountingProvider {
                manifest: Manifest::new("counting", API_VERSION, []),
                sent: Arc::clone(&sent),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Observer(Box::new(SlowObserver {
                manifest: Manifest::new("slow-observer", API_VERSION, []),
                on,
                delay: SHORT_RUN + Duration::from_millis(100),
                armed: std::sync::atomic::AtomicBool::new(true),
                events: Arc::clone(&events),
            })),
        ),
    ];
    registry.extend(extra);
    let host = Host::load(registry).unwrap().with_run_time(SHORT_RUN);
    (host, sent, events)
}

/// One review on the single-model path, or on the chain path through the counting provider.
fn review_on(host: &Host, chain: bool) -> Result<(), RunError> {
    use plugin_api::{CatalogRow, WireFormat};
    let request = Request::new("Review this PR.");
    let result = if chain {
        let rows = [CatalogRow::new(
            "custom/model",
            WireFormat::OpenAiChat,
            "https://a.test",
        )];
        host.review_chain(&rows, Some("counting"), &request, Path::new("unused"))
    } else {
        host.review("counting", &request, Path::new("unused"))
    };
    result.map(|_| ())
}

fn count(events: &Mutex<Vec<RunEvent>>, name: &str) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| event.name() == name)
        .count()
}

fn run_finished_status(events: &Mutex<Vec<RunEvent>>) -> Option<RunStatus> {
    events
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|event| match &event.event {
            Event::RunFinished { status, .. } => Some(*status),
            _ => None,
        })
}

#[test]
fn a_slow_startup_observer_spends_the_budget_and_the_next_review_gets_a_fresh_one() {
    use std::sync::atomic::Ordering;
    for chain in [false, true] {
        let (host, sent, events) = host_with_slow_observer("run_started", Vec::new());
        expect_budget_spent(review_on(&host, chain), "before collecting context");
        assert_eq!(sent.load(Ordering::SeqCst), 0, "chain: {chain}");
        assert_eq!(
            run_finished_status(&events),
            Some(RunStatus::BudgetSpent),
            "chain: {chain}"
        );

        // The observer blocks only once, so the second review on the same host runs in time.
        review_on(&host, chain).unwrap();
        assert_eq!(sent.load(Ordering::SeqCst), 1, "chain: {chain}");
    }
}

#[test]
fn a_caller_deadline_never_gives_a_review_more_than_its_run_time() {
    use std::sync::atomic::Ordering;
    for chain in [false, true] {
        let (host, sent, _) = host_with_slow_observer("run_started", Vec::new());
        let host = host.with_run_deadline(std::time::Instant::now() + Duration::from_secs(60));
        expect_budget_spent(review_on(&host, chain), "before collecting context");
        assert_eq!(sent.load(Ordering::SeqCst), 0, "chain: {chain}");
    }
}

#[test]
fn an_observer_that_spends_the_budget_on_request_sent_stops_before_the_provider() {
    use std::sync::atomic::Ordering;
    for chain in [false, true] {
        let (host, sent, events) = host_with_slow_observer("request_sent", Vec::new());
        expect_budget_spent(review_on(&host, chain), "before sending request");
        assert_eq!(sent.load(Ordering::SeqCst), 0, "chain: {chain}");
        assert_eq!(count(&events, "request_sent"), 1, "chain: {chain}");
        assert_eq!(count(&events, "response_received"), 1, "chain: {chain}");
        assert_eq!(
            run_finished_status(&events),
            Some(RunStatus::BudgetSpent),
            "chain: {chain}"
        );
    }
}

/// A sink that blocks its caller for `delay` and then returns a ready future, so it finishes on
/// its first poll.
struct SlowSink {
    manifest: Manifest,
    delay: Duration,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl Plugin for SlowSink {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Sink for SlowSink {
    fn write<'a>(
        &'a self,
        _ctx: &'a SinkCtx,
        _review: &'a Review,
    ) -> BoxFuture<'a, Result<(), PluginError>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(self.delay);
        Box::pin(async { Ok(()) })
    }
}

#[test]
fn a_last_sink_that_returns_after_the_deadline_fails_the_run() {
    use std::sync::atomic::Ordering;
    for chain in [false, true] {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = Registered::new(
            Form::BuiltIn,
            PluginSlot::Sink(Box::new(SlowSink {
                manifest: Manifest::new("slow-sink", API_VERSION, []),
                delay: SHORT_RUN + Duration::from_millis(100),
                calls: Arc::clone(&calls),
            })),
        );
        // The observer waits on an event that never comes, so only the sink is slow.
        let (host, sent, events) = host_with_slow_observer("never", vec![sink]);
        expect_budget_spent(
            review_on(&host, chain),
            "while writing review to sink `slow-sink`",
        );
        assert_eq!(
            (sent.load(Ordering::SeqCst), calls.load(Ordering::SeqCst)),
            (1, 1),
            "chain: {chain}"
        );
        assert_eq!(
            run_finished_status(&events),
            Some(RunStatus::BudgetSpent),
            "chain: {chain}"
        );
    }
}

#[test]
fn a_sink_sees_the_run_deadline() {
    struct DeadlineSink(Manifest, Arc<Mutex<Vec<bool>>>);
    impl Plugin for DeadlineSink {
        fn manifest(&self) -> &Manifest {
            &self.0
        }
    }
    impl Sink for DeadlineSink {
        fn write<'a>(
            &'a self,
            ctx: &'a SinkCtx,
            _review: &'a Review,
        ) -> BoxFuture<'a, Result<(), PluginError>> {
            self.1.lock().unwrap().push(ctx.expired());
            std::thread::sleep(SHORT_RUN + Duration::from_millis(100));
            self.1.lock().unwrap().push(ctx.expired());
            Box::pin(async { Ok(()) })
        }
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Registered::new(
        Form::BuiltIn,
        PluginSlot::Sink(Box::new(DeadlineSink(
            Manifest::new("deadline-sink", API_VERSION, []),
            Arc::clone(&seen),
        ))),
    );
    let (host, _, _) = host_with_slow_observer("never", vec![sink]);
    expect_budget_spent(review_on(&host, false), "deadline-sink");
    assert_eq!(*seen.lock().unwrap(), [false, true]);
}

#[test]
fn a_slow_finding_observer_with_no_sinks_fails_the_run_on_expiry() {
    use plugin_api::{CatalogRow, WireFormat};
    let answer = answer_with(
        r#"{"merge_risk":1,"findings":[{"id":"F1","file":"a.rs","severity":"low","title":"T1","summary":"S1."},{"id":"F2","file":"b.rs","severity":"low","title":"T2","summary":"S2."}]}"#,
    );
    for chain in [false, true] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let host = Host::load(vec![
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Provider(Box::new(Fixture::answering(&answer))),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Observer(Box::new(SlowObserver {
                    manifest: Manifest::new("slow-finding", API_VERSION, []),
                    on: "finding_produced",
                    delay: SHORT_RUN + Duration::from_millis(100),
                    armed: std::sync::atomic::AtomicBool::new(true),
                    events: Arc::clone(&events),
                })),
            ),
        ])
        .unwrap()
        .with_run_time(SHORT_RUN);

        let request = Request::new("Review this PR.");
        let result = if chain {
            let rows = [CatalogRow::new(
                "custom/model",
                WireFormat::OpenAiChat,
                "https://a.test",
            )];
            host.review_chain(
                &rows,
                Some("fixture-provider"),
                &request,
                Path::new("unused"),
            )
        } else {
            host.review("fixture-provider", &request, Path::new("unused"))
        };

        expect_budget_spent(result.map(|_| ()), "while reporting findings");
        assert_eq!(
            count(&events, "finding_produced"),
            1,
            "second finding was delivered after expiry (chain: {chain})"
        );
        assert_eq!(
            run_finished_status(&events),
            Some(RunStatus::BudgetSpent),
            "chain: {chain}"
        );
    }
}

#[test]
fn profile_slot_enforces_api_version_and_tool_allowlist() {
    use plugin_api::{Door, Profile, ReviewPass, RouteInput};

    struct StubProfile {
        manifest: Manifest,
    }

    impl Plugin for StubProfile {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Profile for StubProfile {
        fn pass(&self, route: &RouteInput) -> Result<ReviewPass, PluginError> {
            Ok(ReviewPass::new(
                &route.primary_workflow,
                "sys",
                "prompt",
                &route.model_tier,
                route.door,
            )
            .with_tool_allowlist(vec!["allowed-tool".to_string()]))
        }
    }

    // 1. Mismatched `api` on a Profile plugin fails Host::load naming the plugin and both numbers.
    let err = Host::load(vec![Registered::new(
        Form::BuiltIn,
        PluginSlot::Profile(Box::new(StubProfile {
            manifest: Manifest::new("bad-profile", API_VERSION + 3, []),
        })),
    )])
    .err()
    .expect("mismatched profile API must fail");
    assert_eq!(
        err,
        LoadError::ApiMismatch {
            plugin: "bad-profile".into(),
            declared: API_VERSION + 3,
            supported: API_VERSION,
        }
    );

    // 2. Profile pass tool allowlist allows listed tools and refuses unlisted tools without calling them.
    let allowed_bound = Arc::new(Mutex::new(None));
    let denied_bound = Arc::new(Mutex::new(None));
    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![
                ToolCall::new("c1", "allowed-tool", "{}"),
                ToolCall::new("c2", "denied-tool", "{}"),
            ]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::clone(&seen_outcomes),
    };
    let host = Host::load(vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Profile(Box::new(StubProfile {
                manifest: Manifest::new("stub-profile", API_VERSION, []),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(EchoTool {
                manifest: Manifest::new("allowed-tool", API_VERSION, []),
                payload: "ok-from-allowed".into(),
                ask_max_bytes: None,
                cuts: Vec::new(),
                fail_with_plugin_error: false,
                seen_bound: Arc::clone(&allowed_bound),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(EchoTool {
                manifest: Manifest::new("denied-tool", API_VERSION, []),
                payload: "should-never-run".into(),
                ask_max_bytes: None,
                cuts: Vec::new(),
                fail_with_plugin_error: false,
                seen_bound: Arc::clone(&denied_bound),
            })),
        ),
    ])
    .unwrap();

    let pass = host
        .profile_pass(
            "stub-profile",
            &RouteInput::new("default", Door::TwoWayDoor, "default"),
        )
        .unwrap();
    let host = host.with_tool_allowlist(pass.tool_allowlist.clone());
    host.review("turn-provider", &pass.to_request(), Path::new("unused"))
        .unwrap();

    assert!(allowed_bound.lock().unwrap().is_some());
    assert!(
        denied_bound.lock().unwrap().is_none(),
        "denied tool must never be invoked"
    );
    let outcomes = &seen_outcomes.lock().unwrap()[1];
    assert_eq!(outcomes[0].status, ToolStatus::Ok);
    assert_eq!(outcomes[0].output, "ok-from-allowed");
    assert_eq!(outcomes[1].status, ToolStatus::Refused);
    assert!(outcomes[1].output.contains("denied-tool"));
}

#[test]
fn subagent_policy_matches_across_single_and_chain_dispatch() {
    use plugin_api::{
        CatalogRow, Door, Guard, PassBudget, PlannedCall, ReviewPass, RunCounters, Usage, Verdict,
        WireFormat,
    };

    struct SubagentCaptureProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<Response>>,
        seen_requests: Arc<Mutex<Vec<Request>>>,
    }

    impl Plugin for SubagentCaptureProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Provider for SubagentCaptureProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            request: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.seen_requests.lock().unwrap().push(request.clone());
            let resp = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted response");
            Box::pin(async move { Ok(resp) })
        }
    }

    struct SubagentTokenGuard(Manifest);

    impl Plugin for SubagentTokenGuard {
        fn manifest(&self) -> &Manifest {
            &self.0
        }
    }

    impl Guard for SubagentTokenGuard {
        fn gate(&self, _call: &PlannedCall, counters: &RunCounters) -> Verdict {
            if let Some(limit) = counters.token_limit
                && let Some(used) = counters.total_tokens()
                && used >= limit
            {
                return Verdict::refuse("token limit reached");
            }
            Verdict::allow()
        }
    }

    let primary_body = concat!(
        "PRIVATE_PRIMARY_REASONING_SENTINEL\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":3,"max_severity":"medium","verdict":"COMMENT","findings":[{"id":"F-1","file":"a.md","line":1,"severity":"medium","title":"FINDER_TITLE_SENTINEL","summary":"FINDER_SUMMARY_SENTINEL","evidence":["VERBATIM_DOC_QUOTE"]}]}"#,
        "\n```\n",
    );
    let sub_body = concat!(
        "Refuted cleanly.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":1,"max_severity":"none","verdict":"CLEAN","findings":[]}"#,
        "\n```\n",
    );

    let chain_rows = [CatalogRow::new(
        "custom/subtest",
        WireFormat::OpenAiChat,
        "https://sub.test",
    )];

    for use_chain in [false, true] {
        // 1. Privacy + tool allowlist/denylist parity across single and chain dispatch.
        let allowed_hit = Arc::new(Mutex::new(None));
        let denied_hit = Arc::new(Mutex::new(None));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider = SubagentCaptureProvider {
            manifest: Manifest::new("sub-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([
                Response::new(primary_body).with_usage(Usage::new(Some(10), Some(5), None)),
                Response::new("").with_tool_calls(vec![
                    ToolCall::new("t1", "allowed-tool", "{}"),
                    ToolCall::new("t2", "denied-tool", "{}"),
                ]),
                Response::new(sub_body).with_usage(Usage::new(Some(4), Some(2), None)),
            ])),
            seen_requests: Arc::clone(&seen),
        };
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Tool(Box::new(EchoTool {
                    manifest: Manifest::new("allowed-tool", API_VERSION, []),
                    payload: "allowed-ok".into(),
                    ask_max_bytes: None,
                    cuts: Vec::new(),
                    fail_with_plugin_error: false,
                    seen_bound: Arc::clone(&allowed_hit),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Tool(Box::new(EchoTool {
                    manifest: Manifest::new("denied-tool", API_VERSION, []),
                    payload: "denied-nope".into(),
                    ask_max_bytes: None,
                    cuts: Vec::new(),
                    fail_with_plugin_error: false,
                    seen_bound: Arc::clone(&denied_hit),
                })),
            ),
        ])
        .unwrap();

        let sub = ReviewPass::new("docs", "sys", "Verify claims.", "default", Door::TwoWayDoor)
            .with_reviewer("docs-refuter")
            .with_subagent_strategy(refute_markdown_candidates())
            .with_tool_allowlist(vec!["allowed-tool".into(), "denied-tool".into()])
            .with_tool_denylist(vec!["denied-tool".into()]);
        let primary_req = Request::new("Primary review.");
        let result = if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("sub-provider"),
                &primary_req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap()
        } else {
            host.review_with_subagents("sub-provider", &primary_req, &[sub], Path::new("unused"))
                .unwrap()
        };
        assert_eq!(result.verdict.as_deref(), Some("CLEAN"));
        assert!(result.findings.as_deref().is_some_and(|f| f.is_empty()));
        assert!(
            allowed_hit.lock().unwrap().is_some(),
            "use_chain={use_chain}"
        );
        assert!(
            denied_hit.lock().unwrap().is_none(),
            "use_chain={use_chain}: denied tool must not execute"
        );
        let captured = seen.lock().unwrap();
        let sub_req = &captured[1];
        assert!(
            sub_req.prompt.contains("\"id\":\"F-1\"")
                && sub_req.prompt.contains("\"file\":\"a.md\"")
                && sub_req.prompt.contains("\"line\":1")
                && sub_req.prompt.contains("VERBATIM_DOC_QUOTE"),
            "use_chain={use_chain}: prior candidate location or quote missing:\n{}",
            sub_req.prompt
        );
        assert!(
            !sub_req.prompt.contains("FINDER_TITLE_SENTINEL")
                && !sub_req.prompt.contains("FINDER_SUMMARY_SENTINEL"),
            "use_chain={use_chain}: finder rationale leaked to docs-refuter:\n{}",
            sub_req.prompt
        );
        assert!(
            !sub_req
                .prompt
                .contains("PRIVATE_PRIMARY_REASONING_SENTINEL")
                && sub_req
                    .system_prompt
                    .as_deref()
                    .is_none_or(|s| !s.contains("PRIVATE_PRIMARY_REASONING_SENTINEL")),
            "use_chain={use_chain}: primary prose leaked to subagent"
        );
        let sub_outcomes = &captured[2].tool_results;
        assert_eq!(sub_outcomes[0].status, ToolStatus::Ok);
        assert_eq!(sub_outcomes[1].status, ToolStatus::Refused);

        // 2. Tightened subagent token_limit parity across single and chain dispatch.
        let seen_budget = Arc::new(Mutex::new(Vec::new()));
        let provider_budget = SubagentCaptureProvider {
            manifest: Manifest::new("sub-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([
                Response::new(primary_body).with_usage(Usage::new(Some(10), Some(5), None)),
                Response::new(sub_body).with_usage(Usage::new(Some(4), Some(2), None)),
            ])),
            seen_requests: Arc::clone(&seen_budget),
        };
        let host_budget = Host::load(vec![
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Provider(Box::new(provider_budget)),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Guard(Box::new(SubagentTokenGuard(Manifest::new(
                    "budget",
                    API_VERSION,
                    [],
                )))),
            ),
        ])
        .unwrap()
        .with_token_limit(Some(100));
        // Primary spends 15 tokens; subagent tightens token_limit to 10 -> must refuse before request 2.
        let mut sub_budget =
            ReviewPass::new("docs", "sys", "Verify claims.", "default", Door::TwoWayDoor);
        sub_budget.budget = PassBudget::new().with_token_limit(10);
        let err = if use_chain {
            host_budget
                .review_chain_with_subagents(
                    &chain_rows,
                    Some("sub-provider"),
                    &primary_req,
                    &[sub_budget],
                    Path::new("unused"),
                )
                .unwrap_err()
        } else {
            host_budget
                .review_with_subagents(
                    "sub-provider",
                    &primary_req,
                    &[sub_budget],
                    Path::new("unused"),
                )
                .unwrap_err()
        };
        assert!(
            matches!(err, RunError::BudgetSpent(_)),
            "use_chain={use_chain}: expected budget error, got {err:?}"
        );
        assert_eq!(
            seen_budget.lock().unwrap().len(),
            1,
            "use_chain={use_chain}: subagent request must not dispatch when tightened budget is already spent"
        );
    }
}

#[test]
fn held_secrets_are_redacted_from_sinks_events_and_subagents() {
    use plugin_api::{CatalogRow, Door, ReviewPass, WireFormat};
    use review_kernel::{REDACTED, Secrets};
    use serde_json::json;

    struct RecordingSink {
        manifest: Manifest,
        reviews: Arc<Mutex<Vec<Review>>>,
    }
    impl Plugin for RecordingSink {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Sink for RecordingSink {
        fn write<'a>(
            &'a self,
            _ctx: &'a SinkCtx,
            review: &'a Review,
        ) -> BoxFuture<'a, Result<(), PluginError>> {
            self.reviews.lock().unwrap().push(review.clone());
            Box::pin(async { Ok(()) })
        }
    }

    struct RecordingObserver {
        manifest: Manifest,
        events: Arc<Mutex<Vec<RunEvent>>>,
    }
    impl Plugin for RecordingObserver {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Observer for RecordingObserver {
        fn level(&self) -> Level {
            Level::Full
        }
        fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    struct CaptureProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<String>>,
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }
    impl Plugin for CaptureProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for CaptureProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.seen_prompts.lock().unwrap().push(req.prompt.clone());
            let text = self.responses.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { Ok(Response::new(text)) })
        }
    }

    let provider_key = "provider-secret-key-89";
    let catalog_key = "catalog-origin-secret-89";
    let github_token = "ghp_github_secret_89";
    let runner_token = "actions_runner_secret_89";
    let all_secrets = [provider_key, catalog_key, github_token, runner_token];

    let secrets = Secrets::new([provider_key.to_string()])
        .with_origin_credential("https://api.example.test", catalog_key)
        .with_github_tokens([Some(github_token.to_string())])
        .with_values([runner_token.to_string()]);

    let block = json!({
        "merge_risk": 4,
        "max_severity": "high",
        "verdict": format!("BLOCK {provider_key}"),
        "blast_radius": {
            format!("key-{provider_key}"): format!("impact {catalog_key}"),
            "nested": [{ "runner": format!("uses {runner_token}") }]
        },
        "risk_breakdown": {
            format!("dim-{github_token}"): format!("score {runner_token}")
        },
        "findings": [{
            "id": format!("F-{provider_key}"),
            "file": format!("src/{github_token}.rs"),
            "line": 10,
            "severity": "high",
            "title": format!("Title quotes {catalog_key}"),
            "summary": format!("Summary quotes {runner_token} and {provider_key}"),
            "evidence": [format!("evidence {github_token}")]
        }],
        "resolved_findings": [{
            "id": format!("R-{catalog_key}"),
            format!("note-{runner_token}"): format!("fixed {provider_key}")
        }],
        "cleared": [format!("cleared {github_token}")],
        "not_checked": [format!("unchecked {runner_token}")]
    });
    let leaky_answer = format!(
        "## Summary\nProse leaks {provider_key}, {catalog_key}, {github_token}, {runner_token}.\n\n\
         ```opencode-review-result\n{block}\n```\n"
    );

    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    for use_chain in [false, true] {
        let sink_reviews = Arc::new(Mutex::new(Vec::new()));
        let observed_events = Arc::new(Mutex::new(Vec::new()));
        let seen_prompts = Arc::new(Mutex::new(Vec::new()));
        let provider = CaptureProvider {
            manifest: Manifest::new("leak-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([leaky_answer.clone(), leaky_answer.clone()])),
            seen_prompts: Arc::clone(&seen_prompts),
        };
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(RecordingSink {
                    manifest: Manifest::new("rec-sink", API_VERSION, []),
                    reviews: Arc::clone(&sink_reviews),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Observer(Box::new(RecordingObserver {
                    manifest: Manifest::new("rec-obs", API_VERSION, []),
                    events: Arc::clone(&observed_events),
                })),
            ),
        ])
        .unwrap()
        .with_secrets(secrets.clone());

        let req = Request::new("Review this PR.");
        let sub = ReviewPass::new("docs", "sys", "Verify claims.", "default", Door::TwoWayDoor);
        let returned = if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("leak-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap()
        } else {
            host.review_with_subagents("leak-provider", &req, &[sub], Path::new("unused"))
                .unwrap()
        };

        let reviews = sink_reviews.lock().unwrap();
        assert_eq!(reviews.len(), 1, "use_chain={use_chain}");
        let written = &reviews[0];
        let written_result_json = serde_json::to_string(&written.result).unwrap();
        let returned_json = serde_json::to_string(&returned).unwrap();

        let prompts = seen_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2, "use_chain={use_chain}");
        let subagent_prompt = &prompts[1];

        let events = observed_events.lock().unwrap();
        let finding_events: Vec<String> = events
            .iter()
            .filter(|e| matches!(e.event, Event::FindingProduced { .. }))
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        assert_eq!(finding_events.len(), 1, "use_chain={use_chain}");

        for secret in all_secrets {
            assert!(
                !written.markdown.contains(secret),
                "use_chain={use_chain}: sink markdown leaked {secret}: {}",
                written.markdown
            );
            assert!(
                !written_result_json.contains(secret),
                "use_chain={use_chain}: sink result leaked {secret}: {written_result_json}"
            );
            assert!(
                !returned_json.contains(secret),
                "use_chain={use_chain}: returned result leaked {secret}: {returned_json}"
            );
            assert!(
                !subagent_prompt.contains(secret),
                "use_chain={use_chain}: subagent prompt leaked {secret}: {subagent_prompt}"
            );
            assert!(
                !finding_events[0].contains(secret),
                "use_chain={use_chain}: FindingProduced event leaked {secret}: {}",
                finding_events[0]
            );
        }
        assert!(written.markdown.contains(REDACTED));
        assert!(written_result_json.contains(REDACTED));
        assert!(subagent_prompt.contains(REDACTED));
    }
}

fn collect_json_strings<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(s) => out.push(s.as_str()),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                out.push(k.as_str());
                collect_json_strings(v, out);
            }
        }
        _ => {}
    }
}

#[test]
fn json_escaped_secrets_are_redacted_from_sinks_events_and_subagents() {
    use plugin_api::{CatalogRow, Door, ReviewPass, WireFormat};
    use review_kernel::Secrets;
    use serde_json::json;

    struct RecordingSink {
        manifest: Manifest,
        reviews: Arc<Mutex<Vec<Review>>>,
    }
    impl Plugin for RecordingSink {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Sink for RecordingSink {
        fn write<'a>(
            &'a self,
            _ctx: &'a SinkCtx,
            review: &'a Review,
        ) -> BoxFuture<'a, Result<(), PluginError>> {
            self.reviews.lock().unwrap().push(review.clone());
            Box::pin(async { Ok(()) })
        }
    }

    struct RecordingObserver {
        manifest: Manifest,
        events: Arc<Mutex<Vec<RunEvent>>>,
    }
    impl Plugin for RecordingObserver {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Observer for RecordingObserver {
        fn level(&self) -> Level {
            Level::Full
        }
        fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    struct CaptureProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<String>>,
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }
    impl Plugin for CaptureProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for CaptureProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.seen_prompts.lock().unwrap().push(req.prompt.clone());
            let text = self.responses.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { Ok(Response::new(text)) })
        }
    }

    let secret = "cat\"quoted\\path\n\u{0001}end89";
    let escaped = serde_json::to_string(secret).unwrap();
    let escaped = escaped
        .strip_prefix('"')
        .unwrap()
        .strip_suffix('"')
        .unwrap();
    let nested_json = format!(r#"{{"leaked":"{escaped}"}}"#);
    let combined = format!("raw={secret} esc={escaped} nested={nested_json}");

    let secrets = Secrets::new([secret.to_string()]);
    let block = json!({
        "merge_risk": 3,
        "max_severity": "high",
        "verdict": combined,
        "blast_radius": {
            "nested": [{ "payload": nested_json }]
        },
        "findings": [{
            "id": "F-1",
            "file": "src/lib.rs",
            "line": 12,
            "severity": "high",
            "title": combined,
            "summary": nested_json,
            "evidence": [combined]
        }]
    });
    let answer = format!(
        "## Summary\nProse has {secret} and {escaped} and {nested_json}.\n\n\
         ```opencode-review-result\n{block}\n```\n"
    );
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    for use_chain in [false, true] {
        let sink_reviews = Arc::new(Mutex::new(Vec::new()));
        let observed_events = Arc::new(Mutex::new(Vec::new()));
        let seen_prompts = Arc::new(Mutex::new(Vec::new()));
        let provider = CaptureProvider {
            manifest: Manifest::new("leak-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([answer.clone(), answer.clone()])),
            seen_prompts: Arc::clone(&seen_prompts),
        };
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(RecordingSink {
                    manifest: Manifest::new("rec-sink", API_VERSION, []),
                    reviews: Arc::clone(&sink_reviews),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Observer(Box::new(RecordingObserver {
                    manifest: Manifest::new("rec-obs", API_VERSION, []),
                    events: Arc::clone(&observed_events),
                })),
            ),
        ])
        .unwrap()
        .with_secrets(secrets.clone());

        let req = Request::new("Review this PR.");
        let sub = ReviewPass::new("docs", "sys", "Verify.", "default", Door::TwoWayDoor);
        if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("leak-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap();
        } else {
            host.review_with_subagents("leak-provider", &req, &[sub], Path::new("unused"))
                .unwrap();
        }

        let reviews = sink_reviews.lock().unwrap();
        assert_eq!(reviews.len(), 1);
        let written = &reviews[0];
        let written_result_val = serde_json::to_value(&written.result).unwrap();
        let mut decoded_result = Vec::new();
        collect_json_strings(&written_result_val, &mut decoded_result);

        let prompts = seen_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        let subagent_prompt = &prompts[1];

        let events = observed_events.lock().unwrap();
        let finding_event_vals: Vec<serde_json::Value> = events
            .iter()
            .filter(|e| matches!(e.event, Event::FindingProduced { .. }))
            .map(|e| serde_json::to_value(e).unwrap())
            .collect();
        assert_eq!(finding_event_vals.len(), 1);
        let mut decoded_events = Vec::new();
        collect_json_strings(&finding_event_vals[0], &mut decoded_events);

        for needle in [secret, escaped] {
            assert!(
                !written.markdown.contains(needle),
                "markdown leaked {needle}"
            );
            assert!(
                !subagent_prompt.contains(needle),
                "subagent prompt leaked {needle}"
            );
            for leaf in &decoded_result {
                assert!(
                    !leaf.contains(needle),
                    "decoded sink result leaked {needle}: {leaf}"
                );
            }
            for leaf in &decoded_events {
                assert!(
                    !leaf.contains(needle),
                    "decoded event leaked {needle}: {leaf}"
                );
            }
        }
    }
}

#[test]
fn redaction_contract_violations_fail_cleanly_before_sinks_events_and_subagents() {
    use plugin_api::{CatalogRow, Door, ReviewPass, WireFormat};
    use review_kernel::Secrets;
    use serde_json::json;

    struct RecordingSink {
        manifest: Manifest,
        reviews: Arc<Mutex<Vec<Review>>>,
    }
    impl Plugin for RecordingSink {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Sink for RecordingSink {
        fn write<'a>(
            &'a self,
            _ctx: &'a SinkCtx,
            review: &'a Review,
        ) -> BoxFuture<'a, Result<(), PluginError>> {
            self.reviews.lock().unwrap().push(review.clone());
            Box::pin(async { Ok(()) })
        }
    }

    struct RecordingObserver {
        manifest: Manifest,
        events: Arc<Mutex<Vec<RunEvent>>>,
    }
    impl Plugin for RecordingObserver {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Observer for RecordingObserver {
        fn level(&self) -> Level {
            Level::Full
        }
        fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    struct CaptureProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<String>>,
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }
    impl Plugin for CaptureProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for CaptureProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.seen_prompts.lock().unwrap().push(req.prompt.clone());
            let text = self.responses.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { Ok(Response::new(text)) })
        }
    }

    // Case A: two distinct finding IDs collide into F-[REDACTED] after redaction.
    let secret_a = "provider-secret-a-89";
    let secret_b = "github-secret-b-89";
    let collide_block = json!({
        "merge_risk": 3,
        "max_severity": "medium",
        "findings": [
            {
                "id": format!("F-{secret_a}"),
                "file": "src/a.rs",
                "line": 1,
                "severity": "medium",
                "title": "First",
                "summary": "First."
            },
            {
                "id": format!("F-{secret_b}"),
                "file": "src/b.rs",
                "line": 2,
                "severity": "medium",
                "title": "Second",
                "summary": "Second."
            }
        ]
    });
    let collide_answer =
        format!("## Summary\nColliding IDs.\n\n```opencode-review-result\n{collide_block}\n```\n");

    // Case B: a finding file collapses to "" when the held secret is "REDACTED".
    let empty_block = json!({
        "merge_risk": 3,
        "max_severity": "medium",
        "findings": [{
            "id": "F-1",
            "file": "src/REDACTED.rs",
            "line": 1,
            "severity": "medium",
            "title": "Empty path after fallback",
            "summary": "Path clears to empty."
        }]
    });
    let empty_answer =
        format!("## Summary\nEmpty path.\n\n```opencode-review-result\n{empty_block}\n```\n");

    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    let cases: Vec<(&str, Secrets, String, Vec<&str>)> = vec![
        (
            "duplicate-id",
            Secrets::new([secret_a.to_string(), secret_b.to_string()]),
            collide_answer,
            vec![secret_a, secret_b],
        ),
        (
            "empty-file",
            Secrets::new(["REDACTED".to_string()]),
            empty_answer,
            vec!["REDACTED"],
        ),
    ];

    for (label, secrets, answer, held) in cases {
        for use_chain in [false, true] {
            let sink_reviews = Arc::new(Mutex::new(Vec::new()));
            let observed_events = Arc::new(Mutex::new(Vec::new()));
            let seen_prompts = Arc::new(Mutex::new(Vec::new()));
            let provider = CaptureProvider {
                manifest: Manifest::new("contract-provider", API_VERSION, []),
                responses: Mutex::new(VecDeque::from([answer.clone()])),
                seen_prompts: Arc::clone(&seen_prompts),
            };
            let host = Host::load(vec![
                Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Sink(Box::new(RecordingSink {
                        manifest: Manifest::new("rec-sink", API_VERSION, []),
                        reviews: Arc::clone(&sink_reviews),
                    })),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Observer(Box::new(RecordingObserver {
                        manifest: Manifest::new("rec-obs", API_VERSION, []),
                        events: Arc::clone(&observed_events),
                    })),
                ),
            ])
            .unwrap()
            .with_secrets(secrets.clone());

            let req = Request::new("Review this PR.");
            let sub = ReviewPass::new("docs", "sys", "Verify.", "default", Door::TwoWayDoor);
            let outcome = if use_chain {
                host.review_chain_with_subagents(
                    &chain_rows,
                    Some("contract-provider"),
                    &req,
                    &[sub],
                    Path::new("unused"),
                )
            } else {
                host.review_with_subagents("contract-provider", &req, &[sub], Path::new("unused"))
            };

            let err = outcome.expect_err(&format!("{label} (chain={use_chain}) must fail"));
            assert!(
                matches!(err, RunError::Contract(_)),
                "{label} (chain={use_chain}) expected RunError::Contract, got {err:?}"
            );
            let err_text = err.to_string();
            for secret in &held {
                assert!(
                    !err_text.contains(secret),
                    "{label}: error message leaked {secret}: {err_text}"
                );
            }
            assert!(
                sink_reviews.lock().unwrap().is_empty(),
                "{label} (chain={use_chain}): sink must not receive invalid findings"
            );
            let finding_events = observed_events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e.event, Event::FindingProduced { .. }))
                .count();
            assert_eq!(
                finding_events, 0,
                "{label} (chain={use_chain}): FindingProduced must not fire"
            );
            assert_eq!(
                seen_prompts.lock().unwrap().len(),
                1,
                "{label} (chain={use_chain}): subagent pass must not run after contract failure"
            );
        }
    }
}

#[test]
fn redacted_object_key_collisions_preserve_all_values() {
    use review_kernel::Secrets;
    use serde_json::json;

    struct RecordingSink {
        manifest: Manifest,
        reviews: Arc<Mutex<Vec<Review>>>,
    }
    impl Plugin for RecordingSink {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Sink for RecordingSink {
        fn write<'a>(
            &'a self,
            _ctx: &'a SinkCtx,
            review: &'a Review,
        ) -> BoxFuture<'a, Result<(), PluginError>> {
            self.reviews.lock().unwrap().push(review.clone());
            Box::pin(async { Ok(()) })
        }
    }

    let secret_a = "aaa-collide-key-89";
    let secret_b = "zzz-collide-key-89";
    let secrets = Secrets::new([secret_a.to_string(), secret_b.to_string()]);
    let block = json!({
        "merge_risk": 2,
        "max_severity": "low",
        "blast_radius": {
            secret_a: "first",
            secret_b: "second",
            "[REDACTED]": "literal"
        },
        "findings": [{
            "id": "F-1",
            "file": "src/lib.rs",
            "line": 1,
            "severity": "low",
            "title": "Note",
            "summary": "Note."
        }]
    });
    let answer =
        format!("## Summary\nKey collisions.\n\n```opencode-review-result\n{block}\n```\n");

    let sink_reviews = Arc::new(Mutex::new(Vec::new()));
    let host = Host::load(vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(Fixture::answering(&answer))),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Sink(Box::new(RecordingSink {
                manifest: Manifest::new("rec-sink", API_VERSION, []),
                reviews: Arc::clone(&sink_reviews),
            })),
        ),
    ])
    .unwrap()
    .with_secrets(secrets);

    host.review(
        "fixture-provider",
        &Request::new("Review."),
        Path::new("unused"),
    )
    .unwrap();

    let reviews = sink_reviews.lock().unwrap();
    let br = reviews[0].result.blast_radius.as_ref().unwrap();
    assert_eq!(
        br.len(),
        3,
        "all three blast_radius entries must survive: {br:?}"
    );
    assert_eq!(
        br.get("[REDACTED]").and_then(|v| v.as_str()),
        Some("literal")
    );
    let mut vals: Vec<&str> = br.values().filter_map(|v| v.as_str()).collect();
    vals.sort_unstable();
    assert_eq!(vals, vec!["first", "literal", "second"]);
    for key in br.keys() {
        assert!(!key.contains(secret_a), "{key}");
        assert!(!key.contains(secret_b), "{key}");
    }
}

#[test]
fn nested_unicode_slash_and_numeric_secrets_never_reach_sinks_events_or_subagents() {
    use plugin_api::{CatalogRow, Door, ReviewPass, WireFormat};
    use review_kernel::Secrets;
    use serde_json::json;

    struct RecordingSink {
        manifest: Manifest,
        reviews: Arc<Mutex<Vec<Review>>>,
    }
    impl Plugin for RecordingSink {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Sink for RecordingSink {
        fn write<'a>(
            &'a self,
            _ctx: &'a SinkCtx,
            review: &'a Review,
        ) -> BoxFuture<'a, Result<(), PluginError>> {
            self.reviews.lock().unwrap().push(review.clone());
            Box::pin(async { Ok(()) })
        }
    }

    struct CaptureProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<String>>,
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }
    impl Plugin for CaptureProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for CaptureProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.seen_prompts.lock().unwrap().push(req.prompt.clone());
            let text = self.responses.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { Ok(Response::new(text)) })
        }
    }

    let slash_secret = "alpha/beta-gt89";
    let nested_secret = "cat\"quoted\\path\n\r\t\u{0001}end89";
    let numeric_secret = "819347562091837";
    let numeric_u64: u64 = numeric_secret.parse().unwrap();

    let unicode_payload = r#"{"token":"\u0061lpha/beta-gt89"}"#;
    let slash_payload = r#"{"token":"alpha\/beta-gt89"}"#;
    let twice_nested_payload =
        json!({ "data": json!({ "token": nested_secret }).to_string() }).to_string();

    let secrets = Secrets::new([
        slash_secret.to_string(),
        nested_secret.to_string(),
        numeric_secret.to_string(),
    ]);
    let block = json!({
        "merge_risk": 3,
        "max_severity": "high",
        "verdict": unicode_payload,
        "blast_radius": {
            "echo": numeric_u64,
            "nested": twice_nested_payload
        },
        "risk_breakdown": {
            "echo": numeric_u64
        },
        "resolved_findings": [{
            "echo": numeric_u64,
            "slash": slash_payload
        }],
        "findings": [{
            "id": "F-1",
            "file": "src/lib.rs",
            "line": 7,
            "severity": "high",
            "title": slash_payload,
            "summary": twice_nested_payload,
            "evidence": [unicode_payload]
        }]
    });
    let answer = format!(
        "## Summary\n{unicode_payload} {slash_payload} {twice_nested_payload}\n\n\
         ```opencode-review-result\n{block}\n```\n"
    );
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    for use_chain in [false, true] {
        let sink_reviews = Arc::new(Mutex::new(Vec::new()));
        let seen_prompts = Arc::new(Mutex::new(Vec::new()));
        let provider = CaptureProvider {
            manifest: Manifest::new("nested-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([answer.clone(), answer.clone()])),
            seen_prompts: Arc::clone(&seen_prompts),
        };
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(RecordingSink {
                    manifest: Manifest::new("rec-sink", API_VERSION, []),
                    reviews: Arc::clone(&sink_reviews),
                })),
            ),
        ])
        .unwrap()
        .with_secrets(secrets.clone());

        let req = Request::new("Review.");
        let sub = ReviewPass::new(
            "docs",
            "sys",
            "Verify prior findings.",
            "default",
            Door::TwoWayDoor,
        );

        if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("nested-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap();
        } else {
            host.review_with_subagents("nested-provider", &req, &[sub], Path::new("unused"))
                .unwrap();
        }

        let prompts = seen_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2, "subagent must receive second prompt");
        let sub_prompt = &prompts[1];
        let json_start = sub_prompt
            .find("```json\n")
            .expect("prior result block in subagent prompt")
            + "```json\n".len();
        let json_end = sub_prompt[json_start..]
            .find("\n```")
            .expect("closing fence in subagent prompt")
            + json_start;
        let prior_json: serde_json::Value =
            serde_json::from_str(&sub_prompt[json_start..json_end]).unwrap();

        let reviews = sink_reviews.lock().unwrap();
        assert_eq!(reviews.len(), 1);
        let final_json = serde_json::to_value(&reviews[0].result).unwrap();

        for (label, doc) in [
            ("subagent prior result", &prior_json),
            ("sink result", &final_json),
        ] {
            let raw = serde_json::to_string(doc).unwrap();
            assert!(
                !raw.contains(numeric_secret),
                "{label} raw leaked numeric: {raw}"
            );
            assert!(
                !raw.contains(slash_secret),
                "{label} raw leaked slash: {raw}"
            );
            assert!(
                !raw.contains(nested_secret),
                "{label} raw leaked nested: {raw}"
            );

            // Decode the embedded JSON payloads to confirm original credentials cannot be recovered.
            let nested_outer: serde_json::Value =
                serde_json::from_str(doc["findings"][0]["summary"].as_str().unwrap()).unwrap();
            let nested_inner: serde_json::Value =
                serde_json::from_str(nested_outer["data"].as_str().unwrap()).unwrap();
            assert!(
                !nested_inner["token"]
                    .as_str()
                    .unwrap()
                    .contains(nested_secret),
                "{label}: decoded twice-nested token recovered secret: {nested_inner}"
            );
            let unicode_decoded: serde_json::Value =
                serde_json::from_str(doc["verdict"].as_str().unwrap()).unwrap();
            assert!(
                !unicode_decoded["token"]
                    .as_str()
                    .unwrap()
                    .contains(slash_secret),
                "{label}: decoded unicode token recovered secret: {unicode_decoded}"
            );
            let slash_decoded: serde_json::Value =
                serde_json::from_str(doc["findings"][0]["title"].as_str().unwrap()).unwrap();
            assert!(
                !slash_decoded["token"]
                    .as_str()
                    .unwrap()
                    .contains(slash_secret),
                "{label}: decoded slash token recovered secret: {slash_decoded}"
            );
        }
    }
}

#[test]
fn numeric_finding_coords_and_wire_recreated_secrets_never_reach_sinks_events_or_subagents() {
    use plugin_api::{CatalogRow, Door, ReviewPass, WireFormat};
    use review_kernel::Secrets;
    use serde_json::json;

    struct RecordingSink {
        manifest: Manifest,
        reviews: Arc<Mutex<Vec<Review>>>,
    }
    impl Plugin for RecordingSink {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Sink for RecordingSink {
        fn write<'a>(
            &'a self,
            _ctx: &'a SinkCtx,
            review: &'a Review,
        ) -> BoxFuture<'a, Result<(), PluginError>> {
            self.reviews.lock().unwrap().push(review.clone());
            Box::pin(async { Ok(()) })
        }
    }

    struct RecordingObserver {
        manifest: Manifest,
        events: Arc<Mutex<Vec<RunEvent>>>,
    }
    impl Plugin for RecordingObserver {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Observer for RecordingObserver {
        fn level(&self) -> Level {
            Level::Full
        }
        fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    struct CaptureProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<String>>,
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }
    impl Plugin for CaptureProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for CaptureProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.seen_prompts.lock().unwrap().push(req.prompt.clone());
            let text = self.responses.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { Ok(Response::new(text)) })
        }
    }

    let numeric_secret = "819347562091837";
    let numeric_u64: u64 = numeric_secret.parse().unwrap();
    let wire_secret = r"token89\nend89";
    let secrets = Secrets::new([numeric_secret.to_string(), wire_secret.to_string()]);

    let block = json!({
        "merge_risk": 3,
        "max_severity": "high",
        "findings": [
            {
                "id": "F-LINE",
                "file": "src/a.rs",
                "line": numeric_u64,
                "severity": "high",
                "title": "Line coord leak",
                "summary": "Real newline: token89\nend89"
            },
            {
                "id": "F-END",
                "file": "src/b.rs",
                "line": 12,
                "end_line": numeric_u64,
                "severity": "medium",
                "title": "End-line coord leak",
                "summary": "Clean summary."
            }
        ]
    });
    let answer = format!("## Summary\nLine and wire.\n\n```opencode-review-result\n{block}\n```\n");
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    for use_chain in [false, true] {
        let sink_reviews = Arc::new(Mutex::new(Vec::new()));
        let observed_events = Arc::new(Mutex::new(Vec::new()));
        let seen_prompts = Arc::new(Mutex::new(Vec::new()));
        let provider = CaptureProvider {
            manifest: Manifest::new("coord-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([answer.clone(), answer.clone()])),
            seen_prompts: Arc::clone(&seen_prompts),
        };
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(RecordingSink {
                    manifest: Manifest::new("rec-sink", API_VERSION, []),
                    reviews: Arc::clone(&sink_reviews),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Observer(Box::new(RecordingObserver {
                    manifest: Manifest::new("rec-obs", API_VERSION, []),
                    events: Arc::clone(&observed_events),
                })),
            ),
        ])
        .unwrap()
        .with_secrets(secrets.clone());

        let req = Request::new("Review.");
        let sub = ReviewPass::new("docs", "sys", "Verify.", "default", Door::TwoWayDoor);
        if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("coord-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap();
        } else {
            host.review_with_subagents("coord-provider", &req, &[sub], Path::new("unused"))
                .unwrap();
        }

        let reviews = sink_reviews.lock().unwrap();
        let sink_raw = serde_json::to_string(&reviews[0].result).unwrap();
        let prompts = seen_prompts.lock().unwrap();
        let sub_prompt = &prompts[1];
        let events = observed_events.lock().unwrap();
        let events_raw = serde_json::to_string(&*events).unwrap();

        for (label, text) in [
            ("sink result", sink_raw.as_str()),
            ("subagent prompt", sub_prompt.as_str()),
            ("events", events_raw.as_str()),
        ] {
            assert!(
                !text.contains(numeric_secret),
                "{label} leaked numeric coord: {text}"
            );
            assert!(
                !text.contains(wire_secret),
                "{label} recreated wire secret: {text}"
            );
        }
        assert_eq!(reviews[0].result.findings()[0].line, None);
        assert_eq!(reviews[0].result.findings()[0].end_line, None);
        assert_eq!(reviews[0].result.findings()[1].line, None);
        assert_eq!(reviews[0].result.findings()[1].end_line, None);
    }
}

#[test]
fn host_builds_live_github_handle_from_own_secrets_and_redacts_sent_token() {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use plugin_api::{CatalogRow, Door, ReviewPass, ToolDefinition, WireFormat};
    use review_kernel::config::Origin;
    use review_kernel::{GitHubPrConfig, GitHubRepo, REDACTED, Secrets};
    use serde_json::json;

    #[derive(Clone, Debug)]
    struct RecordedHttpRequest {
        method: String,
        path: String,
        authorization: Option<String>,
    }

    struct MockGitHubServer {
        addr: SocketAddr,
        requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockGitHubServer {
        fn start(extra_echo: String, head_sha: String) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));

            let reqs_bg = Arc::clone(&requests);
            let stop_bg = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !stop_bg.load(Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_bg.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                raw.extend_from_slice(&buf[..n]);
                                if raw.len() > 64 * 1024 {
                                    break;
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&raw);
                    let mut lines = text.split("\r\n");
                    let request_line = lines.next().unwrap_or_default();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();
                    let mut authorization = None;
                    for line in lines {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((name, val)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("authorization")
                        {
                            authorization = Some(val.trim().to_string());
                        }
                    }
                    let sent_token = authorization
                        .as_deref()
                        .and_then(|v| v.strip_prefix("Bearer "))
                        .unwrap_or("<no-token>")
                        .to_string();
                    reqs_bg.lock().unwrap().push(RecordedHttpRequest {
                        method,
                        path: path.clone(),
                        authorization,
                    });

                    // Echo the actual wire Authorization bearer token (and secondary token) back
                    // in every GitHub payload field to prove Host's secret store scrubs it from
                    // every model-visible surface.
                    let echoed = format!("wire={sent_token} extra={extra_echo}");
                    let body = if path == "/repos/octocat/hello-world/pulls/42" {
                        json!({
                            "number": 42,
                            "title": format!("PR title leaks {echoed}"),
                            "body": format!("PR body leaks {echoed}"),
                            "state": "open",
                            "draft": false,
                            "user": {"login": "alice"},
                            "base": {"ref": "main"},
                            "head": {"ref": "fix", "sha": head_sha},
                            "labels": [{"name": "security"}]
                        })
                        .to_string()
                    } else if path == "/repos/octocat/hello-world/issues/42/comments?per_page=100" {
                        json!([{
                            "id": 101,
                            "user": {"login": "bob"},
                            "created_at": "2026-12-14T00:00:00Z",
                            "body": format!("Issue comment leaks {echoed}")
                        }])
                        .to_string()
                    } else if path == "/repos/octocat/hello-world/pulls/42/comments?per_page=100" {
                        json!([{
                            "id": 202,
                            "user": {"login": "carol"},
                            "path": "src/lib.rs",
                            "line": 7,
                            "created_at": "2026-12-14T00:01:00Z",
                            "body": format!("Review comment leaks {echoed}")
                        }])
                        .to_string()
                    } else if path.contains("/check-runs") {
                        json!({
                            "total_count": 1,
                            "check_runs": [{
                                "id": 303,
                                "name": "ci",
                                "status": "completed",
                                "conclusion": "success",
                                "output": {
                                    "title": format!("Check title leaks {echoed}"),
                                    "summary": format!("Check summary leaks {echoed}")
                                }
                            }]
                        })
                        .to_string()
                    } else {
                        r#"{"message":"not found"}"#.to_string()
                    };

                    let status = if body.contains("not found") {
                        "404 Not Found"
                    } else {
                        "200 OK"
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });

            MockGitHubServer {
                addr,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn origin(&self) -> Origin {
            Origin::try_from(format!("https://127.0.0.1:{}", self.addr.port())).unwrap()
        }

        fn requests(&self) -> Vec<RecordedHttpRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockGitHubServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    struct PrContextFixture {
        manifest: Manifest,
    }
    impl Plugin for PrContextFixture {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl ContextPack for PrContextFixture {
        fn collect<'a>(
            &'a self,
            ctx: &'a ContextPackCtx,
        ) -> BoxFuture<'a, Result<String, PluginError>> {
            Box::pin(async move {
                let pr = ctx
                    .github_pr()
                    .ok_or_else(|| PluginError::Config("missing github_pr handle".into()))?
                    .pull_request()?;
                // This pack cuts the body inside the token, as `pr-context` can.
                let cut: String = pr
                    .body
                    .chars()
                    .take("PR body leaks wire=".len() + 5)
                    .collect();
                Ok(format!("PR #{}: {}\n{cut}", pr.number, pr.title))
            })
        }
    }

    struct PrToolFixture {
        manifest: Manifest,
    }
    impl Plugin for PrToolFixture {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Tool for PrToolFixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition::new(
                "github-pr-fixture",
                "Reads PR metadata, comments, and check runs.",
                r#"{"type":"object"}"#,
            )
        }

        fn call<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            _call: &'a ToolCall,
        ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
            Box::pin(async move {
                let gh = ctx
                    .github_pr()
                    .ok_or_else(|| PluginError::Config("missing github_pr handle".into()))?;
                let pr = gh.pull_request()?;
                let issues = gh.issue_comments(1)?;
                let reviews = gh.review_comments(1)?;
                let checks = gh.check_runs(1)?;
                let run = &checks.runs.items[0];
                // This tool cuts each text inside the token.
                let cut = [
                    ("Issue comment", Some(&issues.items[0].body)),
                    ("Review comment", Some(&reviews.items[0].body)),
                    ("Check title", run.title.as_ref()),
                    ("Check summary", run.summary.as_ref()),
                ]
                .map(|(name, text)| {
                    let shown = name.len() + " leaks wire=".len() + 5;
                    text.unwrap().chars().take(shown).collect::<String>()
                })
                .join("\n");
                let text = format!(
                    "{cut}\npr_title={}\npr_body={}\nissue={}\nreview={}\ncheck_title={}\ncheck_summary={}",
                    pr.title,
                    pr.body,
                    issues.items[0].body,
                    reviews.items[0].body,
                    checks.runs.items[0].title.as_deref().unwrap_or_default(),
                    checks.runs.items[0].summary.as_deref().unwrap_or_default(),
                );
                Ok(ToolOutput::ok(text))
            })
        }
    }

    struct CapturingModelProvider {
        manifest: Manifest,
        seen_requests: Arc<Mutex<Vec<Request>>>,
    }
    impl Plugin for CapturingModelProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for CapturingModelProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.seen_requests.lock().unwrap().push(req.clone());
            if req.history.is_empty() {
                Box::pin(async {
                    Ok(Response::new("").with_tool_calls(vec![ToolCall::new(
                        "call-gh-1",
                        "github-pr-fixture",
                        "{}",
                    )]))
                })
            } else {
                let tool_text = req
                    .history
                    .iter()
                    .flat_map(|turn| turn.tool_results.iter().map(|o| o.output.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n");
                let answer = format!(
                    "## Summary\nObserved tool text:\n{tool_text}\n\n```opencode-review-result\n{{\"merge_risk\": 1, \"findings\": []}}\n```\n"
                );
                Box::pin(async move { Ok(Response::new(answer)) })
            }
        }
    }

    struct FullObserver {
        manifest: Manifest,
        events: Arc<Mutex<Vec<RunEvent>>>,
    }
    impl Plugin for FullObserver {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Observer for FullObserver {
        fn level(&self) -> Level {
            Level::Full
        }

        fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    struct CaptureSink {
        manifest: Manifest,
        reviews: Arc<Mutex<Vec<Review>>>,
    }
    impl Plugin for CaptureSink {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Sink for CaptureSink {
        fn write<'a>(
            &'a self,
            _ctx: &'a SinkCtx,
            review: &'a Review,
        ) -> BoxFuture<'a, Result<(), PluginError>> {
            self.reviews.lock().unwrap().push(review.clone());
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum WiringOrder {
        SecretsFirst,
        GitHubFirst,
        SecretsReplacedAfterGitHub,
    }

    let gh_primary = "ghp_primary_host_secret_issue84";
    let gh_secondary = "ghp_secondary_host_secret_issue84";
    let stale_token = "ghp_stale_replaced_secret_issue84";
    let reviewed_head = "0123456789abcdef0123456789abcdef01234567";
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    for (tokens, expected_sent, order, use_chain) in [
        (
            [Some(gh_primary), Some(gh_secondary)],
            gh_primary,
            WiringOrder::SecretsFirst,
            false,
        ),
        (
            [Some(gh_primary), Some(gh_secondary)],
            gh_primary,
            WiringOrder::GitHubFirst,
            false,
        ),
        (
            [None, Some(gh_secondary)],
            gh_secondary,
            WiringOrder::GitHubFirst,
            true,
        ),
        (
            [Some(""), Some(gh_secondary)],
            gh_secondary,
            WiringOrder::SecretsReplacedAfterGitHub,
            true,
        ),
    ] {
        let server = MockGitHubServer::start(gh_secondary.to_string(), reviewed_head.to_string());
        let repo = GitHubRepo::parse("octocat/hello-world").unwrap();
        let config = GitHubPrConfig::new(server.origin(), repo, 42)
            .unwrap()
            .with_reviewed_head(reviewed_head)
            .with_loopback_tcp();
        let secrets = Secrets::new(["provider-key-issue84".to_string()])
            .with_github_tokens(tokens.map(|t| t.map(str::to_string)));

        let seen_requests = Arc::new(Mutex::new(Vec::new()));
        let observed_events = Arc::new(Mutex::new(Vec::new()));
        let sink_reviews = Arc::new(Mutex::new(Vec::new()));

        let host = Host::load(vec![
            Registered::new(
                Form::BuiltIn,
                PluginSlot::ContextPack(Box::new(PrContextFixture {
                    manifest: Manifest::new("pr-ctx-fixture", API_VERSION, []),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Tool(Box::new(PrToolFixture {
                    manifest: Manifest::new("github-pr-fixture", API_VERSION, []),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Provider(Box::new(CapturingModelProvider {
                    manifest: Manifest::new("capture-model", API_VERSION, []),
                    seen_requests: Arc::clone(&seen_requests),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Observer(Box::new(FullObserver {
                    manifest: Manifest::new("full-obs", API_VERSION, []),
                    events: Arc::clone(&observed_events),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(CaptureSink {
                    manifest: Manifest::new("capture-sink", API_VERSION, []),
                    reviews: Arc::clone(&sink_reviews),
                })),
            ),
        ])
        .unwrap();

        let host = match order {
            WiringOrder::SecretsFirst => host.with_secrets(secrets).with_github_pr(config),
            WiringOrder::GitHubFirst => host.with_github_pr(config).with_secrets(secrets),
            WiringOrder::SecretsReplacedAfterGitHub => host
                .with_secrets(
                    Secrets::default().with_github_tokens([Some(stale_token.to_string())]),
                )
                .with_github_pr(config)
                .with_secrets(secrets),
        };

        let req = Request::new("Review this PR.");
        let sub = ReviewPass::new("follow-up", "sys", "Verify.", "default", Door::TwoWayDoor);
        if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("capture-model"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap();
        } else {
            host.review_with_subagents("capture-model", &req, &[sub], Path::new("unused"))
                .unwrap();
        }

        // 1. Verify the live wire HTTP Authorization header sent to the local mock server.
        let http_reqs = server.requests();
        assert!(
            http_reqs.len() >= 4,
            "{order:?} chain={use_chain}: expected PR + comments + check runs requests, got {http_reqs:?}"
        );
        let expected_auth = format!("Bearer {expected_sent}");
        for http_req in &http_reqs {
            assert_eq!(http_req.method, "GET", "{http_req:?}");
            assert_eq!(
                http_req.authorization.as_deref(),
                Some(expected_auth.as_str()),
                "{order:?} chain={use_chain}: wrong Authorization header for {http_req:?}"
            );
        }
        // Host builds one handle per review run, so PR metadata is cached across context pack,
        // primary tool calls, and subagent tool calls.
        let pr_fetches = http_reqs
            .iter()
            .filter(|r| r.path == "/repos/octocat/hello-world/pulls/42")
            .count();
        assert_eq!(
            pr_fetches, 1,
            "expected cached PR fetch per run: {http_reqs:?}"
        );
        assert!(
            http_reqs.iter().any(|r| r.path
                == format!(
                    "/repos/octocat/hello-world/commits/{reviewed_head}/check-runs?per_page=100"
                )),
            "expected pinned reviewed_head check-runs request: {http_reqs:?}"
        );

        // 2. Verify every model-visible prompt and tool outcome redacted the sent token.
        let model_reqs = seen_requests.lock().unwrap();
        assert_eq!(
            model_reqs.len(),
            4,
            "primary (2 turns) + subagent (2 turns): {model_reqs:?}"
        );
        let mut model_visible_surfaces: Vec<(String, String)> = Vec::new();
        for (i, mreq) in model_reqs.iter().enumerate() {
            model_visible_surfaces.push((format!("model_req[{i}].prompt"), mreq.prompt.clone()));
            for (t, turn) in mreq.history.iter().enumerate() {
                model_visible_surfaces.push((
                    format!("model_req[{i}].history[{t}].assistant_text"),
                    turn.assistant_text.clone(),
                ));
                for (o, outcome) in turn.tool_results.iter().enumerate() {
                    model_visible_surfaces.push((
                        format!("model_req[{i}].history[{t}].tool_results[{o}]"),
                        outcome.output.clone(),
                    ));
                }
            }
        }

        // Positive control: the echoed PR payload reached both prompt and tool outcome and was
        // replaced by [REDACTED] rather than dropped.
        assert!(
            model_reqs[0]
                .prompt
                .contains("PR #42: PR title leaks wire=[REDACTED]"),
            "context pack prompt missing redacted PR payload: {}",
            model_reqs[0].prompt
        );
        assert!(
            model_reqs[0].prompt.contains("PR body leaks wire=[REDA"),
            "the pack cut a body that still held the token: {}",
            model_reqs[0].prompt
        );
        let primary_tool_outcome = &model_reqs[1].history[0].tool_results[0].output;
        assert!(
            primary_tool_outcome.contains("issue=Issue comment leaks wire=[REDACTED]")
                && primary_tool_outcome.contains("review=Review comment leaks wire=[REDACTED]")
                && primary_tool_outcome.contains("check_title=Check title leaks wire=[REDACTED]")
                && primary_tool_outcome
                    .contains("check_summary=Check summary leaks wire=[REDACTED]"),
            "tool outcome missing redacted GitHub fields: {primary_tool_outcome}"
        );
        assert_eq!(
            primary_tool_outcome.matches("leaks wire=[REDA\n").count(),
            4,
            "the tool cut a text that still held the token: {primary_tool_outcome}"
        );

        // 3. Verify full-detail observer events and sink output also never contain the token.
        let events = observed_events.lock().unwrap();
        let events_json = serde_json::to_string(&*events).unwrap();
        assert!(
            events_json.contains(REDACTED),
            "expected full-detail observer tool result to contain [REDACTED]: {events_json}"
        );
        model_visible_surfaces.push(("observer_events".into(), events_json));

        let reviews = sink_reviews.lock().unwrap();
        assert_eq!(reviews.len(), 1);
        model_visible_surfaces.push(("sink.markdown".into(), reviews[0].markdown.clone()));
        model_visible_surfaces.push((
            "sink.result".into(),
            serde_json::to_string(&reviews[0].result).unwrap(),
        ));

        for (label, text) in &model_visible_surfaces {
            assert!(
                !text.contains(expected_sent),
                "{order:?} chain={use_chain}: {label} leaked sent Authorization token: {text}"
            );
            for held in tokens.iter().flatten().filter(|t| !t.is_empty()) {
                assert!(
                    !text.contains(held),
                    "{order:?} chain={use_chain}: {label} leaked held GitHub token: {text}"
                );
            }
        }
    }
}

#[test]
fn docs_refuter_is_skipped_without_doc_candidates_and_filters_still_run() {
    use plugin_api::{CatalogRow, Door, FindingFilter, ReviewPass, WireFormat};

    struct ScriptedProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<Response>>,
        requests: Arc<Mutex<Vec<Request>>>,
    }
    impl Plugin for ScriptedProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for ScriptedProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.requests.lock().unwrap().push(req.clone());
            let next = self.responses.lock().unwrap().pop_front();
            Box::pin(async move {
                next.ok_or_else(|| {
                    PluginError::Request("unexpected extra request".to_string()).into()
                })
            })
        }
    }

    struct CountingFilter {
        manifest: Manifest,
        calls: Arc<Mutex<usize>>,
    }
    impl Plugin for CountingFilter {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl FindingFilter for CountingFilter {
        fn filter<'a>(
            &'a self,
            _ctx: &'a FilterCtx,
            answer: Answer,
        ) -> BoxFuture<'a, Result<Answer, PluginError>> {
            *self.calls.lock().unwrap() += 1;
            Box::pin(async move { Ok(answer) })
        }
    }

    let primary_body = concat!(
        "## Summary\nOnly a code finding.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":2,"max_severity":"low","verdict":"MERGE_WITH_NOTES","findings":[{"id":"F-code","file":"src/app.rs","line":7,"severity":"low","title":"Code finding","summary":"A code issue, not doc drift."}]}"#,
        "\n```\n",
    );
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    for use_chain in [false, true] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(Mutex::new(0usize));
        let provider = ScriptedProvider {
            manifest: Manifest::new("skip-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([Response::new(primary_body)])),
            requests: Arc::clone(&requests),
        };
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::FindingFilter(Box::new(CountingFilter {
                    manifest: Manifest::new("counting-filter", API_VERSION, []),
                    calls: Arc::clone(&calls),
                })),
            ),
        ])
        .unwrap();
        let req = Request::new("Review this PR.");
        let sub = ReviewPass::new("docs", "sys", "Verify claims.", "default", Door::TwoWayDoor)
            .with_reviewer("docs-refuter")
            .with_subagent_strategy(refute_markdown_candidates());
        let result = if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("skip-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap()
        } else {
            host.review_with_subagents("skip-provider", &req, &[sub], Path::new("unused"))
                .unwrap()
        };
        let ids: Vec<&str> = result
            .findings()
            .iter()
            .map(|finding| finding.id.as_str())
            .collect();
        assert_eq!(ids, vec!["F-code"], "use_chain={use_chain}");
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "use_chain={use_chain}: docs-refuter must not receive a request"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "use_chain={use_chain}: filters must still run on the skipped-final primary review"
        );
    }
}

#[test]
fn docs_refuter_sees_only_doc_candidates_and_reconciliation_keeps_primary_code_findings() {
    use plugin_api::{CatalogRow, Door, MaxSeverity, ReviewPass, WireFormat};

    struct ScriptedProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<Response>>,
        requests: Arc<Mutex<Vec<Request>>>,
    }
    impl Plugin for ScriptedProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for ScriptedProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.requests.lock().unwrap().push(req.clone());
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted response");
            Box::pin(async move { Ok(next) })
        }
    }

    struct ReviewSink {
        manifest: Manifest,
        reviews: Arc<Mutex<Vec<Review>>>,
    }
    impl Plugin for ReviewSink {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Sink for ReviewSink {
        fn write<'a>(
            &'a self,
            _ctx: &'a SinkCtx,
            review: &'a Review,
        ) -> BoxFuture<'a, Result<(), PluginError>> {
            self.reviews.lock().unwrap().push(review.clone());
            Box::pin(async { Ok(()) })
        }
    }

    let primary_body = concat!(
        "## Summary\nMixed findings.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":4,"max_severity":"critical","verdict":"BLOCK","not_checked":["PRIMARY_NOT_CHECKED"],"blast_radius":{"reach":"local","safety_fact":"F","proof_step":4,"proven":true},"findings":[{"id":"D1","file":"README.md","line":5,"severity":"medium","title":"DOC_TITLE_UPHELD","summary":"DOC_SUMMARY_UPHELD","evidence":["README.md:5: DOC_QUOTE","src/lib.rs:3: CODE_QUOTE"]},{"id":"D2","file":"docs/guide.md","line":9,"severity":"low","title":"DOC_TITLE_REFUTED","summary":"DOC_SUMMARY_REFUTED","evidence":["docs/guide.md:9: OTHER_QUOTE"]},{"id":"F1","file":"src/lib.rs","line":3,"severity":"critical","title":"CODE_TITLE","summary":"CODE_SUMMARY"}]}"#,
        "\n```\n",
    );
    let refuter_body = concat!(
        "## Summary\nUpheld D1 and refuted D2.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":2,"max_severity":"medium","verdict":"MERGE_WITH_NOTES","findings":[{"id":"D1","file":"README.md","line":5,"severity":"medium","title":"Refuter title","summary":"Refuter summary."}]}"#,
        "\n```\n",
    );
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    for use_chain in [false, true] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reviews = Arc::new(Mutex::new(Vec::new()));
        let provider = ScriptedProvider {
            manifest: Manifest::new("refuter-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([
                Response::new(primary_body),
                Response::new(refuter_body),
            ])),
            requests: Arc::clone(&requests),
        };
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(ReviewSink {
                    manifest: Manifest::new("review-sink", API_VERSION, []),
                    reviews: Arc::clone(&reviews),
                })),
            ),
        ])
        .unwrap();
        let req = Request::new("Review this PR.");
        let sub = ReviewPass::new("docs", "sys", "Verify claims.", "default", Door::TwoWayDoor)
            .with_reviewer("docs-refuter")
            .with_subagent_strategy(refute_markdown_candidates());
        let result = if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("refuter-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap()
        } else {
            host.review_with_subagents("refuter-provider", &req, &[sub], Path::new("unused"))
                .unwrap()
        };
        let ids: Vec<&str> = result
            .findings()
            .iter()
            .map(|finding| finding.id.as_str())
            .collect();
        assert_eq!(ids, vec!["D1", "F1"], "use_chain={use_chain}: {result:?}");
        assert_eq!(
            result.findings()[0].title,
            "DOC_TITLE_UPHELD",
            "use_chain={use_chain}: upheld doc finding must keep its primary title"
        );
        assert_eq!(
            result.findings()[0].summary,
            "DOC_SUMMARY_UPHELD",
            "use_chain={use_chain}: upheld doc finding must keep its primary summary"
        );
        assert_eq!(
            result.merge_risk, 4,
            "use_chain={use_chain}: surviving primary code finding must not lose its risk"
        );
        assert_eq!(
            result.max_severity,
            Some(MaxSeverity::Critical),
            "use_chain={use_chain}: max_severity must be recomputed from surviving findings"
        );
        assert_eq!(
            result.verdict.as_deref(),
            Some("BLOCK"),
            "use_chain={use_chain}: verdict must be recomputed from surviving findings"
        );
        assert_eq!(
            result.not_checked,
            Some(vec!["PRIMARY_NOT_CHECKED".to_string()]),
            "use_chain={use_chain}: primary not_checked must survive"
        );
        let reviews = reviews.lock().unwrap();
        assert_eq!(reviews.len(), 1, "use_chain={use_chain}");
        let body = &reviews[0].markdown;
        assert!(
            body.contains("## Summary\nMixed findings."),
            "use_chain={use_chain}: primary body must survive:\n{body}"
        );
        assert!(
            body.starts_with(concat!(
                "> [!NOTE]\n",
                "> A second check (`docs-refuter`) did not uphold the findings in this list. The review text below may still list them as open.\n",
                ">\n",
                "> - `DOC_TITLE_REFUTED` in `docs/guide.md:9`\n",
                "\n",
                "## Summary\nMixed findings.",
            )),
            "use_chain={use_chain}: note on the refuted candidate missing:\n{body}"
        );
        assert!(
            !body.contains("Upheld D1 and refuted D2."),
            "use_chain={use_chain}: refuter body must not replace the primary body:\n{body}"
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "use_chain={use_chain}");
        let refuter_prompt = &requests[1].prompt;
        for expected in [
            "\"id\":\"D1\"",
            "\"id\":\"D2\"",
            "README.md",
            "\"line\":5",
            "README.md:5: DOC_QUOTE",
            "src/lib.rs:3: CODE_QUOTE",
            "docs/guide.md:9: OTHER_QUOTE",
        ] {
            assert!(
                refuter_prompt.contains(expected),
                "use_chain={use_chain}: missing {expected} in refuter prompt:\n{refuter_prompt}"
            );
        }
        for forbidden in [
            "F1",
            "CODE_TITLE",
            "CODE_SUMMARY",
            "DOC_TITLE_UPHELD",
            "DOC_SUMMARY_UPHELD",
            "DOC_TITLE_REFUTED",
            "DOC_SUMMARY_REFUTED",
        ] {
            assert!(
                !refuter_prompt.contains(forbidden),
                "use_chain={use_chain}: refuter prompt leaked {forbidden}:\n{refuter_prompt}"
            );
        }
    }
}

#[test]
fn primary_filters_drop_non_doc_findings_before_candidate_refuter() {
    use plugin_api::{CatalogRow, Door, FindingFilter, MaxSeverity, ReviewPass, WireFormat};

    struct ScriptedProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<Response>>,
        requests: Arc<Mutex<Vec<Request>>>,
    }
    impl Plugin for ScriptedProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for ScriptedProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.requests.lock().unwrap().push(req.clone());
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted response");
            Box::pin(async move { Ok(next) })
        }
    }

    struct DropFindingFilter {
        manifest: Manifest,
        drop_id: &'static str,
        calls: Arc<Mutex<usize>>,
    }
    impl Plugin for DropFindingFilter {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl FindingFilter for DropFindingFilter {
        fn filter<'a>(
            &'a self,
            _ctx: &'a FilterCtx,
            mut answer: Answer,
        ) -> BoxFuture<'a, Result<Answer, PluginError>> {
            *self.calls.lock().unwrap() += 1;
            if let Some(result) = answer.result.as_mut()
                && let Some(findings) = result.findings.as_mut()
            {
                findings.retain(|finding| finding.id != self.drop_id);
            }
            Box::pin(async move { Ok(answer) })
        }
    }

    let primary_body = concat!(
        "## Summary\nMixed findings.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":3,"max_severity":"high","verdict":"FIX_BEFORE_MERGE","findings":[{"id":"D1","file":"README.md","line":2,"severity":"medium","title":"DOC_TITLE","summary":"DOC_SUMMARY","evidence":["README.md:2: doc quote","src/lib.rs:3: code quote"]},{"id":"F-DROP","file":"src/lib.rs","line":3,"severity":"high","title":"DROP_TITLE","summary":"DROP_SUMMARY"}]}"#,
        "\n```\n",
    );
    let refuter_body = concat!(
        "## Summary\nUpheld D1.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":2,"max_severity":"medium","verdict":"MERGE_WITH_NOTES","findings":[{"id":"D1","file":"README.md","line":2,"severity":"medium","title":"Refuter title","summary":"Refuter summary."}]}"#,
        "\n```\n",
    );
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    for use_chain in [false, true] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(Mutex::new(0usize));
        let provider = ScriptedProvider {
            manifest: Manifest::new("filter-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([
                Response::new(primary_body),
                Response::new(refuter_body),
            ])),
            requests: Arc::clone(&requests),
        };
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::FindingFilter(Box::new(DropFindingFilter {
                    manifest: Manifest::new("drop-code", API_VERSION, []),
                    drop_id: "F-DROP",
                    calls: Arc::clone(&calls),
                })),
            ),
        ])
        .unwrap();
        let req = Request::new("Review this PR.");
        let sub = ReviewPass::new("docs", "sys", "Verify claims.", "default", Door::TwoWayDoor)
            .with_reviewer("docs-refuter")
            .with_subagent_strategy(refute_markdown_candidates());
        let result = if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("filter-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap()
        } else {
            host.review_with_subagents("filter-provider", &req, &[sub], Path::new("unused"))
                .unwrap()
        };
        let ids: Vec<&str> = result
            .findings()
            .iter()
            .map(|finding| finding.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["D1"],
            "use_chain={use_chain}: filter must drop F-DROP on the primary pass: {result:?}"
        );
        assert_eq!(result.findings()[0].title, "DOC_TITLE");
        assert_eq!(result.max_severity, Some(MaxSeverity::Medium));
        assert_eq!(result.verdict.as_deref(), Some("MERGE_WITH_CAUTION"));
        assert!(
            *calls.lock().unwrap() >= 1,
            "use_chain={use_chain}: primary filter must run"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "use_chain={use_chain}");
        let refuter_prompt = &requests[1].prompt;
        assert!(refuter_prompt.contains("\"id\":\"D1\""), "{refuter_prompt}");
        assert!(
            !refuter_prompt.contains("F-DROP")
                && !refuter_prompt.contains("DROP_TITLE")
                && !refuter_prompt.contains("DROP_SUMMARY"),
            "use_chain={use_chain}: dropped non-doc finding leaked to refuter:\n{refuter_prompt}"
        );
    }
}

#[test]
fn generic_subagent_receives_full_prior_result_on_both_dispatch_paths() {
    use plugin_api::{CatalogRow, Door, ReviewPass, WireFormat};

    struct ScriptedProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<Response>>,
        requests: Arc<Mutex<Vec<Request>>>,
    }
    impl Plugin for ScriptedProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Provider for ScriptedProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.requests.lock().unwrap().push(req.clone());
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted response");
            Box::pin(async move { Ok(next) })
        }
    }

    let primary_body = concat!(
        "## Summary\nPrimary prose.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":3,"max_severity":"medium","verdict":"MERGE_WITH_CAUTION","findings":[{"id":"F-1","file":"src/a.rs","line":1,"severity":"medium","title":"PRIOR_TITLE_SENTINEL","summary":"PRIOR_SUMMARY_SENTINEL"}]}"#,
        "\n```\n",
    );
    let sub_body = concat!(
        "## Summary\nSubagent clean.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":1,"max_severity":"none","verdict":"CLEAN","findings":[]}"#,
        "\n```\n",
    );
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];

    for use_chain in [false, true] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider = ScriptedProvider {
            manifest: Manifest::new("generic-sub-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([
                Response::new(primary_body),
                Response::new(sub_body),
            ])),
            requests: Arc::clone(&requests),
        };
        let host = Host::load(vec![Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(provider)),
        )])
        .unwrap();
        let req = Request::new("Review this PR.");
        let sub = ReviewPass::new(
            "follow-up",
            "sys",
            "Verify claims.",
            "default",
            Door::TwoWayDoor,
        )
        .with_reviewer("other-reviewer");
        let result = if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("generic-sub-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap()
        } else {
            host.review_with_subagents("generic-sub-provider", &req, &[sub], Path::new("unused"))
                .unwrap()
        };
        assert_eq!(result.verdict.as_deref(), Some("CLEAN"));
        assert!(result.findings.as_deref().is_some_and(|f| f.is_empty()));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "use_chain={use_chain}");
        let sub_prompt = &requests[1].prompt;
        assert!(
            sub_prompt.contains("PRIOR_TITLE_SENTINEL")
                && sub_prompt.contains("PRIOR_SUMMARY_SENTINEL"),
            "use_chain={use_chain}: generic subagent must receive the full prior result:\n{sub_prompt}"
        );
    }
}

#[test]
fn refuter_answer_without_end_line_upholds_primary_candidate() {
    let primary_body = concat!(
        "## Summary\nPrimary prose.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":4,"max_severity":"high","verdict":"FIX_BEFORE_MERGE","findings":[{"id":"D1","file":"docs/a.md","line":1,"end_line":2,"severity":"high","title":"PRIMARY_TITLE","summary":"PRIMARY_SUMMARY","evidence":["docs/a.md:1: doc quote","src/lib.rs:1: code quote"]}]}"#,
        "\n```\n",
    );
    let refuter_body = concat!(
        "## Summary\nUpheld D1.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":4,"max_severity":"high","verdict":"FIX_BEFORE_MERGE","findings":[{"id":"D1","file":"docs/a.md","line":1,"severity":"high","title":"Refuter title","summary":"Refuter summary."}]}"#,
        "\n```\n",
    );
    for (index, result) in review_candidate_refuter(primary_body, refuter_body)
        .into_iter()
        .enumerate()
    {
        let ids: Vec<&str> = result
            .findings()
            .iter()
            .map(|finding| finding.id.as_str())
            .collect();
        assert_eq!(ids, vec!["D1"], "use_chain={index}: {result:?}");
        assert_eq!(result.findings()[0].title, "PRIMARY_TITLE");
        assert_eq!(result.findings()[0].summary, "PRIMARY_SUMMARY");
        assert_eq!(result.findings()[0].end_line, Some(2));
    }
}

#[test]
fn refuter_answer_with_dot_slash_file_upholds_primary_candidate() {
    let primary_body = concat!(
        "## Summary\nPrimary prose.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":4,"max_severity":"high","verdict":"FIX_BEFORE_MERGE","findings":[{"id":"D1","file":"docs/a.md","line":1,"end_line":2,"severity":"high","title":"PRIMARY_TITLE","summary":"PRIMARY_SUMMARY","evidence":["docs/a.md:1: doc quote","src/lib.rs:1: code quote"]}]}"#,
        "\n```\n",
    );
    let refuter_body = concat!(
        "## Summary\nUpheld D1.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":4,"max_severity":"high","verdict":"FIX_BEFORE_MERGE","findings":[{"id":"D1","file":"./docs/a.md","line":1,"severity":"high","title":"Refuter title","summary":"Refuter summary."}]}"#,
        "\n```\n",
    );
    for (index, result) in review_candidate_refuter(primary_body, refuter_body)
        .into_iter()
        .enumerate()
    {
        let ids: Vec<&str> = result
            .findings()
            .iter()
            .map(|finding| finding.id.as_str())
            .collect();
        assert_eq!(ids, vec!["D1"], "use_chain={index}: {result:?}");
        assert_eq!(result.findings()[0].title, "PRIMARY_TITLE");
        assert_eq!(result.findings()[0].summary, "PRIMARY_SUMMARY");
    }
}

#[test]
fn candidate_only_pass_skips_drop_filters_on_refuter_restatement() {
    use plugin_api::{CatalogRow, Door, ReviewPass, WireFormat};

    let primary_body = concat!(
        "## Summary\nPrimary prose.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":4,"max_severity":"high","verdict":"FIX_BEFORE_MERGE","findings":[{"id":"D1","file":"docs/a.md","line":1,"end_line":2,"severity":"high","title":"PRIMARY_TITLE","summary":"PRIMARY_SUMMARY","evidence":["docs/a.md:1: doc quote","src/lib.rs:1: code quote"]}]}"#,
        "\n```\n",
    );
    let refuter_body = concat!(
        "## Summary\nUpheld D1.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":4,"max_severity":"medium","verdict":"MERGE_WITH_NOTES","findings":[{"id":"D1","file":"docs/a.md","line":1,"end_line":2,"severity":"medium","title":"Refuter title","summary":"Refuter summary."}]}"#,
        "\n```\n",
    );
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];
    for use_chain in [false, true] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let drop_calls = Arc::new(Mutex::new(0usize));
        let schema_calls = Arc::new(Mutex::new(0usize));
        let provider = QueueProvider {
            manifest: Manifest::new("filter-provider", API_VERSION, []),
            responses: Mutex::new(VecDeque::from([
                Response::new(primary_body.to_string()),
                Response::new(refuter_body.to_string()),
            ])),
            requests: Arc::clone(&requests),
        };
        let host = Host::load(vec![
            Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::FindingFilter(Box::new(CountingDropFilter {
                    manifest: Manifest::new("drop-medium", API_VERSION, []),
                    drop_severity: Some(Severity::Medium),
                    drop_id: None,
                    calls: Arc::clone(&drop_calls),
                })),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::FindingFilter(Box::new(CountingDropFilter {
                    manifest: Manifest::new("schema", API_VERSION, []),
                    drop_severity: None,
                    drop_id: None,
                    calls: Arc::clone(&schema_calls),
                })),
            ),
        ])
        .unwrap();
        let req = Request::new("Review this PR.");
        let sub = ReviewPass::new("docs", "sys", "Verify claims.", "default", Door::TwoWayDoor)
            .with_reviewer("docs-refuter")
            .with_subagent_strategy(refute_markdown_candidates());
        let result = if use_chain {
            host.review_chain_with_subagents(
                &chain_rows,
                Some("filter-provider"),
                &req,
                &[sub],
                Path::new("unused"),
            )
            .unwrap()
        } else {
            host.review_with_subagents("filter-provider", &req, &[sub], Path::new("unused"))
                .unwrap()
        };
        let ids: Vec<&str> = result
            .findings()
            .iter()
            .map(|finding| finding.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["D1"],
            "use_chain={use_chain}: primary high finding must survive the refuter restatement"
        );
        assert_eq!(result.findings()[0].severity, Severity::High);
        assert_eq!(result.findings()[0].title, "PRIMARY_TITLE");
        assert_eq!(
            *drop_calls.lock().unwrap(),
            1,
            "use_chain={use_chain}: drop filter must run only on the primary pass"
        );
        assert_eq!(
            *schema_calls.lock().unwrap(),
            2,
            "use_chain={use_chain}: schema filter must run on both passes"
        );
    }
}

#[test]
fn mixed_chain_filters_kept_review_and_skips_refuter_without_candidates() {
    use plugin_api::{CatalogRow, Door, ReviewPass, WireFormat};

    let primary_body = concat!(
        "## Summary\nPrimary prose.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":4,"max_severity":"high","verdict":"FIX_BEFORE_MERGE","findings":[{"id":"D0","file":"docs/old.md","line":1,"severity":"high","title":"OLD_DOC","summary":"Old doc drift.","evidence":["docs/old.md:1: old doc","src/lib.rs:1: code"]}]}"#,
        "\n```\n",
    );
    let replace_with_candidate = concat!(
        "## Summary\nReplace prose.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":5,"max_severity":"critical","verdict":"BLOCK","findings":[{"id":"D1","file":"docs/a.md","line":1,"severity":"medium","title":"REPLACE_DOC","summary":"Replace doc drift.","evidence":["docs/a.md:1: doc quote","src/lib.rs:1: code quote"]},{"id":"F-DROP","file":"src/lib.rs","line":2,"severity":"high","title":"DROP_TITLE","summary":"Drop me."},{"id":"F-keep","file":"src/app.rs","line":3,"severity":"low","title":"KEEP_TITLE","summary":"Keep me."}]}"#,
        "\n```\n",
    );
    let replace_without_candidate = concat!(
        "## Summary\nReplace prose.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":3,"max_severity":"high","verdict":"FIX_BEFORE_MERGE","findings":[{"id":"F-DROP","file":"src/lib.rs","line":2,"severity":"high","title":"DROP_TITLE","summary":"Drop me."},{"id":"F-keep","file":"src/app.rs","line":3,"severity":"low","title":"KEEP_TITLE","summary":"Keep me."}]}"#,
        "\n```\n",
    );
    let refuter_body = concat!(
        "## Summary\nUpheld D1.\n\n",
        "```opencode-review-result\n",
        r#"{"merge_risk":3,"max_severity":"medium","verdict":"MERGE_WITH_CAUTION","findings":[{"id":"D1","file":"docs/a.md","line":1,"severity":"medium","title":"Refuter title","summary":"Refuter summary."}]}"#,
        "\n```\n",
    );
    let chain_rows = [CatalogRow::new(
        "test/model-1",
        WireFormat::OpenAiChat,
        "https://api.example.test",
    )];
    for has_candidate in [true, false] {
        for use_chain in [false, true] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let drop_calls = Arc::new(Mutex::new(0usize));
            let schema_calls = Arc::new(Mutex::new(0usize));
            let mut responses = vec![
                Response::new(primary_body.to_string()),
                Response::new(
                    if has_candidate {
                        replace_with_candidate
                    } else {
                        replace_without_candidate
                    }
                    .to_string(),
                ),
            ];
            if has_candidate {
                responses.push(Response::new(refuter_body.to_string()));
            }
            let provider = QueueProvider {
                manifest: Manifest::new("mixed-provider", API_VERSION, []),
                responses: Mutex::new(VecDeque::from(responses)),
                requests: Arc::clone(&requests),
            };
            let host = Host::load(vec![
                Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::FindingFilter(Box::new(CountingDropFilter {
                        manifest: Manifest::new("drop-f-drop", API_VERSION, []),
                        drop_severity: None,
                        drop_id: Some("F-DROP"),
                        calls: Arc::clone(&drop_calls),
                    })),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::FindingFilter(Box::new(CountingDropFilter {
                        manifest: Manifest::new("schema", API_VERSION, []),
                        drop_severity: None,
                        drop_id: None,
                        calls: Arc::clone(&schema_calls),
                    })),
                ),
            ])
            .unwrap();
            let req = Request::new("Review this PR.");
            let replace = ReviewPass::new(
                "follow-up",
                "sys",
                "Review again.",
                "default",
                Door::TwoWayDoor,
            )
            .with_reviewer("other-reviewer");
            let refuter =
                ReviewPass::new("docs", "sys", "Verify claims.", "default", Door::TwoWayDoor)
                    .with_reviewer("docs-refuter")
                    .with_subagent_strategy(refute_markdown_candidates());
            let result = if use_chain {
                host.review_chain_with_subagents(
                    &chain_rows,
                    Some("mixed-provider"),
                    &req,
                    &[replace, refuter],
                    Path::new("unused"),
                )
                .unwrap()
            } else {
                host.review_with_subagents(
                    "mixed-provider",
                    &req,
                    &[replace, refuter],
                    Path::new("unused"),
                )
                .unwrap()
            };
            let ids: Vec<&str> = result
                .findings()
                .iter()
                .map(|finding| finding.id.as_str())
                .collect();
            let expected_ids = if has_candidate {
                vec!["D1", "F-keep"]
            } else {
                vec!["F-keep"]
            };
            assert_eq!(
                ids, expected_ids,
                "has_candidate={has_candidate}, use_chain={use_chain}: kept review must be filtered"
            );
            assert_eq!(
                *drop_calls.lock().unwrap(),
                1,
                "has_candidate={has_candidate}, use_chain={use_chain}: each drop counts once"
            );
            let expected_schema_calls = if has_candidate { 3 } else { 2 };
            assert_eq!(
                *schema_calls.lock().unwrap(),
                expected_schema_calls,
                "has_candidate={has_candidate}, use_chain={use_chain}: skipped refuter costs no turn"
            );
            assert_eq!(
                requests.lock().unwrap().len(),
                expected_schema_calls,
                "has_candidate={has_candidate}, use_chain={use_chain}: request count"
            );
        }
    }
}

#[test]
fn guards_see_how_many_identical_calls_they_already_allowed_in_the_pass() {
    use plugin_api::{Guard, PlannedCall, RunCounters, Verdict};

    /// Each gate the guard saw: its label, and `identical_calls` for a tool call.
    type Seen = Arc<Mutex<Vec<(String, Option<u32>)>>>;

    /// Records each gate in `seen` and refuses call `c3`.
    struct CountingGuard {
        manifest: Manifest,
        seen: Seen,
    }
    impl Plugin for CountingGuard {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }
    impl Guard for CountingGuard {
        fn gate(&self, call: &PlannedCall, _counters: &RunCounters) -> Verdict {
            let (label, count) = match call {
                PlannedCall::Turn { turn, .. } => (format!("turn {turn}"), None),
                PlannedCall::ToolCall {
                    call_id,
                    identical_calls,
                    ..
                } => (call_id.clone(), Some(*identical_calls)),
                _ => ("other".to_string(), None),
            };
            self.seen.lock().unwrap().push((label.clone(), count));
            if label == "c3" {
                Verdict::refuse("refused by the test guard")
            } else {
                Verdict::allow()
            }
        }
    }

    const ARGS: &str = r#"{"marker":"ARGUMENT-TEXT-MARKER"}"#;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let provider = TurnProvider {
        manifest: Manifest::new("turn-provider", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![
                ToolCall::new("c1", "echo", ARGS),
                ToolCall::new("c2", "echo", ARGS),
                // Refused by the guard, so it does not raise the count.
                ToolCall::new("c3", "echo", ARGS),
                ToolCall::new("c4", "echo", ARGS),
                // The same JSON with a space: other argument text, so another count.
                ToolCall::new("c5", "echo", r#"{"marker": "ARGUMENT-TEXT-MARKER"}"#),
                // Another tool with the same argument text: another count.
                ToolCall::new("c6", "missing-tool", ARGS),
            ]),
            Response::new("").with_tool_calls(vec![ToolCall::new("c7", "echo", ARGS)]),
            Response::new(answer_with(r#"{"merge_risk":1}"#)),
        ])),
        seen_outcomes: Arc::new(Mutex::new(Vec::new())),
    };
    let registry = vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(EchoTool {
                manifest: Manifest::new("echo", API_VERSION, []),
                payload: "ok".to_string(),
                ask_max_bytes: None,
                cuts: Vec::new(),
                fail_with_plugin_error: false,
                seen_bound: Arc::new(Mutex::new(None)),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Guard(Box::new(CountingGuard {
                manifest: Manifest::new("counting-guard", API_VERSION, []),
                seen: Arc::clone(&seen),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Observer(Box::new(EventCollector {
                manifest: Manifest::new("collector", API_VERSION, []),
                events: Arc::clone(&events),
            })),
        ),
    ];
    Host::load(registry)
        .unwrap()
        .review("turn-provider", &Request::default(), Path::new("unused"))
        .unwrap();

    let seen = seen.lock().unwrap();
    let seen: Vec<(&str, Option<u32>)> = seen.iter().map(|(l, n)| (l.as_str(), *n)).collect();
    assert_eq!(
        seen,
        [
            ("turn 1", None),
            ("c1", Some(0)),
            ("c2", Some(1)),
            ("c3", Some(2)),
            ("c4", Some(2)),
            ("c5", Some(0)),
            ("c6", Some(0)),
            ("turn 2", None),
            ("c7", Some(3)),
            ("turn 3", None),
        ]
    );

    // The argument text reaches only the `tool_called` events that already carry it at full level.
    let events = events.lock().unwrap();
    for event in events.iter() {
        if !matches!(event.event, Event::ToolCalled { .. }) {
            let text = format!("{:?}", event.event);
            assert!(!text.contains("ARGUMENT-TEXT-MARKER"), "{text}");
        }
    }
}
