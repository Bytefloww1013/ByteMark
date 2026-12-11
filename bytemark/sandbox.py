"""Run OpenCode shell commands inside bubblewrap, and decide in prepare whether bash may run at all.

prepare builds everything the shell sandbox needs before OpenCode starts:

- a private copy of the checkout with credential-free git metadata, mounted at the checkout's path;
- the bwrap argument list, checked against the paths the shell must never see;
- the wrapper OpenCode runs as its shell (``<sandbox>/bin/bash``), which never runs bash outside bwrap.

It then runs the wrapper on a smoke command. If that fails, bash is denied for the review.
"""

from __future__ import annotations

import json
import os
import re
import shlex
import shutil
import subprocess
import sys
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass
from typing import Any

from bytemark import common

BWRAP = "/usr/bin/bwrap"
SANDBOX_DIRNAME = "bytemark-sandbox"
STATE_FILENAME = "shell-mode.json"
CONFIG_FILENAME = "sandbox.json"
WRAPPER_SOURCE = "bytemark-shell-sandbox.py"
WRAPPER_NAME = "bash"  # OpenCode picks the bash dialect and `-c <command>` from the basename (select.ts:173-179).

MODE_SANDBOX = "sandbox"
MODE_DENY = "deny"
MODE_UNSANDBOXED = "unsandboxed"
SHELL_MODES = (MODE_SANDBOX, MODE_DENY, MODE_UNSANDBOXED)

# Inside the sandbox: a private HOME on the /tmp tmpfs, and the only variables the shell gets.
SHELL_HOME = "/tmp/bytemark-home"
SHELL_PASSTHROUGH_ENV = ("LANG", "LC_ALL", "TERM", "CI")
DEFAULT_SHELL_PATH = ("/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin")

RUNTIME_DIRS = ("/usr", "/etc")
ROOT_ENTRIES = ("/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32")
DEFAULT_TOOL_CACHE = "/opt/hostedtoolcache"
RUNNER_FILE_COMMAND_VARS = ("GITHUB_ENV", "GITHUB_PATH", "GITHUB_OUTPUT", "GITHUB_STATE", "GITHUB_STEP_SUMMARY")
HOST_IPC_PATHS = ("/run/user", "/var/run/docker.sock", "/run/docker.sock")

PROBE_MARKER = "bytemark-sandbox-ok"
PROBE_TIMEOUT_SECONDS = 60
APT_TIMEOUT_SECONDS = 600
APPARMOR_USERNS_SYSCTL = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns"
APPARMOR_BWRAP_PROFILE = "/usr/share/apparmor/extra-profiles/bwrap-userns-restrict"

GIT_SAFE_FLAGS = ("-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false")
# Config keys the private copy keeps. Everything else (credentials, extraheader, include, hooks, fsmonitor,
# sshCommand, remotes, aliases, filters) is dropped.
COPY_CONFIG_KEY_RE = re.compile(
    r"^(?:core\.(?:repositoryformatversion|filemode|ignorecase|precomposeunicode|symlinks|logallrefupdates)"
    r"|extensions\.(?!worktreeconfig$)[a-z0-9]+)$"
)

Runner = Callable[..., "subprocess.CompletedProcess[Any]"]


class SandboxError(RuntimeError):
    """The shell sandbox cannot be set up safely; prepare denies bash instead."""


@dataclass(frozen=True)
class Mount:
    """One bwrap mount: op is ro-bind, bind or symlink; for symlink, source is the link target."""

    op: str
    source: str
    dest: str


@dataclass(frozen=True)
class GitLayout:
    """Absolute git paths of a checkout, resolved by trusted git before OpenCode runs."""

    toplevel: str
    git_dir: str
    common_dir: str


@dataclass(frozen=True)
class SandboxPaths:
    """Where prepare puts the sandbox files, all inside the isolated home."""

    root: str
    wrapper: str
    config: str
    state: str
    gitconfig: str
    workspace_copy: str

    @classmethod
    def under(cls, isolated_home: str) -> "SandboxPaths":
        root = os.path.join(isolated_home, SANDBOX_DIRNAME)
        return cls(
            root=root,
            wrapper=os.path.join(root, "bin", WRAPPER_NAME),
            config=os.path.join(root, CONFIG_FILENAME),
            state=os.path.join(root, STATE_FILENAME),
            gitconfig=os.path.join(root, "gitconfig"),
            workspace_copy=os.path.join(root, "workspace"),
        )


