//! The kernel-owned hardened ripgrep (`rg`) search service for the built-in `grep` tool.
//!
//! The plugin never spawns a process. It sends a typed [`SearchRequest`] through the
//! [`TextSearch`] handle in its `ToolCtx`. This service:
//!
//! - resolves `rg` once from an absolute `PATH` directory outside the repository, mirroring the
//!   git service, so a repository cannot plant or redirect the binary;
//! - materializes a private snapshot of the pinned PR head tree through the hardened
//!   [`RepoFiles`] handle (regular files only; symbolic links, submodules, binary files and
//!   oversized blobs are skipped), scoped to the request's `path` prefix, never reading the work
//!   tree. It reads the selected files in bounded chunks, keeps the files already written when a
//!   time or byte limit stops the build, and bounds snapshots at 512 MiB each and 512 MiB across
//!   the cached scopes (at most four). Eviction removes scoped snapshots before the
//!   whole-repository snapshot. Empty and failed snapshots are not cached;
//! - runs `rg` with fixed read-only flags (`--no-config`, `--no-follow`, `--no-pre`,
//!   `--no-search-zip`, no raw flags, always `--` before pattern and path), a clean environment
//!   with no secrets, and a bounded timeout;
//! - routes stdout and stderr through the kernel's bounded lookahead redaction
//!   ([`Secrets::capture_read_cap`] and [`Secrets::finalize_bounded_bytes`]) before returning
//!   bounded, redacted results.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use plugin_api::{
    RepoEntryKind, RepoFiles, RepoPath, RepoReadError, SEARCH_MAX_GLOB_BYTES, SEARCH_MAX_MATCHES,
    SEARCH_MAX_OUTPUT_BYTES, SEARCH_MAX_PATTERN_BYTES, SearchError, SearchMatch, SearchRequest,
    SearchResult, TextSearch,
};
use tempfile::TempDir;

use crate::git::{Repo, ResolvedProgram, find_program};
use crate::secrets::{Secrets, StreamEnd};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const SNAPSHOT_CHUNK_FILES: usize = 256;
const SNAPSHOT_CHUNK_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CACHED_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SNAPSHOT_SCOPES: usize = 4;

/// A materialized snapshot of the pinned PR head tree, scoped to one requested path prefix.
struct Snapshot {
    root: TempDir,
    stored_files: usize,
    stored_bytes: u64,
    files_scanned: usize,
    failed_files: usize,
    first_failure: Option<String>,
    scan_capped: Option<String>,
    listing_truncated: bool,
}

/// What one bounded `rg` process produced after capture and stream-end classification.
struct Captured {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
    exit_code: Option<i32>,
    timed_out: bool,
    killed_for_stdout_cap: bool,
    killed_for_stderr_cap: bool,
    killed_by_kernel: bool,
    signal_terminated: bool,
}

type SnapshotCache = BTreeMap<Option<String>, Arc<Snapshot>>;

/// Kernel-owned hardened ripgrep search service over the pinned PR head tree.
///
/// The service resolves `rg` when constructed. If `rg` is absent from the allowed `PATH`, every
/// search returns [`SearchError::Unavailable`] with a clear message and the review continues.
pub struct HeadSearch {
    files: Arc<dyn RepoFiles>,
    secrets: Secrets,
    program: Result<ResolvedProgram, String>,
    timeout: Duration,
    max_snapshot_bytes: u64,
    max_cached_bytes: u64,
    max_scopes: usize,
    snapshots: Mutex<SnapshotCache>,
}

impl HeadSearch {
    /// Builds the search service for `repo`, reading the pinned PR head tree through `files`
    /// (normally `repo.head_files_with_secrets(secrets)`) and redacting output with `secrets`.
    pub fn new(repo: &Repo, files: Arc<dyn RepoFiles>, secrets: Secrets) -> Self {
        let path_env = std::env::var_os("PATH");
        let program = match find_program("rg", path_env.as_deref(), repo.checkout_root()) {
            Some(resolved) => Ok(resolved),
            None => Err(
                "ripgrep (`rg`) is not installed in an absolute PATH directory outside the repository"
                    .to_string(),
            ),
        };
        HeadSearch {
            files,
            secrets,
            program,
            timeout: DEFAULT_TIMEOUT,
            max_snapshot_bytes: MAX_SNAPSHOT_BYTES,
            max_cached_bytes: MAX_CACHED_SNAPSHOT_BYTES,
            max_scopes: MAX_SNAPSHOT_SCOPES,
            snapshots: Mutex::new(BTreeMap::new()),
        }
    }

