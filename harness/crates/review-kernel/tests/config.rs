//! The config loader through its public API: the merge rules, the operator-only keys, data-only
//! repo config, versions and the printed config.

use std::fs;
use std::path::{Path, PathBuf};

use review_kernel::config::{
    self, Config, ConfigError, DEFAULT_OUTPUT_BOUND, Duration, MAX_FILE_BYTES, PluginKind, Source,
    Sources,
};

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
    fn load(&self) -> (Dir, Result<Config, ConfigError>) {
        let dir = Dir::new();
        let sources = Sources {
            action_inputs: self.inputs.map(|t| dir.file("inputs.yaml", t)),
            operator_file: self.operator.map(|t| dir.file("operator.yaml", t)),
            repo_file: self.repo.map(|t| dir.file("repo.yaml", t)),
        };
        let result = config::load(&sources);
        (dir, result)
    }

    fn ok(&self) -> Config {
        let (_dir, result) = self.load();
        result.unwrap_or_else(|e| panic!("{e}"))
    }

    fn err(&self) -> ConfigError {
        let (_dir, result) = self.load();
        match result {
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
    let config = config::load(&Sources::default()).unwrap();
    assert_eq!(config, Config::default());
    for (kind, id) in [
        (PluginKind::Tools, "shell"),
        (PluginKind::Guards, "budget"),
        (PluginKind::Filters, "schema"),
        (PluginKind::Sinks, "json-file"),
    ] {
        assert!(config.is_active(kind, id), "{id}");
    }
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
    assert_eq!(config.load.len(), 4);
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
        assert_names(&e, "plugins.load[1]", "repo.yaml", REPO);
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

    let config = Layers {
        operator: Some("version: 1\ngrants:\n  output-bounds:\n    grep: 32768\nsettings:\n  output-bounds:\n    grep: 30000\n"),
        repo: Some("version: 1\nsettings:\n  output-bounds:\n    grep: 20000\n"),
        ..Default::default()
    }
    .ok();
    assert_eq!(config.output_bounds.values().next().unwrap().value, 20000);
    let warnings = config.warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("raises the output bound of `grep` from 16384 to 32768 bytes"),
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
        operator: Some("version: 1\ngrants:\n  output-bounds:\n    grep: 32768\nsettings:\n  output-bounds:\n    grep: 20000\n"),
        repo: Some("version: 1\nsettings:\n  output-bounds:\n    grep: 30000\n"),
        ..Default::default()
    }
    .err();
    assert_names(&e, "settings.output-bounds.grep", "repo.yaml", REPO);
}

#[test]
fn a_later_layer_replaces_a_chain_and_maps_merge_by_key() {
    let config = Layers {
        operator: Some(
            "version: 1\nmodels:\n  chains:\n    default: [a/one, a/two]\n    light: [a/small]\n",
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

#[test]
fn load_entries_add_up_across_layers() {
    let config = Layers {
        operator: Some("version: 1\nplugins:\n  load:\n    - rules: ops/rules.yml\n"),
        repo: Some("version: 1\nplugins:\n  load:\n    - profile: .github/review/p.md\n"),
        ..Default::default()
    }
    .ok();
    let kinds: Vec<_> = config
        .load
        .iter()
        .map(|e| (e.value.kind(), e.source.layer()))
        .collect();
    assert_eq!(kinds, [("rules", FILE), ("profile", REPO)]);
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
    let e = config::load(&sources).unwrap_err();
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
    let (dir, result) = Layers {
        inputs: Some("version: 1\nplugins:\n  tools:\n    disable: [shell]\n"),
        operator: Some(
            "version: 1\nmodels:\n  retry:\n    resends-per-run: 4\nproviders:\n  - id: opencode\n    origin: https://opencode.ai/inference\n    credential-env: OPENCODE_API_KEY\n",
        ),
        repo: Some("version: 1\nplugins:\n  load:\n    - profile: \"has sk-secret-value inside\"\nsettings:\n  budget:\n    run-time: 10m\n"),
    }
    .load();
    let config = result.unwrap();
    let lines = config.render(&["sk-secret-value"]);
    let dir = dir.0.path().display().to_string();
    let expect = [
        "plugins.tools.disable: shell  # {dir}/inputs.yaml (operator layer, Action inputs)".to_string(),
        "models.retry.resends-per-run: 4  # {dir}/operator.yaml (operator layer, operator file)".to_string(),
        "models.retry.resends-per-request: 2  # built-in defaults".to_string(),
        "settings.budget.run-time: 10m  # {dir}/repo.yaml (repo layer)".to_string(),
        "plugins.load.profile: has *** inside  # {dir}/repo.yaml (repo layer)".to_string(),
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
    assert!(lines.iter().all(|l| !l.contains("sk-secret-value")));
}
