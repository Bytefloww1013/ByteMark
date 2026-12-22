//! The kernel's git service: it reads files and history at pinned commits and runs no repository
//! code.
//!
//! ADR-0003 invariant 7 and FF-0003-6. The service runs only allowlisted read-only commands
//! (`rev-parse`, `ls-tree`, `cat-file blob`, `merge-base`, `diff` with two commit ids, `log` with
//! an explicit commit id, and `blame` with an explicit commit id after verifying a regular file in
//! that tree), never a command that reads the index or the work tree. Every `diff`, `log`, and
//! `blame` call passes `--no-textconv --no-ext-diff --no-show-signature` (and `log` passes
//! `--no-mailmap`). So no hook, no filter driver, no textconv driver, no external diff, no gpg
//! program, and no `core.fsmonitor` runs, whatever the repository's own config says. The command
//! line also turns the hooks and `core.fsmonitor` off and allows no transport.
//!
//! Git gets an environment built from an allowlist: the absolute `PATH` entries, outside the repository, of the harness
//! process and fixed values. No provider credential, operator grant or stray `GIT_*` variable
//! reaches it. Replace refs are ignored, so a `refs/replace/` entry cannot swap an object.
//!
//! The service starts git by an absolute path that it finds once, in [`Git::open`]: the first
//! executable `git` in an absolute `PATH` directory outside the repository. An empty or relative
//! `PATH` entry, or one inside the repository, is never searched, so a `git` file that a pull
//! request adds never runs. No git command starts in the work tree: [`Git::open`] starts in the
//! file system root and passes `-C`, and every later command starts in the git directory.
//!
//! The kernel resolves the base and head commits once, in [`Repo::resolve`]. Repo config,
//! profiles, prompts and repo plugins read the base commit through [`Repo::read_base_file`]. Head
//! tree and history reads go only through this hardened service: the config loader (under the
//! operator's `repo-config-source: head`) and [`Repo`]'s read-only [`plugin_api::RepoFiles`] and
//! [`plugin_api::RepoHistory`] handles for code-inspection tools and context packs. Those handles
//! never feed config, profiles, prompts or repo plugins.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub use plugin_api::{BoundedGitOutput, RepoPath};
use plugin_api::{
    MAX_DIFF_CONTEXT_LINES, MAX_LOG_COUNT, RepoEntry, RepoEntryKind, RepoFileReadResult, RepoFiles,
    RepoFilesBatchResult, RepoHistory, RepoListing, RepoReadError,
};

use crate::secrets::{REDACTED, Secrets, StreamEnd};

/// The one environment variable that git inherits from the harness process. Nothing else passes.
const INHERITED_ENV: &str = "PATH";

/// The fixed environment of every git command.
const FIXED_ENV: &[(&str, &str)] = &[
    ("LC_ALL", "C"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_ATTR_NOSYSTEM", "1"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_LITERAL_PATHSPECS", "1"),
];

/// Config that the command line sets over the repository's own config.
const FIXED_CONFIG: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.untrackedCache=false",
    "protocol.allow=never",
];

/// The most output the service reads from a `rev-parse` or single-path `ls-tree` command.
const SMALL_OUTPUT: usize = 8 * 1024;

/// The most output the service reads from a recursive `ls-tree` listing before truncating cleanly.
const LIST_OUTPUT_CAP: usize = 8 * 1024 * 1024;

/// The most entries a single recursive tree listing returns.
const MAX_LIST_ENTRIES: usize = 50_000;

/// Safety flags passed to every `diff`, `log`, and `blame` call so repository config or
/// attributes cannot execute textconv, external diff, or gpg programs.
const NO_REPO_CODE_FLAGS: &[&str] = &["--no-textconv", "--no-ext-diff", "--no-show-signature"];

/// What went wrong, for a caller that handles a failure by kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitErrorKind {
    /// The base revision does not name a commit in the repository.
    MissingBaseCommit,
    TimedOut,
    Other,
}

/// A failure of the git service. The message is the service's own, never git's output, so it
/// cannot quote repository text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitError {
    message: String,
    kind: GitErrorKind,
}

impl GitError {
    fn new(message: impl Into<String>) -> Self {
        GitError {
            message: message.into(),
            kind: GitErrorKind::Other,
        }
    }

    fn timed_out(message: impl Into<String>) -> Self {
        GitError {
            message: message.into(),
            kind: GitErrorKind::TimedOut,
        }
    }

    pub fn kind(&self) -> GitErrorKind {
        self.kind
    }
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GitError {}

/// A full commit id that [`Repo::resolve`] produced. Nothing else makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitId(String);

impl CommitId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The first 12 characters, for log lines.
    pub fn short(&self) -> &str {
        &self.0[..12]
    }
}

impl fmt::Display for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a file read found no content to use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The file is larger than the cap. The service checked the size before it read the file.
    TooLarge {
        cap: u64,
    },
    /// The entry exists, but it is not a regular file.
    NotAFile(&'static str),
    Git(GitError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::TooLarge { cap } => write!(f, "the file is larger than the {cap}-byte cap"),
            ReadError::NotAFile(what) => write!(f, "it is {what}, not a regular file"),
            ReadError::Git(e) => e.fmt(f),
        }
    }
}

impl From<GitError> for ReadError {
    fn from(error: GitError) -> Self {
        ReadError::Git(error)
    }
}

/// A repository opened for reading.
#[derive(Clone, Debug)]
pub struct Git {
    git_dir: PathBuf,
    /// The canonical directory passed to [`Git::open`]: the work tree or bare repository root.
    root: PathBuf,
    /// The git program: an absolute path that [`find_git`] chose.
    program: PathBuf,
    /// The `PATH` that git gets: the harness's absolute entries outside the repository.
    path_env: OsString,
}

impl Git {
    /// Opens the repository whose work tree or bare directory is `dir`. Git does not look in
    /// the directories above `dir`, so a directory inside some other repository is refused.
    pub fn open(dir: &Path) -> Result<Git, GitError> {
        let dir = std::fs::canonicalize(dir)
            .map_err(|_| GitError::new("the repository directory cannot be resolved"))?;
        let resolved =
            find_git(std::env::var_os(INHERITED_ENV).as_deref(), &dir).ok_or_else(|| {
                GitError::new(
                    "no executable `git` is in an absolute `PATH` directory outside the repository",
                )
            })?;
        let program = resolved.program;
        let path_env = resolved.path_env;
        // Git starts in the file system root and changes into `dir` itself.
        let root = dir.ancestors().last().unwrap_or(&dir);
        let mut command = base_command(&program, &path_env, root);
        if let Some(parent) = dir.parent() {
            command.env("GIT_CEILING_DIRECTORIES", parent);
        }
        command.arg("-C").arg(&dir);
        command.args(["rev-parse", "--absolute-git-dir"]);
        let out = run(command, SMALL_OUTPUT)
            .map_err(|_| GitError::new("git cannot open the directory as a repository"))?;
        let git_dir = path_from_line(&out)
            .ok_or_else(|| GitError::new("git cannot open the directory as a repository"))?;
        Ok(Git {
            git_dir,
            root: dir,
            program,
            path_env,
        })
    }

    /// The canonical checkout root outside which helper binaries must be resolved.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// A git command on this repository, with the allowlisted environment and fixed config.
    fn command(&self) -> Command {
        let mut command = base_command(&self.program, &self.path_env, &self.git_dir);
        let mut dir = OsString::from("--git-dir=");
        dir.push(&self.git_dir);
        command.arg(dir);
        command
    }

    /// Resolves `rev` to the full id of a commit. A `rev` that names no commit is an error of kind
    /// `not_found`. Only [`Repo::resolve`] calls it.
    fn resolve(
        &self,
        what: &str,
        rev: &str,
        not_found: GitErrorKind,
    ) -> Result<CommitId, GitError> {
        if rev.is_empty() || rev.chars().any(char::is_control) {
            return Err(GitError::new(format!(
                "the {what} revision is empty or holds a control character"
            )));
        }
        let mut command = self.command();
        command
            .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
            .arg(format!("{rev}^{{commit}}"));
        let not_found = || GitError {
            message: format!("the {what} revision does not name a commit"),
            kind: not_found,
        };
        let out = run(command, SMALL_OUTPUT).map_err(|_| not_found())?;
        let id = std::str::from_utf8(&out)
            .map(str::trim_end)
            .map_err(|_| not_found())?;
        let hex = id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
        if !hex || !(id.len() == 40 || id.len() == 64) {
            return Err(not_found());
        }
        Ok(CommitId(id.to_string()))
    }

    /// Reads the regular file at `path` in `commit`. `Ok(None)` when the commit has no entry at
    /// that exact path. The size is checked against `cap` before any content is read.
    fn read_file(
        &self,
        commit: &CommitId,
        path: &RepoPath,
        cap: u64,
    ) -> Result<Option<Vec<u8>>, ReadError> {
        let mut command = self.command();
        command
            .args(["ls-tree", "-l", "-z", "--full-tree"])
            .arg(commit.as_str())
            .arg("--")
            .arg(path.as_str());
        let listing = run(command, SMALL_OUTPUT)
            .map_err(|_| GitError::new("git cannot list the file in the commit"))?;
        let Some(entry) = parse_entry(&listing, path)? else {
            return Ok(None);
        };
        match (entry.mode.as_str(), entry.kind.as_str()) {
            ("100644" | "100755", "blob") => {}
            ("120000", _) => return Err(ReadError::NotAFile("a symbolic link")),
            (_, "tree") => return Err(ReadError::NotAFile("a directory")),
            (_, "commit") => return Err(ReadError::NotAFile("a submodule")),
            _ => return Err(ReadError::NotAFile("an unknown kind of entry")),
        }
        if entry.size > cap {
            return Err(ReadError::TooLarge { cap });
        }
        self.read_blob(&entry.oid, cap).map(Some)
    }

    /// Reads one blob by its git object id, up to `cap` bytes.
    fn read_blob(&self, oid: &str, cap: u64) -> Result<Vec<u8>, ReadError> {
        if !valid_oid(oid) {
            return Err(ReadError::Git(GitError::new(
                "the object id is not a valid git object hash",
            )));
        }
        let mut command = self.command();
        command.args(["cat-file", "blob"]).arg(oid);
        let cap_bytes = usize::try_from(cap).unwrap_or(usize::MAX);
        run(command, cap_bytes).map_err(|e| match e {
            RunError::TooLarge => ReadError::TooLarge { cap },
            RunError::Failed => ReadError::Git(GitError::new("git cannot read the file")),
        })
    }