    /// Overrides the resolved `rg` program for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_program(mut self, program: impl Into<PathBuf>, path_env: Option<&OsStr>) -> Self {
        self.program = Ok(ResolvedProgram {
            program: program.into(),
            path_env: path_env
                .map(OsStr::to_os_string)
                .unwrap_or_else(|| std::ffi::OsString::from("/usr/bin:/bin")),
        });
        self
    }

    /// Overrides the per-search timeout for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the snapshot byte budgets and scope limit for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_snapshot_limits(
        mut self,
        max_snapshot_bytes: u64,
        max_cached_bytes: u64,
        max_scopes: usize,
    ) -> Self {
        self.max_snapshot_bytes = max_snapshot_bytes;
        self.max_cached_bytes = max_cached_bytes;
        self.max_scopes = max_scopes;
        self
    }

    fn snapshot(&self, prefix: Option<&RepoPath>) -> Result<Arc<Snapshot>, SearchError> {
        let key = prefix.map(|path| path.as_str().to_string());
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(snapshot) = guard.get(&key) {
            return Ok(Arc::clone(snapshot));
        }
        let built = build_snapshot(
            self.files.as_ref(),
            prefix,
            &self.secrets,
            self.timeout,
            self.max_snapshot_bytes,
        )
        .map(Arc::new)
        .map_err(|reason| SearchError::Failed(self.secrets.redact(&reason).into_owned()))?;
        if built.stored_files > 0
            && self.max_scopes > 0
            && built.stored_bytes <= self.max_cached_bytes
        {
            while guard.len() >= self.max_scopes {
                let Some(evict) = guard.keys().next_back().cloned() else {
                    break;
                };
                guard.remove(&evict);
            }
            let mut cached_bytes: u64 = guard.values().map(|s| s.stored_bytes).sum();
            let mut cache = true;
            while !guard.is_empty()
                && cached_bytes.saturating_add(built.stored_bytes) > self.max_cached_bytes
            {
                if key.is_some() && guard.len() == 1 && guard.contains_key(&None) {
                    cache = false;
                    break;
                }
                let Some(evict) = guard.keys().next_back().cloned() else {
                    break;
                };
                if let Some(removed) = guard.remove(&evict) {
                    cached_bytes = cached_bytes.saturating_sub(removed.stored_bytes);
                }
            }
            if cache {
                guard.insert(key, Arc::clone(&built));
            }
        }
        Ok(built)
    }
}

