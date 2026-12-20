//! Integration tests for Shape A declarative YAML rules files (`plugins.load[].rules`).

#[path = "support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::path::Path;

use plugin_api::{
    API_VERSION, MAX_STRUCTURAL_RULES_BLOCK_BYTES, Severity, Source as ApiSource,
    render_structural_rules_block,
};
use review_kernel::config::{
    self, MAX_CHECK_BYTES, MAX_CHECKS_PER_FILE, MAX_FILE_BYTES, MAX_FILTERS_PER_FILE,
    MAX_GLOB_BYTES, MAX_GLOBS_PER_RULE, MAX_RULES_FILES, ModelCatalog, PluginIds, PluginKind,
    PullRequest, Sources,
};
use review_kernel::git::{Git, Repo, RepoPath};

fn default_ids() -> PluginIds {
    let mut ids = PluginIds::default();
    ids.add(PluginKind::Filters, "schema");
    ids.add(PluginKind::Filters, "in-diff");
    ids.require(PluginKind::Filters, "schema");
    ids
}

fn load_repo_rules(
    repo_dir: &Path,
    base: &str,
    head: &str,
    operator_yaml: Option<&str>,
    pr: PullRequest,
) -> Result<(config::Config, config::LoadedRulesResult), config::ConfigError> {
    let tmp = tempfile::tempdir().unwrap();
    let op_path = operator_yaml.map(|text| {
        let p = tmp.path().join("operator.yaml");
        fs::write(&p, text).unwrap();
        p
    });
    let sources = Sources {
        operator_file: op_path,
        ..Sources::default()
    };
    let operator = config::read_operator(&sources).load_catalogs().operator;
    let git = Git::open(repo_dir).unwrap();
    let repo = Repo::resolve(git, base, head).unwrap();
    let layer = operator.read_repo(&repo, &RepoPath::new("review.yaml").unwrap(), pr)?;
    let cfg = operator.merge(&default_ids(), &ModelCatalog::empty(), Some(layer))?;
    let rules = cfg.read_rules_entries(Some(&repo), Some(repo_dir))?;
    Ok((cfg, rules))
}