    /// Resolves `paths` authoritatively in `commit`'s tree, then reads the verified regular-file
    /// blobs with one bounded, timed `git cat-file --batch` process. Each result aligns with the
    /// path at the same index.
    fn read_files_batch(
        &self,
        commit: &CommitId,
        paths: &[RepoPath],
        cap: u64,
        timeout: Duration,
    ) -> Result<Vec<RepoFileReadResult>, GitError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        const LS_TREE_CHUNK: usize = 256;
        let started = Instant::now();
        let mut unique_paths: Vec<&str> = Vec::with_capacity(paths.len());
        let mut seen: HashSet<&str> = HashSet::with_capacity(paths.len());
        for path in paths {
            if seen.insert(path.as_str()) {
                unique_paths.push(path.as_str());
            }
        }
        let mut resolved: BTreeMap<String, Entry> = BTreeMap::new();
        for chunk in unique_paths.chunks(LS_TREE_CHUNK) {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(GitError::timed_out(
                    "git timed out listing the files in the commit",
                ));
            }
            let mut command = self.command();
            command
                .args([
                    "--literal-pathspecs",
                    "ls-tree",
                    "-l",
                    "-t",
                    "-z",
                    "--full-tree",
                ])
                .arg(commit.as_str())
                .arg("--");
            for path in chunk {
                command.arg(path);
            }
            let (listing, truncated) = run_bounded_timed(command, LIST_OUTPUT_CAP, remaining)
                .map_err(|err| match err {
                    TimedRunError::TimedOut => {
                        GitError::timed_out("git timed out listing the files in the commit")
                    }
                    TimedRunError::Failed => {
                        GitError::new("git cannot list the files in the commit")
                    }
                })?;
            if truncated {
                return Err(GitError::new("git tree listing exceeded size limit"));
            }
            for (name, entry) in parse_exact_entries(&listing)? {
                resolved.insert(name, entry);
            }
        }

        let mut slots: Vec<Option<RepoFileReadResult>> = (0..paths.len()).map(|_| None).collect();
        let mut requests: Vec<(usize, String)> = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            let Some(entry) = resolved.get(path.as_str()) else {
                slots[index] = Some(Ok(None));
                continue;
            };
            match (entry.mode.as_str(), entry.kind.as_str()) {
                ("100644" | "100755", "blob") => {}
                ("120000", _) => {
                    slots[index] =
                        Some(Err(RepoReadError::NotAFile("a symbolic link".to_string())));
                    continue;
                }
                (_, "tree") => {
                    slots[index] = Some(Err(RepoReadError::NotAFile("a directory".to_string())));
                    continue;
                }
                (_, "commit") => {
                    slots[index] = Some(Err(RepoReadError::NotAFile("a submodule".to_string())));
                    continue;
                }
                _ => {
                    slots[index] = Some(Err(RepoReadError::NotAFile(
                        "an unknown kind of entry".to_string(),
                    )));
                    continue;
                }
            }
            if !valid_oid(&entry.oid) {
                slots[index] = Some(Err(RepoReadError::Git(
                    "the object id is not a valid git object hash".to_string(),
                )));
                continue;
            }
            if entry.size > cap {
                slots[index] = Some(Err(RepoReadError::TooLarge { cap }));
                continue;
            }
            requests.push((index, entry.oid.clone()));
        }
        if requests.is_empty() {
            return Ok(slots
                .into_iter()
                .map(|slot| slot.expect("every entry has a result"))
                .collect());
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(GitError::timed_out(
                "git timed out reading the files in the commit",
            ));
        }
        let mut command = self.command();
        command.args(["cat-file", "--batch"]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut child = command
            .spawn()
            .map_err(|_| GitError::new("git cannot read the files in the commit"))?;
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(GitError::new("git cannot read the files in the commit"));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(GitError::new("git cannot read the files in the commit"));
        };
        let oids: Vec<String> = requests.iter().map(|(_, oid)| oid.clone()).collect();
        let writer = thread::spawn(move || {
            for oid in &oids {
                if stdin.write_all(oid.as_bytes()).is_err() || stdin.write_all(b"\n").is_err() {
                    break;
                }
            }
            let _ = stdin.flush();
        });
        let reader_requests = requests.clone();
        let reader = thread::spawn(move || read_batch_objects(stdout, &reader_requests, cap));
        let deadline = Instant::now() + remaining;
        let mut timed_out = false;
        let mut wait_failed = false;
        let mut status_success = false;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    status_success = status.success();
                    break;
                }
                Ok(None) => {}
                Err(_) => {
                    wait_failed = true;
                    kill_child_tree(&mut child);
                    break;
                }
            }
            if Instant::now() >= deadline {
                timed_out = true;
                kill_child_tree(&mut child);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = writer.join();
        let parsed = reader.join();
        if timed_out {
            return Err(GitError::timed_out(
                "git timed out reading the files in the commit",
            ));
        }
        if wait_failed || !status_success {
            return Err(GitError::new("git cannot read the files in the commit"));
        }
        let parsed = match parsed {
            Ok(Ok(results)) => results,
            _ => return Err(GitError::new("git cannot read the files in the commit")),
        };
        if parsed.len() != requests.len() {
            return Err(GitError::new("git cannot read the files in the commit"));
        }
        for ((index, _), result) in requests.iter().zip(parsed) {
            slots[*index] = Some(result);
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("every entry has a result"))
            .collect())
    }

    fn list_tree_command(&self, commit: &CommitId, prefix: Option<&RepoPath>) -> Command {
        let mut command = self.command();
        command
            .args(["ls-tree", "-l", "-r", "-z", "--full-tree"])
            .arg(commit.as_str());
        if let Some(prefix) = prefix {
            command.arg("--").arg(prefix.as_str());
        }
        command
    }

    /// Lists entries in `commit`'s tree, optionally narrowed to `prefix`. Stops cleanly at the
    /// listing byte and entry caps instead of failing on a large repository.
    fn list_tree(
        &self,
        commit: &CommitId,
        prefix: Option<&RepoPath>,
    ) -> Result<RepoListing, GitError> {
        let (listing, truncated) =
            run_bounded(self.list_tree_command(commit, prefix), LIST_OUTPUT_CAP)
                .map_err(|_| GitError::new("git cannot list the tree in the commit"))?;
        parse_listing(&listing, truncated, prefix)
    }

    /// Like [`Git::list_tree`], bounded by `timeout`.
    fn list_tree_with_timeout(
        &self,
        commit: &CommitId,
        prefix: Option<&RepoPath>,
        timeout: Duration,
    ) -> Result<RepoListing, GitError> {
        let (listing, truncated) = run_bounded_timed(
            self.list_tree_command(commit, prefix),
            LIST_OUTPUT_CAP,
            timeout,
        )
        .map_err(|err| match err {
            TimedRunError::TimedOut => {
                GitError::timed_out("git timed out listing the tree in the commit")
            }
            TimedRunError::Failed => GitError::new("git cannot list the tree in the commit"),
        })?;
        parse_listing(&listing, truncated, prefix)
    }

    /// Computes the merge base of two resolved commits. Returns an error if the commits share no
    /// common ancestor or cannot be resolved (for example in an unrelated or shallow history).
    pub fn merge_base(&self, base: &CommitId, head: &CommitId) -> Result<CommitId, GitError> {
        let mut command = self.command();
        command
            .arg("merge-base")
            .arg(base.as_str())
            .arg(head.as_str());
        let fail = || {
            GitError::new(
                "git cannot find a merge base for the base and head commits (the histories may be unrelated or shallow)",
            )
        };
        let out = run(command, SMALL_OUTPUT).map_err(|_| fail())?;
        let id = std::str::from_utf8(&out)
            .map(str::trim_end)
            .map_err(|_| fail())?;
        let hex = id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
        if !hex || !(id.len() == 40 || id.len() == 64) {
            return Err(fail());
        }
        Ok(CommitId(id.to_string()))
    }

    /// Returns `git diff --numstat` between `merge_base(base, head)` and `head`, capped at `cap`
    /// bytes.
    pub fn diff_numstat(
        &self,
        base: &CommitId,
        head: &CommitId,
        cap: u64,
    ) -> Result<BoundedGitOutput, GitError> {
        self.diff_numstat_redacted(base, head, cap, &Secrets::default())
    }

    fn diff_numstat_redacted(
        &self,
        base: &CommitId,
        head: &CommitId,
        cap: u64,
        secrets: &Secrets,
    ) -> Result<BoundedGitOutput, GitError> {
        let merge_base = self.merge_base(base, head)?;
        let mut command = self.command();
        command
            .args(["diff", "--numstat", "--no-color"])
            .args(NO_REPO_CODE_FLAGS)
            .arg(merge_base.as_str())
            .arg(head.as_str());
        let cap_bytes = usize::try_from(cap).unwrap_or(usize::MAX);
        run_capped_redacted(command, cap_bytes, secrets)
            .map_err(|_| GitError::new("git cannot compute diff statistics for the commit range"))
    }

    /// Returns `git diff --name-only -z` between `merge_base(base, head)` and `head`, capped at
    /// `cap` bytes.
    pub fn diff_name_only_z(
        &self,
        base: &CommitId,
        head: &CommitId,
        cap: u64,
    ) -> Result<BoundedGitOutput, GitError> {
        self.diff_name_only_z_redacted(base, head, cap, &Secrets::default())
    }

    fn diff_name_only_z_redacted(
        &self,
        base: &CommitId,
        head: &CommitId,
        cap: u64,
        secrets: &Secrets,
    ) -> Result<BoundedGitOutput, GitError> {
        let merge_base = self.merge_base(base, head)?;
        let mut command = self.command();
        command
            .args(["diff", "--name-only", "-z", "--no-color"])
            .args(NO_REPO_CODE_FLAGS)
            .arg(merge_base.as_str())
            .arg(head.as_str());
        let cap_bytes = usize::try_from(cap).unwrap_or(usize::MAX);
        run_capped_redacted(command, cap_bytes, secrets)
            .map_err(|_| GitError::new("git cannot list changed files for the commit range"))
    }

    /// Returns a unified diff between `merge_base(base, head)` and `head`, optionally narrowed to
    /// `path`, with `context_lines` clamped to `0..=MAX_DIFF_CONTEXT_LINES`, capped at `cap`
    /// bytes.
    pub fn diff(
        &self,
        base: &CommitId,
        head: &CommitId,
        path: Option<&RepoPath>,
        context_lines: u32,
        cap: u64,
    ) -> Result<BoundedGitOutput, GitError> {
        self.diff_redacted(base, head, path, context_lines, cap, &Secrets::default())
    }

    fn diff_redacted(
        &self,
        base: &CommitId,
        head: &CommitId,
        path: Option<&RepoPath>,
        context_lines: u32,
        cap: u64,
        secrets: &Secrets,
    ) -> Result<BoundedGitOutput, GitError> {
        let merge_base = self.merge_base(base, head)?;
        let context = context_lines.min(MAX_DIFF_CONTEXT_LINES);
        let mut command = self.command();
        command
            .args(["diff", "-p", &format!("-U{context}"), "--no-color"])
            .args(NO_REPO_CODE_FLAGS)
            .arg(merge_base.as_str())
            .arg(head.as_str());
        if let Some(path) = path {
            command.arg("--").arg(path.as_str());
        }
        let cap_bytes = usize::try_from(cap).unwrap_or(usize::MAX);
        run_capped_redacted(command, cap_bytes, secrets)
            .map_err(|_| GitError::new("git cannot compute the diff for the commit range"))
    }

    /// Returns bounded commit history starting at explicit `commit`, optionally narrowed to
    /// `path`, with `max_count` clamped to `1..=MAX_LOG_COUNT`, capped at `cap` bytes.
    pub fn log(
        &self,
        commit: &CommitId,
        path: Option<&RepoPath>,
        max_count: u32,
        cap: u64,
    ) -> Result<BoundedGitOutput, GitError> {
        self.log_redacted(commit, path, max_count, cap, &Secrets::default())
    }

    fn log_redacted(
        &self,
        commit: &CommitId,
        path: Option<&RepoPath>,
        max_count: u32,
        cap: u64,
        secrets: &Secrets,
    ) -> Result<BoundedGitOutput, GitError> {
        let count = max_count.clamp(1, MAX_LOG_COUNT);
        let mut command = self.command();
        command
            .args(["log", "--no-color"])
            .args(NO_REPO_CODE_FLAGS)
            .args([
                "--no-mailmap",
                "-n",
                &count.to_string(),
                "--format=%H %aI %an | %s",
            ])
            .arg(commit.as_str());
        if let Some(path) = path {
            command.arg("--").arg(path.as_str());
        }
        let cap_bytes = usize::try_from(cap).unwrap_or(usize::MAX);
        run_capped_redacted(command, cap_bytes, secrets)
            .map_err(|_| GitError::new("git cannot read the commit log for the commit"))
    }

    /// Verifies that `path` exists and is a regular file in `commit`'s tree, rejecting missing
    /// paths, symlinks, directories, and submodules before running `blame`. Returns the verified
    /// blob object id.
    fn verify_regular_file(&self, commit: &CommitId, path: &RepoPath) -> Result<String, ReadError> {
        let mut command = self.command();
        command
            .args(["ls-tree", "-l", "-z", "--full-tree"])
            .arg(commit.as_str())
            .arg("--")
            .arg(path.as_str());
        let listing = run(command, SMALL_OUTPUT)
            .map_err(|_| GitError::new("git cannot list the file in the commit"))?;
        let Some(entry) = parse_entry(&listing, path)? else {
            return Err(ReadError::Git(GitError::new(
                "file was not found in the commit",
            )));
        };
        match (entry.mode.as_str(), entry.kind.as_str()) {
            ("100644" | "100755", "blob") => Ok(entry.oid),
            ("120000", _) => Err(ReadError::NotAFile("a symbolic link")),
            (_, "tree") => Err(ReadError::NotAFile("a directory")),
            (_, "commit") => Err(ReadError::NotAFile("a submodule")),
            _ => Err(ReadError::NotAFile("an unknown kind of entry")),
        }
    }

    /// Returns bounded porcelain blame for a regular file at `path` in `commit`, optionally
    /// narrowed to an inclusive 1-based `(start_line, end_line)` range, capped at `cap` bytes.
    pub fn blame(
        &self,
        commit: &CommitId,
        path: &RepoPath,
        line_range: Option<(u32, u32)>,
        cap: u64,
    ) -> Result<BoundedGitOutput, GitError> {
        let blob_oid = self
            .verify_regular_file(commit, path)
            .map_err(|e| match e {
                ReadError::NotAFile(what) => {
                    GitError::new(format!("cannot blame: it is {what}, not a regular file"))
                }
                ReadError::TooLarge { cap } => {
                    GitError::new(format!("the file is larger than the {cap}-byte cap"))
                }
                ReadError::Git(err) => err,
            })?;
        self.blame_verified(
            commit,
            path,
            &blob_oid,
            line_range,
            cap,
            &Secrets::default(),
        )
    }

    fn blame_verified(
        &self,
        commit: &CommitId,
        path: &RepoPath,
        blob_oid: &str,
        line_range: Option<(u32, u32)>,
        cap: u64,
        secrets: &Secrets,
    ) -> Result<BoundedGitOutput, GitError> {
        let mut command = self.command();
        command
            .args(["blame", "--porcelain"])
            .args(NO_REPO_CODE_FLAGS);
        if let Some((start, end)) = line_range {
            if start == 0 || end < start {
                return Err(GitError::new(
                    "invalid blame line range: start_line must be at least 1 and end_line must be at least start_line",
                ));
            }
            command.args(["-L", &format!("{start},{end}")]);
        }
        command.arg(commit.as_str()).arg("--").arg(path.as_str());
        let cap_bytes = usize::try_from(cap).unwrap_or(usize::MAX);
        if !secrets.has_multiline_secrets() {
            return run_capped_redacted(command, cap_bytes, secrets).map_err(|_| {
                GitError::new("git cannot blame the file at the commit and line range")
            });
        }

        let read_cap = secrets.capture_read_cap(cap_bytes);
        let (bytes, more_beyond_read_cap) = run_bounded(command, read_cap)
            .map_err(|_| GitError::new("git cannot blame the file at the commit and line range"))?;
        let stream_end = if more_beyond_read_cap {
            StreamEnd::Truncated
        } else {
            StreamEnd::Complete
        };
        let finalized = secrets.finalize_bounded_bytes_with_extra_spans(
            &bytes,
            cap_bytes,
            stream_end,
            |decoded, effective_decoded_limit| {
                self.porcelain_multiline_spans(
                    decoded,
                    effective_decoded_limit,
                    blob_oid,
                    cap_bytes,
                    secrets,
                )
            },
        );
        Ok(BoundedGitOutput::new(finalized.text, finalized.truncated))
    }

    fn porcelain_multiline_spans(
        &self,
        decoded: &str,
        effective_decoded_limit: usize,
        blob_oid: &str,
        cap_bytes: usize,
        secrets: &Secrets,
    ) -> Vec<(usize, usize)> {
        let porcelain_lines = parse_porcelain_source_lines(decoded);
        let visible_lines: Vec<&PorcelainLine> = porcelain_lines
            .iter()
            .filter(|line| line.start < effective_decoded_limit)
            .collect();
        if visible_lines.is_empty() {
            return Vec::new();
        }

        // Porcelain inserts commit headers between source lines, drops the distinction of whether
        // the blob ends with a terminal newline, and may omit adjacent lines when range-sliced
        // (`-L`) or cap-truncated. Stream the bounded `[min_line - pad ..= max_line + pad]` window
        // from the verified blob with exact line endings (giving padding lines their own per-line
        // budget so a huge surrounding line never starves visible lines) and fail closed on any
        // visible line whose surrounding context is unavailable or incomplete.
        let min_line = visible_lines
            .iter()
            .map(|l| l.final_line)
            .min()
            .unwrap_or(1);
        let max_line = visible_lines
            .iter()
            .map(|l| l.final_line)
            .max()
            .unwrap_or(min_line);
        let pad =
            u32::try_from(secrets.max_multiline_lines().saturating_sub(1)).unwrap_or(u32::MAX);
        let secret_lookahead = secrets.capture_read_cap(0);
        let spec = BlobWindowSpec {
            window_start: min_line.saturating_sub(pad).max(1),
            visible_start: min_line,
            visible_end: max_line,
            window_end: max_line.saturating_add(pad),
            max_visible_bytes: cap_bytes
                .max(64 * 1024)
                .saturating_add(secret_lookahead)
                .min(4 * 1024 * 1024),
            pad_line_budget: secret_lookahead.clamp(4 * 1024, 256 * 1024),
            secret_lookahead,
        };

        let Ok(window) = self.read_blob_line_window(blob_oid, &spec) else {
            return visible_lines
                .iter()
                .filter(|pl| pl.start < pl.end)
                .map(|pl| (pl.start, pl.end))
                .collect();
        };

        let mut source_spans = secrets.matches(&window.text);
        if window.truncated
            && let Some(orig_start) =
                secrets.trailing_unresolved_prefix_start(&window.text, window.text.len())
        {
            source_spans.push((orig_start, window.text.len()));
        }
        let mut mapped =
            map_source_spans_to_porcelain(decoded, &visible_lines, &window.ranges, &source_spans);
        for pl in &visible_lines {
            if pl.start < pl.end && !line_has_complete_context(&window, pl.final_line, pad) {
                mapped.push((pl.start, pl.end));
            }
        }
        mapped
    }

    /// Streams lines `spec.window_start..=spec.window_end` (1-based inclusive) of `blob_oid`
    /// through `git cat-file blob`, skipping earlier lines without buffering them, preserving exact
    /// `\n` line terminators (including whether the blob ends with a trailing newline), keeping
    /// only a bounded tail/head for padding lines outside `visible_start..=visible_end`, and
    /// tracking exact per-line completeness so callers fail closed whenever context is
    /// insufficient.
    fn read_blob_line_window(
        &self,
        blob_oid: &str,
        spec: &BlobWindowSpec,
    ) -> Result<BlobLineWindow, ()> {
        let mut command = self.command();
        command
            .args(["cat-file", "blob"])
            .arg(blob_oid)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().map_err(|_| ())?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(());
        };
        let mut reader = BufReader::new(stdout);
        let mut current_line = 1u32;
        let mut window_text = String::new();
        let mut ranges: Vec<(u32, usize, usize)> = Vec::new();
        let mut incomplete_lines: HashSet<u32> = HashSet::new();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut line_trimmed = false;
        let mut line_saw_backslash = false;
        let mut visible_bytes_used = 0usize;
        let mut stopped_early = false;
        let mut truncated = false;

        let flush_line = |line_no: u32,
                          had_newline: bool,
                          buf: &mut Vec<u8>,
                          trimmed: &mut bool,
                          saw_backslash: &mut bool,
                          window_text: &mut String,
                          ranges: &mut Vec<(u32, usize, usize)>,
                          incomplete_lines: &mut HashSet<u32>| {
            if *trimmed {
                if line_no < spec.visible_start {
                    trim_leading_utf8_continuations(buf);
                } else if line_no > spec.visible_end {
                    trim_trailing_incomplete_utf8(buf);
                }
                if (line_no >= spec.visible_start && line_no <= spec.visible_end)
                    || *saw_backslash
                    || spec.secret_lookahead > spec.pad_line_budget
                {
                    incomplete_lines.insert(line_no);
                }
            }
            let start = window_text.len();
            window_text.push_str(&String::from_utf8_lossy(buf));
            let end = window_text.len();
            if had_newline {
                window_text.push('\n');
            }
            ranges.push((line_no, start, end));
            buf.clear();
            *trimmed = false;
            *saw_backslash = false;
        };

        loop {
            let chunk = match reader.fill_buf() {
                Ok([]) => break,
                Ok(chunk) => chunk,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(());
                }
            };
            let mut consumed = 0usize;
            while consumed < chunk.len() {
                if current_line > spec.window_end {
                    stopped_early = true;
                    break;
                }
                let rest = &chunk[consumed..];
                let nl = rest.iter().position(|&b| b == b'\n');
                let seg = match nl {
                    Some(idx) => &rest[..idx],
                    None => rest,
                };
                if current_line >= spec.window_start {
                    if current_line < spec.visible_start {
                        if !line_saw_backslash && seg.contains(&b'\\') {
                            line_saw_backslash = true;
                        }
                        push_tail_bounded(
                            &mut line_buf,
                            seg,
                            spec.pad_line_budget,
                            &mut line_trimmed,
                        );
                        if nl.is_some() {
                            flush_line(
                                current_line,
                                true,
                                &mut line_buf,
                                &mut line_trimmed,
                                &mut line_saw_backslash,
                                &mut window_text,
                                &mut ranges,
                                &mut incomplete_lines,
                            );
                        }
                    } else if current_line <= spec.visible_end {
                        let used = visible_bytes_used.saturating_add(line_buf.len());
                        let remaining = spec.max_visible_bytes.saturating_sub(used);
                        if seg.len() > remaining {
                            line_buf.extend_from_slice(&seg[..remaining]);
                            line_trimmed = true;
                            flush_line(
                                current_line,
                                false,
                                &mut line_buf,
                                &mut line_trimmed,
                                &mut line_saw_backslash,
                                &mut window_text,
                                &mut ranges,
                                &mut incomplete_lines,
                            );
                            truncated = true;
                            stopped_early = true;
                            break;
                        }
                        line_buf.extend_from_slice(seg);
                        if nl.is_some() {
                            visible_bytes_used = visible_bytes_used.saturating_add(line_buf.len());
                            flush_line(
                                current_line,
                                true,
                                &mut line_buf,
                                &mut line_trimmed,
                                &mut line_saw_backslash,
                                &mut window_text,
                                &mut ranges,
                                &mut incomplete_lines,
                            );
                        }
                    } else {
                        if !line_saw_backslash && seg.contains(&b'\\') {
                            line_saw_backslash = true;
                        }
                        let remaining = spec.pad_line_budget.saturating_sub(line_buf.len());
                        if seg.len() > remaining {
                            line_buf.extend_from_slice(&seg[..remaining]);
                            line_trimmed = true;
                        } else {
                            line_buf.extend_from_slice(seg);
                        }
                        if nl.is_some() {
                            flush_line(
                                current_line,
                                true,
                                &mut line_buf,
                                &mut line_trimmed,
                                &mut line_saw_backslash,
                                &mut window_text,
                                &mut ranges,
                                &mut incomplete_lines,
                            );
                        }
                    }
                }
                match nl {
                    Some(idx) => {
                        consumed += idx + 1;
                        current_line = current_line.saturating_add(1);
                    }
                    None => {
                        consumed = chunk.len();
                    }
                }
            }
            reader.consume(consumed);
            if stopped_early {
                break;
            }
        }

        if !stopped_early
            && (!line_buf.is_empty() || line_trimmed)
            && current_line >= spec.window_start
            && current_line <= spec.window_end
        {
            flush_line(
                current_line,
                false,
                &mut line_buf,
                &mut line_trimmed,
                &mut line_saw_backslash,
                &mut window_text,
                &mut ranges,
                &mut incomplete_lines,
            );
        }

        let last_seen_line = ranges.last().map_or(0, |&(n, _, _)| n);
        if stopped_early {
            let _ = child.kill();
            let _ = child.wait();
            Ok(BlobLineWindow {
                text: window_text,
                ranges,
                incomplete_lines,
                last_seen_line,
                reached_eof: false,
                truncated,
            })
        } else {
            let status = child.wait().map_err(|_| ())?;
            if status.success() {
                Ok(BlobLineWindow {
                    text: window_text,
                    ranges,
                    incomplete_lines,
                    last_seen_line,
                    reached_eof: true,
                    truncated: false,
                })
            } else {
                Err(())
            }
        }
    }
}

