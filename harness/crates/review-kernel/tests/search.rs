//! Kernel-owned hardened ripgrep search service tests.

#![cfg(unix)]

#[path = "support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use git_fixture::{commit, git, init};
use plugin_api::{RepoPath, SearchError, SearchRequest, TextSearch};
use review_kernel::{Git, HeadSearch, REDACTED, Repo, Secrets};

fn repo(dir: &Path, base: &str, head: &str) -> Repo {
    Repo::resolve(Git::open(dir).unwrap(), base, head).unwrap()
}

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

fn search_repo(dir: &Path, base: &str, head: &str, secrets: Secrets) -> (Repo, HeadSearch) {
    let pinned = repo(dir, base, head);
    let files = pinned.head_files_with_secrets(secrets.clone());
    let search = HeadSearch::new(&pinned, files, secrets);
    (pinned, search)
}

#[test]
fn search_runs_rg_over_pinned_head_only_and_supports_filters_and_caps() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);

    let base = commit(&repo_dir, &[("src/a.rs", Some("old\n"))], "base");
    let _ = commit(
        &repo_dir,
        &[
            ("src/a.rs", Some("ALPHA needle\n--pre=sh\n-e\n--files\n")),
            ("docs/b.md", Some("needle in docs\nneedle again\n")),
            ("src/bin.dat", None),
        ],
        "head",
    );
    // Binary file, symlink, and dirty disk content must not affect the pinned tree snapshot.
    fs::write(repo_dir.join("src/bin.dat"), b"PNG\0\x01needle").unwrap();
    let outside = root.join("outside.txt");
    fs::write(&outside, "needle outside\n").unwrap();
    std::os::unix::fs::symlink(&outside, repo_dir.join("src/link.txt")).unwrap();
    git(&repo_dir, &["add", "-A", "."]);
    git(&repo_dir, &["commit", "-q", "-m", "binary and symlink"]);
    let head = git(&repo_dir, &["rev-parse", "HEAD"]);
    assert_ne!(head, base);
    // Dirty uncommitted edit and untracked file carrying the needle.
    fs::write(repo_dir.join("src/a.rs"), "dirty needle\n").unwrap();
    fs::write(repo_dir.join("untracked.txt"), "needle untracked\n").unwrap();

    let (_pinned, search) = search_repo(&repo_dir, &base, &head, Secrets::default());

    let all = search
        .search(&SearchRequest::new("needle"))
        .expect("rg search succeeds");
    let lines: Vec<String> = all
        .matches
        .iter()
        .map(|m| format!("{}:{}: {}", m.path, m.line, m.text))
        .collect();
    assert_eq!(
        lines,
        [
            "docs/b.md:1: needle in docs",
            "docs/b.md:2: needle again",
            "src/a.rs:1: ALPHA needle",
        ]
    );

    let scoped = search
        .search(&SearchRequest::new("needle").with_path(path("src")))
        .unwrap();
    assert_eq!(scoped.matches.len(), 1);
    assert_eq!(scoped.matches[0].path, "src/a.rs");

    let globbed = search
        .search(&SearchRequest::new("needle").with_glob("*.md"))
        .unwrap();
    assert_eq!(globbed.matches.len(), 2);
    assert!(globbed.matches.iter().all(|m| m.path == "docs/b.md"));

    let fixed = search
        .search(
            &SearchRequest::new("ALPHA")
                .with_case_insensitive(true)
                .with_fixed_strings(true),
        )
        .unwrap();
    assert_eq!(fixed.matches.len(), 1);
    assert!(fixed.matches[0].text.contains("ALPHA"));

    let capped = search
        .search(&SearchRequest::new("needle").with_max_matches(1))
        .unwrap();
    assert_eq!(capped.matches.len(), 1);
    assert!(capped.matches_capped);

    // Patterns beginning with `-` are positional after `--`, never flags.
    for literal in ["--pre=sh", "-e", "--files"] {
        let out = search.search(&SearchRequest::new(literal)).unwrap();
        assert_eq!(out.matches.len(), 1, "{literal}: {:?}", out.matches);
        assert_eq!(out.matches[0].path, "src/a.rs");
        assert_eq!(out.matches[0].text, literal);
    }

    let invalid = search
        .search(&SearchRequest::new("[unclosed"))
        .expect_err("invalid regex must fail");
    assert!(matches!(invalid, SearchError::Failed(_)), "{invalid}");
    assert!(
        invalid.to_string().contains("invalid regular expression"),
        "{invalid}"
    );

    // A missing prefix in the pinned tree is simply no matches.
    let missing = search
        .search(&SearchRequest::new("needle").with_path(path("missing")))
        .unwrap();
    assert!(missing.matches.is_empty());
}