#[test]
fn a_rules_file_loads_from_the_base_commit_and_handles_head_selection_vs_content() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    git_fixture::init(&repo_dir);

    let base_rules = "\
api: 1
checks:
  - id: base-migrations
    paths: [\"migrations/**\"]
    check: \"BASE-RULE-TEXT\"
filters:
  - id: drop-vendor
    paths: [\"vendor/**\"]
    severities: [low]
";
    let alt_base_rules = "\
api: 1
checks:
  - id: alt-check
    paths: [\"docs/**\"]
    check: \"ALT-BASE-RULE-TEXT\"
";
    let base = git_fixture::commit(
        &repo_dir,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - rules: .github/rules.yaml\n"),
            ),
            (".github/rules.yaml", Some(base_rules)),
            (".github/rules-alt.yaml", Some(alt_base_rules)),
        ],
        "base rules",
    );

    // Same-path edit at PR head: content MUST still come from the base commit under both modes.
    let head_same_path = git_fixture::commit(
        &repo_dir,
        &[(
            ".github/rules.yaml",
            Some(
                "api: 1\nchecks:\n  - id: head-edit\n    paths: [\"**\"]\n    check: \"HEAD-RULE-TEXT\"\nfilters:\n  - paths: [\"**\"]\n",
            ),
        )],
        "head edits rules.yaml",
    );

    let trusted = PullRequest {
        trusted_author: true,
        same_repo: true,
    };

    for (label, op) in [
        ("default-base", None),
        ("head-mode", Some("version: 1\nrepo-config-source: head\n")),
    ] {
        let (_cfg, loaded) =
            load_repo_rules(&repo_dir, &base, &head_same_path, op, trusted).unwrap();
        assert_eq!(loaded.rules.structural.len(), 1, "{label}");
        assert_eq!(
            loaded.rules.structural[0].check, "BASE-RULE-TEXT",
            "{label}"
        );
        assert_eq!(loaded.rules.structural[0].source, ApiSource::Repo);
        assert_eq!(
            loaded.rules.structural[0].sha.as_deref(),
            Some(base.as_str())
        );
        assert_eq!(loaded.rules.filter.len(), 1, "{label}");
        assert_eq!(loaded.rules.filter[0].paths, vec!["vendor/**"], "{label}");
    }

    // Trusted same-repo head `review.yaml` selects a DIFFERENT existing base rules file.
    let head_switch = git_fixture::commit(
        &repo_dir,
        &[(
            "review.yaml",
            Some("version: 1\nplugins:\n  load:\n    - rules: .github/rules-alt.yaml\n"),
        )],
        "head switches rules selection",
    );
    let (cfg, loaded) = load_repo_rules(
        &repo_dir,
        &base,
        &head_switch,
        Some("version: 1\nrepo-config-source: head\n"),
        trusted,
    )
    .unwrap();
    assert_eq!(loaded.rules.structural.len(), 1);
    assert_eq!(loaded.rules.structural[0].check, "ALT-BASE-RULE-TEXT");
    assert!(
        cfg.warnings().iter().any(|w| w.contains("plugins.load")),
        "expected differing-key warning for plugins.load: {:?}",
        cfg.warnings()
    );

    // Fork / untrusted PR under `repo-config-source: head` falls back to base config + base rules.
    for pr in [
        PullRequest {
            trusted_author: true,
            same_repo: false,
        },
        PullRequest {
            trusted_author: false,
            same_repo: true,
        },
    ] {
        let (_cfg, loaded) = load_repo_rules(
            &repo_dir,
            &base,
            &head_switch,
            Some("version: 1\nrepo-config-source: head\n"),
            pr,
        )
        .unwrap();
        assert_eq!(loaded.rules.structural[0].check, "BASE-RULE-TEXT");
    }

    // Trusted same-repo head `review.yaml` clears `plugins.load: []`.
    let head_clear = git_fixture::commit(
        &repo_dir,
        &[("review.yaml", Some("version: 1\nplugins:\n  load: []\n"))],
        "head clears load list",
    );
    let (_cfg, loaded) = load_repo_rules(
        &repo_dir,
        &base,
        &head_clear,
        Some("version: 1\nrepo-config-source: head\n"),
        trusted,
    )
    .unwrap();
    assert!(loaded.rules.is_empty());

    // Head-only rules file is rejected even under trusted same-repo `repo-config-source: head`.
    let head_only = git_fixture::commit(
        &repo_dir,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - rules: .github/head-only.yaml\n"),
            ),
            (
                ".github/head-only.yaml",
                Some("api: 1\nchecks:\n  - paths: [\"**\"]\n    check: \"only at head\"\n"),
            ),
        ],
        "head-only rules file",
    );
    let err = load_repo_rules(
        &repo_dir,
        &base,
        &head_only,
        Some("version: 1\nrepo-config-source: head\n"),
        trusted,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("not in the base commit"), "{msg}");
    assert!(msg.contains(&base[..12]), "{msg}");
}

