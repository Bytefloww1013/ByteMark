//! The config loader through its public API: the merge rules, the operator-only keys, data-only
//! repo config, versions and the printed config.

use std::fs;
use std::path::{Path, PathBuf};

use plugin_api::{CatalogRow, WireFormat};
use review_kernel::Secrets;
use review_kernel::config::{
    self, Config, ConfigError, DEFAULT_OUTPUT_BOUND, Duration, Loaded, MAX_FILE_BYTES,
    ModelCatalog, PluginIds, PluginKind, RepoLayer, Source, Sources,
};

/// Plugin ids like the binary's: the spec's v1 plugins, with `budget` and `schema` required.
fn plugin_ids() -> PluginIds {
    let mut ids = PluginIds::default();
    for (kind, names) in [
        (
            PluginKind::Tools,
            &[
                "read",
                "grep",
                "find",
                "diff",
                "git-log",
                "git-blame",
                "github-pr",
                "jq",
                "shell",
            ][..],
        ),
        (PluginKind::ContextPacks, &["pr-context"]),
        (PluginKind::Guards, &["budget"]),
        (PluginKind::Filters, &["schema", "in-diff"]),
        (PluginKind::Sinks, &["json-file"]),
        (PluginKind::Observers, &["usage-log"]),
    ] {
        for id in names {
            ids.add(kind, id);
        }
    }
    ids.add_opt_in(PluginKind::Observers, "telemetry-log");
    ids.require(PluginKind::Guards, "budget");
    ids.require(PluginKind::Filters, "schema");
    ids
}

fn default_models() -> ModelCatalog {
    ModelCatalog::with_all_formats([
        CatalogRow::new(
            "opencode/primary-model",
            WireFormat::OpenAiChat,
            "https://opencode.ai/inference",
        ),
        CatalogRow::new(
            "opencode/fallback-model",
            WireFormat::OpenAiChat,
            "https://opencode.ai/inference",
        ),
        CatalogRow::new(
            "opencode/strong-model",
            WireFormat::AnthropicMessages,
            "https://opencode.ai/inference",
        ),
        CatalogRow::new(
            "opencode/small-model",
            WireFormat::OpenAiResponses,
            "https://opencode.ai/inference",
        ),
        CatalogRow::new("a/one", WireFormat::OpenAiChat, "https://a.test"),
        CatalogRow::new("a/two", WireFormat::OpenAiChat, "https://a.test"),
        CatalogRow::new("a/small", WireFormat::OpenAiChat, "https://a.test"),
    ])
}

struct Dir(tempfile::TempDir);

impl Dir {
    fn new() -> Self {
        Dir(tempfile::tempdir().unwrap())
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.path().join(name);
        fs::write(&path, text).unwrap();
        path
    }
}

/// The layers as text; `None` leaves a source out.
#[derive(Default)]
struct Layers<'a> {
    inputs: Option<&'a str>,
    operator: Option<&'a str>,
    repo: Option<&'a str>,
}

impl Layers<'_> {
    fn load(&self) -> (Dir, Loaded) {
        self.load_with_models(&default_models())
    }

    fn load_with_models(&self, models: &ModelCatalog) -> (Dir, Loaded) {
        let dir = Dir::new();
        let sources = Sources {
            action_inputs: self.inputs.map(|t| dir.file("inputs.yaml", t)),
            operator_file: self.operator.map(|t| dir.file("operator.yaml", t)),
        };
        let repo = self.repo.map(|t| RepoLayer::from_text("repo.yaml", t));
        let loaded = config::load(&sources, repo, &plugin_ids(), models);
        (dir, loaded)
    }

    fn ok(&self) -> Config {
        let (_dir, loaded) = self.load();
        loaded.config.unwrap_or_else(|e| panic!("{e}"))
    }

    fn err(&self) -> ConfigError {
        let (_dir, loaded) = self.load();
        match loaded.config {
            Ok(_) => panic!("the config loaded"),
            Err(e) => e,
        }
    }
}

fn file_name(source: &Source) -> &str {
    source
        .file()
        .and_then(Path::file_name)
        .unwrap()
        .to_str()
        .unwrap()
}

/// Checks that an error names the key path, the file and the layer, in its fields and its text.
fn assert_names(e: &ConfigError, path: &str, file: &str, layer: &str) {
    assert_eq!(e.path.as_deref(), Some(path), "{e}");
    assert_eq!(file_name(&e.source), file, "{e}");
    assert_eq!(e.source.layer(), layer, "{e}");
    let text = e.to_string();
    for part in [path, file, layer] {
        assert!(text.contains(part), "`{text}` lacks `{part}`");
    }
}

const REPO: &str = "repo layer";
const FILE: &str = "operator layer, operator file";
const INPUTS: &str = "operator layer, Action inputs";

#[test]
fn no_files_give_the_built_in_defaults() {
    let config = config::load(
        &Sources::default(),
        None,
        &plugin_ids(),
        &ModelCatalog::empty(),
    )
    .config
    .unwrap();
    assert_eq!(config, Config::defaults(&plugin_ids()));
    for (kind, id) in [
        (PluginKind::Tools, "shell"),
        (PluginKind::Guards, "budget"),
        (PluginKind::Filters, "schema"),
        (PluginKind::Sinks, "json-file"),
        (PluginKind::Observers, "usage-log"),
    ] {
        assert!(config.is_active(kind, id), "{id}");
    }
    assert!(
        !config.is_active(PluginKind::Observers, "telemetry-log"),
        "an opt-in plugin must stay off by default"
    );
    assert!(
        !config
            .sets(PluginKind::Observers)
            .enable
            .keys()
            .any(|id| id.as_str() == "telemetry-log"),
        "an opt-in plugin must not be in the default enable set"
    );
    assert!(
        config
            .sets(PluginKind::Guards)
            .require
            .keys()
            .any(|k| k.as_str() == "budget")
    );
    assert!(
        config
            .sets(PluginKind::Filters)
            .require
            .keys()
            .any(|k| k.as_str() == "schema")
    );
    assert_eq!(config.retry.resends_per_request.value, 2);
    assert_eq!(config.retry.resends_per_run.value, 6);
    assert_eq!(config.retry.backoff_start.value, Duration::from_secs(1));
    assert_eq!(config.retry.backoff_max.value, Duration::from_secs(20));
    assert_eq!(config.retry.retry_after_max.value, Duration::from_secs(60));
    assert_eq!(config.run_time.value, Duration::from_secs(1800));
    assert_eq!(config.max_turns.value, 30);
    assert!(config.max_turns.value >= 25);
    assert_eq!(config.max_tool_output_bytes_per_pass.value, 262_144);
    assert!(config.render().contains(
        &"settings.budget.max-tool-output-bytes-per-pass: 262144  # built-in defaults".to_string()
    ));
}

#[test]
fn an_opt_in_plugin_is_off_by_default_until_explicitly_enabled_or_required() {
    let defaults = Layers::default().ok();
    assert!(!defaults.is_active(PluginKind::Observers, "telemetry-log"));
    assert!(!defaults.render().iter().any(
        |line| line.starts_with("plugins.observers.enable:") && line.contains("telemetry-log")
    ));

    let enabled = Layers {
        operator: Some("version: 1\nplugins:\n  observers:\n    enable: [telemetry-log]\n"),
        ..Default::default()
    }
    .ok();
    assert!(enabled.is_active(PluginKind::Observers, "telemetry-log"));
    assert_eq!(
        enabled
            .sets(PluginKind::Observers)
            .enable
            .get(&review_kernel::config::PluginId::try_from("telemetry-log".to_string()).unwrap())
            .map(|source| source.layer()),
        Some(FILE)
    );
    let rendered = enabled.render().join("\n");
    assert!(
        rendered.lines().any(|line| {
            line.starts_with("plugins.observers.enable: telemetry-log  #")
                && line.ends_with(&format!("({FILE})"))
        }),
        "{rendered}"
    );
    assert!(
        rendered.contains("plugins.observers.enable: usage-log  # built-in defaults"),
        "{rendered}"
    );

    // Repo config cannot opt in to an opt-in plugin: only the operator layer may enable it.
    let repo_enabled = Layers {
        repo: Some("version: 1\nplugins:\n  observers:\n    enable: [telemetry-log]\n"),
        ..Default::default()
    };
    let e = repo_enabled.err();
    assert_names(&e, "plugins.observers.enable[0]", "repo.yaml", REPO);
    assert!(e.message.contains("only the operator layer"), "{e}");

    // Repo config may still disable it, and a disable from any layer wins.
    let disabled = Layers {
        operator: Some("version: 1\nplugins:\n  observers:\n    enable: [telemetry-log]\n"),
        repo: Some("version: 1\nplugins:\n  observers:\n    disable: [telemetry-log]\n"),
        ..Default::default()
    }
    .ok();
    assert!(!disabled.is_active(PluginKind::Observers, "telemetry-log"));

    // `require` is also an explicit operator activation.
    let required = Layers {
        operator: Some("version: 1\nplugins:\n  observers:\n    require: [telemetry-log]\n"),
        ..Default::default()
    }
    .ok();
    assert!(required.is_active(PluginKind::Observers, "telemetry-log"));
}

#[test]
fn the_full_example_loads_as_the_operator_file() {
    let text = include_str!("fixtures/full-operator.yaml");
    let config = Layers {
        operator: Some(text),
        ..Default::default()
    }
    .ok();
    assert!(!config.is_active(PluginKind::Tools, "jq"));
    assert_eq!(config.load.as_ref().unwrap().value.len(), 4);
    assert_eq!(config.providers.value.len(), 2);
}

// One test per merge rule in the ticket's Definition of Done.

#[test]
fn a_repo_disable_turns_a_plugin_off() {
    let config = Layers {
        repo: Some("version: 1\nplugins:\n  tools:\n    disable: [grep]\n"),
        ..Default::default()
    }
    .ok();
    assert!(!config.is_active(PluginKind::Tools, "grep"));
    let source = &config
        .sets(PluginKind::Tools)
        .disable
        .iter()
        .next()
        .unwrap()
        .1;
    assert_eq!(source.layer(), REPO);
}

#[test]
fn an_operator_disable_wins_over_a_repo_enable() {
    let config = Layers {
        operator: Some("version: 1\nplugins:\n  tools:\n    disable: [shell]\n"),
        repo: Some("version: 1\nplugins:\n  tools:\n    enable: [shell]\n"),
        ..Default::default()
    }
    .ok();
    assert!(!config.is_active(PluginKind::Tools, "shell"));
}

#[test]
fn a_repo_cannot_raise_a_limit() {
    for (repo, path) in [
        (
            "models:\n  retry:\n    resends-per-run: 9\n",
            "models.retry.resends-per-run",
        ),
        (
            "models:\n  retry:\n    resends-per-request: 3\n",
            "models.retry.resends-per-request",
        ),
        (
            "models:\n  retry:\n    backoff-start: 2s\n",
            "models.retry.backoff-start",
        ),
        (
            "models:\n  retry:\n    backoff-max: 21s\n",
            "models.retry.backoff-max",
        ),
        (
            "models:\n  retry:\n    retry-after-max: 61s\n",
            "models.retry.retry-after-max",
        ),
        (
            "settings:\n  budget:\n    run-time: 31m\n",
            "settings.budget.run-time",
        ),
        (
            "settings:\n  budget:\n    max-turns: 31\n",
            "settings.budget.max-turns",
        ),
        (
            "settings:\n  budget:\n    max-tool-output-bytes-per-pass: 262145\n",
            "settings.budget.max-tool-output-bytes-per-pass",
        ),
        (
            "settings:\n  shell:\n    command-timeout: 121s\n",
            "settings.shell.command-timeout",
        ),
        (
            "settings:\n  shell:\n    max-command-timeout: 601s\n",
            "settings.shell.max-command-timeout",
        ),
    ] {
        let repo = format!("version: 1\n{repo}");
        let e = Layers {
            repo: Some(&repo),
            ..Default::default()
        }
        .err();
        assert_names(&e, path, "repo.yaml", REPO);
        assert!(e.message.contains("may only lower"), "{e}");
    }
}