#[test]
fn search_redacts_secrets_in_content_paths_stderr_and_across_the_output_cap() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);

    let secret = "sk-grep-secret-value-89";
    let base = commit(&repo_dir, &[("src/init.txt", Some("init\n"))], "base");
    let secret_file = format!("src/{secret}.txt");
    let head = commit(
        &repo_dir,
        &[
            ("src/app.txt", Some(&format!("prefix {secret} tail\n"))),
            (&secret_file, Some("needle in secret-named file\n")),
        ],
        "head",
    );

    // Use an unredacted RepoFiles handle to prove the runner itself redacts raw rg stdout/stderr.
    let pinned = repo(&repo_dir, &base, &head);
    let secrets = Secrets::new([secret.to_string()]);
    let search = HeadSearch::new(&pinned, pinned.head_files(), secrets);

    let full = search
        .search(&SearchRequest::new("prefix").with_max_output_bytes(16 * 1024))
        .unwrap();
    assert_eq!(full.matches.len(), 1);
    assert_eq!(full.matches[0].text, format!("prefix {REDACTED} tail"));
    assert!(!full.matches[0].text.contains(secret));

    let path_match = search
        .search(
            &SearchRequest::new("needle")
                .with_path(path("src"))
                .with_max_output_bytes(16 * 1024),
        )
        .unwrap();
    assert_eq!(path_match.matches.len(), 1);
    assert!(path_match.matches[0].path.contains(REDACTED));
    assert!(!path_match.matches[0].path.contains(secret));

    // Output byte cap cuts inside the secret in the raw rg stdout record. The prefix-cap
    // lookahead must redact it and never emit a partial secret.
    for cap in [23usize, 25, 28, 32] {
        let bounded = search
            .search(&SearchRequest::new("prefix").with_max_output_bytes(cap))
            .unwrap();
        let rendered = format!("{:?}", bounded);
        assert!(
            !rendered.contains(&secret[..6]),
            "cap {cap} leaked secret prefix: {rendered}"
        );
        assert!(
            bounded.output_truncated || bounded.matches.iter().all(|m| !m.text.contains(secret)),
            "cap {cap}: {rendered}"
        );
    }
    let cut_path = search
        .search(&SearchRequest::new("needle").with_max_output_bytes(12))
        .unwrap();
    let rendered = format!("{:?}", cut_path);
    assert!(!rendered.contains(&secret[..6]), "{rendered}");

    // Error stderr is redacted too.
    let invalid_pattern = format!("[{secret}");
    let err = search
        .search(&SearchRequest::new(invalid_pattern))
        .expect_err("invalid regex must fail");
    let rendered = err.to_string();
    assert!(!rendered.contains(secret), "{rendered}");
    assert!(
        rendered.contains(REDACTED),
        "expected redacted stderr marker: {rendered}"
    );
}

#[test]
fn search_timeout_kills_the_process_and_redacts_partial_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("src/a.txt", Some("needle\n"))], "base");
    let head = commit(&repo_dir, &[], "empty");
    let pinned = repo(&repo_dir, &base, &head);
    let secret = "timeout-secret-value-89";
    let secrets = Secrets::new([secret.to_string()]);

    let script = root.join("fake-rg");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf 'src/a.txt\\0001:prefix {}' >&1\nsleep 5\n",
            &secret[..8]
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let search = HeadSearch::new(&pinned, pinned.head_files(), secrets)
        .with_program(&script, None)
        .with_timeout(Duration::from_millis(200));
    let started = Instant::now();
    let out = search
        .search(&SearchRequest::new("prefix"))
        .expect("timeout returns a bounded result");
    assert!(out.timed_out, "{out:?}");
    assert_eq!(out.timeout, Duration::from_millis(200));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    let rendered = format!("{out:?}");
    assert!(!rendered.contains(&secret[..8]), "{rendered}");
}
