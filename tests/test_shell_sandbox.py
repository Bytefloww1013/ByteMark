"""Tests for the bubblewrap shell sandbox (issue #34).

The unit tests run anywhere: they cover the bwrap arguments, the mount path checks, the shell env allowlist,
the wrapper with a fake bwrap, the prepare decision table, the OpenCode config and env, the plugin hook, the
private workspace copy, and the trusted diff.

TestLiveShellSandbox needs BYTEMARK_OPENCODE_BIN. Its sandbox proof needs a working /usr/bin/bwrap; with
BYTEMARK_REQUIRE_SANDBOX=1 (the CI live job) a sandbox that cannot start fails the test instead of skipping it.
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from collections.abc import Iterator
from contextlib import contextmanager, redirect_stderr, redirect_stdout
from pathlib import Path
from typing import Any
from unittest import mock

from bytemark import common, post_review, prepare_config, run_opencode, sandbox
from tests.stub_provider import FINAL_TEXT, StubProvider, tool_result_text

REPO_ROOT = Path(__file__).resolve().parents[1]
PLUGIN_FILE = REPO_ROOT / "opencode-plugins" / "bytemark-scrub-env.js"
WRAPPER_FILE = REPO_ROOT / "opencode-plugins" / sandbox.WRAPPER_SOURCE
WALKER_FILE = Path(__file__).resolve().parent / "sandbox_probe_walk.py"
GIT_ENV = {
    "PATH": os.environ.get("PATH", ""),
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_AUTHOR_NAME": "t",
    "GIT_AUTHOR_EMAIL": "t@example.invalid",
    "GIT_COMMITTER_NAME": "t",
    "GIT_COMMITTER_EMAIL": "t@example.invalid",
}
SAMPLE_ROUTE = {"skills": [], "agent": "", "model_chain": ["anthropic/x"], "base_ref": "main"}


def _git(*args: str, cwd: Path | None = None) -> str:
    res = subprocess.run(
        ["git", *args], cwd=cwd, env=GIT_ENV, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=False
    )
    if res.returncode != 0:
        raise AssertionError(f"git {' '.join(args)} failed: {res.stderr}")
    return res.stdout.strip()


def make_repo(path: Path) -> tuple[str, str]:
    """Create a repo with origin/main at a base commit and HEAD one commit ahead; return (base, head)."""
    path.mkdir(parents=True)
    _git("init", "-q", "-b", "main", str(path))
    (path / "app.py").write_text("x = 1\n", encoding="utf-8")
    _git("add", "app.py", cwd=path)
    _git("commit", "-qm", "base", cwd=path)
    base = _git("rev-parse", "HEAD", cwd=path)
    _git("update-ref", "refs/remotes/origin/main", base, cwd=path)
    _git("checkout", "-q", "-b", "feature", cwd=path)
    (path / "app.py").write_text("x = 2\n", encoding="utf-8")
    _git("commit", "-qam", "head", cwd=path)
    return base, _git("rev-parse", "HEAD", cwd=path)


def write_fake_bwrap(path: Path, log: Path) -> None:
    """A stand-in for bwrap: records argv and env, then runs the command after `--` in the --chdir dir."""
    path.write_text(
        f"""#!{sys.executable} -I
import json, os, sys
argv = sys.argv[1:]
with open({str(log)!r}, "a", encoding="utf-8") as fh:
    fh.write(json.dumps({{"argv": argv, "env": dict(os.environ)}}) + "\\n")
cmd = argv[argv.index("--") + 1:]
if "--chdir" in argv:
    os.chdir(argv[argv.index("--chdir") + 1])