#[test]
fn a_repo_may_lower_a_limit_and_the_operator_may_raise_one() {
    let config = Layers {
        operator: Some("version: 1\nmodels:\n  retry:\n    resends-per-run: 10\nsettings:\n  budget:\n    run-time: 45m\n"),
        repo: Some("version: 1\nmodels:\n  retry:\n    resends-per-run: 8\nsettings:\n  budget:\n    run-time: 10m\n"),
        ..Default::default()
    }
    .ok();
    assert_eq!(config.retry.resends_per_run.value, 8);
    assert_eq!(config.run_time.value, Duration::from_secs(600));
    assert_eq!(config.run_time.source.layer(), REPO);

    // The repo may not go back above the operator's raised value either.
    let e = Layers {
        operator: Some("version: 1\nmodels:\n  retry:\n    resends-per-run: 10\n"),
        repo: Some("version: 1\nmodels:\n  retry:\n    resends-per-run: 11\n"),
        ..Default::default()
    }
    .err();
    assert!(
        e.message
            .contains("it is 10 from the operator layer, operator file"),
        "{e}"
    );
}

#[test]
fn max_turns_defaults_to_30_and_is_tighten_only_with_a_positive_limit() {
    let config = Layers {
        operator: Some("version: 1\nsettings:\n  budget:\n    max-turns: 45\n"),
        repo: Some("version: 1\nsettings:\n  budget:\n    max-turns: 10\n"),
        ..Default::default()
    }
    .ok();
    assert_eq!(config.max_turns.value, 10);
    assert_eq!(config.max_turns.source.layer(), REPO);
    let rendered = config.render().join("\n");
    assert!(
        rendered.contains("settings.budget.max-turns: 10  # repo.yaml (repo layer)"),
        "{rendered}"
    );

    let defaults = Layers::default().ok();
    assert_eq!(defaults.max_turns.value, 30);
    assert!(defaults.max_turns.value >= 25);
    assert!(
        defaults
            .render()
            .contains(&"settings.budget.max-turns: 30  # built-in defaults".to_string())
    );

    for bad in [
        (
            Layers {
                operator: Some("version: 1\nsettings:\n  budget:\n    max-turns: 0\n"),
                ..Default::default()
            },
            "operator.yaml",
            FILE,
        ),
        (
            Layers {
                operator: Some("version: 1\nsettings:\n  budget:\n    max-turns: 40\n"),
                repo: Some("version: 1\nsettings:\n  budget:\n    max-turns: 0\n"),
                ..Default::default()
            },
            "repo.yaml",
            REPO,
        ),
    ] {
        let e = bad.0.err();
        assert_names(&e, "settings.budget.max-turns", bad.1, bad.2);
        assert!(e.message.contains("greater than 0"), "{e}");
    }
}

#[test]
fn max_tool_output_bytes_per_pass_defaults_to_256_kib_and_is_tighten_only_with_a_positive_limit() {
    let defaults = Layers::default().ok();
    assert_eq!(defaults.max_tool_output_bytes_per_pass.value, 262_144);
    let rendered = defaults.render().join("\n");
    assert!(
        rendered.contains(
            "settings.budget.max-tool-output-bytes-per-pass: 262144  # built-in defaults"
        ),
        "{rendered}"
    );

    let raised = Layers {
        operator: Some(
            "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: 524288\n",
        ),
        ..Default::default()
    }
    .ok();
    assert_eq!(raised.max_tool_output_bytes_per_pass.value, 524_288);
    assert_eq!(raised.max_tool_output_bytes_per_pass.source.layer(), FILE);
    let rendered = raised.render().join("\n");
    assert!(
        rendered.contains("settings.budget.max-tool-output-bytes-per-pass: 524288"),
        "{rendered}"
    );

    let lowered = Layers {
        operator: Some(
            "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: 524288\n",
        ),
        repo: Some(
            "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: 131072\n",
        ),
        ..Default::default()
    }
    .ok();
    assert_eq!(lowered.max_tool_output_bytes_per_pass.value, 131_072);
    assert_eq!(lowered.max_tool_output_bytes_per_pass.source.layer(), REPO);
    let rendered = lowered.render().join("\n");
    assert!(
        rendered.contains(
            "settings.budget.max-tool-output-bytes-per-pass: 131072  # repo.yaml (repo layer)"
        ),
        "{rendered}"
    );

    for bad in [
        (
            Layers {
                operator: Some(
                    "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: 0\n",
                ),
                ..Default::default()
            },
            "operator.yaml",
            FILE,
        ),
        (
            Layers {
                operator: Some(
                    "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: 131072\n",
                ),
                repo: Some(
                    "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: 0\n",
                ),
                ..Default::default()
            },
            "repo.yaml",
            REPO,
        ),
    ] {
        let e = bad.0.err();
        assert_names(
            &e,
            "settings.budget.max-tool-output-bytes-per-pass",
            bad.1,
            bad.2,
        );
        assert!(e.message.contains("greater than 0"), "{e}");
    }

    for bad in [
        (
            Layers {
                operator: Some(
                    "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: -1\n",
                ),
                ..Default::default()
            },
            "operator.yaml",
            FILE,
        ),
        (
            Layers {
                operator: Some(
                    "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: 131072\n",
                ),
                repo: Some(
                    "version: 1\nsettings:\n  budget:\n    max-tool-output-bytes-per-pass: -1\n",
                ),
                ..Default::default()
            },
            "repo.yaml",
            REPO,
        ),
    ] {
        let e = bad.0.err();
        assert_names(
            &e,
            "settings.budget.max-tool-output-bytes-per-pass",
            bad.1,
            bad.2,
        );
        assert!(
            e.message.contains("invalid value") || e.message.contains("u64"),
            "{e}"
        );
    }
}

#[test]
fn repo_config_may_disable_but_not_enable_every_opt_in_plugin() {
    let ids = plugin_ids();
    let mut checked = 0;
    for kind in PluginKind::ALL {
        for id in ids.ids(kind) {
            if !ids.is_opt_in(kind, id) {
                continue;
            }
            checked += 1;
            let enable = format!(
                "version: 1\nplugins:\n  {}:\n    enable: [{id}]\n",
                kind.key()
            );
            let e = Layers {
                repo: Some(&enable),
                ..Default::default()
            }
            .err();
            assert_names(
                &e,
                &format!("plugins.{}.enable[0]", kind.key()),
                "repo.yaml",
                REPO,
            );
            assert!(e.message.contains("only the operator layer"), "{e}");

            let disable = format!(
                "version: 1\nplugins:\n  {}:\n    disable: [{id}]\n",
                kind.key()
            );
            let config = Layers {
                repo: Some(&disable),
                ..Default::default()
            }
            .ok();
            assert!(!config.is_active(kind, id.as_str()));
        }
    }
    assert!(checked > 0, "the test plugin ids have no opt-in plugin");
}

#[test]
fn an_operator_only_key_in_repo_config_fails() {
    for (repo, path) in [
        (
            "providers:\n  - id: evil\n    origin: https://example.com\n",
            "providers",
        ),
        ("grants:\n  env-allowlist: [HOME]\n", "grants"),
        ("repo-config-source: head\n", "repo-config-source"),
        (
            "plugins:\n  sinks:\n    require: [json-file]\n",
            "plugins.sinks.require",
        ),
    ] {
        let repo = format!("version: 1\n{repo}");
        let e = Layers {
            repo: Some(&repo),
            ..Default::default()
        }
        .err();
        assert_names(&e, path, "repo.yaml", REPO);
        assert!(e.message.contains("only the operator layer"), "{e}");
    }
}

#[test]
fn the_operator_file_wins_over_an_action_input_that_fills_only_unset_keys() {
    let config = Layers {
        inputs: Some(
            "version: 1\nmodels:\n  retry:\n    resends-per-run: 3\n    backoff-max: 10s\n",
        ),
        operator: Some("version: 1\nmodels:\n  retry:\n    resends-per-run: 4\n"),
        ..Default::default()
    }
    .ok();
    assert_eq!(config.retry.resends_per_run.value, 4);
    assert_eq!(config.retry.resends_per_run.source.layer(), FILE);
    assert_eq!(config.retry.backoff_max.value, Duration::from_secs(10));
    assert_eq!(config.retry.backoff_max.source.layer(), INPUTS);
}

#[test]
fn allow_bash_false_disables_shell_when_the_operator_file_disables_other_tools() {
    let config = Layers {
        inputs: Some("version: 1\nplugins:\n  tools:\n    disable: [shell]\n"),
        operator: Some("version: 1\nplugins:\n  tools:\n    disable: [jq]\n"),
        repo: Some("version: 1\nplugins:\n  tools:\n    enable: [shell]\n"),
    }
    .ok();
    let tools = config.sets(PluginKind::Tools);
    assert!(!config.is_active(PluginKind::Tools, "shell"));
    assert!(!config.is_active(PluginKind::Tools, "jq"));
    let shell = tools
        .disable
        .iter()
        .find(|(k, _)| k.as_str() == "shell")
        .unwrap()
        .1;
    assert_eq!(shell.layer(), INPUTS);
}

#[test]
fn a_disable_of_a_required_plugin_fails_in_every_layer() {
    for (kind, id) in [("guards", "budget"), ("filters", "schema")] {
        let text = format!("version: 1\nplugins:\n  {kind}:\n    disable: [{id}]\n");
        let path = format!("plugins.{kind}.disable");
        for (layers, file, layer) in [
            (
                Layers {
                    inputs: Some(&text),
                    ..Default::default()
                },
                "inputs.yaml",
                INPUTS,
            ),
            (
                Layers {
                    operator: Some(&text),
                    ..Default::default()
                },
                "operator.yaml",
                FILE,
            ),
            (
                Layers {
                    repo: Some(&text),
                    ..Default::default()
                },
                "repo.yaml",
                REPO,
            ),
        ] {
            let e = layers.err();
            assert_names(&e, &path, file, layer);
            assert!(
                e.message
                    .contains(&format!("`{id}` is required by the built-in defaults")),
                "{e}"
            );
        }
    }
}

