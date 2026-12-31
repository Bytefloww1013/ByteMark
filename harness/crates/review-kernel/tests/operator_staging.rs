//! Issue #300: operator-config resolution, validation and staging in Rust.
//!
//! Repository paths are pinned to the full base commit OID and never read the PR head or working
//! tree. External paths are snapshotted from a checked descriptor. Both stage into a fresh private
//! `0700` directory outside the checkout with exclusive `0600` files, and every failure names
//! `operator-config-file` and the raw path.

#![cfg(unix)]

#[path = "support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use git_fixture::{commit, git, init};
use review_kernel::config::{
    self, MAX_DECLARATIVE_BYTES, MAX_EXTERNAL_COMPANION_UP_DEPTH, MAX_FILE_BYTES,
    MAX_OPERATOR_COMPANIONS, OperatorConfigError, Sources, resolve_operator_config,
};

fn stage(
    raw_path: &str,
    repo_root: &Path,
    base_sha: &str,
    stage_dir: &Path,
) -> Result<Option<PathBuf>, OperatorConfigError> {
    resolve_operator_config(raw_path, repo_root, base_sha, stage_dir)
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn assert_outside_checkout(repo_root: &Path, staged: &Path) {
    let repo = fs::canonicalize(repo_root).unwrap();
    let staged = fs::canonicalize(staged).unwrap();
    assert!(
        !staged.starts_with(&repo),
        "staged path {} is inside repository {}",
        staged.display(),
        repo.display()
    );
}

fn assert_private_file(staged: &Path) {
    assert_eq!(mode(staged), 0o600, "staged file mode {}", staged.display());
    assert_eq!(
        mode(staged.parent().unwrap()),
        0o700,
        "staged parent mode {}",
        staged.parent().unwrap().display()
    );
}

fn assert_error_naming(error: &OperatorConfigError, raw_path: &str) {
    let message = error.to_string();
    assert!(
        message.contains("operator-config-file"),
        "error should name operator-config-file: {message}"
    );
    assert!(
        message.contains(raw_path),
        "error should name raw path {raw_path}: {message}"
    );
}

#[test]
fn base_commit_pinning_ignores_pr_head_for_relative_and_in_repo_absolute_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[(
            ".github/operator-review.yaml",
            Some("version: 1\n# BASE_TRUSTED_MARKER\n"),
        )],
        "base",
    );
    let head = commit(
        &repo_dir,
        &[(
            ".github/operator-review.yaml",
            Some("version: 1\n# PR_HEAD_TAMPERED_MARKER\n"),
        )],
        "head",
    );
    assert!(
        fs::read_to_string(repo_dir.join(".github/operator-review.yaml"))
            .unwrap()
            .contains("PR_HEAD_TAMPERED_MARKER")
    );
    assert_ne!(base, head);

    let stage_dir = root.join("runner-temp/config");
    let staged = stage(".github/operator-review.yaml", &repo_dir, &base, &stage_dir)
        .unwrap()
        .expect("relative path stages");
    assert_eq!(
        fs::read_to_string(&staged).unwrap(),
        "version: 1\n# BASE_TRUSTED_MARKER\n"
    );
    assert_outside_checkout(&repo_dir, &staged);
    assert_private_file(&staged);

    let abs_in_repo = repo_dir.join(".github/operator-review.yaml");
    let staged_abs = stage(
        abs_in_repo.to_str().unwrap(),
        &repo_dir,
        &base,
        &root.join("runner-temp/config2"),
    )
    .unwrap()
    .expect("in-repo absolute path stages");
    assert_eq!(
        fs::read_to_string(&staged_abs).unwrap(),
        "version: 1\n# BASE_TRUSTED_MARKER\n"
    );
    assert_outside_checkout(&repo_dir, &staged_abs);

    // A file added only on the PR head is missing at the base commit.
    let head_only = commit(
        &repo_dir,
        &[("only-head.yaml", Some("version: 1\n"))],
        "head only",
    );
    assert!(!head_only.is_empty());
    let err = stage(
        "only-head.yaml",
        &repo_dir,
        &base,
        &root.join("runner-temp/config3"),
    )
    .unwrap_err();
    assert_error_naming(&err, "only-head.yaml");
    assert!(err.to_string().starts_with("Missing "), "{err}");
}

