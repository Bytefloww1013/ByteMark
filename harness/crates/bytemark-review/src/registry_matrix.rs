//! FF-0003-7: turning off any one plugin leaves a working review, and the host never loads it.
//! The event recorder's `plugin_loaded` events show what the host loaded.
//!
//! The matrix reads the same `setup()` and `plugin_ids()` that a run uses, so each plugin joins it
//! when it joins the registry. `PluginSlot::config_kind` matches every slot, so a new kind of
//! plugin cannot skip it. Providers, catalogs and profiles have no `plugins` block, so they are
//! not rows.
//!
//! A required plugin cannot be turned off. For each one in the catalog (the built-in defaults
//! require the `budget` Guard and the `schema` filter), a disable from each source must fail the
//! run with exit 2 and an error that names the key path, the file and the layer.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use plugin_api::{
    BoxFuture, CatalogRow, HttpRequest, HttpResponse, HttpTransport, PluginError, Point, WireFormat,
};
use review_kernel::config::{Config, ModelCatalog, PluginKind};

use super::*;

const ANSWER: &str =
    "## Summary\nFine.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";

struct Case {
    dir: tempfile::TempDir,
    answer: PathBuf,
}

impl Case {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let answer = dir.path().join("answer.md");
        fs::write(&answer, ANSWER).unwrap();
        Case { dir, answer }
    }

    fn out(&self) -> PathBuf {
        self.dir.path().join("out")
    }

    fn args(&self, config: Sources) -> Args {
        Args {
            out_dir: self.out(),
            provider: Some(plugin_fake_provider::ID.to_string()),
            tier: None,
            route: None,
            bundle_dir: None,
            attempt_summary: None,
            telemetry_log: None,
            config,
            trusted_skills_dir: None,
            scan_metadata: None,
            repo: None,
            github: None,
            fake: FakeArgs {
                answer: Some(self.answer.clone()),
                script: None,
                events: None,
                requests: None,
                observers: None,
                github_fixture: None,
            },
        }
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        fs::write(&path, text).unwrap();
        path
    }

    fn wrote(&self, name: &str) -> bool {
        self.out().join(name).exists()
    }
}

fn disable(kind: PluginKind, id: &str) -> String {
    format!(
        "version: 1\nplugins:\n  {}:\n    disable: [{id}]\n",
        kind.key()
    )
}

fn enable(kind: PluginKind, id: &str) -> String {
    format!(
        "version: 1\nplugins:\n  {}:\n    enable: [{id}]\n",
        kind.key()
    )
}

/// Every row: each registered plugin with a `plugins` block, each opt-in built-in plugin, and
/// each required plugin.
fn rows() -> BTreeSet<(PluginKind, String)> {
    let case = Case::new();
    let registry = setup(&case.args(Sources::default()), &Secrets::default(), vec![])
        .unwrap()
        .registry;
    let mut rows: BTreeSet<(PluginKind, String)> = registry
        .iter()
        .filter_map(|e| e.config_kind().zip(e.id()))
        .map(|(kind, id)| (kind, id.to_string()))
        .collect();
    for (kind, id) in OPT_IN_PLUGINS {
        rows.insert((*kind, id.to_string()));
    }
    assert!(!rows.is_empty(), "the registry lists no plugin to turn off");
    let ids = plugin_ids(&registry);
    let defaults = Config::defaults(&ids);
    for (kind, id) in &rows {
        let expected = !is_opt_in_plugin(*kind, id);
        assert_eq!(
            defaults.is_active(*kind, id),
            expected,
            "built-in default state for `{id}`"
        );
    }
    for (kind, id) in ids.required() {
        rows.insert((kind, id.to_string()));
    }
    rows
}

fn is_required(kind: PluginKind, id: &str) -> bool {
    let case = Case::new();
    let registry = setup(&case.args(Sources::default()), &Secrets::default(), vec![])
        .unwrap()
        .registry;
    plugin_ids(&registry)
        .required()
        .any(|(k, r)| k == kind && r.as_str() == id)
}

#[test]
fn the_reserved_ids_are_not_registered_and_the_required_ids_are_known() {
    let case = Case::new();
    let registry = setup(&case.args(Sources::default()), &Secrets::default(), vec![])
        .unwrap()
        .registry;
    for (kind, ids) in RESERVED {
        for id in *ids {
            assert!(
                !registry
                    .iter()
                    .any(|e| e.config_kind() == Some(*kind) && e.id() == Some(*id)),
                "`{id}` is in the registry; remove it from RESERVED"
            );
        }
    }
    let ids = plugin_ids(&registry);
    for (kind, id) in REQUIRED {
        assert!(ids.ids(*kind).any(|k| k.as_str() == *id), "{id}");
    }
}

