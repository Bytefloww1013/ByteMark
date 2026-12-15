"""Run OpenCode shell commands inside bubblewrap, and decide in prepare whether bash may run at all.

prepare builds everything the shell sandbox needs before OpenCode starts:

- a private copy of the checkout with credential-free git metadata, mounted at the checkout's path;
- the bwrap argument list, checked against the paths the shell must never see;
- the wrapper OpenCode runs as its shell (``<sandbox>/bin/bash``), which never runs bash outside bwrap.

It then runs the wrapper on a smoke command. If that fails, bash is denied for the review.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import time
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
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


class ShellDenial(Enum):
    """Why a review ran without a shell. Every reason gets the same Merge Risk floor."""

    OPERATOR = "operator"  # allow-bash: "false"
    REPO_CONFIG = "repo-config"  # only the harness records this reason
    SANDBOX = "sandbox"  # the sandbox setup or its probe failed


@dataclass(frozen=True)
class ShellState:
    """The run's shell: on when denial is None, otherwise denied for that reason."""

    denial: ShellDenial | None = None

    def __post_init__(self) -> None:
        if self.denial is not None and not isinstance(self.denial, ShellDenial):
            raise TypeError(f"shell denial must be a ShellDenial or None, not {self.denial!r}")

    @property
    def denied(self) -> bool:
        return self.denial is not None


SHELL_ON = ShellState()

# Inside the sandbox: a private HOME on the /tmp tmpfs, and the only variables the shell gets.
SHELL_HOME = "/tmp/bytemark-home"
SHELL_PASSTHROUGH_ENV = ("LANG", "LC_ALL", "TERM", "CI")
DEFAULT_SHELL_PATH = ("/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin")

RUNTIME_DIRS = ("/usr", "/etc")
ROOT_ENTRIES = ("/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32")
DEFAULT_TOOL_CACHE = "/opt/hostedtoolcache"
RUNNER_FILE_COMMAND_VARS = ("GITHUB_ENV", "GITHUB_PATH", "GITHUB_OUTPUT", "GITHUB_STATE", "GITHUB_STEP_SUMMARY")
HOST_IPC_PATHS = ("/run/user", "/var/run/docker.sock", "/run/docker.sock")

# When bash is denied, prepare copies a bounded PR patch here (under the skills dir, which the read tool may open).
REVIEW_PATCH_DIRNAME = "bytemark-review-patch"
REVIEW_PATCH_FILENAME = "pr.diff"
REVIEW_PATCH_MAX_BYTES = 512 * 1024
# The last line of a shared patch that was cut. A git diff line never starts with "[".
REVIEW_PATCH_CUT_MARKER = "[bytemark: the PR patch was truncated here]"

PROBE_MARKER = "bytemark-sandbox-ok"
PROBE_TIMEOUT_SECONDS = 60
APT_TIMEOUT_SECONDS = 600
APPARMOR_USERNS_SYSCTL = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns"
APPARMOR_BWRAP_PROFILE = "/usr/share/apparmor/extra-profiles/bwrap-userns-restrict"

# Config keys the private copy keeps. Everything else (credentials, extraheader, include, hooks, fsmonitor,
# sshCommand, remotes, aliases, filters) is dropped.
COPY_CONFIG_KEY_RE = re.compile(
    r"^(?:core\.(?:repositoryformatversion|filemode|ignorecase|precomposeunicode|symlinks|logallrefupdates)"
    r"|extensions\.(?!worktreeconfig$)[a-z0-9]+)$"
)
SHARED_INDEX_RE = re.compile(r"^sharedindex\.[0-9a-f]{40,64}$")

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
        ["git", *common.GIT_SAFE_FLAGS, *args],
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
    copied_shared: set[str] = set()
    for search_dir in (layout.git_dir, layout.common_dir):
        if not os.path.isdir(search_dir):
            continue
        for entry in sorted(os.listdir(search_dir)):
            if entry in copied_shared or not SHARED_INDEX_RE.match(entry):
                continue
            src = os.path.join(search_dir, entry)
            if os.path.islink(src) or not os.path.isfile(src):
                continue
            shutil.copy2(src, os.path.join(dot_git, entry))
            copied_shared.add(entry)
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