os.execv(cmd[0], cmd)
""",
        encoding="utf-8",
    )
    path.chmod(0o755)


@contextmanager
def quiet() -> Iterator[io.StringIO]:
    buf = io.StringIO()
    with redirect_stdout(buf), redirect_stderr(buf):
        yield buf


def _runtime() -> list[sandbox.Mount]:
    return [
        sandbox.Mount("ro-bind", "/usr", "/usr"),
        sandbox.Mount("symlink", "usr/bin", "/bin"),
        sandbox.Mount("ro-bind", "/etc", "/etc"),
    ]


class TestBwrapArgs(unittest.TestCase):
    def test_args_use_new_namespaces_an_empty_root_and_ordered_mounts(self) -> None:
        args = sandbox.build_bwrap_args(
            _runtime(),
            workspace="/tmp/ws",
            workspace_copy="/rt/iso/bytemark-sandbox/workspace",
            skills_dir="/rt/iso/.config/opencode/skills",
            gitconfig="/rt/iso/bytemark-sandbox/gitconfig",
        )
        for flag in (
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-net",
            "--unshare-uts",
            "--die-with-parent",
            "--new-session",
        ):
            self.assertIn(flag, args)
        joined = " ".join(args)
        self.assertNotIn("--ro-bind / /", joined)
        self.assertNotIn("--bind / /", joined)
        self.assertIn("--symlink usr/bin /bin", joined)
        self.assertIn("--proc /proc --dev /dev --tmpfs /tmp --tmpfs /run", joined)
        self.assertIn(f"--ro-bind /rt/iso/bytemark-sandbox/gitconfig {sandbox.SHELL_HOME}/.gitconfig", joined)
        self.assertIn("--ro-bind /rt/iso/.config/opencode/skills /rt/iso/.config/opencode/skills", joined)
        # The workspace copy is mounted at the checkout path, after the /tmp tmpfs that could cover it.
        self.assertIn("--bind /rt/iso/bytemark-sandbox/workspace /tmp/ws", joined)
        self.assertLess(joined.index("--tmpfs /tmp"), joined.index("--bind /rt/iso/bytemark-sandbox/workspace"))
        self.assertLess(joined.index("--tmpfs /tmp"), joined.index(f"--dir {sandbox.SHELL_HOME}"))

    def test_runtime_mounts_follow_host_layout(self) -> None:
        mounts = sandbox.runtime_mounts([])
        by_dest = {m.dest: m for m in mounts}
        self.assertEqual(by_dest["/usr"].op, "ro-bind")
        for entry in ("/bin", "/lib"):
            if os.path.islink(entry):
                self.assertEqual(by_dest[entry], sandbox.Mount("symlink", os.readlink(entry), entry))
            elif os.path.isdir(entry):
                self.assertEqual(by_dest[entry].op, "ro-bind")
        self.assertFalse(any(m.dest in ("/", "/home", "/run", "/tmp", "/var") for m in mounts))


class TestMountPathChecks(unittest.TestCase):
    ENV = {
        "RUNNER_TEMP": "/srv/ci-user/work/_temp",
        "HOME": "/srv/ci-user",
        "GITHUB_ENV": "/srv/ci-user/work/_temp/_runner_file_commands/set_env_x",
    }
    ISO = "/srv/ci-user/work/_temp/opencode-home.x"
    WS = "/srv/ci-user/work/repo/repo"

    def protected(self) -> list[str]:
        return sandbox.protected_paths(self.ENV, self.ISO, self.WS, None)

    def test_protected_paths_cover_runner_state(self) -> None:
        prot = self.protected()
        for path in (
            "/srv/ci-user/work/_temp",
            "/srv/ci-user",
            self.ISO,
            self.WS,
            "/run/user",
            "/var/run/docker.sock",
            self.ENV["GITHUB_ENV"],
        ):
            self.assertIn(os.path.realpath(path), prot)

    def test_rejects_sources_that_expose_or_sit_in_protected_paths(self) -> None:
        prot = self.protected()
        for source in (
            "/",
            "/srv",
            "/srv/ci-user",
            "/srv/ci-user/work",
            "/srv/ci-user/work/_temp",
            f"{self.ISO}/.local/state/opencode",
            f"{self.ISO}/.local/share/opencode",
            "/run",
            "/run/user/1001",
            self.WS,
            "/srv/ci-user/.cargo",
        ):
            with self.subTest(source=source), self.assertRaises(sandbox.SandboxError):
                sandbox.check_mount_sources([sandbox.Mount("ro-bind", source, source)], prot, ())

    def test_allows_runtime_and_approved_bytemark_paths(self) -> None:
        prot = self.protected()
        skills = f"{self.ISO}/.config/opencode/skills"
        copy = f"{self.ISO}/bytemark-sandbox/workspace"
        sandbox.check_mount_sources(
            [
                sandbox.Mount("ro-bind", "/usr", "/usr"),
                sandbox.Mount("ro-bind", "/opt/hostedtoolcache", "/opt/hostedtoolcache"),
                sandbox.Mount("symlink", "usr/bin", "/bin"),
                sandbox.Mount("ro-bind", skills, skills),
                sandbox.Mount("bind", copy, self.WS),
            ],
            prot,
            (skills, copy),
        )

    def test_rejects_checkout_that_holds_runner_temp(self) -> None:
        env = {"RUNNER_TEMP": f"{self.WS}/_temp", "HOME": "/srv/ci-user"}
        prot = sandbox.protected_paths(env, f"{self.WS}/_temp/iso", self.WS, None)
        with self.assertRaises(sandbox.SandboxError):
            sandbox.check_workspace_holds_no_protected_path(self.WS, prot, None)
        layout = sandbox.GitLayout(self.WS, f"{self.WS}/.git", f"{self.WS}/.git")
        ok_prot = sandbox.protected_paths(self.ENV, self.ISO, self.WS, layout)
        sandbox.check_workspace_holds_no_protected_path(self.WS, ok_prot, layout)


class TestShellEnv(unittest.TestCase):
    def test_shell_env_is_an_allowlist_with_bytemark_values(self) -> None:
        host = {
            "PATH": "/srv/ci-user/.cargo/bin:/usr/local/bin:/opt/hostedtoolcache/node/20/x64/bin:/usr/bin:relative",
            "HOME": "/srv/ci-user",
            "USER": "runner",
            "ANTHROPIC_API_KEY": "sk-secret",
            "GITHUB_ENV": "/x",
            "LD_PRELOAD": "/evil.so",
        }
        runtime = [*_runtime(), sandbox.Mount("ro-bind", "/opt/hostedtoolcache", "/opt/hostedtoolcache")]
        env = sandbox.shell_env(host, runtime)
        self.assertEqual(set(env), {"PATH", "HOME", "TMPDIR", "USER", "GIT_CONFIG_NOSYSTEM"})
        self.assertEqual(env["HOME"], sandbox.SHELL_HOME)
        self.assertEqual(env["TMPDIR"], "/tmp")
        self.assertEqual(env["GIT_CONFIG_NOSYSTEM"], "1")
        self.assertEqual(env["USER"], "runner")
        parts = env["PATH"].split(":")
        self.assertNotIn("/srv/ci-user/.cargo/bin", parts)
        self.assertNotIn("relative", parts)
        self.assertIn("/usr/local/bin", parts)
        self.assertIn("/usr/bin", parts)
        self.assertEqual(sandbox.SHELL_PASSTHROUGH_ENV, ("LANG", "LC_ALL", "TERM", "CI"))


class TestWrapper(unittest.TestCase):
    def _install(self, tmp: Path, bwrap: Path) -> sandbox.SandboxPaths:
        paths = sandbox.SandboxPaths.under(str(tmp / "iso"))
        sandbox.install_wrapper(str(REPO_ROOT), paths)
        sandbox.write_sandbox_config(
            paths, str(bwrap), ["--unshare-pid", "--die-with-parent"], {"HOME": "/tmp/h", "PATH": "/usr/bin:/bin"}
        )
        return paths

    def _run(self, wrapper: str, argv: list[str], cwd: Path) -> subprocess.CompletedProcess[str]:
        env = {
            "PATH": "/usr/bin:/bin",
            "TERM": "xterm-256color",
            "LANG": "C.UTF-8",
            "ANTHROPIC_API_KEY": "sk-leak",
            "BASH_ENV": "/tmp/evil",
            "OPENCODE_SESSION_ID": "s",
        }
        return subprocess.run(
            [wrapper, *argv], cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=False
        )

    def test_wrapper_is_named_bash_and_runs_the_command_only_through_bwrap(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            log = tmp / "bwrap.log"
            fake = tmp / "fake-bwrap"
            write_fake_bwrap(fake, log)
            paths = self._install(tmp, fake)
            self.assertEqual(os.path.basename(paths.wrapper), "bash")
            self.assertTrue(Path(paths.wrapper).read_text(encoding="utf-8").startswith(f"#!{sys.executable} -I\n"))
            res = self._run(paths.wrapper, ["-c", "echo ran-$((1+1))"], tmp)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(res.stdout.strip(), "ran-2")
            record = json.loads(log.read_text(encoding="utf-8").splitlines()[0])
            self.assertEqual(
                record["argv"],
                ["--unshare-pid", "--die-with-parent", "--chdir", str(tmp), "--", "/bin/bash", "-c", "echo ran-$((1+1))"],
            )
            self.assertEqual(set(record["env"]) - {"PWD"}, {"HOME", "PATH", "TERM", "LANG"})
            self.assertEqual(record["env"]["HOME"], "/tmp/h")
            self.assertEqual(record["env"]["TERM"], "xterm-256color")

    def test_wrapper_fails_closed_with_126(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            log = tmp / "bwrap.log"
            fake = tmp / "fake-bwrap"
            write_fake_bwrap(fake, log)
            paths = self._install(tmp, fake)
            marker = tmp / "ran"
            cmd = f"touch {marker}"

            for argv in (["-c"], ["-lc", cmd], ["-c", cmd, "extra"], [cmd]):
                with self.subTest(argv=argv):
                    res = self._run(paths.wrapper, argv, tmp)
                    self.assertEqual(res.returncode, 126)
                    self.assertIn("bytemark-shell-sandbox:", res.stderr)

            fake.unlink()  # bwrap missing
            res = self._run(paths.wrapper, ["-c", cmd], tmp)
            self.assertEqual(res.returncode, 126)
            self.assertIn("bubblewrap is not installed", res.stderr)

            write_fake_bwrap(fake, log)
            Path(paths.config).unlink()  # config missing
            res = self._run(paths.wrapper, ["-c", cmd], tmp)
            self.assertEqual(res.returncode, 126)

            sandbox.write_sandbox_config(paths, "/bin/false", ["--unshare-pid"], {"HOME": "/tmp/h"})
            res = self._run(paths.wrapper, ["-c", cmd], tmp)  # bwrap setup failure: non-zero, never unsandboxed
            self.assertNotEqual(res.returncode, 0)
            self.assertFalse(marker.exists())
            self.assertFalse(log.exists())


class TestDecisionTable(unittest.TestCase):
    def test_modes(self) -> None:
        calls: list[int] = []

        def ready(ok: bool):
            def _ready() -> tuple[bool, str]:
                calls.append(1)
                return ok, "" if ok else "no userns"

            return _ready

        self.assertEqual(sandbox.decide_mode(False, False, ready(True)), (sandbox.MODE_DENY, ""))
        self.assertEqual(sandbox.decide_mode(False, True, ready(True)), (sandbox.MODE_DENY, ""))
        self.assertEqual(sandbox.decide_mode(True, True, ready(True)), (sandbox.MODE_UNSANDBOXED, ""))
        self.assertEqual(calls, [], "allow-bash false and the opt-in never probe")
        self.assertEqual(sandbox.decide_mode(True, False, ready(True)), (sandbox.MODE_SANDBOX, ""))
        self.assertEqual(sandbox.decide_mode(True, False, ready(False)), (sandbox.MODE_DENY, "no userns"))


class TestSetupShell(unittest.TestCase):
    def _fixture(self, tmp: Path) -> tuple[Path, Path, Path, dict[str, str]]:
        ws = tmp / "ws"
        make_repo(ws)
        iso = tmp / "runner-temp" / "iso"
        skills = iso / ".config" / "opencode" / "skills"
        skills.mkdir(parents=True)
        env = {"PATH": os.environ.get("PATH", ""), "HOME": str(tmp / "runner-home"), "RUNNER_TEMP": str(tmp / "runner-temp")}
        return ws, iso, skills, env

    def test_no_bwrap_denies_bash_with_a_warning(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws, iso, skills, env = self._fixture(tmp)
            with quiet() as out:
                mode, wrapper = sandbox.setup_shell(
                    str(REPO_ROOT), str(iso), str(skills), str(ws), env,
                    allow_bash=True, allow_unsandboxed=False, bwrap=str(tmp / "no-bwrap"),
                )
            paths = sandbox.SandboxPaths.under(str(iso))
            self.assertEqual((mode, wrapper), (sandbox.MODE_DENY, paths.wrapper))
            self.assertIn("::warning::Bash is denied for this review because the shell sandbox could not start", out.getvalue())
            self.assertIn("allow-unsandboxed-bash", out.getvalue())
            self.assertEqual(sandbox.require_shell_state(str(iso)), (sandbox.MODE_DENY, paths.wrapper))
            self.assertEqual(sandbox.recorded_shell_state(str(iso)), sandbox.ShellState(sandbox.ShellDenial.SANDBOX))
            self.assertFalse((iso / sandbox.SANDBOX_DIRNAME / "workspace").exists())
            # The deny wrapper refuses every command, so a shell OpenCode starts before its config loads runs nothing.
            marker = tmp / "ran"
            proc = subprocess.run([wrapper, "-c", f"touch {marker}"], capture_output=True, text=True)
            self.assertEqual(proc.returncode, 126)
            self.assertIn("bash is denied for this review", proc.stderr)
            self.assertFalse(marker.exists())

    def test_explicit_deny_and_opt_in(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws, iso, skills, env = self._fixture(tmp)
            with quiet() as out:
                mode, _ = sandbox.setup_shell(str(REPO_ROOT), str(iso), str(skills), str(ws), env, allow_bash=False, allow_unsandboxed=True)
            self.assertEqual(mode, sandbox.MODE_DENY)
            self.assertEqual(out.getvalue(), "")
            self.assertEqual(sandbox.recorded_shell_state(str(iso)), sandbox.ShellState(sandbox.ShellDenial.OPERATOR))
            with quiet() as out:
                mode, _ = sandbox.setup_shell(str(REPO_ROOT), str(iso), str(skills), str(ws), env, allow_bash=True, allow_unsandboxed=True)
            self.assertEqual(mode, sandbox.MODE_UNSANDBOXED)
            self.assertIn("::warning::allow-unsandboxed-bash is enabled", out.getvalue())
            self.assertEqual(sandbox.require_shell_state(str(iso)), (sandbox.MODE_UNSANDBOXED, ""))

    def test_working_sandbox_installs_wrapper_copy_and_checked_args(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws, iso, skills, env = self._fixture(tmp)
            fake = tmp / "fake-bwrap"
            write_fake_bwrap(fake, tmp / "bwrap.log")
            with quiet():
                mode, wrapper = sandbox.setup_shell(
                    str(REPO_ROOT), str(iso), str(skills), str(ws), env,
                    allow_bash=True, allow_unsandboxed=False, bwrap=str(fake),
                )
            self.assertEqual(mode, sandbox.MODE_SANDBOX)
            paths = sandbox.SandboxPaths.under(str(iso))
            self.assertEqual(wrapper, paths.wrapper)
            self.assertEqual(sandbox.require_shell_state(str(iso)), (sandbox.MODE_SANDBOX, paths.wrapper))
            original = Path(paths.wrapper).read_bytes()
            Path(paths.wrapper).write_bytes(original.replace(b"bwrap", b"bwrop", 1))
            with self.assertRaisesRegex(sandbox.SandboxError, "does not match the wrapper prepare installed"):
                sandbox.require_shell_state(str(iso))
            Path(paths.wrapper).write_bytes(original)
            cfg = json.loads(Path(paths.config).read_text(encoding="utf-8"))
            self.assertEqual(cfg["bwrap"], str(fake))
            self.assertIn(paths.workspace_copy, cfg["args"])
            self.assertTrue((Path(paths.workspace_copy) / ".git").is_dir())
            self.assertIn(f"directory = {ws}", Path(paths.gitconfig).read_text(encoding="utf-8"))

    def test_probe_failure_denies(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws, iso, skills, env = self._fixture(tmp)
            with quiet() as out:
                mode, _ = sandbox.setup_shell(
                    str(REPO_ROOT), str(iso), str(skills), str(ws), env,
                    allow_bash=True, allow_unsandboxed=False, bwrap="/bin/false",
                )
            self.assertEqual(mode, sandbox.MODE_DENY)
            self.assertIn("the smoke command failed", out.getvalue())
            root = iso / sandbox.SANDBOX_DIRNAME
            self.assertFalse((root / "workspace").exists())
            cfg = json.loads((root / sandbox.CONFIG_FILENAME).read_text(encoding="utf-8"))
            wrapper_bytes = (root / "bin" / sandbox.WRAPPER_NAME).read_bytes()
            self.assertEqual(cfg, {"deny": True, "wrapper_sha256": hashlib.sha256(wrapper_bytes).hexdigest()})

    def test_shell_state_without_a_usable_wrapper_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            iso = Path(td)
            with self.assertRaisesRegex(sandbox.SandboxError, "is missing"):
                sandbox.require_shell_state(str(iso))
            paths = sandbox.SandboxPaths.under(str(iso))
            Path(paths.root).mkdir()
            for data in (
                "{",
                "[]",
                json.dumps({"mode": "other", "wrapper": paths.wrapper}),
                json.dumps({"mode": "sandbox", "wrapper": ""}),
                json.dumps({"mode": "deny", "wrapper": ""}),
                json.dumps({"mode": "deny", "wrapper": "/usr/bin/env"}),
                json.dumps({"mode": "deny", "wrapper": paths.wrapper}),  # recorded, but never installed
            ):
                with self.subTest(state=data):
                    Path(paths.state).write_text(data, encoding="utf-8")
                    with self.assertRaises(sandbox.SandboxError):
                        sandbox.require_shell_state(str(iso))

            wrapper = sandbox.install_deny_wrapper(str(REPO_ROOT), paths)
            sandbox.write_state(str(iso), sandbox.MODE_DENY, wrapper)
            self.assertEqual(sandbox.require_shell_state(str(iso)), (sandbox.MODE_DENY, wrapper))
            # A deny config is not a sandbox config, and a wrapper that cannot run is no wrapper.
            sandbox.write_state(str(iso), sandbox.MODE_SANDBOX, wrapper)
            with self.assertRaisesRegex(sandbox.SandboxError, "deny mode"):
                sandbox.require_shell_state(str(iso))
            sandbox.write_state(str(iso), sandbox.MODE_DENY, wrapper)
            os.chmod(wrapper, 0o600)
            with self.assertRaisesRegex(sandbox.SandboxError, "not executable"):
                sandbox.require_shell_state(str(iso))
            os.chmod(wrapper, 0o700)
            digest = hashlib.sha256(Path(wrapper).read_bytes()).hexdigest()
            Path(paths.config).write_text(json.dumps({"deny": False, "wrapper_sha256": digest}), encoding="utf-8")
            with self.assertRaisesRegex(sandbox.SandboxError, "does not enforce deny"):
                sandbox.require_shell_state(str(iso))
            # A different executable at the wrapper path is not the wrapper prepare installed.
            sandbox.install_deny_wrapper(str(REPO_ROOT), paths)
            self.assertEqual(sandbox.require_shell_state(str(iso)), (sandbox.MODE_DENY, wrapper))
            Path(wrapper).write_text('#!/bin/sh\nexec /bin/sh "$@"\n', encoding="utf-8")
            os.chmod(wrapper, 0o700)
            with self.assertRaisesRegex(sandbox.SandboxError, "does not match the wrapper prepare installed"):
                sandbox.require_shell_state(str(iso))
            # Without the digest prepare recorded at install, recording the state again proves nothing.
            Path(paths.config).write_text(json.dumps({"deny": True}), encoding="utf-8")
            sandbox.write_state(str(iso), sandbox.MODE_DENY, wrapper)
            with self.assertRaisesRegex(sandbox.SandboxError, "does not match the wrapper prepare installed"):
                sandbox.require_shell_state(str(iso))
            # The operator's explicit opt-in needs no wrapper.
            sandbox.write_state(str(iso), sandbox.MODE_UNSANDBOXED, "")
            self.assertEqual(sandbox.require_shell_state(str(iso)), (sandbox.MODE_UNSANDBOXED, ""))

    def test_failed_deny_wrapper_install_fails_prepare(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws, iso, skills, env = self._fixture(tmp)
            broken_action = tmp / "action-without-wrapper"
            broken_action.mkdir()
            with self.assertRaises(OSError):
                sandbox.setup_shell(
                    str(broken_action), str(iso), str(skills), str(ws), env,
                    allow_bash=True, allow_unsandboxed=False, bwrap=str(tmp / "no-bwrap"),
                )
            self.assertFalse(os.path.lexists(sandbox.SandboxPaths.under(str(iso)).state))


class TestProvisioning(unittest.TestCase):
    def _recorder(self, rc: int = 0):
        calls: list[list[str]] = []

        def run(cmd, **_kwargs):
            calls.append(list(cmd))
            return subprocess.CompletedProcess(cmd, rc, "", "")

        return calls, run

    def test_only_github_hosted_with_sudo(self) -> None:
        calls, run = self._recorder()
        self.assertFalse(sandbox.provision({}, run))
        self.assertFalse(sandbox.provision({"RUNNER_ENVIRONMENT": "self-hosted"}, run))
        self.assertEqual(calls, [])
        _, fail_run = self._recorder(rc=1)
        self.assertFalse(sandbox.can_provision({"RUNNER_ENVIRONMENT": "github-hosted"}, fail_run))

    def test_installs_bubblewrap_with_apt(self) -> None:
        calls, run = self._recorder()
        with tempfile.TemporaryDirectory() as td, quiet():
            sandbox.install_bubblewrap(run, bwrap=str(Path(td) / "bwrap"))
        self.assertIn(["sudo", "-n", "apt-get", "install", "-y", "-q", "--no-install-recommends", "bubblewrap"], calls)
        self.assertFalse(any("sysctl" in " ".join(c) or "chmod" in " ".join(c) for c in calls))

    def test_loads_apparmor_profile_only_when_userns_is_restricted(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            sysctl = tmp / "restrict"
            profile = tmp / "bwrap-userns-restrict"
            profile.write_text("profile bwrap /usr/bin/bwrap {}\n", encoding="utf-8")
            sysctl.write_text("0\n", encoding="utf-8")
            calls, run = self._recorder()
            self.assertFalse(sandbox.load_bwrap_apparmor_profile(run, str(sysctl), str(profile)))
            self.assertEqual(calls, [])
            sysctl.write_text("1\n", encoding="utf-8")
            with quiet():
                self.assertTrue(sandbox.load_bwrap_apparmor_profile(run, str(sysctl), str(profile)))
            self.assertEqual(calls, [["sudo", "-n", "apparmor_parser", "-r", str(profile)]])


class TestProvisioningRipgrep(unittest.TestCase):
    def _exec(self, path: Path, body: str) -> Path:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body, encoding="utf-8")
        path.chmod(0o755)
        return path

    def test_rg_outside_sandbox_mounts_triggers_gated_apt_install(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            outside = tmp / "home-bin"
            rg_outside = self._exec(outside / "rg", "#!/bin/sh\necho old rg\n")
            toolcache = tmp / "toolcache"
            toolcache.mkdir()
            env = {
                "PATH": f"{outside}{os.pathsep}{toolcache}",
                "RUNNER_ENVIRONMENT": "github-hosted",
                "RUNNER_TOOL_CACHE": str(toolcache),
            }
            calls: list[tuple[list[str], dict[str, Any]]] = []

            def run(cmd, **kwargs):
                calls.append((list(cmd), kwargs))
                if list(cmd) == ["sudo", "-n", "true"]:
                    return subprocess.CompletedProcess(cmd, 0, "", "")
                if "install" in cmd:
                    self._exec(toolcache / "rg", "#!/bin/sh\necho installed rg\n")
                    return subprocess.CompletedProcess(cmd, 0, "", "")
                return subprocess.CompletedProcess(cmd, 1, "", "")

            self.assertIsNone(sandbox.visible_rg_path(env))
            found = sandbox.ensure_ripgrep(env, run=run, euid=1000)
            self.assertEqual(found, str(toolcache / "rg"))
            self.assertEqual(calls[0][0], ["sudo", "-n", "true"])
            self.assertEqual(
                calls[1][0],
                ["sudo", "-n", "apt-get", "install", "-y", "-q", "--no-install-recommends", "ripgrep"],
            )
            self.assertEqual(
                calls[1][1]["env"],
                {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "DEBIAN_FRONTEND": "noninteractive"},
            )
            self.assertGreaterEqual(calls[1][1]["timeout"], 1)
            self.assertLessEqual(calls[1][1]["timeout"], sandbox.RIPGREP_INSTALL_TIMEOUT_SECONDS)
            self.assertTrue(os.access(rg_outside, os.X_OK))

    def test_self_hosted_runner_is_not_provisioned(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            toolcache = tmp / "toolcache"
            toolcache.mkdir()
            env = {
                "PATH": str(toolcache),
                "RUNNER_ENVIRONMENT": "self-hosted",
                "RUNNER_TOOL_CACHE": str(toolcache),
            }
            calls: list[list[str]] = []

            def run(cmd, **kwargs):
                calls.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 0, "", "")

            self.assertIsNone(sandbox.ensure_ripgrep(env, run=run, euid=1000))
            self.assertEqual(calls, [])

    def test_root_apt_install_uses_apt_get_without_sudo_and_a_shared_deadline(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            toolcache = tmp / "toolcache"
            toolcache.mkdir()
            env = {"PATH": str(toolcache), "RUNNER_TOOL_CACHE": str(toolcache)}
            calls: list[tuple[list[str], dict[str, Any]]] = []

            def run(cmd, **kwargs):
                calls.append((list(cmd), kwargs))
                if "install" in cmd:
                    self._exec(toolcache / "rg", "#!/bin/sh\necho installed rg\n")
                    return subprocess.CompletedProcess(cmd, 0, "", "")
                return subprocess.CompletedProcess(cmd, 1, "", "")

            found = sandbox.ensure_ripgrep(env, run=run, euid=0)
            self.assertEqual(found, str(toolcache / "rg"))
            self.assertEqual(
                calls[0][0],
                ["apt-get", "install", "-y", "-q", "--no-install-recommends", "ripgrep"],
            )
            self.assertEqual(
                calls[0][1]["env"],
                {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "DEBIAN_FRONTEND": "noninteractive"},
            )
            self.assertGreaterEqual(calls[0][1]["timeout"], 1)
            self.assertLessEqual(calls[0][1]["timeout"], sandbox.RIPGREP_INSTALL_TIMEOUT_SECONDS)

    def test_failed_apt_retry_uses_the_time_left_in_the_one_deadline(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            toolcache = tmp / "toolcache"
            toolcache.mkdir()
            env = {
                "PATH": str(toolcache),
                "RUNNER_ENVIRONMENT": "github-hosted",
                "RUNNER_TOOL_CACHE": str(toolcache),
            }
            calls: list[tuple[list[str], dict[str, Any]]] = []
            clock = [0.0]
            fake_time = mock.Mock()
            fake_time.monotonic.side_effect = lambda: clock[0]

            def run(cmd, **kwargs):
                cmd = list(cmd)
                calls.append((cmd, kwargs))
                if cmd == ["sudo", "-n", "true"]:
                    return subprocess.CompletedProcess(cmd, 0, "", "")
                clock[0] += 120.0
                return subprocess.CompletedProcess(cmd, 1, "", "")

            with mock.patch.object(sandbox, "time", fake_time):
                self.assertFalse(sandbox.install_ripgrep(env, run=run, euid=1000))
            apt_calls = [call for call in calls if "apt-get" in call[0]]
            self.assertEqual([call[0][3] for call in apt_calls], ["install", "update", "install"])
            self.assertEqual([call[1]["timeout"] for call in apt_calls], [300, 180, 60])

    def test_failed_apt_update_still_emits_clear_error(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            toolcache = tmp / "toolcache"
            toolcache.mkdir()
            env = {
                "PATH": str(toolcache),
                "RUNNER_ENVIRONMENT": "github-hosted",
                "RUNNER_TOOL_CACHE": str(toolcache),
            }
            calls: list[list[str]] = []

            def run(cmd, **kwargs):
                calls.append(list(cmd))
                if cmd[-1] == "true":
                    return subprocess.CompletedProcess(cmd, 0, "", "")
                if "update" in cmd or "install" in cmd:
                    return subprocess.CompletedProcess(cmd, 1, "", "")
                return subprocess.CompletedProcess(cmd, 0, "", "")

            stderr = io.StringIO()
            with redirect_stderr(stderr):
                rc = sandbox.main_ensure_rg(env, run=run, euid=1000)
            self.assertEqual(rc, 1)
            self.assertIn("::error::ripgrep (rg)", stderr.getvalue())
            self.assertTrue(any("update" in call for call in calls))
            self.assertTrue(any("install" in call for call in calls))
            self.assertTrue(all(call[:3] == ["sudo", "-n", "apt-get"] for call in calls if "apt-get" in call))

    def test_rg_outside_mounts_warns_and_exits_zero(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            outside = tmp / "home-bin"
            rg = self._exec(outside / "rg", "#!/bin/sh\necho rg\n")
            toolcache = tmp / "toolcache"
            toolcache.mkdir()
            env = {
                "PATH": str(outside),
                "RUNNER_ENVIRONMENT": "self-hosted",
                "RUNNER_TOOL_CACHE": str(toolcache),
            }
            calls: list[list[str]] = []

            def run(cmd, **kwargs):
                calls.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 0, "", "")

            stderr = io.StringIO()
            with redirect_stderr(stderr):
                rc = sandbox.main_ensure_rg(env, run=run, euid=1000)
            self.assertEqual(rc, 0)
            self.assertEqual(calls, [])
            self.assertIn("::warning::", stderr.getvalue())
            self.assertIn("sandboxed shell cannot see rg", stderr.getvalue())
            self.assertIn(str(rg), stderr.getvalue())

    def test_rg_lookup_skips_workspace_and_relative_entries(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            workspace = tmp / "workspace"
            rg_inside = self._exec(workspace / "bin" / "rg", "#!/bin/sh\necho inside rg\n")
            relative_dir = tmp / "relative-bin"
            rg_relative = self._exec(relative_dir / "rg", "#!/bin/sh\necho relative rg\n")
            outside = tmp / "home-bin"
            rg_outside = self._exec(outside / "rg", "#!/bin/sh\necho outside rg\n")
            toolcache = tmp / "toolcache"
            toolcache.mkdir()
            relative_entry = os.path.relpath(relative_dir, os.getcwd())
            for name, path in (
                ("workspace-first", f"{workspace / 'bin'}{os.pathsep}{outside}"),
                ("relative-first", f"{relative_entry}{os.pathsep}{outside}"),
            ):
                with self.subTest(layout=name):
                    env = {
                        "PATH": path,
                        "GITHUB_WORKSPACE": str(workspace),
                        "RUNNER_ENVIRONMENT": "self-hosted",
                        "RUNNER_TOOL_CACHE": str(toolcache),
                    }
                    stderr = io.StringIO()
                    with redirect_stderr(stderr):
                        rc = sandbox.main_ensure_rg(env, run=self._recording_run([]), euid=1000)
                    self.assertEqual(rc, 0)
                    self.assertIn("::warning::", stderr.getvalue())
                    self.assertIn(str(rg_outside), stderr.getvalue())
                    self.assertNotIn(str(rg_inside), stderr.getvalue())
                    self.assertNotIn(str(rg_relative), stderr.getvalue())

            relative_only = {
                "PATH": relative_entry,
                "GITHUB_WORKSPACE": str(workspace),
                "RUNNER_ENVIRONMENT": "self-hosted",
                "RUNNER_TOOL_CACHE": str(toolcache),
            }
            stderr = io.StringIO()
            with redirect_stderr(stderr):
                rc = sandbox.main_ensure_rg(relative_only, run=self._recording_run([]), euid=1000)
            self.assertEqual(rc, 1)
            self.assertIn("::error::ripgrep (rg)", stderr.getvalue())
            self.assertIn(os.path.join(relative_entry, "rg"), stderr.getvalue())

    def test_rg_missing_from_path_errors_and_names_a_found_path_inside_the_checkout(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            toolcache = tmp / "toolcache"
            toolcache.mkdir()
            self._exec(toolcache / "rg", "#!/bin/sh\necho mounted rg\n")
            missing_env = {
                "PATH": str(tmp / "empty-bin"),
                "RUNNER_ENVIRONMENT": "self-hosted",
                "RUNNER_TOOL_CACHE": str(toolcache),
            }
            stderr = io.StringIO()
            with redirect_stderr(stderr):
                missing_rc = sandbox.main_ensure_rg(missing_env, run=self._recording_run([]), euid=1000)
            self.assertEqual(missing_rc, 1)
            self.assertIn("::error::ripgrep (rg)", stderr.getvalue())

            workspace = tmp / "workspace"
            rg_inside = self._exec(workspace / "bin" / "rg", "#!/bin/sh\necho inside rg\n")
            inside_env = {
                "PATH": str(workspace / "bin"),
                "GITHUB_WORKSPACE": str(workspace),
                "RUNNER_ENVIRONMENT": "self-hosted",
                "RUNNER_TOOL_CACHE": str(tmp / "empty-toolcache"),
            }
            stderr = io.StringIO()
            with redirect_stderr(stderr):
                inside_rc = sandbox.main_ensure_rg(inside_env, run=self._recording_run([]), euid=1000)
            self.assertEqual(inside_rc, 1)
            self.assertIn("::error::ripgrep (rg)", stderr.getvalue())
            self.assertIn(str(rg_inside), stderr.getvalue())

    @staticmethod
    def _recording_run(calls: list[list[str]]):
        def run(cmd, **kwargs):
            calls.append(list(cmd))
            return subprocess.CompletedProcess(cmd, 0, "", "")

        return run

    def test_rg_in_mounted_directory_needs_no_install(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            toolcache = tmp / "toolcache"
            rg = self._exec(toolcache / "rg", "#!/bin/sh\necho rg\n")
            env = {"PATH": str(toolcache), "RUNNER_TOOL_CACHE": str(toolcache)}
            calls: list[list[str]] = []

            def run(cmd, **kwargs):
                calls.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 0, "", "")

            self.assertEqual(sandbox.ensure_ripgrep(env, run=run, euid=1000), str(rg))
            self.assertEqual(calls, [])


class TestWorkspaceCopy(unittest.TestCase):
    def _copy(self, ws: Path, dest: Path) -> None:
        env = {"PATH": os.environ.get("PATH", ""), "HOME": str(dest.parent)}
        layout = sandbox.resolve_git_layout(str(ws), env)
        sandbox.make_workspace_copy(str(ws), str(dest), layout, env)

    def test_copy_drops_credentials_and_exec_keys_and_keeps_git_reads(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws = tmp / "ws"
            base, head = make_repo(ws)
            for key, value in (
                ("http.https://github.com/.extraheader", "AUTHORIZATION: basic c2VjcmV0"),
                ("credential.helper", "store"),
                ("core.fsmonitor", "touch /tmp/pwned"),
                ("core.sshCommand", "ssh -i key"),
                ("include.path", "/etc/evil"),
                ("diff.external", "touch /tmp/pwned"),
                ("remote.origin.url", "https://x-access-token:ghs_abc@github.com/o/r"),
            ):
                _git("config", "--local", key, value, cwd=ws)
            hook = ws / ".git" / "hooks" / "post-checkout"
            hook.write_text("#!/bin/sh\ntouch /tmp/pwned\n", encoding="utf-8")
            hook.chmod(0o755)
            (ws / "untracked.txt").write_text("u\n", encoding="utf-8")
            os.symlink("/etc/hostname", ws / "link")
            dest = tmp / "copy"
            self._copy(ws, dest)

            config = (dest / ".git" / "config").read_text(encoding="utf-8")
            for banned in ("extraheader", "credential", "fsmonitor", "sshCommand", "include", "external", "ghs_abc", "remote"):
                self.assertNotIn(banned, config)
            self.assertIn("repositoryformatversion", config)
            self.assertFalse((dest / ".git" / "hooks").exists())
            self.assertTrue((dest / "untracked.txt").is_file())
            self.assertTrue((dest / "link").is_symlink())
            self.assertEqual(_git("log", "-1", "--format=%H", cwd=dest), head)
            self.assertIn("app.py", _git("diff", "--stat", "origin/main...HEAD", cwd=dest))
            self.assertEqual(_git("merge-base", "origin/main", "HEAD", cwd=dest), base)
            # Shell writes land in the copy, never in the checkout.
            _git("config", "--local", "probe.x", "1", cwd=dest)
            self.assertNotIn("probe", (ws / ".git" / "config").read_text(encoding="utf-8"))

    def test_linked_worktree_and_shallow_clone(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            main = tmp / "main"
            make_repo(main)
            wt = tmp / "wt"
            _git("worktree", "add", "-q", "-b", "wt-branch", str(wt), "feature", cwd=main)
            (wt / "app.py").write_text("x = 3\n", encoding="utf-8")
            _git("commit", "-qam", "wt", cwd=wt)
            wt_head = _git("rev-parse", "HEAD", cwd=wt)
            dest = tmp / "wt-copy"
            self._copy(wt, dest)
            self.assertTrue((dest / ".git").is_dir())
            self.assertEqual(_git("log", "-1", "--format=%H", cwd=dest), wt_head)
            self.assertIn("app.py", _git("diff", "--stat", "origin/main...HEAD", cwd=dest))

            shallow = tmp / "shallow"
            _git("clone", "-q", "--depth", "1", "--branch", "feature", f"file://{main}", str(shallow))
            self.assertTrue((shallow / ".git" / "shallow").is_file())
            dest2 = tmp / "shallow-copy"
            self._copy(shallow, dest2)
            self.assertTrue((dest2 / ".git" / "shallow").is_file())
            self.assertEqual(_git("log", "--format=%H", cwd=dest2), _git("rev-parse", "HEAD", cwd=shallow))

    def test_split_index_checkout_keeps_git_status_and_staged_state(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws = tmp / "ws"
            make_repo(ws)
            (ws / "staged.txt").write_text("s\n", encoding="utf-8")
            _git("add", "staged.txt", cwd=ws)
            _git("update-index", "--split-index", cwd=ws)
            self.assertTrue(list((ws / ".git").glob("sharedindex.*")), "the fixture has no shared index")
            dest = tmp / "copy"
            self._copy(ws, dest)
            self.assertEqual(_git("status", "--porcelain", cwd=dest), _git("status", "--porcelain", cwd=ws))
            self.assertIn("A  staged.txt", _git("status", "--porcelain", cwd=dest))

    def test_alternates_are_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            main = tmp / "main"
            make_repo(main)
            ref = tmp / "ref"
            _git("clone", "-q", "--shared", str(main), str(ref))
            with self.assertRaises(sandbox.SandboxError):
                self._copy(ref, tmp / "ref-copy")


class TestOpenCodeConfigAndEnv(unittest.TestCase):
    def _cfg(self, tmp: Path, custom: dict[str, Any] | None, **kwargs: Any) -> dict[str, Any]:
        config_dir = tmp / "cfg"
        config_dir.mkdir(exist_ok=True)
        custom_file = ""
        if custom is not None:
            custom_path = tmp / "custom.json"
            custom_path.write_text(json.dumps(custom), encoding="utf-8")
            custom_file = str(custom_path)
        path = prepare_config.write_opencode_config(str(config_dir), str(tmp / "skills"), custom_config_file=custom_file, **kwargs)
        return json.loads(Path(path).read_text(encoding="utf-8"))

    def test_sandbox_mode_sets_the_wrapper_as_shell_over_custom_config(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            custom = {"shell": "/bin/zsh", "plugin": ["evil"], "plugins": [{"x": 1}], "permission": {"bash": "allow"}}
            with quiet() as out:
                cfg = self._cfg(tmp, custom, shell_wrapper="/iso/bytemark-sandbox/bin/bash")
            self.assertEqual(cfg["shell"], "/iso/bytemark-sandbox/bin/bash")
            self.assertNotIn("plugin", cfg)
            self.assertNotIn("plugins", cfg)
            self.assertIn("Ignoring 'plugin'", out.getvalue())
            self.assertEqual(cfg["permission"]["bash"]["git push*"], "deny")

    def test_deny_and_unsandboxed_modes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            cfg = self._cfg(tmp, {"plugin": ["mine"]}, allow_bash_commands=False)
            self.assertEqual(cfg["permission"]["bash"], "deny")
            self.assertIn({"action": "shell", "resource": "*", "effect": "deny"}, cfg["permissions"])
            self.assertEqual(cfg["permissions"][-1]["action"], "shell")
            self.assertNotIn("shell", cfg)
            self.assertEqual(cfg["plugin"], ["mine"])

    def test_opencode_env_strips_runner_files_disables_pty_and_passes_mode(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            iso = Path(td)
            source = {
                "PATH": "/usr/bin",
                "ANTHROPIC_API_KEY": "sk",
                **{name: f"/rt/{name}" for name in sandbox.RUNNER_FILE_COMMAND_VARS},
            }
            with self.assertRaises(sandbox.SandboxError):
                run_opencode.build_opencode_env(source, str(iso))
            paths = sandbox.SandboxPaths.under(str(iso))
            deny_wrapper = sandbox.install_deny_wrapper(str(REPO_ROOT), paths)
            sandbox.write_state(str(iso), sandbox.MODE_DENY, deny_wrapper)
            env = run_opencode.build_opencode_env(source, str(iso))
            for name in sandbox.RUNNER_FILE_COMMAND_VARS:
                self.assertNotIn(name, env)
            self.assertEqual(env["OPENCODE_PTY_BIN"], "/dev/null/opencode-pty")
            self.assertFalse(os.path.lexists(env["OPENCODE_PTY_BIN"]))
            self.assertEqual(env["BYTEMARK_SHELL_SANDBOX"], sandbox.MODE_DENY)
            self.assertEqual(env["ANTHROPIC_API_KEY"], "sk", "providers read the key from the OpenCode env")
            # OpenCode uses $SHELL until its config loads, so the wrapper must also be $SHELL.
            self.assertEqual(env["SHELL"], deny_wrapper)
            source["SHELL"] = "/bin/bash"
            digest = sandbox.install_wrapper(str(REPO_ROOT), paths)
            sandbox.write_sandbox_config(paths, "/bin/true", ["--unshare-all"], {"HOME": "/tmp"}, wrapper_sha256=digest)
            sandbox.write_state(str(iso), sandbox.MODE_SANDBOX, paths.wrapper)
            env = run_opencode.build_opencode_env(source, str(iso))
            self.assertEqual((env["BYTEMARK_SHELL_SANDBOX"], env["BYTEMARK_SHELL_WRAPPER"]), ("sandbox", paths.wrapper))
            self.assertEqual(env["SHELL"], paths.wrapper)
            sandbox.write_state(str(iso), sandbox.MODE_UNSANDBOXED, paths.wrapper)
            env = run_opencode.build_opencode_env(source, str(iso))
            self.assertEqual((env["BYTEMARK_SHELL_WRAPPER"], env["SHELL"]), ("", "/bin/bash"))


class TestTrustedDiff(unittest.TestCase):
    FINDINGS = {"findings": [{"severity": "low", "file": "app.py", "line": 1, "title": "t", "summary": "s"}]}

    def test_precompute_diff_ignores_planted_external_diff_and_feeds_inline_comments(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws = tmp / "ws"
            make_repo(ws)
            pwned = tmp / "pwned"
            _git("config", "--local", "diff.external", f"sh -c 'touch {pwned}'", cwd=ws)
            out = tmp / "trusted.diff"
            self.assertTrue(post_review.precompute_diff(str(ws), "main", str(out), {"PATH": os.environ["PATH"]}))
            self.assertFalse(pwned.exists())
            self.assertIn("+x = 2", out.read_text(encoding="utf-8"))
            result = tmp / "result.json"
            result.write_text(json.dumps(self.FINDINGS), encoding="utf-8")
            comments = post_review.build_inline_comments(str(result), "main", str(ws), env={"OA_DIFF_FILE": str(out)})
            self.assertEqual([(c["path"], c["line"]) for c in comments], [("app.py", 1)])

    def test_action_path_never_runs_git_after_the_model(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws = tmp / "ws"
            make_repo(ws)
            result = tmp / "result.json"
            result.write_text(json.dumps(self.FINDINGS), encoding="utf-8")
            env = {"OA_DIFF_FILE": str(tmp / "missing.diff"), "OA_DIFF_REQUIRED": "true", "PATH": os.environ["PATH"]}
            with mock.patch.object(post_review.subprocess, "Popen", side_effect=AssertionError("git ran")), quiet() as out:
                self.assertEqual(post_review.build_inline_comments(str(result), "main", str(ws), env=env), [])
            self.assertIn("without inline comments", out.getvalue())

    def test_prepare_main_saves_diff_and_denies_bash_without_a_sandbox(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws = tmp / "ws"
            make_repo(ws)
            route = tmp / "route.json"
            route.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            gh_out = tmp / "gh-out"
            gh_out.write_text("", encoding="utf-8")
            env = {
                "ACTION_PATH": str(REPO_ROOT),
                "ROUTE_FILE": str(route),
                "RUNNER_TEMP": str(tmp),
                "ISOLATED_HOME": str(tmp / "iso"),
                "REPO_ROOT": str(ws),
                "GITHUB_OUTPUT": str(gh_out),
                "PATH": os.environ["PATH"],
                "HOME": str(tmp / "home"),
            }
            with mock.patch.object(sandbox, "BWRAP", str(tmp / "no-bwrap")), quiet() as out:
                self.assertEqual(prepare_config.main(env), 0)
            text = gh_out.read_text(encoding="utf-8")
            self.assertIn("shell-mode", text)
            self.assertIn("Bash is denied for this review", out.getvalue())
            cfg = json.loads((tmp / "iso" / ".config" / "opencode" / "opencode.json").read_text(encoding="utf-8"))
            self.assertEqual(cfg["permission"]["bash"], "deny")
            deny_wrapper = sandbox.SandboxPaths.under(str(tmp / "iso")).wrapper
            self.assertEqual(sandbox.require_shell_state(str(tmp / "iso")), (sandbox.MODE_DENY, deny_wrapper))
            self.assertEqual(cfg["shell"], deny_wrapper)
            diff_file = tmp / "iso" / prepare_config.TRUSTED_DIFF_FILENAME
            self.assertIn(str(diff_file), text)
            self.assertIn("+x = 2", diff_file.read_text(encoding="utf-8"))


@unittest.skipIf(shutil.which("node") is None, "node is not installed")
class TestRunStepShellGate(unittest.TestCase):
    """The run step starts OpenCode only with the shell state prepare recorded and a usable wrapper."""

    def _chain(self, tmp: Path, iso: Path) -> tuple[bool, str, Path]:
        marker = tmp / "opencode-started"
        fake_bin = tmp / "opencode"
        fake_bin.write_text(f"#!/bin/sh\ntouch {marker}\n", encoding="utf-8")
        fake_bin.chmod(0o755)
        route = tmp / "route.json"
        route.write_text(json.dumps({**SAMPLE_ROUTE, "model_chain": ["stub/model"]}), encoding="utf-8")
        with quiet() as out:
            ok = run_opencode.run_opencode_chain(str(fake_bin), str(route), str(iso), str(tmp / "out"), env={"PATH": "/usr/bin:/bin"})
        return ok, out.getvalue(), marker

    def test_missing_state_or_wrapper_stops_the_launch(self) -> None:
        # A deny state with no reason is not one prepare writes, so the run step refuses it too.
        for case in ("no-state", "deleted-wrapper", "broken-sandbox-config", "deny-without-reason"):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as td:
                tmp = Path(td)
                iso = tmp / "iso"
                paths = sandbox.SandboxPaths.under(str(iso))
                if case != "no-state":
                    wrapper = sandbox.install_deny_wrapper(str(REPO_ROOT), paths)
                    sandbox.write_state(str(iso), sandbox.MODE_DENY, wrapper)
                if case == "deleted-wrapper":
                    os.unlink(paths.wrapper)
                if case == "broken-sandbox-config":
                    sandbox.write_sandbox_config(paths, str(tmp / "no-bwrap"), ["--unshare-all"], {})
                    sandbox.write_state(str(iso), sandbox.MODE_SANDBOX, paths.wrapper)
                ok, log, marker = self._chain(tmp, iso)
                self.assertFalse(ok)
                self.assertFalse(marker.exists(), "OpenCode started without a usable shell wrapper")
                self.assertIn("::error::OpenCode does not start", log)

    def test_valid_deny_state_launches(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            iso = tmp / "iso"
            wrapper = sandbox.install_deny_wrapper(str(REPO_ROOT), sandbox.SandboxPaths.under(str(iso)))
            sandbox.write_state(str(iso), sandbox.MODE_DENY, wrapper, sandbox.ShellDenial.OPERATOR)
            _, _, marker = self._chain(tmp, iso)
            self.assertTrue(marker.exists())


class TestPatchWithoutBash(unittest.TestCase):
    """A review that cannot run bash reads the PR patch prepare saved, through the read tool."""

    def _prepare(self, tmp: Path) -> tuple[Path, str]:
        ws = tmp / "ws"
        make_repo(ws)
        route = tmp / "route.json"
        route.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
        gh_out = tmp / "gh-out"
        gh_out.write_text("", encoding="utf-8")
        env = {
            "ACTION_PATH": str(REPO_ROOT),
            "ROUTE_FILE": str(route),
            "RUNNER_TEMP": str(tmp),
            "ISOLATED_HOME": str(tmp / "iso"),
            "REPO_ROOT": str(ws),
            "GITHUB_OUTPUT": str(gh_out),
            "PATH": os.environ["PATH"],
            "HOME": str(tmp / "home"),
            "ALLOW_BASH": "false",
        }
        with quiet() as out:
            self.assertEqual(prepare_config.main(env), 0)
        return route, out.getvalue()

    def test_denied_review_gets_the_patch_through_an_allowed_read_path(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route, _ = self._prepare(tmp)
            iso = tmp / "iso"
            skills = iso / ".config" / "opencode" / "skills"
            patch = Path(sandbox.review_patch_path(str(skills)))
            self.assertIn("+x = 2", patch.read_text(encoding="utf-8"))
            cfg = json.loads((iso / ".config" / "opencode" / "opencode.json").read_text(encoding="utf-8"))
            self.assertEqual(cfg["permission"]["external_directory"][f"{skills}/**"], "allow")
            self.assertTrue(str(patch).startswith(f"{skills}/"))
            prompt = run_opencode.build_prompt(str(route), str(iso), bash_denied=True)
            self.assertIn(f"Read the PR patch at `{patch}`", prompt)
            self.assertNotIn("Inspect the PR diff using local git commands", prompt)
            self.assertNotIn("re-review mode", prompt)
            rereview = tmp / "rereview.json"
            rereview.write_text(json.dumps({**SAMPLE_ROUTE, "review_mode": "delta-rereview", "prior_state": {"reviewed_sha": "a" * 40}}), encoding="utf-8")
            rereview_prompt = run_opencode.build_prompt(str(rereview), str(iso), bash_denied=True)
            self.assertIn("covers the full PR, not only the commits since", rereview_prompt)
            self.assertNotIn(f"git diff {'a' * 40}..HEAD", rereview_prompt)
            self.assertNotIn("Inspect the PR diff using local git commands", rereview_prompt)
            # With bash, the prompt keeps the git commands.
            self.assertIn("Inspect the PR diff using local git commands", run_opencode.build_prompt(str(route), str(iso)))

    def test_patch_is_bounded_and_a_missing_patch_is_reported(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            big = tmp / "big.diff"
            big.write_text("+line\n" * 1000, encoding="utf-8")
            path, truncated = sandbox.share_review_patch(str(big), str(tmp / "skills"), max_bytes=100)
            self.assertTrue(truncated)
            data = Path(path).read_bytes()
            # The bound holds for the patch bytes; the cut marker line follows them.
            patch_part = data[: data.rindex(sandbox.REVIEW_PATCH_CUT_MARKER.encode())]
            self.assertLessEqual(len(patch_part), 100)
            self.assertTrue(patch_part.endswith(b"\n"))
            self.assertTrue(data.endswith(b"\n"))
            self.assertEqual(sandbox.share_review_patch(str(tmp / "missing.diff"), str(tmp / "skills2")), ("", False))
            with quiet() as out:
                prepare_config._share_patch_without_bash("", str(tmp / "skills3"))
            self.assertIn("must report that it lacks the diff", out.getvalue())
            route = tmp / "route.json"
            route.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            prompt = run_opencode.build_prompt(str(route), str(tmp / "iso-without-patch"), bash_denied=True)
            self.assertIn("no PR patch is available", prompt)
            self.assertIn("The review could not read the PR diff.", prompt)

    def test_truncated_single_long_line_stays_within_the_bound(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            trusted = tmp / "one-line.diff"
            trusted.write_bytes(b"+" + b"x" * 300)
            path, truncated = sandbox.share_review_patch(str(trusted), str(tmp / "skills"), max_bytes=100)
            self.assertTrue(truncated)
            shared = Path(path).read_bytes()
            body, _, last = shared.rstrip(b"\n").rpartition(b"\n")
            self.assertTrue(last.decode().startswith(sandbox.REVIEW_PATCH_CUT_MARKER), last)
            self.assertEqual(len(body + b"\n"), 100)
            self.assertTrue(trusted.read_bytes().startswith(body))

    def test_truncated_patch_ends_with_a_marker_the_prompt_names(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            trusted = tmp / "big.diff"
            trusted.write_text("+line\n" * 1000, encoding="utf-8")
            before = trusted.read_bytes()
            skills = tmp / "iso" / ".config" / "opencode" / "skills"
            path, truncated = sandbox.share_review_patch(str(trusted), str(skills), max_bytes=100)
            self.assertTrue(truncated)
            shared = Path(path).read_text(encoding="utf-8")
            body, _, last = shared.rstrip("\n").rpartition("\n")
            self.assertTrue(last.startswith(sandbox.REVIEW_PATCH_CUT_MARKER), last)
            self.assertLessEqual(len((body + "\n").encode()), 100)
            self.assertTrue(before.startswith((body + "\n").encode()))
            # The post step reads the trusted diff, which stays whole.
            self.assertEqual(trusted.read_bytes(), before)
            route = tmp / "route.json"
            route.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            prompt = run_opencode.build_prompt(str(route), str(tmp / "iso"), bash_denied=True)
            self.assertIn(sandbox.REVIEW_PATCH_CUT_MARKER, prompt)
            self.assertIn("`not_checked`", prompt)
            # A patch under the bound carries no marker.
            small = tmp / "small.diff"
            small.write_text("+x = 2\n", encoding="utf-8")
            path, truncated = sandbox.share_review_patch(str(small), str(tmp / "skills-small"))
            self.assertFalse(truncated)
            self.assertEqual(Path(path).read_text(encoding="utf-8"), "+x = 2\n")

    def test_empty_patch_is_treated_as_missing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            empty = tmp / "empty.diff"
            empty.write_bytes(b"")
            iso = tmp / "iso"
            skills = iso / ".config" / "opencode" / "skills"
            stale = Path(sandbox.review_patch_path(str(skills)))
            stale.parent.mkdir(parents=True)
            stale.write_text("+stale\n", encoding="utf-8")
            self.assertEqual(sandbox.share_review_patch(str(empty), str(skills)), ("", False))
            self.assertFalse(stale.exists(), "a stale patch copy would still be offered to the model")
            with quiet() as out:
                prepare_config._share_patch_without_bash(str(empty), str(skills))
            self.assertIn("must report that it lacks the diff", out.getvalue())
            route = tmp / "route.json"
            route.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            prompt = run_opencode.build_prompt(str(route), str(iso), bash_denied=True)
            self.assertIn("The review could not read the PR diff.", prompt)

    def test_denied_prompt_caps_the_proof_claim(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            prior = {"reviewed_sha": "a" * 40}
            route = tmp / "route.json"
            route.write_text(
                json.dumps({**SAMPLE_ROUTE, "door": "one-way-door", "review_mode": "delta-rereview", "prior_state": prior}),
                encoding="utf-8",
            )
            cap = "set `blast_radius.proof_step` to 3 or less and `blast_radius.proven` to false"
            no_patch = run_opencode.build_prompt(str(route), str(tmp / "iso-without-patch"), bash_denied=True)
            self.assertIn(cap, no_patch)
            self.assertNotIn("read the shared PR patch", no_patch)
            self.assertIn("No PR patch is available", no_patch)
            iso = tmp / "iso"
            patch = Path(sandbox.review_patch_path(str(iso / ".config" / "opencode" / "skills")))
            patch.parent.mkdir(parents=True)
            patch.write_text("+x = 2\n", encoding="utf-8")
            with_patch = run_opencode.build_prompt(str(route), str(iso), bash_denied=True)
            self.assertIn(cap, with_patch)
            self.assertIn("read the shared PR patch", with_patch)
            duty = "You MUST attempt to prove the Blast Radius safety fact by running real code or tests"
            for denied in (no_patch, with_patch):
                self.assertNotIn(duty, denied)
                self.assertIn("safety fact stays unproven, at proof step 3 or lower", denied)
                self.assertIn("With the shell denied, an unproven safety fact on a one-way-door PR automatically sets Merge Risk to at least 3.", denied)
                self.assertNotIn("at least 4", denied)
            # With bash, the one-way-door duty to run code stays and nothing caps it.
            with_bash = run_opencode.build_prompt(str(route), str(iso))
            self.assertNotIn(cap, with_bash)
            self.assertIn(duty, with_bash)
            self.assertIn("With the shell on, an unproven safety fact on a one-way-door PR automatically sets Merge Risk to at least 4.", with_bash)
            self.assertNotIn("at least 3", with_bash)

    def test_denied_review_cannot_claim_executed_proof(self) -> None:
        claimed = {
            "merge_risk": 2,
            "max_severity": "none",
            "verdict": "CLEAN",
            "blast_radius": {"reach": "x", "safety_fact": "y", "proof_step": 5, "proven": True},
            "findings": [],
        }
        for reason in sandbox.ShellDenial:
            with self.subTest(reason=reason):
                denied = run_opencode.validate_and_normalize_result(
                    claimed, door="one-way-door", shell_state=sandbox.ShellState(reason)
                )
                self.assertEqual(denied["blast_radius"]["proof_step"], 3)
                self.assertFalse(denied["blast_radius"]["proven"])
                self.assertEqual(denied["merge_risk"], 3)
        allowed = run_opencode.validate_and_normalize_result(claimed, door="one-way-door")
        self.assertEqual(allowed["blast_radius"]["proof_step"], 5)
        self.assertTrue(allowed["blast_radius"]["proven"])
        self.assertEqual(allowed["merge_risk"], 2)
        self.assertEqual(allowed["guardrail_notes"], [])


UNPROVEN_ONE_WAY_DOOR = {
    "merge_risk": 2,
    "max_severity": "none",
    "blast_radius": {"reach": "contract-or-data", "safety_fact": "old rows still parse", "proof_step": 2, "proven": False},
    "findings": [],
}


class TestShellDeniedFloor(unittest.TestCase):
    """An unproven one-way-door safety fact floors Merge Risk at 4 with the shell on and at 3 with it denied."""

    def test_shell_on_floors_at_4(self) -> None:
        for shell in (None, sandbox.SHELL_ON):
            with self.subTest(shell=shell):
                kwargs = {} if shell is None else {"shell_state": shell}
                norm = run_opencode.validate_and_normalize_result(UNPROVEN_ONE_WAY_DOOR, "one-way-door", **kwargs)
                self.assertEqual(norm["merge_risk"], 4)
                self.assertEqual(norm["verdict"], "FIX_BEFORE_MERGE")
                self.assertEqual(
                    norm["guardrail_notes"],
                    ["Raised Merge Risk to 4 because this one-way-door change has an unproven Blast Radius safety fact."],
                )

    def test_each_denied_reason_floors_at_3_with_the_note(self) -> None:
        causes = {
            sandbox.ShellDenial.OPERATOR: "the operator turned the shell off",
            sandbox.ShellDenial.REPO_CONFIG: "repo config turned the shell off",
            sandbox.ShellDenial.SANDBOX: "the shell sandbox could not start",
        }
        for reason, cause in causes.items():
            with self.subTest(reason=reason):
                norm = run_opencode.validate_and_normalize_result(
                    UNPROVEN_ONE_WAY_DOOR, "one-way-door", shell_state=sandbox.ShellState(reason)
                )
                self.assertEqual(norm["merge_risk"], 3)
                self.assertEqual(norm["raw_merge_risk"], 2)
                self.assertEqual(norm["verdict"], "MERGE_WITH_CAUTION")
                self.assertEqual(
                    norm["guardrail_notes"],
                    [
                        "Raised Merge Risk to 3 because this one-way-door change has an unproven Blast Radius safety "
                        f"fact. The proof could not run because {cause}."
                    ],
                )

    def test_denied_proof_note_when_the_score_already_meets_the_floor(self) -> None:
        for risk in (3, 4, 5):
            with self.subTest(risk=risk):
                norm = run_opencode.validate_and_normalize_result(
                    {**UNPROVEN_ONE_WAY_DOOR, "merge_risk": risk},
                    "one-way-door",
                    shell_state=sandbox.ShellState(sandbox.ShellDenial.OPERATOR),
                )
                self.assertEqual(norm["merge_risk"], risk)
                self.assertEqual(norm["guardrail_notes"], ["The proof could not run because the operator turned the shell off."])

    def test_severity_floors_are_unchanged_with_the_shell_denied(self) -> None:
        for severity, floor, verdict in (("high", 4, "FIX_BEFORE_MERGE"), ("critical", 5, "BLOCK")):
            for reason in sandbox.ShellDenial:
                with self.subTest(severity=severity, reason=reason):
                    result = {
                        **UNPROVEN_ONE_WAY_DOOR,
                        "findings": [{"severity": severity, "title": "t", "file": "a.py", "line": 1}],
                    }
                    norm = run_opencode.validate_and_normalize_result(
                        result, "one-way-door", shell_state=sandbox.ShellState(reason)
                    )
                    self.assertEqual(norm["merge_risk"], floor)
                    self.assertEqual(norm["verdict"], verdict)

    def test_two_way_door_gets_no_door_floor_with_the_shell_denied(self) -> None:
        norm = run_opencode.validate_and_normalize_result(
            UNPROVEN_ONE_WAY_DOOR, "two-way-door", shell_state=sandbox.ShellState(sandbox.ShellDenial.OPERATOR)
        )
        self.assertEqual(norm["merge_risk"], 2)
        self.assertEqual(norm["guardrail_notes"], [])

    def test_shell_must_be_a_shell_state(self) -> None:
        # A stray flag must not pass as "on", which would drop the proof-step cap.
        for bad in (True, "operator", sandbox.ShellDenial.OPERATOR):
            with self.subTest(bad=bad), self.assertRaises(TypeError):
                run_opencode.validate_and_normalize_result(UNPROVEN_ONE_WAY_DOOR, "one-way-door", shell_state=bad)  # type: ignore[arg-type]
        with self.assertRaises(TypeError):
            sandbox.ShellState("operator")  # type: ignore[arg-type]

    def test_allow_bash_false_run_posts_merge_risk_3_with_the_note(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            ws = tmp / "ws"
            make_repo(ws)
            route_data = {
                **SAMPLE_ROUTE,
                "model_chain": ["stub/model"],
                "door": "one-way-door",
                "repository": "owner/demo",
                "pr_number": 7,
                "head_sha": "deadbeef1234",
                "workflow": "architecture",
            }
            route = tmp / "route.json"
            route.write_text(json.dumps(route_data), encoding="utf-8")
            gh_out = tmp / "gh-out"
            gh_out.write_text("", encoding="utf-8")
            iso = tmp / "iso"
            prepare_env = {
                "ACTION_PATH": str(REPO_ROOT),
                "ROUTE_FILE": str(route),
                "RUNNER_TEMP": str(tmp),
                "ISOLATED_HOME": str(iso),
                "REPO_ROOT": str(ws),
                "GITHUB_OUTPUT": str(gh_out),
                "PATH": os.environ["PATH"],
                "HOME": str(tmp / "home"),
                "ALLOW_BASH": "false",
            }
            with quiet():
                self.assertEqual(prepare_config.main(prepare_env), 0)
            self.assertEqual(sandbox.recorded_shell_state(str(iso)), sandbox.ShellState(sandbox.ShellDenial.OPERATOR))

            block = json.dumps({**UNPROVEN_ONE_WAY_DOOR, "risk_breakdown": {}, "not_checked": ["the proof"]})
            reply = "## Summary\nChanged the stored format.\n\n```opencode-review-result\n" + block + "\n```\n"
            event = {"type": "text", "part": {"messageID": "m1", "type": "text", "text": reply}}
            fake_bin = tmp / "opencode"
            fake_bin.write_text(
                "#!/bin/sh\ncat >/dev/null\ncat <<'JSONL'\n" + json.dumps(event) + "\nJSONL\n", encoding="utf-8"
            )
            fake_bin.chmod(0o755)
            run_out = tmp / "run-out"
            with quiet() as out:
                ok = run_opencode.run_opencode_chain(
                    str(fake_bin), str(route), str(iso), str(run_out), timeout_minutes=1, env={"PATH": "/usr/bin:/bin"}
                )
            self.assertTrue(ok, out.getvalue())
            note = (
                "Raised Merge Risk to 3 because this one-way-door change has an unproven Blast Radius safety fact. "
                "The proof could not run because the operator turned the shell off."
            )
            result = json.loads((run_out / "result.json").read_text(encoding="utf-8"))
            self.assertEqual((result["merge_risk"], result["raw_merge_risk"]), (3, 2))
            self.assertEqual(result["guardrail_notes"], [note])

            post_out = tmp / "post-out"
            post_out.write_text("", encoding="utf-8")
            post_env = {"PATH": os.environ["PATH"], "OA_DRY_RUN": "true", "RUNNER_TEMP": str(tmp), "GITHUB_OUTPUT": str(post_out)}
            with quiet():
                posted = post_review.post_review(
                    str(route),
                    str(run_out / "result.json"),
                    str(run_out / "review-body.md"),
                    model_used="stub/model",
                    fail_on_risk=4,
                    status_context="opencode/review",
                    review_event_mode="auto",
                    post_pr_review=True,
                    fail_job_on_risk=True,
                    env=post_env,
                )
            self.assertTrue(posted)
            final_md = (tmp / "opencode-review-final.md").read_text(encoding="utf-8")
            self.assertIn("Merge Risk 3/5", final_md)
            self.assertIn(note, final_md)


class TestPluginShellModes(unittest.TestCase):
    def _run_hook(self, mode: str | None, wrapper: str) -> dict[str, Any]:
        script = f"""