# ---------------------------------------------------------------------------
# Path checks


def _real(path: str) -> str:
    return os.path.realpath(path)


def _is_within(path: str, root: str) -> bool:
    """Return True when path equals root or lies under it (both already resolved)."""
    if root == os.sep:
        return True
    return path == root or path.startswith(root.rstrip(os.sep) + os.sep)


def protected_paths(env: Mapping[str, str], isolated_home: str, workspace: str, layout: GitLayout | None) -> list[str]:
    """Return the host paths the shell must never see, resolved."""
    paths = [isolated_home, workspace, *HOST_IPC_PATHS]
    for key in ("RUNNER_TEMP", "HOME", *RUNNER_FILE_COMMAND_VARS):
        value = common.env_str(env, key)
        if value:
            paths.append(value)
    if layout is not None:
        paths.extend((layout.git_dir, layout.common_dir))
    seen: list[str] = []
    for path in paths:
        resolved = _real(path)
        if resolved not in seen:
            seen.append(resolved)
    return seen


def check_mount_sources(mounts: Iterable[Mount], protected: Sequence[str], approved: Iterable[str]) -> None:
    """Reject a mount whose source would show the shell a protected path.

    A source may not equal or contain a protected path. A source inside a protected path is allowed only when it
    is one of the approved ByteMark-owned paths (the workspace copy, the skills dir, the shell gitconfig).
    """
    approved_real = {_real(path) for path in approved}
    for mount in mounts:
        if mount.op == "symlink":
            continue
        source = _real(mount.source)
        for prot in protected:
            if _is_within(prot, source):
                raise SandboxError(f"mount source '{mount.source}' would expose '{prot}'")
            if _is_within(source, prot) and source not in approved_real:
                raise SandboxError(f"mount source '{mount.source}' is inside '{prot}'")


def check_workspace_holds_no_protected_path(workspace: str, protected: Sequence[str], layout: GitLayout | None) -> None:
    """Reject a checkout that contains a protected path, because the private copy would carry it into the shell."""
    ws = _real(workspace)
    skip = {ws}
    if layout is not None:
        skip.update({_real(layout.git_dir), _real(layout.common_dir)})
    top_git = os.path.join(ws, ".git")
    for prot in protected:
        if prot in skip or _is_within(prot, top_git):
            continue
        if _is_within(prot, ws):
            raise SandboxError(f"the checkout '{workspace}' contains '{prot}'")


# ---------------------------------------------------------------------------
# Mounts, arguments and environment


def runtime_mounts(tool_dirs: Iterable[str] = ()) -> list[Mount]:
    """Return read-only mounts for the host runtime, following how this host lays out /bin and /lib*."""
    mounts: list[Mount] = []
    for directory in RUNTIME_DIRS:
        if os.path.isdir(directory):
            mounts.append(Mount("ro-bind", directory, directory))
    for entry in ROOT_ENTRIES:
        if os.path.islink(entry):
            mounts.append(Mount("symlink", os.readlink(entry), entry))
        elif os.path.isdir(entry):
            mounts.append(Mount("ro-bind", entry, entry))
    for directory in tool_dirs:
        if directory and os.path.isdir(directory):
            mounts.append(Mount("ro-bind", directory, directory))
    return mounts


def tool_cache_dirs(env: Mapping[str, str]) -> list[str]:
    """Return the runner's tool cache (setup-python, setup-node and similar install there)."""
    return [common.env_str(env, "RUNNER_TOOL_CACHE") or DEFAULT_TOOL_CACHE]