#[test]
fn ff_0003_7_turning_off_any_one_plugin_leaves_a_working_review() {
    let rows = rows();
    for kind in [PluginKind::Guards, PluginKind::Filters] {
        assert!(
            rows.iter()
                .any(|(k, id)| *k == kind && is_required(kind, id)),
            "the matrix lacks the required {} plugin",
            kind.key()
        );
    }
    for (kind, id) in &rows {
        if is_required(*kind, id) {
            check_required_row(*kind, id);
        } else {
            check_row(*kind, id, &rows);
        }
    }
    for (kind, id) in rows.iter().filter(|(kind, id)| is_opt_in_plugin(*kind, id)) {
        check_opt_in_default_off(*kind, id);
        check_opt_in_enabled(*kind, id);
    }
    check_catalog_rows();
    check_provider_rows();
}

struct OptInRun {
    case: Case,
    result: Result<Wrote, Failure>,
    render: String,
    loaded: BTreeSet<String>,
}

/// Runs a review with an optional operator config text and returns its case, result, rendered
/// config log and the set of loaded plugin ids from the event recorder.
fn run_opt_in(operator: Option<&str>) -> OptInRun {
    let case = Case::new();
    let config = match operator {
        Some(text) => Sources {
            operator_file: Some(case.file("operator.yaml", text)),
            ..Sources::default()
        },
        None => Sources::default(),
    };
    let events = case.dir.path().join("events.jsonl");
    let mut args = case.args(config);
    args.fake.events = Some(events.clone());
    let mut log = Vec::new();
    let mut secrets_slot = Arc::new(Secrets::default());
    let result = run(
        &args,
        config::read_operator(&args.config),
        Instant::now(),
        &mut log,
        &mut secrets_slot,
        false,
    );
    let loaded: BTreeSet<String> = fs::read_to_string(&events)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["event"] == "plugin_loaded")
        .map(|event| event["plugin"].as_str().unwrap().to_string())
        .collect();
    OptInRun {
        case,
        result,
        render: String::from_utf8(log).unwrap(),
        loaded,
    }
}

/// An opt-in built-in plugin stays off with the default config: the review succeeds, the host
/// does not load it, and no telemetry trace file appears.
fn check_opt_in_default_off(kind: PluginKind, id: &str) {
    let OptInRun {
        case,
        result,
        render,
        loaded,
    } = run_opt_in(None);
    assert!(
        matches!(result, Ok(Wrote::Files)),
        "default run with opt-in `{id}` failed: {:?}",
        result.err()
    );
    assert!(
        !loaded.contains(id),
        "opt-in `{id}` loaded by default: {loaded:?}"
    );
    #[cfg(feature = "telemetry-log")]
    if kind == PluginKind::Observers && id == plugin_telemetry_log::ID {
        assert!(
            !case.out().join(plugin_telemetry_log::FILE_NAME).exists(),
            "default run wrote a telemetry file"
        );
    }
    let _ = kind;
    assert!(case.wrote(plugin_json_file::RESULT_FILE));
    assert!(case.wrote(plugin_json_file::BODY_FILE));
    assert!(
        !render
            .lines()
            .any(|line| line.starts_with("plugins.observers.enable:") && line.contains(id)),
        "default config enables opt-in `{id}`:\n{render}"
    );
}

/// Explicitly enabling an opt-in built-in plugin loads it and produces its output.
fn check_opt_in_enabled(kind: PluginKind, id: &str) {
    let OptInRun {
        case,
        result,
        loaded,
        ..
    } = run_opt_in(Some(&enable(kind, id)));
    assert!(
        matches!(result, Ok(Wrote::Files)),
        "enabled opt-in `{id}` failed: {:?}",
        result.err()
    );
    assert!(
        loaded.contains(id),
        "enabled opt-in `{id}` did not load: {loaded:?}"
    );
    #[cfg(feature = "telemetry-log")]
    if kind == PluginKind::Observers && id == plugin_telemetry_log::ID {
        let trace = case.out().join(plugin_telemetry_log::FILE_NAME);
        let text = fs::read_to_string(&trace).expect("telemetry trace file");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines.iter().any(|e| e["event"] == "run_started"), "{text}");
        assert!(lines.iter().any(|e| e["event"] == "run_finished"), "{text}");
        assert!(
            lines
                .iter()
                .any(|e| e["event"] == "plugin_loaded" && e["plugin"] == id),
            "{text}"
        );
    }
    let _ = case;
}

