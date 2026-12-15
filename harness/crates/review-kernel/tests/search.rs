//! Kernel-owned hardened ripgrep search service tests.

#![cfg(unix)]

#[path = "support/git_fixture.rs"]
mod git_fixture;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use git_fixture::{commit, git, init};
use plugin_api::{
    RepoFiles, RepoListing, RepoPath, RepoReadError, SearchError, SearchRequest, TextSearch,
};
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

struct FailingFiles {
    inner: Arc<dyn RepoFiles>,
    errors: BTreeMap<String, RepoReadError>,
    missing: BTreeSet<String>,
}

impl RepoFiles for FailingFiles {
    fn base_sha(&self) -> &str {
        self.inner.base_sha()
    }

    fn head_sha(&self) -> &str {
        self.inner.head_sha()
    }

    fn list_tree(&self, prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
        self.inner.list_tree(prefix)
    }

    fn read_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
        if let Some(err) = self.errors.get(path.as_str()) {
            return Err(err.clone());
        }
        if self.missing.contains(path.as_str()) {
            return Ok(None);
        }
        self.inner.read_file(path, cap)
    }
}

struct TimeoutAfterChunkFiles {
    inner: Arc<dyn RepoFiles>,
    calls: AtomicUsize,
    fail_after: usize,
}

impl RepoFiles for TimeoutAfterChunkFiles {
    fn base_sha(&self) -> &str {
        self.inner.base_sha()
    }

    fn head_sha(&self) -> &str {
        self.inner.head_sha()
    }

    fn list_tree(&self, prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
        self.inner.list_tree(prefix)
    }

    fn list_tree_with_timeout(
        &self,
        prefix: Option<&RepoPath>,
        timeout: Duration,
    ) -> Result<RepoListing, RepoReadError> {
        self.inner.list_tree_with_timeout(prefix, timeout)
    }

    fn read_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
        self.inner.read_file(path, cap)
    }

    fn read_files_batch(
        &self,
        paths: &[RepoPath],
        cap: u64,
        timeout: Duration,
    ) -> plugin_api::RepoFilesBatchResult {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call >= self.fail_after {
            return Err(RepoReadError::TimedOut);
        }
        self.inner.read_files_batch(paths, cap, timeout)
    }
}

struct TimeoutOnceFiles {
    inner: Arc<dyn RepoFiles>,
    calls: AtomicUsize,
}

impl RepoFiles for TimeoutOnceFiles {
    fn base_sha(&self) -> &str {
        self.inner.base_sha()
    }

    fn head_sha(&self) -> &str {
        self.inner.head_sha()
    }

    fn list_tree(&self, prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
        self.inner.list_tree(prefix)
    }

    fn list_tree_with_timeout(
        &self,
        prefix: Option<&RepoPath>,
        timeout: Duration,
    ) -> Result<RepoListing, RepoReadError> {
        self.inner.list_tree_with_timeout(prefix, timeout)
    }

    fn read_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
        self.inner.read_file(path, cap)
    }

    fn read_files_batch(
        &self,
        paths: &[RepoPath],
        cap: u64,
        timeout: Duration,
    ) -> plugin_api::RepoFilesBatchResult {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(RepoReadError::TimedOut);
        }
        self.inner.read_files_batch(paths, cap, timeout)
    }
}

struct ListFailsOnceFiles {
    inner: Arc<dyn RepoFiles>,
    calls: AtomicUsize,
}

impl RepoFiles for ListFailsOnceFiles {
    fn base_sha(&self) -> &str {
        self.inner.base_sha()
    }

    fn head_sha(&self) -> &str {
        self.inner.head_sha()
    }

    fn list_tree(&self, prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(RepoReadError::Git("git cannot list the tree".to_string()));
        }
        self.inner.list_tree(prefix)
    }

    fn list_tree_with_timeout(
        &self,
        prefix: Option<&RepoPath>,
        timeout: Duration,
    ) -> Result<RepoListing, RepoReadError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(RepoReadError::Git("git cannot list the tree".to_string()));
        }
        self.inner.list_tree_with_timeout(prefix, timeout)
    }

    fn read_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
        self.inner.read_file(path, cap)
    }

    fn read_files_batch(
        &self,
        paths: &[RepoPath],
        cap: u64,
        timeout: Duration,
    ) -> plugin_api::RepoFilesBatchResult {
        self.inner.read_files_batch(paths, cap, timeout)
    }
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