#[test]
fn mutable_refs_and_short_oids_are_refused_while_full_oids_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            ("op.yaml", Some("version: 1\n# FILE_NAMED_HEAD_BASE\n")),
            ("HEAD", Some("version: 1\n# FILE_NAMED_HEAD\n")),
            ("dir/nested.txt", Some("x\n")),
        ],
        "base",
    );
    let base_with_symlink = {
        symlink("op.yaml", repo_dir.join("sym")).unwrap();
        git(&repo_dir, &["add", "sym"]);
        git(&repo_dir, &["commit", "-q", "-m", "symlink"]);
        git(&repo_dir, &["rev-parse", "HEAD"])
    };
    git(
        &repo_dir,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{base},submod"),
        ],
    );
    git(&repo_dir, &["commit", "-q", "-m", "gitlink"]);
    let pinned = git(&repo_dir, &["rev-parse", "HEAD"]);
    // Move the mutable branch past the pinned commit.
    fs::write(repo_dir.join("HEAD"), "version: 1\n# MUTATED_MAIN\n").unwrap();
    commit(&repo_dir, &[], "mutate main");

    let stage_dir = root.join("stage");
    let staged = stage("HEAD", &repo_dir, &pinned, &stage_dir)
        .unwrap()
        .expect("a file literally named HEAD stages from the pinned OID");
    assert!(
        fs::read_to_string(&staged)
            .unwrap()
            .contains("FILE_NAMED_HEAD")
    );

    let other_full_oid = stage("HEAD", &repo_dir, &base_with_symlink, &stage_dir)
        .unwrap()
        .expect("any existing full commit OID is accepted");
    assert!(
        fs::read_to_string(other_full_oid)
            .unwrap()
            .contains("FILE_NAMED_HEAD")
    );
    for bad_ref in [
        "main".to_string(),
        "HEAD".to_string(),
        pinned[..12].to_string(),
        format!("{pinned}~0"),
    ] {
        let err = stage("HEAD", &repo_dir, &bad_ref, &stage_dir).unwrap_err();
        assert_error_naming(&err, "HEAD");
        assert!(
            err.to_string().contains("full 40- or 64-character hex"),
            "{bad_ref}: {err}"
        );
    }
    let missing_oid = "f".repeat(40);
    let err = stage("HEAD", &repo_dir, &missing_oid, &stage_dir).unwrap_err();
    assert_error_naming(&err, "HEAD");
    assert!(err.to_string().starts_with("Failed to read "), "{err}");

    // A 64-hex branch name in a SHA-1 repository resolves to a 40-hex commit and is refused.
    let hex64 = "a".repeat(64);
    git(&repo_dir, &["branch", &hex64, &pinned]);
    let err = stage("HEAD", &repo_dir, &hex64, &stage_dir).unwrap_err();
    assert_error_naming(&err, "HEAD");
    assert!(err.to_string().contains("resolved to commit"), "{err}");

    for bad_path in ["sym", "dir", "submod", "../op.yaml", "-flag", ":rev"] {
        let err = stage(bad_path, &repo_dir, &pinned, &stage_dir).unwrap_err();
        assert_error_naming(&err, bad_path);
    }
}

#[test]
fn outside_regular_file_is_snapshotted_with_private_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let outside = root.join("workflow-operator.yaml");
    let original = "version: 1\n# EXTERNAL_TRUSTED\n";
    fs::write(&outside, original).unwrap();

    let stage_dir = root.join("stage");
    let staged = stage(outside.to_str().unwrap(), &repo_dir, "", &stage_dir)
        .unwrap()
        .expect("external file stages");
    assert_ne!(staged, outside);
    assert!(staged.starts_with(&stage_dir));
    assert_eq!(fs::read_to_string(&staged).unwrap(), original);
    assert_private_file(&staged);
    assert_outside_checkout(&repo_dir, &staged);

    // Replacing the source after staging does not change the snapshot.
    fs::write(&outside, "version: 1\n# REPLACED_AFTER_VALIDATION\n").unwrap();
    assert_eq!(fs::read_to_string(&staged).unwrap(), original);

    // Staging again makes a fresh private directory instead of overwriting the first snapshot.
    let staged_again = stage(outside.to_str().unwrap(), &repo_dir, "", &stage_dir)
        .unwrap()
        .unwrap();
    assert_ne!(staged_again.parent(), staged.parent());
    assert_eq!(
        fs::read_to_string(&staged_again).unwrap(),
        "version: 1\n# REPLACED_AFTER_VALIDATION\n"
    );
    assert_eq!(fs::read_to_string(&staged).unwrap(), original);

    assert!(stage("", &repo_dir, "", &stage_dir).unwrap().is_none());
    for raw in ["   ", "a\0b"] {
        let err = stage(raw, &repo_dir, "", &stage_dir).unwrap_err();
        assert!(err.to_string().contains("operator-config-file"), "{err}");
    }
}