struct OfflineProviderTransport {
    origin: String,
    response_body: Vec<u8>,
}

impl HttpTransport for OfflineProviderTransport {
    fn origin(&self) -> &str {
        &self.origin
    }

    fn send<'a>(
        &'a self,
        _request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, PluginError>> {
        let body = self.response_body.clone();
        Box::pin(async move { Ok(HttpResponse::new(200, vec![], body)) })
    }
}

fn offline_ok_body(wire_format: WireFormat) -> Vec<u8> {
    match wire_format {
        WireFormat::AnthropicMessages => serde_json::json!({
            "id": "msg_matrix",
            "type": "message",
            "role": "assistant",
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": ANSWER}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })
        .to_string()
        .into_bytes(),
        WireFormat::OpenAiChat => serde_json::json!({
            "id": "chatcmpl_matrix",
            "choices": [{
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": ANSWER}
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })
        .to_string()
        .into_bytes(),
        WireFormat::OpenAiResponses => serde_json::json!({
            "id": "resp_matrix",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": ANSWER}]
            }],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })
        .to_string()
        .into_bytes(),
        _ => panic!("unexpected wire format {wire_format:?}"),
    }
}

/// Discovers every built-in live `Provider` plugin from `setup()`, removes each one in turn, and
/// confirms an independent remaining provider format still completes an offline review while the
/// removed provider never loads.
fn check_provider_rows() {
    let probe = Case::new();
    let base_registry = setup(&probe.args(Sources::default()), &Secrets::default(), vec![])
        .unwrap()
        .registry;
    let provider_ids: Vec<String> = base_registry
        .iter()
        .filter(|e| e.point() == Point::Provider && e.id() != Some(plugin_fake_provider::ID))
        .map(|e| e.id().expect("built-in provider has an id").to_string())
        .collect();
    assert_eq!(
        provider_ids.len(),
        WireFormat::ALL.len(),
        "expected all three live providers in setup(), found {provider_ids:?}"
    );

    for removed_id in &provider_ids {
        let case = Case::new();
        let events = case.dir.path().join("events.jsonl");
        let mut args = case.args(Sources::default());
        args.provider = None;
        args.tier = Some("default".to_string());
        args.fake.events = Some(events.clone());

        let origin = "https://matrix.example.test";
        let chosen_format = WireFormat::ALL
            .into_iter()
            .find(|wf| wf.as_str() != removed_id.as_str())
            .unwrap_or_else(|| {
                panic!("no remaining provider format after removing `{removed_id}`")
            });
        let chosen_row = CatalogRow::new(
            format!("custom/matrix-{}", chosen_format.as_str()),
            chosen_format,
            origin,
        );

        let mut setup_out = setup(&args, &Secrets::default(), vec![chosen_row.clone()]).unwrap();
        let before = setup_out.registry.len();
        setup_out
            .registry
            .retain(|e| !(e.point() == Point::Provider && e.id() == Some(removed_id.as_str())));
        assert_eq!(
            setup_out.registry.len() + 1,
            before,
            "provider `{removed_id}` was not removed from the registry"
        );
        assert!(
            review_kernel::supported_wire_formats(&setup_out.registry).contains(&chosen_format),
            "remaining registry must support `{chosen_format}`"
        );

        let operator_yaml = format!(
            "version: 1\nproviders:\n  - id: matrix\n    origin: {origin}\nmodels:\n  chains:\n    default: [{}]\n",
            chosen_row.model
        );
        let operator_file = case.file("operator.yaml", &operator_yaml);
        args.config.operator_file = Some(operator_file);

        let model_catalog = build_model_catalog(&args, &setup_out.registry);
        let operator = config::read_operator(&args.config).load_catalogs().operator;
        let config = operator
            .merge(&plugin_ids(&setup_out.registry), &model_catalog, None)
            .unwrap_or_else(|e| panic!("with provider `{removed_id}` removed: {e}"));
        let (chain, _warnings) = config
            .resolve_chain("default", &model_catalog, |_| true)
            .unwrap_or_else(|e| panic!("with provider `{removed_id}` removed: {e}"));
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].wire_format, chosen_format);

        let mut registry = review_kernel::active(setup_out.registry, &config);
        review_kernel::prepare_shell_sandbox(
            &mut registry,
            None,
            &Secrets::default(),
            &mut io::sink(),
        )
        .unwrap();
        let transport = Arc::new(OfflineProviderTransport {
            origin: origin.to_string(),
            response_body: offline_ok_body(chosen_format),
        });
        let host = Host::load(registry)
            .unwrap()
            .with_http_transport(transport)
            .with_retry_limits(config.retry_limits())
            .with_run_time(config.run_time.value.as_std())
            .with_max_turns(config.max_turns.value)
            .with_max_tool_output_bytes_per_pass(
                usize::try_from(config.max_tool_output_bytes_per_pass.value).unwrap_or(usize::MAX),
            );
        host.review_chain(&chain, None, &setup_out.request, &case.out())
            .unwrap_or_else(|e| panic!("with provider `{removed_id}` removed, review failed: {e}"));

        for name in [plugin_json_file::RESULT_FILE, plugin_json_file::BODY_FILE] {
            assert!(case.wrote(name), "provider `{removed_id}` removed: {name}");
        }
        let parsed: Vec<serde_json::Value> = fs::read_to_string(&events)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let loaded_providers: BTreeSet<String> = parsed
            .iter()
            .filter(|e| e["event"] == "plugin_loaded" && e["point"] == "provider")
            .map(|e| e["plugin"].as_str().unwrap().to_string())
            .collect();
        assert!(
            !loaded_providers.contains(removed_id),
            "removed provider `{removed_id}` still loaded: {loaded_providers:?}"
        );
        assert!(
            loaded_providers.contains(chosen_format.as_str()),
            "remaining provider `{}` missing when `{removed_id}` removed: {loaded_providers:?}",
            chosen_format.as_str()
        );
        assert!(
            parsed.iter().any(|e| {
                e["event"] == "request_sent" && e["provider"] == chosen_format.as_str()
            }),
            "request did not dispatch to remaining provider `{}`",
            chosen_format.as_str()
        );
    }
}