#[test]
fn search_invalid_regex_under_small_output_cap_still_returns_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("src/a.txt", Some("needle\n"))], "base");
    let (_pinned, search) = search_repo(&repo_dir, &base, &base, Secrets::default());

    for cap in [1usize, 12, 64] {
        let err = search
            .search(&SearchRequest::new("[unclosed").with_max_output_bytes(cap))
            .expect_err("invalid regex must not become `no matches found`");
        assert!(matches!(err, SearchError::Failed(_)), "cap {cap}: {err}");
        assert!(
            !err.to_string().contains("no matches found"),
            "cap {cap}: {err}"
        );
    }
}

#[test]
fn search_stderr_flood_does_not_swallow_errors_or_leak_stdout_secret_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("src/a.txt", Some("needle\n"))], "base");
    let pinned = repo(&repo_dir, &base, &base);
    let secret = "stderr-flood-secret-89";
    let prefix = &secret[..8];
    let script = dir.path().join("fake-rg");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf 'src/a.txt\\0001:prefix {prefix}' >&1\nsleep 0.1\ni=0\nwhile [ \"$i\" -lt 20000 ]; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n' >&2; i=$((i+1)); done\nsleep 5\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let secrets = Secrets::new([secret.to_string()]);
    let search = HeadSearch::new(
        &pinned,
        pinned.head_files_with_secrets(secrets.clone()),
        secrets,
    )
    .with_program(&script, None)
    .with_timeout(Duration::from_secs(2));
    let started = Instant::now();
    let err = search
        .search(&SearchRequest::new("prefix"))
        .expect_err("stderr-cap kill must not return Ok");
    assert!(matches!(err, SearchError::Failed(_)), "{err}");
    let rendered = err.to_string();
    assert!(!rendered.contains(prefix), "{rendered}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "stderr cap did not stop the process promptly: {:?}",
        started.elapsed()
    );
}

#[test]
fn search_stdout_cap_with_sigpipe_returns_truncated_results() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("src/a.txt", Some("needle\n"))], "base");
    let pinned = repo(&repo_dir, &base, &base);
    let script = dir.path().join("flood-stdout");
    fs::write(
        &script,
        "#!/bin/sh\ni=0\nwhile [ \"$i\" -lt 100000 ]; do printf 'src/a.txt\\0001:needle line %s\\n' \"$i\"; i=$((i+1)); done\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let search = HeadSearch::new(&pinned, pinned.head_files(), Secrets::default())
        .with_program(&script, None)
        .with_timeout(Duration::from_secs(3));
    for attempt in 0..5 {
        let out = search
            .search(&SearchRequest::new("needle").with_max_output_bytes(64))
            .unwrap_or_else(|err| panic!("attempt {attempt}: {err}"));
        assert!(out.output_truncated, "attempt {attempt}: {out:?}");
    }
}

#[test]
fn search_stdout_cap_kill_suppresses_trailing_secret_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("src/a.txt", Some("needle\n"))], "base");
    let pinned = repo(&repo_dir, &base, &base);
    let secret = "sigkill-secret-value-89";
    let secret_prefix = &secret[..8];
    let cap = 32usize;
    let read_cap = cap + secret.len() + 3;
    let record_prefix = format!("src/a.txt{}1:", '\0');
    let padding = read_cap - record_prefix.len() - secret_prefix.len();
    let script = dir.path().join("cap-rg");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf 'src/a.txt\\0001:{}{}{}' >&1\nsleep 5\n",
            "x".repeat(padding),
            secret_prefix,
            &secret[8..],
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let secrets = Secrets::new([secret.to_string()]);
    let search = HeadSearch::new(
        &pinned,
        pinned.head_files_with_secrets(secrets.clone()),
        secrets,
    )
    .with_program(&script, None)
    .with_timeout(Duration::from_secs(2));
    let out = search
        .search(&SearchRequest::new("prefix").with_max_output_bytes(cap))
        .expect("stdout cap returns a truncated result");
    assert!(out.output_truncated, "{out:?}");
    let rendered = format!("{out:?}");
    assert!(!rendered.contains(secret_prefix), "{rendered}");
}

