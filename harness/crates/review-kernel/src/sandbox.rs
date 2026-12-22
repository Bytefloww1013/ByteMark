//! The kernel's bubblewrap (`bwrap`) shell sandbox service.
//!
//! Setup builds a private copy of the host checkout with credential-free git metadata, mounts it
//! read-write at the checkout's own path, mounts a read-only runtime and empty tmpfs filesystems
//! on `/tmp` and `/run`, constructs a fixed non-secret environment, checks that no mount exposes a
//! protected host path, and runs the smoke probe.
//!
//! This service only probes for `/usr/bin/bwrap`. It never installs bubblewrap, never calls
//! `sudo`, and never invokes a package manager. If any setup step fails, the review runs without
//! the `shell` tool and never falls back to an unsandboxed shell.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use plugin_api::{SandboxError, SandboxExec, ShellRequest, ShellResult, format_time_limit};
use tempfile::TempDir;

use crate::config::{
    DEFAULT_OUTPUT_BOUND, DEFAULT_SHELL_COMMAND_TIMEOUT, DEFAULT_SHELL_MAX_COMMAND_TIMEOUT,
};
use crate::git::{HardenedGit, is_executable};
use crate::secrets::{Secrets, StreamEnd};

/// Absolute path of the bubblewrap binary in production. Never looked up via `PATH`.
pub const DEFAULT_BWRAP_PATH: &str = "/usr/bin/bwrap";

/// Private `HOME` directory created on the sandbox's `/tmp` tmpfs.
pub const SHELL_HOME: &str = "/tmp/bytemark-home";

/// Host environment variables passed through into the sandbox when present.
pub const SHELL_PASSTHROUGH_ENV: &[&str] = &["LANG", "LC_ALL", "TERM", "CI"];

/// The only host environment variables that setup reads: the passthrough names, `USER` and
/// `LOGNAME`, `PATH`, the tool cache, and the variables that name protected paths. Setup reads
/// each with `var_os`, so a value that is not UTF-8 never stops it.
pub const HOST_ENV_NAMES: &[&str] = &[
    "LANG",
    "LC_ALL",
    "TERM",
    "CI",
    "USER",
    "LOGNAME",
    "PATH",
    "HOME",
    "RUNNER_TEMP",
    "RUNNER_TOOL_CACHE",
    "GITHUB_ENV",
    "GITHUB_PATH",
    "GITHUB_OUTPUT",
    "GITHUB_STATE",
    "GITHUB_STEP_SUMMARY",
];

/// Fallback system `PATH` entries appended after filtered host `PATH` entries.
pub const DEFAULT_SHELL_PATH: &[&str] = &[
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

/// Read-only host runtime directories mounted into the sandbox.
pub const RUNTIME_DIRS: &[&str] = &["/usr", "/etc"];

/// Top-level root entries mirrored as symlinks or read-only binds matching the host layout.
pub const ROOT_ENTRIES: &[&str] = &["/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32"];

/// Default GitHub-hosted runner tool cache directory.
pub const DEFAULT_TOOL_CACHE: &str = "/opt/hostedtoolcache";

/// GitHub Actions runner file-command environment variables whose target paths are protected.
pub const RUNNER_FILE_COMMAND_VARS: &[&str] = &[
    "GITHUB_ENV",
    "GITHUB_PATH",
    "GITHUB_OUTPUT",
    "GITHUB_STATE",
    "GITHUB_STEP_SUMMARY",
];

/// Host IPC paths that must never be mounted into or exposed to the sandbox.
pub const HOST_IPC_PATHS: &[&str] = &["/run/user", "/var/run/docker.sock", "/run/docker.sock"];

/// Expected first stdout line of the sandbox smoke probe.
pub const PROBE_MARKER: &str = "bytemark-sandbox-ok";

/// Timeout for the setup smoke probe (60 seconds).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// Extra read margin above the configured tool output bound so the kernel can report an accurate
/// truncation count without buffering unbounded output in memory.
const READ_CAP_MARGIN_BYTES: usize = 64 * 1024;

/// Maximum bytes collected from the smoke probe output.
const PROBE_READ_CAP_BYTES: usize = 64 * 1024;

/// Upper bound on entries visited during lazy protected-directory inode scanning so a large local
/// `$HOME` cannot stall setup indefinitely. Exceeding this cap fails closed and refuses the copy.
const DEFAULT_PROTECTED_SCAN_ENTRIES: usize = 100_000;

/// Which setup stage failed, recorded for diagnostics and for #65's structured denial state.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupFailureKind {
    /// Bubblewrap is absent or not executable, or the platform does not support it.
    Unavailable,
    /// Resolving the host checkout's git layout failed, or the checkout uses alternates.
    GitLayout,
    /// A mount source or the checkout itself would expose a protected host path.
    ProtectedPath,
    /// Building the private workspace copy or clean shell gitconfig failed.
    WorkspaceCopy,
    /// The setup smoke probe failed or timed out.
    Probe,
    /// The run time budget ran out before setup finished.
    Budget,
}

impl SetupFailureKind {
    /// Stable short tag for logs and downstream state records.
    pub fn as_str(self) -> &'static str {
        match self {
            SetupFailureKind::Unavailable => "unavailable",
            SetupFailureKind::GitLayout => "git-layout",
            SetupFailureKind::ProtectedPath => "protected-path",
            SetupFailureKind::WorkspaceCopy => "workspace-copy",
            SetupFailureKind::Probe => "probe",
            SetupFailureKind::Budget => "budget",
        }
    }
}

/// Why sandbox setup failed.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupError {
    pub kind: SetupFailureKind,
    pub message: String,
}

impl SetupError {
    pub(crate) fn new(kind: SetupFailureKind, message: impl Into<String>) -> Self {
        SetupError {
            kind,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self::new(SetupFailureKind::Unavailable, message)
    }

    fn git_layout(message: impl Into<String>) -> Self {
        Self::new(SetupFailureKind::GitLayout, message)
    }

    fn protected_path(message: impl Into<String>) -> Self {
        Self::new(SetupFailureKind::ProtectedPath, message)
    }

    fn workspace_copy(message: impl Into<String>) -> Self {
        Self::new(SetupFailureKind::WorkspaceCopy, message)
    }

    fn probe(message: impl Into<String>) -> Self {
        Self::new(SetupFailureKind::Probe, message)
    }

    fn budget() -> Self {
        Self::new(
            SetupFailureKind::Budget,
            "the run time budget ran out during sandbox setup",
        )
    }
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SetupError {}

/// One bubblewrap filesystem operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountOp {
    RoBind,
    Bind,
    Symlink,
}

/// One bubblewrap mount entry: `source` is the host path (or link target for `Symlink`) and
/// `dest` is the path inside the sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub op: MountOp,
    pub source: PathBuf,
    pub dest: PathBuf,
}

impl Mount {
    pub fn ro_bind(source: impl Into<PathBuf>, dest: impl Into<PathBuf>) -> Self {
        Mount {
            op: MountOp::RoBind,
            source: source.into(),
            dest: dest.into(),
        }
    }

    pub fn bind(source: impl Into<PathBuf>, dest: impl Into<PathBuf>) -> Self {
        Mount {
            op: MountOp::Bind,
            source: source.into(),
            dest: dest.into(),
        }
    }

    pub fn symlink(target: impl Into<PathBuf>, dest: impl Into<PathBuf>) -> Self {
        Mount {
            op: MountOp::Symlink,
            source: target.into(),
            dest: dest.into(),
        }
    }
}

/// Resolved absolute git paths of the host checkout (linked worktrees keep `git_dir` and
/// `common_dir` separate).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLayout {
    pub toplevel: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

/// Configuration for [`Sandbox::setup`].
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct SandboxConfig {
    /// Host checkout path to clone into a private copy.
    pub checkout: PathBuf,
    /// Default per-command time limit (`settings.shell.command-timeout`).
    pub default_timeout: Duration,
    /// Maximum per-command time limit (`settings.shell.max-command-timeout`).
    pub max_timeout: Duration,
    /// Optional deadline for the whole review run (`settings.budget.run-time`).
    pub run_deadline: Option<Instant>,
    /// Memory cap in bytes when reading combined stdout and stderr from one command.
    pub output_cap: usize,
    /// Harness-owned private paths (such as `--out-dir` and operator config files) that must
    /// never be exposed inside the sandbox.
    pub harness_private_paths: Vec<PathBuf>,
    /// Trusted read-only skills root directory (holding each skill's `scan-results/` files) to
    /// mount at the same path inside the sandbox.
    pub trusted_skills_dir: Option<PathBuf>,
    /// Bundled skills directory mounted read-only at the same path for skill scripts.
    pub bundled_skills_dir: Option<PathBuf>,
    /// Extra operator-granted environment variables (seam for #65 `grants.env-allowlist`).
    pub extra_env: Vec<(String, String)>,
    /// The credential variables that the operator layer binds, from both of its sources, and the
    /// credential variable of each loaded catalog row. The sandbox environment never takes a value
    /// from one of these names, even a passthrough name such as `CI`.
    pub credential_envs: Vec<String>,
    host_env: Option<BTreeMap<String, OsString>>,
    bwrap_path: PathBuf,
    probe_timeout: Duration,
    staging_parent: Option<PathBuf>,
    protected_scan_limit: usize,
    #[cfg(any(test, feature = "test-support"))]
    ipc_paths: Option<Vec<PathBuf>>,
    secrets: Secrets,
}