/// The repository under review, bound to the base and head commits that the kernel resolved
/// once. The config loader, the git service and, later, the diff tool all take this one value.
#[derive(Clone, Debug)]
pub struct Repo {
    git: Git,
    base: CommitId,
    head: CommitId,
}

impl Repo {
    /// Resolves the base and head revisions to commit ids, once for the whole run.
    pub fn resolve(git: Git, base: &str, head: &str) -> Result<Repo, GitError> {
        let base = git.resolve("base", base, GitErrorKind::MissingBaseCommit)?;
        let head = git.resolve("head", head, GitErrorKind::Other)?;
        Ok(Repo { git, base, head })
    }

    /// The base commit. Repo config, profiles, prompts and repo plugins load from it.
    pub fn base(&self) -> &CommitId {
        &self.base
    }

    /// The PR head commit.
    pub fn head(&self) -> &CommitId {
        &self.head
    }

    /// The canonical repository root outside which helper binaries must be resolved.
    pub(crate) fn checkout_root(&self) -> &Path {
        self.git.root()
    }

    /// Reads a repo file at the base commit. Profiles, prompts and repo plugins load through
    /// this method, so they always come from the base commit.
    pub fn read_base_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, ReadError> {
        self.git.read_file(&self.base, path, cap)
    }

    /// Lists entries in the pinned base commit's tree, optionally narrowed to `prefix`.
    pub fn list_base_tree(&self, prefix: Option<&RepoPath>) -> Result<RepoListing, GitError> {
        self.git.list_tree(&self.base, prefix)
    }