#[test]
fn unfiltered_search_finds_matches_past_five_hundred_files() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let _base = commit(&repo_dir, &[("seed.txt", Some("seed\n"))], "base");
    for index in 0..505 {
        let rel = format!("a/file{index:04}.txt");
        let path = repo_dir.join(&rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "nothing here\n").unwrap();
    }
    fs::create_dir_all(repo_dir.join("z")).unwrap();
    fs::write(
        repo_dir.join("z/target.txt"),
        "needle past the five hundredth file\n",
    )
    .unwrap();
    let base = git(&repo_dir, &["rev-parse", "HEAD"]);
    let head = commit(&repo_dir, &[], "many files");
    let (_pinned, search) = search_repo(&repo_dir, &base, &head, Secrets::default());

    let whole = search.search(&SearchRequest::new("needle")).unwrap();
    assert_eq!(whole.matches.len(), 1, "{:?}", whole.matches);
    assert_eq!(whole.matches[0].path, "z/target.txt");
    assert_eq!(whole.files_scanned, 507);
    assert_eq!(whole.scan_capped, None);

    // The requested path scope still finds the target.
    let scoped = search
        .search(&SearchRequest::new("needle").with_path(path("z")))
        .unwrap();
    assert_eq!(scoped.matches.len(), 1, "{:?}", scoped.matches);
    assert_eq!(scoped.matches[0].path, "z/target.txt");
    assert_eq!(scoped.files_scanned, 1);
    assert_eq!(scoped.failed_files, 0);
    assert_eq!(scoped.scan_capped, None);
}

#[test]
fn search_scans_more_than_sixteen_mebibytes_and_skips_oversized_and_binary_files() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let _base = commit(&repo_dir, &[("src/seed.txt", Some("seed\n"))], "base");
    let big = format!("needle big\n{}", "x".repeat(1024 * 1024));
    let head = commit(
        &repo_dir,
        &[
            ("src/small.txt", Some("needle small\n")),
            ("src/big.txt", Some(&big)),
            ("src/bin.dat", Some("needle\0binary\n")),
        ],
        "size caps",
    );
    let base = git(&repo_dir, &["rev-parse", "HEAD~1"]);
    let (_pinned, search) = search_repo(&repo_dir, &base, &head, Secrets::default());
    let out = search.search(&SearchRequest::new("needle")).unwrap();
    assert_eq!(out.matches.len(), 1, "{:?}", out.matches);
    assert_eq!(out.matches[0].path, "src/small.txt");
    assert_eq!(out.files_scanned, 3);
    assert_eq!(out.scan_capped, None);

    // A second repository holds more than 16 MiB of regular files; the needle past that
    // boundary must still be found.
    let byte_dir = tempfile::tempdir().unwrap();
    let byte_repo = byte_dir.path().join("repo");
    init(&byte_repo);
    let _base = commit(&byte_repo, &[("seed.txt", Some("seed\n"))], "base");
    let megabyte = "a".repeat(1024 * 1024);
    for index in 0..17 {
        fs::write(byte_repo.join(format!("f{index:02}.txt")), &megabyte).unwrap();
    }
    fs::write(byte_repo.join("z.txt"), "needle past sixteen mebibytes\n").unwrap();
    let base = git(&byte_repo, &["rev-parse", "HEAD"]);
    let head = commit(&byte_repo, &[], "many bytes");
    let (_pinned, search) = search_repo(&byte_repo, &base, &head, Secrets::default());
    let out = search.search(&SearchRequest::new("needle")).unwrap();
    assert_eq!(out.matches.len(), 1, "{:?}", out.matches);
    assert_eq!(out.matches[0].path, "z.txt");
    assert_eq!(out.files_scanned, 19);
    assert_eq!(out.scan_capped, None);
}