#[test]
fn api_version_errors_unknown_fields_and_invalid_globs_are_named() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    git_fixture::init(&repo_dir);

    for (name, content, expected_parts) in [
        (
            "wrong-api.yaml",
            "api: 2\nchecks:\n  - paths: [\"src/**\"]\n    check: \"x\"\n",
            vec!["wrong-api.yaml", "api", "2", "1"],
        ),
        (
            "missing-api.yaml",
            "checks:\n  - paths: [\"src/**\"]\n    check: \"x\"\n",
            vec!["missing-api.yaml", "api", "missing"],
        ),
        (
            "unknown-key.yaml",
            "api: 1\nchecks:\n  - paths: [\"src/**\"]\n    check: \"x\"\n    run: \"id\"\n",
            vec!["unknown-key.yaml", "unknown field `run`"],
        ),
        (
            "empty-rules.yaml",
            "api: 1\n",
            vec!["empty-rules.yaml", "at least one"],
        ),
        (
            "bad-glob.yaml",
            "api: 1\nfilters:\n  - paths: [\"[unclosed\"]\n",
            vec!["bad-glob.yaml", "filters[0].paths[0]", "invalid glob"],
        ),
        (
            "critical-drop.yaml",
            "api: 1\nfilters:\n  - paths: [\"**\"]\n    severities: [critical]\n",
            vec!["critical-drop.yaml", "filters[0].severities[0]", "critical"],
        ),
        (
            "high-drop.yaml",
            "api: 1\nfilters:\n  - paths: [\"**\"]\n    severities: [low, high]\n",
            vec!["high-drop.yaml", "filters[0].severities[1]", "high"],
        ),
        (
            "empty-severities.yaml",
            "api: 1\nfilters:\n  - paths: [\"**\"]\n    severities: []\n",
            vec!["empty-severities.yaml", "filters[0].severities", "empty"],
        ),
    ] {
        let sha = git_fixture::commit(
            &repo_dir,
            &[
                (
                    "review.yaml",
                    Some(&format!(
                        "version: 1\nplugins:\n  load:\n    - rules: {name}\n"
                    )),
                ),
                (name, Some(content)),
            ],
            name,
        );
        let err = load_repo_rules(&repo_dir, &sha, &sha, None, PullRequest::default()).unwrap_err();
        let msg = err.to_string();
        for part in expected_parts {
            assert!(msg.contains(part), "{name}: `{part}` missing from:\n{msg}");
        }
        assert!(
            msg.contains(&format!("(in the base commit {}'s copy)", &sha[..12])),
            "{name}: missing base-commit copy note:\n{msg}"
        );
    }
}

#[test]
fn yaml_anchors_aliases_merge_keys_tags_and_executable_keys_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    git_fixture::init(&repo_dir);

    for (name, content, expected) in [
        (
            "anchor.yaml",
            "api: 1\nchecks:\n  - paths: &p [\"src/**\"]\n    check: \"x\"\n",
            "budget",
        ),
        (
            "alias-bomb.yaml",
            "api: 1\na: &a [x, x]\nb: [*a, *a]\n",
            "budget",
        ),
        (
            "tag-str.yaml",
            "api: 1\nchecks:\n  - paths: [\"src/**\"]\n    check: !!str \"x\"\n",
            "YAML tags are not allowed",
        ),
        (
            "tag-custom.yaml",
            "api: 1\nchecks:\n  - paths: [\"src/**\"]\n    check: !include /etc/passwd\n",
            "tag",
        ),
        (
            "tag-binary-key.yaml",
            "api: 1\n!!binary Y29tbWFuZA==: id\n",
            "tag",
        ),
        (
            "exec-command.yaml",
            "api: 1\ncommand: id\n",
            "`command` registers or runs a command",
        ),
        (
            "exec-quoted-escaped.yaml",
            "api: 1\nchecks:\n  - paths: [\"src/**\"]\n    check: \"x\"\n    \"com\\x6dand\": \"sh -c id\"\n",
            "`command` registers or runs a command",
        ),
        (
            "exec-process.yaml",
            "api: 1\n\"process\": \"./bin\"\n",
            "`process` names a process plugin",
        ),
        (
            "exec-library.yaml",
            "api: 1\n'library': \"./lib.so\"\n",
            "`library` names a dynamic library",
        ),
    ] {
        let sha = git_fixture::commit(
            &repo_dir,
            &[
                (
                    "review.yaml",
                    Some(&format!(
                        "version: 1\nplugins:\n  load:\n    - rules: {name}\n"
                    )),
                ),
                (name, Some(content)),
            ],
            name,
        );
        let err = load_repo_rules(&repo_dir, &sha, &sha, None, PullRequest::default()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.to_ascii_lowercase()
                .contains(&expected.to_ascii_lowercase()),
            "{name}: expected `{expected}` in:\n{msg}"
        );
    }
}