#[test]
fn external_config_with_companions_and_prompt_graph_is_snapshotted() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let ops = root.join("external/ops");
    let shared = root.join("external/shared");
    let profiles = root.join("external/profiles");
    let prompts = root.join("external/prompts");
    let skills = root.join("external/skills");
    for path in [&ops, &shared, &profiles, &prompts, &skills] {
        fs::create_dir_all(path).unwrap();
    }
    let main = ops.join("operator.yaml");
    let main_text = "version: 1\nplugins:\n  load:\n    - catalog: ../shared/catalog.yaml\n    - rules: rules.yaml\n    - profile: ../profiles/profile.json\n    - skill: ../skills\n# ORIGINAL_MAIN\n";
    fs::write(&main, main_text).unwrap();
    fs::write(
        shared.join("catalog.yaml"),
        "models: []\n# ORIGINAL_CATALOG\n",
    )
    .unwrap();
    fs::write(ops.join("rules.yaml"), "version: 1\n# ORIGINAL_RULES\n").unwrap();
    let profile = profiles.join("profile.json");
    let profile_text = r#"{"api": 1, "name": "default", "prompt": "../prompts/reviewer.md"}"#;
    fs::write(&profile, profile_text).unwrap();
    let prompt = prompts.join("reviewer.md");
    let prompt_text = "---\napi: 1\n---\nORIGINAL_PROMPT\n";
    fs::write(&prompt, prompt_text).unwrap();
    let skill = skills.join("SKILL.md");
    let skill_text = "---\napi: 1\nname: custom\n---\nORIGINAL_SKILL\n";
    fs::write(&skill, skill_text).unwrap();

    let staged = stage(main.to_str().unwrap(), &repo_dir, "", &root.join("stage"))
        .unwrap()
        .expect("external config stages");
    assert_eq!(fs::read_to_string(&staged).unwrap(), main_text);
    let staged_root = staged.parent().unwrap().parent().unwrap();
    // Main is under the `d` prefix for one leading `..`; companions resolve from its directory.
    assert_eq!(staged.file_name().unwrap(), "operator.yaml");
    assert_eq!(staged.parent().unwrap().file_name().unwrap(), "d");
    assert_eq!(
        fs::read_to_string(staged_root.join("shared/catalog.yaml")).unwrap(),
        "models: []\n# ORIGINAL_CATALOG\n"
    );
    assert_eq!(
        fs::read_to_string(staged.parent().unwrap().join("rules.yaml")).unwrap(),
        "version: 1\n# ORIGINAL_RULES\n"
    );
    let staged_profile = staged_root.join("profiles/profile.json");
    assert_eq!(fs::read_to_string(&staged_profile).unwrap(), profile_text);
    assert_eq!(
        fs::read_to_string(staged_root.join("prompts/reviewer.md")).unwrap(),
        prompt_text
    );
    assert_eq!(
        fs::read_to_string(staged_root.join("skills/SKILL.md")).unwrap(),
        skill_text
    );
    for file in [
        &staged,
        &staged_root.join("shared/catalog.yaml"),
        &staged.parent().unwrap().join("rules.yaml"),
        &staged_profile,
        &staged_root.join("prompts/reviewer.md"),
        &staged_root.join("skills/SKILL.md"),
    ] {
        assert_eq!(mode(file), 0o600, "staged file mode {}", file.display());
    }

    // Replacing every external source after staging leaves the snapshot unchanged.
    fs::write(&main, "version: 1\n# REPLACED_MAIN\n").unwrap();
    fs::write(shared.join("catalog.yaml"), "# REPLACED_CATALOG\n").unwrap();
    fs::write(ops.join("rules.yaml"), "# REPLACED_RULES\n").unwrap();
    fs::write(
        &profile,
        r#"{"api": 1, "name": "default", "focus": "REPLACED"}"#,
    )
    .unwrap();
    fs::write(&prompt, "REPLACED_PROMPT\n").unwrap();
    fs::write(&skill, "REPLACED_SKILL\n").unwrap();
    assert_eq!(fs::read_to_string(&staged).unwrap(), main_text);
    assert_eq!(
        fs::read_to_string(staged_root.join("shared/catalog.yaml")).unwrap(),
        "models: []\n# ORIGINAL_CATALOG\n"
    );
    assert_eq!(
        fs::read_to_string(staged.parent().unwrap().join("rules.yaml")).unwrap(),
        "version: 1\n# ORIGINAL_RULES\n"
    );
    assert_eq!(fs::read_to_string(&staged_profile).unwrap(), profile_text);
    assert_eq!(
        fs::read_to_string(staged_root.join("prompts/reviewer.md")).unwrap(),
        prompt_text
    );
    assert_eq!(
        fs::read_to_string(staged_root.join("skills/SKILL.md")).unwrap(),
        skill_text
    );
}

#[test]
fn staging_rejects_unsafe_destinations_without_touching_the_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("op.yaml", Some("version: 1\n"))], "base");
    let existing = repo_dir.join("existing-dir");
    fs::create_dir_all(&existing).unwrap();
    fs::write(existing.join("sentinel.txt"), "KEEP_ME\n").unwrap();
    let alias = root.join("alias");
    symlink(&existing, &alias).unwrap();
    let deep = repo_dir.join("deep");
    fs::create_dir_all(&deep).unwrap();
    let deep_alias = root.join("deep-alias");
    symlink(&deep, &deep_alias).unwrap();

    let cases: Vec<(&str, PathBuf)> = vec![
        ("direct in checkout", repo_dir.join("out")),
        ("symlink into checkout", alias.clone()),
        ("checkout child via symlink", alias.join("config")),
        ("parent via symlink", deep_alias.join("..").join("out")),
    ];
    for (label, stage_dir) in cases {
        let err = stage("op.yaml", &repo_dir, &base, &stage_dir).unwrap_err();
        assert_error_naming(&err, "op.yaml");
        assert!(
            err.to_string().contains("Unsafe staging directory"),
            "{label}: {err}"
        );
    }
    assert!(!repo_dir.join("out").exists());
    assert!(!existing.join("config").exists());
    assert_eq!(
        fs::read_to_string(existing.join("sentinel.txt")).unwrap(),
        "KEEP_ME\n"
    );
}