/// Discovers every built-in `Catalog` plugin from `setup()`, removes each one in turn, and
/// confirms a fake review still succeeds using an independent remaining catalog row while the
/// removed catalog never loads.
fn check_catalog_rows() {
    let probe = Case::new();
    let base_registry = setup(&probe.args(Sources::default()), &Secrets::default(), vec![])
        .unwrap()
        .registry;
    let catalog_ids: Vec<String> = base_registry
        .iter()
        .filter(|e| e.point() == Point::Catalog)
        .map(|e| e.id().expect("built-in catalog has an id").to_string())
        .collect();
    assert!(
        catalog_ids.len() >= 2,
        "expected multiple built-in catalogs, found {catalog_ids:?}"
    );

    for removed_id in &catalog_ids {
        let case = Case::new();
        let events = case.dir.path().join("events.jsonl");
        let custom_row = CatalogRow::new(
            "custom/matrix-model",
            WireFormat::OpenAiChat,
            "https://matrix.example.test",
        );
        let mut args = case.args(Sources::default());
        args.tier = Some("default".to_string());
        args.fake.events = Some(events.clone());

        let mut setup_out = setup(&args, &Secrets::default(), vec![custom_row]).unwrap();
        let before = setup_out.registry.len();
        setup_out
            .registry
            .retain(|e| !(e.point() == Point::Catalog && e.id() == Some(removed_id.as_str())));
        assert_eq!(
            setup_out.registry.len() + 1,
            before,
            "catalog `{removed_id}` was not removed from the registry"
        );

        let remaining_rows = review_kernel::catalog_rows(&setup_out.registry);
        let chosen = remaining_rows
            .iter()
            .find(|r| r.credential_env.is_none())
            .or_else(|| remaining_rows.first())
            .unwrap_or_else(|| panic!("no remaining catalog row after removing `{removed_id}`"))
            .clone();

        let operator_yaml = format!(
            "version: 1\nproviders:\n  - id: matrix\n    origin: {}\nmodels:\n  chains:\n    default: [{}]\n",
            chosen.origin, chosen.model
        );
        let operator_file = case.file("operator.yaml", &operator_yaml);
        args.config.operator_file = Some(operator_file);

        let model_catalog = build_model_catalog(&args, &setup_out.registry);
        let operator = config::read_operator(&args.config).load_catalogs().operator;
        let config = operator
            .merge(&plugin_ids(&setup_out.registry), &model_catalog, None)
            .unwrap_or_else(|e| panic!("with catalog `{removed_id}` removed: {e}"));
        let (chain, _warnings) = config
            .resolve_chain("default", &model_catalog, |_| true)
            .unwrap_or_else(|e| panic!("with catalog `{removed_id}` removed: {e}"));
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].model, chosen.model);

        let mut registry = review_kernel::active(setup_out.registry, &config);
        // No `--repo` here, so the shell tool leaves the registry as it does in `run`.
        review_kernel::prepare_shell_sandbox(
            &mut registry,
            None,
            &Secrets::default(),
            &mut io::sink(),
        )
        .unwrap();
        let host = Host::load(registry)
            .unwrap()
            .with_retry_limits(config.retry_limits())
            .with_run_time(config.run_time.value.as_std())
            .with_max_turns(config.max_turns.value)
            .with_max_tool_output_bytes_per_pass(
                usize::try_from(config.max_tool_output_bytes_per_pass.value).unwrap_or(usize::MAX),
            );
        host.review_chain(
            &chain,
            Some(plugin_fake_provider::ID),
            &setup_out.request,
            &case.out(),
        )
        .unwrap_or_else(|e| panic!("with catalog `{removed_id}` removed, review failed: {e}"));

        for name in [plugin_json_file::RESULT_FILE, plugin_json_file::BODY_FILE] {
            assert!(case.wrote(name), "catalog `{removed_id}` removed: {name}");
        }
        let parsed: Vec<serde_json::Value> = fs::read_to_string(&events)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let loaded_catalogs: BTreeSet<String> = parsed
            .iter()
            .filter(|e| e["event"] == "plugin_loaded" && e["point"] == "catalog")
            .map(|e| e["plugin"].as_str().unwrap().to_string())
            .collect();
        assert!(
            !loaded_catalogs.contains(removed_id),
            "removed catalog `{removed_id}` still loaded: {loaded_catalogs:?}"
        );
        for other in &catalog_ids {
            if other != removed_id {
                assert!(
                    loaded_catalogs.contains(other),
                    "remaining catalog `{other}` missing when `{removed_id}` removed: {loaded_catalogs:?}"
                );
            }
        }
        assert!(
            parsed
                .iter()
                .any(|e| e["event"] == "request_sent" && e["model"] == chosen.model),
            "request did not use remaining row `{}`",
            chosen.model
        );
    }
}

