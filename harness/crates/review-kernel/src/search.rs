//! The kernel-owned hardened ripgrep (`rg`) search service for the built-in `grep` tool.
//!
//! The plugin never spawns a process. It sends a typed [`SearchRequest`] through the
//! [`TextSearch`] handle in its `ToolCtx`. This service:
//!
//! - resolves `rg` once from an absolute `PATH` directory outside the repository, mirroring the
//!   git service, so a repository cannot plant or redirect the binary;
//! - materializes a fresh private snapshot of the pinned PR head tree through the hardened
//!   [`RepoFiles`] handle (regular files only; symbolic links, submodules, binary files and
//!   oversized blobs are skipped), never reading the work tree;
//! - runs `rg` with fixed read-only flags (`--no-config`, `--no-follow`, `--no-pre`,
//!   `--no-search-zip`, no raw flags, always `--` before pattern and path), a clean environment
//!   with no secrets, and a bounded timeout;
//! - routes stdout and stderr through the kernel's bounded lookahead redaction
//!   ([`Secrets::capture_read_cap`] and [`Secrets::finalize_bounded_bytes`]) before returning
//!   bounded, redacted results.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use plugin_api::{
    RepoEntryKind, RepoFiles, RepoPath, RepoReadError, SearchError, SearchMatch, SearchRequest,
    SearchResult, TextSearch,
};
use tempfile::TempDir;

use crate::git::{Repo, find_program};
use crate::secrets::{Secrets, StreamEnd};

const MAX_PATTERN_BYTES: usize = 1024;
const MAX_GLOB_BYTES: usize = 1024;
const MAX_MATCHES_CAP: usize = 200;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const MAX_FILES_SCANNED: usize = 500;
const MAX_BYTES_SCANNED: u64 = 16 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Resolved `rg` program and the sanitized `PATH` it may see.
struct RgProgram {
    program: PathBuf,
    path_env: std::ffi::OsString,
}

/// A materialized snapshot of the pinned PR head tree.
struct Snapshot {
    root: TempDir,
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
    killed_for_cap: bool,
}

/// Kernel-owned hardened ripgrep search service over the pinned PR head tree.
///
/// The service resolves `rg` when constructed. If `rg` is absent from the allowed `PATH`, every
/// search returns [`SearchError::Unavailable`] with a clear message and the review continues.
pub struct HeadSearch {
    files: Arc<dyn RepoFiles>,
    secrets: Secrets,
    program: Result<RgProgram, String>,
    timeout: Duration,
    snapshot: Mutex<Option<Result<Arc<Snapshot>, String>>>,
}

impl HeadSearch {
    /// Builds the search service for `repo`, reading the pinned PR head tree through `files`
    /// (normally `repo.head_files_with_secrets(secrets)`) and redacting output with `secrets`.
    pub fn new(repo: &Repo, files: Arc<dyn RepoFiles>, secrets: Secrets) -> Self {
        let path_env = std::env::var_os("PATH");
        let program = match find_program("rg", path_env.as_deref(), repo.checkout_root()) {
            Some((program, path_env)) => Ok(RgProgram { program, path_env }),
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
            snapshot: Mutex::new(None),
        }
    }