#[test]
fn refusal_cases_name_operator_config_file_and_raw_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            (".github/operator-review.yaml", Some("version: 1\n")),
            (
                ".github/escape.yaml",
                Some("version: 1\nplugins:\n  load:\n    - catalog: ../../outside.yaml\n"),
            ),
            (
                ".github/sym-ref.yaml",
                Some("version: 1\nplugins:\n  load:\n    - catalog: sym.yaml\n"),
            ),
            ("dir/nested.txt", Some("x\n")),
        ],
        "base",
    );
    symlink("escape.yaml", repo_dir.join(".github/sym.yaml")).unwrap();
    let sym_base = {
        git(&repo_dir, &["add", ".github/sym.yaml"]);
        git(&repo_dir, &["commit", "-q", "-m", "companion symlink"]);
        git(&repo_dir, &["rev-parse", "HEAD"])
    };
    symlink("../README.md", repo_dir.join(".github/sym-op.yaml")).unwrap();
    let committed_sym = {
        git(&repo_dir, &["add", ".github/sym-op.yaml"]);
        git(&repo_dir, &["commit", "-q", "-m", "operator symlink"]);
        git(&repo_dir, &["rev-parse", "HEAD"])
    };
    assert_ne!(sym_base, committed_sym);

    let stage_dir = root.join("stage");
    let err = stage(".github/sym-op.yaml", &repo_dir, &committed_sym, &stage_dir).unwrap_err();
    assert_error_naming(&err, ".github/sym-op.yaml");
    let err = stage(".github/sym-ref.yaml", &repo_dir, &sym_base, &stage_dir).unwrap_err();
    assert_error_naming(&err, ".github/sym-ref.yaml");
    let err = stage(".github/escape.yaml", &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, ".github/escape.yaml");
    let err = stage("dir", &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, "dir");
    let err = stage("../outside.yaml", &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, "../outside.yaml");
    let err = stage("-flag", &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, "-flag");
    let err = stage(":rev", &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, ":rev");

    // Missing outside-workspace path.
    let missing = root.join("does-not-exist.yaml");
    let err = stage(missing.to_str().unwrap(), &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, missing.to_str().unwrap());
    assert!(err.to_string().starts_with("Missing "), "{err}");

    // Unreadable outside file.
    let unreadable = root.join("unreadable.yaml");
    fs::write(&unreadable, "version: 1\n").unwrap();
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
    let result = stage(unreadable.to_str().unwrap(), &repo_dir, &base, &stage_dir);
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
    let err = result.unwrap_err();
    assert_error_naming(&err, unreadable.to_str().unwrap());

    // Symlinks pointing into the checkout and to another outside file.
    let link_into_repo = root.join("link-into-repo.yaml");
    symlink(
        repo_dir.join(".github/operator-review.yaml"),
        &link_into_repo,
    )
    .unwrap();
    let err = stage(
        link_into_repo.to_str().unwrap(),
        &repo_dir,
        &base,
        &stage_dir,
    )
    .unwrap_err();
    assert_error_naming(&err, link_into_repo.to_str().unwrap());
    assert!(err.to_string().contains("must not be a symlink"), "{err}");

    let link_dir_into_repo = root.join("link-dir-into-repo");
    symlink(&repo_dir, &link_dir_into_repo).unwrap();
    let through_link = link_dir_into_repo.join("catalog.yaml");
    fs::write(repo_dir.join("catalog.yaml"), "models: []\n").unwrap();
    let err = stage(through_link.to_str().unwrap(), &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, through_link.to_str().unwrap());
    assert!(
        err.to_string().contains("inside repository workspace"),
        "{err}"
    );

    let real_outside = root.join("real-outside.yaml");
    fs::write(&real_outside, "version: 1\n").unwrap();
    let link_outside = root.join("link-outside.yaml");
    symlink(&real_outside, &link_outside).unwrap();
    let err = stage(link_outside.to_str().unwrap(), &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, link_outside.to_str().unwrap());
    assert!(err.to_string().contains("must not be a symlink"), "{err}");

    // Directory and FIFO outside the checkout.
    let outside_dir = root.join("a-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    let err = stage(outside_dir.to_str().unwrap(), &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, outside_dir.to_str().unwrap());
    assert!(err.to_string().contains("must be a regular file"), "{err}");

    let fifo = root.join("a-fifo");
    let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(status.success());
    let err = stage(fifo.to_str().unwrap(), &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, fifo.to_str().unwrap());
    assert!(err.to_string().contains("must be a regular file"), "{err}");
}