/// With the plugin off, the review still runs and exits 0, and the host never loads it.
fn check_row(kind: PluginKind, id: &str, rows: &BTreeSet<(PluginKind, String)>) {
    let case = Case::new();
    let operator = case.file("operator.yaml", &disable(kind, id));
    let mut args = case.args(Sources {
        operator_file: Some(operator),
        ..Sources::default()
    });
    // The plugin leaves the active registry, not only the printed config.
    let registry = setup(&args, &Secrets::default(), vec![]).unwrap().registry;
    let config = config::load(
        &args.config,
        None,
        &plugin_ids(&registry),
        &ModelCatalog::empty(),
    )
    .config
    .unwrap();
    assert!(
        !review_kernel::active(registry, &config)
            .iter()
            .any(|e| e.config_kind() == Some(kind) && e.id() == Some(id)),
        "`{id}` is still active"
    );
    // For the run, the recorder sees `plugin_loaded` for each plugin that the host loaded.
    let events = case.dir.path().join("events.jsonl");
    args.fake.events = Some(events.clone());
    let mut log = Vec::new();
    let mut secrets_slot = Arc::new(Secrets::default());
    let result = run(
        &args,
        config::read_operator(&args.config),
        Instant::now(),
        &mut log,
        &mut secrets_slot,
        false,
    );
    let log = String::from_utf8(log).unwrap();
    let wrote = match result {
        Ok(wrote) => wrote,
        Err(Failure { code, message, .. }) => {
            panic!("with `{id}` off the review failed ({code}): {message}")
        }
    };
    let disabled = format!("  plugins.{}.disable: {id}  # ", kind.key());
    assert!(
        log.contains(&disabled),
        "the printed config lacks `{disabled}`:\n{log}"
    );
    let loaded: BTreeSet<String> = fs::read_to_string(&events)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["event"] == "plugin_loaded")
        .map(|event| event["plugin"].as_str().unwrap().to_string())
        .collect();
    for (other_kind, other) in rows {
        // A required plugin (`budget` and `schema`) is registered and loads unless it is still
        // listed in `RESERVED`. `shell` requires `--repo` and a passing sandbox probe, so in this
        // no-repo matrix run it is omitted cleanly rather than loaded. Opt-in plugins stay off
        // unless their own enable test turns them on.
        let registered = !RESERVED
            .iter()
            .any(|(_, ids)| ids.contains(&other.as_str()));
        let expected = other != id
            && registered
            && other != "shell"
            && !is_opt_in_plugin(*other_kind, other.as_str());
        assert_eq!(
            loaded.contains(other),
            expected,
            "`{id}` off: `{other}` in {loaded:?}"
        );
    }
    let sink_left = id != plugin_json_file::ID;
    assert_eq!(matches!(wrote, Wrote::Files), sink_left, "`{id}` off");
    for name in [plugin_json_file::RESULT_FILE, plugin_json_file::BODY_FILE] {
        assert_eq!(case.wrote(name), sink_left, "`{id}` off: {name}");
    }
    #[cfg(feature = "in-diff")]
    if kind == PluginKind::Filters && id == plugin_in_diff::ID {
        // When `in-diff` is disabled and a valid rules file declares `filters`, the run still
        // succeeds and logs a named warning referencing the file, `filters` section, and `in-diff`.
        let warn_case = Case::new();
        warn_case.file(
            "rules.yaml",
            "api: 1\nfilters:\n  - id: drop-low\n    paths: [\"vendor/**\"]\n",
        );
        let op = warn_case.file(
            "operator.yaml",
            "version: 1\nplugins:\n  filters:\n    disable: [in-diff]\n  load:\n    - rules: rules.yaml\n",
        );
        let warn_args = warn_case.args(Sources {
            operator_file: Some(op),
            ..Sources::default()
        });
        let mut warn_log = Vec::new();
        let mut warn_secrets = Arc::new(Secrets::default());
        run(
            &warn_args,
            config::read_operator(&warn_args.config),
            Instant::now(),
            &mut warn_log,
            &mut warn_secrets,
            false,
        )
        .expect("in-diff disabled with valid filter rules should succeed with warning");
        let warn_text = String::from_utf8(warn_log).unwrap();
        assert!(warn_text.contains("rules.yaml"), "{warn_text}");
        assert!(warn_text.contains("filters"), "{warn_text}");
        assert!(warn_text.contains("in-diff"), "{warn_text}");
    }
}

