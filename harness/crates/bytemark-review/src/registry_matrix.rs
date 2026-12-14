//! FF-0003-7: turning off any one plugin leaves a working review, and the host never loads it.
//! The event recorder's `plugin_loaded` events show what the host loaded.
//!
//! The matrix reads the same `registry()` and `catalog()` that a run uses, so each plugin joins it
//! when it joins the registry. `PluginSlot::config_kind` matches every slot, so a new kind of
//! plugin cannot skip it. Providers have no `plugins` block: the run picks one by id, so they are
//! not rows.
//!
//! A required plugin cannot be turned off. For each one in the catalog (the built-in defaults
//! require the `budget` Guard and the `schema` filter), a disable from each source must fail the
//! run with exit 2 and an error that names the key path, the file and the layer.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use review_kernel::config::{Config, PluginKind};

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
            provider: plugin_fake_provider::ID.to_string(),
            config,
            repo: None,
            github: None,
            fake: FakeArgs {
                answer: Some(self.answer.clone()),
                script: None,
                events: None,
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

/// Every row: each registered plugin with a `plugins` block, and each required plugin.
fn rows() -> BTreeSet<(PluginKind, String)> {
    let case = Case::new();
    let registry = setup(&case.args(Sources::default()), &Secrets::default())
        .unwrap()
        .registry;
    let mut rows: BTreeSet<(PluginKind, String)> = registry
        .iter()
        .filter_map(|e| e.config_kind().zip(e.id()))
        .map(|(kind, id)| (kind, id.to_string()))
        .collect();
    assert!(!rows.is_empty(), "the registry lists no plugin to turn off");
    let catalog = catalog(&registry);
    let defaults = Config::defaults(&catalog);
    for (kind, id) in &rows {
        assert!(
            defaults.is_active(*kind, id),
            "the built-in defaults leave `{id}` off, so turning it off tests nothing"
        );
    }
    for (kind, id) in catalog.required() {
        rows.insert((kind, id.to_string()));
    }
    rows
}

fn is_required(kind: PluginKind, id: &str) -> bool {
    let case = Case::new();
    let registry = setup(&case.args(Sources::default()), &Secrets::default())
        .unwrap()
        .registry;
    catalog(&registry)
        .required()
        .any(|(k, r)| k == kind && r.as_str() == id)
}

#[test]
fn the_reserved_ids_are_not_registered_and_the_required_ids_are_known() {
    let case = Case::new();
    let registry = setup(&case.args(Sources::default()), &Secrets::default())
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
    let catalog = catalog(&registry);
    for (kind, id) in REQUIRED {
        assert!(catalog.ids(*kind).any(|k| k.as_str() == *id), "{id}");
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
    let registry = setup(&args, &Secrets::default()).unwrap().registry;
    let config = config::load(&args.config, None, &catalog(&registry))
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
    let result = run(
        &args,
        config::read_operator(&args.config),
        &mut log,
        &Secrets::default(),
    );
    let log = String::from_utf8(log).unwrap();
    let wrote = match result {
        Ok(wrote) => wrote,
        Err((code, message)) => panic!("with `{id}` off the review failed ({code}): {message}"),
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
    for (_, other) in rows {
        // A required row is a reserved id until its plugin is built, so it cannot load.
        // `shell` requires `--repo` and a passing sandbox probe, so in this no-repo matrix run it
        // is omitted cleanly rather than loaded.
        let registered = !RESERVED
            .iter()
            .any(|(_, ids)| ids.contains(&other.as_str()));
        let expected = other != id && registered && other != plugin_shell::ID;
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
        let Err((code, message)) = run(&args, operator, &mut Vec::new(), &Secrets::default())
        else {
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