def install_wrapper(action_path: str, paths: SandboxPaths, python: str = sys.executable) -> str:
    """Install the bundled wrapper as <sandbox>/bin/bash, run by the trusted Python in isolated mode.

    Return the SHA-256 of the bytes written, for the config, so the run step can tell this file from any other.
    """
    src = os.path.join(action_path, "opencode-plugins", WRAPPER_SOURCE)
    with open(src, "r", encoding="utf-8") as fh:
        body = fh.read()
    if body.startswith("#!"):
        body = body.split("\n", 1)[1]
    if not os.path.isabs(python) or any(ch.isspace() for ch in python):
        raise SandboxError(f"cannot use '{python}' as the wrapper interpreter")
    data = f"#!{python} -I\n{body}".encode("utf-8")
    os.makedirs(os.path.dirname(paths.wrapper), exist_ok=True)
    with open(paths.wrapper, "wb") as fh:
        fh.write(data)
    os.chmod(paths.wrapper, 0o700)
    return hashlib.sha256(data).hexdigest()


def write_sandbox_config(
    paths: SandboxPaths, bwrap: str, args: Sequence[str], env: Mapping[str, str], *, wrapper_sha256: str = ""
) -> None:
    """Write what the wrapper reads (the bwrap path, its arguments and the shell variables) and the wrapper digest."""
    common.write_json_file(
        paths.config,
        {
            "bwrap": bwrap,
            "args": list(args),
            "env": dict(env),
            "passthrough_env": list(SHELL_PASSTHROUGH_ENV),
            "wrapper_sha256": wrapper_sha256,
        },
        compact=False,
    )


def run_probe(wrapper: str, workspace: str, host_env: Mapping[str, str], run: Runner = subprocess.run) -> tuple[bool, str]:
    """Run the production wrapper on a smoke command; return (ok, detail)."""
    quoted_ws = shlex.quote(workspace)
    command = (
        f"echo {PROBE_MARKER} && git -C {quoted_ws} log -1 --format=%H "
        f"&& git -C {quoted_ws} status --porcelain >/dev/null"
    )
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


RG_PACKAGE = "ripgrep"
RIPGREP_INSTALL_TIMEOUT_SECONDS = 300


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


def _sandbox_mount_roots(env: Mapping[str, str]) -> list[tuple[str, str]]:
    roots = []
    for mount in runtime_mounts(tool_cache_dirs(env)):
        dest = os.path.normpath(mount.dest)
        real_root = _real(mount.dest if mount.op == "symlink" else mount.source)
        roots.append((dest, real_root))
    return roots


def visible_rg_path(env: Mapping[str, str]) -> str | None:
    """Return an executable rg on PATH that the shell sandbox can see."""
    roots = _sandbox_mount_roots(env)
    for entry in common.env_str(env, "PATH").split(os.pathsep):
        if not entry or not os.path.isabs(entry):
            continue
        candidate = os.path.normpath(os.path.join(entry, "rg"))
        if not (os.path.isfile(candidate) and os.access(candidate, os.X_OK)):
            continue
        resolved = _real(candidate)
        for dest, real_root in roots:
            if _is_within(candidate, dest) and _is_within(resolved, real_root):
                return candidate
    return None


def _effective_uid(euid: int | None = None) -> int:
    if euid is not None:
        return euid
    geteuid = getattr(os, "geteuid", None)
    return int(geteuid()) if geteuid is not None else 1


def _apt_command(env: Mapping[str, str], run: Runner, euid: int | None = None) -> list[str] | None:
    if _effective_uid(euid) == 0:
        return ["apt-get"]
    if not can_provision(env, run):
        return None
    return ["sudo", "-n", "apt-get"]