#[test]
fn search_reports_all_and_partial_snapshot_read_failures() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            ("src/ok.rs", Some("fn alpha() {}\n")),
            ("src/bad.rs", Some("fn alpha_bad() {}\n")),
            ("src/missing.rs", Some("fn alpha_missing() {}\n")),
        ],
        "base",
    );
    let pinned = repo(&repo_dir, &base, &base);
    let inner = pinned.head_files();
    let make = |errors: &[(&str, RepoReadError)], missing: &[&str]| -> Arc<dyn RepoFiles> {
        Arc::new(FailingFiles {
            inner: Arc::clone(&inner),
            errors: errors
                .iter()
                .map(|(path, err)| ((*path).to_string(), err.clone()))
                .collect(),
            missing: missing.iter().map(|path| (*path).to_string()).collect(),
        })
    };

    let bad_error = RepoReadError::Git("git cannot read the file".to_string());
    let only_failing = HeadSearch::new(
        &pinned,
        make(&[("src/bad.rs", bad_error.clone())], &[]),
        Secrets::default(),
    );
    let err = only_failing
        .search(&SearchRequest::new("alpha").with_path(path("src/bad.rs")))
        .expect_err("all candidate reads failed");
    assert!(matches!(err, SearchError::Failed(_)), "{err}");
    let message = err.to_string();
    assert!(
        message.contains("search failed on the only candidate file"),
        "{message}"
    );
    assert!(message.contains("src/bad.rs"), "{message}");
    assert!(message.contains("git cannot read the file"), "{message}");

    let only_missing = HeadSearch::new(&pinned, make(&[], &["src/missing.rs"]), Secrets::default());
    let err = only_missing
        .search(&SearchRequest::new("alpha").with_path(path("src/missing.rs")))
        .expect_err("a missing candidate file is a failure");
    assert!(matches!(err, SearchError::Failed(_)), "{err}");
    assert!(
        err.to_string().contains("missing from the PR head tree"),
        "{err}"
    );

    let partial = HeadSearch::new(
        &pinned,
        make(&[("src/bad.rs", bad_error)], &["src/missing.rs"]),
        Secrets::default(),
    );
    let out = partial.search(&SearchRequest::new("alpha")).unwrap();
    assert_eq!(out.matches.len(), 1, "{:?}", out.matches);
    assert_eq!(out.matches[0].path, "src/ok.rs");
    assert_eq!(out.files_scanned, 1);
    assert_eq!(out.failed_files, 2);
    let failure = out.first_failure.as_deref().unwrap();
    assert!(failure.contains("src/bad.rs"), "{failure}");
    assert!(failure.contains("git cannot read the file"), "{failure}");
}

#[test]
fn search_redacts_secrets_in_snapshot_failures_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let secret = "sk-snapshot-secret-89";
    let secret_path = format!("src/{secret}.txt");
    let files = [
        ("src/ok.txt", Some("needle ok\n")),
        (secret_path.as_str(), Some("needle secret path\n")),
    ];
    let base = commit(&repo_dir, &files, "base");
    let pinned = repo(&repo_dir, &base, &base);
    let err = RepoReadError::Git(format!("cannot read object with token {secret}"));
    let search = HeadSearch::new(
        &pinned,
        Arc::new(FailingFiles {
            inner: pinned.head_files(),
            errors: BTreeMap::from([(secret_path.clone(), err)]),
            missing: BTreeSet::new(),
        }),
        Secrets::new([secret.to_string()]),
    );

    let out = search.search(&SearchRequest::new("needle")).unwrap();
    assert_eq!(out.matches.len(), 1, "{:?}", out.matches);
    let failure = out.first_failure.as_deref().unwrap();
    assert!(!failure.contains(secret), "{failure}");
    assert!(failure.contains(REDACTED), "{failure}");

    let err = search
        .search(&SearchRequest::new("needle").with_path(path(&secret_path)))
        .expect_err("all candidate reads failed");
    let message = err.to_string();
    assert!(!message.contains(secret), "{message}");
    assert!(message.contains(REDACTED), "{message}");
}

