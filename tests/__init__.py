"""ByteMark Python unittest suite and its shared helpers."""

from __future__ import annotations

import atexit
import io
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from typing import Any
from unittest import mock

from bytemark import sandbox

_PREPARE_GIT_REPO: str | None = None
_mkdtemp = tempfile.mkdtemp


def _mkdtemp_without_scan_leaks(suffix: Any = None, prefix: Any = None, dir: Any = None) -> Any:
    """Refuse a scan folder in the system temp folder.

    The route and scans steps leave that folder for later steps, so only a RUNNER_TEMP or SCANS_DIR that the test
    owns removes it.
    """
    if str(prefix).startswith("bytemark-scans"):
        if dir is None or os.path.realpath(dir) == os.path.realpath(tempfile.gettempdir()):
            raise AssertionError("Set RUNNER_TEMP or SCANS_DIR in the test's env to a folder that the test removes.")
    return _mkdtemp(suffix, prefix, dir)


tempfile.mkdtemp = _mkdtemp_without_scan_leaks


def prepare_git_repo() -> str:
    """Return a small read-only git repo with origin/main and a changed HEAD for prepare's trusted diff."""
    global _PREPARE_GIT_REPO
    if _PREPARE_GIT_REPO is not None:
        return _PREPARE_GIT_REPO
    root = Path(tempfile.mkdtemp(prefix="bytemark-prepare-repo."))
    env = {
        "PATH": os.environ.get("PATH", ""),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_AUTHOR_NAME": "t",
        "GIT_AUTHOR_EMAIL": "t@example.invalid",
        "GIT_COMMITTER_NAME": "t",
        "GIT_COMMITTER_EMAIL": "t@example.invalid",
    }

    def git(*args: str) -> str:
        proc = subprocess.run(
            ["git", "-C", str(root), *args],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"git {' '.join(args)} failed: {proc.stderr}")
        return proc.stdout.strip()

    git("init", "-q", "-b", "main")
    (root / "app.py").write_text("x = 1\n", encoding="utf-8")
    git("add", "app.py")
    git("commit", "-qm", "base")
    git("update-ref", "refs/remotes/origin/main", git("rev-parse", "HEAD"))
    git("checkout", "-q", "-b", "feature")
    (root / "app.py").write_text("x = 2\n", encoding="utf-8")
    git("commit", "-qam", "head")
    _PREPARE_GIT_REPO = str(root)
    atexit.register(shutil.rmtree, _PREPARE_GIT_REPO, ignore_errors=True)
    return _PREPARE_GIT_REPO


def prepare_main_env(
    action_path: str,
    route_file: str,
    isolated_home: str,
    *,
    extra_skills_dir: str = "",
    extra_agents_dir: str = "",
    custom_config_file: str = "",
    allow_bash_commands: bool = True,
    allow_web_tools: bool = False,
    repo_root: str = "",
) -> dict[str, str]:
    """Build a production prepare env; allow-bash uses the unsandboxed opt-in so tests need no bwrap."""
    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": os.environ.get("HOME", ""),
        "ACTION_PATH": action_path,
        "ROUTE_FILE": route_file,
        "ISOLATED_HOME": isolated_home,
        "REPO_ROOT": repo_root or prepare_git_repo(),
        "ALLOW_BASH": "true" if allow_bash_commands else "false",
        "ALLOW_UNSANDBOXED_BASH": "true" if allow_bash_commands else "false",
    }
    if extra_skills_dir:
        env["EXTRA_SKILLS_DIR"] = extra_skills_dir
    if extra_agents_dir:
        env["EXTRA_AGENTS_DIR"] = extra_agents_dir
    if custom_config_file:
        env["CUSTOM_CONFIG_FILE"] = custom_config_file
    if allow_web_tools:
        env["ALLOW_WEB_TOOLS"] = "true"
    return env