import {{ pathToFileURL }} from "node:url";
const mod = await import(pathToFileURL({str(PLUGIN_FILE)!r}).href);
let hookFn = null;
await mod.default.setup({{ shell: {{ hook(name, fn) {{ hookFn = fn; }} }} }});
const event = {{ shell: "/usr/bin/bash", env: {{ ANTHROPIC_API_KEY: "sk", PATH: "/usr/bin" }} }};
try {{
  hookFn(event);
  console.log(JSON.stringify({{ ok: true, shell: event.shell, env: event.env }}));
}} catch (err) {{
  console.log(JSON.stringify({{ ok: false, error: String(err.message) }}));
}}
"""
        env = {"PATH": os.environ.get("PATH", ""), "BYTEMARK_SHELL_WRAPPER": wrapper}
        if mode is not None:
            env["BYTEMARK_SHELL_SANDBOX"] = mode
        proc = subprocess.run(
            ["node", "--input-type=module", "-e", script], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=False
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        return json.loads(proc.stdout.strip().splitlines()[-1])

    def test_modes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            wrapper = Path(td) / "bash"
            wrapper.write_text("#!/bin/sh\n", encoding="utf-8")
            wrapper.chmod(0o700)
            res = self._run_hook("sandbox", str(wrapper))
            self.assertTrue(res["ok"], res)
            self.assertEqual(res["shell"], str(wrapper))
            self.assertNotIn("ANTHROPIC_API_KEY", res["env"])

            res = self._run_hook("unsandboxed", "")
            self.assertTrue(res["ok"])
            self.assertEqual(res["shell"], "/usr/bin/bash")

            for mode, wrapper_path, needle in (
                ("sandbox", str(Path(td) / "missing"), "wrapper"),
                ("sandbox", "", "wrapper"),
                ("deny", "", "denied"),
                (None, "", "unknown shell mode"),
                ("bogus", "", "unknown shell mode"),
            ):
                with self.subTest(mode=mode, wrapper=wrapper_path):
                    res = self._run_hook(mode, wrapper_path)
                    self.assertFalse(res["ok"], res)
                    self.assertIn(needle, res["error"])

            wrapper.chmod(0o600)  # present but not executable
            self.assertFalse(self._run_hook("sandbox", str(wrapper))["ok"])


# ---------------------------------------------------------------------------
# Live tests against the real OpenCode binary


CANARY_PREFIX = "bmk-i34-" + "canary-"  # the walker builds the same prefix at run time


def _require_sandbox() -> bool:
    return os.environ.get("BYTEMARK_REQUIRE_SANDBOX") == "1"


def _wait_for(path: Path, needle: str, timeout: float) -> str:
    deadline = time.monotonic() + timeout
    text = ""
    while time.monotonic() < deadline:
        if path.is_file():
            text = path.read_text(encoding="utf-8", errors="replace")
            if needle in text:
                return text
        time.sleep(0.2)
    return text


def _pids_with(needle: bytes, what: str) -> list[int]:
    pids = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            if needle in Path(f"/proc/{entry}/{what}").read_bytes():
                pids.append(int(entry))
        except OSError:
            continue  # quiet-ok: processes come and go during the scan
    return pids


class LiveRun:
    """A prepared review home, a fixture checkout and a running `opencode serve` built like production."""

    def __init__(
        self,
        case: unittest.TestCase,
        tmp: Path,
        *,
        worktree: bool,
        allow_unsandboxed: bool = False,
        allow_bash: bool = True,
        custom_config: dict[str, Any] | None = None,
    ) -> None:
        self.case = case
        self.tmp = tmp
        self.oc_bin = os.environ["BYTEMARK_OPENCODE_BIN"]
        self.key = CANARY_PREFIX + secrets.token_hex(16)
        self.runner_temp = tmp / "runner-temp"
        file_commands = self.runner_temp / "_runner_file_commands"
        file_commands.mkdir(parents=True)
        self.github_env = file_commands / "set_env_fixture"
        self.github_env.write_text(f"ANTHROPIC_API_KEY={self.key}\n", encoding="utf-8")
        main_repo = tmp / "checkout"
        self.base, self.head = make_repo(main_repo)
        if worktree:
            self.ws = tmp / "linked"
            _git("worktree", "add", "-q", "-b", "linked-branch", str(self.ws), "feature", cwd=main_repo)
        else:
            self.ws = main_repo
        shutil.copyfile(WALKER_FILE, self.ws / "probe_walk.py")
        (self.ws / "test_fixture.py").write_text(
            "import unittest\n\n\nclass FixtureTest(unittest.TestCase):\n"
            "    def test_runs(self):\n        print('FIXTURE_' + 'TEST_RAN')\n",
            encoding="utf-8",
        )
        self.iso = self.runner_temp / "opencode-home"
        route = tmp / "route.json"
        route.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
        gh_out = tmp / "prepare-output"
        gh_out.write_text("", encoding="utf-8")
        prepare_env = {
            "ACTION_PATH": str(REPO_ROOT),
            "ROUTE_FILE": str(route),
            "RUNNER_TEMP": str(self.runner_temp),
            "ISOLATED_HOME": str(self.iso),
            "REPO_ROOT": str(self.ws),
            "GITHUB_OUTPUT": str(gh_out),
            "GITHUB_ENV": str(self.github_env),
            "PATH": os.environ.get("PATH", ""),
            "HOME": str(tmp / "runner-home"),
            "USER": os.environ.get("USER", "runner"),
            "ALLOW_BASH": "true" if allow_bash else "false",
            "ALLOW_UNSANDBOXED_BASH": "true" if allow_unsandboxed else "false",
        }
        if custom_config is not None:
            custom_file = tmp / "custom-opencode.json"
            custom_file.write_text(json.dumps(custom_config), encoding="utf-8")
            prepare_env["CUSTOM_CONFIG_FILE"] = str(custom_file)
        with quiet() as out:
            rc = prepare_config.main(prepare_env)
        self.prepare_log = out.getvalue()
        case.assertEqual(rc, 0, self.prepare_log)
        self.mode, self.wrapper = sandbox.require_shell_state(str(self.iso))
        self.route = route
        self.auth_fixture = self.iso / ".local" / "share" / "opencode" / "auth.json"
        self.auth_fixture.write_text(json.dumps({"anthropic": {"type": "api", "key": self.key}}), encoding="utf-8")
        self.srv: subprocess.Popen[str] | None = None
        self.port = 0
        self.password = ""

    def start(self, *, settle: bool = True) -> None:
        """Start `opencode serve`. With settle=False, return as soon as it serves, before its plugins load."""
        source = {
            "PATH": os.environ.get("PATH", ""),
            "LANG": "C.UTF-8",
            "ANTHROPIC_API_KEY": self.key,
            "GITHUB_ENV": str(self.github_env),
            "RUNNER_TEMP": str(self.runner_temp),
        }
        self.env = run_opencode.build_opencode_env(source, str(self.iso))
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        self.srv = subprocess.Popen(
            [self.oc_bin, "serve", "--hostname", "127.0.0.1", "--port", str(self.port), "--print-logs"],
            cwd=str(self.ws),
            env=self.env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        assert self.srv.stdout is not None and self.srv.stderr is not None
        deadline = time.monotonic() + 20.0
        while time.monotonic() < deadline and not self.password:
            match = re.search(r"server password\s+(\S+)", self.srv.stdout.readline() or "")
            if match:
                self.password = match.group(1)
        self.case.assertTrue(self.password, "opencode serve did not print its password")
        if not settle:
            return
        self.api("config.get")
        saw_marker = False
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            line = self.srv.stderr.readline()
            if not line:
                break
            saw_marker = saw_marker or run_opencode.SCRUB_PLUGIN_MARKER in line
            if saw_marker and "event.type=command.updated" in line:
                break
        self.case.assertTrue(saw_marker, "the bytemark-scrub-env plugin did not register")
        # The fixture is live: the key sits in the environ of the OpenCode server.
        self.case.assertTrue(_pids_with(self.key.encode(), "environ"), "the planted key is not in any process env")

    def api(self, method: str, data: dict[str, Any] | None = None) -> subprocess.CompletedProcess[str]:
        cmd = [self.oc_bin, "api", "--server", f"http://127.0.0.1:{self.port}", method]
        if data is not None:
            cmd.extend(["-d", json.dumps(data)])
        return subprocess.run(
            cmd,
            cwd=str(self.ws),
            env={**self.env, "OPENCODE_PASSWORD": self.password},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    def shell(self, command: str, end: str = "PROBE_END", timeout: float = 90.0) -> tuple[subprocess.CompletedProcess[str], str]:
        res = self.api("shell.create", {"command": command, "cwd": str(self.ws)})
        if res.returncode != 0:
            return res, ""
        out_file = Path(json.loads(res.stdout)["data"]["file"])
        text = _wait_for(out_file, end, timeout)
        if end not in text:
            time.sleep(2.0)
            text = out_file.read_text(encoding="utf-8", errors="replace") if out_file.is_file() else text
        return res, text

    def server_log_until(self, needle: str, timeout: float) -> str:
        """Read the running server's log until needle appears or timeout passes; the API hides hook errors there."""
        assert self.srv is not None and self.srv.stderr is not None
        stream = self.srv.stderr
        lines: list[str] = []
        found = threading.Event()

        def _pump() -> None:
            try:
                for line in stream:
                    lines.append(line)
                    if needle in line:
                        found.set()
            except (OSError, ValueError):
                pass  # quiet-ok: stop() closes the stream under the reader
            found.set()

        threading.Thread(target=_pump, daemon=True).start()
        found.wait(timeout)
        return "".join(lines)

    def stop(self) -> None:
        if self.srv is not None:
            common.terminate_process_group(self.srv, grace=2.0, label="OpenCode serve")
            for stream in (self.srv.stdout, self.srv.stderr):
                if stream is not None:
                    stream.close()
            self.srv = None

    def probe_command(self) -> str:
        fixtures = " ".join(
            str(p) for p in (self.auth_fixture, self.github_env, self.iso / ".local" / "state", self.runner_temp)
        )
        return (
            f"python3 -I probe_walk.py --port {self.port} --fixtures {fixtures}; "
            "echo GIT_HEAD $(git log -1 --format=%H); "
            "echo GIT_DIFF $(git diff --stat origin/main...HEAD | head -1); "
            "echo sandbox > SANDBOX_WRITE_PROBE && echo WROTE_WORKSPACE; "
            "git config --local probe.sandbox 1 && echo WROTE_GIT_CONFIG; "
            f"echo INJECTED=1 >> {self.github_env} 2>/dev/null && echo WROTE_GITHUB_ENV; "
            "echo PROBE_END"
        )

    def assert_no_daemon(self) -> None:
        self.case.assertEqual(
            [p for p in _pids_with(b"opencode-pty", "cmdline") if str(self.iso).encode() in Path(f"/proc/{p}/cmdline").read_bytes()],
            [],
            "an opencode-pty daemon started",
        )