    /// Reads a file at the PR head. Only the config loader (for `repo-config-source: head`) and
    /// [`HeadTreeHandle`]'s [`RepoFiles`] implementation for code-inspection file tools call it.
    pub(crate) fn read_head_file(
        &self,
        path: &RepoPath,
        cap: u64,
    ) -> Result<Option<Vec<u8>>, ReadError> {
        self.git.read_file(&self.head, path, cap)
    }

    /// Returns a private read-only handle restricted to regular files in the pinned PR head tree.
    pub fn head_files(&self) -> Arc<dyn RepoFiles> {
        self.head_files_with_secrets(Secrets::default())
    }

    /// Returns a private read-only handle restricted to regular files in the pinned PR head tree,
    /// redacting any held secrets from file contents before returning them to callers.
    pub fn head_files_with_secrets(&self, secrets: Secrets) -> Arc<dyn RepoFiles> {
        Arc::new(HeadTreeHandle {
            repo: self.clone(),
            secrets,
        })
    }

    /// Returns a private read-only git history handle bound to the pinned base and head commits.
    pub fn history(&self) -> Arc<dyn RepoHistory> {
        self.history_with_secrets(Secrets::default())
    }

    /// Returns a private read-only git history handle bound to the pinned base and head commits,
    /// redacting held secrets (including secrets straddling the byte cap) before cutting output.
    pub fn history_with_secrets(&self, secrets: Secrets) -> Arc<dyn RepoHistory> {
        Arc::new(HeadHistoryHandle {
            repo: self.clone(),
            secrets,
        })
    }
}

fn map_read_error(error: ReadError) -> RepoReadError {
    match error {
        ReadError::TooLarge { cap } => RepoReadError::TooLarge { cap },
        ReadError::NotAFile(what) => RepoReadError::NotAFile(what.to_string()),
        ReadError::Git(err) => map_git_error(err),
    }
}

fn map_git_error(err: GitError) -> RepoReadError {
    if err.kind == GitErrorKind::TimedOut {
        RepoReadError::TimedOut
    } else {
        RepoReadError::Git(err.to_string())
    }
}

/// Private head-tree-only handle issued by the kernel to code-inspection tools.
struct HeadTreeHandle {
    repo: Repo,
    secrets: Secrets,
}

impl HeadTreeHandle {
    fn redact_file_bytes(&self, bytes: Vec<u8>, cap: u64) -> Result<Vec<u8>, RepoReadError> {
        if self.secrets.is_empty() {
            return Ok(bytes);
        }
        let redacted = match self.secrets.redact_bytes(&bytes) {
            std::borrow::Cow::Borrowed(_) => bytes,
            std::borrow::Cow::Owned(redacted) => redacted,
        };
        if redacted.len() as u64 > cap {
            return Err(RepoReadError::TooLarge { cap });
        }
        Ok(redacted)
    }
}

impl RepoFiles for HeadTreeHandle {
    fn base_sha(&self) -> &str {
        self.repo.base.as_str()
    }

    fn head_sha(&self) -> &str {
        self.repo.head.as_str()
    }

    fn list_tree(&self, prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
        self.repo
            .git
            .list_tree(&self.repo.head, prefix)
            .map_err(|e| RepoReadError::Git(e.to_string()))
    }