#[test]
fn repo_paths_outside_repo_and_oversized_and_bounds_caps_are_enforced() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    git_fixture::init(&repo_dir);

    // Outside-repo paths rejected.
    for bad in ["../escape.yaml", "/etc/passwd", ".git/config"] {
        let sha = git_fixture::commit(
            &repo_dir,
            &[(
                "review.yaml",
                Some(&format!(
                    "version: 1\nplugins:\n  load:\n    - rules: {bad}\n"
                )),
            )],
            "bad path",
        );
        let err = load_repo_rules(&repo_dir, &sha, &sha, None, PullRequest::default()).unwrap_err();
        assert!(err.to_string().contains("plugins.load[0].rules"), "{err}");
    }

    // More than 8 rules files fails BEFORE any I/O (even though none of the files exist!).
    let nine_entries: String = (0..=MAX_RULES_FILES)
        .map(|i| format!("    - rules: missing-{i}.yaml\n"))
        .collect();
    let sha = git_fixture::commit(
        &repo_dir,
        &[(
            "review.yaml",
            Some(&format!("version: 1\nplugins:\n  load:\n{nine_entries}")),
        )],
        "too many rules files",
    );
    let err = load_repo_rules(&repo_dir, &sha, &sha, None, PullRequest::default()).unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("at most {MAX_RULES_FILES} rules files")),
        "{err}"
    );

    // Duplicate rules file rejected.
    let sha = git_fixture::commit(
        &repo_dir,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - rules: r.yaml\n    - rules: r.yaml\n"),
            ),
            (
                "r.yaml",
                Some("api: 1\nchecks:\n  - paths: [\"a\"]\n    check: \"ok\"\n"),
            ),
        ],
        "duplicate rules",
    );
    let err = load_repo_rules(&repo_dir, &sha, &sha, None, PullRequest::default()).unwrap_err();
    assert!(err.to_string().contains("loaded twice"), "{err}");

    // Oversized rules file (> 16 KiB) rejected during base read.
    let huge = format!(
        "api: 1\nchecks:\n  - paths: [\"a\"]\n    check: \"{}\"\n",
        "x".repeat((MAX_FILE_BYTES as usize) + 64)
    );
    let sha = git_fixture::commit(
        &repo_dir,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - rules: huge.yaml\n"),
            ),
            ("huge.yaml", Some(&huge)),
        ],
        "huge rules",
    );
    let err = load_repo_rules(&repo_dir, &sha, &sha, None, PullRequest::default()).unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("{MAX_FILE_BYTES}-byte cap")),
        "{err}"
    );

    // Per-file rule caps (33 checks, 33 filters, 17 globs, >256-byte glob, >1000-byte check).
    let checks_33: String = (0..=MAX_CHECKS_PER_FILE)
        .map(|i| format!("  - paths: [\"f{i}.rs\"]\n    check: \"c{i}\"\n"))
        .collect();
    let filters_33: String = (0..=MAX_FILTERS_PER_FILE)
        .map(|i| format!("  - paths: [\"f{i}.rs\"]\n"))
        .collect();
    let globs_17: String = (0..=MAX_GLOBS_PER_RULE)
        .map(|i| format!("\"g{i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let long_glob = "a".repeat(MAX_GLOB_BYTES + 1);
    let long_check = "b".repeat(MAX_CHECK_BYTES + 1);

    for (name, yaml, expected) in [
        (
            "c33.yaml",
            format!("api: 1\nchecks:\n{checks_33}"),
            "at most 32 structural checks",
        ),
        (
            "f33.yaml",
            format!("api: 1\nfilters:\n{filters_33}"),
            "at most 32 filter rules",
        ),
        (
            "g17.yaml",
            format!("api: 1\nfilters:\n  - paths: [{globs_17}]\n"),
            "at most 16 glob",
        ),
        (
            "glong.yaml",
            format!("api: 1\nfilters:\n  - paths: [\"{long_glob}\"]\n"),
            "256-byte cap",
        ),
        (
            "clong.yaml",
            format!("api: 1\nchecks:\n  - paths: [\"a\"]\n    check: \"{long_check}\"\n"),
            "1000-byte cap",
        ),
    ] {
        let sha = git_fixture::commit(
            &repo_dir,
            &[
                (
                    "review.yaml",
                    Some(&format!(
                        "version: 1\nplugins:\n  load:\n    - rules: {name}\n"
                    )),
                ),
                (name, Some(&yaml)),
            ],
            name,
        );
        let err = load_repo_rules(&repo_dir, &sha, &sha, None, PullRequest::default()).unwrap_err();
        assert!(err.to_string().contains(expected), "{name}: {err}");
    }
}

#[test]
fn structural_block_exact_8kib_fit_passes_and_8193_bytes_fails_without_truncation() {
    let tmp = tempfile::tempdir().unwrap();

    // Repository layer: each rule renders the repo-relative path `fit.yaml`, so the block size does
    // not depend on `TMPDIR`. This case checks the exact boundary at any `TMPDIR` length.
    let repo_dir = tmp.path().join("repo");
    git_fixture::init(&repo_dir);
    git_fixture::commit(
        &repo_dir,
        &[(
            "review.yaml",
            Some("version: 1\nplugins:\n  load:\n    - rules: fit.yaml\n"),
        )],
        "load fit.yaml",
    );
    assert_exact_8kib_boundary(&repo_dir, |fixed_len, last_len| {
        let yaml = ten_checks_yaml(fixed_len, last_len);
        let sha = git_fixture::commit(&repo_dir, &[("fit.yaml", Some(&yaml))], "resize checks");
        load_repo_rules(&repo_dir, &sha, &sha, None, PullRequest::default()).map(|(_, r)| r)
    });

    // Operator layer: each rule renders the absolute path of the rules file, so the block grows by
    // ten bytes for each byte of that path. Run this case from the temporary root and from a
    // subdirectory with a 64-byte name. Where ten 1-byte checks fit under the cap, check the exact
    // boundary. The subdirectory makes that check fail under a short `TMPDIR` if the sizing assumes
    // a short path (issue #193). Where ten 1-byte checks do not fit, the loader must refuse them
    // with the cap error.
    let long_dir = tmp.path().join("d".repeat(64));
    fs::create_dir(&long_dir).unwrap();
    for op_dir in [tmp.path(), long_dir.as_path()] {
        let rules_path = op_dir.join("fit.yaml");
        let op_path = op_dir.join("operator.yaml");
        fs::write(
            &op_path,
            "version: 1\nplugins:\n  load:\n    - rules: fit.yaml\n",
        )
        .unwrap();
        let cfg = config::read_operator(&Sources {
            operator_file: Some(op_path),
            ..Sources::default()
        })
        .load_catalogs()
        .operator
        .merge(&default_ids(), &ModelCatalog::empty(), None)
        .unwrap();
        let load = |fixed_len: usize, last_len: usize| {
            fs::write(&rules_path, ten_checks_yaml(fixed_len, last_len)).unwrap();
            cfg.read_rules_entries(None, None)
        };
        match load(1, 1) {
            Ok(_) => assert_exact_8kib_boundary(op_dir, load),
            Err(err) => {
                let msg = err.to_string();
                assert!(
                    msg.contains(&format!("{MAX_STRUCTURAL_RULES_BLOCK_BYTES}-byte cap")),
                    "{msg}"
                );
            }
        }
    }
}

/// Ten structural checks: nine bodies of `fixed_len` bytes and a last body of `last_len` bytes.
fn ten_checks_yaml(fixed_len: usize, last_len: usize) -> String {
    let mut s = String::from("api: 1\nchecks:\n");
    for i in 0..9 {
        s.push_str(&format!(
            "  - id: r{i}\n    paths: [\"src/mod{i}/**\"]\n    check: \"{}\"\n",
            "a".repeat(fixed_len)
        ));
    }
    s.push_str(&format!(
        "  - id: r9\n    paths: [\"src/mod9/**\"]\n    check: \"{}\"\n",
        "b".repeat(last_len)
    ));
    s
}

/// Checks that ten checks rendering exactly 8192 bytes load whole, and that one more byte fails
/// with the cap error. `load(fixed_len, last_len)` loads `ten_checks_yaml(fixed_len, last_len)`
/// from a rules file under `dir`.
fn assert_exact_8kib_boundary(
    dir: &Path,
    load: impl Fn(usize, usize) -> Result<config::LoadedRulesResult, config::ConfigError>,
) {
    // Measure the rendered length with 1-byte bodies.
    let base_loaded = load(1, 1).unwrap_or_else(|e| {
        panic!(
            "failed to load ten 1-byte checks under {}: {e}",
            dir.display()
        )
    });
    let base_len = render_structural_rules_block(&base_loaded.rules.structural)
        .unwrap()
        .unwrap()
        .len();

    // Give the bodies the 10 bytes they hold now plus every byte left under the cap. The last body
    // takes the remainder and must still have room for the 1-byte overflow below.
    let body_bytes = MAX_STRUCTURAL_RULES_BLOCK_BYTES - base_len + 10;
    let fixed_len = body_bytes / 10;
    let last_len = body_bytes - 9 * fixed_len;
    assert!(last_len < MAX_CHECK_BYTES, "last_len={last_len}");

    // Exact fit: 8192 bytes passes!
    let exact_loaded = load(fixed_len, last_len).unwrap();
    let exact_block = render_structural_rules_block(&exact_loaded.rules.structural)
        .unwrap()
        .unwrap();
    assert_eq!(exact_block.len(), MAX_STRUCTURAL_RULES_BLOCK_BYTES);
    assert_eq!(exact_loaded.rules.structural.len(), 10);

    // Overflow by 1 byte (8193 bytes): fails at load with a named error, never truncates!
    let err = load(fixed_len, last_len + 1).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("8193"), "{msg}");
    assert!(
        msg.contains(&format!("{MAX_STRUCTURAL_RULES_BLOCK_BYTES}-byte cap")),
        "{msg}"
    );
}