impl TextSearch for HeadSearch {
    fn search(&self, request: &SearchRequest) -> Result<SearchResult, SearchError> {
        validate_request(request)?;
        let rg = match &self.program {
            Ok(rg) => rg,
            Err(reason) => return Err(SearchError::Unavailable(reason.clone())),
        };
        let snapshot_started = Instant::now();
        let snapshot = self.snapshot(request.path.as_ref())?;
        if snapshot.stored_files == 0 {
            return finish_result(
                snapshot.as_ref(),
                SearchResult::new(Vec::new()).with_timeout(self.timeout),
            );
        }
        let rg_timeout = self.timeout.saturating_sub(snapshot_started.elapsed());

        let mut target = None;
        if let Some(prefix) = &request.path {
            let candidate = snapshot.root.path().join(prefix.as_str());
            if !candidate.exists() {
                return finish_result(
                    snapshot.as_ref(),
                    SearchResult::new(Vec::new()).with_timeout(self.timeout),
                );
            }
            let canonical_root = std::fs::canonicalize(snapshot.root.path()).map_err(|_| {
                SearchError::Failed("cannot resolve the search snapshot".to_string())
            })?;
            let canonical_target = std::fs::canonicalize(&candidate)
                .map_err(|_| SearchError::Failed("cannot resolve the search path".to_string()))?;
            if !canonical_target.starts_with(&canonical_root) {
                return Err(SearchError::Failed(
                    "the search path escapes the pinned head snapshot".to_string(),
                ));
            }
            target = Some(prefix.as_str().to_string());
        }

        let cap = request.max_output_bytes.min(SEARCH_MAX_OUTPUT_BYTES);
        let cap = cap.max(1);
        let stderr_cap = cap.min(MAX_STDERR_BYTES);
        let stdout_read_cap = self.secrets.capture_read_cap(cap);
        let stderr_read_cap = self.secrets.capture_read_cap(stderr_cap);

        let mut command = Command::new(&rg.program);
        command.env_clear();
        command.env("PATH", &rg.path_env);
        command.env("LC_ALL", "C");
        command.env("RIPGREP_CONFIG_PATH", "/dev/null");
        command.current_dir(snapshot.root.path());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.args([
            "--no-config",
            "--no-follow",
            "--no-pre",
            "--no-search-zip",
            "--color=never",
            "--no-heading",
            "--with-filename",
            "--line-number",
            "--null",
            "--hidden",
            "--no-ignore",
            "--no-binary",
            "--sort=path",
        ]);
        if request.fixed_strings {
            command.arg("--fixed-strings");
        }
        if request.case_insensitive {
            command.arg("--ignore-case");
        }
        if let Some(glob) = &request.glob {
            command.arg(format!("--glob={glob}"));
        }
        command.arg("--");
        command.arg(&request.pattern);
        if let Some(target) = &target {
            command.arg(target);
        }
        configure_child(&mut command);

        let captured = run_captured(command, stdout_read_cap, stderr_read_cap, rg_timeout)
            .map_err(|err| match err {
                SearchError::Failed(reason) => {
                    SearchError::Failed(self.secrets.redact(&reason).into_owned())
                }
                other => other,
            })?;

        let stdout_stream_end = if captured.timed_out {
            StreamEnd::Incomplete
        } else if captured.stdout_truncated || captured.killed_for_stdout_cap {
            StreamEnd::Truncated
        } else if captured.killed_by_kernel || captured.signal_terminated {
            StreamEnd::Incomplete
        } else {
            StreamEnd::Complete
        };
        let stdout_final =
            self.secrets
                .finalize_bounded_bytes(&captured.stdout, cap, stdout_stream_end);
        let stderr_stream_end = if captured.timed_out {
            StreamEnd::Incomplete
        } else if captured.stderr_truncated || captured.killed_for_stderr_cap {
            StreamEnd::Truncated
        } else if captured.killed_by_kernel || captured.signal_terminated {
            StreamEnd::Incomplete
        } else {
            StreamEnd::Complete
        };
        let stderr_final =
            self.secrets
                .finalize_bounded_bytes(&captured.stderr, stderr_cap, stderr_stream_end);
        let stderr_text = stderr_final.text.trim();

        if !captured.timed_out && !captured.stdout_truncated {
            let success =
                matches!(captured.exit_code, Some(0) | Some(1)) && !captured.killed_for_stderr_cap;
            if !success {
                let detail = if let Some(code) = captured.exit_code {
                    if stderr_text.is_empty() {
                        format!("ripgrep failed with exit code {code}")
                    } else if stderr_text.contains("regex parse error") {
                        format!("invalid regular expression: {stderr_text}")
                    } else {
                        format!("ripgrep failed: {stderr_text}")
                    }
                } else if captured.killed_for_stderr_cap {
                    if stderr_text.is_empty() {
                        format!(
                            "ripgrep failed and its error output exceeded the {stderr_cap}-byte cap"
                        )
                    } else {
                        format!("ripgrep failed: {stderr_text}")
                    }
                } else if stderr_text.is_empty() {
                    "ripgrep terminated by a signal".to_string()
                } else {
                    format!("ripgrep failed: {stderr_text}")
                };
                return Err(SearchError::Failed(detail));
            }
        }

        let untrusted_last = stdout_final.truncated || stdout_stream_end == StreamEnd::Incomplete;
        let (matches, matches_capped) =
            parse_matches(&stdout_final.text, request.max_matches, untrusted_last);
        let result = SearchResult::new(matches)
            .with_matches_capped(matches_capped)
            .with_output_truncated(stdout_final.truncated)
            .with_timed_out(captured.timed_out)
            .with_timeout(self.timeout);
        finish_result(snapshot.as_ref(), result)
    }
}