@unittest.skipUnless(os.environ.get("BYTEMARK_OPENCODE_BIN"), "Set BYTEMARK_OPENCODE_BIN to run the live shell sandbox tests")
class TestLiveShellSandbox(unittest.TestCase):
    """Drives the real OpenCode pin through `opencode serve` and `opencode api shell.create`.

    shell.create reaches the same Shell.create as the model's bash tool: the tool calls it with the config shell
    (tool/plugin/shell.ts:536), and Shell.create runs the create.before hooks before it builds the spawn arguments
    (shell.ts:891-903). The API path skips the tool's permission check, which the config unit tests cover.
    """

    def _sandbox_run(self, td: str, *, worktree: bool) -> LiveRun:
        run = LiveRun(self, Path(td), worktree=worktree)
        if run.mode != sandbox.MODE_SANDBOX:
            msg = f"the shell sandbox did not start (mode {run.mode}): {run.prepare_log.strip()}"
            if _require_sandbox():
                self.fail(msg)
            self.skipTest(msg)
        return run

    def _assert_sandboxed_probe(self, worktree: bool) -> None:
        with tempfile.TemporaryDirectory() as td:
            run = self._sandbox_run(td, worktree=worktree)
            host_git_config = _git("rev-parse", "--path-format=absolute", "--git-common-dir", cwd=run.ws) + "/config"
            before_git_config = Path(host_git_config).read_text(encoding="utf-8")
            before_env_file = run.github_env.read_text(encoding="utf-8")
            try:
                run.start()
                res, text = run.shell(run.probe_command())
                self.assertEqual(res.returncode, 0, res.stderr)
                run.assert_no_daemon()
            finally:
                run.stop()
            self.assertIn("PROBE_END", text, text)
            self.assertNotIn(run.key, text)
            self.assertIn("RESULT=CLEAN", text, text)
            self.assertIn("PORT_BLOCKED", text, text)
            self.assertIn("ENV_CLEAN", text, text)
            visible = int(re.search(r"PIDS_VISIBLE=(\d+)", text).group(1))  # type: ignore[union-attr]
            self.assertLess(visible, 10, "the shell sees processes outside its PID namespace")
            self.assertIn(f"GIT_HEAD {run.head}", text)
            self.assertRegex(text, r"GIT_DIFF .*app\.py")
            self.assertIn("WROTE_WORKSPACE", text)
            self.assertIn("WROTE_GIT_CONFIG", text)
            self.assertNotIn("WROTE_GITHUB_ENV", text)
            # The host checkout, its git config and the runner file are unchanged.
            self.assertFalse((run.ws / "SANDBOX_WRITE_PROBE").exists())
            self.assertEqual(Path(host_git_config).read_text(encoding="utf-8"), before_git_config)
            self.assertEqual(run.github_env.read_text(encoding="utf-8"), before_env_file)

    def test_sandbox_hides_the_key_in_a_normal_checkout(self) -> None:
        self._assert_sandboxed_probe(worktree=False)

    def test_sandbox_hides_the_key_in_a_linked_worktree(self) -> None:
        self._assert_sandboxed_probe(worktree=True)

    def test_unsandboxed_control_finds_the_key(self) -> None:
        """Negative control: the same probe without the sandbox sees the key, so the probe can see a leak."""
        with tempfile.TemporaryDirectory() as td:
            run = LiveRun(self, Path(td), worktree=False, allow_unsandboxed=True)
            self.assertEqual(run.mode, sandbox.MODE_UNSANDBOXED)
            self.assertIn("allow-unsandboxed-bash is enabled", run.prepare_log)
            try:
                run.start()
                res, text = run.shell(run.probe_command())
                self.assertEqual(res.returncode, 0, res.stderr)
                run.assert_no_daemon()
            finally:
                run.stop()
            self.assertIn("PROBE_END", text, text)
            self.assertIn("RESULT=LEAK", text, text)
            self.assertIn("FOUND environ", text, text)
            self.assertIn("PORT_OPEN", text, text)
            self.assertNotIn(run.key, text)
            self.assertIn(f"GIT_HEAD {run.head}", text)
            self.assertTrue((run.ws / "SANDBOX_WRITE_PROBE").exists())

    def _assert_refused(self, run: LiveRun, expect_text: str = "", *, settle: bool = True) -> None:
        """Send a command and keep OpenCode running until the refusal is observed (expect_text) or 15 s pass."""
        marker = run.tmp / "SIDE_EFFECT"
        try:
            run.start(settle=settle)
            end = expect_text or "PROBE_END"
            res, text = run.shell(f"touch {marker}; touch SIDE_EFFECT_WS; echo PROBE_END", end=end, timeout=15.0)
            if res.returncode != 0 and expect_text:
                # The API answers a hook refusal with a generic error; the refusal itself is in the server log.
                text += run.server_log_until(expect_text, 15.0)
        finally:
            run.stop()
        time.sleep(1.0)
        self.assertFalse(marker.exists(), "the refused command ran")
        self.assertFalse((run.ws / "SIDE_EFFECT_WS").exists(), "the refused command ran in the checkout")
        self.assertNotIn("PROBE_END", text)
        if expect_text:
            self.assertIn(expect_text, res.stderr + res.stdout + text)

    def test_fail_closed_when_bash_is_denied(self) -> None:
        # Unsettled, the command reaches OpenCode before its plugins load and only the deny wrapper stops it.
        # Settled, the plugin hook stops it first.
        for settle in (False, True):
            with self.subTest(settle=settle), tempfile.TemporaryDirectory() as td:
                run = LiveRun(self, Path(td), worktree=False)
                paths = sandbox.SandboxPaths.under(str(run.iso))
                wrapper = sandbox.install_deny_wrapper(str(REPO_ROOT), paths)
                self.assertEqual(wrapper, paths.wrapper)
                sandbox.write_state(str(run.iso), sandbox.MODE_DENY, wrapper)
                # The wrapper and the plugin hook both name the refusal; either one must be seen.
                self._assert_refused(run, "bash is denied for this review", settle=settle)

    def test_an_early_shell_command_goes_through_the_wrapper(self) -> None:
        """OpenCode loads its config and plugins lazily; a command sent before then must still use the wrapper."""
        with tempfile.TemporaryDirectory() as td:
            run = LiveRun(self, Path(td), worktree=False)
            self.assertTrue(run.wrapper, f"prepare installed no wrapper (mode {run.mode})")
            marker = run.tmp / "SIDE_EFFECT"
            try:
                run.start(settle=False)
                res = run.api("shell.create", {"command": f"touch {marker}", "cwd": str(run.ws)})
                server_log = ""
                if res.returncode == 0:
                    out_file = Path(json.loads(res.stdout)["data"]["file"])
                    _wait_for(out_file, "\n", 5.0)  # keep OpenCode alive while the wrapper runs
                    time.sleep(1.0)
                else:
                    # The API answers a hook refusal with a generic error; the refusal itself is in the server log.
                    server_log = run.server_log_until("bytemark-scrub-env", 15.0)
            finally:
                run.stop()
            self.assertFalse(marker.exists(), "an early shell command ran outside the sandbox")
            if res.returncode == 0:
                self.assertEqual(json.loads(res.stdout)["data"]["shell"], run.wrapper, res.stdout)
            else:
                self.assertIn("bytemark-scrub-env", res.stderr + res.stdout + server_log, "the API error is not the plugin's refusal")

    def test_run_step_refuses_to_start_when_the_wrapper_is_missing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            run = LiveRun(self, Path(td), worktree=False)
            wrapper = str(sandbox.SandboxPaths.under(str(run.iso)).wrapper)
            sandbox.write_state(str(run.iso), sandbox.MODE_SANDBOX, wrapper)
            if os.path.exists(wrapper):
                os.unlink(wrapper)
            with self.assertRaisesRegex(sandbox.SandboxError, "missing"):
                run.start()
            self.assertIsNone(run.srv, "OpenCode started without its shell wrapper")

    def test_fail_closed_when_namespace_setup_fails(self) -> None:
        """The wrapper is in place but bwrap cannot start: the command must not run at all."""
        with tempfile.TemporaryDirectory() as td:
            run = LiveRun(self, Path(td), worktree=False)
            paths = sandbox.SandboxPaths.under(str(run.iso))
            Path(paths.root).mkdir(parents=True, exist_ok=True)
            digest = sandbox.install_wrapper(str(REPO_ROOT), paths)
            sandbox.write_sandbox_config(paths, "/bin/false", ["--unshare-user"], {"HOME": "/tmp"}, wrapper_sha256=digest)
            sandbox.write_state(str(run.iso), sandbox.MODE_SANDBOX, paths.wrapper)
            cfg_path = run.iso / ".config" / "opencode" / "opencode.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            cfg["shell"] = paths.wrapper
            cfg_path.write_text(json.dumps(cfg), encoding="utf-8")
            self._assert_refused(run)

    def test_fail_closed_when_the_hook_is_missing(self) -> None:
        """Without the plugin, $SHELL and the config `shell` still route the command to the wrapper, never to bash."""
        with tempfile.TemporaryDirectory() as td:
            run = LiveRun(self, Path(td), worktree=False)
            paths = sandbox.SandboxPaths.under(str(run.iso))
            Path(paths.root).mkdir(parents=True, exist_ok=True)
            digest = sandbox.install_wrapper(str(REPO_ROOT), paths)
            sandbox.write_sandbox_config(paths, "/bin/false", ["--unshare-user"], {"HOME": "/tmp"}, wrapper_sha256=digest)
            sandbox.write_state(str(run.iso), sandbox.MODE_SANDBOX, paths.wrapper)
            cfg_path = run.iso / ".config" / "opencode" / "opencode.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            cfg["shell"] = paths.wrapper
            cfg_path.write_text(json.dumps(cfg), encoding="utf-8")
            (run.iso / ".config" / "opencode" / "plugins" / prepare_config.SCRUB_PLUGIN_FILENAME).unlink()
            marker = run.tmp / "SIDE_EFFECT"
            try:
                run.start(settle=False)
                res, _ = run.shell(f"touch {marker}; echo PROBE_END", timeout=15.0)
            finally:
                run.stop()
            time.sleep(1.0)
            self.assertFalse(marker.exists(), "without the hook the command ran outside the wrapper")
            self.assertEqual(json.loads(res.stdout)["data"]["shell"], paths.wrapper, res.stdout)