#[test]
fn size_and_entry_caps_follow_the_existing_limits() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let header = "version: 1\n#";
    let exact = format!("{header}{}", "a".repeat(16 * 1024 - header.len()));
    let over = format!("{header}{}", "b".repeat(16 * 1024 + 1 - header.len()));
    assert_eq!(exact.len(), MAX_FILE_BYTES as usize);
    assert_eq!(over.len(), MAX_FILE_BYTES as usize + 1);
    fs::write(repo_dir.join("ok.yaml"), &exact).unwrap();
    fs::write(repo_dir.join("big.yaml"), &over).unwrap();
    let base = commit(&repo_dir, &[], "size fixtures");

    let stage_dir = root.join("stage");
    let ok = stage("ok.yaml", &repo_dir, &base, &stage_dir)
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(&ok).unwrap(), exact.as_bytes());
    let err = stage("big.yaml", &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, "big.yaml");
    assert!(err.to_string().contains("16384"), "{err}");

    let ext_ok = root.join("ext-ok.yaml");
    let ext_big = root.join("ext-big.yaml");
    fs::write(&ext_ok, &exact).unwrap();
    fs::write(&ext_big, &over).unwrap();
    let ok = stage(ext_ok.to_str().unwrap(), &repo_dir, &base, &stage_dir)
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(&ok).unwrap(), exact.as_bytes());
    let err = stage(ext_big.to_str().unwrap(), &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, ext_big.to_str().unwrap());
    assert!(err.to_string().contains("16384"), "{err}");

    // Catalog and rules use the 16 KiB cap; profile, skill and prompt use 128 KiB.
    let cap_dir = root.join("caps");
    fs::create_dir_all(&cap_dir).unwrap();
    let big_catalog = cap_dir.join("big-catalog.yaml");
    let big_rules = cap_dir.join("big-rules.yaml");
    let ok_profile = cap_dir.join("ok-profile.md");
    let big_profile = cap_dir.join("big-profile.md");
    let big_prompt = cap_dir.join("big-prompt.md");
    let big_skill = cap_dir.join("big-skill.md");
    fs::write(&big_catalog, "x".repeat(MAX_FILE_BYTES as usize + 1)).unwrap();
    fs::write(&big_rules, "x".repeat(MAX_FILE_BYTES as usize + 1)).unwrap();
    let profile_preamble = "---\napi: 1\nname: default\n---\n";
    fs::write(
        &ok_profile,
        format!(
            "{profile_preamble}{}",
            "p".repeat(MAX_DECLARATIVE_BYTES as usize - profile_preamble.len())
        ),
    )
    .unwrap();
    fs::write(
        &big_profile,
        format!(
            "{profile_preamble}{}",
            "p".repeat(MAX_DECLARATIVE_BYTES as usize + 1 - profile_preamble.len())
        ),
    )
    .unwrap();
    fs::write(&big_prompt, "x".repeat(MAX_DECLARATIVE_BYTES as usize + 1)).unwrap();
    fs::write(&big_skill, "x".repeat(MAX_DECLARATIVE_BYTES as usize + 1)).unwrap();

    let main = cap_dir.join("operator.yaml");
    let stage_external = |main_text: &str| {
        fs::write(&main, main_text).unwrap();
        stage(main.to_str().unwrap(), &repo_dir, &base, &stage_dir)
    };
    for (label, text) in [
        (
            "big catalog",
            "version: 1\nplugins:\n  load:\n    - catalog: big-catalog.yaml\n",
        ),
        (
            "big rules",
            "version: 1\nplugins:\n  load:\n    - rules: big-rules.yaml\n",
        ),
        (
            "big profile",
            "version: 1\nplugins:\n  load:\n    - profile: big-profile.md\n",
        ),
        (
            "big skill",
            "version: 1\nplugins:\n  load:\n    - skill: big-skill.md\n",
        ),
    ] {
        let err = stage_external(text).unwrap_err();
        assert_error_naming(&err, main.to_str().unwrap());
        let want = if label == "big catalog" || label == "big rules" {
            "16384"
        } else {
            "131072"
        };
        assert!(err.to_string().contains(want), "{label}: {err}");
    }
    let ok_staged = stage_external("version: 1\nplugins:\n  load:\n    - profile: ok-profile.md\n")
        .unwrap()
        .unwrap();
    assert_eq!(mode(&ok_staged), 0o600);

    // A profile prompt over 128 KiB is refused.
    let prompt_profile = cap_dir.join("prompt-profile.json");
    fs::write(
        &prompt_profile,
        r#"{"api": 1, "name": "default", "prompt": "big-prompt.md"}"#,
    )
    .unwrap();
    let err = stage_external("version: 1\nplugins:\n  load:\n    - profile: prompt-profile.json\n")
        .unwrap_err();
    assert_error_naming(&err, main.to_str().unwrap());
    assert!(err.to_string().contains("131072"), "{err}");

    // Exactly 32 `plugins.load` entries stage; 33 fail closed.
    let entries = |count: usize| {
        let mut text = String::from("version: 1\nplugins:\n  load:\n");
        for i in 0..count {
            text.push_str(&format!("    - catalog: missing-{i}.yaml\n"));
        }
        text
    };
    stage_external(&entries(MAX_OPERATOR_COMPANIONS)).unwrap();
    let err = stage_external(&entries(MAX_OPERATOR_COMPANIONS + 1)).unwrap_err();
    assert_error_naming(&err, main.to_str().unwrap());
    assert!(err.to_string().contains("32"), "{err}");
}