    fn list_tree_with_timeout(
        &self,
        prefix: Option<&RepoPath>,
        timeout: Duration,
    ) -> Result<RepoListing, RepoReadError> {
        self.repo
            .git
            .list_tree_with_timeout(&self.repo.head, prefix, timeout)
            .map_err(map_git_error)
    }

    fn read_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
        let Some(bytes) = self
            .repo
            .read_head_file(path, cap)
            .map_err(map_read_error)?
        else {
            return Ok(None);
        };
        self.redact_file_bytes(bytes, cap).map(Some)
    }

    fn read_files_batch(
        &self,
        paths: &[RepoPath],
        cap: u64,
        timeout: Duration,
    ) -> RepoFilesBatchResult {
        let results = self
            .repo
            .git
            .read_files_batch(&self.repo.head, paths, cap, timeout)
            .map_err(map_git_error)?;
        Ok(results
            .into_iter()
            .map(|result| match result {
                Ok(Some(bytes)) => self.redact_file_bytes(bytes, cap).map(Some),
                other => other,
            })
            .collect())
    }

    fn read_json_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
        let Some(bytes) = self
            .repo
            .read_head_file(path, cap)
            .map_err(map_read_error)?
        else {
            return Ok(None);
        };
        if self.secrets.is_empty() {
            return Ok(Some(bytes));
        }
        let Some((mut out, changed)) = self
            .secrets
            .redact_json_bytes(&bytes)
            .map_err(RepoReadError::Git)?
        else {
            return self.redact_file_bytes(bytes, cap).map(Some);
        };
        let raw_has_secret = self.secrets.found_in(&bytes)
            || std::str::from_utf8(&bytes).is_ok_and(|s| self.secrets.contains_secret(s));
        if !changed && !raw_has_secret {
            return Ok(Some(bytes));
        }
        if !changed {
            // Raw JSON syntax formed a held secret even though no individual token matched; fall
            // back to re-serializing or failing closed below.
            out = bytes;
        }
        let out_has_secret = self.secrets.found_in(&out)
            || std::str::from_utf8(&out).is_ok_and(|s| self.secrets.contains_secret(s));
        if out_has_secret {
            // Fail closed if JSON syntax around redacted values still forms a held secret.
            let marker = format!("\"{REDACTED}\"");
            if !self.secrets.contains_secret(&marker) {
                out = marker.into_bytes();
            } else if !self.secrets.contains_secret("null") {
                out = b"null".to_vec();
            } else {
                out.clear();
            }
        }
        if out.len() as u64 > cap {
            return Err(RepoReadError::TooLarge { cap });
        }
        Ok(Some(out))
    }
}

/// Private git history handle issued by the kernel to history tools and context packs.
struct HeadHistoryHandle {
    repo: Repo,
    secrets: Secrets,
}

impl RepoHistory for HeadHistoryHandle {
    fn base_sha(&self) -> &str {
        self.repo.base.as_str()
    }

    fn head_sha(&self) -> &str {
        self.repo.head.as_str()
    }

    fn merge_base(&self) -> Result<String, RepoReadError> {
        self.repo
            .git
            .merge_base(&self.repo.base, &self.repo.head)
            .map(|id| id.as_str().to_string())
            .map_err(|e| RepoReadError::Git(e.to_string()))
    }

    fn diff_numstat(&self, cap: u64) -> Result<BoundedGitOutput, RepoReadError> {
        self.repo
            .git
            .diff_numstat_redacted(&self.repo.base, &self.repo.head, cap, &self.secrets)
            .map_err(|e| RepoReadError::Git(e.to_string()))
    }

    fn diff_name_only_z(&self, cap: u64) -> Result<Option<BoundedGitOutput>, RepoReadError> {
        self.repo
            .git
            .diff_name_only_z_redacted(&self.repo.base, &self.repo.head, cap, &self.secrets)
            .map(Some)
            .map_err(|e| RepoReadError::Git(e.to_string()))
    }

    fn diff(
        &self,
        path: Option<&RepoPath>,
        context_lines: u32,
        cap: u64,
    ) -> Result<BoundedGitOutput, RepoReadError> {
        self.repo
            .git
            .diff_redacted(
                &self.repo.base,
                &self.repo.head,
                path,
                context_lines,
                cap,
                &self.secrets,
            )
            .map_err(|e| RepoReadError::Git(e.to_string()))
    }

    fn log(
        &self,
        path: Option<&RepoPath>,
        max_count: u32,
        cap: u64,
    ) -> Result<BoundedGitOutput, RepoReadError> {
        self.repo
            .git
            .log_redacted(&self.repo.head, path, max_count, cap, &self.secrets)
            .map_err(|e| RepoReadError::Git(e.to_string()))
    }

    fn blame(
        &self,
        path: &RepoPath,
        line_range: Option<(u32, u32)>,
        cap: u64,
    ) -> Result<BoundedGitOutput, RepoReadError> {
        let blob_oid = self
            .repo
            .git
            .verify_regular_file(&self.repo.head, path)
            .map_err(map_read_error)?;
        self.repo
            .git
            .blame_verified(
                &self.repo.head,
                path,
                &blob_oid,
                line_range,
                cap,
                &self.secrets,
            )
            .map_err(|e| RepoReadError::Git(e.to_string()))
    }
}

/// The most symbolic links [`resolve_outside`] follows for one path, matching Linux's `ELOOP`
/// limit.
const MAX_SYMLINKS: usize = 40;

enum PathStep {
    Prefix(OsString),
    RootDir,
    CurDir,
    ParentDir,
    Normal(OsString),
}

fn push_components(pending: &mut Vec<PathStep>, path: &Path) {
    let steps: Vec<PathStep> = path
        .components()
        .map(|component| match component {
            Component::Prefix(prefix) => PathStep::Prefix(prefix.as_os_str().to_os_string()),
            Component::RootDir => PathStep::RootDir,
            Component::CurDir => PathStep::CurDir,
            Component::ParentDir => PathStep::ParentDir,
            Component::Normal(name) => PathStep::Normal(name.to_os_string()),
        })
        .collect();
    pending.extend(steps.into_iter().rev());
}

/// Resolves `path` one component at a time against the canonical `repo` root. Returns `None` if
/// `path` is not absolute, fails to resolve, loops past [`MAX_SYMLINKS`], or enters `repo` at
/// any component or intermediate symlink target.
fn resolve_outside(path: &Path, repo: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut pending = Vec::new();
    push_components(&mut pending, path);
    let mut resolved = PathBuf::new();
    let mut symlinks = 0usize;

    while let Some(step) = pending.pop() {
        match step {
            PathStep::Prefix(prefix) => {
                resolved.push(prefix);
            }
            PathStep::RootDir => {
                resolved.push(Component::RootDir.as_os_str());
            }
            PathStep::CurDir => {
                if !std::fs::symlink_metadata(&resolved).ok()?.is_dir() {
                    return None;
                }
            }
            PathStep::ParentDir => {
                if !std::fs::symlink_metadata(&resolved).ok()?.is_dir() {
                    return None;
                }
                resolved.pop();
            }
            PathStep::Normal(name) => {
                resolved.push(name);
                if resolved.starts_with(repo) {
                    return None;
                }
                let meta = std::fs::symlink_metadata(&resolved).ok()?;
                if meta.file_type().is_symlink() {
                    symlinks += 1;
                    if symlinks > MAX_SYMLINKS {
                        return None;
                    }
                    let target = std::fs::read_link(&resolved).ok()?;
                    if target.as_os_str().is_empty() {
                        return None;
                    }
                    if target.is_absolute() {
                        resolved.clear();
                    } else if target.has_root() {
                        let prefix = resolved.components().next().and_then(|c| match c {
                            Component::Prefix(p) => Some(PathBuf::from(p.as_os_str())),
                            _ => None,
                        });
                        resolved = prefix.unwrap_or_default();
                    } else {
                        resolved.pop();
                    }
                    push_components(&mut pending, &target);
                    continue;
                }
            }
        }
        if resolved.starts_with(repo) {
            return None;
        }
    }

    if resolved.as_os_str().is_empty() || resolved.starts_with(repo) {
        return None;
    }
    if std::fs::canonicalize(path).ok()? != resolved {
        return None;
    }
    Some(resolved)
}

/// Finds the git program once: the first executable `git` in an absolute `PATH` directory
/// outside `repo`. Returns its resolved path with the `PATH` that git gets, which holds only the
/// resolved directories. An empty or relative entry would resolve against the working directory,
/// and an entry inside `repo` holds files that the pull request controls, so neither is searched
/// or passed on. Both search directories and the `git` candidate resolve symlinks one component
/// at a time and are rejected if any component or intermediate symlink target enters `repo`,
/// fails to resolve, or loops.
fn find_git(path_env: Option<&OsStr>, repo: &Path) -> Option<ResolvedProgram> {
    find_program("git", path_env, repo)
}

/// A resolved helper executable and the sanitized `PATH` it may see.
pub(crate) struct ResolvedProgram {
    pub(crate) program: PathBuf,
    pub(crate) path_env: OsString,
}

/// Finds an executable program once: the first executable `name` in an absolute `PATH` directory
/// outside `repo`, resolving both directories and candidates one component at a time so a
/// repository cannot plant or redirect the program. Returns the resolved path and the sanitized
/// `PATH` holding only the resolved directories outside the repository.
pub(crate) fn find_program(
    name: &str,
    path_env: Option<&OsStr>,
    repo: &Path,
) -> Option<ResolvedProgram> {
    let repo = std::fs::canonicalize(repo).ok()?;
    let dirs: Vec<PathBuf> = std::env::split_paths(path_env?)
        .filter_map(|dir| resolve_outside(&dir, &repo))
        .filter(|dir| dir.is_dir())
        .collect();
    let program = dirs
        .iter()
        .map(|dir| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        .filter_map(|path| resolve_outside(&path, &repo))
        .find(|path| is_executable_file(path))?;
    let path_env = std::env::join_paths(&dirs).ok()?;
    Some(ResolvedProgram { program, path_env })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// A git command with the allowlisted environment and the fixed config, run in `dir`.
fn base_command(program: &Path, path_env: &OsStr, dir: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    command.env(INHERITED_ENV, path_env);
    command.envs(FIXED_ENV.iter().copied());
    command.current_dir(dir);
    command.arg("--no-pager");
    for setting in FIXED_CONFIG {
        command.args(["-c", setting]);
    }
    command
}

enum RunError {
    TooLarge,
    Failed,
}

/// Runs `command` and returns its standard output, read up to `cap` bytes. Longer output kills
/// the command. Its standard error is discarded, so no git message reaches a log.
fn run(mut command: Command, cap: usize) -> Result<Vec<u8>, RunError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|_| RunError::Failed)?;
    let mut out = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    let read = child
        .stdout
        .take()
        .map(|stdout| stdout.take(limit).read_to_end(&mut out));
    if out.len() > cap {
        let _ = child.kill();
        let _ = child.wait();
        return Err(RunError::TooLarge);
    }
    let status = child.wait().map_err(|_| RunError::Failed)?;
    match read {
        Some(Ok(_)) if status.success() => Ok(out),
        _ => Err(RunError::Failed),
    }
}