def install_ripgrep(env: Mapping[str, str], run: Runner = subprocess.run, euid: int | None = None) -> bool:
    """Install ripgrep with apt-get within one deadline shared by its apt calls."""
    deadline = time.monotonic() + RIPGREP_INSTALL_TIMEOUT_SECONDS
    prefix = _apt_command(env, run, euid)
    if prefix is None:
        return False
    install = [*prefix, "install", "-y", "-q", "--no-install-recommends", RG_PACKAGE]

    def remaining() -> int | None:
        left = deadline - time.monotonic()
        if left <= 0:
            return None
        return max(1, int(left))

    timeout = remaining()
    if timeout is None:
        return False
    if _quiet_run(run, install, timeout=timeout):
        return True
    timeout = remaining()
    if timeout is not None:
        _quiet_run(run, [*prefix, "update", "-q"], timeout=timeout)
    timeout = remaining()
    if timeout is None:
        return False
    return _quiet_run(run, install, timeout=timeout)


def ensure_ripgrep(env: Mapping[str, str], *, run: Runner = subprocess.run, euid: int | None = None) -> str | None:
    """Return an rg path the shell sandbox can see, installing ripgrep with apt-get when needed."""
    visible = visible_rg_path(env)
    if visible is not None:
        return visible
    install_ripgrep(env, run=run, euid=euid)
    return visible_rg_path(env)


def _usable_rg_outside_checkout(env: Mapping[str, str]) -> str | None:
    """Return the first executable absolute rg on PATH outside GITHUB_WORKSPACE, or None."""
    workspace = common.env_str(env, "GITHUB_WORKSPACE")
    real_workspace = _real(workspace) if workspace else None
    for entry in common.env_str(env, "PATH").split(os.pathsep):
        if not entry or not os.path.isabs(entry):
            continue
        candidate = os.path.normpath(os.path.join(entry, "rg"))
        if not (os.path.isfile(candidate) and os.access(candidate, os.X_OK)):
            continue
        if real_workspace and _is_within(_real(candidate), real_workspace):
            continue
        return candidate
    return None


def main_ensure_rg(
    env: Mapping[str, str] | None = None,
    *,
    run: Runner = subprocess.run,
    euid: int | None = None,
) -> int:
    """CLI entry point for `ensure-rg`: make rg visible to the sandbox or report what is missing."""
    source = os.environ if env is None else env
    path = ensure_ripgrep(source, run=run, euid=euid)
    if path is None:
        usable = _usable_rg_outside_checkout(source)
        if usable is not None:
            common.warn(
                f"Found rg at {usable}, but the sandboxed shell cannot see rg: it is outside the directories "
                "the shell sandbox mounts. The harness grep tool still uses it."
            )
            return 0
        found = shutil.which("rg", path=common.env_str(source, "PATH"))
        hint = ""
        if found:
            hint = f" Found rg at {found}, but it is not an absolute path outside the checkout."
        common.error(
            "ripgrep (rg) is required for engine: harness and could not be installed automatically. "
            "Install ripgrep on the runner or use a GitHub-hosted Ubuntu runner." + hint
        )
        return 1
    print(path)
    try:
        version = subprocess.run(
            [path, "--version"], capture_output=True, text=True, check=False, timeout=30
        )
    except (OSError, subprocess.TimeoutExpired):
        version = None  # quiet-ok: the version line is informational; the rg path check decides
    if version is not None:
        output = version.stdout.strip() or version.stderr.strip()
        if output:
            print(output.splitlines()[0])
    return 0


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
    digest = install_wrapper(action_path, paths, python)
    write_sandbox_config(paths, bwrap, args, shell_env(env, runtime), wrapper_sha256=digest)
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
    engine: str = "opencode",
    run: Runner = subprocess.run,
    bwrap: str | None = None,
    python: str = sys.executable,
) -> tuple[str, str]:
    """Decide the shell mode for prepare, build and probe the sandbox when needed; return (mode, wrapper)."""
    if engine == "harness":
        # The harness always sandboxes its own shell tool and ignores allow-unsandboxed-bash.
        # Provision bubblewrap whenever allow-bash is true, even if allow-unsandboxed-bash was set.
        if allow_bash:
            provision(env, run)
            return MODE_SANDBOX, ""
        return MODE_DENY, ""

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
    denial = None
    if mode == MODE_DENY:
        denial = ShellDenial.OPERATOR if not allow_bash else ShellDenial.SANDBOX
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
    write_state(isolated_home, mode, wrapper, denial)
    return mode, wrapper