impl SandboxConfig {
    /// `credential_envs` names every credential variable that the operator layer binds or a loaded
    /// catalog row names. It is a required argument so that no caller can forget it and leak a
    /// bound value into the shell.
    pub fn new(
        checkout: impl Into<PathBuf>,
        credential_envs: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        SandboxConfig {
            checkout: checkout.into(),
            default_timeout: DEFAULT_SHELL_COMMAND_TIMEOUT.as_std(),
            max_timeout: DEFAULT_SHELL_MAX_COMMAND_TIMEOUT.as_std(),
            run_deadline: None,
            output_cap: (DEFAULT_OUTPUT_BOUND as usize).saturating_add(READ_CAP_MARGIN_BYTES),
            harness_private_paths: Vec::new(),
            trusted_skills_dir: None,
            bundled_skills_dir: None,
            extra_env: Vec::new(),
            credential_envs: credential_envs.into_iter().map(Into::into).collect(),
            host_env: None,
            bwrap_path: PathBuf::from(DEFAULT_BWRAP_PATH),
            probe_timeout: PROBE_TIMEOUT,
            staging_parent: None,
            protected_scan_limit: DEFAULT_PROTECTED_SCAN_ENTRIES,
            #[cfg(any(test, feature = "test-support"))]
            ipc_paths: None,
            secrets: Secrets::default(),
        }
    }

    pub fn with_secrets(mut self, secrets: Secrets) -> Self {
        self.secrets = secrets;
        self
    }

    pub fn with_timeouts(mut self, default_timeout: Duration, max_timeout: Duration) -> Self {
        self.default_timeout = default_timeout;
        self.max_timeout = max_timeout;
        self
    }

    pub fn with_run_deadline(mut self, deadline: Instant) -> Self {
        self.run_deadline = Some(deadline);
        self
    }

    pub fn with_output_bound(mut self, effective_bound: u64) -> Self {
        let bound = usize::try_from(effective_bound).unwrap_or(usize::MAX);
        self.output_cap = bound.saturating_add(READ_CAP_MARGIN_BYTES);
        self
    }

    pub fn with_harness_private_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.harness_private_paths.extend(paths);
        self
    }

    pub fn with_trusted_skills_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.trusted_skills_dir = Some(path.into());
        self
    }

    /// Mounts the bundled skills directory read-only inside the sandbox at the same path so
    /// skill helper scripts such as a bundled skill's `scripts/quote_check.py` can run.
    pub fn with_bundled_skills_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.bundled_skills_dir = Some(path.into());
        self
    }

    pub fn with_extra_env(mut self, extra_env: impl IntoIterator<Item = (String, String)>) -> Self {
        self.extra_env.extend(extra_env);
        self
    }

    /// Overrides the bwrap executable path for tests with fake bwrap scripts.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_bwrap_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.bwrap_path = path.into();
        self
    }

    /// Overrides the host environment snapshot read during setup for deterministic tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_host_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.host_env = Some(
            env.into_iter()
                .map(|(key, val)| (key, OsString::from(val)))
                .collect(),
        );
        self
    }

    /// Overrides the probe timeout for fast timeout tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    /// Overrides the parent directory used for the sandbox's private staging directory.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_staging_parent(mut self, parent: impl Into<PathBuf>) -> Self {
        self.staging_parent = Some(parent.into());
        self
    }

    /// Overrides the entry cap for lazy protected-directory inode scanning in tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_protected_scan_limit(mut self, limit: usize) -> Self {
        self.protected_scan_limit = limit;
        self
    }

    /// Overrides host IPC paths in tests so host-specific directories (such as systemd
    /// `/run/user/<uid>/systemd/inaccessible/dir`) do not mask specific link-detection checks.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_ipc_paths(mut self, paths: impl IntoIterator<Item = impl Into<PathBuf>>) -> Self {
        self.ipc_paths = Some(paths.into_iter().map(Into::into).collect());
        self
    }
}

/// A verified bubblewrap shell sandbox bound to a private workspace copy.
///
/// Dropping `Sandbox` deletes its private staging directory (the workspace copy and clean shell
/// gitconfig).
pub struct Sandbox {
    bwrap_path: PathBuf,
    base_args: Vec<OsString>,
    env: BTreeMap<String, String>,
    checkout: PathBuf,
    default_timeout: Duration,
    max_timeout: Duration,
    run_deadline: Option<Instant>,
    output_cap: usize,
    secrets: Secrets,
    _staging: TempDir,
}

impl fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sandbox")
            .field("bwrap_path", &self.bwrap_path)
            .field("checkout", &self.checkout)
            .field("default_timeout", &self.default_timeout)
            .field("max_timeout", &self.max_timeout)
            .finish()
    }
}

impl Sandbox {
    /// Sets up a private workspace copy, verifies protected-path mount checks, and runs the bwrap
    /// smoke probe. Never installs bwrap or calls `sudo`.
    pub fn setup(config: SandboxConfig) -> Result<Sandbox, SetupError> {
        #[cfg(not(unix))]
        {
            let _ = config;
            return Err(SetupError::unavailable(
                "the bubblewrap shell sandbox requires Unix",
            ));
        }

        #[cfg(unix)]
        Self::setup_unix(config)
    }

    #[cfg(unix)]
    fn setup_unix(config: SandboxConfig) -> Result<Sandbox, SetupError> {
        if config.default_timeout.is_zero()
            || config.max_timeout.is_zero()
            || config.default_timeout > config.max_timeout
        {
            return Err(SetupError::unavailable(
                "invalid shell timeout configuration",
            ));
        }
        let deadline = config.run_deadline;
        budget_left(deadline)?;

        if !config.checkout.is_dir() {
            return Err(SetupError::workspace_copy(format!(
                "the checkout '{}' does not exist",
                config.checkout.display()
            )));
        }
        let checkout = fs::canonicalize(&config.checkout).map_err(|err| {
            SetupError::workspace_copy(format!(
                "cannot resolve the checkout '{}': {err}",
                config.checkout.display()
            ))
        })?;
        let trusted_skills_dir = match config.trusted_skills_dir.as_deref() {
            Some(raw) => Some(
                crate::scan::resolve_trusted_skills_dir(raw, Some(&checkout))
                    .map_err(SetupError::protected_path)?,
            ),
            None => None,
        };
        let bundled_skills_dir = match config.bundled_skills_dir.as_deref() {
            None => None,
            Some(dir) => {
                let meta = fs::symlink_metadata(dir).map_err(|err| {
                    SetupError::protected_path(format!(
                        "cannot read bundled skills directory '{}': {err}",
                        dir.display()
                    ))
                })?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(SetupError::protected_path(format!(
                        "bundled skills directory '{}' must be a real directory",
                        dir.display()
                    )));
                }
                let resolved = fs::canonicalize(dir).map_err(|err| {
                    SetupError::protected_path(format!(
                        "cannot resolve bundled skills directory '{}': {err}",
                        dir.display()
                    ))
                })?;
                if is_within(&resolved, &checkout) {
                    return Err(SetupError::protected_path(
                        "the bundled skills directory must not be inside the checkout",
                    ));
                }
                Some(resolved)
            }
        };

        if !config.bwrap_path.is_absolute() || !is_executable(&config.bwrap_path) {
            return Err(SetupError::unavailable(format!(
                "bubblewrap is not installed at {}",
                config.bwrap_path.display()
            )));
        }

        let host_env = config.host_env.unwrap_or_else(read_host_env);
        if let Some(dir) = &bundled_skills_dir {
            if let Some(runner_temp) = host_env.get("RUNNER_TEMP").filter(|v| !v.is_empty()) {
                let runner_temp = resolve_path(Path::new(runner_temp));
                if is_within(dir, &runner_temp) {
                    return Err(SetupError::protected_path(format!(
                        "the bundled skills directory '{}' must not be inside RUNNER_TEMP",
                        dir.display()
                    )));
                }
            }
            for private in &config.harness_private_paths {
                if is_within(dir, &resolve_path(private)) {
                    return Err(SetupError::protected_path(format!(
                        "the bundled skills directory '{}' must not be inside a harness private path",
                        dir.display()
                    )));
                }
            }
        }
        let path_env = host_env.get("PATH").map(OsString::as_os_str);
        let hardened_git =
            HardenedGit::for_checkout(path_env, &checkout).map_err(SetupError::git_layout)?;
        let (toplevel, git_dir, common_dir) = hardened_git
            .resolve_layout(&checkout)
            .map_err(SetupError::git_layout)?;
        if resolve_path(&toplevel) != checkout {
            return Err(SetupError::git_layout(format!(
                "'{}' is not the top of its git checkout ('{}')",
                checkout.display(),
                toplevel.display()
            )));
        }
        let layout = GitLayout {
            toplevel,
            git_dir,
            common_dir,
        };
        check_no_alternates(&layout)?;
        budget_left(deadline)?;

        let staging = create_staging_dir(config.staging_parent.as_deref())?;
        let staging_path = resolve_path(staging.path());