#[test]
fn external_parent_depth_and_symlink_hop_limits_are_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();

    let deep = root.join("external/a/b/c/d/e/f/g/h/ops");
    fs::create_dir_all(&deep).unwrap();
    fs::create_dir_all(root.join("external/a/b/c/d/e/f/g/h")).unwrap();
    let shared8 = root.join("external/a/shared.yaml");
    let shared9 = root.join("external/shared9.yaml");
    fs::write(&shared8, "models: []\n").unwrap();
    fs::write(&shared9, "models: []\n").unwrap();
    let main = deep.join("operator.yaml");
    let ups8 = "../".repeat(MAX_EXTERNAL_COMPANION_UP_DEPTH);
    fs::write(
        &main,
        format!("version: 1\nplugins:\n  load:\n    - catalog: {ups8}shared.yaml\n"),
    )
    .unwrap();
    let staged = stage(main.to_str().unwrap(), &repo_dir, "", &root.join("stage"))
        .unwrap()
        .expect("8 leading parent levels stage");
    let staged_root = staged
        .ancestors()
        .nth(MAX_EXTERNAL_COMPANION_UP_DEPTH + 1)
        .unwrap();
    assert_eq!(
        fs::read_to_string(staged_root.join("shared.yaml")).unwrap(),
        "models: []\n"
    );

    let ups9 = "../".repeat(MAX_EXTERNAL_COMPANION_UP_DEPTH + 1);
    fs::write(
        &main,
        format!("version: 1\nplugins:\n  load:\n    - catalog: {ups9}shared9.yaml\n"),
    )
    .unwrap();
    let err = stage(main.to_str().unwrap(), &repo_dir, "", &root.join("stage")).unwrap_err();
    assert_error_naming(&err, main.to_str().unwrap());
    assert!(err.to_string().contains("more than 8 parent"), "{err}");

    // Symlink chains: 40 hops resolve, and 41 exceed the limit.
    let links = root.join("links");
    let target_dir = root.join("real-target");
    fs::create_dir_all(&links).unwrap();
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("op.yaml"), "version: 1\n").unwrap();
    let build_chain = |count: usize, prefix: &str| {
        for i in 0..count {
            let link = root.join(format!("{prefix}{i}"));
            let _ = fs::remove_file(&link);
            if i + 1 < count {
                symlink(format!("{prefix}{}", i + 1), &link).unwrap();
            } else {
                symlink(&target_dir, &link).unwrap();
            }
        }
        root.join(format!("{prefix}0"))
    };
    let chain40 = build_chain(40, "hop40-");
    let ok = stage(
        chain40.join("op.yaml").to_str().unwrap(),
        &repo_dir,
        "",
        &root.join("stage"),
    )
    .unwrap();
    assert!(ok.is_some());
    let chain41 = build_chain(41, "hop41-");
    let raw = chain41.join("op.yaml");
    let err = stage(raw.to_str().unwrap(), &repo_dir, "", &root.join("stage")).unwrap_err();
    assert_error_naming(&err, raw.to_str().unwrap());
    assert!(
        err.to_string().contains("maximum symlink depth (40)"),
        "{err}"
    );
}

#[test]
fn base_staging_covers_all_load_kinds_skill_directory_and_profile_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            (
                "review/operator.yaml",
                Some(
                    "version: 1\nplugins:\n  load:\n    - catalog: catalog.yaml\n    - rules: rules.yaml\n    - profile: profiles/p.json\n    - profile: profiles/m.md\n    - skill: skills/custom\n    - skill: .\n",
                ),
            ),
            ("review/catalog.yaml", Some("models: []\n")),
            ("review/rules.yaml", Some("version: 1\n")),
            (
                "review/profiles/p.json",
                Some(r#"{"api": 1, "name": "default", "prompt": "../prompts/prompt.md"}"#),
            ),
            (
                "review/profiles/m.md",
                Some("---\napi: 1\nname: default\nprompt: ../prompts/from-md.md\n---\nBody\n"),
            ),
            (
                "review/prompts/prompt.md",
                Some("---\napi: 1\n---\nJSON prompt\n"),
            ),
            (
                "review/prompts/from-md.md",
                Some("---\napi: 1\n---\nMD prompt\n"),
            ),
            (
                "review/skills/custom/SKILL.md",
                Some("---\napi: 1\nname: custom\n---\nSkill\n"),
            ),
            (
                "review/SKILL.md",
                Some("---\napi: 1\nname: review\n---\nReview skill\n"),
            ),
        ],
        "base",
    );
    let head = commit(
        &repo_dir,
        &[("review/catalog.yaml", Some("# HEAD_TAMPER\n"))],
        "head",
    );
    assert_ne!(base, head);

    let stage_dir = root.join("stage");
    let staged = stage("review/operator.yaml", &repo_dir, &base, &stage_dir)
        .unwrap()
        .unwrap();
    let staged_root = stage_dir
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    assert_eq!(
        fs::read_to_string(staged_root.join("review/catalog.yaml")).unwrap(),
        "models: []\n"
    );
    assert_eq!(
        fs::read_to_string(staged_root.join("review/rules.yaml")).unwrap(),
        "version: 1\n"
    );
    assert!(staged_root.join("review/profiles/p.json").is_file());
    assert!(staged_root.join("review/profiles/m.md").is_file());
    assert_eq!(
        fs::read_to_string(staged_root.join("review/prompts/prompt.md")).unwrap(),
        "---\napi: 1\n---\nJSON prompt\n"
    );
    assert_eq!(
        fs::read_to_string(staged_root.join("review/prompts/from-md.md")).unwrap(),
        "---\napi: 1\n---\nMD prompt\n"
    );
    assert_eq!(
        fs::read_to_string(staged_root.join("review/skills/custom/SKILL.md")).unwrap(),
        "---\napi: 1\nname: custom\n---\nSkill\n"
    );
    assert_eq!(
        fs::read_to_string(staged_root.join("review/SKILL.md")).unwrap(),
        "---\napi: 1\nname: review\n---\nReview skill\n"
    );
    assert_private_file(&staged);
    assert!(staged.ends_with("review/operator.yaml"));

    // Staged paths are usable by the existing config loader and preserve redaction order.
    let loaded = config::read_operator(&Sources {
        operator_file: Some(staged.clone()),
        ..Sources::default()
    })
    .load_catalogs();
    loaded.operator.check().unwrap();
}