#[test]
fn search_glob_starting_with_dash_is_passed_as_a_value_not_a_flag() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            ("-foo.rs", Some("needle dash\n")),
            ("-g", Some("needle g\n")),
            ("-e", Some("needle e\n")),
            ("--no-config", Some("needle no config\n")),
            ("--pre=sh", Some("needle pre\n")),
            ("other.rs", Some("needle other\n")),
        ],
        "base",
    );
    let (_pinned, search) = search_repo(&repo_dir, &base, &base, Secrets::default());

    for glob in ["-foo.rs", "-g", "-e", "--no-config", "--pre=sh"] {
        let out = search
            .search(&SearchRequest::new("needle").with_glob(glob))
            .unwrap_or_else(|err| panic!("glob {glob} smuggled a flag: {err}"));
        assert_eq!(out.matches.len(), 1, "glob {glob}: {:?}", out.matches);
        assert_eq!(out.matches[0].path, glob);
    }
}

#[test]
fn search_keeps_partial_snapshot_when_timeout_hits_mid_scan() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("seed.txt", Some("seed\n"))], "base");
    fs::create_dir_all(repo_dir.join("a")).unwrap();
    fs::write(repo_dir.join("a/needle.txt"), "needle early\n").unwrap();
    fs::create_dir_all(repo_dir.join("b")).unwrap();
    for index in 0..300 {
        fs::write(
            repo_dir.join(format!("b/f{index:04}.txt")),
            "nothing here\n",
        )
        .unwrap();
    }
    let head = commit(&repo_dir, &[], "many files");
    let pinned = repo(&repo_dir, &base, &head);
    let files = Arc::new(TimeoutAfterChunkFiles {
        inner: pinned.head_files(),
        calls: AtomicUsize::new(0),
        fail_after: 1,
    });
    let search = HeadSearch::new(
        &pinned,
        Arc::clone(&files) as Arc<dyn RepoFiles>,
        Secrets::default(),
    )
    .with_timeout(Duration::from_secs(5));

    let first = search
        .search(&SearchRequest::new("needle"))
        .expect("partial snapshot search still succeeds");
    assert_eq!(first.matches.len(), 1, "{:?}", first.matches);
    assert_eq!(first.matches[0].path, "a/needle.txt");
    assert_eq!(first.scan_capped.as_deref(), Some("time limit"));
    assert_eq!(first.files_scanned, 256);
    assert_eq!(files.calls.load(Ordering::SeqCst), 2);

    let second = search
        .search(&SearchRequest::new("needle"))
        .expect("second search reuses the partial snapshot");
    assert_eq!(second.matches.len(), 1, "{:?}", second.matches);
    assert_eq!(second.matches[0].path, "a/needle.txt");
    assert_eq!(second.scan_capped.as_deref(), Some("time limit"));
    assert_eq!(files.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn search_does_not_cache_empty_or_failed_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("a.txt", Some("needle here\n"))], "base");
    let pinned = repo(&repo_dir, &base, &base);

    let timeout_once = Arc::new(TimeoutOnceFiles {
        inner: pinned.head_files(),
        calls: AtomicUsize::new(0),
    });
    let search = HeadSearch::new(
        &pinned,
        Arc::clone(&timeout_once) as Arc<dyn RepoFiles>,
        Secrets::default(),
    )
    .with_timeout(Duration::from_secs(5));
    let empty = search
        .search(&SearchRequest::new("needle"))
        .expect("empty snapshot returns a capped empty result without running rg");
    assert!(empty.matches.is_empty(), "{:?}", empty.matches);
    assert_eq!(empty.scan_capped.as_deref(), Some("time limit"));
    assert_eq!(empty.files_scanned, 0);
    let second = search
        .search(&SearchRequest::new("needle"))
        .expect("empty timeout snapshot was not cached");
    assert_eq!(second.matches.len(), 1, "{:?}", second.matches);
    assert_eq!(second.matches[0].path, "a.txt");
    assert_eq!(timeout_once.calls.load(Ordering::SeqCst), 2);

    let list_once = Arc::new(ListFailsOnceFiles {
        inner: pinned.head_files(),
        calls: AtomicUsize::new(0),
    });
    let search = HeadSearch::new(
        &pinned,
        Arc::clone(&list_once) as Arc<dyn RepoFiles>,
        Secrets::default(),
    );
    let err = search
        .search(&SearchRequest::new("needle"))
        .expect_err("a failed snapshot build reports an error");
    assert!(matches!(err, SearchError::Failed(_)), "{err}");
    let retry = search
        .search(&SearchRequest::new("needle"))
        .expect("failed snapshot build was not cached");
    assert_eq!(retry.matches.len(), 1, "{:?}", retry.matches);
    assert_eq!(list_once.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn search_stops_at_snapshot_byte_and_cache_limits() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            ("a/first.txt", Some("needle one\n")),
            ("b/second.txt", Some("other two\n")),
            ("c/third.txt", Some("other three\n")),
        ],
        "base",
    );
    let pinned = repo(&repo_dir, &base, &base);
    let search = HeadSearch::new(&pinned, pinned.head_files(), Secrets::default())
        .with_snapshot_limits(25, 1024, 4);
    let capped = search
        .search(&SearchRequest::new("needle"))
        .expect("byte-capped partial snapshot still searches");
    assert_eq!(capped.matches.len(), 1, "{:?}", capped.matches);
    assert_eq!(capped.matches[0].path, "a/first.txt");
    assert_eq!(
        capped.scan_capped.as_deref(),
        Some("25-byte snapshot limit")
    );
    assert_eq!(capped.files_scanned, 2);

    let scoped_dir = tempfile::tempdir().unwrap();
    let scoped_repo = scoped_dir.path().join("repo");
    init(&scoped_repo);
    let base = commit(
        &scoped_repo,
        &[
            ("a/first.txt", Some("alpha\n")),
            ("b/second.txt", Some("beta!\n")),
        ],
        "base",
    );
    let pinned = repo(&scoped_repo, &base, &base);
    let files = Arc::new(TimeoutAfterChunkFiles {
        inner: pinned.head_files(),
        calls: AtomicUsize::new(0),
        fail_after: usize::MAX,
    });
    let search = HeadSearch::new(
        &pinned,
        Arc::clone(&files) as Arc<dyn RepoFiles>,
        Secrets::default(),
    )
    .with_snapshot_limits(1024, 6, 4);
    search
        .search(&SearchRequest::new("alpha").with_path(path("a")))
        .unwrap();
    assert_eq!(files.calls.load(Ordering::SeqCst), 1);
    search
        .search(&SearchRequest::new("beta").with_path(path("b")))
        .unwrap();
    assert_eq!(files.calls.load(Ordering::SeqCst), 2);
    search
        .search(&SearchRequest::new("alpha").with_path(path("a")))
        .unwrap();
    assert_eq!(
        files.calls.load(Ordering::SeqCst),
        3,
        "the cache evicts an earlier scope when the byte budget is full"
    );
}