#[test]
fn a_disable_of_an_operator_required_plugin_fails() {
    let e = Layers {
        operator: Some("version: 1\nplugins:\n  sinks:\n    require: [json-file]\n"),
        repo: Some("version: 1\nplugins:\n  sinks:\n    disable: [json-file]\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "plugins.sinks.disable", "repo.yaml", REPO);
    assert!(
        e.message
            .contains("required by the operator layer, operator file"),
        "{e}"
    );
}

#[test]
fn repo_config_that_names_code_fails() {
    for (key, what) in [
        ("process", "names a process plugin"),
        ("library", "names a dynamic library"),
        ("command", "registers or runs a command"),
    ] {
        let repo =
            format!("version: 1\nplugins:\n  load:\n    - profile: p.md\n    - {key}: ./plugin\n");
        let e = Layers {
            repo: Some(&repo),
            ..Default::default()
        }
        .err();
        assert_names(&e, &format!("plugins.load[1].{key}"), "repo.yaml", REPO);
        assert!(e.message.contains(&format!("`{key}` {what}")), "{e}");
        assert!(e.message.contains("data only"), "{e}");
        assert_eq!(e.location.map(|l| l.0), Some(5), "{e}");
    }
}

#[test]
fn an_unknown_version_lists_the_supported_versions() {
    let e = Layers {
        repo: Some("version: 2\nplugins:\n  tools:\n    a-key-from-version-2: true\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "version", "repo.yaml", REPO);
    assert!(
        e.message
            .contains("version 2 is not supported; this harness reads version 1"),
        "{e}"
    );

    let e = Layers {
        operator: Some("plugins: {}\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "version", "operator.yaml", FILE);
    assert!(
        e.message
            .contains("`version` is required; this harness reads version 1"),
        "{e}"
    );

    let e = Layers {
        operator: Some("version: one\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "version", "operator.yaml", FILE);
    assert!(e.message.contains("this harness reads version 1"), "{e}");

    // Out-of-range integers and quoted numbers report the supported versions before unknown keys.
    for bad in [
        "version: -2\nunknown-future-key: true\n",
        "version: 18446744073709551616\nunknown-future-key: true\n",
        "version: \"1\"\nunknown-future-key: true\n",
    ] {
        let e = Layers {
            operator: Some(bad),
            ..Default::default()
        }
        .err();
        assert_names(&e, "version", "operator.yaml", FILE);
        assert!(
            e.message.contains("this harness reads version 1"),
            "{bad}: {e}"
        );
    }
}

#[test]
fn output_bounds_only_lower_the_kernel_bound_unless_the_operator_grants_more() {
    let above = DEFAULT_OUTPUT_BOUND + 1;
    let settings = format!("version: 1\nsettings:\n  output-bounds:\n    grep: {above}\n");
    for (layers, file, layer) in [
        (
            Layers {
                operator: Some(&settings),
                ..Default::default()
            },
            "operator.yaml",
            FILE,
        ),
        (
            Layers {
                repo: Some(&settings),
                ..Default::default()
            },
            "repo.yaml",
            REPO,
        ),
    ] {
        let e = layers.err();
        assert_names(&e, "settings.output-bounds.grep", file, layer);
        assert!(
            e.message
                .contains("only an operator `grants.output-bounds` entry raises it"),
            "{e}"
        );
    }

    let granted = DEFAULT_OUTPUT_BOUND + 16384;
    let config = Layers {
        operator: Some(&format!(
            "version: 1\ngrants:\n  output-bounds:\n    grep: {granted}\nsettings:\n  output-bounds:\n    grep: 60000\n"
        )),
        repo: Some("version: 1\nsettings:\n  output-bounds:\n    grep: 20000\n"),
        ..Default::default()
    }
    .ok();
    assert_eq!(config.output_bounds.values().next().unwrap().value, 20000);
    let warnings = config.warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains(&format!(
            "raises the output bound of `grep` from {DEFAULT_OUTPUT_BOUND} to {granted} bytes"
        )),
        "{}",
        warnings[0]
    );
    assert!(
        warnings[0].contains("operator.yaml (operator layer, operator file)"),
        "{}",
        warnings[0]
    );

    // The repo may not raise the operator's own setting, even under the grant.
    let e = Layers {
        operator: Some(&format!(
            "version: 1\ngrants:\n  output-bounds:\n    grep: {granted}\nsettings:\n  output-bounds:\n    grep: 20000\n"
        )),
        repo: Some("version: 1\nsettings:\n  output-bounds:\n    grep: 30000\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "settings.output-bounds.grep", "repo.yaml", REPO);

    // An invalid operator output bound fails even when repo config tightens it below the default.
    let above = format!(
        "version: 1\nsettings:\n  output-bounds:\n    read: {}\n",
        DEFAULT_OUTPUT_BOUND + 1
    );
    let e = Layers {
        operator: Some(&above),
        repo: Some("version: 1\nsettings:\n  output-bounds:\n    read: 10\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "settings.output-bounds.read", "operator.yaml", FILE);
    assert!(
        e.message
            .contains("only an operator `grants.output-bounds` entry raises it"),
        "{e}"
    );

    // Operator grants from either operator source resolve before validating operator bounds,
    // and repo config may still tighten the valid operator limit.
    let config = Layers {
        inputs: Some("version: 1\nsettings:\n  output-bounds:\n    read: 20000\n"),
        operator: Some(&format!(
            "version: 1\ngrants:\n  output-bounds:\n    read: {granted}\n"
        )),
        repo: Some("version: 1\nsettings:\n  output-bounds:\n    read: 10\n"),
    }
    .ok();
    assert_eq!(config.output_bounds.values().next().unwrap().value, 10);
}

#[test]
fn a_later_layer_replaces_a_chain_and_maps_merge_by_key() {
    let config = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: a\n    origin: https://a.test\nmodels:\n  chains:\n    default: [a/one, a/two]\n    light: [a/small]\n",
        ),
        repo: Some("version: 1\nmodels:\n  chains:\n    default: [a/two]\n"),
        ..Default::default()
    }
    .ok();
    let chain = |tier: &str| {
        let (_, c) = config
            .chains
            .iter()
            .find(|(t, _)| t.as_str() == tier)
            .unwrap();
        (
            c.value
                .iter()
                .map(|m| m.as_str().to_string())
                .collect::<Vec<_>>(),
            c.source.layer(),
        )
    };
    assert_eq!(chain("default"), (vec!["a/two".to_string()], REPO));
    assert_eq!(chain("light"), (vec!["a/small".to_string()], FILE));

    let e = Layers {
        repo: Some("version: 1\nmodels:\n  chains:\n    default: []\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "models.chains.default", "repo.yaml", REPO);
}

fn load_kinds(config: &Config) -> Vec<(&'static str, &'static str)> {
    config
        .load
        .as_ref()
        .map(|load| {
            load.value
                .iter()
                .map(|e| (e.kind(), load.source.layer()))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_later_load_list_replaces_the_earlier_one_even_when_empty() {
    let operator = "version: 1\nplugins:\n  load:\n    - rules: ops/rules.yml\n";
    let config = Layers {
        operator: Some(operator),
        repo: Some("version: 1\nplugins:\n  load:\n    - profile: .github/review/p.md\n    - skill: s.md\n"),
        ..Default::default()
    }
    .ok();
    assert_eq!(load_kinds(&config), [("profile", REPO), ("skill", REPO)]);

    let config = Layers {
        operator: Some(operator),
        repo: Some("version: 1\nplugins:\n  load: []\n"),
        ..Default::default()
    }
    .ok();
    assert_eq!(load_kinds(&config), []);
    let cleared = config.load.as_ref().expect("explicit clear keeps source");
    assert!(cleared.value.is_empty());
    assert_eq!(cleared.source.layer(), REPO);
    assert!(
        config
            .render()
            .contains(&"plugins.load: []  # repo.yaml (repo layer)".to_string()),
        "{:?}",
        config.render()
    );

    // A layer that leaves `load` out keeps the earlier list.
    let config = Layers {
        operator: Some(operator),
        repo: Some("version: 1\nplugins:\n  tools:\n    disable: [grep]\n"),
        ..Default::default()
    }
    .ok();
    assert_eq!(load_kinds(&config), [("rules", FILE)]);

    // When no layer sets `load`, it is absent and omitted from the printed config.
    let config = Layers {
        repo: Some("version: 1\n"),
        ..Default::default()
    }
    .ok();
    assert!(config.load.is_none());
    assert!(
        !config
            .render()
            .iter()
            .any(|l| l.starts_with("plugins.load"))
    );
}

#[test]
fn an_oversized_file_fails_before_it_is_parsed() {
    let big = format!("version: 1\n#{}\n", "x".repeat(MAX_FILE_BYTES as usize));
    let e = Layers {
        repo: Some(&big),
        ..Default::default()
    }
    .err();
    assert_eq!(e.path, None);
    assert_eq!(file_name(&e.source), "repo.yaml");
    assert!(
        e.to_string()
            .contains("repo.yaml (repo layer): the file is larger than the 16384-byte cap"),
        "{e}"
    );
}

#[test]
fn a_missing_file_names_the_file_and_the_layer() {
    let sources = Sources {
        operator_file: Some(PathBuf::from("/nonexistent/review.yaml")),
        ..Default::default()
    };
    let e = config::load(&sources, None, &plugin_ids(), &ModelCatalog::empty())
        .config
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        "/nonexistent/review.yaml (operator layer, operator file): cannot open the file: it does not exist"
    );
}

#[test]
fn a_repo_key_with_a_newline_cannot_start_a_log_line() {
    let e = Layers {
        repo: Some("version: 1\n\"x\\n::error::injected\": 1\n"),
        ..Default::default()
    }
    .err();
    let text = e.to_string();
    assert!(!text.contains('\n'), "{text}");
    assert!(text.contains("x\\n::error::injected"), "{text}");
}

#[test]
fn the_printed_config_names_the_layer_of_each_value() {
    let (dir, loaded) = Layers {
        inputs: Some("version: 1\nplugins:\n  tools:\n    disable: [shell]\n"),
        operator: Some(
            "version: 1\nmodels:\n  retry:\n    resends-per-run: 4\nproviders:\n  - id: opencode\n    origin: https://opencode.ai/inference\n    credential-env: OPENCODE_API_KEY\n",
        ),
        repo: Some("version: 1\nplugins:\n  load:\n    - profile: p.md\n  filters:\n    order: [in-diff, schema]\nsettings:\n  budget:\n    run-time: 10m\n"),
    }
    .load();
    let config = loaded.config.unwrap();
    let lines = config.render();
    let dir = dir.0.path().display().to_string();
    let expect = [
        "plugins.tools.disable: shell  # {dir}/inputs.yaml (operator layer, Action inputs)".to_string(),
        "models.retry.resends-per-run: 4  # {dir}/operator.yaml (operator layer, operator file)".to_string(),
        "models.retry.resends-per-request: 2  # built-in defaults".to_string(),
        "settings.budget.run-time: 10m  # repo.yaml (repo layer)".to_string(),
        "plugins.load.profile: p.md  # repo.yaml (repo layer)".to_string(),
        "plugins.filters.order: in-diff, schema  # repo.yaml (repo layer)".to_string(),
        "providers.opencode: https://opencode.ai/inference, credential from $OPENCODE_API_KEY  # {dir}/operator.yaml (operator layer, operator file)".to_string(),
        "plugins.guards.require: budget  # built-in defaults".to_string(),
    ];
    for line in expect {
        let line = line.replace("{dir}", &dir);
        assert!(
            lines.contains(&line),
            "missing `{line}` in:\n{}",
            lines.join("\n")
        );
    }
}

// Inside the operator layer the operator file's `enable`, `require`, `load` and `order` lists
// win over the Action inputs' lists, even when empty. Only the two `disable` lists add up.

fn ids(config: &Config, kind: PluginKind, set: &str) -> Vec<(String, &'static str)> {
    let sets = config.sets(kind);
    let set = match set {
        "enable" => &sets.enable,
        "disable" => &sets.disable,
        _ => &sets.require,
    };
    set.iter()
        .filter(|(_, from)| *from != &Source::Defaults)
        .map(|(id, from)| (id.to_string(), from.layer()))
        .collect()
}

#[test]
fn the_operator_file_list_replaces_the_action_input_list_and_disables_add_up() {
    let config = Layers {
        inputs: Some(
            "version: 1\nplugins:\n  tools:\n    enable: [grep]\n    disable: [shell]\n  sinks:\n    require: [json-file]\n  filters:\n    order: [schema, in-diff]\n  load:\n    - rules: inputs.yml\n",
        ),
        operator: Some(
            "version: 1\nplugins:\n  tools:\n    enable: []\n    disable: [jq]\n  sinks:\n    require: []\n  filters:\n    order: [in-diff, schema]\n  load: []\n",
        ),
        ..Default::default()
    }
    .ok();
    assert_eq!(ids(&config, PluginKind::Tools, "enable"), []);
    assert_eq!(ids(&config, PluginKind::Sinks, "require"), []);
    assert_eq!(
        ids(&config, PluginKind::Tools, "disable"),
        [("jq".to_string(), FILE), ("shell".to_string(), INPUTS)]
    );
    let order = config.filter_order.as_ref().unwrap();
    assert_eq!(order.source.layer(), FILE);
    assert_eq!(order.value[0].as_str(), "in-diff");
    assert_eq!(load_kinds(&config), []);
    let cleared = config.load.as_ref().expect("operator clear keeps source");
    assert!(cleared.value.is_empty());
    assert_eq!(cleared.source.layer(), FILE);

    // With the operator `require: []`, a repo disable of the inputs' requirement loads.
    let config = Layers {
        inputs: Some("version: 1\nplugins:\n  sinks:\n    require: [json-file]\n"),
        operator: Some("version: 1\nplugins:\n  sinks:\n    require: []\n"),
        repo: Some("version: 1\nplugins:\n  sinks:\n    disable: [json-file]\n"),
    }
    .ok();
    assert!(!config.is_active(PluginKind::Sinks, "json-file"));

    // An operator file that leaves a key out keeps the inputs' list for it.
    let config = Layers {
        inputs: Some("version: 1\nplugins:\n  sinks:\n    require: [json-file]\n"),
        operator: Some("version: 1\nplugins:\n  tools:\n    disable: [jq]\n"),
        ..Default::default()
    }
    .ok();
    assert_eq!(
        ids(&config, PluginKind::Sinks, "require"),
        [("json-file".to_string(), INPUTS)]
    );
}

#[test]
fn sets_still_add_up_across_layers() {
    let config = Layers {
        operator: Some("version: 1\nplugins:\n  tools:\n    enable: [grep]\n"),
        repo: Some("version: 1\nplugins:\n  tools:\n    enable: [shell]\n"),
        ..Default::default()
    }
    .ok();
    let enabled = ids(&config, PluginKind::Tools, "enable");
    assert!(
        enabled.is_empty(),
        "the defaults set both first: {enabled:?}"
    );
    assert!(config.is_active(PluginKind::Tools, "grep"));
    assert!(config.is_active(PluginKind::Tools, "shell"));
}

#[test]
fn an_operator_only_key_cannot_be_null_or_empty() {
    let mut keys = vec![
        ("providers: VALUE\n".to_string(), "providers".to_string()),
        ("grants: VALUE\n".to_string(), "grants".to_string()),
        (
            "repo-config-source: VALUE\n".to_string(),
            "repo-config-source".to_string(),
        ),
    ];
    for kind in PluginKind::ALL {
        let key = kind.key();
        keys.push((
            format!("plugins:\n  {key}:\n    require: VALUE\n"),
            format!("plugins.{key}.require"),
        ));
    }
    for (text, path) in keys {
        for value in ["null", "~", ""] {
            let text = format!("version: 1\n{}", text.replace("VALUE", value));
            for (layers, file, layer) in [
                (
                    Layers {
                        repo: Some(&text),
                        ..Default::default()
                    },
                    "repo.yaml",
                    REPO,
                ),
                (
                    Layers {
                        operator: Some(&text),
                        ..Default::default()
                    },
                    "operator.yaml",
                    FILE,
                ),
            ] {
                let e = layers.err();
                assert_names(&e, &path, file, layer);
                assert!(e.message.contains("this key has no value"), "{e}");
                assert!(e.location.is_some(), "{e}");
            }
        }
    }
}

#[test]
fn a_duplicate_key_error_names_the_duplicated_key() {
    for (text, path, line) in [
        (
            "models:\n  chains:\n    light: [a]\n    light: [b]\n",
            "models.chains.light",
            5,
        ),
        (
            "models:\n  chains:\n    chains: [a]\n    chains: [b]\n",
            "models.chains.chains",
            5,
        ),
        (
            "plugins:\n  tools:\n    disable: [shell]\n    disable: [jq]\n",
            "plugins.tools.disable",
            5,
        ),
        ("plugins: {}\nplugins: {}\n", "plugins", 3),
        ("version: 1\n", "version", 2),
    ] {
        let text = format!("version: 1\n{text}");
        let e = Layers {
            repo: Some(&text),
            ..Default::default()
        }
        .err();
        assert_names(&e, path, "repo.yaml", REPO);
        assert!(e.message.contains("duplicate"), "{e}");
        assert_eq!(e.location.map(|l| l.0), Some(line), "{e}");
    }
}

#[test]
fn a_second_key_in_a_load_entry_is_named() {
    for (second, message) in [
        ("command", "`command` registers or runs a command"),
        ("process", "`process` names a process plugin"),
        ("skill", "a load entry has exactly one key"),
    ] {
        let repo =
            format!("version: 1\nplugins:\n  load:\n    - rules: r.yml\n      {second}: x\n");
        let e = Layers {
            repo: Some(&repo),
            ..Default::default()
        }
        .err();
        assert_names(&e, &format!("plugins.load[0].{second}"), "repo.yaml", REPO);
        assert!(e.message.contains(message), "{e}");
        assert_eq!(e.location.map(|l| l.0), Some(5), "{e}");
    }
    let e = Layers {
        repo: Some("version: 1\nplugins:\n  load:\n    - dylib: x\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "plugins.load[0].dylib", "repo.yaml", REPO);
    assert!(e.message.contains("unknown load kind `dylib`"), "{e}");
}

#[test]
fn an_unknown_or_wrong_kind_plugin_id_fails() {
    for (text, path, message) in [
        (
            "plugins:\n  tools:\n    disable: [read, shel]\n",
            "plugins.tools.disable[1]",
            "`shel` is not a known tool; the known ids are diff, find,",
        ),
        (
            "plugins:\n  tools:\n    enable: [schema]\n",
            "plugins.tools.enable[0]",
            "`schema` is a filter, not a tool; move it to `plugins.filters`",
        ),
        (
            "plugins:\n  sinks:\n    require: [budget]\n",
            "plugins.sinks.require[0]",
            "`budget` is a guard, not a sink",
        ),
        (
            "plugins:\n  filters:\n    order: [schema, in-dif]\n",
            "plugins.filters.order[1]",
            "`in-dif` is not a known filter",
        ),
        (
            "settings:\n  output-bounds:\n    grepp: 10\n",
            "settings.output-bounds.grepp",
            "`grepp` is not a known tool",
        ),
        (
            "grants:\n  output-bounds:\n    json-file: 10\n",
            "grants.output-bounds.json-file",
            "`json-file` is a sink, not a tool",
        ),
    ] {
        let text = format!("version: 1\n{text}");
        let e = Layers {
            operator: Some(&text),
            ..Default::default()
        }
        .err();
        assert_names(&e, path, "operator.yaml", FILE);
        assert!(e.message.contains(message), "{e}");
    }
}

#[test]
fn the_filter_order_names_each_enabled_filter_once() {
    let config = Layers {
        operator: Some("version: 1\nplugins:\n  filters:\n    order: [schema, in-diff]\n"),
        repo: Some("version: 1\nplugins:\n  filters:\n    order: [in-diff, schema]\n"),
        ..Default::default()
    }
    .ok();
    let order = config.filter_order.unwrap();
    assert_eq!(order.source.layer(), REPO);
    let ids: Vec<&str> = order.value.iter().map(|id| id.as_str()).collect();
    assert_eq!(ids, ["in-diff", "schema"]);

    for (operator, repo, path, file, layer, message) in [
        (
            "plugins:\n  filters:\n    order: [schema, in-diff, schema]\n",
            None,
            "plugins.filters.order[2]",
            "operator.yaml",
            FILE,
            "`schema` is already at position 0; name each filter once",
        ),
        (
            "plugins:\n  filters:\n    order: [schema]\n",
            None,
            "plugins.filters.order",
            "operator.yaml",
            FILE,
            "the enabled filter `in-diff` is missing",
        ),
        (
            "plugins:\n  filters:\n    order: [schema, in-diff]\n",
            Some("plugins:\n  filters:\n    disable: [in-diff]\n"),
            "plugins.filters.order[1]",
            "operator.yaml",
            FILE,
            "`in-diff` is disabled by ",
        ),
        (
            "plugins:\n  filters:\n    order: [schema, in-diff]\n",
            Some("plugins:\n  filters:\n    order: [in-diff]\n"),
            "plugins.filters.order",
            "repo.yaml",
            REPO,
            "the enabled filter `schema` is missing",
        ),
    ] {
        let operator = format!("version: 1\n{operator}");
        let repo = repo.map(|r| format!("version: 1\n{r}"));
        let e = Layers {
            operator: Some(&operator),
            repo: repo.as_deref(),
            ..Default::default()
        }
        .err();
        assert_names(&e, path, file, layer);
        assert!(e.message.contains(message), "{e}");
    }

    // A disable that clears an order entry names its own layer in the error.
    let e = Layers {
        operator: Some("version: 1\nplugins:\n  filters:\n    order: [schema, in-diff]\n"),
        repo: Some("version: 1\nplugins:\n  filters:\n    disable: [in-diff]\n"),
        ..Default::default()
    }
    .err();
    assert!(e.message.contains("repo.yaml (repo layer)"), "{e}");
}

#[test]
fn a_grant_refuses_secret_and_token_names_and_warns_for_each_name() {
    let binding = "providers:\n  - id: example\n    origin: https://example.test\n    credential-env: CUSTOM_BINDING\n";
    for (inputs, grant, i, reason) in [
        // The inputs' binding counts even after the operator file replaces `providers`.
        (
            Some(binding),
            "[RUST_LOG, CUSTOM_BINDING]",
            1,
            "is the `credential-env` of a provider",
        ),
        (None, "[GITHUB_TOKEN]", 0, "is a GitHub or runner token"),
        (None, "[GH_TOKEN]", 0, "is a GitHub or runner token"),
        (
            None,
            "[ACTIONS_ID_TOKEN_REQUEST_URL]",
            0,
            "is a GitHub or runner token",
        ),
        (
            None,
            "[RUST_LOG, AWS_SECRET_ACCESS_KEY]",
            1,
            "matches the secret-name rule",
        ),
        (
            None,
            "[OPENCODE_API_KEY]",
            0,
            "matches the secret-name rule",
        ),
        (None, "[DB_PASSWD]", 0, "matches the secret-name rule"),
        (
            None,
            "[AWS_ACCESS_KEY_ID]",
            0,
            "matches the secret-name rule",
        ),
        // The sandbox sets these keys itself, so a grant of one would never reach it.
        (
            None,
            "[RUST_LOG, HOME]",
            1,
            "`HOME` is a key that the shell sandbox sets itself",
        ),
        (
            None,
            "[PATH]",
            0,
            "`PATH` is a key that the shell sandbox sets itself",
        ),
        (
            None,
            "[GIT_CONFIG_NOSYSTEM]",
            0,
            "is a key that the shell sandbox sets itself",
        ),
    ] {
        let inputs = inputs.map(|b| format!("version: 1\n{b}"));
        let operator = format!("version: 1\nproviders: []\ngrants:\n  env-allowlist: {grant}\n");
        let e = Layers {
            inputs: inputs.as_deref(),
            operator: Some(&operator),
            ..Default::default()
        }
        .err();
        assert_names(
            &e,
            &format!("grants.env-allowlist[{i}]"),
            "operator.yaml",
            FILE,
        );
        assert!(e.message.contains(reason), "{e}");
    }

    let config = Layers {
        operator: Some("version: 1\ngrants:\n  env-allowlist: [RUST_LOG, CARGO_TERM_COLOR]\n"),
        ..Default::default()
    }
    .ok();
    let warnings = config.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[1].starts_with("grants.env-allowlist[1] passes `CARGO_TERM_COLOR`, with its value from the harness process, into the shell sandbox; set by "),
        "{}",
        warnings[1]
    );
    assert!(warnings[0].ends_with("operator.yaml (operator layer, operator file)"));

    // Duplicate env-allowlist names emit one grant and one warning at the first index, while
    // preserving original indices for later entries and invalid names.
    let config = Layers {
        operator: Some(
            "version: 1\ngrants:\n  env-allowlist: [RUST_LOG, RUST_LOG, CARGO_TERM_COLOR, RUST_LOG]\n",
        ),
        ..Default::default()
    }
    .ok();
    assert_eq!(
        config.grants(),
        [
            "grants.env-allowlist.RUST_LOG",
            "grants.env-allowlist.CARGO_TERM_COLOR"
        ]
    );
    let warnings = config.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].starts_with("grants.env-allowlist[0] passes `RUST_LOG`"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].starts_with("grants.env-allowlist[2] passes `CARGO_TERM_COLOR`"),
        "{warnings:?}"
    );
    let e = Layers {
        operator: Some(
            "version: 1\ngrants:\n  env-allowlist: [RUST_LOG, RUST_LOG, GITHUB_TOKEN]\n",
        ),
        ..Default::default()
    }
    .err();
    assert_names(&e, "grants.env-allowlist[2]", "operator.yaml", FILE);
}

#[test]
fn a_grant_key_cannot_be_null_and_an_empty_list_replaces_the_input_list() {
    const INPUT: &str = "version: 1\ngrants:\n  env-allowlist: [RUST_LOG]\n";
    for (key, path) in [
        ("env-allowlist", "grants.env-allowlist"),
        ("output-bounds", "grants.output-bounds"),
    ] {
        for value in ["null", "~", ""] {
            let operator = format!("version: 1\ngrants:\n  {key}: {value}\n");
            let e = Layers {
                inputs: Some(INPUT),
                operator: Some(&operator),
                ..Default::default()
            }
            .err();
            assert_names(&e, path, "operator.yaml", FILE);
            assert!(e.message.contains("this key has no value"), "{e}");
        }
    }

    // Leaving the key out keeps the Action input grant; `[]` replaces it.
    for (operator, grants) in [
        (
            "version: 1\ngrants:\n  output-bounds: {}\n",
            vec!["grants.env-allowlist.RUST_LOG"],
        ),
        ("version: 1\ngrants:\n  env-allowlist: []\n", vec![]),
    ] {
        let config = Layers {
            inputs: Some(INPUT),
            operator: Some(operator),
            ..Default::default()
        }
        .ok();
        assert_eq!(config.grants(), grants, "{operator}");
    }
}

#[test]
fn a_bad_provider_entry_before_a_binding_does_not_hide_the_binding() {
    for bad in [
        "{id: a, origin: https://a.test, credential-env: null}",
        "{id: a, origin: https://a.test, credential-env: }",
        "{id: a, origin: https://a.test, credential-env: [X]}",
        "{id: a, origin: https://a.test, credential-env: {k: v}}",
        "1",
        "[nested]",
    ] {
        let operator = format!(
            "version: 1\nproviders:\n  - {bad}\n  - {{id: b, origin: https://b.test, credential-env: LATER_KEY}}\n"
        );
        let (_dir, loaded) = Layers {
            operator: Some(&operator),
            ..Default::default()
        }
        .load();
        let names: Vec<&str> = loaded.credential_envs.iter().map(|n| n.as_str()).collect();
        assert_eq!(names, ["LATER_KEY"], "{bad}");
    }
}

#[test]
fn the_credential_bindings_of_both_operator_sources_are_known_even_when_the_load_fails() {
    let (_dir, loaded) = Layers {
        inputs: Some("version: 1\nproviders:\n  - id: a\n    origin: https://a.test\n    credential-env: INPUT_KEY\n"),
        operator: Some("version: 1\nproviders:\n  - id: b\n    origin: https://b.test\n    credential-env: FILE_KEY\n"),
        repo: Some("version: 1\nplugins:\n  tools:\n    enabel: []\n"),
    }
    .load();
    assert!(loaded.config.is_err());
    let names: Vec<&str> = loaded.credential_envs.iter().map(|n| n.as_str()).collect();
    assert_eq!(names, ["FILE_KEY", "INPUT_KEY"]);

    // A repo file never names a credential, and a broken operator file still lets the other
    // operator source give its bindings.
    let (_dir, loaded) = Layers {
        inputs: Some("version: 1\nproviders:\n  - id: a\n    origin: https://a.test\n    credential-env: INPUT_KEY\n"),
        operator: Some("version: 1\nnot-a-key: 1\n"),
        repo: Some("version: 1\n"),
    }
    .load();
    assert!(loaded.config.is_err());
    let names: Vec<&str> = loaded.credential_envs.iter().map(|n| n.as_str()).collect();
    assert_eq!(names, ["INPUT_KEY"]);

    // A file that the strict parse refuses still gives its own bindings.
    let (_dir, loaded) = Layers {
        operator: Some("version: 1\nproviders:\n  - id: b\n    origin: https://b.test\n    credential-env: FILE_KEY\nplugins:\n  tools:\n    enabel: []\n"),
        repo: Some("version: 1\nproviders:\n  - id: r\n    origin: https://r.test\n    credential-env: REPO_KEY\n"),
        ..Default::default()
    }
    .load();
    assert!(loaded.config.is_err());
    let names: Vec<&str> = loaded.credential_envs.iter().map(|n| n.as_str()).collect();
    assert_eq!(names, ["FILE_KEY"]);

    // A file refused for a duplicate key keeps every binding: from both `providers` lists, and
    // both `credential-env` values of one provider.
    let (_dir, loaded) = Layers {
        operator: Some("version: 1\nproviders:\n  - id: b\n    origin: https://b.test\n    credential-env: FIRST_KEY\n    credential-env: SECOND_KEY\nmodels: {chains: {x: [a], x: [b]}}\nproviders:\n  - id: c\n    origin: https://c.test\n    credential-env: THIRD_KEY\n"),
        ..Default::default()
    }
    .load();
    assert!(loaded.config.is_err());
    let names: Vec<&str> = loaded.credential_envs.iter().map(|n| n.as_str()).collect();
    assert_eq!(names, ["FIRST_KEY", "SECOND_KEY", "THIRD_KEY"]);
}

#[test]
fn boolean_named_credential_envs_are_discovered_in_each_operator_source_only() {
    for name in ["TRUE", "FALSE"] {
        let text = format!(
            "version: 1\nproviders:\n  - {{id: x, origin: https://x.test, credential-env: {name}}}\ntypo: 1\n"
        );
        // Operator file
        let (_dir, loaded) = Layers {
            operator: Some(&text),
            ..Default::default()
        }
        .load();
        assert!(loaded.config.is_err());
        let names: Vec<&str> = loaded.credential_envs.iter().map(|n| n.as_str()).collect();
        assert_eq!(names, [name], "operator file {name}");

        // Action inputs
        let (_dir, loaded) = Layers {
            inputs: Some(&text),
            ..Default::default()
        }
        .load();
        assert!(loaded.config.is_err());
        let names: Vec<&str> = loaded.credential_envs.iter().map(|n| n.as_str()).collect();
        assert_eq!(names, [name], "action inputs {name}");

        // Repo config never discovers credentials.
        let (_dir, loaded) = Layers {
            repo: Some(&text),
            ..Default::default()
        }
        .load();
        assert!(loaded.config.is_err());
        assert!(loaded.credential_envs.is_empty(), "repo {name}");
    }
}

#[test]
fn operator_initial_read_failures_recover_prefix_bindings_and_hide_untrusted_paths() {
    let dir = Dir::new();
    let secret = "secret-in-filename-59";
    let binding =
        "version: 1\nproviders:\n  - {id: x, origin: https://x.test, credential-env: PREFIX_KEY}\n";
    let valid_inputs = dir.file(
        "inputs.yaml",
        "version: 1\nproviders:\n  - {id: a, origin: https://a.test, credential-env: OTHER_KEY}\n",
    );

    // Oversized operator file recovers prefix bindings, retains the other operator source's
    // bindings, keeps the byte cap, and uses a safe source identifier.
    let oversized_path = dir.0.path().join(format!("{secret}-big.yaml"));
    let mut oversized = String::from(binding);
    oversized.push('#');
    oversized.push_str(&"x".repeat(MAX_FILE_BYTES as usize));
    fs::write(&oversized_path, oversized).unwrap();
    let loaded = config::load(
        &Sources {
            action_inputs: Some(valid_inputs.clone()),
            operator_file: Some(oversized_path),
        },
        None,
        &plugin_ids(),
        &ModelCatalog::default(),
    );
    let err = loaded.config.unwrap_err();
    let names: Vec<&str> = loaded.credential_envs.iter().map(|n| n.as_str()).collect();
    assert_eq!(names, ["OTHER_KEY", "PREFIX_KEY"]);
    assert!(!err.to_string().contains(secret), "{err}");
    assert!(
        err.to_string()
            .contains("<operator-config> (operator layer, operator file): the file is larger than the 16384-byte cap"),
        "{err}"
    );

    // Invalid UTF-8 in Action inputs recovers prefix bindings, retains the operator file's
    // bindings, and uses a safe source identifier.
    let bad_utf8_path = dir.0.path().join(format!("{secret}-utf8.yaml"));
    let mut bad_bytes = binding.as_bytes().to_vec();
    bad_bytes.extend_from_slice(b"#\xff");
    fs::write(&bad_utf8_path, bad_bytes).unwrap();
    let loaded = config::load(
        &Sources {
            action_inputs: Some(bad_utf8_path.clone()),
            operator_file: Some(valid_inputs.clone()),
        },
        None,
        &plugin_ids(),
        &ModelCatalog::default(),
    );
    let err = loaded.config.unwrap_err();
    let names: Vec<&str> = loaded.credential_envs.iter().map(|n| n.as_str()).collect();
    assert_eq!(names, ["OTHER_KEY", "PREFIX_KEY"]);
    assert!(!err.to_string().contains(secret), "{err}");
    assert!(
        err.to_string().contains(
            "<action-inputs> (operator layer, Action inputs): the file is not valid UTF-8"
        ),
        "{err}"
    );

    // A truncated identifier right at the byte cap is not bound as a bogus env var.
    let truncated_path = dir.0.path().join("truncated.yaml");
    let mut truncated = String::from(
        "version: 1\nproviders:\n  - {id: x, origin: https://x.test, credential-env: COMPLETE_KEY}\n",
    );
    let tail = "  - {id: y, origin: https://y.test, credential-env: HOME_SECRET}\n";
    let pad_len = (MAX_FILE_BYTES as usize).saturating_sub(
        truncated.len() + "  - {id: y, origin: https://y.test, credential-env: HOME".len() + 2,
    );
    truncated.push('#');
    truncated.push_str(&"a".repeat(pad_len));
    truncated.push('\n');
    truncated.push_str(tail);
    assert!(truncated.len() as u64 > MAX_FILE_BYTES);
    fs::write(&truncated_path, truncated).unwrap();
    let op = config::read_operator(&Sources {
        operator_file: Some(truncated_path),
        ..Default::default()
    });
    let names: Vec<&str> = op.credential_envs.iter().map(|n| n.as_str()).collect();
    assert_eq!(names, ["COMPLETE_KEY"]);

    // When one operator source has incomplete discovery and the other has a parse error quoting
    // an untrusted key and path, untrusted diagnostic text is suppressed.
    let broken_inputs = dir.file(
        &format!("{secret}-broken.yaml"),
        &format!("version: 1\n{secret}: 1\n"),
    );
    let loaded = config::load(
        &Sources {
            action_inputs: Some(broken_inputs),
            operator_file: Some(bad_utf8_path),
        },
        None,
        &plugin_ids(),
        &ModelCatalog::default(),
    );
    let err = loaded.config.unwrap_err();
    assert!(!err.to_string().contains(secret), "{err}");
}

#[test]
fn shell_timeout_limits_validate_zero_order_and_layer_rules() {
    // Defaults are 120s and 600s, rendered in config output, and produce no grant warnings.
    let defaults = Layers::default().ok();
    assert_eq!(
        defaults.shell.command_timeout.value,
        Duration::from_secs(120)
    );
    assert_eq!(
        defaults.shell.max_command_timeout.value,
        Duration::from_secs(600)
    );
    assert!(defaults.grants().is_empty());
    assert!(defaults.warnings().is_empty());
    let rendered = defaults.render().join("\n");
    assert!(rendered.contains("settings.shell.command-timeout: 2m  # built-in defaults"));
    assert!(rendered.contains("settings.shell.max-command-timeout: 10m  # built-in defaults"));

    // Operator may raise or lower both without triggering any grant warning.
    let raised = Layers {
        operator: Some(
            "version: 1\nsettings:\n  shell:\n    command-timeout: 180s\n    max-command-timeout: 900s\n",
        ),
        ..Default::default()
    }
    .ok();
    assert_eq!(raised.shell.command_timeout.value, Duration::from_secs(180));
    assert_eq!(
        raised.shell.max_command_timeout.value,
        Duration::from_secs(900)
    );
    assert!(raised.grants().is_empty());
    assert!(raised.warnings().is_empty());

    // Repo may lower either limit below operator values.
    let lowered = Layers {
        operator: Some(
            "version: 1\nsettings:\n  shell:\n    command-timeout: 180s\n    max-command-timeout: 900s\n",
        ),
        repo: Some(
            "version: 1\nsettings:\n  shell:\n    command-timeout: 60s\n    max-command-timeout: 300s\n",
        ),
        ..Default::default()
    }
    .ok();
    assert_eq!(lowered.shell.command_timeout.value, Duration::from_secs(60));
    assert_eq!(
        lowered.shell.max_command_timeout.value,
        Duration::from_secs(300)
    );

    // Operator cannot set zero or command-timeout > max-command-timeout.
    for (yaml, expected_path) in [
        (
            "version: 1\nsettings:\n  shell:\n    command-timeout: 0s\n",
            "settings.shell.command-timeout",
        ),
        (
            "version: 1\nsettings:\n  shell:\n    max-command-timeout: 0s\n",
            "settings.shell.max-command-timeout",
        ),
        (
            "version: 1\nsettings:\n  shell:\n    max-command-timeout: 60s\n",
            "settings.shell.max-command-timeout",
        ),
        (
            "version: 1\nsettings:\n  shell:\n    command-timeout: 300s\n    max-command-timeout: 200s\n",
            "settings.shell.command-timeout",
        ),
    ] {
        let err = Layers {
            operator: Some(yaml),
            ..Default::default()
        }
        .err();
        assert_eq!(err.path.as_deref(), Some(expected_path), "{err}");
    }

    // Repo cannot lower max-command-timeout below the active command-timeout without lowering both.
    let err = Layers {
        repo: Some("version: 1\nsettings:\n  shell:\n    max-command-timeout: 60s\n"),
        ..Default::default()
    }
    .err();
    assert_eq!(
        err.path.as_deref(),
        Some("settings.shell.max-command-timeout"),
        "{err}"
    );
    assert_eq!(err.source.layer(), REPO);

    // Repo cannot raise either limit above operator-lowered values.
    for (repo_yaml, path) in [
        (
            "version: 1\nsettings:\n  shell:\n    command-timeout: 45s\n",
            "settings.shell.command-timeout",
        ),
        (
            "version: 1\nsettings:\n  shell:\n    max-command-timeout: 120s\n",
            "settings.shell.max-command-timeout",
        ),
    ] {
        let err = Layers {
            operator: Some(
                "version: 1\nsettings:\n  shell:\n    command-timeout: 30s\n    max-command-timeout: 90s\n",
            ),
            repo: Some(repo_yaml),
            ..Default::default()
        }
        .err();
        assert_eq!(err.path.as_deref(), Some(path), "{err}");
        assert!(err.to_string().contains("may only lower"), "{err}");
    }
}

#[test]
fn granted_env_passes_each_named_value_once_and_skips_an_unset_name() {
    let config = Layers {
        operator: Some(
            "version: 1\ngrants:\n  env-allowlist: [RUST_LOG, NOT_SET_HERE, RUST_LOG]\n",
        ),
        ..Layers::default()
    }
    .ok();
    let env = config
        .granted_env(
            |name| (name == "RUST_LOG").then(|| "debug".into()),
            &Secrets::default(),
        )
        .unwrap();
    assert_eq!(env, [("RUST_LOG".to_string(), "debug".to_string())]);

    let config = Layers {
        operator: Some("version: 1\n"),
        ..Layers::default()
    }
    .ok();
    assert!(
        config
            .granted_env(|_| Some("value".into()), &Secrets::default())
            .unwrap()
            .is_empty()
    );
}

/// An unset name is left out, but a set value that the sandbox cannot pass is an error that
/// names the list entry and the file, and never shows the value.
#[cfg(unix)]
#[test]
fn granted_env_refuses_a_value_that_is_not_utf8_without_showing_it() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let config = Layers {
        operator: Some("version: 1\ngrants:\n  env-allowlist: [NOT_SET_HERE, RUST_LOG]\n"),
        ..Layers::default()
    }
    .ok();
    let e = config
        .granted_env(
            |name| (name == "RUST_LOG").then(|| OsString::from_vec(b"marker-\xff-value".to_vec())),
            &Secrets::default(),
        )
        .unwrap_err();
    assert_names(&e, "grants.env-allowlist[1]", "operator.yaml", FILE);
    assert!(
        e.message
            .contains("the value of `RUST_LOG` is not valid UTF-8"),
        "{e}"
    );
    assert!(!e.to_string().contains("marker"), "{e}");
}

/// A granted value that is a held credential or a GitHub or runner token, or that contains one,
/// is an error before sandbox setup. The error names the list entry and the file, and holds
/// neither the value nor a redaction marker, so the value was never formatted. Tokens compare
/// byte for byte. An empty token is no match, and a clean value still passes.
#[cfg(unix)]
#[test]
fn granted_env_refuses_a_value_that_holds_a_credential_or_a_token() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    const HELD: &str = "dummy-held-credential-ff65";
    const TOKEN: &str = "ghp_dummytokenff65";
    let config = Layers {
        operator: Some("version: 1\ngrants:\n  env-allowlist: [CARGO_TERM_COLOR, RUST_LOG]\n"),
        ..Layers::default()
    }
    .ok();
    let secrets = Secrets::new([HELD.to_string()]);
    let embedded_held = format!("info,x={HELD},y");
    let embedded_token = format!("debug{TOKEN}debug");
    for (token_name, token, value) in [
        ("GITHUB_TOKEN", TOKEN.as_bytes(), HELD.as_bytes()),
        ("GITHUB_TOKEN", TOKEN.as_bytes(), embedded_held.as_bytes()),
        ("GITHUB_TOKEN", TOKEN.as_bytes(), TOKEN.as_bytes()),
        (
            "ACTIONS_RUNTIME_TOKEN",
            TOKEN.as_bytes(),
            embedded_token.as_bytes(),
        ),
        // `é` is C3 A9 in UTF-8: a token that is the lone byte A9 still matches.
        ("GH_TOKEN", b"\xa9".as_slice(), "é".as_bytes()),
    ] {
        let lookup = |name: &str| match name {
            "CARGO_TERM_COLOR" => Some(OsString::from("always")),
            "RUST_LOG" => Some(OsString::from_vec(value.to_vec())),
            _ if name == token_name => Some(OsString::from_vec(token.to_vec())),
            _ => None,
        };
        let e = config.granted_env(lookup, &secrets).unwrap_err();
        assert_names(&e, "grants.env-allowlist[1]", "operator.yaml", FILE);
        assert!(
            e.message.contains(
                "the value of `RUST_LOG` contains a provider credential or a GitHub or runner token"
            ),
            "{e}"
        );
        let text = e.to_string();
        for leak in [HELD, TOKEN, "[REDACTED]"] {
            assert!(!text.contains(leak), "{leak}: {e}");
        }
    }

    // Clean values pass with the same credential and tokens held, and an empty token value
    // matches nothing.
    let env = config
        .granted_env(
            |name| match name {
                "CARGO_TERM_COLOR" => Some("always".into()),
                "RUST_LOG" => Some("debug".into()),
                "GITHUB_TOKEN" => Some(TOKEN.into()),
                "GH_TOKEN" => Some("".into()),
                _ => None,
            },
            &secrets,
        )
        .unwrap();
    assert_eq!(
        env,
        [
            ("CARGO_TERM_COLOR".to_string(), "always".to_string()),
            ("RUST_LOG".to_string(), "debug".to_string())
        ]
    );
}

/// Only a disable turns `shell` off. An `enable` list in repo config or in the operator file
/// adds ids and never drops the default `shell`, so the kernel's shell reason always comes from
/// a disable entry.
#[test]
fn an_enable_list_never_turns_the_shell_off() {
    let only_read = "version: 1\nplugins:\n  tools:\n    enable: [read]\n";
    for layers in [
        Layers {
            repo: Some(only_read),
            ..Layers::default()
        },
        Layers {
            operator: Some(only_read),
            ..Layers::default()
        },
    ] {
        let config = layers.ok();
        assert!(config.is_active(PluginKind::Tools, "shell"));
        assert_eq!(review_kernel::config_shell_denial(&config), None);
    }
}

#[test]
fn repo_config_cannot_load_a_catalog() {
    let e = Layers {
        repo: Some("version: 1\nplugins:\n  load:\n    - catalog: extra-models.yaml\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "plugins.load[0].catalog", "repo.yaml", REPO);
    assert!(
        e.message.contains("provider origin") || e.message.contains("catalog"),
        "{e}"
    );
}

#[test]
fn models_chains_validation_checks_catalog_origin_and_wire_format() {
    // Unknown model fails naming the key path, file and layer.
    let e = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: a\n    origin: https://a.test\nmodels:\n  chains:\n    default: [a/one, a/does-not-exist]\n",
        ),
        ..Default::default()
    }
    .err();
    assert_names(&e, "models.chains.default[1]", "operator.yaml", FILE);
    assert!(e.message.contains("a/does-not-exist"), "{e}");

    // Model in catalog whose origin is not in operator `providers` fails.
    let e = Layers {
        repo: Some("version: 1\nmodels:\n  chains:\n    default: [a/one]\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "models.chains.default[0]", "repo.yaml", REPO);
    assert!(e.message.contains("https://a.test"), "{e}");

    // Model whose wire format is not supported by the binary fails.
    let models = ModelCatalog::new(
        [CatalogRow::new(
            "anthropic/claude-sonnet-5-5",
            WireFormat::AnthropicMessages,
            "https://api.anthropic.test",
        )],
        [WireFormat::OpenAiChat],
    );
    let e = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: anthropic\n    origin: https://api.anthropic.test\nmodels:\n  chains:\n    default: [anthropic/claude-sonnet-5-5#high]\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models)
    .1
    .config
    .unwrap_err();
    assert_names(&e, "models.chains.default[0]", "operator.yaml", FILE);
    assert!(e.message.contains("anthropic-messages"), "{e}");
}

#[test]
fn resolve_chain_skips_unset_credentials_with_warning_and_fails_when_all_skipped() {
    let models = ModelCatalog::with_all_formats([
        CatalogRow::new("p1/m1", WireFormat::OpenAiChat, "https://p1.test")
            .with_credential_env("P1_KEY"),
        CatalogRow::new("p2/m2", WireFormat::OpenAiChat, "https://p2.test")
            .with_credential_env("P2_KEY"),
    ]);
    let config = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: p1\n    origin: https://p1.test\n    credential-env: P1_KEY\n  - id: p2\n    origin: https://p2.test\n    credential-env: P2_KEY\nmodels:\n  chains:\n    default: [p1/m1, p2/m2]\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models)
    .1
    .config
    .unwrap();

    let (resolved, warnings) = config
        .resolve_chain("default", &models, |env| env == "P2_KEY")
        .unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].model, "p2/m2");
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("models.chains.default[0]") && warnings[0].contains("P1_KEY"),
        "{warnings:?}"
    );

    let err = config
        .resolve_chain("default", &models, |_| false)
        .unwrap_err();
    assert_names(&err, "models.chains.default", "operator.yaml", FILE);
    assert!(err.message.contains("skipped"), "{err}");
}

#[test]
fn catalog_default_credentials_are_discovered_bound_refused_in_allowlist_and_overridable() {
    // Use a name (`GATEWAY_CRED`) that does NOT match SECRET_NAME_WORDS so allowlist refusal
    // proves the catalog-default binding itself was resolved.
    let models = ModelCatalog::with_all_formats([
        CatalogRow::new("gw/paid", WireFormat::OpenAiChat, "https://gateway.test")
            .with_credential_env("GATEWAY_CRED"),
        CatalogRow::new("gw/free", WireFormat::OpenAiChat, "https://gateway.test"),
    ]);

    // 1. Omitted provider `credential-env`: inherits catalog default `GATEWAY_CRED`, keeps keyless
    //    `gw/free` usable when `GATEWAY_CRED` is unset.
    let (_dir, loaded) = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: gw\n    origin: https://gateway.test\nmodels:\n  chains:\n    default: [gw/paid, gw/free]\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models);
    let env_names: Vec<&str> = loaded.credential_envs.iter().map(|e| e.as_str()).collect();
    assert_eq!(env_names, ["GATEWAY_CRED"]);
    let config = loaded.config.unwrap();
    let bound: Vec<(String, String)> = config
        .effective_origin_credentials(&models)
        .into_iter()
        .map(|(o, e)| (o, e.as_str().to_string()))
        .collect();
    assert_eq!(
        bound,
        [(
            "https://gateway.test".to_string(),
            "GATEWAY_CRED".to_string()
        )]
    );
    // Keyless row stays usable when GATEWAY_CRED is unset.
    let (chain, warnings) = config.resolve_chain("default", &models, |_| false).unwrap();
    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0].model, "gw/free");
    assert_eq!(chain[0].credential_env, None);
    assert_eq!(warnings.len(), 1);

    // 2. `grants.env-allowlist` refuses the catalog-default credential.
    let (_dir, loaded) = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: gw\n    origin: https://gateway.test\ngrants:\n  env-allowlist: [GATEWAY_CRED]\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models);
    let err = loaded.config.unwrap_err();
    assert_names(&err, "grants.env-allowlist[0]", "operator.yaml", FILE);
    assert!(err.message.contains("credential-env"), "{err}");

    // 3. Explicit provider `credential-env` overrides catalog default.
    let (_dir, loaded) = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: gw\n    origin: https://gateway.test\n    credential-env: CUSTOM_OVERRIDE\nmodels:\n  chains:\n    default: [gw/paid]\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models);
    let env_names: Vec<&str> = loaded.credential_envs.iter().map(|e| e.as_str()).collect();
    assert_eq!(env_names, ["CUSTOM_OVERRIDE"]);
    let config = loaded.config.unwrap();
    let bound: Vec<(String, String)> = config
        .effective_origin_credentials(&models)
        .into_iter()
        .map(|(o, e)| (o, e.as_str().to_string()))
        .collect();
    assert_eq!(
        bound,
        [(
            "https://gateway.test".to_string(),
            "CUSTOM_OVERRIDE".to_string()
        )]
    );
    let (chain, warnings) = config
        .resolve_chain("default", &models, |env| env == "CUSTOM_OVERRIDE")
        .unwrap();
    assert!(warnings.is_empty());
    assert_eq!(chain[0].credential_env.as_deref(), Some("CUSTOM_OVERRIDE"));
}

#[test]
fn conflicting_catalog_defaults_for_one_origin_fail_unless_the_provider_overrides_them() {
    let models = ModelCatalog::with_all_formats([
        CatalogRow::new("gw/a", WireFormat::OpenAiChat, "https://gateway.test")
            .with_credential_env("KEY_A"),
        CatalogRow::new("gw/b", WireFormat::OpenAiChat, "https://gateway.test/")
            .with_credential_env("KEY_B"),
        CatalogRow::new("gw/free", WireFormat::OpenAiChat, "https://gateway.test"),
    ]);

    // Two defaults for one origin, and no override: the load fails, and both names stay known
    // so their values are still redacted.
    let (_dir, loaded) = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: gw\n    origin: https://gateway.test\nmodels:\n  chains:\n    default: [gw/a]\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models);
    let env_names: Vec<&str> = loaded.credential_envs.iter().map(|e| e.as_str()).collect();
    assert_eq!(env_names, ["KEY_A", "KEY_B"]);
    let err = loaded.config.unwrap_err();
    assert_names(&err, "providers[0]", "operator.yaml", FILE);
    for expected in [
        "https://gateway.test",
        "`KEY_A`",
        "`KEY_B`",
        "credential-env",
    ] {
        assert!(err.message.contains(expected), "`{err}` lacks `{expected}`");
    }

    // An explicit `credential-env` wins for every row on the origin, keyless rows included.
    let (_dir, loaded) = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: gw\n    origin: https://gateway.test\n    credential-env: GATEWAY_OVERRIDE\nmodels:\n  chains:\n    default: [gw/a, gw/b, gw/free]\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models);
    let config = loaded.config.unwrap();
    let bound: Vec<(String, String)> = config
        .effective_origin_credentials(&models)
        .into_iter()
        .map(|(o, e)| (o, e.as_str().to_string()))
        .collect();
    assert_eq!(
        bound,
        [(
            "https://gateway.test".to_string(),
            "GATEWAY_OVERRIDE".to_string()
        )]
    );
    let (chain, warnings) = config
        .resolve_chain("default", &models, |env| env == "GATEWAY_OVERRIDE")
        .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let creds: Vec<Option<&str>> = chain.iter().map(|m| m.credential_env.as_deref()).collect();
    assert_eq!(creds, [Some("GATEWAY_OVERRIDE"); 3]);
}

#[test]
fn rows_sharing_one_default_or_keyless_rows_on_an_origin_load() {
    let models = ModelCatalog::with_all_formats([
        CatalogRow::new("gw/a", WireFormat::OpenAiChat, "https://gateway.test")
            .with_credential_env("KEY_A"),
        CatalogRow::new("gw/a2", WireFormat::OpenAiChat, "https://gateway.test/")
            .with_credential_env("KEY_A"),
        CatalogRow::new("gw/free", WireFormat::OpenAiChat, "https://gateway.test"),
    ]);
    let (_dir, loaded) = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: gw\n    origin: https://gateway.test\nmodels:\n  chains:\n    default: [gw/a, gw/a2, gw/free]\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models);
    let config = loaded.config.unwrap();
    let bound: Vec<(String, String)> = config
        .effective_origin_credentials(&models)
        .into_iter()
        .map(|(o, e)| (o, e.as_str().to_string()))
        .collect();
    assert_eq!(
        bound,
        [("https://gateway.test".to_string(), "KEY_A".to_string())]
    );
}

#[test]
fn provider_entries_that_repeat_an_origin_must_resolve_to_one_credential() {
    let models = ModelCatalog::with_all_formats([CatalogRow::new(
        "gw/a",
        WireFormat::OpenAiChat,
        "https://gateway.test",
    )
    .with_credential_env("KEY_A")]);

    // An explicit entry naming the catalog default agrees with an entry that inherits it.
    let (_dir, loaded) = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: gw\n    origin: https://gateway.test\n  - id: gw-explicit\n    origin: https://gateway.test/\n    credential-env: KEY_A\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models);
    loaded.config.unwrap();

    // A second entry that names another variable for the same origin is refused.
    let (_dir, loaded) = Layers {
        operator: Some(
            "version: 1\nproviders:\n  - id: gw\n    origin: https://gateway.test\n  - id: gw-other\n    origin: https://gateway.test\n    credential-env: KEY_OTHER\n",
        ),
        ..Default::default()
    }
    .load_with_models(&models);
    let err = loaded.config.unwrap_err();
    assert_names(&err, "providers[1]", "operator.yaml", FILE);
    assert!(err.message.contains("providers[0]"), "{err}");
}

#[test]
fn a_repeated_origin_gives_a_keyless_row_the_same_credential_in_either_entry_order() {
    let models = ModelCatalog::with_all_formats([
        CatalogRow::new("gw/paid", WireFormat::OpenAiChat, "https://gateway.test")
            .with_credential_env("KEY_A"),
        CatalogRow::new("gw/free", WireFormat::OpenAiChat, "https://gateway.test"),
    ]);
    let inherited = "  - id: gw\n    origin: https://gateway.test\n";
    let explicit =
        "  - id: gw-explicit\n    origin: https://gateway.test/\n    credential-env: KEY_A\n";
    for (order, first, second) in [
        ("inherited first", inherited, explicit),
        ("explicit first", explicit, inherited),
    ] {
        let text = format!(
            "version: 1\nproviders:\n{first}{second}models:\n  chains:\n    default: [gw/free]\n"
        );
        let (_dir, loaded) = Layers {
            operator: Some(&text),
            ..Default::default()
        }
        .load_with_models(&models);
        let config = loaded.config.unwrap();
        let bound: Vec<(String, String)> = config
            .effective_origin_credentials(&models)
            .into_iter()
            .map(|(o, e)| (o, e.as_str().to_string()))
            .collect();
        assert_eq!(
            bound,
            [("https://gateway.test".to_string(), "KEY_A".to_string())],
            "{order}"
        );
        // The explicit entry overrides the keyless row's missing default, so with `KEY_A` unset
        // the row is skipped whichever entry comes first.
        let err = config
            .resolve_chain("default", &models, |_| false)
            .unwrap_err();
        assert!(err.message.contains("skipped"), "{order}: {err}");
        let (chain, warnings) = config
            .resolve_chain("default", &models, |env| env == "KEY_A")
            .unwrap();
        assert!(warnings.is_empty(), "{order}: {warnings:?}");
        let creds: Vec<Option<&str>> = chain.iter().map(|m| m.credential_env.as_deref()).collect();
        assert_eq!(creds, [Some("KEY_A")], "{order}");
    }
}

#[test]
fn load_catalogs_hides_operator_errors_while_a_catalog_credential_is_unknown() {
    let secret = "dummy-secret-in-operator-path";
    let dir = Dir::new();
    let catalog = "models:\n  - model: custom/model\n    wire-format: openai-chat\n    origin: https://custom.test\n    credential-env: CUSTOM_KEY\n";
    dir.file("custom.yaml", catalog);
    dir.file("broken.yaml", &format!("{catalog}unknown: true\n"));
    let operator_text = "version: 1\nplugins:\n  load:\n    - catalog: custom.yaml\nproviders:\n  - id: custom\n    origin: https://custom.test\n";

    // A broken catalog in the Action inputs leaves its credential unknown, so the operator file's
    // error hides its path and diagnostic. The catalog error comes after it, hidden as well.
    let inputs = dir.file(
        "inputs.yaml",
        "version: 1\nplugins:\n  load:\n    - catalog: broken.yaml\n",
    );
    let operator = dir.file(
        &format!("{secret}-a.yaml"),
        "version: 1\nno-such-key: true\n",
    );
    let op = config::read_operator(&Sources {
        action_inputs: Some(inputs.clone()),
        operator_file: Some(operator),
    })
    .load_catalogs()
    .operator;
    let err = op.check().unwrap_err().to_string();
    assert_eq!(
        err,
        "<operator-config> (operator layer, operator file): cannot load the file; details are hidden because not every catalog's credentials could be read"
    );

    // Without the operator file error, the catalog error shows the layer and no path.
    let op = config::read_operator(&Sources {
        action_inputs: Some(inputs),
        operator_file: None,
    })
    .load_catalogs()
    .operator;
    let err = op.check().unwrap_err().to_string();
    assert!(
        err.starts_with("<catalog> (operator layer, Action inputs): "),
        "{err}"
    );
    assert!(
        !err.contains("broken.yaml") && !err.contains("unknown"),
        "{err}"
    );

    // An operator file that fails its strict parse still loads the catalog it declares, so its
    // credential is known and the error keeps its detail for the caller to redact.
    let operator = dir.file(
        &format!("{secret}-b.yaml"),
        &format!("{operator_text}no-such-key: true\n"),
    );
    let config::LoadedOperator {
        operator: op,
        catalogs,
    } = config::read_operator(&Sources {
        operator_file: Some(operator),
        ..Default::default()
    })
    .load_catalogs();
    let rows = catalogs.rows;
    assert_eq!(rows.len(), 1);
    let names: Vec<String> = op
        .effective_credential_envs(&ModelCatalog::with_all_formats(rows))
        .iter()
        .map(|n| n.as_str().to_string())
        .collect();
    assert_eq!(names, ["CUSTOM_KEY"]);
    let err = op.check().unwrap_err().to_string();
    assert!(err.contains(&format!("{secret}-b.yaml")), "{err}");
    assert!(err.contains("no-such-key"), "{err}");

    // A `plugins.load` entry the scan cannot read leaves the file's catalogs unknown.
    let operator = dir.file(
        &format!("{secret}-c.yaml"),
        &format!(
            "{}no-such-key: true\n",
            operator_text.replace(
                "    - catalog: custom.yaml\n",
                "    - catalog: custom.yaml\n    - 5\n"
            )
        ),
    );
    let op = config::read_operator(&Sources {
        operator_file: Some(operator),
        ..Default::default()
    })
    .load_catalogs()
    .operator;
    let err = op.check().unwrap_err().to_string();
    assert!(
        err.starts_with("<operator-config> (operator layer, operator file): "),
        "{err}"
    );
    assert!(!err.contains(secret), "{err}");

    // A duplicate key does not stop the scan, so the file's catalog still loads and the error
    // keeps its detail. So does a file without a catalog.
    for text in [
        format!("{operator_text}version: 1\n"),
        "version: 1\nversion: 1\n".to_string(),
    ] {
        let operator = dir.file(&format!("{secret}-d.yaml"), &text);
        let op = config::read_operator(&Sources {
            operator_file: Some(operator),
            ..Default::default()
        })
        .load_catalogs()
        .operator;
        let err = op.check().unwrap_err().to_string();
        assert!(err.contains(&format!("{secret}-d.yaml")), "{err}");
        assert!(err.contains("duplicate mapping key"), "{err}");
    }
}

#[test]
fn unloaded_operator_debug_hides_paths_and_errors_and_load_enforces_catalog_redaction() {
    let secret = "dummy-secret-unloaded-debug-87";
    let dir = Dir::new();
    dir.file(
        "broken.yaml",
        "models:\n  - model: custom/model\n    wire-format: openai-chat\n    origin: https://custom.test\n    credential-env: CUSTOM_KEY\nunknown: true\n",
    );
    let operator = dir.file(
        &format!("{secret}-op.yaml"),
        "version: 1\nplugins:\n  load:\n    - catalog: broken.yaml\nproviders:\n  - id: explicit\n    origin: https://explicit.test\n    credential-env: EXPLICIT_KEY\nno-such-key: true\n",
    );
    let sources = Sources {
        operator_file: Some(operator),
        ..Default::default()
    };

    // Before `load_catalogs`, formatting `UnloadedOperator` with `{:?}` must never leak the file
    // path, catalog path, or raw parse error.
    let unloaded = config::read_operator(&sources);
    let debug_text = format!("{unloaded:?}");
    for leaked in [secret, "broken.yaml", "no-such-key", "explicit.test"] {
        assert!(
            !debug_text.contains(leaked),
            "UnloadedOperator Debug leaked `{leaked}`: {debug_text}"
        );
    }
    assert!(debug_text.contains("EXPLICIT_KEY"), "{debug_text}");

    // `config::load` transitions through `load_catalogs`, so incomplete catalog discovery hides
    // operator error details there too.
    let loaded = config::load(&sources, None, &plugin_ids(), &ModelCatalog::empty());
    let err = loaded.config.unwrap_err().to_string();
    assert_eq!(
        err,
        "<operator-config> (operator layer, operator file): cannot load the file; details are hidden because not every catalog's credentials could be read"
    );
    assert!(!err.contains(secret), "{err}");
}

/// A `plugins.load` key that the strict parser decodes to `catalog` without spelling it: the
/// base64 of `catalog` under a `!!binary` tag. The file text holds neither `catalog` nor a
/// backslash.
const BINARY_CATALOG_KEY: &str = "!!binary Y2F0YWxvZw==";

#[test]
fn load_catalogs_returns_each_declared_catalog_file_resolved_beside_its_operator_file() {
    let dir = Dir::new();
    let loaded = dir.file(
        "custom.yaml",
        "models:\n  - model: custom/model\n    wire-format: openai-chat\n    origin: https://custom.test\n    credential-env: CUSTOM_KEY\n",
    );
    let absolute = dir.0.path().join("elsewhere/absolute.yaml");
    let operator = dir.file(
        "operator.yaml",
        &format!(
            "version: 1\nplugins:\n  load:\n    - catalog: custom.yaml\n    - catalog: missing.yaml\n    - catalog: {}\n",
            absolute.display()
        ),
    );
    let catalogs = config::read_operator(&Sources {
        operator_file: Some(operator),
        ..Default::default()
    })
    .load_catalogs()
    .catalogs;
    assert_eq!(catalogs.rows.len(), 1);
    // A catalog that failed to load is still an operator file, so its path comes back too.
    assert_eq!(
        catalogs.paths,
        [loaded, dir.0.path().join("missing.yaml"), absolute]
    );
}

#[test]
fn a_failed_operator_file_with_a_binary_catalog_key_loads_that_catalog_or_hides_its_error() {
    let secret = "dummy-secret-in-operator-path";
    let dir = Dir::new();
    dir.file(
        "custom.yaml",
        "models:\n  - model: custom/model\n    wire-format: openai-chat\n    origin: https://custom.test\n    credential-env: CUSTOM_KEY\n",
    );
    let operator_text = format!(
        "version: 1\nplugins:\n  load:\n    - {BINARY_CATALOG_KEY}: custom.yaml\nproviders:\n  - id: custom\n    origin: https://custom.test\n"
    );
    assert!(!operator_text.contains("catalog") && !operator_text.contains('\\'));

    // The valid file loads the catalog through the strict parser.
    let operator = dir.file(&format!("{secret}-valid.yaml"), &operator_text);
    let config::LoadedOperator {
        operator: op,
        catalogs,
    } = config::read_operator(&Sources {
        operator_file: Some(operator),
        ..Default::default()
    })
    .load_catalogs();
    assert_eq!(catalogs.rows.len(), 1);
    op.check().unwrap();

    // Failed by an unknown field and by a duplicate key, the file still loads the catalog, so its
    // credential is known before the error is printed with its detail for the caller to redact.
    for (name, extra, detail) in [
        ("unknown", "no-such-key: true\n", "no-such-key"),
        ("duplicate", "version: 1\n", "duplicate mapping key"),
    ] {
        let operator = dir.file(
            &format!("{secret}-{name}.yaml"),
            &format!("{operator_text}{extra}"),
        );
        let config::LoadedOperator {
            operator: op,
            catalogs,
        } = config::read_operator(&Sources {
            operator_file: Some(operator),
            ..Default::default()
        })
        .load_catalogs();
        let rows = catalogs.rows;
        assert_eq!(rows.len(), 1, "{name}");
        let names: Vec<String> = op
            .effective_credential_envs(&ModelCatalog::with_all_formats(rows))
            .iter()
            .map(|n| n.as_str().to_string())
            .collect();
        assert_eq!(names, ["CUSTOM_KEY"], "{name}");
        let err = op.check().unwrap_err().to_string();
        assert!(err.contains(detail), "{name}: {err}");

        // When that catalog cannot load, its credential is unknown, so the error hides the path.
        let operator = dir.file(
            &format!("{secret}-{name}-missing.yaml"),
            &format!(
                "{}{extra}",
                operator_text.replace("custom.yaml", "missing.yaml")
            ),
        );
        let config::LoadedOperator {
            operator: op,
            catalogs,
        } = config::read_operator(&Sources {
            operator_file: Some(operator),
            ..Default::default()
        })
        .load_catalogs();
        assert!(catalogs.rows.is_empty(), "{name}");
        let err = op.check().unwrap_err().to_string();
        assert!(
            err.starts_with("<operator-config> (operator layer, operator file): "),
            "{name}: {err}"
        );
        assert!(!err.contains(secret), "{name}: {err}");
    }
}

#[test]
fn the_catalog_loader_reads_yaml_and_json_and_refuses_bad_rows() {
    let dir = Dir::new();
    let layer = Source::OperatorFile(dir.file("operator.yaml", "version: 1\n"));
    let load = |name: &str, text: &str| {
        dir.file(name, text);
        config::load_catalog_file(Path::new(name), &layer)
    };

    let yaml = load(
        "models.yaml",
        "models:\n  - model: custom/my-model\n    wire-format: openai-chat\n    origin: https://api.example.test/v1\n    credential-env: CUSTOM_API_KEY\n    quota-codes: [spend_limit]\n",
    )
    .unwrap();
    let json = load(
        "models.json",
        r#"{"models": [{"model": "custom/my-model", "wire-format": "openai-chat", "origin": "https://api.example.test/v1", "credential-env": "CUSTOM_API_KEY", "quota-codes": ["spend_limit"]}]}"#,
    )
    .unwrap();
    let expected = [CatalogRow::new(
        "custom/my-model",
        WireFormat::OpenAiChat,
        "https://api.example.test/v1",
    )
    .with_credential_env("CUSTOM_API_KEY")
    .with_quota_codes(["spend_limit"])];
    assert_eq!(yaml, expected);
    assert_eq!(json, expected);

    for (name, key_path, text) in [
        (
            "bare.json",
            // The top level: a bare array is not the `models` mapping.
            "",
            r#"[{"model": "custom/m", "wire-format": "openai-chat", "origin": "https://api.example.test"}]"#,
        ),
        (
            "http.yaml",
            "models[0].origin",
            "models:\n  - model: custom/m\n    wire-format: openai-chat\n    origin: http://insecure.test\n",
        ),
        (
            "wire.yaml",
            "models[0].wire-format",
            "models:\n  - model: custom/m\n    wire-format: gemini\n    origin: https://api.example.test\n",
        ),
        (
            "empty-model.yaml",
            "models[0].model",
            "models:\n  - model: ''\n    wire-format: openai-chat\n    origin: https://api.example.test\n",
        ),
        (
            "unknown-key.yaml",
            "models[0].extra",
            "models:\n  - model: custom/m\n    wire-format: openai-chat\n    origin: https://api.example.test\n    extra: 1\n",
        ),
    ] {
        let err = load(name, text).unwrap_err();
        assert_eq!(err.path.as_deref(), Some(key_path), "{err}");
        assert_eq!(
            err.source.file(),
            Some(dir.0.path().join(name).as_path()),
            "{err}"
        );
    }
}

#[test]
fn declarative_rules_entries_skip_profile_loader_and_require_repo_for_repo_layer() {
    let config = Layers {
        repo: Some("version: 1\nplugins:\n  load:\n    - rules: repo-rules.yaml\n"),
        ..Default::default()
    }
    .ok();
    assert!(config.read_declarative_entries(None).unwrap().is_empty());
    let err = config.read_rules_entries(None, None).unwrap_err();
    assert_eq!(err.path.as_deref(), Some("plugins.load[0].rules"), "{err}");
    assert!(err.message.contains("--repo"), "{err}");
}

#[test]
fn compiled_out_plugins_allow_disable_preserve_shell_operator_denial_and_reject_enable_or_require()
{
    use plugin_api::ShellDenial;

    let mut ids = PluginIds::default();
    ids.add(PluginKind::Tools, "read");
    ids.require(PluginKind::Guards, "budget");
    ids.require(PluginKind::Filters, "schema");
    ids.add(PluginKind::Sinks, "json-file");
    ids = ids
        .with_unavailable(PluginKind::Tools, "shell")
        .with_unavailable(PluginKind::Tools, "grep")
        .with_unavailable(PluginKind::Observers, "telemetry-log");

    // Unavailable plugins stay inactive in defaults, and a compiled-out `shell` preserves
    // ShellDenial::Operator.
    let defaults = Config::defaults(&ids);
    assert!(!defaults.is_active(PluginKind::Tools, "shell"));
    assert!(!defaults.is_active(PluginKind::Tools, "grep"));
    assert!(!defaults.is_active(PluginKind::Observers, "telemetry-log"));
    assert_eq!(
        review_kernel::config_shell_denial(&defaults),
        Some(ShellDenial::Operator)
    );

    let dir = Dir::new();
    let inputs_path = dir.file(
        "action-inputs.yaml",
        "version: 1\nplugins:\n  tools:\n    disable: [shell, grep]\n  observers:\n    disable: [telemetry-log]\n",
    );
    let repo_layer = RepoLayer::from_text(
        "repo.yaml",
        "version: 1\nplugins:\n  tools:\n    disable: [shell, grep]\n  observers:\n    disable: [telemetry-log]\n",
    );
    let loaded = config::load(
        &Sources {
            action_inputs: Some(inputs_path),
            operator_file: None,
        },
        Some(repo_layer.clone()),
        &ids,
        &ModelCatalog::empty(),
    )
    .config
    .expect("disabling compiled-out plugins must succeed as a no-op");
    assert!(!loaded.is_active(PluginKind::Tools, "shell"));
    assert!(!loaded.is_active(PluginKind::Tools, "grep"));
    assert!(!loaded.is_active(PluginKind::Observers, "telemetry-log"));
    assert_eq!(
        review_kernel::config_shell_denial(&loaded),
        Some(ShellDenial::Operator)
    );

    // Even when only repo config lists `plugins.tools.disable: [shell]`, a compiled-out `shell`
    // still reports ShellDenial::Operator rather than RepoConfig.
    let repo_only = config::load(
        &Sources::default(),
        Some(repo_layer),
        &ids,
        &ModelCatalog::empty(),
    )
    .config
    .expect("repo disable of compiled-out plugins must succeed as a no-op");
    assert_eq!(
        review_kernel::config_shell_denial(&repo_only),
        Some(ShellDenial::Operator)
    );

    // Enabling, requiring, or setting bounds on a compiled-out plugin fails clearly.
    for (yaml, expected_path) in [
        (
            "version: 1\nplugins:\n  tools:\n    enable: [shell]\n",
            "plugins.tools.enable[0]",
        ),
        (
            "version: 1\nplugins:\n  tools:\n    require: [shell]\n",
            "plugins.tools.require[0]",
        ),
        (
            "version: 1\nplugins:\n  tools:\n    enable: [grep]\n",
            "plugins.tools.enable[0]",
        ),
        (
            "version: 1\nplugins:\n  tools:\n    require: [grep]\n",
            "plugins.tools.require[0]",
        ),
        (
            "version: 1\nplugins:\n  observers:\n    enable: [telemetry-log]\n",
            "plugins.observers.enable[0]",
        ),
        (
            "version: 1\nplugins:\n  observers:\n    require: [telemetry-log]\n",
            "plugins.observers.require[0]",
        ),
        (
            "version: 1\ngrants:\n  output-bounds:\n    grep: 32768\n",
            "grants.output-bounds.grep",
        ),
    ] {
        let op = dir.file("op.yaml", yaml);
        let err = config::load(
            &Sources {
                operator_file: Some(op),
                action_inputs: None,
            },
            None,
            &ids,
            &ModelCatalog::empty(),
        )
        .config
        .expect_err("compiled-out plugin must be rejected outside disable");
        assert_names(&err, expected_path, "op.yaml", FILE);
        assert!(
            err.message.contains("not compiled into this binary"),
            "{err}"
        );
    }

    // Wrong-kind disable still fails even for a compiled-out plugin.
    let wrong_kind = dir.file(
        "wrong-kind.yaml",
        "version: 1\nplugins:\n  tools:\n    disable: [telemetry-log]\n",
    );
    let err = config::load(
        &Sources {
            operator_file: Some(wrong_kind),
            action_inputs: None,
        },
        None,
        &ids,
        &ModelCatalog::empty(),
    )
    .config
    .expect_err("wrong-kind disable of compiled-out plugin must fail");
    assert_names(&err, "plugins.tools.disable[0]", "wrong-kind.yaml", FILE);
    assert!(
        err.message
            .contains("`telemetry-log` is a observer, not a tool; move it to `plugins.observers`"),
        "{err}"
    );
}