        let mut private_paths = config.harness_private_paths;
        private_paths.push(staging_path.clone());
        #[cfg(any(test, feature = "test-support"))]
        let protected = match config.ipc_paths.as_deref() {
            Some(ipc_paths) => protected_paths_with_ipc(
                &host_env,
                &checkout,
                Some(&layout),
                &private_paths,
                ipc_paths,
            ),
            None => protected_paths(&host_env, &checkout, Some(&layout), &private_paths),
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let protected = protected_paths(&host_env, &checkout, Some(&layout), &private_paths);

        check_workspace_holds_no_protected_path(&checkout, &protected, Some(&layout))?;
        if is_within(&staging_path, &checkout) {
            return Err(SetupError::protected_path(
                "the sandbox staging directory is inside the checkout",
            ));
        }

        let mut runtime = Vec::new();
        for mount in runtime_mounts(&tool_cache_dirs(&host_env)) {
            if let Err(err) = check_mount_sources(std::slice::from_ref(&mount), &protected, &[]) {
                let essential = RUNTIME_DIRS
                    .iter()
                    .any(|dir| Path::new(dir) == mount.source.as_path())
                    || ROOT_ENTRIES
                        .iter()
                        .any(|entry| Path::new(entry) == mount.dest.as_path());
                if essential {
                    return Err(err);
                }
                // Skip optional tool cache directories that overlap a protected path without
                // emitting a second warning.
                continue;
            }
            runtime.push(mount);
        }

        let git_sources = git_metadata_sources(&layout);
        check_git_metadata_sources(&checkout, &git_sources, &layout, &protected)?;

        let mut protected_inodes = ProtectedInodes::collect(
            &protected,
            &checkout,
            &layout,
            &staging_path,
            &git_sources,
            config.protected_scan_limit,
        )?;

        let workspace_copy = staging_path.join("workspace");
        let gitconfig = staging_path.join("gitconfig");
        make_workspace_copy(
            &checkout,
            &workspace_copy,
            &staging_path,
            &layout,
            &git_sources,
            &protected,
            &mut protected_inodes,
            &hardened_git,
            deadline,
        )?;
        write_shell_gitconfig(&gitconfig, &checkout, &hardened_git)?;
        budget_left(deadline)?;

        let bundled_mounts: Vec<Mount> = bundled_skills_dir
            .iter()
            .map(|dir| Mount::ro_bind(dir, dir))
            .collect();
        let mut approved = vec![workspace_copy.clone(), gitconfig.clone()];
        if let Some(skills_dir) = &trusted_skills_dir {
            approved.push(skills_dir.clone());
        }
        approved.extend(bundled_skills_dir.iter().cloned());
        let mut all_mounts = runtime.clone();
        all_mounts.push(Mount::ro_bind(
            &gitconfig,
            format!("{SHELL_HOME}/.gitconfig"),
        ));
        if let Some(skills_dir) = &trusted_skills_dir {
            all_mounts.push(Mount::ro_bind(skills_dir, skills_dir));
        }
        all_mounts.extend(bundled_mounts.iter().cloned());
        all_mounts.push(Mount::bind(&workspace_copy, &checkout));
        check_mount_sources(&all_mounts, &protected, &approved)?;

        let mut extra_ro_mounts = bundled_mounts;
        if let Some(skills_dir) = &trusted_skills_dir {
            extra_ro_mounts.push(Mount::ro_bind(skills_dir, skills_dir));
        }
        let base_args = build_bwrap_args_with_ro_mounts(
            &runtime,
            &checkout,
            &workspace_copy,
            &gitconfig,
            &extra_ro_mounts,
        );
        let env = build_shell_env(
            &host_env,
            &runtime,
            &config.extra_env,
            &config.credential_envs,
        );

        let sandbox = Sandbox {
            bwrap_path: config.bwrap_path,
            base_args,
            env,
            checkout,
            default_timeout: config.default_timeout,
            max_timeout: config.max_timeout,
            run_deadline: config.run_deadline,
            output_cap: config.output_cap,
            secrets: config.secrets,
            _staging: staging,
        };
        // The probe gets no more time than the run has left.
        let probe_limit = match budget_left(deadline)? {
            Some(left) => config.probe_timeout.min(left),
            None => config.probe_timeout,
        };
        sandbox.run_probe(probe_limit, probe_limit < config.probe_timeout)?;
        Ok(sandbox)
    }

    /// The canonicalized host checkout path mounted inside the sandbox.
    pub fn checkout(&self) -> &Path {
        &self.checkout
    }

    /// The base bubblewrap arguments (before `--chdir` and `-- /bin/bash -c`).
    pub fn base_args(&self) -> &[OsString] {
        &self.base_args
    }

    /// The clean environment passed to bubblewrap.
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    #[cfg(unix)]
    /// Runs the smoke probe within `timeout`. `capped_by_budget` says the run deadline set that
    /// limit, so a timeout means the budget ran out.
    fn run_probe(&self, timeout: Duration, capped_by_budget: bool) -> Result<(), SetupError> {
        let quoted_ws = sh_single_quote(&self.checkout.to_string_lossy());
        let command = format!(
            "echo {PROBE_MARKER} && git -C {quoted_ws} log -1 --format=%H && git -C {quoted_ws} status --porcelain >/dev/null"
        );
        let result = self
            .run_bwrap(&self.checkout, &command, timeout, PROBE_READ_CAP_BYTES)
            .map_err(|err| SetupError::probe(format!("the smoke command did not finish: {err}")))?;
        if result.timed_out && capped_by_budget {
            return Err(SetupError::budget());
        }
        if result.timed_out {
            return Err(SetupError::probe(format!(
                "the smoke command timed out after {}",
                format_time_limit(result.timeout)
            )));
        }
        let lines: Vec<&str> = result.output.lines().collect();
        if result.exit_code == Some(0)
            && lines.len() >= 2
            && lines[0] == PROBE_MARKER
            && is_commit_hex(lines[1])
        {
            return Ok(());
        }
        let snippet: String = result.output.trim().chars().take(160).collect();
        let code = result
            .exit_code
            .map_or_else(|| "signal".to_string(), |c| c.to_string());
        if snippet.is_empty() {
            Err(SetupError::probe(format!(
                "the smoke command failed (exit {code})"
            )))
        } else {
            Err(SetupError::probe(format!(
                "the smoke command failed (exit {code}): {snippet}"
            )))
        }
    }

    #[cfg(unix)]
    fn run_bwrap(
        &self,
        chdir: &Path,
        command: &str,
        timeout: Duration,
        read_cap: usize,
    ) -> Result<ShellResult, SandboxError> {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        let (mut reader, writer) = io::pipe().map_err(|err| {
            SandboxError::ExecFailed(format!("cannot create pipe for sandbox command: {err}"))
        })?;
        let writer_err = writer.try_clone().map_err(|err| {
            SandboxError::ExecFailed(format!("cannot clone pipe for sandbox command: {err}"))
        })?;

        let mut cmd = Command::new(&self.bwrap_path);
        cmd.args(&self.base_args);
        cmd.arg("--chdir").arg(chdir);
        cmd.args(["--", "/bin/bash", "-c"]).arg(command);
        cmd.current_dir(Path::new("/"));
        cmd.env_clear();
        cmd.envs(&self.env);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::from(writer));
        cmd.stderr(Stdio::from(writer_err));