def prepare_home_via_main(
    action_path: str,
    route_file: str,
    isolated_home: str,
    *,
    extra_skills_dir: str = "",
    extra_agents_dir: str = "",
    custom_config_file: str = "",
    allow_bash_commands: bool = True,
    allow_web_tools: bool = False,
    repo_root: str = "",
) -> str:
    """Run the production prepare entry point for config tests and return the opencode.json path."""
    from bytemark import prepare_config

    env = prepare_main_env(
        action_path,
        route_file,
        isolated_home,
        extra_skills_dir=extra_skills_dir,
        extra_agents_dir=extra_agents_dir,
        custom_config_file=custom_config_file,
        allow_bash_commands=allow_bash_commands,
        allow_web_tools=allow_web_tools,
        repo_root=repo_root,
    )
    err = io.StringIO()
    with redirect_stderr(err):
        rc = prepare_config.main(env)
    if rc != 0:
        raise AssertionError(f"prepare_config.main returned {rc}: {err.getvalue().strip()}")
    return str(Path(isolated_home) / ".config" / "opencode" / "opencode.json")


def patch_unprepared_shell_state() -> None:
    """For a module whose tests drive the run step without prepare, treat a missing shell state as unsandboxed.

    Production refuses to start OpenCode without the state prepare records (tests/test_shell_sandbox.py covers
    that). These tests check the model chain, not the shell, so they get the operator opt-in mode, which sets no
    wrapper. A state file that exists is still checked as in production.
    """
    real = sandbox._read_shell_record

    def _require(isolated_home: str) -> tuple[str, str, object]:
        if not os.path.lexists(sandbox.SandboxPaths.under(isolated_home).state):
            return sandbox.MODE_UNSANDBOXED, "", None
        return real(isolated_home)

    patcher = mock.patch.object(sandbox, "_read_shell_record", _require)
    patcher.start()
    unittest.addModuleCleanup(patcher.stop)


def load_scan_grade_fixture() -> dict[str, Any]:
    path = Path(__file__).resolve().parent / "fixtures" / "scan-grade-parity.json"
    return json.loads(path.read_text(encoding="utf-8"))


def scan_grade_case(fixture: dict[str, Any], case_id: str) -> dict[str, Any]:
    for case in fixture["cases"]:
        if case["id"] == case_id:
            return case
    raise KeyError(f"scan-grade-parity fixture has no case {case_id!r}")


def expected_scan_review_row(
    fixture: dict[str, Any],
    *,
    complete: int = 0,
    partial: int = 0,
    failed: int = 0,
    phase_incomplete: bool = False,
) -> str:
    wording = fixture["review_comment"]
    counts = [
        wording["grade_count_format"].format(count=count, label=wording["grade_labels"][grade])
        for grade, count in (("complete", complete), ("partial", partial), ("failed", failed))
        if count
    ]
    if counts and phase_incomplete:
        value = f"{wording['count_joiner'].join(counts)}{wording['phase_incomplete_suffix']}"
    elif counts:
        value = wording["count_joiner"].join(counts)
    else:
        value = wording["phase_incomplete_only"]
    return wording["scans_row_format"].format(value=value)


def expected_scan_review_line(fixture: dict[str, Any], case_id: str) -> str:
    case = scan_grade_case(fixture, case_id)
    return fixture["review_comment"]["status_line_format"].format(
        skill=case["skill"], scan=case["scan"], detail=case["expected_detail"]
    )


BYTEMARK_LOGIN = "github-actions[bot]"


def stored_review(name: str = "bytemark", *, login: str = BYTEMARK_LOGIN, **fields: Any) -> dict[str, Any]:
    """Return a ByteMark review as the reviews API lists it. `fields` replace fields of its review state."""
    state = {
        "version": 1,
        "reviewed_sha": "aaaa1111",
        "workflow": "feature",
        "matched_workflows": ["feature"],
        "door": "two-way-door",
        "review_mode": "initial",
        "model": "opencode/test",
        "merge_risk": 1,
        "max_severity": "none",
        "verdict": "CLEAN",
        "blast_radius_proven": True,
        "open_findings": [],
        **fields,
    }
    return {
        "body": f"Review body\n\n<!-- {name}-state: {json.dumps(state)} -->\n",
        "user": {"login": login, "type": "Bot"},
        "author_association": "NONE",
    }