def install_deny_wrapper(action_path: str, paths: SandboxPaths, python: str = sys.executable) -> str:
    """Install the wrapper in deny mode: it refuses every command, so no shell runs before OpenCode loads its config."""
    digest = install_wrapper(action_path, paths, python)
    common.write_json_file(paths.config, {"deny": True, "wrapper_sha256": digest}, compact=True)
    return paths.wrapper


def review_patch_path(skills_dir: str) -> str:
    """Return where prepare puts the PR patch for a review that runs without bash."""
    return os.path.join(skills_dir, REVIEW_PATCH_DIRNAME, REVIEW_PATCH_FILENAME)


def share_review_patch(diff_file: str, skills_dir: str, max_bytes: int = REVIEW_PATCH_MAX_BYTES) -> tuple[str, bool]:
    """Copy at most max_bytes of the trusted PR patch where the read tool can open it; return (path, truncated).

    Return ("", False) when there is no patch to share, or when it is empty, and remove any earlier copy. A cut copy
    ends with a REVIEW_PATCH_CUT_MARKER line, after the at most max_bytes of patch it holds.
    """
    dest = review_patch_path(skills_dir)
    data = b""
    if diff_file and os.path.isfile(diff_file):
        with open(diff_file, "rb") as fh:
            data = fh.read(max_bytes + 1)
    if not data:
        if os.path.lexists(dest):
            os.unlink(dest)
        return "", False
    truncated = len(data) > max_bytes
    if truncated:
        data = data[:max_bytes]
        cut = data.rfind(b"\n")
        data = data[: cut + 1] if cut >= 0 else data[: max(max_bytes - 1, 0)] + b"\n"
        data += (
            f"{REVIEW_PATCH_CUT_MARKER} The patch is larger than {max_bytes // 1024} KiB. "
            "The rest of the PR diff is not in this file.\n"
        ).encode()
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    with open(dest, "wb") as fh:
        fh.write(data)
    return dest, truncated


def write_state(isolated_home: str, mode: str, wrapper: str, denial: ShellDenial | None = None) -> None:
    """Record the shell mode for the run step, which passes it to the OpenCode plugin, and why deny mode applies."""
    paths = SandboxPaths.under(isolated_home)
    os.makedirs(paths.root, exist_ok=True)
    state: dict[str, str] = {"mode": mode, "wrapper": wrapper}
    if denial is not None:
        state["denial"] = denial.value
    common.write_json_file(paths.state, state, compact=True)