fn validate_request(request: &SearchRequest) -> Result<(), SearchError> {
    if request.pattern.is_empty() {
        return Err(SearchError::InvalidRequest(
            "`pattern` must not be empty".to_string(),
        ));
    }
    if request.pattern.len() > SEARCH_MAX_PATTERN_BYTES {
        return Err(SearchError::InvalidRequest(format!(
            "`pattern` is longer than the {SEARCH_MAX_PATTERN_BYTES}-byte limit"
        )));
    }
    if request.pattern.contains('\0') {
        return Err(SearchError::InvalidRequest(
            "`pattern` must not contain a NUL byte".to_string(),
        ));
    }
    if request.max_matches == 0 || request.max_matches > SEARCH_MAX_MATCHES {
        return Err(SearchError::InvalidRequest(format!(
            "`max_matches` must be between 1 and {SEARCH_MAX_MATCHES}"
        )));
    }
    if request.max_output_bytes == 0 {
        return Err(SearchError::InvalidRequest(
            "`max_output_bytes` must be at least 1".to_string(),
        ));
    }
    if let Some(glob) = &request.glob {
        if glob.is_empty() {
            return Err(SearchError::InvalidRequest(
                "`glob` must not be empty".to_string(),
            ));
        }
        if glob.len() > SEARCH_MAX_GLOB_BYTES {
            return Err(SearchError::InvalidRequest(format!(
                "`glob` is longer than the {SEARCH_MAX_GLOB_BYTES}-byte limit"
            )));
        }
        if glob.chars().any(|c| c.is_control() || c == '\0') {
            return Err(SearchError::InvalidRequest(
                "`glob` holds a control character".to_string(),
            ));
        }
    }
    Ok(())
}

fn finish_result(snapshot: &Snapshot, result: SearchResult) -> Result<SearchResult, SearchError> {
    if result.matches.is_empty()
        && snapshot.scan_capped.is_none()
        && snapshot.files_scanned == 0
        && snapshot.failed_files > 0
    {
        let detail = snapshot
            .first_failure
            .clone()
            .unwrap_or_else(|| "unknown error".to_string());
        let message = if snapshot.failed_files == 1 {
            format!("search failed on the only candidate file: {detail}")
        } else {
            format!(
                "search failed on all {} candidate files; first error: {detail}",
                snapshot.failed_files
            )
        };
        return Err(SearchError::Failed(message));
    }
    Ok(result
        .with_files_scanned(snapshot.files_scanned)
        .with_failures(snapshot.failed_files, snapshot.first_failure.clone())
        .with_scan_capped(snapshot.scan_capped.clone())
        .with_listing_truncated(snapshot.listing_truncated))
}

fn snapshot_budget(timeout: Duration) -> Duration {
    timeout.saturating_sub(timeout / 4)
}

fn format_byte_limit(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB && (bytes & (MIB - 1)) == 0 {
        format!("{} MiB snapshot limit", bytes / MIB)
    } else {
        format!("{bytes}-byte snapshot limit")
    }
}

fn is_timeout_error(err: &RepoReadError) -> bool {
    matches!(err, RepoReadError::TimedOut)
}

struct SnapshotBuilder<'a> {
    files: &'a dyn RepoFiles,
    secrets: &'a Secrets,
    root: &'a std::path::Path,
    deadline: Instant,
    max_bytes: u64,
    stored_files: usize,
    stored_bytes: u64,
    files_scanned: usize,
    failed_files: usize,
    first_failure: Option<String>,
    scan_capped: Option<String>,
}