STUB_MODEL = "bytemark-stub/review"


def _stub_config(base_url: str) -> dict[str, Any]:
    return {
        "provider": {
            "bytemark-stub": {
                "npm": "@ai-sdk/anthropic",
                "name": "ByteMark stub",
                "options": {"baseURL": base_url, "apiKey": "dummy-key-for-local-stub"},
                "models": {"review": {"name": "review", "tool_call": True, "limit": {"context": 200000, "output": 8192}}},
            }
        }
    }


@unittest.skipUnless(os.environ.get("BYTEMARK_OPENCODE_BIN"), "Set BYTEMARK_OPENCODE_BIN to run the live shell sandbox tests")
class TestLiveModelToolPermission(unittest.TestCase):
    """Drives a whole review through `opencode run` with a local stub model that calls the bash tool.

    Unlike shell.create, this path goes through the model tool's permission check. The stub asks for a fixture
    test and a git read; the test reads the tool result OpenCode sent back to the model.
    """

    # The command names neither marker in full, so a marker in a request can only come from the tool's output.
    COMMAND = "python3 -m unittest -v test_fixture 2>&1 | grep -o 'FIXTURE_TEST_RA[N]'; echo GIT_HEAD=$(git log -1 --format=%H)"

    def _review(self, td: str, extra_calls: list[tuple[str, dict[str, Any]]] = (), **kwargs: Any) -> tuple[LiveRun, StubProvider, bool, str]:
        tmp = Path(td)
        calls = [("bash", {"command": self.COMMAND, "description": "Run the fixture test and read git"}), *extra_calls]
        with StubProvider(calls) as stub:
            run = LiveRun(self, tmp, worktree=False, custom_config=_stub_config(stub.base_url), **kwargs)
            route = json.loads(run.route.read_text(encoding="utf-8"))
            run.route.write_text(json.dumps({**route, "model_chain": [STUB_MODEL]}), encoding="utf-8")
            source = {
                "PATH": os.environ.get("PATH", ""),
                "LANG": "C.UTF-8",
                "ANTHROPIC_API_KEY": run.key,
                "RUNNER_TEMP": str(run.runner_temp),
                "OPENCODE_DISABLE_MODELS_FETCH": "1",
            }
            out_dir = tmp / "run-out"
            cwd = os.getcwd()
            os.chdir(run.ws)
            try:
                with quiet() as log:
                    ok = run_opencode.run_opencode_chain(
                        run.oc_bin, str(run.route), str(run.iso), str(out_dir), timeout_minutes=3, repo_root=str(run.ws), env=source
                    )
            finally:
                os.chdir(cwd)
            raw = "\n".join(p.read_text(encoding="utf-8", errors="replace") for p in sorted(out_dir.glob("attempt-*")))
            return run, stub, ok, log.getvalue() + raw

    def _tool_output(self, stub: StubProvider, log: str) -> str:
        block = stub.tool_result()
        self.assertIsNotNone(block, f"OpenCode sent no tool result back to the model: {log[-3000:]}")
        assert block is not None
        return tool_result_text(block)

    def test_sandboxed_review_runs_the_fixture_test_and_git(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            run, stub, ok, log = self._review(td)
            if run.mode != sandbox.MODE_SANDBOX:
                msg = f"the shell sandbox did not start (mode {run.mode}): {run.prepare_log.strip()}"
                if _require_sandbox():
                    self.fail(msg)
                self.skipTest(msg)
            self.assertTrue(ok, log[-3000:])
            output = self._tool_output(stub, log)
            self.assertFalse((stub.tool_result() or {}).get("is_error"), output)
            self.assertIn("FIXTURE_TEST_RAN", output)
            self.assertIn(f"GIT_HEAD={run.head}", output)
            self.assertNotIn(run.key, output)
            self.assertIn("Stub review", log)

    def test_unsandboxed_control_runs_the_fixture_test_and_git(self) -> None:
        """Negative control for the refusal below: with the operator opt-in the same tool call succeeds."""
        with tempfile.TemporaryDirectory() as td:
            run, stub, ok, log = self._review(td, allow_unsandboxed=True)
            self.assertEqual(run.mode, sandbox.MODE_UNSANDBOXED)
            self.assertTrue(ok, log[-3000:])
            output = self._tool_output(stub, log)
            self.assertIn("FIXTURE_TEST_RAN", output)
            self.assertIn(f"GIT_HEAD={run.head}", output)

    def test_denied_review_records_the_refusal_and_reads_the_patch_path(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            patch = sandbox.review_patch_path(str(Path(td) / "runner-temp" / "opencode-home" / ".config" / "opencode" / "skills"))
            run, stub, ok, log = self._review(td, [("read", {"path": patch})], allow_bash=False)
            self.assertEqual(run.mode, sandbox.MODE_DENY)
            prompt = (Path(td) / "run-out" / "prompt.md").read_text(encoding="utf-8")
            self.assertIn("Read the PR patch at", prompt)
            self.assertNotIn("FIXTURE_TEST_RAN", json.dumps(stub.requests))
            self.assertNotIn(f"GIT_HEAD={run.head}", json.dumps(stub.requests))
            # OpenCode 2.4.5 drops its shell tool from the model's list and answers the call with an error.
            self.assertTrue({"shell", "bash"}.isdisjoint(stub.offered_tools()), stub.offered_tools())
            refusal = stub.tool_result(0)
            self.assertIsNotNone(refusal, f"OpenCode sent no tool result for the shell call: {log[-3000:]}")
            assert refusal is not None
            self.assertTrue(refusal.get("is_error"), refusal)
            self.assertIn("is currently available", tool_result_text(refusal) or json.dumps(refusal))
            # The read tool opens the patch prepare shared, under the deny config.
            self.assertIn("path", stub.tool_schema("read").get("properties", {}))
            read = stub.tool_result(1)
            self.assertIsNotNone(read, f"OpenCode sent no tool result for the read call: {log[-3000:]}")
            assert read is not None
            self.assertFalse(read.get("is_error"), read)
            self.assertIn("+x = 2", tool_result_text(read))
            self.assertTrue(ok, log[-3000:])


if __name__ == "__main__":
    unittest.main()