def _validate_wrapper(paths: SandboxPaths, mode: str, wrapper: str) -> str:
    """Verify the recorded wrapper is the file prepare installed, with a valid shebang and matching config."""
    expected = _normalize(paths.wrapper)
    if not wrapper or _normalize(wrapper) != expected:
        raise SandboxError(
            f"Recorded shell wrapper '{wrapper}' does not match expected path '{paths.wrapper}' for mode '{mode}'."
        )
    if os.path.islink(paths.wrapper) or not os.path.isfile(paths.wrapper) or not os.access(paths.wrapper, os.X_OK):
        raise SandboxError(f"Shell wrapper '{paths.wrapper}' is missing or not executable.")
    try:
        with open(paths.wrapper, "rb") as fh:
            content = fh.read()
    except OSError as exc:
        raise SandboxError(f"Cannot read shell wrapper '{paths.wrapper}': {exc}") from exc
    first_line = content.split(b"\n", 1)[0].decode("utf-8", errors="replace")
    if not first_line.startswith("#!"):
        raise SandboxError(f"Shell wrapper '{paths.wrapper}' does not start with a shebang line.")
    shebang_parts = first_line[2:].strip().split()
    interp = shebang_parts[0] if shebang_parts else ""
    if not interp or not os.path.isabs(interp) or not os.path.isfile(interp) or not os.access(interp, os.X_OK):
        raise SandboxError(f"Shell wrapper '{paths.wrapper}' names an unusable interpreter '{interp}'.")

    if os.path.islink(paths.config) or not os.path.isfile(paths.config):
        raise SandboxError(f"Shell wrapper config '{paths.config}' is missing.")
    try:
        cfg: Any = common.read_json_file(paths.config)
    except (OSError, ValueError) as exc:
        raise SandboxError(f"Shell wrapper config '{paths.config}' is unreadable: {exc}") from exc
    if not isinstance(cfg, dict):
        raise SandboxError(f"Shell wrapper config '{paths.config}' must be a JSON object.")
    if cfg.get("wrapper_sha256") != hashlib.sha256(content).hexdigest():
        raise SandboxError(f"Shell wrapper '{paths.wrapper}' does not match the wrapper prepare installed.")

    if mode == MODE_DENY:
        if cfg.get("deny") is not True:
            raise SandboxError(f"Shell wrapper config '{paths.config}' does not enforce deny mode.")
        return paths.wrapper

    if cfg.get("deny") is True:
        raise SandboxError(f"Shell wrapper config '{paths.config}' is in deny mode, not sandbox mode.")
    bwrap = cfg.get("bwrap")
    args = cfg.get("args")
    env_map = cfg.get("env")
    passthrough = cfg.get("passthrough_env")
    if (
        not isinstance(bwrap, str)
        or not os.path.isabs(bwrap)
        or not os.path.isfile(bwrap)
        or not os.access(bwrap, os.X_OK)
    ):
        raise SandboxError(f"Shell sandbox config '{paths.config}' names an unusable bwrap binary '{bwrap}'.")
    if not isinstance(args, list) or not args or not all(isinstance(a, str) for a in args):
        raise SandboxError(f"Shell sandbox config '{paths.config}' has invalid bwrap arguments.")
    if not isinstance(env_map, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in env_map.items()):
        raise SandboxError(f"Shell sandbox config '{paths.config}' has invalid shell variables.")
    if not isinstance(passthrough, list) or not all(isinstance(k, str) for k in passthrough):
        raise SandboxError(f"Shell sandbox config '{paths.config}' has an invalid passthrough list.")
    return paths.wrapper


def require_shell_state(isolated_home: str) -> tuple[str, str]:
    """Return (mode, wrapper) recorded by prepare, after checking the wrapper OpenCode will run.

    Raise SandboxError when the record is missing or invalid, or when sandbox or deny mode lacks a usable wrapper:
    the run step then refuses to start OpenCode. Only unsandboxed mode, the operator's explicit opt-in, has none.
    """
    mode, wrapper, _ = _read_shell_record(isolated_home)
    return mode, wrapper


def _read_shell_record(isolated_home: str) -> tuple[str, str, object]:
    """Read mode, validated wrapper and the raw denial reason from the same record."""
    paths = SandboxPaths.under(isolated_home)
    if os.path.islink(paths.state) or not os.path.isfile(paths.state):
        raise SandboxError(f"Shell state file '{paths.state}' is missing; refusing to launch OpenCode.")
    try:
        data: Any = common.read_json_file(paths.state)
    except (OSError, ValueError) as exc:
        raise SandboxError(f"Shell state file '{paths.state}' is unreadable ({exc}); refusing to launch OpenCode.") from exc
    if not isinstance(data, dict):
        raise SandboxError(f"Shell state file '{paths.state}' must be a JSON object.")
    mode = data.get("mode")
    wrapper = data.get("wrapper")
    if mode not in SHELL_MODES or not isinstance(wrapper, str):
        raise SandboxError(f"Shell state file '{paths.state}' has an invalid mode or wrapper.")
    if mode == MODE_UNSANDBOXED:
        return MODE_UNSANDBOXED, "", None
    validated = _validate_wrapper(paths, str(mode), wrapper)
    return str(mode), validated, data.get("denial")


def recorded_shell_state(isolated_home: str) -> ShellState:
    """Read the review shell state and require a valid reason in deny mode."""
    mode, _, denial = _read_shell_record(isolated_home)
    if mode != MODE_DENY:
        return SHELL_ON
    try:
        return ShellState(ShellDenial(denial))
    except ValueError as exc:
        path = SandboxPaths.under(isolated_home).state
        raise SandboxError(f"Shell state file '{path}' records deny mode without a valid reason.") from exc