#[test]
fn search_evicts_scoped_snapshots_before_the_whole_repository_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            ("a/first.txt", Some("alpha\n")),
            ("b/second.txt", Some("beta!\n")),
        ],
        "base",
    );
    let pinned = repo(&repo_dir, &base, &base);

    let make = || {
        Arc::new(TimeoutAfterChunkFiles {
            inner: pinned.head_files(),
            calls: AtomicUsize::new(0),
            fail_after: usize::MAX,
        })
    };

    // Scope limit: inserting a third snapshot evicts the first scoped one, not the whole-repo one.
    let scope_files = make();
    let search = HeadSearch::new(
        &pinned,
        Arc::clone(&scope_files) as Arc<dyn RepoFiles>,
        Secrets::default(),
    )
    .with_snapshot_limits(1024, 1024, 2);
    search.search(&SearchRequest::new("alpha")).unwrap();
    search
        .search(&SearchRequest::new("alpha").with_path(path("a")))
        .unwrap();
    search
        .search(&SearchRequest::new("beta").with_path(path("b")))
        .unwrap();
    assert_eq!(scope_files.calls.load(Ordering::SeqCst), 3);
    search.search(&SearchRequest::new("alpha")).unwrap();
    assert_eq!(
        scope_files.calls.load(Ordering::SeqCst),
        3,
        "the whole-repository snapshot stays cached"
    );
    search
        .search(&SearchRequest::new("alpha").with_path(path("a")))
        .unwrap();
    assert_eq!(
        scope_files.calls.load(Ordering::SeqCst),
        4,
        "the evicted scoped snapshot is rebuilt"
    );

    // Byte limit: the whole repository is 12 bytes and one scope is 6 bytes.
    let byte_files = make();
    let search = HeadSearch::new(
        &pinned,
        Arc::clone(&byte_files) as Arc<dyn RepoFiles>,
        Secrets::default(),
    )
    .with_snapshot_limits(1024, 18, 4);
    search.search(&SearchRequest::new("alpha")).unwrap();
    search
        .search(&SearchRequest::new("alpha").with_path(path("a")))
        .unwrap();
    assert_eq!(byte_files.calls.load(Ordering::SeqCst), 2);
    search
        .search(&SearchRequest::new("beta").with_path(path("b")))
        .unwrap();
    assert_eq!(byte_files.calls.load(Ordering::SeqCst), 3);
    search.search(&SearchRequest::new("alpha")).unwrap();
    assert_eq!(
        byte_files.calls.load(Ordering::SeqCst),
        3,
        "the byte limit evicts the scoped snapshot before the whole-repository snapshot"
    );
}