/// A disable of a required plugin fails from each source, and the run writes nothing.
fn check_required_row(kind: PluginKind, id: &str) {
    let path = format!("plugins.{}.disable", kind.key());
    for (name, layer) in [
        ("inputs.yaml", "operator layer, Action inputs"),
        ("operator.yaml", "operator layer, operator file"),
        ("repo.yaml", "repo layer"),
    ] {
        let case = Case::new();
        let file = case.file(name, &disable(kind, id));
        let mut repo = None;
        let config = match name {
            "inputs.yaml" => Sources {
                action_inputs: Some(file),
                ..Sources::default()
            },
            "operator.yaml" => Sources {
                operator_file: Some(file),
                ..Sources::default()
            },
            _ => {
                // Repo config comes only from a commit.
                let dir = case.dir.path().join("repo");
                super::git_fixture::init(&dir);
                super::git_fixture::commit(&dir, &[(name, Some(&disable(kind, id)))], "repo");
                repo = Some(RepoArgs {
                    dir,
                    base: "HEAD".into(),
                    head: "HEAD".into(),
                    config_path: Some(RepoPath::new(name).unwrap()),
                    pull_request: PullRequest::default(),
                });
                Sources::default()
            }
        };
        let mut args = case.args(config);
        args.repo = repo;
        let operator = review_kernel::config::read_operator(&args.config);
        let mut secrets_slot = Arc::new(Secrets::default());
        let Err(Failure { code, message, .. }) = run(
            &args,
            operator,
            Instant::now(),
            &mut Vec::new(),
            &mut secrets_slot,
            false,
        ) else {
            panic!("a disable of the required `{id}` in {name} loaded");
        };
        assert_eq!(code, EXIT_INVALID_INPUT, "{message}");
        let named = Path::new(name);
        for part in [path.as_str(), layer, &format!("`{id}` is required")] {
            assert!(message.contains(part), "`{message}` lacks `{part}`");
        }
        assert!(
            message.contains(&*named.to_string_lossy()),
            "`{message}` lacks the file"
        );
        assert!(!case.out().exists(), "the run created the output directory");
    }
}
