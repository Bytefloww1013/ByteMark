//! Issue #300: the operator-config staging mode of the released binary.

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use git_fixture::{commit, init};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn staging_mode_prints_the_base_staged_path_without_provider_or_route() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[("op.yaml", Some("version: 1\n# BASE\n"))],
        "base",
    );
    let head = commit(
        &repo_dir,
        &[("op.yaml", Some("version: 1\n# HEAD_TAMPER\n"))],
        "head",
    );
    assert_ne!(base, head);
    let stage_dir = root.join("stage");
    let out = run(&[
        "--operator-config-source",
        "op.yaml",
        "--operator-config-stage-dir",
        stage_dir.to_str().unwrap(),
        "--repo",
        repo_dir.to_str().unwrap(),
        "--base",
        &base,
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "stdout={stdout}");
    let staged = Path::new(lines[0]);
    assert_eq!(fs::read_to_string(staged).unwrap(), "version: 1\n# BASE\n");
    assert!(
        !fs::canonicalize(staged)
            .unwrap()
            .starts_with(fs::canonicalize(&repo_dir).unwrap())
    );
    assert_eq!(mode(staged), 0o600);
    assert_eq!(mode(staged.parent().unwrap()), 0o700);

    // The existing --operator-config flag keeps its run-mode contract and is not combined with
    // the staging flags.
    let conflict = run(&[
        "--operator-config",
        "op.yaml",
        "--operator-config-source",
        "op.yaml",
        "--operator-config-stage-dir",
        stage_dir.to_str().unwrap(),
        "--repo",
        repo_dir.to_str().unwrap(),
        "--base",
        &base,
    ]);
    assert_eq!(conflict.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("not both"),
        "{}",
        String::from_utf8_lossy(&conflict.stderr)
    );
}

#[test]
fn staging_mode_snapshots_external_files_and_reports_failures_naming_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let outside = root.join("external.yaml");
    let text = "version: 1\n# EXTERNAL_SNAPSHOT\n";
    fs::write(&outside, text).unwrap();
    let stage_dir = root.join("stage");
    let out = run(&[
        "--operator-config-source",
        outside.to_str().unwrap(),
        "--operator-config-stage-dir",
        stage_dir.to_str().unwrap(),
        "--repo",
        repo_dir.to_str().unwrap(),
        "--base",
        "",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    let staged = Path::new(stdout.trim_end());
    assert_eq!(fs::read_to_string(staged).unwrap(), text);
    assert_ne!(staged, outside);
    assert_eq!(mode(staged), 0o600);
    fs::write(&outside, "version: 1\n# REPLACED\n").unwrap();
    assert_eq!(fs::read_to_string(staged).unwrap(), text);

    // Empty source stages nothing and prints nothing.
    let empty = run(&[
        "--operator-config-source",
        "",
        "--operator-config-stage-dir",
        stage_dir.to_str().unwrap(),
        "--repo",
        repo_dir.to_str().unwrap(),
        "--base",
        "",
    ]);
    assert_eq!(empty.status.code(), Some(0));
    assert!(empty.stdout.is_empty(), "{:?}", empty.stdout);

    // Missing in-repo source exits 2 on the missing-file path and names operator-config-file
    // and the raw path.
    let repo_git = root.join("git-repo");
    init(&repo_git);
    let base = commit(&repo_git, &[("op.yaml", Some("version: 1\n"))], "base");
    let missing = run(&[
        "--operator-config-source",
        "missing.yaml",
        "--operator-config-stage-dir",
        stage_dir.to_str().unwrap(),
        "--repo",
        repo_git.to_str().unwrap(),
        "--base",
        &base,
    ]);
    assert_eq!(missing.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("operator-config-file"), "{stderr}");
    assert!(stderr.contains("missing.yaml"), "{stderr}");
    assert!(stderr.contains("file not found at base commit"), "{stderr}");
    assert!(missing.stdout.is_empty());

    // A mutable ref fails at the base OID check instead.
    let mutable = run(&[
        "--operator-config-source",
        "missing.yaml",
        "--operator-config-stage-dir",
        stage_dir.to_str().unwrap(),
        "--repo",
        repo_git.to_str().unwrap(),
        "--base",
        "main",
    ]);
    assert_eq!(mutable.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&mutable.stderr);
    assert!(stderr.contains("operator-config-file"), "{stderr}");
    assert!(stderr.contains("missing.yaml"), "{stderr}");
    assert!(stderr.contains("full 40- or 64-character hex"), "{stderr}");
    assert!(mutable.stdout.is_empty());

    // The staging flags require their companions.
    let incomplete = run(&["--operator-config-source", outside.to_str().unwrap()]);
    assert_eq!(incomplete.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&incomplete.stderr).contains("--operator-config-stage-dir"),
        "{}",
        String::from_utf8_lossy(&incomplete.stderr)
    );
}

#[test]
fn staging_mode_rejects_run_only_options() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let outside = root.join("external.yaml");
    fs::write(&outside, "version: 1\n").unwrap();
    let stage_dir = root.join("stage");
    let source = outside.to_str().unwrap();
    let stage = stage_dir.to_str().unwrap();
    let repo = repo_dir.to_str().unwrap();
    let reject = |flag: &str, value: &str| {
        let out = run(&[
            "--operator-config-source",
            source,
            "--operator-config-stage-dir",
            stage,
            "--repo",
            repo,
            "--base",
            "",
            flag,
            value,
        ]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{flag}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "`{flag}` cannot be used with `--operator-config-source`"
            )),
            "{flag}: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{flag}: {:?}", out.stdout);
    };
    for (flag, value) in [
        ("--provider", "fake"),
        ("--tier", "default"),
        ("--route", "route.json"),
        ("--out-dir", "out"),
        ("--action-inputs", "inputs.yaml"),
        ("--bundle-dir", "bundle"),
        ("--attempt-summary", "summary.md"),
        ("--repo-config", "review.yaml"),
        ("--head", "HEAD"),
        ("--pr-author", "trusted"),
        ("--pr-from", "same-repo"),
        ("--pr", "1"),
        ("--github-repo", "owner/repo"),
        ("--github-api-url", "https://api.github.com"),
        ("--skills-root", "skills"),
        ("--scan-metadata", "scan.json"),
    ] {
        reject(flag, value);
    }
    #[cfg(feature = "test-provider")]
    for (flag, value) in [
        ("--fake-answer", "answer.md"),
        ("--fake-script", "script.json"),
        ("--fake-events", "events.jsonl"),
        ("--fake-requests", "requests.jsonl"),
        ("--fake-observers", "none"),
        ("--github-fixture", "fixture"),
    ] {
        reject(flag, value);
    }
}