#[test]
fn scoped_snapshot_that_does_not_fit_beside_whole_repository_is_not_cached() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            ("a/first.txt", Some("alpha\n")),
            ("b/second.txt", Some("beta!\n")),
        ],
        "base",
    );
    let pinned = repo(&repo_dir, &base, &base);
    let files = Arc::new(TimeoutAfterChunkFiles {
        inner: pinned.head_files(),
        calls: AtomicUsize::new(0),
        fail_after: usize::MAX,
    });
    let search = HeadSearch::new(
        &pinned,
        Arc::clone(&files) as Arc<dyn RepoFiles>,
        Secrets::default(),
    )
    .with_snapshot_limits(1024, 17, 4);

    search
        .search(&SearchRequest::new("alpha"))
        .expect("whole-repository snapshot builds and fits");
    assert_eq!(files.calls.load(Ordering::SeqCst), 1);
    let scoped = search
        .search(&SearchRequest::new("alpha").with_path(path("a")))
        .expect("scoped snapshot that does not fit still searches");
    assert_eq!(scoped.matches.len(), 1, "{:?}", scoped.matches);
    assert_eq!(files.calls.load(Ordering::SeqCst), 2);
    search
        .search(&SearchRequest::new("alpha"))
        .expect("whole-repository snapshot stays cached");
    assert_eq!(
        files.calls.load(Ordering::SeqCst),
        2,
        "the scoped snapshot is not cached instead of evicting the whole-repository snapshot"
    );
}

#[cfg(unix)]
#[test]
fn head_tree_batch_read_enforces_head_and_regular_files() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            ("only_in_base.txt", Some("base secret payload\n")),
            ("dir/regular.txt", Some("line with TOP_SECRET_BATCH_99\n")),
        ],
        "base",
    );
    std::fs::remove_file(repo_dir.join("only_in_base.txt")).unwrap();
    symlink("dir/regular.txt", repo_dir.join("link.txt")).unwrap();
    let head = commit(&repo_dir, &[], "remove base file and add symlink");

    let pinned = repo(&repo_dir, &base, &head);
    let files = pinned.head_files_with_secrets(Secrets::new(["TOP_SECRET_BATCH_99".to_string()]));
    let batch = files
        .read_files_batch(
            &[
                path("dir/regular.txt"),
                path("only_in_base.txt"),
                path("link.txt"),
                path("dir"),
                path("does_not_exist.txt"),
            ],
            1024,
            Duration::from_secs(5),
        )
        .unwrap();

    assert_eq!(batch.len(), 5);
    let regular = String::from_utf8(batch[0].as_ref().unwrap().clone().unwrap()).unwrap();
    assert!(!regular.contains("TOP_SECRET_BATCH_99"), "{regular}");
    assert!(regular.contains(REDACTED), "{regular}");
    assert_eq!(batch[1].as_ref().unwrap(), &None);
    assert!(
        matches!(batch[2], Err(RepoReadError::NotAFile(ref reason)) if reason.contains("symbolic link")),
        "{:?}",
        batch[2]
    );
    assert!(
        matches!(batch[3], Err(RepoReadError::NotAFile(ref reason)) if reason.contains("directory")),
        "{:?}",
        batch[3]
    );
    assert_eq!(batch[4].as_ref().unwrap(), &None);
}