impl SnapshotBuilder<'_> {
    fn timed_out(&self) -> bool {
        Instant::now() >= self.deadline
    }

    fn mark_time_limit(&mut self) {
        if self.scan_capped.is_none() {
            self.scan_capped = Some("time limit".to_string());
        }
    }

    fn mark_byte_limit(&mut self) {
        if self.scan_capped.is_none() {
            self.scan_capped = Some(format_byte_limit(self.max_bytes));
        }
    }

    fn record_failure(&mut self, path: &str, reason: &str) {
        self.failed_files += 1;
        if self.first_failure.is_none() {
            let formatted = format!("`{path}`: {reason}");
            self.first_failure = Some(self.secrets.redact(&formatted).into_owned());
        }
    }

    fn process_chunk(&mut self, chunk: &[RepoPath]) -> Result<bool, String> {
        if chunk.is_empty() {
            return Ok(true);
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            self.mark_time_limit();
            return Ok(false);
        }
        match self
            .files
            .read_files_batch(chunk, MAX_FILE_BYTES, remaining)
        {
            Ok(results) => {
                for (index, path) in chunk.iter().enumerate() {
                    if self.scan_capped.is_some() {
                        return Ok(false);
                    }
                    if self.timed_out() {
                        self.mark_time_limit();
                        return Ok(false);
                    }
                    match results.get(index) {
                        Some(Ok(Some(bytes))) => {
                            if bytes.len() as u64 > MAX_FILE_BYTES {
                                continue;
                            }
                            let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
                            if bytes[..sniff_len].contains(&0) {
                                self.files_scanned += 1;
                                continue;
                            }
                            if self.stored_bytes.saturating_add(bytes.len() as u64) > self.max_bytes
                            {
                                self.mark_byte_limit();
                                return Ok(false);
                            }
                            self.files_scanned += 1;
                            write_snapshot_file(self.root, path.as_str(), bytes)?;
                            self.stored_files += 1;
                            self.stored_bytes =
                                self.stored_bytes.saturating_add(bytes.len() as u64);
                        }
                        Some(Ok(None)) => {
                            self.record_failure(path.as_str(), "missing from the PR head tree")
                        }
                        Some(Err(RepoReadError::TooLarge { .. })) => {}
                        Some(Err(err)) => self.record_failure(path.as_str(), &err.to_string()),
                        None => self.record_failure(path.as_str(), "read result is missing"),
                    }
                }
                Ok(true)
            }
            Err(err) => {
                if self.timed_out() || is_timeout_error(&err) {
                    self.mark_time_limit();
                    Ok(false)
                } else {
                    let reason = err.to_string();
                    for path in chunk {
                        self.record_failure(path.as_str(), &reason);
                    }
                    Ok(true)
                }
            }
        }
    }
}