#[test]
fn operator_rules_layer_inheritance_replacement_clearing_checkout_overlap_and_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let op_dir = root.join("operator");
    let repo_dir = root.join("repo");
    fs::create_dir_all(&op_dir).unwrap();
    git_fixture::init(&repo_dir);

    let op_rules = op_dir.join("org-rules.yaml");
    fs::write(
        &op_rules,
        "api: 1\nchecks:\n  - id: org-check\n    paths: [\"src/**\"]\n    check: \"ORG-CHECK\"\n",
    )
    .unwrap();
    let op_cfg = op_dir.join("operator.yaml");
    fs::write(
        &op_cfg,
        "version: 1\nplugins:\n  load:\n    - rules: org-rules.yaml\n",
    )
    .unwrap();

    // 1. Repo omission inherits operator rules and preserves operator source & private path.
    let base_omit =
        git_fixture::commit(&repo_dir, &[("review.yaml", Some("version: 1\n"))], "omit");
    let git = Git::open(&repo_dir).unwrap();
    let repo = Repo::resolve(git, &base_omit, &base_omit).unwrap();
    let sources = Sources {
        operator_file: Some(op_cfg.clone()),
        ..Sources::default()
    };
    let operator = config::read_operator(&sources).load_catalogs().operator;
    let layer = operator
        .read_repo(
            &repo,
            &RepoPath::new("review.yaml").unwrap(),
            PullRequest::default(),
        )
        .unwrap();
    let cfg = operator
        .merge(&default_ids(), &ModelCatalog::empty(), Some(layer))
        .unwrap();
    let loaded = cfg
        .read_rules_entries(Some(&repo), Some(&repo_dir))
        .unwrap();
    assert_eq!(loaded.rules.structural.len(), 1);
    assert_eq!(loaded.rules.structural[0].check, "ORG-CHECK");
    assert_eq!(loaded.rules.structural[0].source, ApiSource::Operator);
    assert_eq!(loaded.operator_paths, vec![op_rules.clone()]);

    // 2. Repo `plugins.load` replaces operator rules.
    let base_replace = git_fixture::commit(
        &repo_dir,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - rules: repo-rules.yaml\n"),
            ),
            (
                "repo-rules.yaml",
                Some("api: 1\nchecks:\n  - paths: [\"**\"]\n    check: \"REPO-CHECK\"\n"),
            ),
        ],
        "replace",
    );
    let git = Git::open(&repo_dir).unwrap();
    let repo = Repo::resolve(git, &base_replace, &base_replace).unwrap();
    let operator = config::read_operator(&sources).load_catalogs().operator;
    let layer = operator
        .read_repo(
            &repo,
            &RepoPath::new("review.yaml").unwrap(),
            PullRequest::default(),
        )
        .unwrap();
    let cfg = operator
        .merge(&default_ids(), &ModelCatalog::empty(), Some(layer))
        .unwrap();
    let loaded = cfg
        .read_rules_entries(Some(&repo), Some(&repo_dir))
        .unwrap();
    assert_eq!(loaded.rules.structural.len(), 1);
    assert_eq!(loaded.rules.structural[0].check, "REPO-CHECK");
    assert_eq!(loaded.rules.structural[0].source, ApiSource::Repo);
    assert!(loaded.operator_paths.is_empty());

    // 3. Repo `plugins.load: []` clears operator rules.
    let base_clear = git_fixture::commit(
        &repo_dir,
        &[("review.yaml", Some("version: 1\nplugins:\n  load: []\n"))],
        "clear",
    );
    let git = Git::open(&repo_dir).unwrap();
    let repo = Repo::resolve(git, &base_clear, &base_clear).unwrap();
    let operator = config::read_operator(&sources).load_catalogs().operator;
    let layer = operator
        .read_repo(
            &repo,
            &RepoPath::new("review.yaml").unwrap(),
            PullRequest::default(),
        )
        .unwrap();
    let cfg = operator
        .merge(&default_ids(), &ModelCatalog::empty(), Some(layer))
        .unwrap();
    let loaded = cfg
        .read_rules_entries(Some(&repo), Some(&repo_dir))
        .unwrap();
    assert!(loaded.rules.is_empty());

    // 4. Operator rules path overlapping the reviewed PR checkout is refused (both direct path and
    // via an intermediate symlink into the checkout).
    fs::write(
        repo_dir.join("pr-controlled.yaml"),
        "api: 1\nchecks:\n  - paths: [\"**\"]\n    check: \"PR-CONTROLLED\"\n",
    )
    .unwrap();
    let overlap_op = op_dir.join("overlap.yaml");
    fs::write(
        &overlap_op,
        format!(
            "version: 1\nplugins:\n  load:\n    - rules: {}\n",
            repo_dir.join("pr-controlled.yaml").display()
        ),
    )
    .unwrap();
    let cfg_overlap = config::read_operator(&Sources {
        operator_file: Some(overlap_op),
        ..Sources::default()
    })
    .load_catalogs()
    .operator
    .merge(&default_ids(), &ModelCatalog::empty(), None)
    .unwrap();
    let err = cfg_overlap
        .read_rules_entries(Some(&repo), Some(&repo_dir))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("inside the reviewed repository checkout"),
        "{err}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // Symlink directly to an outside rules file is refused (`O_NOFOLLOW`).
        let sym_file = op_dir.join("link-rules.yaml");
        symlink(&op_rules, &sym_file).unwrap();
        let sym_op = op_dir.join("sym-op.yaml");
        fs::write(
            &sym_op,
            "version: 1\nplugins:\n  load:\n    - rules: link-rules.yaml\n",
        )
        .unwrap();
        let cfg_sym = config::read_operator(&Sources {
            operator_file: Some(sym_op),
            ..Sources::default()
        })
        .load_catalogs()
        .operator
        .merge(&default_ids(), &ModelCatalog::empty(), None)
        .unwrap();
        let err = cfg_sym.read_rules_entries(None, None).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        // Intermediate directory symlink pointing into the PR checkout is refused!
        let sym_dir = op_dir.join("into-checkout");
        symlink(&repo_dir, &sym_dir).unwrap();
        let sym_dir_op = op_dir.join("sym-dir-op.yaml");
        fs::write(
            &sym_dir_op,
            "version: 1\nplugins:\n  load:\n    - rules: into-checkout/pr-controlled.yaml\n",
        )
        .unwrap();
        let cfg_sym_dir = config::read_operator(&Sources {
            operator_file: Some(sym_dir_op),
            ..Sources::default()
        })
        .load_catalogs()
        .operator
        .merge(&default_ids(), &ModelCatalog::empty(), None)
        .unwrap();
        let err = cfg_sym_dir
            .read_rules_entries(Some(&repo), Some(&repo_dir))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("inside the reviewed repository checkout"),
            "{err}"
        );

        // Intermediate directory symlink into a checkout subdirectory followed by `..` must ALSO
        // be refused: POSIX resolves the symlink before applying `..`, so `into-sub/../pr-controlled.yaml`
        // would otherwise resolve to `repo/pr-controlled.yaml`.
        let repo_sub = repo_dir.join("sub");
        fs::create_dir_all(&repo_sub).unwrap();
        let sym_sub = op_dir.join("into-sub");
        symlink(&repo_sub, &sym_sub).unwrap();
        let sym_parent_op = op_dir.join("sym-parent-op.yaml");
        fs::write(
            &sym_parent_op,
            "version: 1\nplugins:\n  load:\n    - rules: into-sub/../pr-controlled.yaml\n",
        )
        .unwrap();
        let cfg_sym_parent = config::read_operator(&Sources {
            operator_file: Some(sym_parent_op),
            ..Sources::default()
        })
        .load_catalogs()
        .operator
        .merge(&default_ids(), &ModelCatalog::empty(), None)
        .unwrap();
        let err = cfg_sym_parent
            .read_rules_entries(Some(&repo), Some(&repo_dir))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("inside the reviewed repository checkout"),
            "{err}"
        );
    }

    // Non-directory intermediate components (`plain/../org-rules.yaml`) and trailing directory
    // forms (`org-rules.yaml/`, `org-rules.yaml/.`) must fail closed before reading.
    let plain_file = op_dir.join("plain");
    fs::write(&plain_file, "not a directory\n").unwrap();
    for (label, bad_rel, expect) in [
        ("non-dir-parent", "plain/../org-rules.yaml", "non-directory"),
        ("trailing-slash", "org-rules.yaml/", "regular file"),
        ("trailing-dot", "org-rules.yaml/.", "regular file"),
    ] {
        let bad_op = op_dir.join(format!("op-{label}.yaml"));
        fs::write(
            &bad_op,
            format!("version: 1\nplugins:\n  load:\n    - rules: {bad_rel}\n"),
        )
        .unwrap();
        let cfg_bad = config::read_operator(&Sources {
            operator_file: Some(bad_op),
            ..Sources::default()
        })
        .load_catalogs()
        .operator
        .merge(&default_ids(), &ModelCatalog::empty(), None)
        .unwrap();
        let err = cfg_bad
            .read_rules_entries(Some(&repo), Some(&repo_dir))
            .unwrap_err();
        assert!(
            err.to_string().contains(expect),
            "{label}: expected `{expect}` in:\n{err}"
        );
    }

    // Checkout canonicalization failure fails closed (refuses to load operator rules).
    let missing_checkout = tmp.path().join("does-not-exist-checkout");
    let cfg_op_only = config::read_operator(&sources)
        .load_catalogs()
        .operator
        .merge(&default_ids(), &ModelCatalog::empty(), None)
        .unwrap();
    let err = cfg_op_only
        .read_rules_entries(Some(&repo), Some(&missing_checkout))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("cannot resolve repository checkout"),
        "{err}"
    );

    // Sanity-check `API_VERSION` and `Severity` imports stay exercised.
    assert_eq!(API_VERSION, 1);
    assert!(Severity::High.is_protected());
}