#[test]
fn malformed_yaml_and_bad_load_shapes_fail_closed_naming_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let stage_dir = root.join("stage");
    let op = root.join("bad.yaml");
    let bad_yaml: Vec<(&str, Vec<u8>)> = vec![
        ("malformed flow", b"version: [\nplugins: {unclosed".to_vec()),
        ("duplicate key", b"version: 1\nversion: 1\n".to_vec()),
        (
            "multiple documents",
            b"version: 1\n---\nversion: 2\n".to_vec(),
        ),
        (
            "merge key",
            b"version: 1\nbase: &a\n  x: 1\nplugins:\n  <<: *a\n".to_vec(),
        ),
        ("invalid utf8", b"\xff\xfe".to_vec()),
        (
            "raw control character",
            b"version: 1\nsettings:\n  note: a\x01b\n".to_vec(),
        ),
        (
            "unsupported load kind",
            b"version: 1\nplugins:\n  load:\n    - command: x\n".to_vec(),
        ),
        (
            "empty load path",
            b"version: 1\nplugins:\n  load:\n    - catalog: \"\"\n".to_vec(),
        ),
        (
            "second key in load entry",
            b"version: 1\nplugins:\n  load:\n    - {catalog: a.yaml, rules: b.yaml}\n".to_vec(),
        ),
        (
            "load not a list",
            b"version: 1\nplugins:\n  load: not-a-list\n".to_vec(),
        ),
        (
            "plugins not a mapping",
            b"version: 1\nplugins: []\n".to_vec(),
        ),
        ("root not a mapping", b"- item\n".to_vec()),
    ];
    for (label, bytes) in bad_yaml {
        fs::write(&op, &bytes).unwrap();
        let err = stage(op.to_str().unwrap(), &repo_dir, "", &stage_dir).unwrap_err();
        assert_error_naming(&err, op.to_str().unwrap());
        assert!(err.to_string().starts_with("Invalid "), "{label}: {err}");
    }

    // Malformed profile JSON and Markdown front matter fail closed too.
    let cases = [
        (
            "bad-json.json",
            r#"{"api": 1, "name": "default", "prompt": "}"#,
            "is not valid JSON",
        ),
        ("json-array.json", "[]", "JSON root must be an object"),
        (
            "bad-prompt.json",
            r#"{"api": 1, "name": "default", "prompt": 5}"#,
            "must be a non-empty string",
        ),
        ("no-front.md", "Body only\n", "missing YAML front matter"),
        (
            "unterminated.md",
            "---\napi: 1\n",
            "unterminated YAML front matter",
        ),
        (
            "bad-front.md",
            "---\n: :\n---\nBody\n",
            "front matter error",
        ),
    ];
    for (name, text, want) in cases {
        fs::write(root.join(name), text).unwrap();
        fs::write(
            &op,
            format!("version: 1\nplugins:\n  load:\n    - profile: {name}\n"),
        )
        .unwrap();
        let err = stage(op.to_str().unwrap(), &repo_dir, "", &stage_dir).unwrap_err();
        assert_error_naming(&err, op.to_str().unwrap());
        assert!(err.to_string().contains(want), "{name}: {err}");
    }
}

#[test]
fn operator_config_must_be_a_valid_review_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let stage_dir = root.join("stage");
    let op = root.join("bad-review.yaml");
    for (label, text, want) in [
        (
            "unknown top-level key",
            "version: 1\nunknown-top-level: true\n",
            "unknown-top-level",
        ),
        (
            "unsupported version",
            "version: 2\n",
            "version 2 is not supported",
        ),
        ("missing version", "plugins: {}\n", "`version` is required"),
        (
            "invalid plugins value",
            "version: 1\nplugins: 5\n",
            "plugins",
        ),
        (
            "invalid plugin set value",
            "version: 1\nplugins:\n  tools: 5\n",
            "plugins.tools",
        ),
    ] {
        fs::write(&op, text).unwrap();
        let err = stage(op.to_str().unwrap(), &repo_dir, "", &stage_dir).unwrap_err();
        assert_error_naming(&err, op.to_str().unwrap());
        assert!(err.to_string().contains(want), "{label}: {err}");
    }
}