fn build_snapshot(
    files: &dyn RepoFiles,
    prefix: Option<&RepoPath>,
    secrets: &Secrets,
    timeout: Duration,
    max_snapshot_bytes: u64,
) -> Result<Snapshot, String> {
    let started = Instant::now();
    let snapshot_budget = snapshot_budget(timeout);
    let deadline = started + snapshot_budget;
    let listing = match files.list_tree_with_timeout(prefix, snapshot_budget) {
        Ok(listing) => listing,
        Err(err) => {
            if Instant::now() >= deadline {
                let root = tempfile::tempdir()
                    .map_err(|err| format!("cannot create the private search snapshot: {err}"))?;
                return Ok(Snapshot {
                    root,
                    stored_files: 0,
                    stored_bytes: 0,
                    files_scanned: 0,
                    failed_files: 0,
                    first_failure: None,
                    scan_capped: Some("time limit".to_string()),
                    listing_truncated: false,
                });
            }
            return Err(format!("cannot list the PR head tree: {err}"));
        }
    };
    let root = tempfile::tempdir()
        .map_err(|err| format!("cannot create the private search snapshot: {err}"))?;
    let mut builder = SnapshotBuilder {
        files,
        secrets,
        root: root.path(),
        deadline,
        max_bytes: max_snapshot_bytes,
        stored_files: 0,
        stored_bytes: 0,
        files_scanned: 0,
        failed_files: 0,
        first_failure: None,
        scan_capped: None,
    };
    let mut pending: Vec<RepoPath> = Vec::new();
    let mut pending_bytes: u64 = 0;
    let mut stopped = false;

    for entry in &listing.entries {
        if entry.kind != RepoEntryKind::File || entry.size > MAX_FILE_BYTES {
            continue;
        }
        if builder.timed_out() {
            builder.mark_time_limit();
            stopped = true;
            break;
        }
        let needs_flush = !pending.is_empty()
            && (pending.len() >= SNAPSHOT_CHUNK_FILES
                || pending_bytes.saturating_add(entry.size) > SNAPSHOT_CHUNK_BYTES
                || builder
                    .stored_bytes
                    .saturating_add(pending_bytes)
                    .saturating_add(entry.size)
                    > builder.max_bytes);
        if needs_flush {
            if !builder.process_chunk(&pending)? {
                stopped = true;
                break;
            }
            pending.clear();
            pending_bytes = 0;
            if builder.timed_out() {
                builder.mark_time_limit();
                stopped = true;
                break;
            }
        }
        if builder.scan_capped.is_some() {
            stopped = true;
            break;
        }
        if builder
            .stored_bytes
            .saturating_add(pending_bytes)
            .saturating_add(entry.size)
            > builder.max_bytes
        {
            builder.mark_byte_limit();
            stopped = true;
            break;
        }
        match RepoPath::new(&entry.path) {
            Ok(path) => {
                pending.push(path);
                pending_bytes = pending_bytes.saturating_add(entry.size);
            }
            Err(reason) => builder.record_failure(&entry.path, &reason),
        }
    }
    if !stopped && !pending.is_empty() && builder.scan_capped.is_none() {
        let _ = builder.process_chunk(&pending)?;
    }

    let stored_files = builder.stored_files;
    let stored_bytes = builder.stored_bytes;
    let files_scanned = builder.files_scanned;
    let failed_files = builder.failed_files;
    let first_failure = builder.first_failure.take();
    let scan_capped = builder.scan_capped.take();
    drop(builder);
    Ok(Snapshot {
        root,
        stored_files,
        stored_bytes,
        files_scanned,
        failed_files,
        first_failure,
        scan_capped,
        listing_truncated: listing.truncated,
    })
}

fn write_snapshot_file(root: &std::path::Path, relative: &str, bytes: &[u8]) -> Result<(), String> {
    let mut parent = root.to_path_buf();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        parent.push(part);
        match std::fs::create_dir(&parent) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err("cannot create a search snapshot directory".to_string()),
        }
    }
    let file_name = relative
        .rsplit('/')
        .next()
        .ok_or_else(|| "invalid snapshot path".to_string())?;
    let destination = parent.join(file_name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&destination)
        .map_err(|_| "cannot create a search snapshot file".to_string())?;
    file.write_all(bytes)
        .map_err(|_| "cannot write a search snapshot file".to_string())
}

fn parse_matches(text: &str, max_matches: usize, untrusted_last: bool) -> (Vec<SearchMatch>, bool) {
    let mut matches = Vec::new();
    let mut capped = false;
    let mut records: Vec<&str> = text.split('\n').collect();
    if let Some(last) = records.last()
        && (last.is_empty() || (untrusted_last && !text.ends_with('\n')))
    {
        records.pop();
    }
    for record in records {
        if record.is_empty() {
            continue;
        }
        let Some((path, rest)) = record.split_once('\0') else {
            continue;
        };
        let Some((line_raw, content)) = rest.split_once(':') else {
            continue;
        };
        let Ok(line) = line_raw.parse::<u64>() else {
            continue;
        };
        if RepoPath::new(path).is_err() {
            continue;
        }
        if matches.len() >= max_matches {
            capped = true;
            break;
        }
        let content = content.trim_end_matches('\r');
        matches.push(SearchMatch::new(path, line, content));
    }
    (matches, capped)
}