    /// Overrides the resolved `rg` program for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_program(mut self, program: impl Into<PathBuf>, path_env: Option<&OsStr>) -> Self {
        self.program = Ok(RgProgram {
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

    fn snapshot(&self) -> Result<Arc<Snapshot>, SearchError> {
        let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() {
            let built = build_snapshot(self.files.as_ref()).map(Arc::new);
            *guard = Some(built);
        }
        match guard.as_ref().expect("snapshot was just initialized") {
            Ok(snapshot) => Ok(Arc::clone(snapshot)),
            Err(reason) => Err(SearchError::Failed(reason.clone())),
        }
    }
}

impl TextSearch for HeadSearch {
    fn search(&self, request: &SearchRequest) -> Result<SearchResult, SearchError> {
        validate_request(request)?;
        let rg = match &self.program {
            Ok(rg) => rg,
            Err(reason) => return Err(SearchError::Unavailable(reason.clone())),
        };
        let snapshot = self.snapshot()?;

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

        let cap = request.max_output_bytes.min(MAX_OUTPUT_BYTES);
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

        let captured = run_captured(command, stdout_read_cap, stderr_read_cap, self.timeout)?;

        let stream_end = if captured.timed_out {
            StreamEnd::Incomplete
        } else if captured.stdout_truncated {
            StreamEnd::Truncated
        } else {
            StreamEnd::Complete
        };
        let stdout_final = self
            .secrets
            .finalize_bounded_bytes(&captured.stdout, cap, stream_end);
        let stderr_stream_end = if captured.timed_out {
            StreamEnd::Incomplete
        } else if captured.stderr_truncated {
            StreamEnd::Truncated
        } else {
            StreamEnd::Complete
        };
        let stderr_final =
            self.secrets
                .finalize_bounded_bytes(&captured.stderr, stderr_cap, stderr_stream_end);
        let stderr_text = stderr_final.text.trim();

        if !captured.timed_out && !captured.killed_for_cap {
            match captured.exit_code {
                Some(0) | Some(1) => {}
                Some(code) => {
                    let detail = if stderr_text.is_empty() {
                        format!("ripgrep failed with exit code {code}")
                    } else if stderr_text.contains("regex parse error") {
                        format!("invalid regular expression: {stderr_text}")
                    } else {
                        format!("ripgrep failed: {stderr_text}")
                    };
                    return Err(SearchError::Failed(detail));
                }
                None => {
                    return Err(SearchError::Failed(
                        "ripgrep terminated by a signal".to_string(),
                    ));
                }
            }
        }

        let (matches, matches_capped) = parse_matches(
            &stdout_final.text,
            request.max_matches,
            stdout_final.truncated || captured.timed_out,
        );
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
    if request.pattern.len() > MAX_PATTERN_BYTES {
        return Err(SearchError::InvalidRequest(format!(
            "`pattern` is longer than the {MAX_PATTERN_BYTES}-byte limit"
        )));
    }
    if request.pattern.contains('\0') {
        return Err(SearchError::InvalidRequest(
            "`pattern` must not contain a NUL byte".to_string(),
        ));
    }
    if request.max_matches == 0 || request.max_matches > MAX_MATCHES_CAP {
        return Err(SearchError::InvalidRequest(format!(
            "`max_matches` must be between 1 and {MAX_MATCHES_CAP}"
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
        if glob.len() > MAX_GLOB_BYTES {
            return Err(SearchError::InvalidRequest(format!(
                "`glob` is longer than the {MAX_GLOB_BYTES}-byte limit"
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
        && snapshot.failed_files > 0
        && snapshot.failed_files == snapshot.files_scanned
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

fn build_snapshot(files: &dyn RepoFiles) -> Result<Snapshot, String> {
    let listing = files
        .list_tree(None)
        .map_err(|err| format!("cannot list the PR head tree: {err}"))?;
    let root = tempfile::tempdir()
        .map_err(|err| format!("cannot create the private search snapshot: {err}"))?;
    let mut files_scanned = 0usize;
    let mut failed_files = 0usize;
    let mut first_failure: Option<String> = None;
    let mut scan_capped: Option<String> = None;
    let mut bytes_scanned = 0u64;

    for entry in &listing.entries {
        if entry.kind != RepoEntryKind::File || entry.size > MAX_FILE_BYTES {
            continue;
        }
        if files_scanned >= MAX_FILES_SCANNED {
            scan_capped = Some("file scan cap".to_string());
            break;
        }
        if bytes_scanned >= MAX_BYTES_SCANNED {
            scan_capped = Some("byte scan cap".to_string());
            break;
        }
        files_scanned += 1;
        let path = match RepoPath::new(&entry.path) {
            Ok(path) => path,
            Err(reason) => {
                failed_files += 1;
                if first_failure.is_none() {
                    first_failure = Some(format!("`{}`: {reason}", entry.path));
                }
                continue;
            }
        };
        let bytes = match files.read_file(&path, MAX_FILE_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                failed_files += 1;
                if first_failure.is_none() {
                    first_failure =
                        Some(format!("`{}`: missing from the PR head tree", entry.path));
                }
                continue;
            }
            Err(RepoReadError::TooLarge { .. }) => continue,
            Err(err) => {
                failed_files += 1;
                if first_failure.is_none() {
                    first_failure = Some(format!("`{}`: {err}", entry.path));
                }
                continue;
            }
        };
        bytes_scanned = bytes_scanned.saturating_add(bytes.len() as u64);
        let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
        if bytes[..sniff_len].contains(&0) {
            continue;
        }
        write_snapshot_file(root.path(), path.as_str(), &bytes)?;
    }

    Ok(Snapshot {
        root,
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

    let (tx, rx) = mpsc::channel::<(&'static str, Vec<u8>)>();
    let stdout_tx = tx.clone();
    let stdout_handle = std::thread::spawn(move || {
        let bytes = read_capped(stdout, stdout_read_cap.saturating_add(1));
        let _ = stdout_tx.send(("stdout", bytes));
    });
    let stderr_handle = std::thread::spawn(move || {
        let bytes = read_capped(stderr, stderr_read_cap.saturating_add(1));
        let _ = tx.send(("stderr", bytes));
    });

    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let mut stdout_truncated = false;
    let mut stderr_truncated = false;
    let mut timed_out = false;
    let mut killed_for_cap = false;
    let mut exit_status: Option<ExitStatus> = None;
    let deadline = Instant::now() + timeout;

    loop {
        while let Ok((which, bytes)) = rx.try_recv() {
            if which == "stdout" {
                stdout_truncated = bytes.len() > stdout_read_cap;
                stdout_bytes = bytes;
                if stdout_truncated {
                    killed_for_cap = true;
                }
            } else {
                stderr_truncated = bytes.len() > stderr_read_cap;
                stderr_bytes = bytes;
                if stderr_truncated {
                    killed_for_cap = true;
                }
            }
        }
        if killed_for_cap {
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
                kill_process_tree(&mut child);
                break;
            }
        }
        if Instant::now() >= deadline {
            timed_out = true;
            kill_process_tree(&mut child);
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    // Collect both reader results after the process (and its process group) has ended.
    let _ = stdout_handle.join();
    let _ = stderr_handle.join();
    while let Ok((which, bytes)) = rx.try_recv() {
        if which == "stdout" {
            stdout_truncated = bytes.len() > stdout_read_cap;
            stdout_bytes = bytes;
        } else {
            stderr_truncated = bytes.len() > stderr_read_cap;
            stderr_bytes = bytes;
        }
    }
    // Each reader returns at most `read_cap + 1` bytes: `read_cap` holds the output cap plus the
    // secret lookahead window, and the extra byte proves more output existed. Keep the full
    // lookahead window for finalization.
    if stdout_bytes.len() > stdout_read_cap {
        stdout_bytes.truncate(stdout_read_cap);
    }
    if stderr_bytes.len() > stderr_read_cap {
        stderr_bytes.truncate(stderr_read_cap);
    }

    Ok(Captured {
        stdout: stdout_bytes,
        stderr: stderr_bytes,
        stdout_truncated,
        stderr_truncated,
        exit_code: exit_status.and_then(|s| s.code()),
        timed_out,
        killed_for_cap,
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