/// Hardened git runner used by the sandbox service during setup to inspect checkout layout and
/// write credential-free config files without running any repository hooks or filters.
pub(crate) struct HardenedGit {
    program: PathBuf,
    path_env: OsString,
}

impl HardenedGit {
    /// Finds an executable `git` outside `checkout` using `path_env`.
    pub(crate) fn for_checkout(path_env: Option<&OsStr>, checkout: &Path) -> Result<Self, String> {
        let resolved = find_git(path_env, checkout).ok_or_else(|| {
            "no executable `git` is in an absolute `PATH` directory outside the repository"
                .to_string()
        })?;
        Ok(HardenedGit {
            program: resolved.program,
            path_env: resolved.path_env,
        })
    }

    /// Resolves `(toplevel, git_dir, common_dir)` for `checkout`.
    pub(crate) fn resolve_layout(
        &self,
        checkout: &Path,
    ) -> Result<(PathBuf, PathBuf, PathBuf), String> {
        let root = checkout.ancestors().last().unwrap_or(checkout);
        let mut command = base_command(&self.program, &self.path_env, root);
        if let Some(parent) = checkout.parent() {
            command.env("GIT_CEILING_DIRECTORIES", parent);
        }
        command.arg("-C").arg(checkout);
        command.args([
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ]);
        let out = run(command, SMALL_OUTPUT)
            .map_err(|_| format!("git cannot resolve the layout of '{}'", checkout.display()))?;
        let mut lines = out
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(path_from_bytes);
        let (Some(Some(toplevel)), Some(Some(git_dir)), Some(Some(common_dir)), None) =
            (lines.next(), lines.next(), lines.next(), lines.next())
        else {
            return Err(format!(
                "could not resolve the git layout of '{}'",
                checkout.display()
            ));
        };
        Ok((toplevel, git_dir, common_dir))
    }

    /// Lists every entry of `config_file` using `git config --file <path> --list -z`.
    pub(crate) fn config_list_z(&self, config_file: &Path) -> Result<Vec<u8>, String> {
        let root = config_file.ancestors().last().unwrap_or(config_file);
        let mut command = base_command(&self.program, &self.path_env, root);
        command
            .args(["config", "--file"])
            .arg(config_file)
            .args(["--list", "-z"]);
        run(command, 256 * 1024).map_err(|_| {
            format!(
                "git cannot list config entries from '{}'",
                config_file.display()
            )
        })
    }

    /// Sets `key` to `value` in `config_file` using `git config --file <path> -- <key> <value>`.
    pub(crate) fn config_set(
        &self,
        config_file: &Path,
        key: &str,
        value: &OsStr,
    ) -> Result<(), String> {
        let root = config_file.ancestors().last().unwrap_or(config_file);
        let mut command = base_command(&self.program, &self.path_env, root);
        command
            .args(["config", "--file"])
            .arg(config_file)
            .arg("--")
            .arg(key)
            .arg(value);
        run(command, SMALL_OUTPUT)
            .map(|_| ())
            .map_err(|_| format!("git cannot set `{key}` in '{}'", config_file.display()))
    }
}

pub(crate) fn is_executable(path: &Path) -> bool {
    is_executable_file(path)
}

fn path_from_bytes(line: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(line))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(std::str::from_utf8(line).ok()?);
    path.is_absolute().then_some(path)
}

fn valid_oid(oid: &str) -> bool {
    (oid.len() == 40 || oid.len() == 64)
        && oid
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn read_batch_objects(
    stdout: impl Read,
    requests: &[(usize, String)],
    cap: u64,
) -> Result<Vec<RepoFileReadResult>, ()> {
    let mut reader = BufReader::new(stdout);
    let mut results = Vec::with_capacity(requests.len());
    for (_, oid) in requests {
        let mut header = Vec::new();
        let read = reader.read_until(b'\n', &mut header).map_err(|_| ())?;
        if read == 0 || header.len() > 256 {
            return Err(());
        }
        let line = std::str::from_utf8(&header).map_err(|_| ())?;
        let line = line.strip_suffix('\n').ok_or(())?;
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(rest) = line.strip_suffix(" missing") {
            if rest != oid {
                return Err(());
            }
            results.push(Ok(None));
            continue;
        }
        let mut parts = line.split(' ');
        let (Some(sha), Some(kind), Some(size), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(());
        };
        if sha != oid {
            return Err(());
        }
        let size: u64 = size.parse().map_err(|_| ())?;
        if kind != "blob" {
            drain_object(&mut reader, size)?;
            results.push(Err(RepoReadError::NotAFile(
                "an unknown kind of entry".to_string(),
            )));
            continue;
        }
        if size > cap {
            drain_object(&mut reader, size)?;
            results.push(Err(RepoReadError::TooLarge { cap }));
            continue;
        }
        let size = usize::try_from(size).map_err(|_| ())?;
        let mut body = vec![0u8; size];
        reader.read_exact(&mut body).map_err(|_| ())?;
        let mut trailer = [0u8; 1];
        reader.read_exact(&mut trailer).map_err(|_| ())?;
        if trailer[0] != b'\n' {
            return Err(());
        }
        results.push(Ok(Some(body)));
    }
    Ok(results)
}

fn drain_object(reader: &mut impl Read, size: u64) -> Result<(), ()> {
    let mut limited = reader.take(size.saturating_add(1));
    let copied = std::io::copy(&mut limited, &mut std::io::sink()).map_err(|_| ())?;
    if copied != size.saturating_add(1) {
        return Err(());
    }
    Ok(())
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

fn kill_child_tree(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = i32::try_from(child.id()).ok()
        && pid > 0
    {
        // SAFETY: kill(-pid, SIGKILL) targets only the child's own process group, created by
        // configure_process_group(0); negative PID never names our own group.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

enum TimedRunError {
    TimedOut,
    Failed,
}

/// Runs `command` with a timeout, reading up to `cap` bytes of standard output. Output beyond
/// `cap` kills the command and returns the bytes read so far with `truncated = true`.
fn run_bounded_timed(
    mut command: Command,
    cap: usize,
    timeout: Duration,
) -> Result<(Vec<u8>, bool), TimedRunError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_process_group(&mut command);
    let mut child = command.spawn().map_err(|_| TimedRunError::Failed)?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(TimedRunError::Failed);
    };
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    let hit_cap = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&hit_cap);
    let reader = thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.take(limit).read_to_end(&mut out);
        if out.len() > cap {
            flag.store(true, Ordering::Release);
        }
        out
    });
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut killed_for_cap = false;
    let mut exit_status = None;
    let mut read_done: Option<Vec<u8>> = None;
    let mut reader = Some(reader);
    loop {
        if read_done.is_none()
            && hit_cap.load(Ordering::Acquire)
            && let Some(handle) = reader.take()
        {
            let bytes = handle.join().unwrap_or_default();
            if bytes.len() > cap {
                read_done = Some(bytes);
                killed_for_cap = true;
                kill_child_tree(&mut child);
                break;
            }
            read_done = Some(bytes);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {}
            Err(_) => {
                kill_child_tree(&mut child);
                break;
            }
        }
        if Instant::now() >= deadline {
            timed_out = true;
            kill_child_tree(&mut child);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let bytes = match read_done {
        Some(bytes) => bytes,
        None => reader
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default(),
    };
    if bytes.len() > cap || killed_for_cap {
        let mut out = bytes;
        out.truncate(cap);
        return Ok((out, true));
    }
    if timed_out {
        return Err(TimedRunError::TimedOut);
    }
    match exit_status {
        Some(status) if status.success() => Ok((bytes, false)),
        _ => Err(TimedRunError::Failed),
    }
}

/// Runs `command` and reads up to `cap` bytes of standard output. Output beyond `cap` kills the
/// command and returns the bytes read so far with `truncated = true`, so a large listing degrades
/// cleanly instead of failing.
fn run_bounded(mut command: Command, cap: usize) -> Result<(Vec<u8>, bool), ()> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|_| ())?;
    let mut out = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    let read = child
        .stdout
        .take()
        .map(|stdout| stdout.take(limit).read_to_end(&mut out));
    if out.len() > cap {
        let _ = child.kill();
        let _ = child.wait();
        out.truncate(cap);
        return Ok((out, true));
    }
    let status = child.wait().map_err(|_| ())?;
    match read {
        Some(Ok(_)) if status.success() => Ok((out, false)),
        _ => Err(()),
    }
}

/// Runs `command`, reads up to `secrets.capture_read_cap(cap)` bytes so any held secret that
/// starts before `cap` is fully visible, and finalizes the output through the kernel's unified
/// bounded redaction policy. Standard error is discarded.
fn run_capped_redacted(
    command: Command,
    cap: usize,
    secrets: &Secrets,
) -> Result<BoundedGitOutput, ()> {
    let read_cap = secrets.capture_read_cap(cap);
    let (bytes, more_beyond_read_cap) = run_bounded(command, read_cap)?;
    let stream_end = if more_beyond_read_cap {
        StreamEnd::Truncated
    } else {
        StreamEnd::Complete
    };
    let finalized = secrets.finalize_bounded_bytes(&bytes, cap, stream_end);
    Ok(BoundedGitOutput::new(finalized.text, finalized.truncated))
}

struct BlobWindowSpec {
    window_start: u32,
    visible_start: u32,
    visible_end: u32,
    window_end: u32,
    max_visible_bytes: usize,
    pad_line_budget: usize,
    secret_lookahead: usize,
}