#[test]
fn markdown_profile_front_matter_uses_the_declarative_budget() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let stage_dir = root.join("stage");
    let op = root.join("operator.yaml");
    let profile = root.join("profile.md");
    let prompt = root.join("prompt.md");
    fs::write(&prompt, "---\napi: 1\n---\nPrompt body\n").unwrap();
    let pad = "x".repeat(17 * 1024);
    let profile_text =
        format!("---\napi: 1\nname: default\nprompt: prompt.md\nnote: {pad}\n---\nBody\n");
    assert!(profile_text.len() > MAX_FILE_BYTES as usize);
    assert!(profile_text.len() < MAX_DECLARATIVE_BYTES as usize);
    fs::write(&profile, &profile_text).unwrap();
    fs::write(
        &op,
        "version: 1\nplugins:\n  load:\n    - profile: profile.md\n",
    )
    .unwrap();
    let staged = stage(op.to_str().unwrap(), &repo_dir, "", &stage_dir)
        .unwrap()
        .expect("a profile with more than 16 KiB of front matter stages");
    let staged_root = staged.parent().unwrap();
    assert_eq!(
        fs::read_to_string(staged_root.join("profile.md")).unwrap(),
        profile_text
    );
    assert_eq!(
        fs::read_to_string(staged_root.join("prompt.md")).unwrap(),
        "---\napi: 1\n---\nPrompt body\n"
    );

    let big_profile = root.join("big-profile.md");
    let big_text = format!(
        "---\napi: 1\nname: default\nnote: {}\n---\nBody\n",
        "y".repeat(MAX_DECLARATIVE_BYTES as usize)
    );
    assert!(big_text.len() > MAX_DECLARATIVE_BYTES as usize);
    fs::write(&big_profile, &big_text).unwrap();
    fs::write(
        &op,
        "version: 1\nplugins:\n  load:\n    - profile: big-profile.md\n",
    )
    .unwrap();
    let err = stage(op.to_str().unwrap(), &repo_dir, "", &stage_dir).unwrap_err();
    assert_error_naming(&err, op.to_str().unwrap());
    assert!(err.to_string().contains("131072"), "{err}");
}

#[test]
fn absolute_companions_and_prompts_are_validated_without_being_copied() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            ("op.yaml", Some("version: 1\n")),
            ("catalog.yaml", Some("models: []\n")),
        ],
        "base",
    );
    let outside = root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let abs_ok = outside.join("abs-catalog.yaml");
    fs::write(&abs_ok, "models: []\n").unwrap();
    let abs_inside = repo_dir.join("catalog.yaml");
    let op = outside.join("operator.yaml");
    let stage_dir = root.join("stage");

    // An absolute companion inside the checkout is refused.
    fs::write(
        &op,
        format!(
            "version: 1\nplugins:\n  load:\n    - catalog: {}\n",
            abs_inside.display()
        ),
    )
    .unwrap();
    let err = stage(op.to_str().unwrap(), &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, op.to_str().unwrap());
    assert!(
        err.to_string().contains("inside repository workspace"),
        "{err}"
    );

    // An absolute companion outside the checkout is validated but not copied.
    fs::write(
        &op,
        format!(
            "version: 1\nplugins:\n  load:\n    - catalog: {}\n",
            abs_ok.display()
        ),
    )
    .unwrap();
    let staged = stage(op.to_str().unwrap(), &repo_dir, &base, &stage_dir)
        .unwrap()
        .unwrap();
    assert_eq!(
        fs::read_to_string(&staged).unwrap(),
        fs::read_to_string(&op).unwrap()
    );
    let entries: Vec<_> = staged
        .parent()
        .unwrap()
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, [std::ffi::OsString::from("operator.yaml")]);

    // An absolute prompt inside the checkout is refused; a missing outside prompt is deferred.
    let profile = outside.join("profile.json");
    fs::write(
        &profile,
        format!(
            r#"{{"api": 1, "name": "default", "prompt": "{}"}}"#,
            abs_inside.display()
        ),
    )
    .unwrap();
    fs::write(
        &op,
        "version: 1\nplugins:\n  load:\n    - profile: profile.json\n",
    )
    .unwrap();
    let err = stage(op.to_str().unwrap(), &repo_dir, &base, &stage_dir).unwrap_err();
    assert_error_naming(&err, op.to_str().unwrap());
    assert!(
        err.to_string().contains("inside repository workspace"),
        "{err}"
    );

    let missing_prompt = outside.join("missing-prompt.md");
    fs::write(
        &profile,
        format!(
            r#"{{"api": 1, "name": "default", "prompt": "{}"}}"#,
            missing_prompt.display()
        ),
    )
    .unwrap();
    let staged = stage(op.to_str().unwrap(), &repo_dir, &base, &stage_dir)
        .unwrap()
        .unwrap();
    assert!(staged.is_file());
}