fn run_captured(
    mut command: Command,
    stdout_read_cap: usize,
    stderr_read_cap: usize,
    timeout: Duration,
) -> Result<Captured, SearchError> {
    let mut child = command.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            SearchError::Unavailable(format!(
                "ripgrep (`rg`) is not installed: cannot start the resolved program ({err})"
            ))
        } else {
            SearchError::Failed(format!("cannot start ripgrep: {err}"))
        }
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| SearchError::Failed("ripgrep stdout pipe is unavailable".to_string()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| SearchError::Failed("ripgrep stderr pipe is unavailable".to_string()))?;

    let stdout_capped = Arc::new(AtomicBool::new(false));
    let stderr_capped = Arc::new(AtomicBool::new(false));
    let stdout_flag = Arc::clone(&stdout_capped);
    let stdout_limit = stdout_read_cap.saturating_add(1);
    let stdout_handle = std::thread::spawn(move || {
        let bytes = read_capped(stdout, stdout_limit);
        if bytes.len() > stdout_read_cap {
            stdout_flag.store(true, Ordering::Release);
        }
        bytes
    });
    let stderr_flag = Arc::clone(&stderr_capped);
    let stderr_limit = stderr_read_cap.saturating_add(1);
    let stderr_handle = std::thread::spawn(move || {
        let bytes = read_capped(stderr, stderr_limit);
        if bytes.len() > stderr_read_cap {
            stderr_flag.store(true, Ordering::Release);
        }
        bytes
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut killed_for_stdout_cap = false;
    let mut killed_for_stderr_cap = false;
    let mut killed_by_kernel = false;
    let mut exit_status: Option<ExitStatus> = None;

    loop {
        if stdout_capped.load(Ordering::Acquire) {
            killed_for_stdout_cap = true;
            killed_by_kernel = true;
            kill_process_tree(&mut child);
            break;
        }
        if stderr_capped.load(Ordering::Acquire) {
            killed_for_stderr_cap = true;
            killed_by_kernel = true;
            kill_process_tree(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {}
            Err(_) => {
                killed_by_kernel = true;
                kill_process_tree(&mut child);
                break;
            }
        }
        if Instant::now() >= deadline {
            timed_out = true;
            killed_by_kernel = true;
            kill_process_tree(&mut child);
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    // Join the reader threads before classifying exit status so a pipe-close SIGPIPE cannot race
    // with the capture of the final bytes.
    let stdout_raw = stdout_handle.join().unwrap_or_default();
    let stderr_raw = stderr_handle.join().unwrap_or_default();
    let stdout_truncated = stdout_raw.len() > stdout_read_cap;
    let stderr_truncated = stderr_raw.len() > stderr_read_cap;
    let mut stdout_bytes = stdout_raw;
    let mut stderr_bytes = stderr_raw;
    if stdout_bytes.len() > stdout_read_cap {
        stdout_bytes.truncate(stdout_read_cap);
    }
    if stderr_bytes.len() > stderr_read_cap {
        stderr_bytes.truncate(stderr_read_cap);
    }
    let signal_terminated = exit_status.is_some_and(|status| status.code().is_none());

    Ok(Captured {
        stdout: stdout_bytes,
        stderr: stderr_bytes,
        stdout_truncated,
        stderr_truncated,
        exit_code: exit_status.and_then(|status| status.code()),
        timed_out,
        killed_for_stdout_cap,
        killed_for_stderr_cap,
        killed_by_kernel,
        signal_terminated,
    })
}

fn read_capped(mut reader: impl Read, limit: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = (&mut reader)
        .take(u64::try_from(limit).unwrap_or(u64::MAX))
        .read_to_end(&mut buf);
    buf
}

#[cfg(unix)]
fn configure_child(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_child(_command: &mut Command) {}

fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = i32::try_from(child.id()).ok()
        && pid > 0
    {
        // SAFETY: kill(-pid, SIGKILL) targets only the child's own process group, created by
        // configure_child's process_group(0); negative PID never names our own group.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