        // SAFETY: `pre_exec` runs between `fork` and `exec`. `libc::setpgid(0, 0)` is
        // async-signal-safe and puts bwrap in its own process group so a timeout kills the whole
        // process tree.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = cmd.spawn().map_err(|err| {
            SandboxError::ExecFailed(format!("cannot start {}: {err}", self.bwrap_path.display()))
        })?;
        // Drop parent copies of the write ends so EOF is observed as soon as the sandbox tree ends.
        drop(cmd);

        let raw_fd = reader.as_raw_fd();
        let pgid = i32::try_from(child.id()).unwrap_or(0);
        let deadline = Instant::now() + timeout;
        let stream_cap = self.secrets.capture_read_cap(read_cap);
        let mut buf: Vec<u8> = Vec::new();
        let mut eof = false;
        let mut hit_stream_cap = false;
        let mut chunk = [0u8; 4096];

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    drain_ready(
                        &mut reader,
                        raw_fd,
                        &mut buf,
                        stream_cap,
                        &mut eof,
                        &mut hit_stream_cap,
                        256,
                    );
                    let stream_end = if hit_stream_cap {
                        StreamEnd::Truncated
                    } else if !eof || status.code().is_none() {
                        StreamEnd::Incomplete
                    } else {
                        StreamEnd::Complete
                    };
                    let finalized = self
                        .secrets
                        .finalize_bounded_bytes(&buf, read_cap, stream_end);
                    let ended_early = stream_end == StreamEnd::Incomplete;
                    return Ok(
                        ShellResult::new(status.code(), finalized.text, false, timeout)
                            .with_output_truncated(finalized.truncated || ended_early),
                    );
                }
                Ok(None) => {}
                Err(err) => {
                    kill_process_tree(pgid, &mut child);
                    return Err(SandboxError::ExecFailed(format!(
                        "failed while waiting for sandbox command: {err}"
                    )));
                }
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drain_ready(
                    &mut reader,
                    raw_fd,
                    &mut buf,
                    stream_cap,
                    &mut eof,
                    &mut hit_stream_cap,
                    64,
                );
                kill_process_tree(pgid, &mut child);
                drain_ready(
                    &mut reader,
                    raw_fd,
                    &mut buf,
                    stream_cap,
                    &mut eof,
                    &mut hit_stream_cap,
                    64,
                );
                let stream_end = if hit_stream_cap {
                    StreamEnd::Truncated
                } else {
                    StreamEnd::Incomplete
                };
                let finalized = self
                    .secrets
                    .finalize_bounded_bytes(&buf, read_cap, stream_end);
                return Ok(ShellResult::new(None, finalized.text, true, timeout)
                    .with_output_truncated(finalized.truncated));
            }

            if !eof {
                let wait_ms = remaining.as_millis().clamp(1, 50).try_into().unwrap_or(50);
                let mut pfd = libc::pollfd {
                    fd: raw_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` points to a valid single `pollfd` struct for the open pipe fd.
                let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                if rc < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    eof = true;
                } else if rc > 0 {
                    if pfd.revents & libc::POLLIN != 0 {
                        match reader.read(&mut chunk) {
                            Ok(0) => eof = true,
                            Ok(n) => append_capped(
                                &mut buf,
                                &chunk[..n],
                                stream_cap,
                                &mut hit_stream_cap,
                            ),
                            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => eof = true,
                        }
                    } else if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                        eof = true;
                    }
                }
            } else {
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
        }
    }
}

impl SandboxExec for Sandbox {
    fn exec(&self, request: &ShellRequest) -> Result<ShellResult, SandboxError> {
        if request.command.is_empty() {
            return Err(SandboxError::InvalidRequest(
                "`command` must not be empty".into(),
            ));
        }
        if request.timeout_secs == Some(0) {
            return Err(SandboxError::InvalidRequest(
                "`timeout_secs` must be at least 1".into(),
            ));
        }

        let requested = request
            .timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(self.default_timeout);
        let mut limit = requested.min(self.max_timeout);

        if let Some(deadline) = self.run_deadline {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(SandboxError::BudgetExhausted);
            };
            if remaining.is_zero() {
                return Err(SandboxError::BudgetExhausted);
            }
            limit = limit.min(remaining);
        }
        let limit = whole_millis(limit);

        let chdir = match &request.workdir {
            Some(subdir) => self.checkout.join(subdir.as_str()),
            None => self.checkout.clone(),
        };

        #[cfg(unix)]
        {
            self.run_bwrap(&chdir, &request.command, limit, self.output_cap)
        }
        #[cfg(not(unix))]
        {
            let _ = (chdir, limit);
            Err(SandboxError::ExecFailed(
                "the bubblewrap shell sandbox requires Unix".into(),
            ))
        }
    }
}

/// Kills the child's entire process group (`-pgid`) and the child itself, then reaps the child.
#[cfg(unix)]
fn kill_process_tree(pgid: libc::pid_t, child: &mut std::process::Child) {
    if pgid > 0 {
        // SAFETY: `child` has not been reaped yet, so `pgid` still refers to its process group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Non-blocking drain of bytes already buffered in the pipe (`poll` with timeout 0).
#[cfg(unix)]
fn drain_ready(
    reader: &mut io::PipeReader,
    raw_fd: std::os::fd::RawFd,
    buf: &mut Vec<u8>,
    cap: usize,
    eof: &mut bool,
    hit_cap: &mut bool,
    max_reads: usize,
) {
    let mut chunk = [0u8; 4096];
    for _ in 0..max_reads {
        if *eof {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: raw_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid single `pollfd` struct for the open pipe fd.
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc <= 0 || (pfd.revents & libc::POLLIN == 0) {
            if rc > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0) {
                *eof = true;
            }
            break;
        }
        match reader.read(&mut chunk) {
            Ok(0) => {
                *eof = true;
                break;
            }
            Ok(n) => append_capped(buf, &chunk[..n], cap, hit_cap),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                *eof = true;
                break;
            }
        }
    }
}

/// The time left before `deadline`, or `None` when the run has no deadline. Fails once the
/// deadline has passed, so setup spends no time past it.
fn budget_left(deadline: Option<Instant>) -> Result<Option<Duration>, SetupError> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(SetupError::budget());
    }
    Ok(Some(left))
}

fn append_capped(buf: &mut Vec<u8>, data: &[u8], cap: usize, hit_cap: &mut bool) {
    let remaining = cap.saturating_sub(buf.len());
    if data.len() > remaining {
        *hit_cap = true;
    }
    let take = remaining.min(data.len());
    if take > 0 {
        buf.extend_from_slice(&data[..take]);
    }
}

/// Rounds a time limit down to whole milliseconds, and up to at least one, so the limit that the
/// kernel applies is exactly the one that the timeout note reports.
fn whole_millis(limit: Duration) -> Duration {
    let millis = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX).max(1);
    Duration::from_millis(millis)
}

// ---------------------------------------------------------------------------
// Path resolution and protected-path checks

/// Most symlinks followed while resolving one path, matching Linux's `MAXSYMLINKS`.
const MAX_SYMLINK_HOPS: u32 = 40;

/// Resolves `path` the way the kernel does when it opens it: each component in order, following
/// every symlink before the `..` that comes after it. A dangling symlink resolves to its target,
/// where a file created through it would land, and the components after a missing one are
/// applied as plain names, as Python's non-strict `os.path.realpath` does.
///
/// A symlink loop leaves the looping name as a plain component. The kernel refuses to open a path
/// through a loop (`ELOOP`), so no file is reachable through that name.
pub fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let start = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir()
            .and_then(fs::canonicalize)
            .unwrap_or_else(|_| PathBuf::from("/"))
    };
    let mut hops = MAX_SYMLINK_HOPS;
    resolve_from(start, path, &mut hops)
}

/// Resolves `path` component by component, starting from the resolved directory `out`.
fn resolve_from(mut out: PathBuf, path: &Path, hops: &mut u32) -> PathBuf {
    let mut missing = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out = PathBuf::from(prefix.as_os_str()),
            Component::RootDir => {
                out = PathBuf::from("/");
                missing = false;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
                missing = fs::symlink_metadata(&out).is_err();
            }
            Component::Normal(name) => {
                let candidate = out.join(name);
                if missing {
                    out = candidate;
                    continue;
                }
                match fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let target = if *hops > 0 {
                            fs::read_link(&candidate).ok()
                        } else {
                            None
                        };
                        match target {
                            Some(target) => {
                                *hops -= 1;
                                out = resolve_from(out, &target, hops);
                                missing = fs::symlink_metadata(&out).is_err();
                            }
                            None => {
                                out = candidate;
                                missing = true;
                            }
                        }
                    }
                    Ok(_) => out = candidate,
                    Err(_) => {
                        out = candidate;
                        missing = true;
                    }
                }
            }
        }
    }
    out
}

/// Returns true when `path` equals `root` or lies under `root` (both resolved).
pub fn is_within(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// Returns the resolved host paths that must never be visible inside the sandbox.
///
/// Covers the FF-0003-10 categories (`HOME`, `RUNNER_TEMP`, the 5 runner file-command paths, host
/// IPC paths, host checkout, and the checkout's git dir and common dir) plus the harness's own
/// private paths (`--out-dir`, operator/action-inputs config files, and the sandbox's private
/// staging directory).
pub fn protected_paths<V: AsRef<OsStr>>(
    env: &BTreeMap<String, V>,
    checkout: &Path,
    layout: Option<&GitLayout>,
    harness_private_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let default_ipc: Vec<PathBuf> = HOST_IPC_PATHS.iter().map(PathBuf::from).collect();
    protected_paths_with_ipc(env, checkout, layout, harness_private_paths, &default_ipc)
}

fn protected_paths_with_ipc<V: AsRef<OsStr>>(
    env: &BTreeMap<String, V>,
    checkout: &Path,
    layout: Option<&GitLayout>,
    harness_private_paths: &[PathBuf],
    ipc_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let mut raw: Vec<PathBuf> = Vec::new();
    raw.push(checkout.to_path_buf());
    for ipc in ipc_paths {
        raw.push(ipc.clone());
    }
    for key in ["RUNNER_TEMP", "HOME"]
        .into_iter()
        .chain(RUNNER_FILE_COMMAND_VARS.iter().copied())
    {
        if let Some(val) = env.get(key).map(AsRef::as_ref)
            && !val.is_empty()
        {
            raw.push(PathBuf::from(val));
        }
    }
    if let Some(layout) = layout {
        raw.push(layout.git_dir.clone());
        raw.push(layout.common_dir.clone());
    }
    raw.extend(harness_private_paths.iter().cloned());

    let mut seen: Vec<PathBuf> = Vec::new();
    for path in raw {
        let resolved = resolve_path(&path);
        if !seen.contains(&resolved) {
            seen.push(resolved);
        }
    }
    seen
}

/// Rejects any non-symlink mount whose source equals or contains a protected path, or sits inside
/// a protected path without appearing in `approved`.
pub fn check_mount_sources(
    mounts: &[Mount],
    protected: &[PathBuf],
    approved: &[PathBuf],
) -> Result<(), SetupError> {
    let approved_real: HashSet<PathBuf> = approved.iter().map(|p| resolve_path(p)).collect();
    for mount in mounts {
        if mount.op == MountOp::Symlink {
            continue;
        }
        let source = resolve_path(&mount.source);
        for prot in protected {
            if is_within(prot, &source) {
                return Err(SetupError::protected_path(format!(
                    "mount source '{}' would expose protected path '{}'",
                    mount.source.display(),
                    prot.display()
                )));
            }
            if is_within(&source, prot) && !approved_real.contains(&source) {
                return Err(SetupError::protected_path(format!(
                    "mount source '{}' is inside protected path '{}'",
                    mount.source.display(),
                    prot.display()
                )));
            }
        }
    }
    Ok(())
}

/// Rejects a checkout that contains a protected path (other than its own git dirs), because the
/// private workspace copy would carry that path into the sandbox.
pub fn check_workspace_holds_no_protected_path(
    checkout: &Path,
    protected: &[PathBuf],
    layout: Option<&GitLayout>,
) -> Result<(), SetupError> {
    let ws = resolve_path(checkout);
    let mut skip: HashSet<PathBuf> = HashSet::from([ws.clone()]);
    if let Some(layout) = layout {
        skip.insert(resolve_path(&layout.git_dir));
        skip.insert(resolve_path(&layout.common_dir));
    }
    let top_git = ws.join(".git");
    for prot in protected {
        if skip.contains(prot) || is_within(prot, &top_git) {
            continue;
        }
        if is_within(prot, &ws) {
            return Err(SetupError::protected_path(format!(
                "the checkout '{}' contains protected path '{}'",
                checkout.display(),
                prot.display()
            )));
        }
    }
    Ok(())
}

/// One piece of git metadata that the private copy takes whole from the host checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GitSource {
    /// The host path, inside `git_dir` or `common_dir`.
    path: PathBuf,
    /// The name it gets under the private `.git`.
    name: OsString,
    dir: bool,
    is_symlink: bool,
}

/// Lists every git metadata source that [`copy_git_metadata`] copies, so setup checks exactly
/// what it copies: `objects`, `refs` and `reftable` and the `packed-refs` and `shallow` files from
/// the common dir, `HEAD` and `index` from the git dir, and the `sharedindex.*` files from both
/// (the git dir's copy wins). Symlinks at any of those names are still included so
/// [`check_git_metadata_sources`] refuses them explicitly.
fn git_metadata_sources(layout: &GitLayout) -> Vec<GitSource> {
    let mut sources = Vec::new();
    let mut push = |dir: &Path, name: &str, want_dir: bool| {
        let path = dir.join(name);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            sources.push(GitSource {
                path,
                name: OsString::from(name),
                dir: want_dir,
                is_symlink: true,
            });
            return;
        }
        let found = if want_dir { ft.is_dir() } else { ft.is_file() };
        if found {
            sources.push(GitSource {
                path,
                name: OsString::from(name),
                dir: want_dir,
                is_symlink: false,
            });
        }
    };
    for name in ["objects", "refs", "reftable"] {
        push(&layout.common_dir, name, true);
    }
    for name in ["packed-refs", "shallow"] {
        push(&layout.common_dir, name, false);
    }
    for name in ["HEAD", "index"] {
        push(&layout.git_dir, name, false);
    }

    let mut shared: HashSet<OsString> = HashSet::new();
    for search_dir in [&layout.git_dir, &layout.common_dir] {
        let Ok(entries) = fs::read_dir(search_dir) else {
            continue;
        };
        let mut names: Vec<OsString> = entries
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect();
        names.sort();
        for name in names {
            if shared.contains(&name) || !name.to_str().is_some_and(is_shared_index_name) {
                continue;
            }
            let path = search_dir.join(&name);
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                shared.insert(name.clone());
                sources.push(GitSource {
                    path,
                    name,
                    dir: false,
                    is_symlink: true,
                });
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            shared.insert(name.clone());
            sources.push(GitSource {
                path,
                name,
                dir: false,
                is_symlink: false,
            });
        }
    }
    sources
}

/// Rejects git metadata that would carry a protected path or symlink into the private copy.
///
/// Refuses symlinks at `.git` itself, at top-level git metadata files (`config`, `commondir`,
/// `objects/info/alternates`), and at every copied git source (whether pointing outside the git
/// directory or to another file inside it such as `config`). Also rejects any source whose
/// resolved path exposes a protected path or escapes the git directories.
fn check_git_metadata_sources(
    checkout: &Path,
    sources: &[GitSource],
    layout: &GitLayout,
    protected: &[PathBuf],
) -> Result<(), SetupError> {
    let extra_git_entries = [
        checkout.join(".git"),
        layout.common_dir.join("config"),
        layout.git_dir.join("config"),
        layout.git_dir.join("commondir"),
        layout
            .common_dir
            .join("objects")
            .join("info")
            .join("alternates"),
        layout
            .git_dir
            .join("objects")
            .join("info")
            .join("alternates"),
    ];
    for entry in &extra_git_entries {
        if let Ok(meta) = fs::symlink_metadata(entry)
            && meta.file_type().is_symlink()
        {
            return Err(SetupError::protected_path(format!(
                "git metadata '{}' is a symlink",
                entry.display()
            )));
        }
    }

    let roots = [
        resolve_path(&layout.git_dir),
        resolve_path(&layout.common_dir),
    ];
    for source in sources {
        let resolved = resolve_path(&source.path);
        if let Some(prot) = protected
            .iter()
            .filter(|prot| !roots.contains(prot))
            .find(|prot| is_within(prot, &resolved))
        {
            return Err(SetupError::protected_path(format!(
                "git metadata '{}' would expose protected path '{}'",
                source.path.display(),
                prot.display()
            )));
        }
        if !roots.iter().any(|root| is_within(&resolved, root)) {
            return Err(SetupError::protected_path(format!(
                "git metadata '{}' resolves to '{}', outside the git directory",
                source.path.display(),
                resolved.display()
            )));
        }
        if source.is_symlink {
            return Err(SetupError::protected_path(format!(
                "git metadata '{}' is a symlink",
                source.path.display()
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Mounts, bubblewrap arguments, and clean environment

/// Returns the runner tool cache directory list.
pub fn tool_cache_dirs<V: AsRef<OsStr>>(env: &BTreeMap<String, V>) -> Vec<PathBuf> {
    let dir = env
        .get("RUNNER_TOOL_CACHE")
        .map(AsRef::as_ref)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_TOOL_CACHE));
    vec![dir]
}

/// Builds the read-only host runtime mounts, preserving `/bin` and `/lib*` symlink layouts.
pub fn runtime_mounts(tool_dirs: &[PathBuf]) -> Vec<Mount> {
    let mut mounts = Vec::new();
    for dir in RUNTIME_DIRS {
        let path = Path::new(dir);
        if path.is_dir() {
            mounts.push(Mount::ro_bind(path, path));
        }
    }
    for entry in ROOT_ENTRIES {
        let path = Path::new(entry);
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(path) {
                mounts.push(Mount::symlink(target, path));
            }
        } else if meta.is_dir() {
            mounts.push(Mount::ro_bind(path, path));
        }
    }
    for dir in tool_dirs {
        if !dir.as_os_str().is_empty() && dir.is_dir() {
            mounts.push(Mount::ro_bind(dir, dir));
        }
    }
    mounts
}

/// Builds the bubblewrap argument list up to and including the read-write checkout bind.
///
/// Mounts apply in argument order, so `/tmp` and `/run` tmpfs mounts come before `--dir` and
/// `--ro-bind` entries under `/tmp`, and before the workspace bind (which may sit under `/tmp`).
pub fn build_bwrap_args(
    runtime: &[Mount],
    checkout: &Path,
    workspace_copy: &Path,
    gitconfig: &Path,
) -> Vec<OsString> {
    build_bwrap_args_with_ro_mounts(runtime, checkout, workspace_copy, gitconfig, &[])
}

/// [`build_bwrap_args`] with an optional trusted skills root directory mounted read-only at the
/// same absolute path inside the sandbox.
pub fn build_bwrap_args_with_skills_root(
    runtime: &[Mount],
    checkout: &Path,
    workspace_copy: &Path,
    gitconfig: &Path,
    trusted_skills_dir: Option<&Path>,
) -> Vec<OsString> {
    let mounts: Vec<Mount> = trusted_skills_dir
        .iter()
        .map(|dir| Mount::ro_bind(dir, dir))
        .collect();
    build_bwrap_args_with_ro_mounts(runtime, checkout, workspace_copy, gitconfig, &mounts)
}

fn build_bwrap_args_with_ro_mounts(
    runtime: &[Mount],
    checkout: &Path,
    workspace_copy: &Path,
    gitconfig: &Path,
    extra_ro_mounts: &[Mount],
) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-net",
        "--unshare-uts",
        "--die-with-parent",
        "--new-session",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();

    for mount in runtime {
        match mount.op {
            MountOp::Symlink => {
                args.push(OsString::from("--symlink"));
                args.push(mount.source.as_os_str().to_os_string());
                args.push(mount.dest.as_os_str().to_os_string());
            }
            MountOp::RoBind => {
                args.push(OsString::from("--ro-bind"));
                args.push(mount.source.as_os_str().to_os_string());
                args.push(mount.dest.as_os_str().to_os_string());
            }
            MountOp::Bind => {
                args.push(OsString::from("--bind"));
                args.push(mount.source.as_os_str().to_os_string());
                args.push(mount.dest.as_os_str().to_os_string());
            }
        }
    }

    for part in [
        "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/run", "--dir",
        SHELL_HOME,
    ] {
        args.push(OsString::from(part));
    }

    args.push(OsString::from("--ro-bind"));
    args.push(gitconfig.as_os_str().to_os_string());
    args.push(OsString::from(format!("{SHELL_HOME}/.gitconfig")));

    for mount in extra_ro_mounts {
        args.push(OsString::from("--ro-bind"));
        args.push(mount.source.as_os_str().to_os_string());
        args.push(mount.dest.as_os_str().to_os_string());
    }

    args.push(OsString::from("--bind"));
    args.push(workspace_copy.as_os_str().to_os_string());
    args.push(checkout.as_os_str().to_os_string());

    args
}

/// Keeps only absolute `PATH` entries that exist inside the sandbox runtime mounts, then appends
/// the standard system directories.
pub fn shell_path(host_path: &str, runtime: &[Mount]) -> String {
    let roots: Vec<PathBuf> = runtime
        .iter()
        .filter(|m| m.op != MountOp::Symlink)
        .map(|m| resolve_path(&m.source))
        .collect();
    let links: HashSet<&Path> = runtime
        .iter()
        .filter(|m| m.op == MountOp::Symlink)
        .map(|m| m.dest.as_path())
        .collect();

    let mut kept: Vec<String> = Vec::new();
    for entry in host_path.split(':') {
        if entry.is_empty() || !entry.starts_with('/') || kept.iter().any(|k| k == entry) {
            continue;
        }
        let path = Path::new(entry);
        let in_sandbox = links.contains(path) || {
            let resolved = resolve_path(path);
            roots.iter().any(|root| is_within(&resolved, root))
        };
        if in_sandbox {
            kept.push(entry.to_string());
        }
    }
    for entry in DEFAULT_SHELL_PATH {
        if !kept.iter().any(|k| k == entry) {
            kept.push((*entry).to_string());
        }
    }
    kept.join(":")
}

/// Reads the host variables in [`HOST_ENV_NAMES`] with `var_os`. Every other variable is ignored,
/// so a value that is not UTF-8 elsewhere in the environment never stops setup.
fn read_host_env() -> BTreeMap<String, OsString> {
    HOST_ENV_NAMES
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|val| ((*name).to_string(), val)))
        .collect()
}

/// Builds the fixed non-secret environment for sandboxed commands.
///
/// Only `SHELL_PASSTHROUGH_ENV` (`LANG`, `LC_ALL`, `TERM`, `CI`), optional operator-granted
/// `extra_env`, and the fixed sandbox keys (`PATH`, `HOME`, `TMPDIR`, `USER`,
/// `GIT_CONFIG_NOSYSTEM`) are included.
///
/// No value comes from a name in `credential_envs`: a bound passthrough or `extra_env` name is
/// left out, a bound `USER` or `LOGNAME` is skipped for the user name, and a bound `PATH` leaves
/// only the standard system directories. A host value that is not UTF-8 is left out.
pub fn build_shell_env<V: AsRef<OsStr>>(
    host_env: &BTreeMap<String, V>,
    runtime: &[Mount],
    extra_env: &[(String, String)],
    credential_envs: &[String],
) -> BTreeMap<String, String> {
    let bound = |key: &str| credential_envs.iter().any(|name| name == key);
    let host_text = |key: &str| -> Option<&str> {
        if bound(key) {
            return None;
        }
        host_env.get(key).and_then(|val| val.as_ref().to_str())
    };
    let mut env = BTreeMap::new();
    for key in SHELL_PASSTHROUGH_ENV {
        if let Some(val) = host_text(key) {
            env.insert((*key).to_string(), val.to_string());
        }
    }
    for (key, val) in extra_env {
        if !bound(key) {
            env.insert(key.clone(), val.clone());
        }
    }
    let user = host_text("USER")
        .filter(|s| !s.is_empty())
        .or_else(|| host_text("LOGNAME").filter(|s| !s.is_empty()))
        .unwrap_or("runner");
    let host_path = host_text("PATH").unwrap_or("");
    env.insert("PATH".into(), shell_path(host_path, runtime));
    env.insert("HOME".into(), SHELL_HOME.into());
    env.insert("TMPDIR".into(), "/tmp".into());
    env.insert("USER".into(), user.into());
    env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    env
}

// ---------------------------------------------------------------------------
// Private workspace copy and credential-free git metadata

/// Allowlist of git config keys copied into the private workspace's `.git/config`.
///
/// Matches `COPY_CONFIG_KEY_RE` in `bytemark/sandbox.py`: drops credentials, extraheaders,
/// includes, hooks, fsmonitor, sshCommand, remotes, aliases, filters, and `extensions.worktreeconfig`.
pub fn is_allowed_copy_config_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "core.repositoryformatversion"
            | "core.filemode"
            | "core.ignorecase"
            | "core.precomposeunicode"
            | "core.symlinks"
            | "core.logallrefupdates"
    ) {
        return true;
    }
    if let Some(ext) = lower.strip_prefix("extensions.") {
        return !ext.is_empty()
            && ext != "worktreeconfig"
            && ext
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    }
    false
}

/// Matches `SHARED_INDEX_RE` in `bytemark/sandbox.py`: `sharedindex.<40..64 lowercase hex>`.
pub fn is_shared_index_name(name: &str) -> bool {
    name.strip_prefix("sharedindex.").is_some_and(is_commit_hex)
}

fn is_commit_hex(s: &str) -> bool {
    (40..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn check_no_alternates(layout: &GitLayout) -> Result<(), SetupError> {
    for dir in [&layout.common_dir, &layout.git_dir] {
        let alternates = dir.join("objects").join("info").join("alternates");
        if let Ok(meta) = fs::metadata(&alternates)
            && meta.is_file()
            && meta.len() > 0
        {
            return Err(SetupError::git_layout(
                "the checkout borrows objects through objects/info/alternates, which the copy cannot map",
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_staging_dir(parent: Option<&Path>) -> Result<TempDir, SetupError> {
    use std::os::unix::fs::PermissionsExt;

    let mut builder = tempfile::Builder::new();
    builder.prefix("bytemark-sandbox-");
    let dir = match parent {
        Some(p) => builder.tempdir_in(p),
        None => builder.tempdir(),
    }
    .map_err(|err| {
        SetupError::workspace_copy(format!("cannot create sandbox staging directory: {err}"))
    })?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).map_err(|err| {
        SetupError::workspace_copy(format!("cannot set sandbox directory permissions: {err}"))
    })?;
    Ok(dir)
}

/// Tracks Unix `(dev, ino)` identities of protected files and directories so hard-linked or
/// symlinked copies cannot smuggle protected content into the sandbox.
#[cfg(unix)]
struct ProtectedInodes {
    identities: HashSet<(u64, u64)>,
    pending_dirs: Vec<PathBuf>,
    skip_dir_inodes: HashSet<(u64, u64)>,
    git_dirs: Vec<PathBuf>,
    copied_git_paths: HashSet<PathBuf>,
    config_src_path: PathBuf,
    config_src_identity: Option<(u64, u64)>,
    scan_limit: usize,
    scanned_dirs: bool,
}

#[cfg(unix)]
impl ProtectedInodes {
    fn collect(
        protected: &[PathBuf],
        checkout: &Path,
        layout: &GitLayout,
        staging_path: &Path,
        git_sources: &[GitSource],
        scan_limit: usize,
    ) -> Result<Self, SetupError> {
        use std::os::unix::fs::MetadataExt;

        let skip_paths = [
            resolve_path(checkout),
            resolve_path(&layout.git_dir),
            resolve_path(&layout.common_dir),
            resolve_path(staging_path),
        ];
        let mut skip_dir_inodes = HashSet::new();
        for p in &skip_paths {
            if let Ok(m) = fs::symlink_metadata(p) {
                skip_dir_inodes.insert((m.dev(), m.ino()));
            }
            if let Ok(m) = fs::metadata(p) {
                skip_dir_inodes.insert((m.dev(), m.ino()));
            }
        }

        let mut identities = HashSet::new();
        let mut pending_dirs = Vec::new();
        for prot in protected {
            if skip_paths.iter().any(|s| s == prot) {
                continue;
            }
            match fs::symlink_metadata(prot) {
                Ok(m) => {
                    identities.insert((m.dev(), m.ino()));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(SetupError::protected_path(format!(
                        "cannot stat protected path '{}': {err}",
                        prot.display()
                    )));
                }
            }
            match fs::metadata(prot) {
                Ok(m) => {
                    identities.insert((m.dev(), m.ino()));
                    if m.is_dir() {
                        pending_dirs.push(prot.clone());
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    // Dangling symlink at a protected root: the link itself is recorded above,
                    // and there is no target to record or scan.
                }
                Err(err) => {
                    return Err(SetupError::protected_path(format!(
                        "cannot resolve protected path '{}': {err}",
                        prot.display()
                    )));
                }
            }
        }

        let mut git_dirs = vec![layout.git_dir.clone()];
        if layout.common_dir != layout.git_dir {
            git_dirs.push(layout.common_dir.clone());
        }
        let config_src_path = layout.common_dir.join("config");
        let mut config_src_identity = None;
        for dir in &git_dirs {
            for name in ["config", "config.worktree", "FETCH_HEAD"] {
                let path = dir.join(name);
                let is_config_src = path == config_src_path;
                match fs::symlink_metadata(&path) {
                    Ok(m) => {
                        let id = (m.dev(), m.ino());
                        if is_config_src {
                            config_src_identity = Some(id);
                        } else {
                            identities.insert(id);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(SetupError::protected_path(format!(
                            "cannot stat protected git metadata '{}': {err}",
                            path.display()
                        )));
                    }
                }
                match fs::metadata(&path) {
                    Ok(m) => {
                        let id = (m.dev(), m.ino());
                        if is_config_src {
                            config_src_identity = Some(id);
                        } else {
                            identities.insert(id);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(SetupError::protected_path(format!(
                            "cannot resolve protected git metadata '{}': {err}",
                            path.display()
                        )));
                    }
                }
            }
        }

        let copied_git_paths: HashSet<PathBuf> =
            git_sources.iter().map(|s| s.path.clone()).collect();

        Ok(ProtectedInodes {
            identities,
            pending_dirs,
            skip_dir_inodes,
            git_dirs,
            copied_git_paths,
            config_src_path,
            config_src_identity,
            scan_limit,
            scanned_dirs: false,
        })
    }

    fn matches_metadata(
        &mut self,
        meta: &fs::Metadata,
        deadline: Option<Instant>,
    ) -> Result<bool, SetupError> {
        use std::os::unix::fs::MetadataExt;

        let id = (meta.dev(), meta.ino());
        if self.config_src_identity == Some(id) || self.identities.contains(&id) {
            return Ok(true);
        }
        if meta.is_file() && meta.nlink() > 1 && !self.scanned_dirs {
            self.scan_pending_dirs(deadline)?;
            if self.identities.contains(&id) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Checks whether `meta` aliases any independently protected path (every protected file,
    /// directory, and non-copied git metadata other than `common_dir/config` itself).
    fn matches_independent_metadata(
        &mut self,
        meta: &fs::Metadata,
        deadline: Option<Instant>,
    ) -> Result<bool, SetupError> {
        use std::os::unix::fs::MetadataExt;

        let id = (meta.dev(), meta.ino());
        if self.identities.contains(&id) {
            return Ok(true);
        }
        if meta.is_file() && meta.nlink() > 1 && !self.scanned_dirs {
            self.scan_pending_dirs(deadline)?;
            if self.identities.contains(&id) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn scan_pending_dirs(&mut self, deadline: Option<Instant>) -> Result<(), SetupError> {
        use std::os::unix::fs::MetadataExt;

        let mut stack: Vec<PathBuf> = Vec::new();
        let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
        let mut scanned = 0usize;

        for gdir in self.git_dirs.clone() {
            let entries = fs::read_dir(&gdir).map_err(|err| {
                SetupError::protected_path(format!(
                    "cannot scan protected git directory '{}': {err}",
                    gdir.display()
                ))
            })?;
            for entry in entries {
                let entry = entry.map_err(|err| {
                    SetupError::protected_path(format!(
                        "cannot read entry in protected git directory '{}': {err}",
                        gdir.display()
                    ))
                })?;
                let path = entry.path();
                if self.copied_git_paths.contains(&path) || path == self.config_src_path {
                    continue;
                }
                scanned += 1;
                if scanned.is_multiple_of(1024) {
                    budget_left(deadline)?;
                }
                if scanned > self.scan_limit {
                    return Err(SetupError::protected_path(format!(
                        "protected directory inode scan exceeded limit of {} entries",
                        self.scan_limit
                    )));
                }
                let meta = fs::symlink_metadata(&path).map_err(|err| {
                    SetupError::protected_path(format!(
                        "cannot stat protected git metadata '{}': {err}",
                        path.display()
                    ))
                })?;
                if meta.file_type().is_symlink() {
                    continue;
                }
                let id = (meta.dev(), meta.ino());
                self.identities.insert(id);
                if meta.is_dir() && visited_dirs.insert(id) {
                    stack.push(path);
                }
            }
        }

        for dir in self.pending_dirs.clone() {
            let meta = fs::metadata(&dir).map_err(|err| {
                SetupError::protected_path(format!(
                    "cannot stat protected directory '{}': {err}",
                    dir.display()
                ))
            })?;
            let id = (meta.dev(), meta.ino());
            if !self.skip_dir_inodes.contains(&id) && visited_dirs.insert(id) {
                stack.push(dir);
            }
        }

        while let Some(dir) = stack.pop() {
            let entries = fs::read_dir(&dir).map_err(|err| {
                SetupError::protected_path(format!(
                    "cannot scan protected directory '{}': {err}",
                    dir.display()
                ))
            })?;
            for entry in entries {
                let entry = entry.map_err(|err| {
                    SetupError::protected_path(format!(
                        "cannot read entry in protected directory '{}': {err}",
                        dir.display()
                    ))
                })?;
                scanned += 1;
                if scanned.is_multiple_of(1024) {
                    budget_left(deadline)?;
                }
                if scanned > self.scan_limit {
                    return Err(SetupError::protected_path(format!(
                        "protected directory inode scan exceeded limit of {} entries",
                        self.scan_limit
                    )));
                }
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).map_err(|err| {
                    SetupError::protected_path(format!(
                        "cannot stat protected path '{}': {err}",
                        path.display()
                    ))
                })?;
                if meta.file_type().is_symlink() {
                    continue;
                }
                let id = (meta.dev(), meta.ino());
                if meta.is_dir() {
                    if !self.skip_dir_inodes.contains(&id) && visited_dirs.insert(id) {
                        self.identities.insert(id);
                        stack.push(path);
                    }
                } else {
                    self.identities.insert(id);
                }
            }
        }

        self.scanned_dirs = true;
        Ok(())
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyMode {
    WorkingTree,
    GitMetadata,
}

#[cfg(unix)]
struct CopyContext<'a> {
    checkout: &'a Path,
    staging_path: &'a Path,
    layout: &'a GitLayout,
    protected: &'a [PathBuf],
    protected_inodes: &'a mut ProtectedInodes,
    deadline: Option<Instant>,
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn make_workspace_copy(
    checkout: &Path,
    dest: &Path,
    staging_path: &Path,
    layout: &GitLayout,
    git_sources: &[GitSource],
    protected: &[PathBuf],
    protected_inodes: &mut ProtectedInodes,
    git: &HardenedGit,
    deadline: Option<Instant>,
) -> Result<(), SetupError> {
    if dest.symlink_metadata().is_ok() {
        fs::remove_dir_all(dest).map_err(|err| {
            SetupError::workspace_copy(format!("cannot clear workspace copy destination: {err}"))
        })?;
    }
    let mut ctx = CopyContext {
        checkout,
        staging_path,
        layout,
        protected,
        protected_inodes,
        deadline,
    };
    copy_dir_tree(checkout, dest, true, CopyMode::WorkingTree, &mut ctx)?;
    budget_left(deadline)?;
    copy_git_metadata(layout, git_sources, &dest.join(".git"), git, &mut ctx)?;
    Ok(())
}

/// Opens a regular file without following symlinks (`O_NOFOLLOW | O_NONBLOCK`), verifies via
/// `fstat` that it is a regular file and does not share a `(dev, ino)` with any protected file,
/// and copies bytes directly from the open descriptor.
#[cfg(unix)]
fn copy_regular_file(src: &Path, dest: &Path, ctx: &mut CopyContext<'_>) -> Result<(), SetupError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut src_file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                SetupError::protected_path(format!(
                    "refused to follow symlink while copying '{}'",
                    src.display()
                ))
            } else {
                SetupError::workspace_copy(format!("could not open '{}': {err}", src.display()))
            }
        })?;
    let meta = src_file.metadata().map_err(|err| {
        SetupError::workspace_copy(format!("could not stat '{}': {err}", src.display()))
    })?;
    if !meta.file_type().is_file() {
        return Err(SetupError::workspace_copy(format!(
            "could not copy special file '{}'",
            src.display()
        )));
    }
    if ctx.protected_inodes.matches_metadata(&meta, ctx.deadline)? {
        return Err(SetupError::protected_path(format!(
            "'{}' is linked to a protected file",
            src.display()
        )));
    }

    let mut dst_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|err| {
            SetupError::workspace_copy(format!("could not create '{}': {err}", dest.display()))
        })?;
    io::copy(&mut src_file, &mut dst_file).map_err(|err| {
        SetupError::workspace_copy(format!("could not copy '{}': {err}", src.display()))
    })?;
    let mode = meta.permissions().mode() & 0o777;
    let _ = dst_file.set_permissions(fs::Permissions::from_mode(mode));
    Ok(())
}

/// Refuses any working-tree symlink that resolves to a protected path or to a protected file's
/// `(dev, ino)` identity.
#[cfg(unix)]
fn check_working_tree_symlink(from: &Path, ctx: &mut CopyContext<'_>) -> Result<(), SetupError> {
    let resolved = resolve_path(from);
    let dot_git = ctx.checkout.join(".git");
    let git_dir = resolve_path(&ctx.layout.git_dir);
    let common_dir = resolve_path(&ctx.layout.common_dir);
    let inside_working_tree = is_within(&resolved, ctx.checkout)
        && !is_within(&resolved, &dot_git)
        && !is_within(&resolved, &git_dir)
        && !is_within(&resolved, &common_dir);
    if !inside_working_tree {
        for prot in ctx.protected {
            if prot == ctx.checkout {
                continue;
            }
            if is_within(&resolved, prot) {
                return Err(SetupError::protected_path(format!(
                    "symlink '{}' resolves to protected path '{}'",
                    from.display(),
                    prot.display()
                )));
            }
        }
    }
    if let Ok(target_meta) = fs::metadata(from)
        && ctx
            .protected_inodes
            .matches_metadata(&target_meta, ctx.deadline)?
    {
        return Err(SetupError::protected_path(format!(
            "symlink '{}' resolves to a protected file",
            from.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn copy_dir_tree(
    src: &Path,
    dest: &Path,
    skip_root_dot_git: bool,
    mode: CopyMode,
    ctx: &mut CopyContext<'_>,
) -> Result<(), SetupError> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    fs::create_dir_all(dest).map_err(|err| {
        SetupError::workspace_copy(format!("could not create '{}': {err}", dest.display()))
    })?;
    // Keep directories user-rwx so read-only dirs in the repo never block copying or TempDir Drop.
    if let Ok(meta) = fs::symlink_metadata(src) {
        let dir_mode = (meta.permissions().mode() & 0o777) | 0o700;
        let _ = fs::set_permissions(dest, fs::Permissions::from_mode(dir_mode));
    }

    let entries = fs::read_dir(src).map_err(|err| {
        SetupError::workspace_copy(format!("could not read '{}': {err}", src.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|err| {
            SetupError::workspace_copy(format!("could not read directory entry: {err}"))
        })?;
        let name = entry.file_name();
        if skip_root_dot_git && name == OsStr::new(".git") {
            continue;
        }
        let from = entry.path();
        let to = dest.join(&name);
        let meta = fs::symlink_metadata(&from).map_err(|err| {
            SetupError::workspace_copy(format!("could not stat '{}': {err}", from.display()))
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            match mode {
                CopyMode::GitMetadata => {
                    return Err(SetupError::protected_path(format!(
                        "git metadata '{}' is a symlink",
                        from.display()
                    )));
                }
                CopyMode::WorkingTree => {
                    check_working_tree_symlink(&from, ctx)?;
                    let target = fs::read_link(&from).map_err(|err| {
                        SetupError::workspace_copy(format!(
                            "could not read symlink '{}': {err}",
                            from.display()
                        ))
                    })?;
                    symlink(&target, &to).map_err(|err| {
                        SetupError::workspace_copy(format!(
                            "could not create symlink '{}': {err}",
                            to.display()
                        ))
                    })?;
                }
            }
        } else if ft.is_dir() {
            copy_dir_tree(&from, &to, false, mode, ctx)?;
        } else if ft.is_file() {
            copy_regular_file(&from, &to, ctx)?;
        } else {
            return Err(SetupError::workspace_copy(format!(
                "could not copy special file '{}'",
                from.display()
            )));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_git_metadata(
    layout: &GitLayout,
    sources: &[GitSource],
    dot_git: &Path,
    git: &HardenedGit,
    ctx: &mut CopyContext<'_>,
) -> Result<(), SetupError> {
    check_no_alternates(layout)?;
    fs::create_dir_all(dot_git).map_err(|err| {
        SetupError::workspace_copy(format!("could not create private .git directory: {err}"))
    })?;

    for source in sources {
        let dest = dot_git.join(&source.name);
        if source.dir {
            copy_dir_tree(&source.path, &dest, false, CopyMode::GitMetadata, ctx)?;
        } else {
            copy_regular_file(&source.path, &dest, ctx)?;
        }
    }

    fs::create_dir_all(dot_git.join("refs")).map_err(|err| {
        SetupError::workspace_copy(format!("could not create private .git/refs: {err}"))
    })?;

    let config_dst = dot_git.join("config");
    fs::write(&config_dst, b"").map_err(|err| {
        SetupError::workspace_copy(format!("could not create private .git/config: {err}"))
    })?;

    let config_src = layout.common_dir.join("config");
    copy_allowed_git_config(&config_src, &config_dst, git, ctx)?;

    git.config_set(&config_dst, "core.bare", OsStr::new("false"))
        .map_err(SetupError::workspace_copy)?;
    Ok(())
}

/// Maximum raw byte size accepted when snapshotting `.git/config` for allowlisted key extraction.
#[cfg(unix)]
const MAX_GIT_CONFIG_SNAPSHOT_BYTES: u64 = 256 * 1024;

/// Verifies `config_src` with `O_NOFOLLOW | O_NONBLOCK`, confirms it does not alias any
/// independently protected file, copies up to [`MAX_GIT_CONFIG_SNAPSHOT_BYTES`] from that open
/// descriptor into a private temporary snapshot outside the staged workspace, and extracts
/// allowlisted Git config keys from the snapshot.
#[cfg(unix)]
fn copy_allowed_git_config(
    config_src: &Path,
    config_dst: &Path,
    git: &HardenedGit,
    ctx: &mut CopyContext<'_>,
) -> Result<(), SetupError> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let mut src_file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(config_src)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(SetupError::protected_path(format!(
                "git metadata '{}' is a symlink",
                config_src.display()
            )));
        }
        Err(err) => {
            return Err(SetupError::workspace_copy(format!(
                "could not open '{}': {err}",
                config_src.display()
            )));
        }
    };

    let meta = src_file.metadata().map_err(|err| {
        SetupError::workspace_copy(format!("could not stat '{}': {err}", config_src.display()))
    })?;
    if !meta.file_type().is_file() {
        return Err(SetupError::workspace_copy(format!(
            "could not copy special file '{}'",
            config_src.display()
        )));
    }
    if ctx
        .protected_inodes
        .matches_independent_metadata(&meta, ctx.deadline)?
    {
        return Err(SetupError::protected_path(format!(
            "'{}' is linked to a protected file",
            config_src.display()
        )));
    }
    if meta.len() > MAX_GIT_CONFIG_SNAPSHOT_BYTES {
        return Err(SetupError::workspace_copy(format!(
            "git config '{}' exceeds the {MAX_GIT_CONFIG_SNAPSHOT_BYTES}-byte snapshot limit",
            config_src.display()
        )));
    }

    let mut snapshot = tempfile::Builder::new()
        .prefix("git-config-snapshot-")
        .tempfile_in(ctx.staging_path)
        .map_err(|err| {
            SetupError::workspace_copy(format!("cannot create git config snapshot: {err}"))
        })?;
    let mut copied: u64 = 0;
    let mut buf = [0u8; 16 * 1024];
    loop {
        budget_left(ctx.deadline)?;
        let n = src_file.read(&mut buf).map_err(|err| {
            SetupError::workspace_copy(format!("could not read '{}': {err}", config_src.display()))
        })?;
        if n == 0 {
            break;
        }
        copied = copied.saturating_add(n as u64);
        if copied > MAX_GIT_CONFIG_SNAPSHOT_BYTES {
            return Err(SetupError::workspace_copy(format!(
                "git config '{}' exceeds the {MAX_GIT_CONFIG_SNAPSHOT_BYTES}-byte snapshot limit",
                config_src.display()
            )));
        }
        snapshot.as_file_mut().write_all(&buf[..n]).map_err(|err| {
            SetupError::workspace_copy(format!(
                "could not write git config snapshot for '{}': {err}",
                config_src.display()
            ))
        })?;
    }
    snapshot.as_file_mut().flush().map_err(|err| {
        SetupError::workspace_copy(format!("could not flush git config snapshot: {err}"))
    })?;

    let listing = git
        .config_list_z(snapshot.path())
        .map_err(SetupError::workspace_copy)?;
    drop(snapshot);

    for item in listing.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let (key_bytes, val_bytes) = match item.iter().position(|&b| b == b'\n') {
            Some(idx) => (&item[..idx], &item[idx + 1..]),
            None => (item, &[][..]),
        };
        let Ok(key) = std::str::from_utf8(key_bytes) else {
            continue;
        };
        if is_allowed_copy_config_key(key) {
            git.config_set(config_dst, key, OsStr::from_bytes(val_bytes))
                .map_err(SetupError::workspace_copy)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_shell_gitconfig(
    path: &Path,
    checkout: &Path,
    git: &HardenedGit,
) -> Result<(), SetupError> {
    fs::write(path, b"").map_err(|err| {
        SetupError::workspace_copy(format!("could not create shell gitconfig: {err}"))
    })?;
    git.config_set(path, "safe.directory", checkout.as_os_str())
        .map_err(SetupError::workspace_copy)?;
    Ok(())
}

fn sh_single_quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for ch in text.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}