struct BlobLineWindow {
    text: String,
    ranges: Vec<(u32, usize, usize)>,
    incomplete_lines: HashSet<u32>,
    last_seen_line: u32,
    reached_eof: bool,
    truncated: bool,
}

fn push_tail_bounded(buf: &mut Vec<u8>, data: &[u8], cap: usize, trimmed: &mut bool) {
    if cap == 0 {
        if !data.is_empty() {
            *trimmed = true;
        }
        return;
    }
    if data.len() >= cap {
        if !buf.is_empty() || data.len() > cap {
            *trimmed = true;
        }
        buf.clear();
        buf.extend_from_slice(&data[data.len() - cap..]);
    } else {
        let total = buf.len() + data.len();
        if total > cap {
            *trimmed = true;
            let drop = total - cap;
            buf.drain(..drop);
        }
        buf.extend_from_slice(data);
    }
}

fn trim_leading_utf8_continuations(buf: &mut Vec<u8>) {
    let drop = buf
        .iter()
        .take(3)
        .take_while(|&&b| (b & 0b1100_0000) == 0b1000_0000)
        .count();
    if drop > 0 {
        buf.drain(..drop);
    }
}

fn trim_trailing_incomplete_utf8(buf: &mut Vec<u8>) {
    let len = buf.len();
    let start = len.saturating_sub(3);
    for i in (start..len).rev() {
        let b = buf[i];
        if (b & 0b1100_0000) == 0b1000_0000 {
            continue;
        }
        let expected = if b < 0x80 {
            1
        } else if (b & 0b1110_0000) == 0b1100_0000 {
            2
        } else if (b & 0b1111_0000) == 0b1110_0000 {
            3
        } else if (b & 0b1111_1000) == 0b1111_0000 {
            4
        } else {
            return;
        };
        if len - i < expected {
            buf.truncate(i);
        }
        return;
    }
}

fn line_has_complete_context(window: &BlobLineWindow, line: u32, pad: u32) -> bool {
    let need_start = line.saturating_sub(pad).max(1);
    let need_end = line.saturating_add(pad);
    for needed in need_start..=need_end {
        if window.incomplete_lines.contains(&needed) {
            return false;
        }
        if window
            .ranges
            .binary_search_by_key(&needed, |&(n, _, _)| n)
            .is_ok()
        {
            continue;
        }
        if window.reached_eof && needed > window.last_seen_line {
            continue;
        }
        return false;
    }
    true
}

struct PorcelainLine {
    final_line: u32,
    start: usize,
    end: usize,
}

/// Parses `\t`-prefixed source lines from `git blame --porcelain` text, returning each line's
/// 1-based final line number and exact `(start, end)` content byte offsets inside `decoded`
/// (excluding the leading `\t` and trailing `\n`).
fn parse_porcelain_source_lines(decoded: &str) -> Vec<PorcelainLine> {
    let mut lines = Vec::new();
    let mut current_line: Option<u32> = None;
    let bytes = decoded.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let line_start = pos;
        let line_end = match bytes[pos..].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                pos = line_start + rel + 1;
                line_start + rel
            }
            None => {
                pos = bytes.len();
                bytes.len()
            }
        };
        let raw_line = &decoded[line_start..line_end];
        if raw_line.starts_with('\t') {
            if let Some(final_line) = current_line.take() {
                lines.push(PorcelainLine {
                    final_line,
                    start: line_start + 1,
                    end: line_end,
                });
            }
            continue;
        }
        if current_line.is_none() {
            let mut parts = raw_line.split_whitespace();
            if let (Some(sha), Some(_orig), Some(final_line)) =
                (parts.next(), parts.next(), parts.next())
                && (sha.len() == 40 || sha.len() == 64)
                && sha.chars().all(|c| c.is_ascii_hexdigit())
                && let Ok(line_no) = final_line.parse::<u32>()
            {
                current_line = Some(line_no);
            }
        }
    }
    lines
}

fn map_source_spans_to_porcelain(
    decoded: &str,
    visible_lines: &[&PorcelainLine],
    source_ranges: &[(u32, usize, usize)],
    source_spans: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    if source_spans.is_empty() || source_ranges.is_empty() {
        return Vec::new();
    }
    let mut mapped = Vec::new();
    for pl in visible_lines {
        let Ok(idx) = source_ranges.binary_search_by_key(&pl.final_line, |&(n, _, _)| n) else {
            continue;
        };
        let (_, src_start, src_end) = source_ranges[idx];
        let porc_len = pl.end.saturating_sub(pl.start);
        if porc_len == 0 || src_start == src_end {
            continue;
        }
        for &(s_start, s_end) in source_spans {
            if s_end <= src_start {
                continue;
            }
            if s_start >= src_end {
                break;
            }
            let rel_start = s_start.saturating_sub(src_start);
            let rel_end = s_end.min(src_end).saturating_sub(src_start);
            if rel_start >= porc_len {
                continue;
            }
            let mut mapped_start = pl.start + rel_start;
            while mapped_start > pl.start && !decoded.is_char_boundary(mapped_start) {
                mapped_start -= 1;
            }
            let mut mapped_end = (pl.start + rel_end.min(porc_len)).min(pl.end);
            while mapped_end < pl.end && !decoded.is_char_boundary(mapped_end) {
                mapped_end += 1;
            }
            if mapped_start < mapped_end {
                mapped.push((mapped_start, mapped_end));
            }
        }
    }
    mapped
}

#[cfg(test)]
fn bounded_utf8_from_bytes(bytes: Vec<u8>, raw_truncated: bool, cap: usize) -> BoundedGitOutput {
    let stream_end = if raw_truncated {
        StreamEnd::Truncated
    } else {
        StreamEnd::Complete
    };
    let finalized = Secrets::default().finalize_bounded_bytes(&bytes, cap, stream_end);
    BoundedGitOutput::new(finalized.text, finalized.truncated)
}

fn path_from_line(out: &[u8]) -> Option<PathBuf> {
    let line = out.strip_suffix(b"\n")?;
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(line))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(std::str::from_utf8(line).ok()?);
    path.is_absolute().then_some(path)
}

struct Entry {
    mode: String,
    kind: String,
    oid: String,
    size: u64,
}

/// Reads the one `ls-tree -l -z` entry for `path`. An entry under any other name is an error,
/// so a pattern can never match a different file.
fn parse_entry(listing: &[u8], path: &RepoPath) -> Result<Option<Entry>, GitError> {
    let bad = || GitError::new("git listed the file in an unexpected form");
    let mut records = listing.split(|&b| b == 0).filter(|r| !r.is_empty());
    let Some(record) = records.next() else {
        return Ok(None);
    };
    if records.next().is_some() {
        return Err(bad());
    }
    let record = std::str::from_utf8(record).map_err(|_| bad())?;
    let (meta, name) = record.split_once('\t').ok_or_else(bad)?;
    if name != path.as_str() {
        return Err(bad());
    }
    let mut fields = meta.split_whitespace();
    let (Some(mode), Some(kind), Some(oid), Some(size), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(bad());
    };
    if !oid.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(bad());
    }
    // A tree or a submodule lists `-` as its size.
    let size = if size == "-" {
        0
    } else {
        size.parse().map_err(|_| bad())?
    };
    Ok(Some(Entry {
        mode: mode.to_string(),
        kind: kind.to_string(),
        oid: oid.to_string(),
        size,
    }))
}

/// Parses every NUL-delimited `ls-tree -l -t -z` entry in `listing`, keyed by its exact path.
fn parse_exact_entries(listing: &[u8]) -> Result<BTreeMap<String, Entry>, GitError> {
    let bad = || GitError::new("git listed the files in an unexpected form");
    let mut entries = BTreeMap::new();
    for record in listing.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let record = std::str::from_utf8(record).map_err(|_| bad())?;
        let (meta, name) = record.split_once('\t').ok_or_else(bad)?;
        let mut fields = meta.split_whitespace();
        let (Some(mode), Some(kind), Some(oid), Some(size), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(bad());
        };
        if !oid.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(bad());
        }
        let size = if size == "-" {
            0
        } else {
            size.parse().map_err(|_| bad())?
        };
        entries.insert(
            name.to_string(),
            Entry {
                mode: mode.to_string(),
                kind: kind.to_string(),
                oid: oid.to_string(),
                size,
            },
        );
    }
    Ok(entries)
}