def build_bwrap_args(
    runtime: Sequence[Mount],
    *,
    workspace: str,
    workspace_copy: str,
    skills_dir: str,
    gitconfig: str,
) -> list[str]:
    """Return bwrap arguments: new namespaces, an empty root, and only the listed mounts.

    bwrap applies mounts in argument order, so the tmpfs mounts come before the binds that may sit under them.
    """
    args = [
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-net",
        "--unshare-uts",
        "--die-with-parent",
        "--new-session",
    ]
    for mount in runtime:
        if mount.op == "symlink":
            args.extend(["--symlink", mount.source, mount.dest])
        else:
            args.extend([f"--{mount.op}", mount.source, mount.dest])
    args.extend(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/run"])
    args.extend(["--dir", SHELL_HOME, "--ro-bind", gitconfig, f"{SHELL_HOME}/.gitconfig"])
    args.extend(["--ro-bind", skills_dir, skills_dir])
    args.extend(["--bind", workspace_copy, workspace])
    return args


def shell_path(host_path: str, runtime: Sequence[Mount]) -> str:
    """Keep the PATH entries that exist inside the sandbox; fall back to the standard system dirs."""
    roots = [_real(m.source) for m in runtime if m.op != "symlink"]
    links = {m.dest for m in runtime if m.op == "symlink"}
    kept: list[str] = []
    for entry in host_path.split(os.pathsep):
        if not entry or not os.path.isabs(entry) or entry in kept:
            continue
        if entry in links or any(_is_within(_real(entry), root) for root in roots):
            kept.append(entry)
    for entry in DEFAULT_SHELL_PATH:
        if entry not in kept:
            kept.append(entry)
    return os.pathsep.join(kept)


def shell_env(host_env: Mapping[str, str], runtime: Sequence[Mount]) -> dict[str, str]:
    """Return the variables the wrapper sets; it adds only LANG, LC_ALL, TERM and CI from the command env."""
    user = common.env_str(host_env, "USER") or common.env_str(host_env, "LOGNAME") or "runner"
    return {
        "PATH": shell_path(common.env_str(host_env, "PATH"), runtime),
        "HOME": SHELL_HOME,
        "TMPDIR": "/tmp",
        "USER": user,
        "GIT_CONFIG_NOSYSTEM": "1",
    }


# ---------------------------------------------------------------------------
# Private workspace copy


def _git(args: Sequence[str], env: Mapping[str, str], run: Runner) -> str:
    res = run(
        ["git", *GIT_SAFE_FLAGS, *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=common.trusted_git_env(env),
        check=False,
    )
    if res.returncode != 0:
        detail = common.format_stderr_detail(res.stderr)
        raise SandboxError(f"git {' '.join(args[:3])} failed (exit {res.returncode}{detail})")
    return str(res.stdout)


def resolve_git_layout(workspace: str, env: Mapping[str, str], run: Runner = subprocess.run) -> GitLayout:
    """Resolve the gitfile, git dir and common dir (linked worktrees keep them apart)."""
    out = _git(
        ["-C", workspace, "rev-parse", "--path-format=absolute", "--show-toplevel", "--git-dir", "--git-common-dir"],
        env,
        run,
    )
    lines = [line for line in out.splitlines() if line]
    if len(lines) != 3:
        raise SandboxError(f"could not resolve the git layout of '{workspace}'")
    layout = GitLayout(toplevel=lines[0], git_dir=lines[1], common_dir=lines[2])
    if _real(layout.toplevel) != _real(workspace):
        raise SandboxError(f"'{workspace}' is not the top of its git checkout ('{layout.toplevel}')")
    return layout


def _copy_git_metadata(layout: GitLayout, dot_git: str, env: Mapping[str, str], run: Runner) -> None:
    common_dir = layout.common_dir
    alternates = os.path.join(common_dir, "objects", "info", "alternates")
    if os.path.isfile(alternates) and os.path.getsize(alternates) > 0:
        raise SandboxError("the checkout borrows objects through objects/info/alternates, which the copy cannot map")
    os.makedirs(dot_git)
    for name in ("objects", "refs", "reftable"):
        src = os.path.join(common_dir, name)
        if os.path.isdir(src):
            shutil.copytree(src, os.path.join(dot_git, name), symlinks=True)
    for name in ("packed-refs", "shallow"):
        src = os.path.join(common_dir, name)
        if os.path.isfile(src):
            shutil.copy2(src, os.path.join(dot_git, name))
    for name in ("HEAD", "index"):
        src = os.path.join(layout.git_dir, name)
        if os.path.isfile(src):
            shutil.copy2(src, os.path.join(dot_git, name))
    os.makedirs(os.path.join(dot_git, "refs"), exist_ok=True)

    listing = _git(["config", "--file", os.path.join(common_dir, "config"), "--list", "-z"], env, run)
    config_path = os.path.join(dot_git, "config")
    with open(config_path, "w", encoding="utf-8"):
        pass
    for item in listing.split("\0"):
        key, _, value = item.partition("\n")
        if key and COPY_CONFIG_KEY_RE.match(key.lower()):
            _git(["config", "--file", config_path, key, value], env, run)
    _git(["config", "--file", config_path, "core.bare", "false"], env, run)


def make_workspace_copy(
    workspace: str, dest: str, layout: GitLayout, env: Mapping[str, str], run: Runner = subprocess.run
) -> None:
    """Copy the working tree (symlinks kept as links) and a credential-free git dir to dest."""
    if os.path.lexists(dest):
        shutil.rmtree(dest)
    root = _normalize(workspace)

    def _ignore(directory: str, names: list[str]) -> list[str]:
        # Only the checkout's own .git (a dir, or a gitfile in a linked worktree) is replaced.
        return [".git"] if _normalize(directory) == root and ".git" in names else []

    try:
        shutil.copytree(workspace, dest, symlinks=True, ignore=_ignore)
        _copy_git_metadata(layout, os.path.join(dest, ".git"), env, run)
    except (OSError, shutil.Error) as exc:
        raise SandboxError(f"could not copy the checkout: {exc}") from exc


def _normalize(path: str) -> str:
    return os.path.normpath(os.path.abspath(path))


def write_shell_gitconfig(path: str, workspace: str, env: Mapping[str, str], run: Runner = subprocess.run) -> None:
    """Write the shell's global git config: only a safe.directory entry for the exact checkout path."""
    with open(path, "w", encoding="utf-8"):
        pass
    _git(["config", "--file", path, "safe.directory", workspace], env, run)


# ---------------------------------------------------------------------------
# Wrapper, probe and provisioning


def install_wrapper(action_path: str, paths: SandboxPaths, python: str = sys.executable) -> None:
    """Install the bundled wrapper as <sandbox>/bin/bash, run by the trusted Python in isolated mode."""
    src = os.path.join(action_path, "opencode-plugins", WRAPPER_SOURCE)
    with open(src, "r", encoding="utf-8") as fh:
        body = fh.read()
    if body.startswith("#!"):
        body = body.split("\n", 1)[1]
    if not os.path.isabs(python) or any(ch.isspace() for ch in python):
        raise SandboxError(f"cannot use '{python}' as the wrapper interpreter")
    os.makedirs(os.path.dirname(paths.wrapper), exist_ok=True)
    with open(paths.wrapper, "w", encoding="utf-8") as fh:
        fh.write(f"#!{python} -I\n{body}")
    os.chmod(paths.wrapper, 0o700)


def write_sandbox_config(paths: SandboxPaths, bwrap: str, args: Sequence[str], env: Mapping[str, str]) -> None:
    """Write what the wrapper reads: the bwrap path, its arguments and the shell variables."""
    common.write_json_file(
        paths.config,
        {"bwrap": bwrap, "args": list(args), "env": dict(env), "passthrough_env": list(SHELL_PASSTHROUGH_ENV)},
        compact=False,
    )


def run_probe(wrapper: str, workspace: str, host_env: Mapping[str, str], run: Runner = subprocess.run) -> tuple[bool, str]:
    """Run the production wrapper on a smoke command; return (ok, detail)."""
    command = f"echo {PROBE_MARKER} && git -C {shlex.quote(workspace)} log -1 --format=%H"
    try:
        res = run(
            [wrapper, "-c", command],
            cwd=workspace,
            env={"PATH": common.env_str(host_env, "PATH") or os.defpath, "TERM": "dumb"},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=PROBE_TIMEOUT_SECONDS,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:  # quiet-ok: the caller warns with this detail
        return False, f"the smoke command did not finish ({exc})"
    lines = str(res.stdout).splitlines()
    if res.returncode == 0 and len(lines) >= 2 and lines[0] == PROBE_MARKER and re.fullmatch(r"[0-9a-f]{40,64}", lines[1]):
        return True, ""
    detail = common.format_stderr_detail(res.stderr) or f": stdout {str(res.stdout)[:120]!r}"
    return False, f"the smoke command failed (exit {res.returncode}{detail})"


def _quiet_run(run: Runner, cmd: Sequence[str], timeout: int = APT_TIMEOUT_SECONDS) -> bool:
    try:
        res = run(
            list(cmd),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            env={"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "DEBIAN_FRONTEND": "noninteractive"},
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False  # quiet-ok: provisioning is best effort; the probe decides
    return res.returncode == 0


def can_provision(env: Mapping[str, str], run: Runner = subprocess.run) -> bool:
    """Provision only on GitHub-hosted runners with passwordless sudo; self-hosted runners are probed only."""
    if common.env_str(env, "RUNNER_ENVIRONMENT") != "github-hosted":
        return False
    return _quiet_run(run, ["sudo", "-n", "true"], timeout=30)


def install_bubblewrap(run: Runner = subprocess.run, bwrap: str | None = None) -> bool:
    """Install the distribution bubblewrap package at /usr/bin/bwrap (AppArmor gates userns by that path)."""
    bwrap = bwrap or BWRAP
    if os.access(bwrap, os.X_OK):
        return True
    common.notice("Installing bubblewrap for the shell sandbox.")
    install = ["sudo", "-n", "apt-get", "install", "-y", "-q", "--no-install-recommends", "bubblewrap"]
    if not _quiet_run(run, install):
        _quiet_run(run, ["sudo", "-n", "apt-get", "update", "-q"])
        _quiet_run(run, install)
    return os.access(bwrap, os.X_OK)


def load_bwrap_apparmor_profile(
    run: Runner = subprocess.run,
    sysctl_path: str = APPARMOR_USERNS_SYSCTL,
    profile: str = APPARMOR_BWRAP_PROFILE,
) -> bool:
    """On Ubuntu 24.04, load the packaged bwrap-userns-restrict profile when user namespaces are restricted.

    The sysctl and the bwrap binary's mode stay as they are.
    """
    try:
        with open(sysctl_path, "r", encoding="utf-8") as fh:
            restricted = fh.read().strip() == "1"
    except OSError:
        return False  # quiet-ok: no AppArmor userns restriction on this kernel
    if not restricted:
        return False
    if not os.path.isfile(profile):
        _quiet_run(run, ["sudo", "-n", "apt-get", "install", "-y", "-q", "--no-install-recommends", "apparmor-profiles"])
    if not os.path.isfile(profile):
        return False
    common.notice(f"Loading the AppArmor profile {profile} for bubblewrap.")
    return _quiet_run(run, ["sudo", "-n", "apparmor_parser", "-r", profile], timeout=60)


def provision(env: Mapping[str, str], run: Runner = subprocess.run) -> bool:
    """Install bubblewrap and its AppArmor profile when allowed; return True when provisioning ran."""
    if not can_provision(env, run):
        return False
    install_bubblewrap(run)
    load_bwrap_apparmor_profile(run)
    return True


# ---------------------------------------------------------------------------
# prepare entry point


def decide_mode(allow_bash: bool, allow_unsandboxed: bool, sandbox_ready: Callable[[], tuple[bool, str]]) -> tuple[str, str]:
    """Return (mode, reason). allow-bash false always wins; the opt-in skips the sandbox; otherwise fail closed."""
    if not allow_bash:
        return MODE_DENY, ""
    if allow_unsandboxed:
        return MODE_UNSANDBOXED, ""
    ok, reason = sandbox_ready()
    return (MODE_SANDBOX, "") if ok else (MODE_DENY, reason)


def build_sandbox(
    action_path: str,
    isolated_home: str,
    skills_dir: str,
    workspace: str,
    env: Mapping[str, str],
    *,
    run: Runner = subprocess.run,
    bwrap: str | None = None,
    python: str = sys.executable,
) -> SandboxPaths:
    """Create the workspace copy, the checked bwrap arguments and the wrapper. Raise SandboxError if unsafe."""
    bwrap = bwrap or BWRAP
    if not workspace or not os.path.isdir(workspace):
        raise SandboxError(f"the checkout '{workspace}' does not exist")
    if not os.access(bwrap, os.X_OK):
        raise SandboxError(f"bubblewrap is not installed at {bwrap}")
    paths = SandboxPaths.under(isolated_home)
    layout = resolve_git_layout(workspace, env, run)
    protected = protected_paths(env, isolated_home, workspace, layout)
    check_workspace_holds_no_protected_path(workspace, protected, layout)
    if _is_within(_real(isolated_home), _real(workspace)):
        raise SandboxError("the isolated home is inside the checkout")

    runtime = []
    for mount in runtime_mounts(tool_cache_dirs(env)):
        try:
            check_mount_sources([mount], protected, ())
        except SandboxError as exc:
            if mount.source in RUNTIME_DIRS or mount.dest in ROOT_ENTRIES:
                raise
            common.warn(f"Leaving {mount.source} out of the shell sandbox: {exc}.")
            continue
        runtime.append(mount)

    os.makedirs(paths.root, exist_ok=True)
    make_workspace_copy(workspace, paths.workspace_copy, layout, env, run)
    write_shell_gitconfig(paths.gitconfig, workspace, env, run)
    approved = (paths.workspace_copy, skills_dir, paths.gitconfig)
    args = build_bwrap_args(
        runtime,
        workspace=workspace,
        workspace_copy=paths.workspace_copy,
        skills_dir=skills_dir,
        gitconfig=paths.gitconfig,
    )
    check_mount_sources(
        [
            *runtime,
            Mount("ro-bind", paths.gitconfig, f"{SHELL_HOME}/.gitconfig"),
            Mount("ro-bind", skills_dir, skills_dir),
            Mount("bind", paths.workspace_copy, workspace),
        ],
        protected,
        approved,
    )
    write_sandbox_config(paths, bwrap, args, shell_env(env, runtime))
    install_wrapper(action_path, paths, python)
    return paths


def setup_shell(
    action_path: str,
    isolated_home: str,
    skills_dir: str,
    workspace: str,
    env: Mapping[str, str],
    *,
    allow_bash: bool,
    allow_unsandboxed: bool,
    run: Runner = subprocess.run,
    bwrap: str | None = None,
    python: str = sys.executable,
) -> tuple[str, str]:
    """Decide the shell mode for prepare, build and probe the sandbox when needed; return (mode, wrapper)."""
    paths = SandboxPaths.under(isolated_home)

    def sandbox_ready() -> tuple[bool, str]:
        provisioned = provision(env, run)
        try:
            build_sandbox(action_path, isolated_home, skills_dir, workspace, env, run=run, bwrap=bwrap, python=python)
        except (SandboxError, OSError) as exc:  # quiet-ok: setup_shell warns with this reason
            return False, str(exc)
        ok, detail = run_probe(paths.wrapper, workspace, env, run)
        if not ok and provisioned and load_bwrap_apparmor_profile(run):
            ok, detail = run_probe(paths.wrapper, workspace, env, run)
        return ok, detail

    mode, reason = decide_mode(allow_bash, allow_unsandboxed, sandbox_ready)
    if mode == MODE_UNSANDBOXED:
        common.warn(
            "allow-unsandboxed-bash is enabled. OpenCode shell commands run without the sandbox and can read the "
            "provider API keys of their parent processes."
        )
    elif mode == MODE_DENY and reason:
        common.warn(
            f"Bash is denied for this review because the shell sandbox could not start: {reason}. "
            'Set allow-unsandboxed-bash: "true" to run bash without the sandbox, as before.'
        )
    wrapper = paths.wrapper if mode == MODE_SANDBOX else ""
    if mode != MODE_SANDBOX and os.path.isdir(paths.root):
        shutil.rmtree(paths.root, ignore_errors=True)
    if mode == MODE_DENY:
        wrapper = install_deny_wrapper(action_path, paths, python)
    write_state(isolated_home, mode, wrapper)
    return mode, wrapper


def install_deny_wrapper(action_path: str, paths: SandboxPaths, python: str = sys.executable) -> str:
    """Install the wrapper in deny mode: it refuses every command, so no shell runs before OpenCode loads its config."""
    try:
        install_wrapper(action_path, paths, python)
        common.write_json_file(paths.config, {"deny": True}, compact=True)
    except (OSError, SandboxError) as exc:
        common.warn(
            f"Could not install the shell deny wrapper ({exc}). The bash deny rules apply once OpenCode has loaded "
            "its config, but a shell command sent before then can still run."
        )
        return ""
    return paths.wrapper


def write_state(isolated_home: str, mode: str, wrapper: str) -> None:
    """Record the shell mode for the run step, which passes it to the OpenCode plugin."""
    paths = SandboxPaths.under(isolated_home)
    os.makedirs(paths.root, exist_ok=True)
    common.write_json_file(paths.state, {"mode": mode, "wrapper": wrapper}, compact=True)


def read_state(isolated_home: str) -> tuple[str, str]:
    """Return (mode, wrapper) recorded by prepare. A missing or unreadable record means deny."""
    try:
        data: Any = common.read_json_file(SandboxPaths.under(isolated_home).state)
    except (OSError, ValueError):
        return MODE_DENY, ""  # quiet-ok: fail closed; the plugin refuses every shell
    mode = data.get("mode") if isinstance(data, dict) else None
    wrapper = data.get("wrapper") if isinstance(data, dict) else None
    if mode not in SHELL_MODES or not isinstance(wrapper, str):
        return MODE_DENY, ""
    if mode == MODE_SANDBOX and not wrapper:
        return MODE_DENY, ""
    if mode == MODE_UNSANDBOXED:
        wrapper = ""
    return str(mode), wrapper