/// Parses a NUL-delimited `ls-tree -l -r -z` listing into [`RepoEntry`] records. When `truncated`
/// is true, any trailing incomplete record after the last NUL byte is discarded.
fn parse_listing(
    listing: &[u8],
    mut truncated: bool,
    prefix: Option<&RepoPath>,
) -> Result<RepoListing, GitError> {
    let bad = || GitError::new("git listed the tree in an unexpected form");
    let slice = if truncated {
        match listing.iter().rposition(|&b| b == 0) {
            Some(pos) => &listing[..pos],
            None => &[],
        }
    } else {
        listing
    };
    let mut entries = Vec::new();
    for raw in slice.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let Ok(record) = std::str::from_utf8(raw) else {
            continue;
        };
        let (meta, name) = record.split_once('\t').ok_or_else(bad)?;
        if let Some(prefix) = prefix {
            let p = prefix.as_str();
            let under = name == p
                || name
                    .strip_prefix(p)
                    .is_some_and(|rest| rest.starts_with('/'));
            if !under {
                continue;
            }
        }
        let mut fields = meta.split_whitespace();
        let (Some(mode), Some(kind), Some(oid), Some(size), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(bad());
        };
        if !oid.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(bad());
        }
        // A tree or a submodule lists `-` as its size.
        let size = if size == "-" {
            0
        } else {
            size.parse().map_err(|_| bad())?
        };
        let entry_kind = match (mode, kind) {
            ("100644" | "100755", "blob") => RepoEntryKind::File,
            ("120000", _) => RepoEntryKind::Symlink,
            (_, "commit") => RepoEntryKind::Submodule,
            (_, "tree") => continue,
            _ => RepoEntryKind::Other,
        };
        if entries.len() >= MAX_LIST_ENTRIES {
            truncated = true;
            break;
        }
        entries.push(RepoEntry::new(name, entry_kind, oid, size));
    }
    Ok(RepoListing::new(entries, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repo_path_names_one_exact_entry() {
        for good in [
            "review.yaml",
            ".github/bytemark/review.yaml",
            "a b/c.md",
            "-x.yaml",
        ] {
            assert!(RepoPath::new(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../review.yaml",
            "a/../b",
            "./review.yaml",
            "a//b",
            "a/",
            ".git/config",
            "x/.GIT/config",
            "a\\b",
            "a\nb",
        ] {
            assert!(RepoPath::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_entry_under_another_name_is_refused() {
        let path = RepoPath::new("review.yaml").unwrap();
        let one = b"100644 blob 0123abcd      90\treview.yaml\0";
        let entry = parse_entry(one, &path).unwrap().unwrap();
        assert_eq!((entry.mode.as_str(), entry.size), ("100644", 90));
        assert!(parse_entry(b"", &path).unwrap().is_none());
        assert!(parse_entry(b"100644 blob 0123abcd 9\tother.yaml\0", &path).is_err());
        let two = b"100644 blob 0123abcd 9\treview.yaml\x00100644 blob 0123abcd 9\treview.yaml\0";
        assert!(parse_entry(two, &path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_path_entry_through_the_repository_is_dropped_even_when_it_leads_outside() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let program = |dir: &Path| {
            std::fs::create_dir_all(dir).unwrap();
            let git = dir.join("git");
            std::fs::write(&git, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        // A pull request commits `escape -> <outside>`, and the operator's PATH names it.
        program(&root.join("outside"));
        symlink(root.join("outside"), repo.join("escape")).unwrap();
        // An alias of the repository directory itself.
        symlink(&repo, root.join("alias")).unwrap();
        // A symlinked directory outside the repository resolves to the real one.
        program(&root.join("good"));
        symlink(root.join("good"), root.join("via")).unwrap();
        let path = std::env::join_paths([
            repo.join("escape"),
            root.join("alias").join("escape"),
            root.join("via"),
        ])
        .unwrap();
        let resolved = find_git(Some(&path), &repo).unwrap();
        assert_eq!(resolved.program, root.join("good").join("git"));
        assert_eq!(resolved.path_env, root.join("good").into_os_string());
    }

    #[cfg(unix)]
    #[test]
    fn an_indirect_link_through_the_checkout_or_a_loop_is_dropped() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let inert = |dir: &Path| {
            std::fs::create_dir_all(dir).unwrap();
            let git = dir.join("git");
            std::fs::write(&git, "inert\n").unwrap();
            std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
            git
        };
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let outside = root.join("outside");
        let outside_git = inert(&outside);
        // External symlink -> checkout symlink -> outside directory with an inert `git`.
        symlink(&outside, repo.join("escape_dir")).unwrap();
        symlink(repo.join("escape_dir"), root.join("hop_dir")).unwrap();
        // External approved directory whose `git` bounces through a checkout symlink back outside.
        let ext_bin = root.join("ext_bin");
        std::fs::create_dir_all(&ext_bin).unwrap();
        symlink(&outside_git, repo.join("escape_git")).unwrap();
        symlink(repo.join("escape_git"), ext_bin.join("git")).unwrap();
        // Relative symlink from an external directory through the checkout back outside.
        let rel_bin = root.join("rel_bin");
        std::fs::create_dir_all(&rel_bin).unwrap();
        symlink("../repo/escape_git", rel_bin.join("git")).unwrap();
        // Symlink loop in a search directory and in a `git` executable candidate.
        symlink(root.join("loop_b"), root.join("loop_a")).unwrap();
        symlink(root.join("loop_a"), root.join("loop_b")).unwrap();
        let loop_bin = root.join("loop_bin");
        std::fs::create_dir_all(&loop_bin).unwrap();
        symlink("git", loop_bin.join("git")).unwrap();
        // External symlink chain staying entirely outside the checkout is accepted.
        let good_bin = root.join("good_bin");
        let good_git = inert(&root.join("good_real"));
        std::fs::create_dir_all(&good_bin).unwrap();
        symlink(&good_git, good_bin.join("git")).unwrap();
        symlink(&good_bin, root.join("via_good")).unwrap();

        let path = std::env::join_paths([
            root.join("hop_dir"),
            ext_bin.clone(),
            rel_bin.clone(),
            root.join("loop_a"),
            loop_bin.clone(),
            root.join("via_good"),
        ])
        .unwrap();
        let resolved = find_git(Some(&path), &repo).unwrap();
        assert_eq!(resolved.program, good_git);
        let passed: Vec<PathBuf> = std::env::split_paths(&resolved.path_env).collect();
        assert_eq!(passed, [ext_bin, rel_bin, loop_bin, good_bin]);
    }

    #[cfg(unix)]
    #[test]
    fn broken_trailing_slash_symlink_is_skipped_for_valid_fallback() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        let bin = root.join("bin");
        let next = root.join("next");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&next).unwrap();
        let target_file = root.join("file");
        let fallback = next.join("git");
        for path in [&target_file, &fallback] {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let candidate = bin.join("git");
        let path_env = std::env::join_paths([&bin, &next]).unwrap();

        for broken in ["../file/", "../file/."] {
            std::os::unix::fs::symlink(broken, &candidate).unwrap();
            let resolved = find_git(Some(&path_env), &repo).unwrap();
            assert_eq!(
                resolved.program, fallback,
                "broken target {broken} must fall back"
            );
            std::fs::remove_file(&candidate).unwrap();
        }

        std::os::unix::fs::symlink("../file", &candidate).unwrap();
        let resolved = find_git(Some(&path_env), &repo).unwrap();
        assert_eq!(
            resolved.program, target_file,
            "valid external symlink must succeed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_comes_from_an_absolute_path_directory_outside_the_repository() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let program = |dir: &Path, mode: u32| {
            std::fs::create_dir_all(dir).unwrap();
            let git = dir.join("git");
            std::fs::write(&git, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&git, std::fs::Permissions::from_mode(mode)).unwrap();
            git
        };
        let repo = root.join("repo");
        program(&repo, 0o755);
        program(&repo.join("bin"), 0o755);
        let not_executable = root.join("plain");
        program(&not_executable, 0o644);
        let link_dir = root.join("link");
        std::fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink(repo.join("git"), link_dir.join("git")).unwrap();
        let good = program(&root.join("good"), 0o755);
        let path = std::env::join_paths([
            Path::new(""),
            Path::new("."),
            Path::new("repo"),
            &repo,
            &repo.join("bin"),
            &not_executable,
            &link_dir,
            &root.join("missing"),
            &root.join("good"),
        ])
        .unwrap();
        let resolved = find_git(Some(&path), &repo).unwrap();
        assert_eq!(resolved.program, good);
        let passed: Vec<PathBuf> = std::env::split_paths(&resolved.path_env).collect();
        assert_eq!(passed, [not_executable, link_dir, root.join("good")]);
        assert!(find_git(None, &repo).is_none());
        assert!(find_git(Some(OsStr::new(".:")), &repo).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn helper_program_resolution_skips_repo_planted_binaries_and_reports_missing_tools() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        let repo_bin = repo.join("bin");
        let safe_bin = root.join("safe-bin");
        for dir in [&repo, &repo_bin, &safe_bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for path in [repo.join("rg"), repo_bin.join("rg"), safe_bin.join("rg")] {
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path =
            std::env::join_paths([Path::new(""), Path::new("."), &repo, &repo_bin, &safe_bin])
                .unwrap();
        let resolved = find_program("rg", Some(&path), &repo).unwrap();
        assert_eq!(resolved.program, safe_bin.join("rg"));
        let passed: Vec<PathBuf> = std::env::split_paths(&resolved.path_env).collect();
        assert_eq!(passed, [safe_bin]);
        assert!(find_program("rg-not-installed", Some(&path), &repo).is_none());
        assert!(find_program("rg", None, &repo).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn rg_path_symlinks_resolving_into_the_repository_are_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        let repo_bin = repo.join("bin");
        let safe_bin = root.join("safe-bin");
        for dir in [&repo_bin, &safe_bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let planted = repo_bin.join("rg");
        let safe = safe_bin.join("rg");
        for path in [&planted, &safe] {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A PATH directory symlinked into the repository, and an outside PATH directory whose
        // `rg` candidate symlinks back into the repository.
        let linked_repo_bin = root.join("linked-repo-bin");
        std::os::unix::fs::symlink(&repo_bin, &linked_repo_bin).unwrap();
        let sneaky_bin = root.join("sneaky-bin");
        std::fs::create_dir_all(&sneaky_bin).unwrap();
        std::os::unix::fs::symlink(&planted, sneaky_bin.join("rg")).unwrap();
        let path = std::env::join_paths([&linked_repo_bin, &sneaky_bin, &safe_bin]).unwrap();
        let resolved = find_program("rg", Some(&path), &repo).unwrap();
        assert_eq!(resolved.program, safe);
        let passed: Vec<PathBuf> = std::env::split_paths(&resolved.path_env).collect();
        assert_eq!(passed, [sneaky_bin, safe_bin]);
    }

    #[test]
    fn git_gets_only_the_allowlisted_environment() {
        let command = base_command(
            Path::new("/usr/bin/git"),
            OsStr::new("/usr/bin"),
            Path::new("/"),
        );
        let names: Vec<String> = command
            .get_envs()
            .filter(|(_, v)| v.is_some())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        let mut allowed = vec![INHERITED_ENV];
        allowed.extend(FIXED_ENV.iter().map(|(k, _)| *k));
        for name in &names {
            assert!(allowed.contains(&name.as_str()), "{name}");
        }
    }

    #[test]
    fn lossy_utf8_expansion_stays_within_byte_cap_and_sets_truncated() {
        // 150 invalid bytes expand to 450 UTF-8 replacement bytes without post-decode bounding.
        let invalid = vec![0xffu8; 150];
        let out = bounded_utf8_from_bytes(invalid, false, 256);
        assert!(out.text.len() <= 256, "len={}", out.text.len());
        assert!(out.truncated);
        // Valid UTF-8 split at a multibyte character boundary still drops the incomplete tail
        // without introducing replacement characters.
        let mut split = "hello ".as_bytes().to_vec();
        split.extend_from_slice(&"é".as_bytes()[..1]);
        let clean = bounded_utf8_from_bytes(split, true, 16);
        assert_eq!(clean.text, "hello ");
        assert!(clean.truncated);
    }
}
