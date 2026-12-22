"""Tests for issue #68: harness engine, FF-0002-5, contract tests, warnings, routing, and bwrap."""

from __future__ import annotations

import ast
import copy
import hashlib
import http.server
import io
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from collections.abc import Callable
from contextlib import redirect_stderr, redirect_stdout
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from unittest import mock

import jsonschema
import yaml

from bytemark import collect_logs, common, harness, post_review, prepare_config, route, run_opencode, sandbox
from tests.harness_stubs import (
    FIXTURE_DIR,
    SUPPORTED_HELP,
    make_recording_release_server,
    stub_harness_bytes,
    write_exec,
    write_exec_bytes,
    write_stub_harness,
)
from tests.test_action_wiring import eval_if, interpolate
from tests.test_run_and_post import SAMPLE_ROUTE

REPO_ROOT = Path(__file__).resolve().parent.parent
ACTION_YML = REPO_ROOT / "action.yml"
RESULT_SCHEMA = json.loads(run_opencode.RESULT_SCHEMA_PATH.read_text(encoding="utf-8"))
RESULT_VALIDATOR = jsonschema.Draft202012Validator(RESULT_SCHEMA)
REVIEW_CONFIG_SCHEMA = json.loads((REPO_ROOT / "harness" / "schemas" / "review.schema.json").read_text(encoding="utf-8"))
REVIEW_CONFIG_VALIDATOR = jsonschema.Draft202012Validator(REVIEW_CONFIG_SCHEMA)

# Reviewed action.yml step list for FF-0002-5. Any change to step order, command, or uses ref
# requires explicit review here.
REVIEWED_ACTION_STEPS: tuple[dict[str, str], ...] = (
    {
        "id": "python-check",
        "name": "Check Python 3.10+",
        "kind": "run",
        "run": (
            "if command -v python3 >/dev/null 2>&1 && python3 -I -c "
            "'import sys; raise SystemExit(0 if sys.version_info >= (3, 10) else 1)' 2>/dev/null; then\n"
            '  echo "ok=true" >> "${GITHUB_OUTPUT}"\n'
            "else\n"
            '  echo "ok=false" >> "${GITHUB_OUTPUT}"\n'
            "fi\n"
        ),
    },
    {"id": "", "name": "Set up Python 3.12", "kind": "uses", "uses": "actions/setup-python@v7"},
    {"id": "app-token", "name": "Mint GitHub App token (optional)", "kind": "uses", "uses": "actions/create-github-app-token@v3"},
    {"id": "route", "name": "Route PR workflow, door, and re-review mode", "kind": "dispatch", "cmd": "route"},
    {"id": "engine-warnings", "name": "Check engine-specific inputs", "kind": "dispatch", "cmd": "harness-warnings"},
    {"id": "ensure-rg", "name": "Ensure ripgrep (rg) is installed for the harness grep tool", "kind": "dispatch", "cmd": "ensure-rg"},
    {"id": "version", "name": "Resolve OpenCode version", "kind": "dispatch", "cmd": "version"},
    {"id": "cache", "name": "Cache OpenCode installation", "kind": "uses", "uses": "actions/cache@v6"},
    {"id": "install", "name": "Install OpenCode CLI", "kind": "dispatch", "cmd": "install"},
    {"id": "prepare", "name": "Prepare isolated OpenCode config and workflow skills", "kind": "dispatch", "cmd": "prepare"},
    {"id": "", "name": "Set pending commit status", "kind": "dispatch", "cmd": "pending"},
    {"id": "scans", "name": "Run skill scans", "kind": "dispatch", "cmd": "scans"},
    {"id": "run", "name": "Run OpenCode review", "kind": "dispatch", "cmd": "run"},
    {"id": "harness-run", "name": "Run harness review", "kind": "dispatch", "cmd": "harness-run"},
    {"id": "harness-normalize", "name": "Normalize harness review result", "kind": "dispatch", "cmd": "harness-normalize"},
    {"id": "post", "name": "Post PR review and update commit status", "kind": "dispatch", "cmd": "post"},
    {"id": "finalize", "name": "Finalize commit status if review did not finish", "kind": "dispatch", "cmd": "finalize"},
    {"id": "collect-logs", "name": "Collect and redact OpenCode logs", "kind": "dispatch", "cmd": "collect-logs"},
    {"id": "upload-logs", "name": "Upload OpenCode logs artifact", "kind": "uses", "uses": "actions/upload-artifact@v7"},
    {"id": "", "name": "Clean up isolated OpenCode home", "kind": "run", "run": 'rm -rf -- "${ISOLATED_HOME}"'},
)


@dataclass(frozen=True)
class ExecEvent:
    pid: int
    syscall: str
    path: str
    argv: tuple[str, ...]
    retval: str


class StraceParseError(AssertionError):
    """Raised when a strace log is incomplete, abbreviated, unparsable, or unresolved."""


def _parse_c_string(text: str, start: int) -> tuple[str, int]:
    """Parse one C-escaped double-quoted strace string starting at `start` (pointing at `"`)."""
    if start >= len(text) or text[start] != '"':
        raise StraceParseError(f"Expected opening quote at offset {start} in: {text[:120]!r}")
    idx = start + 1
    out = bytearray()
    while idx < len(text):
        ch = text[idx]
        if ch == '"':
            idx += 1
            if text[idx : idx + 3] == "...":
                raise StraceParseError(f"Abbreviated strace string detected: {text[:200]!r}")
            return out.decode("utf-8", errors="surrogateescape"), idx
        if ch == "\\":
            idx += 1
            if idx >= len(text):
                raise StraceParseError("Truncated escape in strace string")
            esc = text[idx]
            simple = {"n": 0x0A, "r": 0x0D, "t": 0x09, "\\": 0x5C, '"': 0x22, "'": 0x27, "a": 0x07, "b": 0x08, "f": 0x0C, "v": 0x0B}
            if esc in simple:
                out.append(simple[esc])
                idx += 1
            elif esc == "x" and idx + 2 < len(text):
                out.append(int(text[idx + 1 : idx + 3], 16))
                idx += 3
            elif esc in "01234567":
                end = idx + 1
                while end < min(idx + 3, len(text)) and text[end] in "01234567":
                    end += 1
                out.append(int(text[idx:end], 8) & 0xFF)
                idx = end
            else:
                out.extend(esc.encode("utf-8"))
                idx += 1
        else:
            out.extend(ch.encode("utf-8"))
            idx += 1
    raise StraceParseError(f"Unterminated string in strace record: {text[:200]!r}")


def _parse_strace_argv(text: str, start: int) -> tuple[tuple[str, ...], int]:
    """Parse a strace `["a", "b", ...]` argv array starting at `[`."""
    if start >= len(text) or text[start] != "[":
        raise StraceParseError(f"Expected '[' for argv at offset {start} in: {text[:160]!r}")
    idx = start + 1
    items: list[str] = []
    while idx < len(text):
        while idx < len(text) and text[idx] in " \t":
            idx += 1
        if idx >= len(text):
            raise StraceParseError("Unterminated argv array in strace record")
        if text[idx] == "]":
            return tuple(items), idx + 1
        if text[idx : idx + 3] == "...":
            raise StraceParseError(f"Abbreviated argv array in strace record: {text[:200]!r}")
        arg, idx = _parse_c_string(text, idx)
        items.append(arg)
        while idx < len(text) and text[idx] in " \t":
            idx += 1
        if idx < len(text) and text[idx] == ",":
            idx += 1
        elif idx < len(text) and text[idx] == "]":
            continue
        else:
            raise StraceParseError(f"Unexpected token in strace argv at offset {idx}: {text[idx : idx + 40]!r}")
    raise StraceParseError("Unterminated argv array in strace record")


def _parse_exec_call(pid: int, syscall: str, body: str, retval: str) -> ExecEvent:
    idx = 0
    if syscall == "execve":
        path, idx = _parse_c_string(body, idx)
    elif syscall == "execveat":
        # Format: AT_FDCWD, "/path", [...] OR 3</resolved/path>, "", [...]
        comma = body.find(",")
        if comma < 0:
            raise StraceParseError(f"Malformed execveat dirfd in: {body[:160]!r}")
        dirfd_tok = body[:comma].strip()
        idx = comma + 1
        while idx < len(body) and body[idx] == " ":
            idx += 1
        rel_path, idx = _parse_c_string(body, idx)
        if dirfd_tok == "AT_FDCWD":
            if not rel_path:
                raise StraceParseError("Unresolved empty execveat path with AT_FDCWD")
            path = rel_path
        else:
            fd_match = re.fullmatch(r"\d+<([^>]+)>", dirfd_tok)
            if not fd_match:
                raise StraceParseError(f"Unresolved execveat descriptor {dirfd_tok!r} in: {body[:160]!r}")
            fd_path = fd_match.group(1)
            path = fd_path if not rel_path else os.path.join(fd_path, rel_path)
    else:
        raise StraceParseError(f"Unexpected syscall {syscall!r}")

    while idx < len(body) and body[idx] in " \t":
        idx += 1
    if idx >= len(body) or body[idx] != ",":
        raise StraceParseError(f"Expected comma before argv in: {body[:160]!r}")
    idx += 1
    while idx < len(body) and body[idx] in " \t":
        idx += 1
    argv, idx = _parse_strace_argv(body, idx)
    return ExecEvent(pid=pid, syscall=syscall, path=path, argv=argv, retval=retval)


def parse_strace_exec_log(log_text: str) -> list[ExecEvent]:
    """Strictly parse `strace -f -v -s 1048576 -yy -e trace=execve,execveat` output."""
    events: list[ExecEvent] = []
    unfinished: dict[int, tuple[str, str]] = {}

    for raw_line in log_text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        pid_match = re.match(r"^(\d+)\s+(.*)$", line)
        if not pid_match:
            # strace without -f omits PID prefix; reject unexpected unprefixed lines except clean exit/signal notices
            if re.match(r"^(\+\+\+ exited|\-\-\- SIG)", line):
                continue
            raise StraceParseError(f"Unparsable strace line (missing PID): {line[:200]!r}")
        pid = int(pid_match.group(1))
        rest = pid_match.group(2)

        if rest.startswith("+++ ") or rest.startswith("--- "):
            if "killed by" in rest:
                raise StraceParseError(f"Traced process lost: {line[:200]!r}")
            continue
        if "strace:" in rest or "superseded by" in rest or "<detached ...>" in rest:
            raise StraceParseError(f"Tracer warning or lost process: {line[:200]!r}")

        resumed_match = re.match(r"^<\.\.\.\s+(execveat|execve)\s+resumed>(.*)$", rest)
        if resumed_match:
            syscall, tail = resumed_match.groups()
            if pid not in unfinished or unfinished[pid][0] != syscall:
                raise StraceParseError(f"Unmatched resumed record for pid {pid}: {line[:200]!r}")
            _, prefix_body = unfinished.pop(pid)
            combined = prefix_body + tail
            if "<unfinished ...>" in combined:
                unfinished[pid] = (syscall, combined.replace("<unfinished ...>", ""))
                continue
            eq_idx = combined.rfind(") = ")
            if eq_idx < 0:
                raise StraceParseError(f"Missing return value in resumed record: {combined[:200]!r}")
            events.append(_parse_exec_call(pid, syscall, combined[:eq_idx], combined[eq_idx + 4 :].strip()))
            continue

        unfin_match = re.match(r"^(execveat|execve)\((.*)<unfinished \.\.\.>$", rest)
        if unfin_match:
            syscall, prefix_body = unfin_match.groups()
            if pid in unfinished:
                raise StraceParseError(f"Nested unfinished record for pid {pid}: {line[:200]!r}")
            unfinished[pid] = (syscall, prefix_body)
            continue

        call_match = re.match(r"^(execveat|execve)\((.*)\)\s+=\s+(.+)$", rest)
        if call_match:
            syscall, body, retval = call_match.groups()
            events.append(_parse_exec_call(pid, syscall, body, retval.strip()))
            continue

        raise StraceParseError(f"Unparsable strace record: {line[:200]!r}")

    if unfinished:
        raise StraceParseError(f"Unmatched unfinished strace records remain: {unfinished!r}")
    return events


def validate_action_steps_against_review_list(action_doc: dict[str, Any]) -> list[str]:
    """Compare every step in `action.yml` in order against REVIEWED_ACTION_STEPS."""
    problems: list[str] = []
    steps = action_doc.get("runs", {}).get("steps") or []
    if len(steps) != len(REVIEWED_ACTION_STEPS):
        return [f"Expected {len(REVIEWED_ACTION_STEPS)} steps in action.yml, found {len(steps)}."]

    for idx, (step, expected) in enumerate(zip(steps, REVIEWED_ACTION_STEPS)):
        step_id = str(step.get("id") or "")
        step_name = str(step.get("name") or "")
        if step_id != expected["id"] or step_name != expected["name"]:
            problems.append(
                f"Step {idx}: expected id={expected['id']!r} name={expected['name']!r}, "
                f"got id={step_id!r} name={step_name!r}"
            )
            continue
        kind = expected["kind"]
        if kind == "uses":
            if step.get("uses") != expected["uses"] or "run" in step:
                problems.append(f"Step {idx} ({step_name}): expected uses={expected['uses']!r}, got {step!r}")
        elif kind == "dispatch":
            expected_run = f'python3 -I "${{ACTION_PATH}}/scripts/bytemark.py" {expected["cmd"]}'
            if step.get("run") != expected_run or "uses" in step:
                problems.append(f"Step {idx} ({step_name}): expected exact run={expected_run!r}, got {step.get('run')!r}")
        elif kind == "run":
            if step.get("run") != expected["run"] or "uses" in step:
                problems.append(f"Step {idx} ({step_name}): expected exact run={expected['run']!r}, got {step.get('run')!r}")
    return problems


def _git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _create_checkout_with_harness_source_and_conflicting_pin(repo: Path) -> tuple[str, str]:
    """Create a PR checkout that contains `harness/` source and a conflicting `bytemark/harness-pin.json`."""
    repo.mkdir(parents=True, exist_ok=True)
    _git(repo, "init", "-q", "-b", "main")
    _git(repo, "config", "user.email", "ff@example.invalid")
    _git(repo, "config", "user.name", "FF00025")

    (repo / "src").mkdir()
    (repo / "src" / "app.py").write_text("def value():\n    return 1\n", encoding="utf-8")
    # Put harness source and a build script inside the reviewed checkout.
    (repo / "harness").mkdir()
    (repo / "harness" / "Cargo.toml").write_text('[package]\nname = "decoy"\nversion = "0.1.0"\n', encoding="utf-8")
    write_exec(repo / "harness" / "build.sh", "#!/usr/bin/env bash\necho decoy-build\n")
    # Put a conflicting pin in the reviewed checkout to prove the Action reads ONLY its own pin.
    (repo / "bytemark").mkdir()
    (repo / "bytemark" / "harness-pin.json").write_text(
        json.dumps(
            {
                "version": "9.9.9",
                "tag": "harness-v9.9.9",
                "targets": {
                    "linux-x64": {"asset": "bytemark-review-linux-x64", "sha256": "f" * 64},
                    "linux-arm64": {"asset": "bytemark-review-linux-arm64", "sha256": "f" * 64},
                },
            }
        ),
        encoding="utf-8",
    )
    _git(repo, "add", ".")
    _git(repo, "commit", "-q", "-m", "chore: init")
    base_sha = _git(repo, "rev-parse", "HEAD")
    _git(repo, "update-ref", "refs/remotes/origin/main", base_sha)

    _git(repo, "checkout", "-q", "-b", "feat/harness-check")
    (repo / "src" / "app.py").write_text("def value():\n    return 2\n", encoding="utf-8")
    _git(repo, "add", ".")
    _git(repo, "commit", "-q", "-m", "feat: bump value")
    head_sha = _git(repo, "rev-parse", "HEAD")
    return base_sha, head_sha


def _make_ff0002_5_stub_bin(bin_dir: Path, state_dir: Path) -> dict[str, Path]:
    """Create stub `gh` and fail-loudly traps for `opencode`, `npm`, `cargo`, and `rustc`."""
    bin_dir.mkdir(parents=True, exist_ok=True)
    state_dir.mkdir(parents=True, exist_ok=True)
    reviews_log = state_dir / "reviews.jsonl"
    statuses_log = state_dir / "statuses.jsonl"
    forbidden_log = state_dir / "forbidden.log"

    gh_body = (
        f"#!{sys.executable}\n"
        "import json, sys\n"
        f"REVIEWS_LOG = {str(reviews_log)!r}\n"
        f"STATUSES_LOG = {str(statuses_log)!r}\n"
        "args = sys.argv[1:]\n"
        'if args[:2] == ["api", "graphql"]:\n'
        "    _ = sys.stdin.read()\n"
        '    print(json.dumps({"data": {"repository": {"pullRequest": {"closingIssuesReferences": {"nodes": []}}}}}))\n'
        "    raise SystemExit(0)\n"
        'if args[:2] == ["api", "--paginate"] and any("/reviews" in a for a in args):\n'
        '    print("[]")\n'
        "    raise SystemExit(0)\n"
        'if args[:3] == ["api", "--method", "POST"] and any("/reviews" in a for a in args):\n'
        "    payload = sys.stdin.read()\n"
        '    with open(REVIEWS_LOG, "a", encoding="utf-8") as fh:\n'
        '        fh.write(payload + "\\n")\n'
        '    print(json.dumps({"html_url": "https://github.com/o/r/pull/42#pullrequestreview-1"}))\n'
        "    raise SystemExit(0)\n"
        'if args[:3] == ["api", "--method", "POST"] and any("/statuses/" in a for a in args):\n'
        "    payload = sys.stdin.read()\n"
        '    with open(STATUSES_LOG, "a", encoding="utf-8") as fh:\n'
        '        fh.write(payload + "\\n")\n'
        '    print("{}")\n'
        "    raise SystemExit(0)\n"
        'sys.stderr.write(f"Unexpected gh args: {args}\\n")\n'
        "raise SystemExit(1)\n"
    )
    write_exec(bin_dir / "gh", gh_body)

    for forbidden in ("opencode", "npm", "cargo", "rustc"):
        trap = (
            f"#!{sys.executable}\n"
            "import sys\n"
            f"with open({str(forbidden_log)!r}, 'a', encoding='utf-8') as fh:\n"
            f"    fh.write({forbidden!r} + ' ' + ' '.join(sys.argv[1:]) + '\\n')\n"
            f"sys.stderr.write('FORBIDDEN TOOL INVOKED: {forbidden}\\n')\n"
            "raise SystemExit(99)\n"
        )
        write_exec(bin_dir / forbidden, trap)

    write_exec(
        bin_dir / "rg",
        f"#!{sys.executable}\nimport sys\nprint('ripgrep 15.0.0-stub')\n",
    )

    return {"reviews": reviews_log, "statuses": statuses_log, "forbidden": forbidden_log}


def _copy_action_tree(dest: Path) -> None:
    for sub in ("bytemark", "scripts", "workflows", "agents", "skills", "schemas", "opencode-plugins"):
        shutil.copytree(REPO_ROOT / sub, dest / sub)
    shutil.copy2(ACTION_YML, dest / "action.yml")


def _check_step_exec_allowlist(
    step_id: str,
    events: list[ExecEvent],
    *,
    action_path: Path,
    repo: Path,
    stub_bin: Path,
    runner_temp: Path,
    expected_asset: str,
    expected_binary: str | None = None,
    step_script: str | None = None,
    require_single_verified_exec: bool = False,
) -> list[str]:
    """Validate every execve/execveat recorded for one step against the reviewed FF-0002-5 allowlist."""
    violations: list[str] = []
    action_str = str(action_path)
    repo_str = str(repo)
    temp_str = str(runner_temp)
    bytemark_script = str(action_path / "scripts" / "bytemark.py")
    gh_stub = str(stub_bin / "gh")
    python_names = {"python3", "python", os.path.basename(sys.executable)}
    python_check_code = "import sys; raise SystemExit(0 if sys.version_info >= (3, 10) else 1)"
    verified_exec_count = 0

    def is_python_exe(path: str) -> bool:
        base = os.path.basename(path)
        return base in python_names or base.startswith("python3.")

    def is_bash_exe(path: str) -> bool:
        return os.path.basename(path) in ("bash", "sh")

    def is_git_exe(path: str) -> bool:
        return os.path.basename(path) == "git"

    for ev in events:
        if ev.retval != "0":
            # Failed PATH lookups (e.g. ENOENT during execvp) still must not attempt forbidden binaries.
            if os.path.basename(ev.path) in ("cargo", "rustc", "npm", "opencode") or "build.sh" in ev.path:
                violations.append(f"[{step_id}] forbidden exec attempt: {ev.path} {ev.argv}")
            continue

        # Reject any exec of build tools or checkout scripts in any step.
        base = os.path.basename(ev.path)
        if base in ("cargo", "rustc", "npm", "opencode") or "harness/build" in ev.path:
            violations.append(f"[{step_id}] forbidden executable: {ev.path} {ev.argv}")
            continue
        if any("cargo" in a and ("build" in ev.argv or base in ("bash", "sh")) for a in ev.argv):
            violations.append(f"[{step_id}] forbidden cargo command in argv: {ev.path} {ev.argv}")
            continue

        # Every shell step starts with bash executing ONLY its exact generated step script.
        if is_bash_exe(ev.path):
            if step_script is not None:
                if ev.argv[1:] == ("-euo", "pipefail", step_script) or ev.argv[1:] == ("-e", step_script):
                    continue
            elif len(ev.argv) >= 2 and ev.argv[-1].startswith(temp_str):
                continue

        if step_id == "python-check":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", "-c", python_check_code):
                continue
        elif step_id == "route":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "route"):
                continue
            if ev.path == gh_stub and (
                ev.argv[1:3] == ("api", "graphql") or ev.argv[1:3] == ("api", "--paginate")
            ):
                continue
            if is_git_exe(ev.path) and len(ev.argv) >= 3 and ev.argv[1] == "-C" and ev.argv[2] == repo_str:
                continue
            if (
                is_python_exe(ev.path)
                and len(ev.argv) >= 3
                and ev.argv[1] == "-I"
                and ev.argv[2].startswith(f"{action_str}/skills/")
                and ev.argv[2].endswith(".py")
            ):
                continue
        elif step_id == "engine-warnings":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "harness-warnings"):
                continue
        elif step_id == "ensure-rg":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "ensure-rg"):
                continue
            if ev.path == str(stub_bin / "rg") and ev.argv[1:] == ("--version",):
                continue
        elif step_id == "prepare":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "prepare"):
                continue
            if is_git_exe(ev.path) and len(ev.argv) >= 3 and ev.argv[1] == "-C" and ev.argv[2] == repo_str:
                continue
        elif step_id == "pending":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "pending"):
                continue
            if ev.path == gh_stub and ev.argv[1:4] == ("api", "--method", "POST"):
                continue
        elif step_id == "scans":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "scans"):
                continue
            if (
                is_python_exe(ev.path)
                and len(ev.argv) >= 3
                and ev.argv[1] == "-I"
                and ev.argv[2].startswith(f"{action_str}/skills/")
                and ev.argv[2].endswith(".py")
            ):
                continue
            if is_git_exe(ev.path) and len(ev.argv) >= 3 and ev.argv[1] == "-C":
                continue
        elif step_id == "harness-run":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "harness-run"):
                continue
            # Allow ONLY the exact verified pinned asset under the run's verified bin directory.
            if expected_binary is not None:
                if ev.path == expected_binary and ev.argv and ev.argv[0] == expected_binary:
                    if ev.argv[1:] != ("--help",):
                        verified_exec_count += 1
                    continue
            else:
                expected_suffix = f"{os.sep}bin{os.sep}{expected_asset}"
                if ev.path.startswith(f"{temp_str}{os.sep}") and ev.path.endswith(expected_suffix):
                    if ev.argv[1:] != ("--help",):
                        verified_exec_count += 1
                    continue
        elif step_id == "harness-normalize":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "harness-normalize"):
                continue
        elif step_id == "post":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "post"):
                continue
            if ev.path == gh_stub and ev.argv[1:4] == ("api", "--method", "POST"):
                continue
        elif step_id == "finalize":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "finalize"):
                continue
            if ev.path == gh_stub and ev.argv[1:4] == ("api", "--method", "POST"):
                continue
        elif step_id == "collect-logs":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "collect-logs"):
                continue
        elif step_id == "cleanup":
            if base == "rm" and len(ev.argv) == 4 and ev.argv[1:3] == ("-rf", "--") and ev.argv[3].startswith(temp_str):
                continue

        violations.append(f"[{step_id}] unreviewed exec: {ev.syscall}({ev.path!r}, {list(ev.argv)!r})")

    if require_single_verified_exec and step_id == "harness-run" and verified_exec_count != 1:
        violations.append(
            f"[{step_id}] expected exactly 1 execution of verified binary {expected_binary!r}, saw {verified_exec_count}"
        )
    return violations


def _run_traced_harness_action(
    action_doc: dict[str, Any],
    *,
    action_path: Path,
    repo: Path,
    event_data: dict[str, Any],
    runner_temp: Path,
    stub_bin: Path,
    input_overrides: dict[str, str],
    extra_env: dict[str, str],
) -> dict[str, Any]:
    """Execute active action.yml steps in order, tracing every first-party step with strace."""
    strace_bin = shutil.which("strace")
    if sys.platform.startswith("linux") and not strace_bin:
        raise AssertionError("FF-0002-5 requires strace on Linux; tracer is missing.")

    event_file = runner_temp / "event.json"
    event_file.write_text(json.dumps(event_data), encoding="utf-8")
    summary_file = runner_temp / "step-summary.md"

    ctx: dict[str, Any] = {
        "github": {
            "action_path": str(action_path),
            "action_ref": "v2",
            "workspace": str(repo),
            "token": "ghs_test_token",
            "event": event_data,
        },
        "runner": {"temp": str(runner_temp), "os": "Linux", "arch": "X64"},
        "inputs": {},
        "steps": {},
        "job": {"status": "success"},
    }
    for inp_name, spec in (action_doc.get("inputs") or {}).items():
        ctx["inputs"][inp_name] = interpolate(spec.get("default", "") if isinstance(spec, dict) else "", ctx)
    ctx["inputs"].update(input_overrides)

    base_env = {
        "PATH": f"{stub_bin}{os.pathsep}{os.environ.get('PATH', '')}",
        "HOME": str(runner_temp / "runner-home"),
        "RUNNER_TEMP": str(runner_temp),
        "RUNNER_TOOL_CACHE": str(stub_bin),
        "GITHUB_EVENT_PATH": str(event_file),
        "GITHUB_REPOSITORY": str((event_data.get("repository") or {}).get("full_name") or "o/r"),
        "GITHUB_STEP_SUMMARY": str(summary_file),
        **extra_env,
    }
    (runner_temp / "runner-home").mkdir(exist_ok=True)

    executed: list[str] = []
    skipped: list[str] = []
    step_events: dict[str, list[ExecEvent]] = {}
    step_scripts: dict[str, str] = {}
    step_logs: dict[str, dict[str, Any]] = {}

    for idx, step in enumerate(action_doc["runs"]["steps"]):
        step_name = str(step.get("name") or f"step-{idx}")
        step_id = str(step.get("id") or ("pending" if "pending" in step_name.lower() else "cleanup" if "clean up" in step_name.lower() else f"step-{idx}"))

        if not eval_if(step.get("if"), ctx):
            ctx["steps"][step_id] = {"outcome": "skipped", "outputs": {}}
            skipped.append(step_id)
            continue

        executed.append(step_id)
        if "uses" in step:
            ctx["steps"][step_id] = {"outcome": "success", "outputs": {}}
            step_logs[step_id] = {"name": step_name, "rc": 0, "uses": step["uses"]}
            continue

        gh_out = runner_temp / f"gh-output-{idx}-{step_id}.txt"
        gh_out.write_text("", encoding="utf-8")
        step_env = dict(base_env)
        step_env["GITHUB_OUTPUT"] = str(gh_out)
        for env_k, env_v in (step.get("env") or {}).items():
            step_env[str(env_k)] = interpolate(env_v, ctx)

        shell_spec = str(step.get("shell") or "bash -e {0}")
        run_body = interpolate(step["run"], ctx)
        script_file = runner_temp / f"step-{idx}-{step_id}.sh"
        script_file.write_text(run_body, encoding="utf-8")
        step_scripts[step_id] = str(script_file)

        shell_parts = shell_spec.split()
        cmd = [str(script_file) if part == "{0}" else part for part in shell_parts]
        if "{0}" not in shell_parts:
            cmd.append(str(script_file))

        trace_log = runner_temp / f"strace-{idx}-{step_id}.log"
        if strace_bin:
            traced_cmd = [
                strace_bin,
                "-f",
                "-v",
                "-s",
                "1048576",
                "-yy",
                "-e",
                "trace=execve,execveat",
                "-o",
                str(trace_log),
                "--",
                *cmd,
            ]
        else:
            traced_cmd = cmd

        proc = subprocess.run(
            traced_cmd,
            cwd=str(repo),
            env=step_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        if strace_bin:
            if not trace_log.is_file():
                raise StraceParseError(f"strace produced no trace log for step '{step_id}'")
            step_events[step_id] = parse_strace_exec_log(trace_log.read_text(encoding="utf-8", errors="replace"))
        else:
            step_events[step_id] = []

        from tests.test_action_wiring import _parse_github_output

        outputs = _parse_github_output(gh_out)
        outcome = "success" if proc.returncode == 0 else "failure"
        if outcome == "failure" and not step.get("continue-on-error"):
            ctx["job"]["status"] = "failure"
        ctx["steps"][step_id] = {"outcome": outcome, "outputs": outputs}
        step_logs[step_id] = {
            "name": step_name,
            "rc": proc.returncode,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
            "outputs": outputs,
        }

    return {
        "ctx": ctx,
        "executed": executed,
        "skipped": skipped,
        "step_events": step_events,
        "step_scripts": step_scripts,
        "step_logs": step_logs,
        "job_status": ctx["job"]["status"],
        "summary_file": summary_file,
    }


class TestFF0002_5HarnessRun(unittest.TestCase):
    """FF-0002-5: reviews run only the pinned asset after SHA-256 verification and never build the harness."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.action_doc = yaml.safe_load(ACTION_YML.read_text(encoding="utf-8"))

    def test_reviewed_step_list_matches_action_yml_and_rejects_mutations(self) -> None:
        self.assertEqual(validate_action_steps_against_review_list(self.action_doc), [])

        # Verify engine input default and conditional OpenCode vs harness gating.
        self.assertEqual(self.action_doc["inputs"]["engine"]["default"], "harness")
        steps_by_id = {s.get("id"): s for s in self.action_doc["runs"]["steps"] if s.get("id")}
        for oc_step in ("version", "cache", "install", "run"):
            self.assertIn("inputs.engine == 'opencode'", steps_by_id[oc_step]["if"])
        for h_step in ("harness-run", "harness-normalize"):
            self.assertIn("inputs.engine == 'harness'", steps_by_id[h_step]["if"])

        # Mutation 1: appending a build command to a permitted run string must fail.
        mutated_append = copy.deepcopy(self.action_doc)
        for step in mutated_append["runs"]["steps"]:
            if step.get("id") == "harness-run":
                step["run"] += "\ncargo build --manifest-path harness/Cargo.toml"
        self.assertTrue(validate_action_steps_against_review_list(mutated_append))

        # Mutation 2: adding a build-harness command must fail.
        mutated_new = copy.deepcopy(self.action_doc)
        mutated_new["runs"]["steps"].insert(
            4,
            {
                "id": "build-harness",
                "name": "Build harness",
                "run": 'python3 -I "${ACTION_PATH}/scripts/bytemark.py" build-harness',
            },
        )
        self.assertTrue(validate_action_steps_against_review_list(mutated_new))

    def test_every_engine_reading_step_passes_engine(self) -> None:
        """Each step that reads `ENGINE` gets it from the `engine` input, so none falls back to `DEFAULT_ENGINE`."""
        engine_readers = ("harness-warnings", "prepare", "route")
        found: list[tuple[str, dict[str, Any]]] = []
        for step in self.action_doc["runs"]["steps"]:
            words = str(step.get("run", "")).split()
            if words and words[-1] in engine_readers:
                found.append((words[-1], step))
        self.assertEqual(sorted(name for name, _ in found), sorted(engine_readers))
        for name, step in found:
            with self.subTest(step=name):
                self.assertEqual((step.get("env") or {}).get("ENGINE"), "${{ inputs.engine }}")
        # Every `engine_from_env` call is one command that reads `ENGINE`. A new call needs its step in
        # `engine_readers`, with an `ENGINE: ${{ inputs.engine }}` line in `action.yml`.
        calls: list[str] = []
        for path in sorted((REPO_ROOT / "bytemark").rglob("*.py")):
            for node in ast.walk(ast.parse(path.read_text(encoding="utf-8"), filename=str(path))):
                if not isinstance(node, ast.Call):
                    continue
                func = node.func
                name = func.id if isinstance(func, ast.Name) else func.attr if isinstance(func, ast.Attribute) else None
                if name == "engine_from_env":
                    calls.append(f"{path.relative_to(REPO_ROOT)}:{node.lineno}")
        self.assertEqual(
            len(calls),
            len(engine_readers),
            f"`engine_from_env` is called at {calls}, but `engine_readers` lists {len(engine_readers)} commands. "
            "Add the new command to `engine_readers` and give its action.yml step `ENGINE: ${{ inputs.engine }}`.",
        )

    def test_harness_run_traced_pinned_asset_only_no_build(self) -> None:
        """Full FF-0002-5 happy path: exact pin downloaded once, verified stub launched once, all execs allowlisted."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "checkout"
            base_sha, head_sha = _create_checkout_with_harness_source_and_conflicting_pin(repo)
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)

            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            logs = _make_ff0002_5_stub_bin(stub_bin, state_dir)
            launch_log = state_dir / "harness-launches.jsonl"
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            stub_bytes = stub_harness_bytes(launch_log=launch_log, harmless_cargo_comment=True)
            stub_sha = hashlib.sha256(stub_bytes).hexdigest()

            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {target_key: {"asset": asset_name, "sha256": stub_sha}},
                    }
                ),
                encoding="utf-8",
            )

            # Serve the pinned asset plus a competing later release and a similarly named asset.
            server, requested = make_recording_release_server(
                {
                    f"/{tag}/{asset_name}": stub_bytes,
                    f"/harness-v9.9.9/{asset_name}": b"competing-later-release",
                    f"/{tag}/{asset_name}-extra": b"competing-similar-asset",
                }
            )
            try:
                event = {
                    "action": "opened",
                    "repository": {"full_name": "o/r"},
                    "pull_request": {
                        "number": 42,
                        "title": "feat: traced harness run",
                        "draft": False,
                        "author_association": "OWNER",
                        "additions": 2,
                        "deletions": 1,
                        "changed_files": 1,
                        "user": {"type": "User"},
                        "labels": [{"name": "feature"}, {"name": "two-way-door"}],
                        "base": {"ref": "main", "sha": base_sha},
                        "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                    },
                }
                res = _run_traced_harness_action(
                    self.action_doc,
                    action_path=action_copy,
                    repo=repo,
                    event_data=event,
                    runner_temp=runner_temp,
                    stub_bin=stub_bin,
                    input_overrides={"engine": "harness"},
                    extra_env={
                        harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                    },
                )
            finally:
                server.shutdown()
                server.server_close()

            self.assertEqual(res["job_status"], "success", msg=str(res["step_logs"]))
            # Exact pinned asset requested once; competing release and similar asset never requested.
            self.assertEqual(requested, [f"/{tag}/{asset_name}"])
            # Verified stub launched exactly once.
            launches = [json.loads(line) for line in launch_log.read_text(encoding="utf-8").splitlines() if line.strip()]
            self.assertEqual(len(launches), 1)
            # Zero OpenCode / npm / cargo / rustc launches.
            self.assertFalse(logs["forbidden"].exists())
            for oc_step in ("version", "cache", "install", "run"):
                self.assertIn(oc_step, res["skipped"])

            # Every recorded execve/execveat across every active step must pass the reviewed allowlist.
            run_output_dir = res["ctx"]["steps"]["harness-run"]["outputs"]["run-output-dir"]
            expected_binary = str(Path(run_output_dir) / "bin" / asset_name)
            all_violations: list[str] = []
            for sid, events in res["step_events"].items():
                all_violations.extend(
                    _check_step_exec_allowlist(
                        sid,
                        events,
                        action_path=action_copy,
                        repo=repo,
                        stub_bin=stub_bin,
                        runner_temp=runner_temp,
                        expected_asset=asset_name,
                        expected_binary=expected_binary,
                        step_script=res["step_scripts"].get(sid),
                        require_single_verified_exec=(sid == "harness-run" and sys.platform.startswith("linux")),
                    )
                )
            self.assertEqual(all_violations, [])

    def test_pin_failures_never_launch_binary_or_opencode(self) -> None:
        """SHA-256 mismatch, missing release, missing asset, and empty digest fail with zero launch."""
        target_key = harness.platform_target()
        asset_name = f"bytemark-review-{target_key}"
        tag = "harness-v0.1.0"

        for case in ("sha256_mismatch", "missing_release", "missing_asset", "empty_digest"):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as td:
                tmp = Path(td)
                repo = tmp / "checkout"
                base_sha, head_sha = _create_checkout_with_harness_source_and_conflicting_pin(repo)
                action_copy = tmp / "action"
                _copy_action_tree(action_copy)

                stub_bin = tmp / "bin"
                state_dir = tmp / "state"
                logs = _make_ff0002_5_stub_bin(stub_bin, state_dir)
                launch_log = state_dir / "harness-launches.jsonl"
                runner_temp = tmp / "runner-temp"
                runner_temp.mkdir()

                stub_bytes = stub_harness_bytes(launch_log=launch_log)
                good_sha = hashlib.sha256(stub_bytes).hexdigest()

                if case == "sha256_mismatch":
                    pin_sha = "0" * 64
                    served = {f"/{tag}/{asset_name}": stub_bytes}
                elif case == "missing_release":
                    pin_sha = good_sha
                    served = {}
                elif case == "missing_asset":
                    pin_sha = good_sha
                    served = {f"/{tag}/other-asset": b"other"}
                else:
                    pin_sha = ""
                    served = {f"/{tag}/{asset_name}": stub_bytes}

                (action_copy / "bytemark" / "harness-pin.json").write_text(
                    json.dumps(
                        {
                            "version": "0.1.0",
                            "tag": tag,
                            "targets": {target_key: {"asset": asset_name, "sha256": pin_sha}},
                        }
                    ),
                    encoding="utf-8",
                )

                server, requested = make_recording_release_server(served)
                try:
                    event = {
                        "action": "opened",
                        "repository": {"full_name": "o/r"},
                        "pull_request": {
                            "number": 43,
                            "title": f"feat: {case}",
                            "draft": False,
                            "author_association": "OWNER",
                            "additions": 1,
                            "deletions": 1,
                            "changed_files": 1,
                            "user": {"type": "User"},
                            "labels": [{"name": "feature"}],
                            "base": {"ref": "main", "sha": base_sha},
                            "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                        },
                    }
                    res = _run_traced_harness_action(
                        self.action_doc,
                        action_path=action_copy,
                        repo=repo,
                        event_data=event,
                        runner_temp=runner_temp,
                        stub_bin=stub_bin,
                        input_overrides={"engine": "harness"},
                        extra_env={
                            harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                        },
                    )
                finally:
                    server.shutdown()
                    server.server_close()

                self.assertEqual(res["job_status"], "failure")
                self.assertEqual(res["ctx"]["steps"]["harness-run"]["outcome"], "failure")
                self.assertIn("harness-normalize", res["skipped"])
                self.assertIn("post", res["skipped"])
                self.assertFalse(launch_log.exists(), f"{case} must never launch the harness binary")
                self.assertFalse(logs["forbidden"].exists(), f"{case} must never fall back to OpenCode or cargo")
                self.assertFalse(logs["reviews"].exists(), f"{case} must never post a review")
                if case == "empty_digest":
                    self.assertEqual(requested, [], "Unpinned empty digest must fail before any HTTP request")

    def test_unsupported_platform_fails_naming_platform_and_pointing_to_opencode(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            pin_dir = tmp / "action"
            (pin_dir / "bytemark").mkdir(parents=True)
            (pin_dir / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": "harness-v0.1.0",
                        "targets": {
                            "linux-x64": {"asset": "bytemark-review-linux-x64", "sha256": "a" * 64},
                            "linux-arm64": {"asset": "bytemark-review-linux-arm64", "sha256": "b" * 64},
                        },
                    }
                ),
                encoding="utf-8",
            )
            called = False

            def should_not_download(url: str, dest: Path) -> None:
                nonlocal called
                called = True

            for system, machine in (("Darwin", "arm64"), ("Windows", "AMD64"), ("FreeBSD", "amd64")):
                with self.subTest(platform=f"{system}/{machine}"):
                    with self.assertRaises(harness.HarnessError) as ctx:
                        harness.fetch_verified(
                            pin_dir,
                            tmp / "dl",
                            system=system,
                            machine=machine,
                            downloader=should_not_download,
                        )
                    msg = str(ctx.exception)
                    self.assertIn(f"{system}/{machine}", msg)
                    self.assertIn("engine: opencode", msg)
                    self.assertFalse(called)

    def test_ff0002_5_catches_injected_cargo_build_in_helper_with_unchanged_action_yml(self) -> None:
        """Mutation test (#37): adding `cargo build` to a helper (ignoring exit code) must fail FF-0002-5."""
        if not sys.platform.startswith("linux"):
            self.skipTest("strace exec tracing is Linux-only")

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "checkout"
            base_sha, head_sha = _create_checkout_with_harness_source_and_conflicting_pin(repo)
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)

            # Inject an ignored `cargo build` into bytemark/harness.py while leaving action.yml untouched.
            harness_py = action_copy / "bytemark" / "harness.py"
            original = harness_py.read_text(encoding="utf-8")
            injected = original.replace(
                "    common.set_output(\"run-output-dir\", run_output_dir, env=source)",
                (
                    "    common.set_output(\"run-output-dir\", run_output_dir, env=source)\n"
                    "    subprocess.run(['cargo', 'build'], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)"
                ),
                1,
            )
            self.assertNotEqual(original, injected)
            harness_py.write_text(injected, encoding="utf-8")

            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            _make_ff0002_5_stub_bin(stub_bin, state_dir)
            launch_log = state_dir / "harness-launches.jsonl"
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            stub_bytes = stub_harness_bytes(launch_log=launch_log)
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {target_key: {"asset": asset_name, "sha256": hashlib.sha256(stub_bytes).hexdigest()}},
                    }
                ),
                encoding="utf-8",
            )
            server, _ = make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                event = {
                    "action": "opened",
                    "repository": {"full_name": "o/r"},
                    "pull_request": {
                        "number": 44,
                        "title": "feat: injected cargo build",
                        "draft": False,
                        "author_association": "OWNER",
                        "additions": 1,
                        "deletions": 1,
                        "changed_files": 1,
                        "user": {"type": "User"},
                        "labels": [{"name": "feature"}],
                        "base": {"ref": "main", "sha": base_sha},
                        "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                    },
                }
                res = _run_traced_harness_action(
                    self.action_doc,
                    action_path=action_copy,
                    repo=repo,
                    event_data=event,
                    runner_temp=runner_temp,
                    stub_bin=stub_bin,
                    input_overrides={"engine": "harness"},
                    extra_env={
                        harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                    },
                )
            finally:
                server.shutdown()
                server.server_close()

            run_output_dir = res["ctx"]["steps"]["harness-run"]["outputs"]["run-output-dir"]
            expected_binary = str(Path(run_output_dir) / "bin" / asset_name)
            violations = _check_step_exec_allowlist(
                "harness-run",
                res["step_events"]["harness-run"],
                action_path=action_copy,
                repo=repo,
                stub_bin=stub_bin,
                runner_temp=runner_temp,
                expected_asset=asset_name,
                expected_binary=expected_binary,
                step_script=res["step_scripts"].get("harness-run"),
                require_single_verified_exec=True,
            )
            self.assertTrue(any("cargo" in v for v in violations), msg=str(violations))

    def test_ff0002_5_catches_decoy_same_name_binary_under_runner_temp(self) -> None:
        """Mutation test (Finding 5): executing a second same-name binary under RUNNER_TEMP must fail FF-0002-5."""
        if not sys.platform.startswith("linux"):
            self.skipTest("strace exec tracing is Linux-only")

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "checkout"
            base_sha, head_sha = _create_checkout_with_harness_source_and_conflicting_pin(repo)
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)

            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            _make_ff0002_5_stub_bin(stub_bin, state_dir)
            launch_log = state_dir / "harness-launches.jsonl"
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            stub_bytes = stub_harness_bytes(launch_log=launch_log)

            # Plant an unrelated executable with the EXACT pinned basename under RUNNER_TEMP.
            decoy_dir = runner_temp / "decoy"
            decoy_dir.mkdir()
            decoy_bin = decoy_dir / asset_name
            write_exec(decoy_bin, f"#!{sys.executable}\nraise SystemExit(0)\n")

            # Inject execution of the decoy binary alongside the legitimate verified binary.
            harness_py = action_copy / "bytemark" / "harness.py"
            original = harness_py.read_text(encoding="utf-8")
            injected = original.replace(
                '    common.set_output("run-output-dir", run_output_dir, env=source)',
                (
                    '    common.set_output("run-output-dir", run_output_dir, env=source)\n'
                    f"    subprocess.run([{str(decoy_bin)!r}], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)"
                ),
                1,
            )
            self.assertNotEqual(original, injected)
            harness_py.write_text(injected, encoding="utf-8")

            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {target_key: {"asset": asset_name, "sha256": hashlib.sha256(stub_bytes).hexdigest()}},
                    }
                ),
                encoding="utf-8",
            )
            server, _ = make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                event = {
                    "action": "opened",
                    "repository": {"full_name": "o/r"},
                    "pull_request": {
                        "number": 45,
                        "title": "feat: decoy same-name binary",
                        "draft": False,
                        "author_association": "OWNER",
                        "additions": 1,
                        "deletions": 1,
                        "changed_files": 1,
                        "user": {"type": "User"},
                        "labels": [{"name": "feature"}],
                        "base": {"ref": "main", "sha": base_sha},
                        "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                    },
                }
                res = _run_traced_harness_action(
                    self.action_doc,
                    action_path=action_copy,
                    repo=repo,
                    event_data=event,
                    runner_temp=runner_temp,
                    stub_bin=stub_bin,
                    input_overrides={"engine": "harness"},
                    extra_env={
                        harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                    },
                )
            finally:
                server.shutdown()
                server.server_close()

            run_output_dir = res["ctx"]["steps"]["harness-run"]["outputs"]["run-output-dir"]
            expected_binary = str(Path(run_output_dir) / "bin" / asset_name)
            violations = _check_step_exec_allowlist(
                "harness-run",
                res["step_events"]["harness-run"],
                action_path=action_copy,
                repo=repo,
                stub_bin=stub_bin,
                runner_temp=runner_temp,
                expected_asset=asset_name,
                expected_binary=expected_binary,
                step_script=res["step_scripts"].get("harness-run"),
                require_single_verified_exec=True,
            )
            self.assertTrue(any(str(decoy_bin) in v for v in violations), msg=str(violations))

    def test_strace_parser_handles_execveat_long_args_and_rejects_truncation(self) -> None:
        """FF-0002-5 parser self-tests: execveat, >4096 byte arg suffix, abbreviated/unfinished records."""
        # 1. execveat with fd resolution
        log_execveat = '101 execveat(3</tmp/harness/build.sh>, "", ["build.sh"], []) = 0\n'
        events = parse_strace_exec_log(log_execveat)
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0].syscall, "execveat")
        self.assertEqual(events[0].path, "/tmp/harness/build.sh")
        violations = _check_step_exec_allowlist(
            "harness-run",
            events,
            action_path=REPO_ROOT,
            repo=REPO_ROOT,
            stub_bin=Path("/tmp/bin"),
            runner_temp=Path("/tmp/rt"),
            expected_asset="bytemark-review-linux-x64",
        )
        self.assertTrue(violations)

        # 2. Argument longer than 4,096 bytes with forbidden suffix
        long_arg = ("a" * 5000) + " cargo"
        log_long = f'102 execve("/bin/bash", ["bash", "-c", "{long_arg}"], []) = 0\n'
        events_long = parse_strace_exec_log(log_long)
        self.assertTrue(events_long[0].argv[2].endswith(" cargo"))
        violations_long = _check_step_exec_allowlist(
            "harness-run",
            events_long,
            action_path=REPO_ROOT,
            repo=REPO_ROOT,
            stub_bin=Path("/tmp/bin"),
            runner_temp=Path("/tmp/rt"),
            expected_asset="bytemark-review-linux-x64",
        )
        self.assertTrue(violations_long)

        # 3. Split unfinished + resumed record succeeds
        log_split = (
            '103 execve("/usr/bin/python3", ["python3", "-I" <unfinished ...>\n'
            '103 <... execve resumed>, "/tmp/a.py"], []) = 0\n'
        )
        events_split = parse_strace_exec_log(log_split)
        self.assertEqual(events_split[0].argv, ("python3", "-I", "/tmp/a.py"))

        # 4. Abbreviated string, abbreviated argv, unmatched unfinished, unresolved fd all fail
        for bad_log in (
            '104 execve("/bin/bash", ["bash", "truncated"...], []) = 0\n',
            '105 execve("/bin/bash", ["bash", ...], []) = 0\n',
            '106 execve("/bin/bash", ["bash" <unfinished ...>\n',
            '107 execveat(3, "", ["x"], []) = 0\n',
        ):
            with self.subTest(bad_log=bad_log):
                with self.assertRaises(StraceParseError):
                    parse_strace_exec_log(bad_log)


class TestHarnessContract(unittest.TestCase):
    """Contract tests (68.D1, 68.D2): recorded harness output -> normalizer -> schema -> poster."""

    def setUp(self) -> None:
        self.raw_fixture = json.loads((FIXTURE_DIR / "result.json").read_text(encoding="utf-8"))
        self.body_fixture = (FIXTURE_DIR / "review-body.md").read_text(encoding="utf-8")

    def test_fixture_schema_version_shell_and_shared_block_schema(self) -> None:
        self.assertEqual(self.raw_fixture["schema_version"], 1)
        self.assertEqual(self.raw_fixture["shell"], {"state": "on"})
        # Shared block schema must reject raw output with schema_version/shell still attached.
        self.assertFalse(RESULT_VALIDATOR.is_valid(self.raw_fixture))
        # Stripping schema_version and shell must satisfy the shared block schema.
        block_only = {k: v for k, v in self.raw_fixture.items() if k not in ("schema_version", "shell")}
        RESULT_VALIDATOR.validate(block_only)

        # Invalid schema_version or shell objects are rejected cleanly (including float 1.0 and bool True).
        for bad_patch in (
            {"schema_version": 2},
            {"schema_version": 1.0},
            {"schema_version": True},
            {"schema_version": None},
            {"shell": {"state": "unknown"}},
            {"shell": {"state": "denied"}},
            {"shell": {"state": "denied", "reason": "unknown-reason"}},
            {"shell": {"state": "on", "reason": "operator"}},
        ):
            bad = copy.deepcopy(self.raw_fixture)
            bad.update(bad_patch)
            with self.subTest(bad_patch=bad_patch):
                with self.assertRaises(ValueError):
                    harness.normalize_harness_result(bad, door="one-way-door")

        missing_ver = copy.deepcopy(self.raw_fixture)
        del missing_ver["schema_version"]
        with self.assertRaises(ValueError):
            harness.normalize_harness_result(missing_ver, door="one-way-door")

        missing_shell = copy.deepcopy(self.raw_fixture)
        del missing_shell["shell"]
        with self.assertRaises(ValueError):
            harness.normalize_harness_result(missing_shell, door="one-way-door")

    def test_all_four_shell_states_one_way_door_floors_and_post_review(self) -> None:
        """68.D1 & 68.D2: all 4 shell states through normalize_harness_result, schema check, and post_review."""
        cases = (
            ("on", {"state": "on"}, 4, "FIX_BEFORE_MERGE", False),
            ("operator", {"state": "denied", "reason": "operator"}, 3, "MERGE_WITH_CAUTION", True),
            ("repo-config", {"state": "denied", "reason": "repo-config"}, 3, "MERGE_WITH_CAUTION", True),
            ("sandbox", {"state": "denied", "reason": "sandbox"}, 3, "MERGE_WITH_CAUTION", True),
        )
        for label, shell_obj, expected_risk, expected_verdict, expect_denial_note in cases:
            with self.subTest(shell=label), tempfile.TemporaryDirectory() as td:
                tmp = Path(td)
                out_dir = tmp / "out"
                out_dir.mkdir()
                run_dir = tmp / "run"
                run_dir.mkdir()

                raw = copy.deepcopy(self.raw_fixture)
                raw["shell"] = shell_obj
                (out_dir / "result.json").write_text(json.dumps(raw), encoding="utf-8")
                (out_dir / "review-body.md").write_text(self.body_fixture, encoding="utf-8")

                route_file = tmp / "route.json"
                route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")

                norm_out = tmp / "norm-output.txt"
                rc = harness.main_normalize(
                    env={
                        "ROUTE_FILE": str(route_file),
                        "HARNESS_OUT_DIR": str(out_dir),
                        "RUN_OUTPUT_DIR": str(run_dir),
                        "GITHUB_OUTPUT": str(norm_out),
                    }
                )
                self.assertEqual(rc, 0)

                from tests.test_action_wiring import _parse_github_output

                outputs = _parse_github_output(norm_out)
                self.assertEqual(outputs["model-used"], "harness")
                normalized = json.loads(Path(outputs["result-file"]).read_text(encoding="utf-8"))
                self.assertEqual(normalized["merge_risk"], expected_risk)
                self.assertEqual(normalized["verdict"], expected_verdict)
                self.assertNotIn("schema_version", normalized)
                self.assertNotIn("shell", normalized)

                if expect_denial_note:
                    self.assertTrue(
                        any("proof could not run" in note.lower() for note in normalized["guardrail_notes"]),
                        normalized["guardrail_notes"],
                    )
                else:
                    self.assertTrue(
                        any("one-way-door" in note.lower() for note in normalized["guardrail_notes"]),
                        normalized["guardrail_notes"],
                    )

                # Strip extra keys (C9) and validate against the shared result-block schema.
                stripped = {
                    k: v
                    for k, v in normalized.items()
                    if k not in ("schema_version", "shell", "raw_merge_risk", "guardrail_notes")
                }
                RESULT_VALIDATOR.validate(stripped)

                # Pass through post_review.main in a stubbed dry-run.
                post_out = tmp / "post-output.txt"
                summary_file = tmp / "summary.md"
                post_rc = post_review.main(
                    env={
                        "ROUTE_FILE": str(route_file),
                        "RESULT_FILE": outputs["result-file"],
                        "REVIEW_BODY_FILE": outputs["review-body-file"],
                        "MODEL_USED": outputs["model-used"],
                        "FAIL_ON_RISK": "4",
                        "FAIL_JOB_ON_RISK": "false",
                        "POST_INLINE_COMMENTS": "false",
                        "OA_DRY_RUN": "true",
                        "GITHUB_OUTPUT": str(post_out),
                        "GITHUB_STEP_SUMMARY": str(summary_file),
                    }
                )
                self.assertEqual(post_rc, 0)
                post_outputs = _parse_github_output(post_out)
                self.assertEqual(post_outputs["merge-risk"], str(expected_risk))
                self.assertEqual(post_outputs["verdict"], expected_verdict)
                self.assertEqual(post_outputs["status-set"], "true")

    def test_fallback_attempt_summary_preserves_accepted_model_through_post_review(self) -> None:
        """Finding 7: parse accepted model from trusted kernel attempt-summary.md and pass to post_review."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            out_dir = tmp / "out"
            out_dir.mkdir()
            run_dir = tmp / "run"
            run_dir.mkdir()

            (out_dir / "result.json").write_text(json.dumps(self.raw_fixture), encoding="utf-8")
            (out_dir / "review-body.md").write_text(self.body_fixture, encoding="utf-8")
            (run_dir / "attempt-summary.md").write_text(
                "### Model attempts\n\n"
                "| Attempt | Model | Turn | Outcome | HTTP status | Detail / Moved to | Tokens / Duration |\n"
                "| --- | --- | --- | --- | --- | --- | --- |\n"
                "| 1 | `anthropic/claude-sonnet-5-5#high` | 1 | auth | 401 | moved to `opencode/gpt-5` | 12ms |\n"
                "| 1 | `opencode/gpt-5` | 1 | ok | - | - | 100 in / 25 out, 34ms |\n",
                encoding="utf-8",
            )

            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            norm_out = tmp / "norm-output.txt"
            rc = harness.main_normalize(
                env={
                    "ROUTE_FILE": str(route_file),
                    "HARNESS_OUT_DIR": str(out_dir),
                    "RUN_OUTPUT_DIR": str(run_dir),
                    "GITHUB_OUTPUT": str(norm_out),
                }
            )
            self.assertEqual(rc, 0)
            from tests.test_action_wiring import _parse_github_output

            outputs = _parse_github_output(norm_out)
            self.assertEqual(outputs["model-used"], "opencode/gpt-5")

            # Verify post_review embeds the accepted fallback model into the persisted review state and summary.
            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            logs = _make_ff0002_5_stub_bin(stub_bin, state_dir)
            post_out = tmp / "post-output.txt"
            summary_file = tmp / "summary.md"
            post_rc = post_review.main(
                env={
                    "PATH": f"{stub_bin}{os.pathsep}{os.environ.get('PATH', '')}",
                    "GH_TOKEN": "ghs_test_token",
                    "ROUTE_FILE": str(route_file),
                    "RESULT_FILE": outputs["result-file"],
                    "REVIEW_BODY_FILE": outputs["review-body-file"],
                    "MODEL_USED": outputs["model-used"],
                    "FAIL_ON_RISK": "4",
                    "FAIL_JOB_ON_RISK": "false",
                    "POST_INLINE_COMMENTS": "false",
                    "GITHUB_OUTPUT": str(post_out),
                    "GITHUB_STEP_SUMMARY": str(summary_file),
                }
            )
            self.assertEqual(post_rc, 0)
            posted = json.loads(logs["reviews"].read_text(encoding="utf-8").splitlines()[0])
            self.assertIn('"model":"opencode/gpt-5"', posted["body"].replace(" ", ""))
            self.assertIn("opencode/gpt-5", summary_file.read_text(encoding="utf-8"))

    def test_main_normalize_rejects_malformed_route_missing_or_invalid_door(self) -> None:
        """Finding 8: malformed route files missing or having an invalid `door` fail cleanly."""
        for bad_route in (
            {k: v for k, v in SAMPLE_ROUTE.items() if k != "door"},
            {**SAMPLE_ROUTE, "door": ""},
            {**SAMPLE_ROUTE, "door": "side-door"},
        ):
            with self.subTest(door=bad_route.get("door")), tempfile.TemporaryDirectory() as td:
                tmp = Path(td)
                out_dir = tmp / "out"
                out_dir.mkdir()
                (out_dir / "result.json").write_text(json.dumps(self.raw_fixture), encoding="utf-8")
                (out_dir / "review-body.md").write_text(self.body_fixture, encoding="utf-8")
                route_file = tmp / "route.json"
                route_file.write_text(json.dumps(bad_route), encoding="utf-8")
                err_buf = io.StringIO()
                with redirect_stderr(err_buf):
                    rc = harness.main_normalize(
                        env={
                            "ROUTE_FILE": str(route_file),
                            "HARNESS_OUT_DIR": str(out_dir),
                            "RUN_OUTPUT_DIR": str(tmp / "run"),
                        }
                    )
                self.assertEqual(rc, 1)
                self.assertIn("door", err_buf.getvalue())


class TestEngineWarningsAndKernelForwarding(unittest.TestCase):
    """Per-engine input classification, warnings (68.D4), and kernel warning forwarding (68.S1)."""

    def test_input_classification_covers_every_action_yml_input_and_default(self) -> None:
        action_doc = yaml.safe_load(ACTION_YML.read_text(encoding="utf-8"))
        all_action_inputs = action_doc["inputs"]
        classified = (
            set(harness.SHARED_INPUTS)
            | set(harness.OPENCODE_ONLY_INPUTS)
            | set(harness.HARNESS_ONLY_INPUTS)
        )
        self.assertEqual(classified, set(all_action_inputs.keys()))
        self.assertEqual(len(all_action_inputs), 50)
        self.assertIn("operator-config-file", harness.HARNESS_ONLY_INPUTS)
        # Disjoint sets
        self.assertEqual(set(harness.SHARED_INPUTS) & set(harness.OPENCODE_ONLY_INPUTS), set())
        self.assertEqual(set(harness.SHARED_INPUTS) & set(harness.HARNESS_ONLY_INPUTS), set())
        self.assertEqual(set(harness.OPENCODE_ONLY_INPUTS) & set(harness.HARNESS_ONLY_INPUTS), set())
        # Defaults match action.yml exactly
        for name, (_, default_val) in harness.OPENCODE_ONLY_INPUTS.items():
            self.assertEqual(default_val, all_action_inputs[name]["default"], name)
        for name, (_, default_val) in harness.HARNESS_ONLY_INPUTS.items():
            self.assertEqual(default_val, all_action_inputs[name]["default"], name)

        # Every OpenCode-only and harness-only input is wired into the engine-warnings step env.
        warn_step = next(s for s in action_doc["runs"]["steps"] if s.get("id") == "engine-warnings")
        warn_env = warn_step["env"]
        for name, (env_var, _) in harness.OPENCODE_ONLY_INPUTS.items():
            self.assertEqual(warn_env.get(env_var), f"${{{{ inputs.{name} }}}}")
        for name, (env_var, _) in harness.HARNESS_ONLY_INPUTS.items():
            self.assertEqual(warn_env.get(env_var), f"${{{{ inputs.{name} }}}}")

        # operator-config-file is wired into harness-run and not into run (OpenCode).
        harness_step = next(s for s in action_doc["runs"]["steps"] if s.get("id") == "harness-run")
        self.assertEqual(harness_step["env"].get("OPERATOR_CONFIG_FILE"), "${{ inputs.operator-config-file }}")
        opencode_step = next(s for s in action_doc["runs"]["steps"] if s.get("id") == "run")
        self.assertNotIn("OPERATOR_CONFIG_FILE", opencode_step.get("env") or {})

        # Every model input that the start guidance names is a shared input wired into harness-run
        # and into route, which builds the OpenCode engine's chain.
        route_step = next(s for s in action_doc["runs"]["steps"] if s.get("id") == "route")
        self.assertEqual(
            {name for name, _, _ in harness.MODEL_INPUTS},
            {name for name in harness.SHARED_INPUTS if name == "model" or name.endswith("-model")},
        )
        for name, env_var, default_val in harness.MODEL_INPUTS:
            self.assertEqual(harness_step["env"].get(env_var), f"${{{{ inputs.{name} }}}}", name)
            self.assertEqual(route_step["env"].get(env_var), f"${{{{ inputs.{name} }}}}", name)
            self.assertEqual(default_val, all_action_inputs[name]["default"], name)
        self.assertIn(
            harness.OPENCODE_LAST_FALLBACK_MODEL_VALUE, all_action_inputs["last-fallback-model"]["description"]
        )

    def test_harness_mode_warns_on_non_default_opencode_only_inputs_in_log_and_summary(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            summary = Path(td) / "summary.md"
            buf = io.StringIO()
            env = {
                "ENGINE": "harness",
                "GITHUB_STEP_SUMMARY": str(summary),
                "INPUT_ALLOW_UNSANDBOXED_BASH": "true",
                "INPUT_OPENCODE_VERSION": "2.4.5",  # default -> no warning
                "INPUT_CUSTOM_PROMPT": "be strict",
            }
            with redirect_stderr(buf):
                rc = harness.main_warnings(env=env)
            self.assertEqual(rc, 0)
            stderr_text = buf.getvalue()
            summary_text = summary.read_text(encoding="utf-8")

            self.assertIn("::warning::", stderr_text)
            self.assertIn("allow-unsandboxed-bash", stderr_text)
            self.assertIn("custom-prompt", stderr_text)
            self.assertNotIn("opencode-version", stderr_text)

            self.assertIn("allow-unsandboxed-bash", summary_text)
            self.assertIn("custom-prompt", summary_text)
            self.assertNotIn("opencode-version", summary_text)

    def test_opencode_mode_warns_on_non_default_harness_only_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            summary = Path(td) / "summary.md"
            buf = io.StringIO()
            env = {
                "ENGINE": "opencode",
                "GITHUB_STEP_SUMMARY": str(summary),
                "INPUT_OPERATOR_CONFIG_FILE": ".github/operator-review.yaml",
            }
            with redirect_stderr(buf):
                rc = harness.main_warnings(env=env)
            self.assertEqual(rc, 0)
            self.assertIn("operator-config-file", buf.getvalue())
            self.assertIn("::warning::", buf.getvalue())
            self.assertIn("operator-config-file", summary.read_text(encoding="utf-8"))

            # Under engine: harness, setting operator-config-file emits no warning.
            summary_h = Path(td) / "summary-harness.md"
            buf_h = io.StringIO()
            with redirect_stderr(buf_h):
                rc_h = harness.main_warnings(
                    env={
                        "ENGINE": "harness",
                        "GITHUB_STEP_SUMMARY": str(summary_h),
                        "INPUT_OPERATOR_CONFIG_FILE": ".github/operator-review.yaml",
                    }
                )
            self.assertEqual(rc_h, 0)
            self.assertEqual(buf_h.getvalue(), "")
            self.assertFalse(summary_h.exists())

    def test_invalid_engine_fails_cleanly(self) -> None:
        """Finding 8: reject unknown, whitespace-padded, and explicit empty engine values."""
        for bad_engine in ("bogus", " harness ", "opencode ", " ", ""):
            with self.subTest(engine=bad_engine):
                with self.assertRaises(ValueError):
                    harness.validate_engine(bad_engine)

                buf = io.StringIO()
                with redirect_stderr(buf):
                    rc = harness.main_warnings(env={"ENGINE": bad_engine})
                self.assertEqual(rc, 1)
                self.assertIn("::error::", buf.getvalue())

                with tempfile.TemporaryDirectory() as td:
                    event_file = Path(td) / "event.json"
                    event_file.write_text("{}", encoding="utf-8")
                    buf2 = io.StringIO()
                    with redirect_stderr(buf2):
                        rc2 = route.main(
                            env={
                                "GITHUB_EVENT_PATH": str(event_file),
                                "ACTION_PATH": str(REPO_ROOT),
                                "ENGINE": bad_engine,
                            }
                        )
                    self.assertEqual(rc2, 1)
                    self.assertIn("::error::", buf2.getvalue())

                    route_file = Path(td) / "route.json"
                    route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
                    buf3 = io.StringIO()
                    with redirect_stderr(buf3):
                        rc3 = prepare_config.main(
                            env={
                                "ACTION_PATH": str(REPO_ROOT),
                                "ROUTE_FILE": str(route_file),
                                "RUNNER_TEMP": td,
                                "ENGINE": bad_engine,
                            }
                        )
                    self.assertEqual(rc3, 1)
                    self.assertIn("::error::", buf3.getvalue())

        # Unset ENGINE defaults to opencode.
        self.assertEqual(harness.validate_engine(None), "opencode")
        self.assertEqual(harness.engine_from_env({}), "opencode")

    def test_kernel_warnings_forwarded_to_job_log_and_step_summary(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            summary = Path(td) / "summary.md"
            buf = io.StringIO()
            stderr_sample = (
                "bytemark-review: repo config comes from base commit\n"
                "bytemark-review: warning: grants.env-allowlist[0] passes `RUST_LOG` into the shell sandbox\n"
                "bytemark-review: warning: models.chains.default[0] skipped because credential is unset\n"
            )
            with redirect_stderr(buf):
                forwarded = harness.forward_kernel_warnings(stderr_sample, env={"GITHUB_STEP_SUMMARY": str(summary)})
            self.assertEqual(len(forwarded), 2)
            stderr_text = buf.getvalue()
            summary_text = summary.read_text(encoding="utf-8")
            self.assertIn("::warning::grants.env-allowlist[0]", stderr_text)
            self.assertIn("models.chains.default[0]", stderr_text)
            self.assertIn("grants.env-allowlist[0]", summary_text)
            self.assertIn("models.chains.default[0]", summary_text)


class TestActionInputsYamlAndAllowBashFalse(unittest.TestCase):
    """Action-inputs YAML writer (68.R5, 68.D5, C3) and review.schema.json validation."""

    def test_write_action_inputs_validates_against_review_schema_and_generates_catalog(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            inputs_path, catalog_path = harness.write_action_inputs(
                tmp,
                allow_bash=False,
                timeout_minutes="45",
                primary_override="openai/gpt-5#high",
            )
            parsed = yaml.safe_load(inputs_path.read_text(encoding="utf-8"))
            REVIEW_CONFIG_VALIDATOR.validate(parsed)

            self.assertEqual(parsed["version"], 1)
            self.assertEqual(parsed["plugins"]["tools"]["disable"], ["shell"])
            self.assertEqual(parsed["settings"]["budget"]["run-time"], "45m")
            self.assertEqual(parsed["models"]["chains"]["default"][0], "openai/gpt-5#high")

            # Companion custom catalog covers anthropic/* and openai/* with #effort stripped.
            self.assertIsNotNone(catalog_path)
            assert catalog_path is not None
            self.assertEqual(parsed["plugins"]["load"], [{"catalog": catalog_path.name}])
            catalog_doc = yaml.safe_load(catalog_path.read_text(encoding="utf-8"))
            by_model = {row["model"]: row for row in catalog_doc["models"]}
            self.assertIn("openai/gpt-5", by_model)
            self.assertEqual(by_model["openai/gpt-5"]["wire-format"], "openai-responses")
            self.assertEqual(by_model["openai/gpt-5"]["credential-env"], "OPENAI_API_KEY")
            self.assertIn("anthropic/claude-sonnet-5-5", by_model)
            self.assertEqual(by_model["anthropic/claude-sonnet-5-5"]["wire-format"], "anthropic-messages")
            self.assertEqual(by_model["anthropic/claude-sonnet-5-5"]["credential-env"], "ANTHROPIC_API_KEY")

            # Providers bind anthropic/openai explicitly while leaving opencode/opencode-go to catalog defaults.
            by_provider = {p["id"]: p for p in parsed["providers"]}
            self.assertEqual(by_provider["anthropic"]["credential-env"], "ANTHROPIC_API_KEY")
            self.assertEqual(by_provider["openai"]["credential-env"], "OPENAI_API_KEY")
            self.assertNotIn("credential-env", by_provider["opencode"])
            self.assertNotIn("credential-env", by_provider["opencode-go"])

    def test_write_action_inputs_default_chains_deduplicate_shared_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            inputs_path, catalog_path = harness.write_action_inputs(td)
            parsed = yaml.safe_load(inputs_path.read_text(encoding="utf-8"))
            self.assertEqual(
                parsed["models"]["chains"],
                {
                    "critical": [
                        "anthropic/claude-opus-5-5#high",
                        "opencode-go/deepseek-v4.1-flash#max",
                    ],
                    "default": [
                        "anthropic/claude-sonnet-5-5#high",
                        "opencode-go/deepseek-v4.1-flash#max",
                    ],
                    "light": [
                        "opencode-go/deepseek-v4.1-flash#max",
                        "anthropic/claude-sonnet-5-5#high",
                    ],
                },
            )
            self.assertIsNotNone(catalog_path)
            catalog = yaml.safe_load(catalog_path.read_text(encoding="utf-8"))
            # The harness has its own rows for opencode/ and opencode-go/ models, so the file names none.
            self.assertEqual(
                [row["model"] for row in catalog["models"]],
                ["anthropic/claude-opus-5-5", "anthropic/claude-sonnet-5-5"],
            )

    def test_write_action_inputs_writes_no_catalog_when_the_harness_has_every_row(self) -> None:
        go, free = "opencode-go/deepseek-v4.1-flash#max", "opencode/deepseek-v4.1-flash-free#max"
        with tempfile.TemporaryDirectory() as td:
            inputs_path, catalog_path = harness.write_action_inputs(
                td, default_model=go, critical_model=go, light_model=go, default_fallback=go, critical_fallback=go,
                last_fallback=free,
            )
            parsed = yaml.safe_load(inputs_path.read_text(encoding="utf-8"))
            self.assertIsNone(catalog_path)
            self.assertNotIn("plugins", parsed)
            self.assertEqual(parsed["models"]["chains"]["default"], [go, free])

    def test_the_harness_gets_an_opencode_model_only_when_the_operator_sets_one(self) -> None:
        """#246: OpenCode refuses its free models to the harness, so no default chain may name one."""
        action_inputs = yaml.safe_load((REPO_ROOT / "action.yml").read_text(encoding="utf-8"))["inputs"]
        defaults = {env_var: action_inputs[name]["default"] for name, env_var, _ in harness.MODEL_INPUTS}
        free = "opencode/deepseek-v4.1-flash-free#max"
        for name, set_by_operator, expected in (("defaults", {}, []), ("set", {"LAST_FALLBACK_MODEL": free}, [free])):
            with self.subTest(name), tempfile.TemporaryDirectory() as td:
                tmp = Path(td)
                route_file = tmp / "route.json"
                route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
                stub = write_exec_bytes(tmp / "stub-bytemark-review", stub_harness_bytes())
                env = {
                    "ACTION_PATH": str(REPO_ROOT),
                    "ROUTE_FILE": str(route_file),
                    "REPO_ROOT": str(REPO_ROOT),
                    "RUN_OUTPUT_DIR": str(tmp / "run-out"),
                    "PATH": os.environ.get("PATH", ""),
                    **defaults,
                    **set_by_operator,
                }
                with mock.patch.object(harness, "fetch_verified", return_value=stub), redirect_stderr(io.StringIO()):
                    self.assertEqual(harness.main_run(env=env), 0)
                written = (tmp / "run-out" / "config" / "action-inputs.yaml").read_text(encoding="utf-8")
                chains = yaml.safe_load(written)["models"]["chains"]
                self.assertEqual(set(chains), {"critical", "default", "light"})
                for tier, chain in chains.items():
                    self.assertEqual([model for model in chain if model.startswith("opencode/")], expected, tier)

    def test_default_action_inputs_models_are_backed_by_pinned_tag_or_catalog(self) -> None:
        """Every default model in write_action_inputs must exist in action-inputs-catalog.yaml
        or in the pinned harness tag's built-in opencode/opencode-go catalogs (ADR-0002 / FF-0002-5)."""
        pin = json.loads((REPO_ROOT / "bytemark" / "harness-pin.json").read_text(encoding="utf-8"))
        pin_tag = pin["tag"]
        with tempfile.TemporaryDirectory() as td:
            inputs_path, catalog_path = harness.write_action_inputs(td)
            parsed = yaml.safe_load(inputs_path.read_text(encoding="utf-8"))
            declared_models = set()
            if catalog_path is not None:
                cat = yaml.safe_load(catalog_path.read_text(encoding="utf-8"))
                declared_models = {row["model"] for row in cat.get("models", [])}

            # Read built-in opencode/opencode-go catalog rows from HEAD and (when fetched) pin_tag.
            catalog_files = (
                "harness/crates/plugins/opencode/src/lib.rs",
                "harness/crates/plugins/opencode-go/src/lib.rs",
            )
            head_sources = "\n".join(
                (REPO_ROOT / rel).read_text(encoding="utf-8") for rel in catalog_files
            )
            refs_to_check: list[tuple[str, str]] = [("HEAD", head_sources)]
            tag_check = subprocess.run(
                ["git", "-C", str(REPO_ROOT), "rev-parse", "-q", "--verify", f"refs/tags/{pin_tag}"],
                capture_output=True,
                text=True,
                check=False,
            )
            if tag_check.returncode == 0:
                pinned_sources = "\n".join(
                    subprocess.run(
                        ["git", "-C", str(REPO_ROOT), "show", f"{pin_tag}:{rel}"],
                        capture_output=True,
                        text=True,
                        check=True,
                    ).stdout
                    for rel in catalog_files
                )
                refs_to_check.append((pin_tag, pinned_sources))

            for tier, entries in parsed["models"]["chains"].items():
                for entry in entries:
                    base = entry.split("#", 1)[0]
                    if base in declared_models:
                        continue
                    for ref_name, sources in refs_to_check:
                        self.assertIn(
                            f'"{base}"',
                            sources,
                            f"Default model {base!r} (tier {tier}) is missing from both "
                            f"action-inputs-catalog.yaml and {ref_name} built-in catalogs",
                        )

    def test_allow_bash_false_records_operator_reason_and_floors_merge_risk_at_3(self) -> None:
        """68.D5: allow-bash: 'false' writes plugins.tools.disable: [shell] and floors one-way-door at 3."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            inputs_path, _ = harness.write_action_inputs(tmp, allow_bash=False)
            parsed = yaml.safe_load(inputs_path.read_text(encoding="utf-8"))
            self.assertEqual(parsed["plugins"]["tools"]["disable"], ["shell"])

            raw = json.loads((FIXTURE_DIR / "result.json").read_text(encoding="utf-8"))
            raw["shell"] = {"state": "denied", "reason": "operator"}
            normalized = harness.normalize_harness_result(raw, door="one-way-door")
            self.assertEqual(normalized["merge_risk"], 3)
            self.assertEqual(normalized["verdict"], "MERGE_WITH_CAUTION")


class TestBaseCommitRouting(unittest.TestCase):
    """68.R7: under engine: harness, route.py reads repo config from the base commit, not the working tree."""

    def test_harness_reads_repo_config_from_base_commit_while_opencode_reads_working_tree(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "route@example.invalid")
            _git(repo, "config", "user.name", "Route")

            cfg_path = repo / ".github" / "bytemark.json"
            cfg_path.parent.mkdir(parents=True)
            cfg_path.write_text(
                json.dumps({"workflows": {"feature": {"skills": ["feature-review", "base-only-skill"]}}}),
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base config")
            base_sha = _git(repo, "rev-parse", "HEAD")
            _git(repo, "update-ref", "refs/remotes/origin/main", base_sha)

            _git(repo, "checkout", "-q", "-b", "feat/change-config")
            cfg_path.write_text(
                json.dumps({"workflows": {"feature": {"skills": ["feature-review", "head-only-skill"]}}}),
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: mutate repo config on head")
            head_sha = _git(repo, "rev-parse", "HEAD")

            event_file = tmp / "event.json"
            event_file.write_text(
                json.dumps(
                    {
                        "action": "opened",
                        "repository": {"full_name": "o/r"},
                        "pull_request": {
                            "number": 55,
                            "title": "feat: change config",
                            "draft": False,
                            "author_association": "OWNER",
                            "additions": 3,
                            "deletions": 1,
                            "changed_files": 1,
                            "user": {"type": "User"},
                            "labels": [{"name": "feature"}],
                            "base": {"ref": "main", "sha": base_sha},
                            "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                        },
                    }
                ),
                encoding="utf-8",
            )
            linked = tmp / "linked.json"
            linked.write_text("[]", encoding="utf-8")
            prior = tmp / "prior.json"
            prior.write_text("[]", encoding="utf-8")
            common_env = {
                "OA_LINKED_ISSUES_FILE": str(linked),
                "OA_PRIOR_REVIEWS_FILE": str(prior),
                "RUNNER_TEMP": str(tmp),
                "PATH": os.environ.get("PATH", ""),
            }

            harness_route = route.route_pr(str(event_file), str(REPO_ROOT), str(repo), env={**common_env, "ENGINE": "harness"})
            self.assertIn("base-only-skill", harness_route["skills"])
            self.assertNotIn("head-only-skill", harness_route["skills"])
            self.assertEqual(harness_route["base_sha"], base_sha)
            self.assertEqual(harness_route["pr_author"], "trusted")
            self.assertEqual(harness_route["pr_from"], "same-repo")

            # From v3.0.0 opencode reads the base commit by default too; `head` is the opt-in that reads the checkout.
            opencode_route = route.route_pr(
                str(event_file), str(REPO_ROOT), str(repo),
                env={**common_env, "ENGINE": "opencode", "REPO_CONFIG_SOURCE": "head"},
            )
            self.assertIn("head-only-skill", opencode_route["skills"])
            self.assertNotIn("base-only-skill", opencode_route["skills"])

            # When base commit lacks .github/bytemark.json and head adds it, harness ignores the head file.
            repo2 = tmp / "repo2"
            repo2.mkdir()
            _git(repo2, "init", "-q", "-b", "main")
            _git(repo2, "config", "user.email", "route@example.invalid")
            _git(repo2, "config", "user.name", "Route")
            (repo2 / "README.md").write_text("hi\n", encoding="utf-8")
            _git(repo2, "add", ".")
            _git(repo2, "commit", "-q", "-m", "chore: init")
            base_sha2 = _git(repo2, "rev-parse", "HEAD")
            _git(repo2, "update-ref", "refs/remotes/origin/main", base_sha2)
            _git(repo2, "checkout", "-q", "-b", "feat/add-cfg")
            cfg2 = repo2 / ".github" / "bytemark.json"
            cfg2.parent.mkdir(parents=True)
            cfg2.write_text(
                json.dumps({"workflows": {"feature": {"skills": ["feature-review", "pr-injected-skill"]}}}),
                encoding="utf-8",
            )
            _git(repo2, "add", ".")
            _git(repo2, "commit", "-q", "-m", "feat: add config on head")
            head_sha2 = _git(repo2, "rev-parse", "HEAD")
            event_file2 = tmp / "event2.json"
            event_file2.write_text(
                json.dumps(
                    {
                        "action": "opened",
                        "repository": {"full_name": "o/r"},
                        "pull_request": {
                            "number": 56,
                            "title": "feat: add cfg",
                            "draft": False,
                            "author_association": "OWNER",
                            "additions": 3,
                            "deletions": 0,
                            "changed_files": 1,
                            "user": {"type": "User"},
                            "labels": [{"name": "feature"}],
                            "base": {"ref": "main", "sha": base_sha2},
                            "head": {"sha": head_sha2, "repo": {"full_name": "o/r"}},
                        },
                    }
                ),
                encoding="utf-8",
            )
            harness_route2 = route.route_pr(str(event_file2), str(REPO_ROOT), str(repo2), env={**common_env, "ENGINE": "harness"})
            self.assertNotIn("pr-injected-skill", harness_route2["skills"])


class TestBwrapProvisioningTrap(unittest.TestCase):
    """68.R6: engine: harness + allow-bash: true + allow-unsandboxed-bash: true STILL provisions bwrap."""

    def test_harness_provisions_bwrap_even_when_allow_unsandboxed_is_true(self) -> None:
        calls: list[list[str]] = []

        def fake_run(cmd: list[str], **kwargs: Any) -> subprocess.CompletedProcess[bytes]:
            calls.append(list(cmd))
            return subprocess.CompletedProcess(cmd, 0, b"", b"")

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            iso = tmp / "iso"
            skills = iso / ".config" / "opencode" / "skills"
            skills.mkdir(parents=True)
            ws = tmp / "ws"
            ws.mkdir()

            env = {"RUNNER_ENVIRONMENT": "github-hosted"}
            mode, wrapper = sandbox.setup_shell(
                str(REPO_ROOT),
                str(iso),
                str(skills),
                str(ws),
                env,
                allow_bash=True,
                allow_unsandboxed=True,
                engine="harness",
                run=fake_run,
            )
            self.assertEqual(mode, sandbox.MODE_SANDBOX)
            self.assertEqual(wrapper, "")
            self.assertTrue(any(cmd[:3] == ["sudo", "-n", "true"] for cmd in calls), calls)

            # With allow_bash=False under harness, provisioning does not run.
            calls.clear()
            mode_off, _ = sandbox.setup_shell(
                str(REPO_ROOT),
                str(iso),
                str(skills),
                str(ws),
                env,
                allow_bash=False,
                allow_unsandboxed=True,
                engine="harness",
                run=fake_run,
            )
            self.assertEqual(mode_off, sandbox.MODE_DENY)
            self.assertEqual(calls, [])

            # Under engine: opencode, allow_unsandboxed=True keeps existing unsandboxed behavior (no provision).
            calls.clear()
            buf = io.StringIO()
            with redirect_stderr(buf):
                mode_oc, _ = sandbox.setup_shell(
                    str(REPO_ROOT),
                    str(iso),
                    str(skills),
                    str(ws),
                    env,
                    allow_bash=True,
                    allow_unsandboxed=True,
                    engine="opencode",
                    run=fake_run,
                )
            self.assertEqual(mode_oc, sandbox.MODE_UNSANDBOXED)
            self.assertEqual(calls, [])


class TestFailedHarnessRunAndLogs(unittest.TestCase):
    """68.R9 & C11: failed harness run writes no RESULT_FILE and collect_logs captures attempt-summary.md + harness.err."""

    def test_nonzero_harness_exit_writes_no_result_and_collects_redacted_logs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)
            launch_log = tmp / "launches.jsonl"
            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            secret_token = "sk-ant-secret-value-12345678"
            stub_bytes = stub_harness_bytes(
                launch_log=launch_log,
                exit_code=1,
                stdout_lines=[f"child stdout leaked {secret_token}"],
                stderr_lines=[
                    f"bytemark-review: warning: failed with secret {secret_token}",
                    f"fatal: provider unreachable with key {secret_token}",
                ],
            )
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {target_key: {"asset": asset_name, "sha256": hashlib.sha256(stub_bytes).hexdigest()}},
                    }
                ),
                encoding="utf-8",
            )
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            gh_out = tmp / "gh-out.txt"
            summary = tmp / "summary.md"
            run_dir = tmp / "run-out"

            server, _ = make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                out_buf = io.StringIO()
                err_buf = io.StringIO()
                with redirect_stdout(out_buf), redirect_stderr(err_buf):
                    rc = harness.main_run(
                        env={
                            "ACTION_PATH": str(action_copy),
                            "ROUTE_FILE": str(route_file),
                            "REPO_ROOT": str(REPO_ROOT),
                            "RUN_OUTPUT_DIR": str(run_dir),
                            "GITHUB_OUTPUT": str(gh_out),
                            "GITHUB_STEP_SUMMARY": str(summary),
                            "ANTHROPIC_API_KEY": secret_token,
                            harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                        }
                    )
            finally:
                server.shutdown()
                server.server_close()

            self.assertEqual(rc, 1)
            from tests.test_action_wiring import _parse_github_output

            outputs = _parse_github_output(gh_out)
            self.assertEqual(outputs["run-output-dir"], str(run_dir))
            self.assertNotIn("out-dir", outputs)
            self.assertFalse((run_dir / "result.json").exists())
            self.assertFalse((run_dir / "out" / "result.json").exists())

            # Finding 6: secret must be redacted BEFORE printing to stdout/stderr or writing harness.err.
            self.assertNotIn(secret_token, out_buf.getvalue())
            self.assertIn("***", out_buf.getvalue())
            self.assertNotIn(secret_token, err_buf.getvalue())
            self.assertIn("***", err_buf.getvalue())
            original_err = (run_dir / "harness.err").read_text(encoding="utf-8")
            self.assertNotIn(secret_token, original_err)
            self.assertIn("***", original_err)

            summary_text = summary.read_text(encoding="utf-8")
            self.assertIn("failed with secret", summary_text)
            self.assertNotIn(secret_token, summary_text)
            self.assertIn("***", summary_text)

            # collect_logs picks up attempt-summary.md and harness.err and redacts secrets.
            collected_dir, copied = collect_logs.collect_logs(
                run_dir, tmp / "collected", env={"ANTHROPIC_API_KEY": secret_token}
            )
            self.assertIn("attempt-summary.md", copied)
            self.assertIn("harness.err", copied)
            err_redacted = (Path(collected_dir) / "harness.err").read_text(encoding="utf-8")
            self.assertNotIn(secret_token, err_redacted)
            self.assertIn("***", err_redacted)


class TestHarnessStartGuidance(unittest.TestCase):
    """#238: a failed harness run names the workflow setting that fixes a known start failure."""

    MISSING_BASE_LINE = "bytemark-review: invalid input: the base revision does not name a commit"
    # The stub prints the config file path that main_run passed in place of each marker.
    ACTION_INPUTS = "@ACTION_INPUTS@"
    OPERATOR_CONFIG = "@OPERATOR_CONFIG@"
    OPERATOR_FILE_ADVICE = (
        "The harness has no model catalog that lists a model in the operator config file. Change it there to a "
        "model that the harness supports, or set `engine: opencode`, which does not read that file."
    )
    BAD = "google/gemini-2.5-pro"

    @staticmethod
    def failure(status: int = 2) -> str:
        return f"Harness binary exited with status {status}; writing no result and posting no review."

    @staticmethod
    def inputs_advice(*names: str) -> str:
        quoted = [f"`{name}`" for name in names]
        listed = quoted[0] if len(quoted) == 1 else ", ".join(quoted[:-1]) + f" and {quoted[-1]}"
        several = len(names) > 1
        return (
            f"The harness has no model catalog that lists the model in the {listed} "
            f"{'inputs' if several else 'input'}. Change {'them' if several else 'it'} to a model that the "
            "harness supports, or set `engine: opencode` to run it with OpenCode."
        )

    @classmethod
    def unknown_model_line(
        cls,
        tier: str = "default",
        index: int = 0,
        *,
        model: str = BAD,
        file: str | None = None,
        layer: str = "operator layer, Action inputs",
        hint: bool = True,
    ) -> str:
        """The kernel's line; `hint=False` is the shorter text that `resolve_chain` prints."""
        return (
            f"bytemark-review: invalid config: {cls.ACTION_INPUTS if file is None else file} ({layer}): "
            f"models.chains.{tier}[{index}]: model `{model}` is not in any loaded model catalog"
            + ("; check the spelling or load a catalog that defines it" if hint else "")
        )

    def _run(
        self,
        stderr_lines: list[str],
        extra_env: dict[str, str] | None = None,
        *,
        exit_code: int = 2,
        repo_root: Path = REPO_ROOT,
        route: dict[str, Any] | None = None,
        run_dir: Callable[[Path], Path] | None = None,
        startup_error: dict[str, Any] | None = None,
    ) -> tuple[int, list[str], list[str]]:
        """Run main_run with a stub harness that prints `stderr_lines` and, as a new harness does, writes
        `startup_error` to its output directory; return rc, ::error:: and ::warning:: lines."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)
            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            stub_bytes = stub_harness_bytes(exit_code=exit_code, stderr_lines=stderr_lines)
            for marker, flag in ((self.ACTION_INPUTS, "--action-inputs"), (self.OPERATOR_CONFIG, "--operator-config")):
                stub_bytes = stub_bytes.replace(marker.encode(), f"' + sys.argv[sys.argv.index({flag!r}) + 1] + '".encode())
            if startup_error is not None:
                write_file = (
                    "error_dir = pathlib.Path(args[args.index('--out-dir') + 1])\n"
                    "error_dir.mkdir(parents=True, exist_ok=True)\n"
                    f"(error_dir / 'startup-error.json').write_text({json.dumps(startup_error)!r}, encoding='utf-8')\n"
                )
                stub_bytes = stub_bytes.replace(b"summary = ", write_file.encode() + b"summary = ", 1)
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {target_key: {"asset": asset_name, "sha256": hashlib.sha256(stub_bytes).hexdigest()}},
                    }
                ),
                encoding="utf-8",
            )
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route or SAMPLE_ROUTE), encoding="utf-8")
            server, _ = make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                err_buf = io.StringIO()
                with redirect_stdout(io.StringIO()), redirect_stderr(err_buf):
                    rc = harness.main_run(
                        env={
                            "ACTION_PATH": str(action_copy),
                            "ROUTE_FILE": str(route_file),
                            "REPO_ROOT": str(repo_root),
                            "RUN_OUTPUT_DIR": str(run_dir(tmp) if run_dir else tmp / "run-out"),
                            "GITHUB_OUTPUT": str(tmp / "gh-out.txt"),
                            "GITHUB_STEP_SUMMARY": str(tmp / "summary.md"),
                            harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                            **(extra_env or {}),
                        }
                    )
            finally:
                server.shutdown()
                server.server_close()
        lines = err_buf.getvalue().splitlines()
        return (
            rc,
            [line for line in lines if line.startswith("::error::")],
            [line for line in lines if line.startswith("::warning::")],
        )

    def _advice(self, stderr_lines: list[str], extra_env: dict[str, str] | None = None, **run_args: Any) -> str:
        """Return the text after the unchanged failure sentence in the single exit-2 annotation."""
        rc, errors, _ = self._run(stderr_lines, extra_env, **run_args)
        self.assertEqual(rc, 1)
        self.assertEqual(len(errors), 1, errors)
        lead = f"::error::{self.failure()} "
        self.assertTrue(errors[0].startswith(lead), errors[0])
        return errors[0][len(lead) :]

    def _operator_config(self) -> Path:
        """An operator config outside the checkout; main_run copies it and passes the copy's path."""
        folder = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, folder)
        path = folder / "op-review.yaml"
        path.write_text(f"version: 1\nmodels:\n  chains:\n    default:\n      - {self.BAD}\n", encoding="utf-8")
        return path

    def test_unknown_model_names_the_input_that_fills_the_slot(self) -> None:
        cases = {
            "default-model": ({"DEFAULT_MODEL": self.BAD}, self.unknown_model_line(), ["default-model"]),
            "model input, resolve_chain text": (
                {"MODEL_OVERRIDE": "openrouter/x-ai/grok-4"},
                self.unknown_model_line("light", 0, model="openrouter/x-ai/grok-4", hint=False),
                ["model"],
            ),
            "a line and column after the file": (
                {"LIGHT_MODEL": self.BAD},
                self.unknown_model_line("light", 0).replace(" (operator", ":4:7 (operator", 1),
                ["light-model"],
            ),
            # The chain holds each input's value without surrounding blanks.
            "two inputs with the same value": (
                {"DEFAULT_MODEL": self.BAD, "LIGHT_MODEL": f" {self.BAD} "},
                self.unknown_model_line("default", 0),
                ["default-model", "light-model"],
            ),
            "three inputs with the same value": (
                {"MODEL_OVERRIDE": self.BAD, "DEFAULT_MODEL": self.BAD, "CRITICAL_MODEL": self.BAD},
                self.unknown_model_line("critical", 0),
                ["model", "default-model", "critical-model"],
            ),
            "an input that holds part of the model": (
                {"DEFAULT_MODEL": self.BAD, "LIGHT_MODEL": "google/gemini-2.5"},
                self.unknown_model_line("default", 0),
                ["default-model"],
            ),
        }
        for name, (inputs, line, named) in cases.items():
            with self.subTest(name):
                self.assertEqual(self._advice([line], inputs), self.inputs_advice(*named))

    def test_every_slot_names_the_inputs_that_fill_it(self) -> None:
        # Read the chains from the file that write_action_inputs writes, so the advice cannot drift from it.
        keyword = {
            "model": "primary_override",
            "default-model": "default_model",
            "critical-model": "critical_model",
            "light-model": "light_model",
            "default-fallback-model": "default_fallback",
            "critical-fallback-model": "critical_fallback",
            "last-fallback-model": "last_fallback",
        }
        self.assertEqual(set(keyword), {name for name, _, _ in harness.MODEL_INPUTS})
        defaults = harness.model_inputs_from_env({})
        with tempfile.TemporaryDirectory() as td:
            for bad_input in keyword:
                inputs = {**defaults, bad_input: "acme/bad-model"}
                path, _ = harness.write_action_inputs(Path(td) / bad_input, **{keyword[k]: v for k, v in inputs.items()})
                chains = yaml.safe_load(path.read_text(encoding="utf-8"))["models"]["chains"]
                bad_slots = 0
                for tier, entries in chains.items():
                    for index, entry in enumerate(entries):
                        bad_slots += entry == "acme/bad-model"
                        holders = [name for name, value in inputs.items() if value == entry]
                        with self.subTest(bad_input=bad_input, slot=f"{tier}[{index}]"):
                            line = self.unknown_model_line(tier, index, model=entry, file=str(path))
                            self.assertEqual(
                                harness.harness_start_guidance(2, line, inputs, action_inputs_file=path),
                                self.inputs_advice(*holders),
                            )
                self.assertGreater(bad_slots, 0, bad_input)

    def test_secret_model_names_only_the_input_that_holds_it(self) -> None:
        secret = "ghp_secretvalue1234567890abcd"
        cases = {
            "wholly a secret": ({"DEFAULT_MODEL": secret}, "[REDACTED]", ["default-model"]),
            "opencode-go/<secret>": ({"DEFAULT_MODEL": f"opencode-go/{secret}"}, "opencode-go/[REDACTED]", ["default-model"]),
            "the same secret in two inputs": (
                {"DEFAULT_MODEL": secret, "LIGHT_MODEL": secret},
                "***",
                ["default-model", "light-model"],
            ),
        }
        for name, (inputs, printed, named) in cases.items():
            with self.subTest(name):
                rc, errors, _ = self._run([self.unknown_model_line(model=printed)], {"GH_TOKEN": secret, **inputs})
                self.assertEqual(rc, 1)
                self.assertEqual(errors, [f"::error::{self.failure()} {self.inputs_advice(*named)}"])

    def test_long_and_marker_heavy_lines_return_quickly(self) -> None:
        path = "/runner/_temp/run/config/action-inputs.yaml"
        inputs = {**harness.model_inputs_from_env({}), "default-model": "sec12345" * 14 + "z"}
        lines = {
            "14 markers": (self.unknown_model_line(model="[REDACTED]" * 14 + "z", file=path), ["default-model"]),
            "30 markers": (self.unknown_model_line(model="***" * 30, file=path), ["default-model"]),
            "100k spaces and parentheses": ("bytemark-review: invalid config: " + " (a" * 33000 + " end", []),
            "100k layer labels": ("bytemark-review: invalid config: " + " (x): " * 16000 + "end", []),
            "100k model characters": (
                self.unknown_model_line(model="a" * 100000, file=path).replace("catalog;", "catalog!;"),
                [],
            ),
        }
        for name, (line, named) in lines.items():
            with self.subTest(name):
                start = time.perf_counter()
                advice = harness.harness_start_guidance(2, line, inputs, action_inputs_file=path)
                self.assertLess(time.perf_counter() - start, 0.1)
                self.assertEqual(advice, self.inputs_advice(*named) if named else "")

    def test_operator_file_model_points_to_that_file(self) -> None:
        line = self.unknown_model_line(file=self.OPERATOR_CONFIG, layer="operator layer, operator file")
        for name, inputs in {"no input holds it": {}, "an input holds it too": {"DEFAULT_MODEL": self.BAD}}.items():
            with self.subTest(name):
                self.assertEqual(
                    self._advice([line], {"OPERATOR_CONFIG_FILE": str(self._operator_config()), **inputs}),
                    self.OPERATOR_FILE_ADVICE,
                )

    def test_config_paths_match_as_the_action_passed_them(self) -> None:
        def behind_a_symlink(tmp: Path) -> Path:
            (tmp / "real").mkdir()
            (tmp / "link").symlink_to(tmp / "real", target_is_directory=True)
            return tmp / "link" / "run"

        self.assertEqual(
            self._advice([self.unknown_model_line()], {"DEFAULT_MODEL": self.BAD}, run_dir=behind_a_symlink),
            self.inputs_advice("default-model"),
        )

    def test_advice_holds_no_text_from_the_error_output(self) -> None:
        rc, errors, _ = self._run(
            [self.unknown_model_line(model="acme/modelcanary")],
            {"DEFAULT_MODEL": "acme/modelcanary"},
            run_dir=lambda tmp: tmp / "pathcanary (a b)" / "run",
        )
        self.assertEqual(rc, 1)
        self.assertEqual(errors, [f"::error::{self.failure()} {self.inputs_advice('default-model')}"])
        self.assertNotIn("canary", errors[0])

    def test_missing_base_commit_says_to_set_fetch_depth(self) -> None:
        self.assertEqual(
            self._advice([self.MISSING_BASE_LINE]),
            self.MISSING_BASE_ADVICE,
        )

    MISSING_BASE_ERROR = {"version": 1, "name": "missing-base-commit"}
    UNKNOWN_MODEL_ERROR = {"version": 1, "name": "unknown-model", "source": "action-inputs", "tier": "default", "index": 0}
    MISSING_BASE_ADVICE = (
        "The checkout does not contain the pull request's base commit. "
        "Set `fetch-depth: 0` on the `actions/checkout` step."
    )

    def test_startup_error_file_picks_the_advice_when_the_text_is_reworded(self) -> None:
        reworded = ["bytemark-review: the run cannot start"]
        bad_default = {"DEFAULT_MODEL": self.BAD}
        for startup_error, advice in (
            (self.MISSING_BASE_ERROR, self.MISSING_BASE_ADVICE),
            (self.UNKNOWN_MODEL_ERROR, self.inputs_advice("default-model")),
            ({**self.UNKNOWN_MODEL_ERROR, "source": "operator-file"}, self.OPERATOR_FILE_ADVICE),
        ):
            with self.subTest(startup_error):
                self.assertEqual(self._advice(reworded, bad_default, startup_error=startup_error), advice)

    def test_startup_error_file_counts_only_from_this_run_and_with_exit_status_2(self) -> None:
        def with_old_file(tmp: Path) -> Path:
            out = tmp / "run-out" / "out"
            out.mkdir(parents=True)
            (out / "startup-error.json").write_text(json.dumps(self.MISSING_BASE_ERROR), encoding="utf-8")
            return tmp / "run-out"

        other = ["bytemark-review: invalid input: the head revision does not name a commit"]
        rc, errors, _ = self._run(other, run_dir=with_old_file)
        self.assertEqual((rc, errors), (1, [f"::error::{self.failure()}"]))

        real_unlink = Path.unlink

        def refuse(path: Path, missing_ok: bool = False) -> None:
            if path.name == harness.STARTUP_ERROR_FILE:
                raise PermissionError("denied")
            real_unlink(path, missing_ok=missing_ok)

        with mock.patch.object(Path, "unlink", refuse):
            rc, errors, _ = self._run(other, run_dir=with_old_file)
        self.assertEqual((rc, errors), (1, [f"::error::{self.failure()}"]))
        rc, errors, _ = self._run(other, exit_code=1, startup_error=self.MISSING_BASE_ERROR)
        self.assertEqual((rc, errors), (1, [f"::error::{self.failure(1)}"]))

    def test_invalid_startup_error_file_leaves_the_choice_to_the_error_text(self) -> None:
        base, model = self.MISSING_BASE_ERROR, self.UNKNOWN_MODEL_ERROR
        texts: dict[str, bytes] = {
            name: json.dumps(value).encode()
            for name, value in {
                "a list": [base],
                "no version": {"name": base["name"]},
                "another version": {**base, "version": 2},
                "a boolean version": {**base, "version": True},
                "an unknown name": {**base, "name": "::error::other"},
                "a name that is not text": {**base, "name": [base["name"]]},
                "an extra key": {**base, "note": "x"},
                "a missing key": {key: value for key, value in model.items() if key != "tier"},
                "an unknown source": {**model, "source": "repo"},
                "a source that is not text": {**model, "source": ["action-inputs"]},
                "a tier with a line end": {**model, "tier": "default\n"},
                "a tier that is not text": {**model, "tier": 1},
                "a negative index": {**model, "index": -1},
                "a boolean index": {**model, "index": False},
                "a decimal index": {**model, "index": 0.0},
            }.items()
        }
        texts["an empty file"] = b""
        texts["not JSON"] = b"missing-base-commit"
        texts["not UTF-8"] = json.dumps(base).encode() + b"\xff"
        texts["deep nesting"] = b"[" * 512
        texts["too large"] = json.dumps(base).encode() + b" " * 1024
        inputs = {**harness.model_inputs_from_env({}), "default-model": self.BAD}
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "startup-error.json"

            def guidance(line: str) -> str:
                return harness.harness_start_guidance(
                    2, f"{line}\n", inputs, action_inputs_file=self.ACTION_INPUTS, startup_error_file=path
                )

            path.write_text(json.dumps(base), encoding="utf-8")
            self.assertEqual(guidance("reworded"), self.MISSING_BASE_ADVICE)
            for name, data in texts.items():
                with self.subTest(name):
                    path.write_bytes(data)
                    self.assertEqual(guidance("reworded"), "")
                    self.assertEqual(guidance(self.unknown_model_line()), self.inputs_advice("default-model"))
            path.unlink()

            def fill_pipe(pipe: Path) -> None:
                os.mkfifo(pipe)
                fd = os.open(pipe, os.O_RDWR)
                self.addCleanup(os.close, fd)
                os.write(fd, json.dumps(base).encode())

            good = Path(td) / "good.json"
            good.write_text(json.dumps(base), encoding="utf-8")
            for name, make in {
                "a missing file": lambda: None,
                "a symlink": lambda: path.symlink_to(good),
                "a directory": path.mkdir,
                "an empty named pipe": lambda: os.mkfifo(path),
                "a named pipe that holds a valid text": lambda: fill_pipe(path),
            }.items():
                with self.subTest(name):
                    make()
                    self.assertEqual(guidance("reworded"), "")
                    self.assertEqual(guidance(self.unknown_model_line()), self.inputs_advice("default-model"))
                    if path.is_dir():
                        path.rmdir()
                    else:
                        path.unlink(missing_ok=True)

    def test_unrelated_harness_failure_gets_no_guidance(self) -> None:
        for final in (
            f"bytemark-review: invalid config: {self.ACTION_INPUTS} (operator layer, Action inputs): "
            "models.chains.default: every model in `models.chains.default` was skipped because its credential "
            "environment variable is not set",
            "bytemark-review: invalid input: the head revision does not name a commit",
        ):
            with self.subTest(final=final):
                rc, errors, _ = self._run([final])
                self.assertEqual(rc, 1)
                self.assertEqual(errors, [f"::error::{self.failure()}"])

    def test_error_about_another_file_or_slot_gets_no_guidance(self) -> None:
        # A pull request controls file paths, YAML keys and model output that reach stderr, and a review
        # failure (exit 1) can quote them. Only an exit-2 last line about the Action's own config file and a
        # slot that it filled chooses the advice.
        model_line = self.unknown_model_line()
        spoof_key = (
            "x (operator layer, Action inputs): models.chains.default[0]: "
            "model `attacker/spoofed` is not in any loaded model catalog"
        )
        cases: dict[str, tuple[int, list[str]]] = {
            "earlier lines": (2, [self.MISSING_BASE_LINE, model_line, "bytemark-review: the model request failed: 500"]),
            "exit 1 with the exact base line": (1, [self.MISSING_BASE_LINE]),
            "exit 1 with the exact model line": (1, [model_line]),
            "exit 1 review failure quoting the base text": (
                1,
                ["bytemark-review: the review failed: invalid input: the base revision does not name a commit"],
            ),
            "exit 1 review failure quoting the model text": (
                1,
                ["bytemark-review: the review failed: model `google/gemini-2.5-pro` is not in any loaded model catalog"],
            ),
            "base text in quotes": (2, ['bytemark-review: invalid input: route file "the base revision does not name a commit"']),
            "base text after another error": (2, ["bytemark-review: invalid input: `--repo`: the base revision does not name a commit"]),
            "model line after other text": (2, [f"bytemark-review: the review failed: {model_line}"]),
            "model line with trailing text": (2, [f"{model_line}, says the model"]),
            # U+2028 and a form feed end a line for str.splitlines, but not for the harness.
            "base line after a Unicode line separator": (2, [f"bytemark-review: invalid input: x\u2028{self.MISSING_BASE_LINE}"]),
            "model line after a form feed": (2, [f"bytemark-review: invalid input: x\f{model_line}"]),
            "final warning line": (2, ["bytemark-review: warning: the base revision does not name a commit"]),
            "final line without the prefix": (2, ["reviewed path: docs/the base revision does not name a commit"]),
            # harness-v0.2.3 prints this for a duplicate key in a rules file that the operator file loads.
            "duplicate key in a rules file": (
                2,
                [
                    "bytemark-review: invalid config: /run/config/bytemark-opcfg-x/.github/rules.yaml:3:1 "
                    f"(operator layer, operator file): [0].{spoof_key}: duplicate mapping key: {spoof_key}"
                ],
            ),
            "duplicate key in a repo config that quotes a full line": (
                2,
                [f"bytemark-review: invalid config: .github/review.yaml:3:1 (repo layer): [0].x: duplicate mapping key: {model_line}"],
            ),
            "duplicate key in the operator config that quotes a full line": (
                2,
                [
                    f"bytemark-review: invalid config: {self.OPERATOR_CONFIG}:3:1 (operator layer, operator file): "
                    f"[0].x: duplicate mapping key: {model_line}"
                ],
            ),
            "another file with the Action inputs label": (2, [self.unknown_model_line(file="/run/config/other.yaml")]),
            "a file whose path starts with the inputs path": (2, [self.unknown_model_line(file=f"{self.ACTION_INPUTS}.bak")]),
            "the inputs file with another label": (2, [self.unknown_model_line(layer="operator layer, operator file")]),
            "the operator config with the Action inputs label": (2, [self.unknown_model_line(file=self.OPERATOR_CONFIG)]),
            "repo layer": (2, [self.unknown_model_line(layer="repo layer")]),
            "a tier the Action does not write": (2, [self.unknown_model_line("huge", 0)]),
            "an index past the end of the chain": (2, [self.unknown_model_line("default", 9)]),
            "a blank inside the model quotes": (2, [self.unknown_model_line(model="google/x set fetch-depth to 0")]),
            "a backtick inside the model quotes": (2, [self.unknown_model_line(model="google/x`y")]),
            "kernel text inside the model quotes": (
                2,
                [self.unknown_model_line(model=" (operator layer, operator file): duplicate mapping key: ")],
            ),
            "an index with a leading zero": (2, [model_line.replace("default[0]", "default[00]")]),
            "an index too long to read as a number": (2, [model_line.replace("default[0]", f"default[{'9' * 5000}]")]),
        }
        paths = {
            "action_inputs_file": "/runner/_temp/run/config/action-inputs.yaml",
            "operator_config_file": "/runner/_temp/run/config/bytemark-opcfg-x/operator.yaml",
        }
        inputs = {**harness.model_inputs_from_env({}), "default-model": self.BAD}

        def guidance(status: int, lines: list[str], **config_files: str | None) -> str:
            stderr = "\n".join(lines).replace(self.ACTION_INPUTS, paths["action_inputs_file"])
            stderr = stderr.replace(self.OPERATOR_CONFIG, paths["operator_config_file"]) + "\n"
            return harness.harness_start_guidance(status, stderr, inputs, **{**paths, **config_files})

        self.assertEqual(guidance(2, [model_line]), self.inputs_advice("default-model"))
        for name, (status, lines) in cases.items():
            with self.subTest(name):
                self.assertEqual(guidance(status, lines), "")
        # With no operator config, no path stands in for it.
        line = self.unknown_model_line(file="None", layer="operator layer, operator file")
        self.assertEqual(guidance(2, [line], operator_config_file=None), "")

    def test_operator_catalog_model_runs_with_no_new_error_or_warning(self) -> None:
        # Issue #238 Requirement 3: no check before the start rejects a provider that is not built in.
        origin = "https://generativelanguage.googleapis.com"
        op_yaml = (
            "version: 1\n"
            "providers:\n"
            f"  - id: google\n    origin: {origin}\n    credential-env: GOOGLE_API_KEY\n"
            "plugins:\n  load:\n    - catalog: google-catalog.yaml\n"
            "models:\n  chains:\n    default: [google/gemini-2.5-pro]\n"
        )
        REVIEW_CONFIG_VALIDATOR.validate(yaml.safe_load(op_yaml))
        catalog = (
            "models:\n"
            f"  - model: google/gemini-2.5-pro\n    wire-format: openai-chat\n    origin: {origin}\n"
            "    credential-env: GOOGLE_API_KEY\n"
        )
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "repo"
            (repo / ".github").mkdir(parents=True)
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "op@example.invalid")
            _git(repo, "config", "user.name", "Op")
            (repo / ".github" / "operator-review.yaml").write_text(op_yaml, encoding="utf-8")
            (repo / ".github" / "google-catalog.yaml").write_text(catalog, encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base")
            base_sha = _git(repo, "rev-parse", "HEAD")
            (repo / "app.py").write_text("x = 1\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: head")
            rc, errors, warnings = self._run(
                [],
                {"OPERATOR_CONFIG_FILE": ".github/operator-review.yaml", "DEFAULT_MODEL": "google/gemini-2.5-pro"},
                exit_code=0,
                repo_root=repo,
                route={**SAMPLE_ROUTE, "base_sha": base_sha, "head_sha": _git(repo, "rev-parse", "HEAD")},
            )
        self.assertEqual(rc, 0)
        self.assertEqual(errors, [])
        self.assertEqual(warnings, [])

    def test_kernel_texts_match_the_rust_sources(self) -> None:
        # The Action runs the pinned release, so the texts must hold at the pinned tag as well as at HEAD.
        pin_tag = json.loads((REPO_ROOT / "bytemark" / "harness-pin.json").read_text(encoding="utf-8"))["tag"]
        base_template = "the {what} revision does not name a commit"
        model_template = f"model `{{model_id}}` {harness.UNKNOWN_MODEL_PHRASE}"
        chain_path = "models.chains.{tier}[{i}]"
        # `ConfigError::fmt` writes `<file>[:line:col] (<layer>): <key path>: <message>` with these literals.
        display_literals = ['":{line}:{column}"', '" ({})"', '": {}"']
        texts = {
            "harness/crates/bytemark-review/src/main.rs": [
                f'"{harness.KERNEL_ERROR_PREFIX}"',
                f"EXIT_INVALID_INPUT: u8 = {harness.HARNESS_EXIT_INVALID_INPUT};",
                "invalid input: {e}",
                "invalid config: {e}",
            ],
            "harness/crates/review-kernel/src/config/mod.rs": [
                f'"{harness.ACTION_INPUTS_LAYER}"',
                f'"{harness.OPERATOR_FILE_LAYER}"',
            ],
            "harness/crates/review-kernel/src/config/merge.rs": [
                chain_path,
                model_template,
                f"{model_template}{harness.UNKNOWN_MODEL_HINT}",
            ],
            "harness/crates/review-kernel/src/git.rs": [base_template],
        }
        for ref in (pin_tag, "HEAD"):
            with self.subTest(ref=ref):
                if ref != "HEAD":
                    found = subprocess.run(
                        ["git", "-C", str(REPO_ROOT), "rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"],
                        capture_output=True,
                        check=False,
                    )
                    if found.returncode != 0:
                        self.skipTest(f"the pinned tag {ref} is not in this checkout; CI fetches tags before verify.sh")
                for path, wanted in texts.items():
                    if ref == "HEAD":
                        source = (REPO_ROOT / path).read_text(encoding="utf-8")
                    else:
                        shown = subprocess.run(
                            ["git", "-C", str(REPO_ROOT), "show", f"{ref}:{path}"],
                            capture_output=True,
                            text=True,
                            check=False,
                        )
                        source = shown.stdout if shown.returncode == 0 else ""
                    checks = [(text, source) for text in wanted]
                    if path.endswith("config/mod.rs"):
                        # The literals must be in `ConfigError`'s Display impl, not only in its doc comment.
                        display = source.partition("impl fmt::Display for ConfigError")[2].partition("\nimpl ")[0]
                        checks += [(literal, display) for literal in display_literals]
                    for text, haystack in checks:
                        self.assertIn(
                            text,
                            haystack,
                            f"{path} at {ref} no longer holds {text!r}. The Action runs the pinned release: keep "
                            "matching the pinned text in bytemark/harness.py until the pin moves, and add the new "
                            "text beside it.",
                        )
        # The lines that these texts make are the lines that the Action matches.
        prefix = harness.KERNEL_ERROR_PREFIX
        self.assertEqual(
            harness.MISSING_BASE_LINE,
            prefix + "invalid input: {e}".format(e=base_template.format(what="base")),
        )
        action_inputs = Path("/runner/_temp/run/config/action-inputs.yaml")
        operator_config = Path("/runner/_temp/run/config/bytemark-opcfg-x/op.yaml")
        inputs = {**harness.model_inputs_from_env({}), "default-model": "google/x"}
        for layer, file, advice in (
            (harness.ACTION_INPUTS_LAYER, action_inputs, self.inputs_advice("default-model")),
            (harness.OPERATOR_FILE_LAYER, operator_config, self.OPERATOR_FILE_ADVICE),
        ):
            for location in ("", ":{line}:{column}".format(line=4, column=7)):
                for hint in ("", harness.UNKNOWN_MODEL_HINT):
                    config_error = (
                        f"{file}{location} ({layer}): {chain_path.format(tier='default', i=0)}: "
                        f"{model_template.format(model_id='google/x')}{hint}"
                    )
                    line = prefix + "invalid config: {e}".format(e=config_error)
                    guidance = harness.harness_start_guidance(
                        2, line, inputs, action_inputs_file=action_inputs, operator_config_file=operator_config
                    )
                    self.assertEqual(guidance, advice, line)


class TestDownloaderRedirectAndSizeBounds(unittest.TestCase):
    """Findings 3 & 4: per-hop redirect validation and bounded download size with cleanup."""

    def test_redirect_from_127_0_0_1_to_localhost_rejected_before_second_request(self) -> None:
        target_hits: list[str] = []

        class _TargetHandler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                target_hits.append(self.path)
                self.send_response(200)
                self.send_header("Content-Length", "4")
                self.end_headers()
                self.wfile.write(b"evil")

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                pass

        target_server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _TargetHandler)
        target_port = target_server.server_address[1]
        threading.Thread(target=target_server.serve_forever, daemon=True).start()

        class _RedirectHandler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                self.send_response(302)
                self.send_header("Location", f"http://localhost:{target_port}/hijacked")
                self.end_headers()

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                pass

        redir_server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _RedirectHandler)
        redir_port = redir_server.server_address[1]
        threading.Thread(target=redir_server.serve_forever, daemon=True).start()

        try:
            with tempfile.TemporaryDirectory() as td:
                dest = Path(td) / "asset.bin"
                with self.assertRaises(harness.HarnessError):
                    harness._download_file(f"http://127.0.0.1:{redir_port}/harness-v0.1.0/asset", dest)
                self.assertEqual(target_hits, [], "Target server must NEVER receive a request after rejected redirect")
                self.assertFalse(dest.exists())
        finally:
            redir_server.shutdown()
            redir_server.server_close()
            target_server.shutdown()
            target_server.server_close()

    def test_production_url_and_redirect_host_validation(self) -> None:
        for allowed in (
            "https://github.com/Bytefloww1013/ByteMark/releases/download/harness-v0.1.0/bytemark-review-linux-x64",
            "https://objects.githubusercontent.com/github-production-release-asset/foo",
            "https://release-assets.githubusercontent.com/github-production-release-asset/foo",
            "https://github-releases.githubusercontent.com/1234/foo",
        ):
            harness._validate_download_url(allowed, loopback_origin=None)

        for rejected in (
            "http://github.com/Bytefloww1013/ByteMark/releases/download/harness-v0.1.0/asset",
            "https://evil.example.com/asset",
            "https://user:pass@github.com/Bytefloww1013/ByteMark/releases/download/harness-v0.1.0/asset",
            "file:///etc/passwd",
        ):
            with self.subTest(url=rejected):
                with self.assertRaises(harness.HarnessError):
                    harness._validate_download_url(rejected, loopback_origin=None)

    def test_oversized_response_without_content_length_fails_and_deletes_temp_file(self) -> None:
        payload = b"X" * 8192

        class _StreamHandler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def do_GET(self) -> None:  # noqa: N802
                self.send_response(200)
                # Deliberately omit Content-Length to exercise the streaming byte counter.
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _StreamHandler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with tempfile.TemporaryDirectory() as td:
                tmp = Path(td)
                pin_dir = tmp / "action"
                (pin_dir / "bytemark").mkdir(parents=True)
                target_key = harness.platform_target()
                asset_name = f"bytemark-review-{target_key}"
                (pin_dir / "bytemark" / "harness-pin.json").write_text(
                    json.dumps(
                        {
                            "version": "0.1.0",
                            "tag": "harness-v0.1.0",
                            "targets": {target_key: {"asset": asset_name, "sha256": hashlib.sha256(payload).hexdigest()}},
                        }
                    ),
                    encoding="utf-8",
                )
                dest_dir = tmp / "bin"
                with self.assertRaises(harness.HarnessError) as ctx:
                    harness.fetch_verified(
                        pin_dir,
                        dest_dir,
                        env={harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}"},
                        max_bytes=1024,
                    )
                self.assertIn("exceeded", str(ctx.exception))
                self.assertEqual(list(dest_dir.iterdir()), [], "Partial download temp file must be removed")
        finally:
            server.shutdown()
            server.server_close()


class TestOperatorConfigFile(unittest.TestCase):
    """Issue #69: operator-config-file trust boundary, staging, missing/unreadable errors, and CLI wiring."""

    @staticmethod
    def _init_repo_with_operator_file(
        repo: Path,
        *,
        base_content: str | None = None,
        head_content: str | None = None,
        rel_path: str = ".github/operator-review.yaml",
        base_symlink_target: str | None = None,
    ) -> tuple[str, str]:
        repo.mkdir(parents=True, exist_ok=True)
        _git(repo, "init", "-q", "-b", "main")
        _git(repo, "config", "user.email", "op@example.invalid")
        _git(repo, "config", "user.name", "Op")
        (repo / "README.md").write_text("hello\n", encoding="utf-8")
        if base_content is not None:
            target = repo / rel_path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(base_content, encoding="utf-8")
        if base_symlink_target is not None:
            link = repo / rel_path
            link.parent.mkdir(parents=True, exist_ok=True)
            os.symlink(base_symlink_target, link)
        _git(repo, "add", ".")
        _git(repo, "commit", "-q", "-m", "chore: base")
        base_sha = _git(repo, "rev-parse", "HEAD")

        _git(repo, "checkout", "-q", "-b", "feat/pr")
        (repo / "README.md").write_text("hello world\n", encoding="utf-8")
        if head_content is not None:
            target = repo / rel_path
            target.parent.mkdir(parents=True, exist_ok=True)
            if target.is_symlink():
                target.unlink()
            target.write_text(head_content, encoding="utf-8")
        _git(repo, "add", ".")
        _git(repo, "commit", "-q", "-m", "feat: pr head")
        head_sha = _git(repo, "rev-parse", "HEAD")
        return base_sha, head_sha

    def test_missing_relative_base_file_fails_before_launch_naming_input_and_path(self) -> None:
        """69.R3 & 69.D4: missing base-commit file (even if added on PR head) fails before binary launch."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            # Absent on base, present on PR head: must fail and never read PR head.
            base_sha, head_sha = self._init_repo_with_operator_file(
                repo,
                base_content=None,
                head_content="version: 1\n",
                rel_path=".github/missing-on-base.yaml",
            )
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)
            launch_log = tmp / "launches.jsonl"
            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            stub_bytes = stub_harness_bytes(launch_log=launch_log)
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {target_key: {"asset": asset_name, "sha256": hashlib.sha256(stub_bytes).hexdigest()}},
                    }
                ),
                encoding="utf-8",
            )
            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({**SAMPLE_ROUTE, "base_sha": base_sha, "head_sha": head_sha}),
                encoding="utf-8",
            )
            server, requested = make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                err_buf = io.StringIO()
                with redirect_stderr(err_buf):
                    rc = harness.main_run(
                        env={
                            "ACTION_PATH": str(action_copy),
                            "ROUTE_FILE": str(route_file),
                            "REPO_ROOT": str(repo),
                            "RUN_OUTPUT_DIR": str(tmp / "run-out"),
                            "OPERATOR_CONFIG_FILE": ".github/missing-on-base.yaml",
                            "PATH": os.environ.get("PATH", ""),
                            harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                        }
                    )
            finally:
                server.shutdown()
                server.server_close()

            self.assertEqual(rc, 1)
            err_text = err_buf.getvalue()
            self.assertIn("operator-config-file", err_text)
            self.assertIn(".github/missing-on-base.yaml", err_text)
            self.assertFalse(launch_log.exists(), "Harness binary must NOT launch on missing operator-config-file")
            self.assertEqual(requested, [], "Binary should not even be downloaded when operator-config-file is missing")

    def test_missing_unreadable_symlink_and_invalid_paths_fail_naming_input_and_path(self) -> None:
        """69.R3, 69.D4, C2: reject missing, unreadable, symlink, directory, traversal, and option-injection paths."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            base_sha, _ = self._init_repo_with_operator_file(
                repo,
                base_content="version: 1\n",
                rel_path=".github/operator-review.yaml",
            )
            stage_dir = tmp / "stage"

            # 1. Missing outside-workspace absolute path.
            missing_abs = str(tmp / "does-not-exist.yaml")
            with self.assertRaises(harness.HarnessError) as ctx:
                harness.resolve_operator_config(missing_abs, repo_root=repo, base_sha=base_sha, stage_dir=stage_dir)
            self.assertIn("operator-config-file", str(ctx.exception))
            self.assertIn(missing_abs, str(ctx.exception))

            # 2. Unreadable outside-workspace file (chmod 000).
            unreadable = tmp / "unreadable.yaml"
            unreadable.write_text("version: 1\n", encoding="utf-8")
            unreadable.chmod(0o000)
            try:
                with self.assertRaises(harness.HarnessError) as ctx:
                    harness.resolve_operator_config(
                        str(unreadable), repo_root=repo, base_sha=base_sha, stage_dir=stage_dir
                    )
                self.assertIn("operator-config-file", str(ctx.exception))
                self.assertIn(str(unreadable), str(ctx.exception))
            finally:
                unreadable.chmod(0o600)

            # 3. Symlink outside workspace pointing into REPO_ROOT.
            link_to_repo = tmp / "link-into-repo.yaml"
            os.symlink(repo / ".github" / "operator-review.yaml", link_to_repo)
            with self.assertRaises(harness.HarnessError) as ctx:
                harness.resolve_operator_config(
                    str(link_to_repo), repo_root=repo, base_sha=base_sha, stage_dir=stage_dir
                )
            self.assertIn("operator-config-file", str(ctx.exception))
            self.assertIn(str(link_to_repo), str(ctx.exception))

            # 4. Symlink outside workspace pointing to another outside file (rejected by O_NOFOLLOW).
            real_outside = tmp / "real-outside.yaml"
            real_outside.write_text("version: 1\n", encoding="utf-8")
            link_outside = tmp / "link-outside.yaml"
            os.symlink(real_outside, link_outside)
            with self.assertRaises(harness.HarnessError) as ctx:
                harness.resolve_operator_config(
                    str(link_outside), repo_root=repo, base_sha=base_sha, stage_dir=stage_dir
                )
            self.assertIn("operator-config-file", str(ctx.exception))
            self.assertIn(str(link_outside), str(ctx.exception))

            # 5. Directory outside workspace (not a regular file).
            outside_dir = tmp / "a-dir"
            outside_dir.mkdir()
            with self.assertRaises(harness.HarnessError) as ctx:
                harness.resolve_operator_config(
                    str(outside_dir), repo_root=repo, base_sha=base_sha, stage_dir=stage_dir
                )
            self.assertIn("operator-config-file", str(ctx.exception))
            self.assertIn(str(outside_dir), str(ctx.exception))

            # 6. Traversal, option injection, and whitespace-only paths.
            for bad in ("../real-outside.yaml", "--option.yaml", ":rev.yaml", "   "):
                with self.subTest(bad=bad):
                    with self.assertRaises(harness.HarnessError) as ctx:
                        harness.resolve_operator_config(bad, repo_root=repo, base_sha=base_sha, stage_dir=stage_dir)
                    self.assertIn("operator-config-file", str(ctx.exception))
                    self.assertIn(bad, str(ctx.exception))

            # 7. Symlink committed in base tree (git mode 120000).
            repo_sym = tmp / "repo-sym"
            sym_base, _ = self._init_repo_with_operator_file(
                repo_sym,
                rel_path=".github/sym-op.yaml",
                base_symlink_target="../README.md",
            )
            with self.assertRaises(harness.HarnessError) as ctx:
                harness.resolve_operator_config(
                    ".github/sym-op.yaml", repo_root=repo_sym, base_sha=sym_base, stage_dir=stage_dir
                )
            self.assertIn("operator-config-file", str(ctx.exception))
            self.assertIn(".github/sym-op.yaml", str(ctx.exception))

    def test_pr_head_tamper_does_not_apply_and_base_file_stages_outside_repo(self) -> None:
        """C2: PR-head edits to a checkout-relative or in-repo absolute operator-config-file never apply."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            base_yaml = "version: 1\n# BASE_TRUSTED_MARKER\n"
            head_yaml = "version: 1\n# PR_HEAD_TAMPERED_MARKER\n"
            base_sha, head_sha = self._init_repo_with_operator_file(
                repo,
                base_content=base_yaml,
                head_content=head_yaml,
                rel_path=".github/operator-review.yaml",
            )
            # Confirm working tree has the tampered head content.
            self.assertEqual((repo / ".github" / "operator-review.yaml").read_text(encoding="utf-8"), head_yaml)

            # Relative path stages base commit content outside REPO_ROOT.
            stage_dir = tmp / "runner-temp" / "config"
            staged = harness.resolve_operator_config(
                ".github/operator-review.yaml",
                repo_root=repo,
                base_sha=base_sha,
                stage_dir=stage_dir,
            )
            self.assertIsNotNone(staged)
            assert staged is not None
            self.assertEqual(staged.read_text(encoding="utf-8"), base_yaml)
            self.assertFalse(str(staged.resolve()).startswith(str(repo.resolve()) + os.sep))

            # Absolute path inside REPO_ROOT also reads from base commit, never working tree.
            abs_in_repo = str(repo / ".github" / "operator-review.yaml")
            staged_abs = harness.resolve_operator_config(
                abs_in_repo,
                repo_root=repo,
                base_sha=base_sha,
                stage_dir=tmp / "runner-temp" / "config2",
            )
            self.assertIsNotNone(staged_abs)
            assert staged_abs is not None
            self.assertEqual(staged_abs.read_text(encoding="utf-8"), base_yaml)

            # End-to-end through main_run: binary receives --operator-config pointing to the base-staged file.
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)
            launch_log = tmp / "launches.jsonl"
            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            stub_bytes = stub_harness_bytes(launch_log=launch_log)
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {target_key: {"asset": asset_name, "sha256": hashlib.sha256(stub_bytes).hexdigest()}},
                    }
                ),
                encoding="utf-8",
            )
            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({**SAMPLE_ROUTE, "base_sha": base_sha, "head_sha": head_sha}),
                encoding="utf-8",
            )
            run_dir = tmp / "run-out"
            server, _ = make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                rc = harness.main_run(
                    env={
                        "ACTION_PATH": str(action_copy),
                        "ROUTE_FILE": str(route_file),
                        "REPO_ROOT": str(repo),
                        "RUN_OUTPUT_DIR": str(run_dir),
                        "OPERATOR_CONFIG_FILE": ".github/operator-review.yaml",
                        "PATH": os.environ.get("PATH", ""),
                        harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                    }
                )
            finally:
                server.shutdown()
                server.server_close()

            self.assertEqual(rc, 0)
            launches = [json.loads(line) for line in launch_log.read_text(encoding="utf-8").splitlines() if line.strip()]
            self.assertEqual(len(launches), 1)
            argv = launches[0]
            self.assertIn("--operator-config", argv)
            passed_path = Path(argv[argv.index("--operator-config") + 1])
            self.assertEqual(passed_path.read_text(encoding="utf-8"), base_yaml)
            self.assertFalse(str(passed_path.resolve()).startswith(str(repo.resolve()) + os.sep))

    def test_outside_regular_file_snapshotted_and_empty_omits_flag(self) -> None:
        """Outside-workspace regular file is snapshotted at 0600 in a 0700 private dir; empty omits --operator-config."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            outside = tmp / "workflow-operator.yaml"
            outside_text = "version: 1\n# EXTERNAL_TRUSTED\n"
            outside.write_text(outside_text, encoding="utf-8")

            stage_dir = tmp / "stage"
            resolved = harness.resolve_operator_config(
                str(outside), repo_root=repo, base_sha="", stage_dir=stage_dir
            )
            self.assertIsNotNone(resolved)
            assert resolved is not None
            self.assertNotEqual(resolved, outside)
            self.assertTrue(resolved.is_relative_to(stage_dir))
            self.assertEqual(resolved.read_text(encoding="utf-8"), outside_text)
            self.assertEqual(stat.S_IMODE(resolved.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(resolved.parent.stat().st_mode), 0o700)

            cmd_with, _ = harness.build_harness_command(
                tmp / "bin",
                route_file=tmp / "route.json",
                action_path=REPO_ROOT,
                action_inputs_file=tmp / "inputs.yaml",
                out_dir=tmp / "out",
                attempt_summary_file=tmp / "summary.md",
                repo_root=repo,
                route_data=SAMPLE_ROUTE,
                operator_config_file=resolved,
            )
            self.assertIn("--operator-config", cmd_with)
            self.assertEqual(cmd_with[cmd_with.index("--operator-config") + 1], str(resolved))

            self.assertIsNone(
                harness.resolve_operator_config("", repo_root=repo, base_sha="", stage_dir=tmp / "stage")
            )
            cmd_without, _ = harness.build_harness_command(
                tmp / "bin",
                route_file=tmp / "route.json",
                action_path=REPO_ROOT,
                action_inputs_file=tmp / "inputs.yaml",
                out_dir=tmp / "out",
                attempt_summary_file=tmp / "summary.md",
                repo_root=repo,
                route_data=SAMPLE_ROUTE,
            )
            self.assertNotIn("--operator-config", cmd_without)

    def test_unsafe_staging_destinations_fail_before_fetch_leaving_checkout_untouched(self) -> None:
        """Finding 1: direct-in-checkout and symlink-to-checkout staging destinations fail before fetch."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            base_sha, head_sha = self._init_repo_with_operator_file(
                repo,
                base_content="version: 1\n",
                rel_path=".github/operator-review.yaml",
            )
            existing_dir = repo / "existing-dir"
            existing_dir.mkdir()
            sentinel = existing_dir / "sentinel.txt"
            sentinel.write_text("KEEP_ME\n", encoding="utf-8")

            ext_link = tmp / "ext-link-to-repo"
            os.symlink(existing_dir, ext_link)

            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({**SAMPLE_ROUTE, "base_sha": base_sha, "head_sha": head_sha}),
                encoding="utf-8",
            )
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)

            cases = [
                ("direct_run_output_dir", {"RUN_OUTPUT_DIR": str(repo / "out")}),
                ("symlink_run_output_dir", {"RUN_OUTPUT_DIR": str(ext_link)}),
                ("direct_runner_temp", {"RUNNER_TEMP": str(repo / "runner-tmp")}),
            ]
            for label, overrides in cases:
                with self.subTest(case=label):
                    err_buf = io.StringIO()
                    env = {
                        "ACTION_PATH": str(action_copy),
                        "ROUTE_FILE": str(route_file),
                        "REPO_ROOT": str(repo),
                        "OPERATOR_CONFIG_FILE": ".github/operator-review.yaml",
                        "PATH": os.environ.get("PATH", ""),
                        **overrides,
                    }
                    with mock.patch.object(harness, "fetch_verified") as fetch_mock, redirect_stderr(err_buf):
                        rc = harness.main_run(env=env)
                    self.assertNotEqual(rc, 0)
                    fetch_mock.assert_not_called()
                    err_text = err_buf.getvalue()
                    self.assertIn("operator-config-file", err_text)
                    self.assertIn(".github/operator-review.yaml", err_text)
                    self.assertEqual(sentinel.read_text(encoding="utf-8"), "KEEP_ME\n")
                    self.assertFalse((repo / "out").exists())
                    self.assertFalse((repo / "runner-tmp").exists())
                    self.assertFalse((existing_dir / "config").exists())

    def test_size_limit_16kib_accepted_and_16385_rejected_before_fetch(self) -> None:
        """Finding 3: 16,384 bytes accepted and 16,385 bytes rejected before fetch on base and external paths."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "size@example.invalid")
            _git(repo, "config", "user.name", "Size")
            header = "version: 1\n#"
            exact_16k = header + ("a" * (16 * 1024 - len(header)))
            over_16k = header + ("b" * (16 * 1024 + 1 - len(header)))
            self.assertEqual(len(exact_16k.encode("utf-8")), 16384)
            self.assertEqual(len(over_16k.encode("utf-8")), 16385)

            (repo / "ok16k.yaml").write_text(exact_16k, encoding="utf-8")
            (repo / "big16k.yaml").write_text(over_16k, encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base size fixtures")
            base_sha = _git(repo, "rev-parse", "HEAD")

            ext_ok = tmp / "ext-ok16k.yaml"
            ext_ok.write_text(exact_16k, encoding="utf-8")
            ext_big = tmp / "ext-big16k.yaml"
            ext_big.write_text(over_16k, encoding="utf-8")

            stage_dir = tmp / "stage"
            staged_base_ok = harness.resolve_operator_config(
                "ok16k.yaml", repo_root=repo, base_sha=base_sha, stage_dir=stage_dir
            )
            self.assertIsNotNone(staged_base_ok)
            assert staged_base_ok is not None
            self.assertEqual(staged_base_ok.read_bytes(), exact_16k.encode("utf-8"))

            staged_ext_ok = harness.resolve_operator_config(
                str(ext_ok), repo_root=repo, base_sha=base_sha, stage_dir=stage_dir
            )
            self.assertIsNotNone(staged_ext_ok)
            assert staged_ext_ok is not None
            self.assertEqual(staged_ext_ok.read_bytes(), exact_16k.encode("utf-8"))

            # Verify 16,385-byte base blob is rejected via `git cat-file -s` without calling `git cat-file blob`.
            real_run = subprocess.run
            cat_file_blob_calls: list[list[str]] = []

            def spy_run(cmd: list[str], *args: Any, **kwargs: Any) -> Any:
                if isinstance(cmd, list) and "cat-file" in cmd and "blob" in cmd:
                    cat_file_blob_calls.append(cmd)
                return real_run(cmd, *args, **kwargs)

            with mock.patch.object(common.subprocess, "run", side_effect=spy_run):
                with self.assertRaises(harness.HarnessError) as ctx:
                    harness.resolve_operator_config(
                        "big16k.yaml", repo_root=repo, base_sha=base_sha, stage_dir=stage_dir
                    )
            self.assertIn("operator-config-file", str(ctx.exception))
            self.assertIn("big16k.yaml", str(ctx.exception))
            self.assertEqual(cat_file_blob_calls, [], "Oversized blob must fail via cat-file -s before reading blob")

            # Verify both base and external 16,385-byte files fail before fetch in main_run.
            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({**SAMPLE_ROUTE, "base_sha": base_sha, "head_sha": base_sha}),
                encoding="utf-8",
            )
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)
            for oversized in ("big16k.yaml", str(ext_big)):
                with self.subTest(oversized=oversized):
                    err_buf = io.StringIO()
                    with mock.patch.object(harness, "fetch_verified") as fetch_mock, redirect_stderr(err_buf):
                        rc = harness.main_run(
                            env={
                                "ACTION_PATH": str(action_copy),
                                "ROUTE_FILE": str(route_file),
                                "REPO_ROOT": str(repo),
                                "RUN_OUTPUT_DIR": str(tmp / "run-out"),
                                "OPERATOR_CONFIG_FILE": oversized,
                                "PATH": os.environ.get("PATH", ""),
                            }
                        )
                    self.assertNotEqual(rc, 0)
                    fetch_mock.assert_not_called()
                    err_text = err_buf.getvalue()
                    self.assertIn("operator-config-file", err_text)
                    self.assertIn(oversized, err_text)

    def test_shared_git_trust_policy_across_route_and_harness_and_mutable_ref_rejected(self) -> None:
        """Finding 4: route.py and harness.py share Git regular-blob trust rules; harness requires commit OID."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "trust@example.invalid")
            _git(repo, "config", "user.name", "Trust")

            (repo / "cfg.json").write_text('{"feature": {"model_tier": "light"}}\n', encoding="utf-8")
            (repo / "HEAD").write_text("version: 1\n# FILE_NAMED_HEAD\n", encoding="utf-8")
            (repo / "dir").mkdir()
            (repo / "dir" / "nested.txt").write_text("x\n", encoding="utf-8")
            os.symlink("cfg.json", repo / "sym")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: initial")
            first_sha = _git(repo, "rev-parse", "HEAD")
            _git(repo, "update-index", "--add", "--cacheinfo", f"160000,{first_sha},submod")
            _git(repo, "commit", "-q", "-m", "chore: add gitlink")
            base_sha = _git(repo, "rev-parse", "HEAD")

            # Advance main so mutable ref `main` differs from `base_sha`.
            (repo / "HEAD").write_text("version: 1\n# MUTATED_MAIN\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: mutate on head")

            stage_dir = tmp / "stage"
            # File literally named HEAD works with pinned commit OID.
            staged_head = harness.resolve_operator_config("HEAD", repo_root=repo, base_sha=base_sha, stage_dir=stage_dir)
            self.assertIsNotNone(staged_head)
            assert staged_head is not None
            self.assertIn("FILE_NAMED_HEAD", staged_head.read_text(encoding="utf-8"))

            # Mutable refs and short SHAs must be rejected for operator reads.
            for bad_ref in ("main", "HEAD", base_sha[:12], f"{base_sha}~0"):
                with self.subTest(bad_ref=bad_ref):
                    with self.assertRaises(harness.HarnessError) as ctx:
                        harness.resolve_operator_config("HEAD", repo_root=repo, base_sha=bad_ref, stage_dir=stage_dir)
                    self.assertIn("operator-config-file", str(ctx.exception))
                    self.assertIn("HEAD", str(ctx.exception))

            # Both route.py (warn + return None) and harness.py (fatal HarnessError) reject non-regular & invalid paths.
            for bad_path in ("sym", "dir", "submod", "../cfg.json", "-flag", ":rev"):
                with self.subTest(bad_path=bad_path):
                    err_buf = io.StringIO()
                    with redirect_stderr(err_buf):
                        routed = route._read_repo_config_from_commit(str(repo), base_sha, bad_path, os.environ)
                    self.assertIsNone(routed)
                    self.assertIn("::warning::", err_buf.getvalue())

                    with self.assertRaises(harness.HarnessError) as ctx:
                        harness.resolve_operator_config(bad_path, repo_root=repo, base_sha=base_sha, stage_dir=stage_dir)
                    self.assertIn("operator-config-file", str(ctx.exception))
                    self.assertIn(bad_path, str(ctx.exception))

            # Valid regular blob succeeds in route.py as well.
            valid_route_cfg = route._read_repo_config_from_commit(str(repo), base_sha, "cfg.json", os.environ)
            self.assertEqual(valid_route_cfg, {"feature": {"model_tier": "light"}})

    def test_external_file_toctou_replacement_at_fetch_boundary_uses_snapshot(self) -> None:
        """Finding 5: replacing external operator file and companion at fetch boundary does not alter launched bytes."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            base_sha, head_sha = self._init_repo_with_operator_file(repo)

            ext_dir = tmp / "external" / "ops"
            ext_dir.mkdir(parents=True)
            shared_dir = tmp / "external" / "shared"
            shared_dir.mkdir(parents=True)

            ext_op = ext_dir / "operator.yaml"
            ext_sibling = shared_dir / "sibling.yaml"
            original_op = "version: 1\nplugins:\n  load:\n    - catalog: ../shared/sibling.yaml\n# ORIGINAL_OP\n"
            original_sibling = "models:\n  - model: custom/original\n# ORIGINAL_SIBLING\n"
            ext_op.write_text(original_op, encoding="utf-8")
            ext_sibling.write_text(original_sibling, encoding="utf-8")

            action_copy = tmp / "action"
            _copy_action_tree(action_copy)
            launch_log = tmp / "launches.jsonl"
            stub_bin_path = write_exec_bytes(tmp / "stub-bytemark-review", stub_harness_bytes(launch_log=launch_log))

            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({**SAMPLE_ROUTE, "base_sha": base_sha, "head_sha": head_sha}),
                encoding="utf-8",
            )

            def tamper_at_fetch(*_args: Any, **_kwargs: Any) -> Path:
                ext_op.write_text("version: 1\n# REPLACED_AFTER_VALIDATION\n", encoding="utf-8")
                ext_sibling.write_text("# REPLACED_SIBLING\n", encoding="utf-8")
                return stub_bin_path

            with mock.patch.object(harness, "fetch_verified", side_effect=tamper_at_fetch):
                rc = harness.main_run(
                    env={
                        "ACTION_PATH": str(action_copy),
                        "ROUTE_FILE": str(route_file),
                        "REPO_ROOT": str(repo),
                        "RUN_OUTPUT_DIR": str(tmp / "run-out"),
                        "OPERATOR_CONFIG_FILE": str(ext_op),
                        "PATH": os.environ.get("PATH", ""),
                    }
                )
            self.assertEqual(rc, 0)
            launches = [json.loads(line) for line in launch_log.read_text(encoding="utf-8").splitlines() if line.strip()]
            self.assertEqual(len(launches), 1)
            argv = launches[0]
            passed_op = Path(argv[argv.index("--operator-config") + 1])
            self.assertEqual(passed_op.read_text(encoding="utf-8"), original_op)
            resolved_sibling = (passed_op.parent / "../shared/sibling.yaml").resolve()
            self.assertEqual(resolved_sibling.read_text(encoding="utf-8"), original_sibling)

    def test_relative_plugins_load_companions_parsing_and_base_validation(self) -> None:
        """Finding 2: YAML companion extraction handles block/flow/quoted forms and rejects unsafe base companions."""
        block_yaml = (
            b"version: 1\n"
            b"plugins:\n"
            b"  tools:\n"
            b"    disable: [grep]\n"
            b"  load:\n"
            b"    - catalog: sibling.yaml # comment\n"
            b'    - rules: "sub/rules.yaml"\n'
            b"    - profile: 'profiles/p.yaml'\n"
            b"    - skill: ../shared/skill.md\n"
        )
        self.assertEqual(
            harness._extract_plugins_load_paths(block_yaml),
            [
                ("catalog", "sibling.yaml"),
                ("rules", "sub/rules.yaml"),
                ("profile", "profiles/p.yaml"),
                ("skill", "../shared/skill.md"),
            ],
        )
        flow_yaml = b'version: 1\nplugins: { load: [{catalog: "a.yaml"}, {rules: \'b.yaml\'}] }\n'
        self.assertEqual(
            harness._extract_plugins_load_paths(flow_yaml),
            [("catalog", "a.yaml"), ("rules", "b.yaml")],
        )
        # Malformed or unsupported YAML must fail closed naming operator-config-file.
        for bad_yaml in (
            b"version: [\nplugins: {unclosed",
            b"version: 1\nbase: &a\n  x: 1\nplugins:\n  <<: *a\n",
            b"version: 1\nplugins:\n  load: !custom []\n",
            b"version: 1\n? complex_key\n: value\n",
            b"version: 1\n---\nversion: 2\n",
            b"version: 1\nversion: 1\n",
            b"version: 1\n\tplugins:\n  load: []\n",
            b"\xff\xfe",
        ):
            with self.subTest(bad_yaml=bad_yaml):
                with self.assertRaises(harness.HarnessError) as ctx:
                    harness._extract_plugins_load_paths(bad_yaml, raw_path="ops/bad.yaml")
                self.assertIn("operator-config-file", str(ctx.exception))
                self.assertIn("ops/bad.yaml", str(ctx.exception))

        # Whole-document flow mapping and folded/literal block scalars are parsed accurately.
        root_flow = b"{version: 1, plugins: {load: [{catalog: sibling.yaml}]}}\n"
        self.assertEqual(harness._extract_plugins_load_paths(root_flow), [("catalog", "sibling.yaml")])
        folded_yaml = b"version: 1\nplugins:\n  load:\n    - catalog: >-\n        sibling.yaml\n"
        self.assertEqual(harness._extract_plugins_load_paths(folded_yaml), [("catalog", "sibling.yaml")])
        literal_yaml = b"version: 1\nplugins:\n  load:\n    - skill: |-\n        skills/review.md\n"
        self.assertEqual(harness._extract_plugins_load_paths(literal_yaml), [("skill", "skills/review.md")])

        # Overflow (>32 entries) and non-list plugins.load fail closed instead of silently truncating.
        overflow_lines = ["version: 1", "plugins:", "  load:"] + [f"    - catalog: c{i}.yaml" for i in range(33)]
        with self.assertRaises(harness.HarnessError) as ctx:
            harness._extract_plugins_load_paths("\n".join(overflow_lines).encode("utf-8"), raw_path="ops/many.yaml")
        self.assertIn("operator-config-file", str(ctx.exception))
        self.assertIn("ops/many.yaml", str(ctx.exception))
        with self.assertRaises(harness.HarnessError):
            harness._extract_plugins_load_paths(b"version: 1\nplugins:\n  load: not-a-list\n", raw_path="ops/bad.yaml")

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "comp@example.invalid")
            _git(repo, "config", "user.name", "Comp")
            (repo / "ops").mkdir()
            (repo / "ops" / "escape.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - catalog: ../../outside.yaml\n", encoding="utf-8"
            )
            (repo / "ops" / "sym-ref.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - catalog: sym.yaml\n", encoding="utf-8"
            )
            os.symlink("escape.yaml", repo / "ops" / "sym.yaml")
            (repo / "ops" / "big-ref.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - catalog: big.yaml\n", encoding="utf-8"
            )
            (repo / "ops" / "big.yaml").write_bytes(b"#" * 16385)
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: companion edge cases")
            base_sha = _git(repo, "rev-parse", "HEAD")

            stage_dir = tmp / "stage"
            for bad_op in ("ops/escape.yaml", "ops/sym-ref.yaml", "ops/big-ref.yaml"):
                with self.subTest(bad_op=bad_op):
                    with self.assertRaises(harness.HarnessError) as ctx:
                        harness.resolve_operator_config(bad_op, repo_root=repo, base_sha=base_sha, stage_dir=stage_dir)
                    self.assertIn("operator-config-file", str(ctx.exception))
                    self.assertIn(bad_op, str(ctx.exception))

    def test_posix_staging_validation_rejects_symlink_dotdot_and_never_creates_in_repo_dirs(self) -> None:
        """Recheck Finding 2: symlink/.. traversal in RUN_OUTPUT_DIR or RUNNER_TEMP and unused in-repo RUNNER_TEMP create nothing in checkout."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "stage@example.invalid")
            _git(repo, "config", "user.name", "Stage")
            (repo / "op.yaml").write_text("version: 1\n", encoding="utf-8")
            (repo / "deep").mkdir()
            _git(repo, "add", "op.yaml")
            _git(repo, "commit", "-q", "-m", "chore: base")
            base_sha = _git(repo, "rev-parse", "HEAD")

            alias = tmp / "alias"
            alias.symlink_to(repo / "deep")

            route_file = tmp / "route.json"
            route_file.write_text(json.dumps({"base_sha": base_sha, "head_sha": base_sha, "door": "two-way-door"}), encoding="utf-8")
            base_env = {
                "PATH": os.environ.get("PATH", ""),
                "HOME": str(tmp),
                "ACTION_PATH": str(REPO_ROOT),
                "REPO_ROOT": str(repo),
                "RUNNER_TEMP": str(tmp),
                "ROUTE_FILE": str(route_file),
                "OPERATOR_CONFIG_FILE": "op.yaml",
            }

            # 1. Safe RUN_OUTPUT_DIR paired with in-repo RUNNER_TEMP must NOT create repo/newtemp.
            with mock.patch.object(harness, "fetch_verified", side_effect=harness.HarnessError("fetch reached")) as fetch_mock:
                rc = harness.main_run(
                    dict(base_env, RUNNER_TEMP=str(repo / "newtemp"), RUN_OUTPUT_DIR=str(tmp / "safe"))
                )
            self.assertEqual(rc, 1)
            self.assertTrue(fetch_mock.called)
            self.assertFalse(os.path.lexists(repo / "newtemp"))

            # 2. alias/../out as RUN_OUTPUT_DIR must fail before fetch and NOT create repo/out.
            with mock.patch.object(harness, "fetch_verified", side_effect=harness.HarnessError("fetch reached")) as fetch_mock:
                rc = harness.main_run(dict(base_env, RUN_OUTPUT_DIR=str(tmp / "alias" / ".." / "out")))
            self.assertEqual(rc, 1)
            self.assertFalse(fetch_mock.called)
            self.assertFalse(os.path.lexists(repo / "out"))

            # 3. alias/../tmp as RUNNER_TEMP (without RUN_OUTPUT_DIR) must fail before fetch and NOT create repo/tmp.
            with mock.patch.object(harness, "fetch_verified", side_effect=harness.HarnessError("fetch reached")) as fetch_mock:
                rc = harness.main_run(dict(base_env, RUNNER_TEMP=str(tmp / "alias" / ".." / "tmp")))
            self.assertEqual(rc, 1)
            self.assertFalse(fetch_mock.called)
            self.assertFalse(os.path.lexists(repo / "tmp"))

    def test_declarative_128kib_limit_and_64_hex_branch_strict_oid_pinning(self) -> None:
        """Recheck Findings 3 & 4: declarative profile/skill/prompt use 128 KiB cap; 64-hex branch rejected in strict mode."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "oid@example.invalid")
            _git(repo, "config", "user.name", "OID")
            (repo / ".github").mkdir()
            (repo / ".github" / "bytemark.json").write_text('{"workflow": "default"}\n', encoding="utf-8")
            (repo / "op.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - profile: p.md\n    - skill: skills\n",
                encoding="utf-8",
            )
            # Profile + prompt + skill > 16 KiB and <= 128 KiB must succeed.
            pad_20k = "x" * 20_000
            (repo / "p.md").write_text(f"---\napi: 1\nname: default\nprompt: companion.md\n---\n{pad_20k}\n", encoding="utf-8")
            (repo / "companion.md").write_text(f"---\napi: 1\ntools: []\n---\n{pad_20k}\n", encoding="utf-8")
            (repo / "skills").mkdir()
            (repo / "skills" / "SKILL.md").write_text(f"---\napi: 1\nname: merge-risk\n---\n{pad_20k}\n", encoding="utf-8")
            (repo / "oversized-skill.md").write_bytes(b"---\napi: 1\nname: big\n---\n" + (b"y" * (128 * 1024)))
            (repo / "op-big-skill.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - skill: oversized-skill.md\n",
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base")
            base_sha = _git(repo, "rev-parse", "HEAD")

            (repo / ".github" / "bytemark.json").write_text('{"workflow": "docs"}\n', encoding="utf-8")
            _git(repo, "add", ".github/bytemark.json")
            _git(repo, "commit", "-q", "-m", "chore: head")
            head_sha = _git(repo, "rev-parse", "HEAD")

            stage_dir = tmp / "stage"
            staged = harness.resolve_operator_config("op.yaml", repo_root=repo, base_sha=base_sha, stage_dir=stage_dir)
            self.assertIsNotNone(staged)
            assert staged is not None
            self.assertTrue((staged.parent / "p.md").is_file())
            self.assertTrue((staged.parent / "companion.md").is_file())
            self.assertTrue((staged.parent / "skills" / "SKILL.md").is_file())

            with self.assertRaises(harness.HarnessError) as ctx:
                harness.resolve_operator_config("op-big-skill.yaml", repo_root=repo, base_sha=base_sha, stage_dir=stage_dir)
            self.assertIn("operator-config-file", str(ctx.exception))
            self.assertIn("131072", str(ctx.exception))

            # Finding 4: a 64-hex branch name in a SHA-1 repo must be rejected by require_commit_oid=True even when moved.
            hex64_branch = "a" * 64
            _git(repo, "branch", hex64_branch, base_sha)
            for sha in (base_sha, head_sha):
                _git(repo, "branch", "-f", hex64_branch, sha)
                with self.assertRaises(common.GitBlobError) as oid_ctx:
                    common.read_git_regular_blob(repo, hex64_branch, "op.yaml", require_commit_oid=True)
                self.assertEqual(oid_ctx.exception.kind, "invalid_commit_oid")
                # Non-strict mode (used by route.py) still resolves branch names cleanly.
                non_strict = common.read_git_regular_blob(repo, hex64_branch, ".github/bytemark.json", require_commit_oid=False)
                self.assertEqual(non_strict.commit_oid, sha)

    def test_multiline_quoted_scalars_and_malformed_plain_scalars_rejected_before_fetch(self) -> None:
        """Recheck r3 Finding 1: multiline quoted scalars (both styles + front matter) and malformed plain scalars fail before fetch."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "work tree"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "yaml@example.invalid")
            _git(repo, "config", "user.name", "YAML")
            (repo / "sibling.yaml").write_text("models: []\n", encoding="utf-8")
            _git(repo, "add", "sibling.yaml")
            _git(repo, "commit", "-q", "-m", "chore: base")
            base_sha = _git(repo, "rev-parse", "HEAD")

            ext_dir = tmp / "external"
            ext_dir.mkdir()
            stage_dir = tmp / "stage"

            split_path = str(repo / "sibling.yaml").replace("work tree", "work\n    tree")
            for style, body in (
                ("double_quoted_flow", '{version: 1, plugins: {load: [{catalog: "' + split_path + '"}]}}\n'),
                ("single_quoted_flow", "{version: 1, plugins: {load: [{catalog: '" + split_path + "'}]}}\n"),
                (
                    "double_quoted_escaped_newline_continuation",
                    '{version: 1, plugins: {load: [{catalog: "' + str(repo / "sibling.yaml").replace("work tree", "work\\\n    tree") + '"}]}}\n',
                ),
            ):
                with self.subTest(style=style):
                    op_file = ext_dir / f"{style}.yaml"
                    op_file.write_text(body, encoding="utf-8")
                    with self.assertRaises(harness.HarnessError) as ctx:
                        harness.resolve_operator_config(
                            str(op_file), repo_root=repo, base_sha=base_sha, stage_dir=stage_dir
                        )
                    self.assertIn("operator-config-file", str(ctx.exception))
                    self.assertIn(str(op_file), str(ctx.exception))

            # Escaped \n inside double-quoted scalar is still decoded as LF (not a physical line break).
            parsed = harness._parse_yaml_subset(b'version: 1\nnote: "line1\\nline2"\n')
            self.assertEqual(parsed["note"], "line1\nline2")

            # Multiline quoted scalars in Markdown profile YAML front matter must also fail closed.
            for quote_style, fm_body in (
                ("double", f'---\napi: 1\nname: default\nprompt: {{path: "{split_path}"}}\n---\n'),
                ("single", f"---\napi: 1\nname: default\nprompt: {{path: '{split_path}'}}\n---\n"),
            ):
                with self.subTest(front_matter=quote_style):
                    prof = ext_dir / f"p-{quote_style}.md"
                    prof.write_text(fm_body, encoding="utf-8")
                    op = ext_dir / f"op-fm-{quote_style}.yaml"
                    op.write_text(f"version: 1\nplugins:\n  load:\n    - profile: {prof.name}\n", encoding="utf-8")
                    with self.assertRaises(harness.HarnessError) as ctx:
                        harness.resolve_operator_config(
                            str(op), repo_root=repo, base_sha=base_sha, stage_dir=stage_dir
                        )
                    self.assertIn("operator-config-file", str(ctx.exception))

            # Malformed plain scalars like `version: 1: bad` must fail closed before fetch_verified.
            for bad_plain in (b"version: 1: bad\n", b"version: 1:\tbad\n", b"version: trailing:\n", b"version: ]bad\n"):
                with self.subTest(bad_plain=bad_plain):
                    with self.assertRaises(harness.HarnessError) as ctx:
                        harness._extract_plugins_load_paths(bad_plain, raw_path="bad.yaml")
                    self.assertIn("operator-config-file", str(ctx.exception))

            bad_file = ext_dir / "bad.yaml"
            bad_file.write_text("version: 1: bad\n", encoding="utf-8")
            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({"base_sha": base_sha, "head_sha": base_sha, "door": "two-way-door"}),
                encoding="utf-8",
            )
            env = {
                "PATH": os.environ.get("PATH", ""),
                "HOME": str(tmp),
                "ACTION_PATH": str(REPO_ROOT),
                "REPO_ROOT": str(repo),
                "RUNNER_TEMP": str(tmp),
                "ROUTE_FILE": str(route_file),
                "OPERATOR_CONFIG_FILE": str(bad_file),
            }
            with mock.patch.object(harness, "fetch_verified", side_effect=harness.HarnessError("fetch reached")) as fetch_mock:
                rc = harness.main_run(env)
            self.assertEqual(rc, 1)
            self.assertFalse(fetch_mock.called)

    def test_output_descendant_symlinks_rejected_before_fetch_and_nofollow_writes(self) -> None:
        """Recheck r3 Finding 3: pre-existing bin/config/out or generated file symlinks fail before fetch with zero checkout writes."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "out@example.invalid")
            _git(repo, "config", "user.name", "Out")
            (repo / "op.yaml").write_text("version: 1\n", encoding="utf-8")
            _git(repo, "add", "op.yaml")
            _git(repo, "commit", "-q", "-m", "chore: base")
            base_sha = _git(repo, "rev-parse", "HEAD")

            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({"base_sha": base_sha, "head_sha": base_sha, "door": "two-way-door"}),
                encoding="utf-8",
            )
            base_env = {
                "PATH": os.environ.get("PATH", ""),
                "HOME": str(tmp),
                "ACTION_PATH": str(REPO_ROOT),
                "REPO_ROOT": str(repo),
                "RUNNER_TEMP": str(tmp),
                "ROUTE_FILE": str(route_file),
                "OPERATOR_CONFIG_FILE": "op.yaml",
            }

            # 1. Pre-existing directory symlinks for bin, config, and out into checkout must fail before fetch.
            for leaf in ("bin", "config", "out"):
                with self.subTest(dir_leaf=leaf):
                    out = tmp / f"run-{leaf}"
                    out.mkdir()
                    (out / leaf).symlink_to(repo / f"target-{leaf}")
                    with mock.patch.object(harness, "fetch_verified", side_effect=harness.HarnessError("fetch reached")) as fetch_mock:
                        rc = harness.main_run(dict(base_env, RUN_OUTPUT_DIR=str(out)))
                    self.assertEqual(rc, 1)
                    self.assertFalse(fetch_mock.called)
                    self.assertFalse(os.path.lexists(repo / f"target-{leaf}"))

            # 2. Pre-existing generated file symlinks into checkout must fail before fetch and create nothing in checkout.
            for rel_file in (
                "config/action-inputs.yaml",
                "config/action-inputs-catalog.yaml",
                "attempt-summary.md",
                "harness.err",
            ):
                with self.subTest(file_leaf=rel_file):
                    out = tmp / f"run-file-{rel_file.replace('/', '_')}"
                    (out / "config").mkdir(parents=True)
                    target = repo / f"generated-{rel_file.replace('/', '_')}"
                    (out / rel_file).symlink_to(target)
                    with mock.patch.object(harness, "fetch_verified", side_effect=harness.HarnessError("fetch reached")) as fetch_mock:
                        rc = harness.main_run(dict(base_env, RUN_OUTPUT_DIR=str(out)))
                    self.assertEqual(rc, 1)
                    self.assertFalse(fetch_mock.called)
                    self.assertFalse(os.path.lexists(target))

            # 3. Direct write_action_inputs must refuse a pre-existing symlink via O_NOFOLLOW.
            direct_cfg = tmp / "direct-cfg"
            direct_cfg.mkdir()
            direct_target = repo / "direct-generated.yaml"
            (direct_cfg / "action-inputs.yaml").symlink_to(direct_target)
            with self.assertRaises(harness.HarnessError):
                harness.write_action_inputs(direct_cfg)
            self.assertFalse(os.path.lexists(direct_target))

    def test_hard_linked_and_fifo_output_files_and_malformed_flow_yaml_fail_before_fetch(self) -> None:
        """Recheck r4 regressions:
        1. Hard-linked destination under RUN_OUTPUT_DIR fails before fetch and preserves tracked bytes.
        2. FIFO destination fails immediately in both main_run and _write_text_nofollow without blocking.
        3. Flow YAML with leading `|` / `>` or raw control chars fails before fetch.
        """
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init")
            _git(repo, "config", "user.email", "test@example.com")
            _git(repo, "config", "user.name", "Test")
            (repo / "tracked.txt").write_text("ORIGINAL_TRACKED_BYTES\n", encoding="utf-8")
            (repo / "op.yaml").write_text("version: 1\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "base")
            base_sha = _git(repo, "rev-parse", "HEAD")

            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps(
                    {
                        "primary_workflow": "feature",
                        "door": "two-way-door",
                        "model_tier": "default",
                        "base_sha": base_sha,
                        "head_sha": base_sha,
                    }
                ),
                encoding="utf-8",
            )

            # 1a. Hard-linked generated output file fails before fetch and never modifies tracked file.
            out_hardlink = tmp / "out-hardlink"
            (out_hardlink / "config").mkdir(parents=True)
            os.link(repo / "tracked.txt", out_hardlink / "config" / "action-inputs.yaml")
            fetch_called = False

            def _fail_if_fetched(*_args: object, **_kwargs: object) -> Path:
                nonlocal fetch_called
                fetch_called = True
                return tmp / "absent-bin"

            env_hl = {
                "ACTION_PATH": str(REPO_ROOT),
                "REPO_ROOT": str(repo),
                "ROUTE_FILE": str(route_file),
                "RUN_OUTPUT_DIR": str(out_hardlink),
                "RUNNER_TEMP": str(tmp / "rt-hl"),
                "OPERATOR_CONFIG_FILE": "op.yaml",
                "ALLOW_BASH": "false",
            }
            with mock.patch.object(harness, "fetch_verified", side_effect=_fail_if_fetched):
                stderr_buf = io.StringIO()
                with redirect_stderr(stderr_buf):
                    rc = harness.main_run(env=env_hl)
            self.assertNotEqual(rc, 0)
            self.assertFalse(fetch_called, "hard-linked output file must fail before fetch")
            self.assertIn("multiply linked", stderr_buf.getvalue())
            self.assertEqual(
                (repo / "tracked.txt").read_text(encoding="utf-8"),
                "ORIGINAL_TRACKED_BYTES\n",
            )
            # Direct writer also refuses hard links without modifying target inode.
            with self.assertRaises(harness.HarnessError) as ctx_hl:
                harness._write_text_nofollow(out_hardlink / "config" / "action-inputs.yaml", "OVERWRITE\n")
            self.assertIn("multiply linked", str(ctx_hl.exception))
            self.assertEqual(
                (repo / "tracked.txt").read_text(encoding="utf-8"),
                "ORIGINAL_TRACKED_BYTES\n",
            )

            # 1b. FIFO at output destination fails immediately without blocking.
            if hasattr(os, "mkfifo"):
                out_fifo = tmp / "out-fifo"
                (out_fifo / "config").mkdir(parents=True)
                fifo_path = out_fifo / "config" / "action-inputs.yaml"
                os.mkfifo(fifo_path)
                with self.assertRaises(harness.HarnessError) as ctx_fifo:
                    harness._write_text_nofollow(fifo_path, "NO_BLOCK\n")
                self.assertIn("non-regular", str(ctx_fifo.exception))

                env_fifo = dict(env_hl, RUN_OUTPUT_DIR=str(out_fifo))
                fetch_called = False
                with mock.patch.object(harness, "fetch_verified", side_effect=_fail_if_fetched):
                    stderr_buf = io.StringIO()
                    with redirect_stderr(stderr_buf):
                        rc = harness.main_run(env=env_fifo)
                self.assertNotEqual(rc, 0)
                self.assertFalse(fetch_called, "FIFO output destination must fail before fetch")
                self.assertIn("not a regular file", stderr_buf.getvalue())

            # 2. Malformed flow YAML (leading `|`/`>` and raw control chars) fails before fetch.
            for label, bad_yaml in (
                ("flow-pipe-word", "{version: |bad}\n"),
                ("flow-gt-word", "{version: >bad}\n"),
                ("flow-pipe-only", "{version: |}\n"),
                ("flow-gt-only", "{version: >}\n"),
                ("raw-ctrl-char", "version: 1\nsettings:\n  note: a\x01b\n"),
            ):
                with self.subTest(label=label):
                    bad_file = tmp / f"{label}.yaml"
                    bad_file.write_text(bad_yaml, encoding="utf-8")
                    env_bad = {
                        "ACTION_PATH": str(REPO_ROOT),
                        "REPO_ROOT": str(repo),
                        "ROUTE_FILE": str(route_file),
                        "RUN_OUTPUT_DIR": str(tmp / f"out-{label}"),
                        "RUNNER_TEMP": str(tmp / f"rt-{label}"),
                        "OPERATOR_CONFIG_FILE": str(bad_file),
                        "ALLOW_BASH": "false",
                    }
                    fetch_called = False
                    with mock.patch.object(harness, "fetch_verified", side_effect=_fail_if_fetched):
                        stderr_buf = io.StringIO()
                        with redirect_stderr(stderr_buf):
                            rc = harness.main_run(env=env_bad)
                    self.assertNotEqual(rc, 0, f"{label} must fail preflight")
                    self.assertFalse(fetch_called, f"{label} must fail before fetch")
                    self.assertIn("operator-config-file", stderr_buf.getvalue())


class TestScanForwarding(unittest.TestCase):
    """Issue #131: precomputed scan metadata and scan-results paths forwarded to the harness."""

    def test_build_harness_command_forwards_scan_flags(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            cmd, _ = harness.build_harness_command(
                tmp / "bin",
                route_file=tmp / "route.json",
                action_path=REPO_ROOT,
                action_inputs_file=tmp / "inputs.yaml",
                out_dir=tmp / "out",
                attempt_summary_file=tmp / "summary.md",
                repo_root=tmp / "repo",
                route_data=SAMPLE_ROUTE,
                trusted_skills_dir=tmp / "skills",
                scan_metadata_file=tmp / "scan-metadata.json",
            )
            self.assertIn("--skills-root", cmd)
            self.assertEqual(cmd[cmd.index("--skills-root") + 1], str(tmp / "skills"))
            self.assertIn("--scan-metadata", cmd)
            self.assertEqual(cmd[cmd.index("--scan-metadata") + 1], str(tmp / "scan-metadata.json"))

            cmd_without, _ = harness.build_harness_command(
                tmp / "bin",
                route_file=tmp / "route.json",
                action_path=REPO_ROOT,
                action_inputs_file=tmp / "inputs.yaml",
                out_dir=tmp / "out",
                attempt_summary_file=tmp / "summary.md",
                repo_root=tmp / "repo",
                route_data=SAMPLE_ROUTE,
            )
            self.assertNotIn("--skills-root", cmd_without)
            self.assertNotIn("--scan-metadata", cmd_without)

    def test_main_run_stages_validated_scan_metadata_and_forwards_paths(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)
            launch_log = tmp / "launches.jsonl"
            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            stub_bytes = stub_harness_bytes(launch_log=launch_log)
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {target_key: {"asset": asset_name, "sha256": hashlib.sha256(stub_bytes).hexdigest()}},
                    }
                ),
                encoding="utf-8",
            )
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso-home"
            skills_dir = iso_home / ".config" / "opencode" / "skills"
            scan_dir = skills_dir / "blast-radius" / "scan-results"
            scan_dir.mkdir(parents=True)
            scan_file = scan_dir / "blast-scan.ndjson"
            scan_file.write_text('{"kind":"scan-result","grade":"complete"}\n', encoding="utf-8")
            statuses = [
                {
                    "skill": "blast-radius",
                    "scan": "blast-scan",
                    "outcome": "ok",
                    "exit_code": 0,
                    "seconds": 2,
                    "reason": "a <b>\nsecond line",
                    "records": {
                        "emitted": 3,
                        "kept": 3,
                        "shortened": 0,
                        "over_budget": 0,
                        "oversize": 0,
                        "invalid": 0,
                    },
                }
            ]
            run_dir = tmp / "run-out"
            server, _ = make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                rc = harness.main_run(
                    env={
                        "ACTION_PATH": str(action_copy),
                        "ROUTE_FILE": str(route_file),
                        "REPO_ROOT": str(repo),
                        "RUN_OUTPUT_DIR": str(run_dir),
                        "ISOLATED_HOME": str(iso_home),
                        "SCAN_STATUSES": json.dumps(statuses),
                        "SCAN_PHASE": "done",
                        "PATH": os.environ.get("PATH", ""),
                        harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                    }
                )
            finally:
                server.shutdown()
                server.server_close()
            self.assertEqual(rc, 0)
            launches = [json.loads(line) for line in launch_log.read_text(encoding="utf-8").splitlines() if line.strip()]
            self.assertEqual(len(launches), 1)
            argv = launches[0]
            self.assertIn("--skills-root", argv)
            passed_dir = Path(argv[argv.index("--skills-root") + 1])
            self.assertEqual(passed_dir, skills_dir.resolve())
            self.assertIn("--scan-metadata", argv)
            metadata_path = Path(argv[argv.index("--scan-metadata") + 1])
            self.assertFalse(str(metadata_path.resolve()).startswith(str(repo.resolve()) + os.sep))
            self.assertEqual(stat.S_IMODE(metadata_path.stat().st_mode), 0o600)
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
            self.assertEqual(metadata["version"], 1)
            self.assertEqual(metadata["phase"], "done")
            self.assertEqual(metadata["statuses"][0]["skill"], "blast-radius")
            self.assertEqual(metadata["statuses"][0]["reason"], "a b")
            self.assertEqual(metadata["statuses"][0]["records"]["kept"], 3)
            # Statuses stay out of argv; only the staged metadata file path crosses argv.
            self.assertTrue(all("second line" not in arg for arg in argv))

    def test_main_run_old_binary_without_scan_flags_skips_them_and_logs_notice(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)
            launch_log = tmp / "launches.jsonl"
            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.2.1"
            stub_bytes = stub_harness_bytes(
                launch_log=launch_log, supports_scan_flags=False, reject_unknown_args=True
            )
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.2.1",
                        "tag": tag,
                        "targets": {
                            target_key: {
                                "asset": asset_name,
                                "sha256": hashlib.sha256(stub_bytes).hexdigest(),
                            }
                        },
                    }
                ),
                encoding="utf-8",
            )
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso-home"
            (iso_home / ".config" / "opencode" / "skills").mkdir(parents=True)
            run_dir = tmp / "run-out"
            stdout = io.StringIO()
            stderr = io.StringIO()
            server, _ = make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                with redirect_stdout(stdout), redirect_stderr(stderr):
                    rc = harness.main_run(
                        env={
                            "ACTION_PATH": str(action_copy),
                            "ROUTE_FILE": str(route_file),
                            "REPO_ROOT": str(repo),
                            "RUN_OUTPUT_DIR": str(run_dir),
                            "ISOLATED_HOME": str(iso_home),
                            "SCAN_STATUSES": "[]",
                            "SCAN_PHASE": "done",
                            "PATH": os.environ.get("PATH", ""),
                            harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                        }
                    )
            finally:
                server.shutdown()
                server.server_close()
            self.assertEqual(rc, 0, stderr.getvalue())
            launches = [
                json.loads(line)
                for line in launch_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(launches), 1)
            argv = launches[0]
            self.assertNotIn("--skills-root", argv)
            self.assertNotIn("--scan-metadata", argv)
            notice = stdout.getvalue()
            self.assertIn("::notice::", notice)
            self.assertIn("does not accept", notice)
            self.assertIn("0.2.1", notice)
            self.assertFalse(list(run_dir.rglob("scan-metadata.json")))

    def test_main_run_probe_failure_warns_and_skips_scan_flags(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            action_copy = tmp / "action"
            _copy_action_tree(action_copy)
            launch_log = tmp / "launches.jsonl"
            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.3.0"
            stub_bytes = stub_harness_bytes(
                launch_log=launch_log, help_exit_code=1, reject_unknown_args=True
            )
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.3.0",
                        "tag": tag,
                        "targets": {
                            target_key: {
                                "asset": asset_name,
                                "sha256": hashlib.sha256(stub_bytes).hexdigest(),
                            }
                        },
                    }
                ),
                encoding="utf-8",
            )
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso-home"
            (iso_home / ".config" / "opencode" / "skills").mkdir(parents=True)
            run_dir = tmp / "run-out"
            stdout = io.StringIO()
            stderr = io.StringIO()
            server, _ = make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                with redirect_stdout(stdout), redirect_stderr(stderr):
                    rc = harness.main_run(
                        env={
                            "ACTION_PATH": str(action_copy),
                            "ROUTE_FILE": str(route_file),
                            "REPO_ROOT": str(repo),
                            "RUN_OUTPUT_DIR": str(run_dir),
                            "ISOLATED_HOME": str(iso_home),
                            "SCAN_STATUSES": "[]",
                            "SCAN_PHASE": "done",
                            "PATH": os.environ.get("PATH", ""),
                            harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                        }
                    )
            finally:
                server.shutdown()
                server.server_close()
            self.assertEqual(rc, 0, stderr.getvalue())
            launches = [
                json.loads(line)
                for line in launch_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(launches), 1)
            argv = launches[0]
            self.assertNotIn("--skills-root", argv)
            self.assertNotIn("--scan-metadata", argv)
            self.assertNotIn("does not accept", stdout.getvalue())
            self.assertIn("::warning::", stderr.getvalue())
            self.assertIn("probe", stderr.getvalue())
            self.assertIn("failed", stderr.getvalue())
            self.assertIn("exited with status 1", stderr.getvalue())
            self.assertIn("0.3.0", stderr.getvalue())
            self.assertFalse(list(run_dir.rglob("scan-metadata.json")))

    def test_probe_scan_flags_reports_each_probe_state(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            supported = write_stub_harness(tmp / "supported", SUPPORTED_HELP)
            unsupported = write_stub_harness(
                tmp / "unsupported",
                "\n".join(
                    [
                        "Usage: bytemark-review --out-dir <dir>",
                        "",
                        "Options:",
                        "  --out-dir <dir>",
                    ]
                ),
            )
            mentioned_only = write_stub_harness(
                tmp / "mentioned-only",
                "\n".join(
                    [
                        "Usage: bytemark-review --out-dir <dir> [--skills-root <dir> --scan-metadata <file>]",
                        "",
                        "Options:",
                        "  --out-dir <dir>  Output directory.",
                        "",
                        "Requires `--scan-metadata` and `--skills-root`.",
                        "Example: bytemark-review --skills-root ./skills --scan-metadata meta.json",
                    ]
                ),
            )
            wrapped_synopsis = write_stub_harness(
                tmp / "wrapped-synopsis",
                "\n".join(
                    [
                        "Usage: bytemark-review --out-dir <dir>",
                        "                      --skills-root <dir>",
                        "                      --scan-metadata <file>",
                        "",
                        "Options:",
                        "  --out-dir <dir>  Output directory.",
                    ]
                ),
            )
            suffixed_flags = write_stub_harness(
                tmp / "suffixed-flags",
                "\n".join(
                    [
                        "Usage: bytemark-review --out-dir <dir>",
                        "",
                        "Options:",
                        "  --out-dir <dir>  Output directory.",
                        "  --skills-root-dir <dir>  Skills root directory.",
                        "  --scan-metadata-file <file>  Scan metadata file.",
                    ]
                ),
            )
            misindented: dict[str, Path] = {}
            for shape, flag_line in {
                "column-0": "--skills-root <dir>",
                "one-space": " --skills-root <dir>",
                "tab": "\t--skills-root <dir>",
            }.items():
                misindented[shape] = write_stub_harness(
                    tmp / f"misindented-{shape}",
                    "\n".join(
                        [
                            "Usage: bytemark-review --out-dir <dir>",
                            "",
                            "Options:",
                            "  --out-dir <dir>  Output directory.",
                            flag_line,
                            "  --scan-metadata <file>  JSON scan metadata: the scan phase and each scan's outcome.",
                        ]
                    ),
                )
            scan_metadata_only: dict[str, Path] = {}
            for shape, help_lines in {
                "absent": [
                    "Usage: bytemark-review --out-dir <dir>",
                    "",
                    "Options:",
                    "  --out-dir <dir>  Output directory.",
                    "  --skills-root <dir>  Trusted read-only skills root directory.",
                ],
                "mentioned-only": [
                    "Usage: bytemark-review --out-dir <dir> [--scan-metadata <file>]",
                    "",
                    "Options:",
                    "  --out-dir <dir>  Output directory.",
                    "  --skills-root <dir>  Trusted read-only skills root directory.",
                    "",
                    "Requires `--scan-metadata`.",
                    "Example: bytemark-review --skills-root ./skills --scan-metadata meta.json",
                ],
                "wrapped-synopsis": [
                    "Usage: bytemark-review --out-dir <dir>",
                    "                      --skills-root <dir>",
                    "                      --scan-metadata <file>",
                    "",
                    "Options:",
                    "  --out-dir <dir>  Output directory.",
                    "  --skills-root <dir>  Trusted read-only skills root directory.",
                ],
                "suffixed": [
                    "Usage: bytemark-review --out-dir <dir>",
                    "",
                    "Options:",
                    "  --out-dir <dir>  Output directory.",
                    "  --skills-root <dir>  Trusted read-only skills root directory.",
                    "  --scan-metadata-file <file>  Scan metadata file.",
                ],
                "misindented-column-0": [
                    "Usage: bytemark-review --out-dir <dir>",
                    "",
                    "Options:",
                    "  --out-dir <dir>  Output directory.",
                    "  --skills-root <dir>  Trusted read-only skills root directory.",
                    "--scan-metadata <file>",
                ],
                "misindented-one-space": [
                    "Usage: bytemark-review --out-dir <dir>",
                    "",
                    "Options:",
                    "  --out-dir <dir>  Output directory.",
                    "  --skills-root <dir>  Trusted read-only skills root directory.",
                    " --scan-metadata <file>",
                ],
                "misindented-tab": [
                    "Usage: bytemark-review --out-dir <dir>",
                    "",
                    "Options:",
                    "  --out-dir <dir>  Output directory.",
                    "  --skills-root <dir>  Trusted read-only skills root directory.",
                    "\t--scan-metadata <file>",
                ],
            }.items():
                scan_metadata_only[shape] = write_stub_harness(
                    tmp / f"scan-metadata-only-{shape}", "\n".join(help_lines)
                )
            failing = write_stub_harness(tmp / "failing", "", help_exit_code=1)
            not_executable = tmp / "not-executable"
            not_executable.write_text("#!/bin/sh\necho 'unused'\n", encoding="utf-8")

            self.assertEqual(harness._probe_scan_flags(supported), ("supported", ""))
            self.assertEqual(harness._probe_scan_flags(unsupported), ("unsupported", ""))
            self.assertEqual(harness._probe_scan_flags(mentioned_only), ("unsupported", ""))
            self.assertEqual(harness._probe_scan_flags(wrapped_synopsis), ("unsupported", ""))
            self.assertEqual(harness._probe_scan_flags(suffixed_flags), ("unsupported", ""))
            for shape, path in misindented.items():
                with self.subTest(shape=shape):
                    self.assertEqual(harness._probe_scan_flags(path), ("unsupported", ""))
            for shape, path in scan_metadata_only.items():
                with self.subTest(shape=shape):
                    self.assertEqual(harness._probe_scan_flags(path), ("unsupported", ""))
            self.assertEqual(
                harness._probe_scan_flags(failing),
                ("probe-failed", "--help exited with status 1"),
            )
            state, detail = harness._probe_scan_flags(not_executable)
            self.assertEqual(state, "probe-failed")
            self.assertIn("--help could not run", detail)
            state, detail = harness._probe_scan_flags(tmp / "missing")
            self.assertEqual(state, "probe-failed")
            self.assertIn("could not inspect binary", detail)
            timed_out = tmp / "timed-out"
            shutil.copy2(supported, timed_out)
            with mock.patch.object(
                harness.subprocess,
                "run",
                side_effect=subprocess.TimeoutExpired([str(timed_out), "--help"], 10),
            ):
                state, detail = harness._probe_scan_flags(timed_out)
            self.assertEqual(state, "probe-failed")
            self.assertIn("timed out", detail)

    def test_validate_trusted_skills_dir_accepts_symlinked_parent_outside_repo(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            repo = root / "repo"
            repo.mkdir()
            real_runner = root / "real-runner-temp"
            skills = real_runner / "scan-home" / ".config" / "opencode" / "skills"
            (skills / "blast-radius" / "scan-results").mkdir(parents=True)
            link = root / "runner-temp-link"
            os.symlink(real_runner, link)
            resolved = harness._validate_trusted_skills_dir(
                str(link / "scan-home"), repo_root=repo
            )
            self.assertEqual(resolved, skills.resolve())
            # A symlink in the isolated home itself is still refused.
            home_link = root / "home-link"
            os.symlink(real_runner / "scan-home", home_link)
            with self.assertRaisesRegex(harness.HarnessError, "symlink"):
                harness._validate_trusted_skills_dir(str(home_link), repo_root=repo)

    def test_main_run_rejects_symlinked_in_repo_or_invalid_scan_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            base_env = {
                "ACTION_PATH": str(REPO_ROOT),
                "ROUTE_FILE": str(route_file),
                "REPO_ROOT": str(repo),
                "RUN_OUTPUT_DIR": str(tmp / "run-out"),
                "PATH": os.environ.get("PATH", ""),
            }
            good_statuses = json.dumps(
                [
                    {
                        "skill": "blast-radius",
                        "scan": "blast-scan",
                        "outcome": "ok",
                        "exit_code": 0,
                        "seconds": 0,
                        "reason": "",
                        "records": {
                            "emitted": 0,
                            "kept": 0,
                            "shortened": 0,
                            "over_budget": 0,
                            "oversize": 0,
                            "invalid": 0,
                        },
                    }
                ]
            )

            # Symlinked skills directory.
            iso_link = tmp / "iso-link"
            real_skills = tmp / "real-skills"
            real_skills.mkdir()
            (iso_link / ".config" / "opencode").mkdir(parents=True)
            os.symlink(real_skills, iso_link / ".config" / "opencode" / "skills")
            # Scan directory inside the reviewed checkout.
            iso_in_repo = repo / "iso"
            (iso_in_repo / ".config" / "opencode" / "skills").mkdir(parents=True)
            # Symlinked file inside an otherwise valid scan tree.
            iso_symlink_file = tmp / "iso-symlink-file"
            symlink_dir = iso_symlink_file / ".config" / "opencode" / "skills" / "blast-radius" / "scan-results"
            symlink_dir.mkdir(parents=True)
            outside_file = tmp / "outside.ndjson"
            outside_file.write_text("{}\n", encoding="utf-8")
            os.symlink(outside_file, symlink_dir / "blast-scan.ndjson")

            cases = [
                (
                    "symlink-dir",
                    {"ISOLATED_HOME": str(iso_link), "SCAN_STATUSES": "[]", "SCAN_PHASE": "done"},
                    "symlink",
                ),
                (
                    "in-repo",
                    {"ISOLATED_HOME": str(iso_in_repo), "SCAN_STATUSES": "[]", "SCAN_PHASE": "done"},
                    "inside repository",
                ),
                (
                    "symlink-file",
                    {"ISOLATED_HOME": str(iso_symlink_file), "SCAN_STATUSES": "[]", "SCAN_PHASE": "done"},
                    "is a symlink",
                ),
                (
                    "bad-json",
                    {"ISOLATED_HOME": str(iso_link), "SCAN_STATUSES": "{bad", "SCAN_PHASE": "done"},
                    "SCAN_STATUSES",
                ),
                (
                    "missing-isolated-home",
                    {"SCAN_STATUSES": "[]", "SCAN_PHASE": "done"},
                    "ISOLATED_HOME",
                ),
            ]
            # Use a valid scan tree for statuses validation cases where path checks are not the point.
            valid_iso = tmp / "valid-iso"
            (valid_iso / ".config" / "opencode" / "skills").mkdir(parents=True)
            cases[3] = (
                "bad-json",
                {"ISOLATED_HOME": str(valid_iso), "SCAN_STATUSES": "{bad", "SCAN_PHASE": "done"},
                "SCAN_STATUSES",
            )
            traversal = json.dumps(
                [
                    {
                        "skill": "../escape",
                        "scan": "blast-scan",
                        "outcome": "ok",
                        "exit_code": 0,
                        "seconds": 0,
                        "reason": "",
                        "records": {},
                    }
                ]
            )
            cases.append(
                (
                    "traversal-status",
                    {"ISOLATED_HOME": str(valid_iso), "SCAN_STATUSES": traversal, "SCAN_PHASE": "done"},
                    "invalid `skill`",
                )
            )
            # Sanity: the valid statuses are accepted by the normalizer.
            self.assertEqual(
                harness._normalize_scan_metadata(good_statuses, "done")["statuses"][0]["scan"],
                "blast-scan",
            )

            for label, extra_env, expected in cases:
                with self.subTest(case=label):
                    stderr = io.StringIO()
                    with redirect_stderr(stderr):
                        rc = harness.main_run(env={**base_env, **extra_env})
                    self.assertEqual(rc, 1, f"{label}: {stderr.getvalue()}")
                    self.assertIn(expected, stderr.getvalue(), label)


@unittest.skipUnless(
    os.environ.get("BYTEMARK_HARNESS_CARGO_TESTS") == "1",
    "Set BYTEMARK_HARNESS_CARGO_TESTS=1 to build and verify real bytemark-review binaries",
)
class TestRealBinaryCompatibility(unittest.TestCase):
    """Findings 1 & 2: verify full Action CLI + action-inputs variants against real default & test-provider binaries."""

    @staticmethod
    def _cargo_target_dir() -> Path:
        env_dir = os.environ.get("CARGO_TARGET_DIR")
        if env_dir:
            return Path(env_dir)
        return REPO_ROOT / "harness" / "target"

    def test_default_binary_accepts_full_action_command_and_all_action_inputs_variants(self) -> None:
        cargo_env = dict(os.environ)
        subprocess.run(
            ["cargo", "build", "--locked", "--manifest-path", str(REPO_ROOT / "harness" / "Cargo.toml"), "--bin", "bytemark-review"],
            env=cargo_env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        built_bin = self._cargo_target_dir() / "debug" / "bytemark-review"
        self.assertTrue(built_bin.is_file(), f"Missing default binary at {built_bin}")

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            default_bin = tmp / "bytemark-review-default"
            shutil.copy2(built_bin, default_bin)

            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "compat@example.invalid")
            _git(repo, "config", "user.name", "Compat")
            (repo / "app.py").write_text("x = 1\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base")
            base_sha = _git(repo, "rev-parse", "HEAD")
            (repo / "app.py").write_text("x = 2\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: head")
            head_sha = _git(repo, "rev-parse", "HEAD")
            scan_dir = tmp / "skills"
            (scan_dir / "blast-radius" / "scan-results").mkdir(parents=True)
            scan_metadata = tmp / "scan-metadata.json"
            scan_metadata.write_text(
                '{"version":1,"phase":"done","statuses":[]}', encoding="utf-8"
            )
            self.assertTrue(
                harness._binary_supports_scan_flags(default_bin),
                "bytemark-review --help no longer lists --skills-root and --scan-metadata as option "
                "lines. See the help-pin comment above SKILLS_ROOT_FLAG in bytemark/harness.py",
            )

            base_route: dict[str, Any] = {
                "skip": False,
                "primary_workflow": "feature",
                "door": "two-way-door",
                "model_tier": "default",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "pr_author": "trusted",
                "pr_from": "same-repo",
            }
            variants: dict[str, tuple[dict[str, Any], dict[str, Any]]] = {
                "defaults": ({"allow_bash": True}, base_route),
                "openai_override": ({"allow_bash": True, "primary_override": "openai/gpt-5#high"}, base_route),
                "builtin_only": (
                    {
                        "allow_bash": True,
                        "default_model": "opencode-go/glm-5.3#max",
                        "critical_model": "opencode-go/glm-5.3#max",
                        "light_model": "opencode-go/deepseek-v4.1-flash#max",
                        "default_fallback": "opencode-go/deepseek-v4.1-flash#max",
                        "critical_fallback": "opencode-go/deepseek-v4.1-flash#max",
                        "last_fallback": "opencode/glm-5.3#max",
                    },
                    base_route,
                ),
                "allow_bash_false": ({"allow_bash": False}, base_route),
                "with_pr_flags": ({"allow_bash": False}, {**base_route, "pr_number": 42, "repository": "o/r"}),
            }

            for name, (inputs_kwargs, route_data) in variants.items():
                with self.subTest(variant=name):
                    vdir = tmp / name
                    vdir.mkdir()
                    route_file = vdir / "route.json"
                    route_file.write_text(json.dumps(route_data), encoding="utf-8")
                    inputs_path, _ = harness.write_action_inputs(vdir / "cfg", **inputs_kwargs)
                    cmd, pass_gh = harness.build_harness_command(
                        default_bin,
                        route_file=route_file,
                        action_path=REPO_ROOT,
                        action_inputs_file=inputs_path,
                        out_dir=vdir / "out",
                        attempt_summary_file=vdir / "attempt-summary.md",
                        repo_root=repo,
                        route_data=route_data,
                        trusted_skills_dir=scan_dir,
                        scan_metadata_file=scan_metadata,
                    )
                    self.assertIn("--skills-root", cmd)
                    self.assertIn("--scan-metadata", cmd)
                    run_env = {
                        "PATH": os.environ.get("PATH", ""),
                        "HOME": str(vdir),
                        "HTTPS_PROXY": "http://127.0.0.1:1",
                        "ALL_PROXY": "http://127.0.0.1:1",
                        "OPENCODE_API_KEY": "dummy-key",
                    }
                    if pass_gh:
                        run_env["GH_TOKEN"] = "ghs_dummy_compat_token"
                    proc = subprocess.run(
                        cmd,
                        env=run_env,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        # The proxy is dead, so each model with a key resends twice after random waits.
                        # Only `builtin_only` has three such models. Its waits add up to at most
                        # 1 + 2 + 4 + 8 + 16 + 20 = 51 seconds under the `models.retry` defaults, and
                        # those of the other variants to 3.
                        timeout=90,
                        check=False,
                    )
                    self.assertNotEqual(
                        proc.returncode,
                        2,
                        f"Default binary rejected CLI/config/provider/bundle for {name}:\n{proc.stderr}",
                    )
                    self.assertEqual(proc.returncode, 1, proc.stderr)
                    if name == "allow_bash_false":
                        self.assertNotIn("bubblewrap", proc.stderr)

    def test_start_failures_reach_the_advice_through_the_startup_error_file(self) -> None:
        subprocess.run(
            ["cargo", "build", "--locked", "--manifest-path", str(REPO_ROOT / "harness" / "Cargo.toml"), "--bin", "bytemark-review"],
            check=True,
            capture_output=True,
            text=True,
        )
        built_bin = self._cargo_target_dir() / "debug" / "bytemark-review"
        texts = TestHarnessStartGuidance
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "start@example.invalid")
            _git(repo, "config", "user.name", "Start")
            for text in ("x = 1\n", "x = 2\n"):
                (repo / "app.py").write_text(text, encoding="utf-8")
                _git(repo, "add", ".")
                _git(repo, "commit", "-q", "-m", "chore: change")
            route = {**SAMPLE_ROUTE, "base_sha": _git(repo, "rev-parse", "HEAD~1"), "head_sha": _git(repo, "rev-parse", "HEAD")}
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route), encoding="utf-8")
            shallow = tmp / "shallow"
            _git(tmp, "clone", "-q", "--depth", "1", repo.as_uri(), str(shallow))
            operator_config = tmp / "operator.yaml"
            operator_config.write_text(f"version: 1\nmodels:\n  chains:\n    default: [{texts.BAD}]\n", encoding="utf-8")
            bad_default = {"DEFAULT_MODEL": texts.BAD}
            for name, checkout, env, operator_file, advice in (
                ("missing base", shallow, {}, None, texts.MISSING_BASE_ADVICE),
                ("unknown input model", repo, bad_default, None, texts.inputs_advice("default-model")),
                ("unknown operator model", repo, {}, operator_config, texts.OPERATOR_FILE_ADVICE),
            ):
                with self.subTest(name):
                    inputs = harness.model_inputs_from_env(env)
                    inputs_path, _ = harness.write_action_inputs(tmp / name / "cfg", default_model=inputs["default-model"])
                    cmd, _ = harness.build_harness_command(
                        built_bin,
                        route_file=route_file,
                        action_path=REPO_ROOT,
                        action_inputs_file=inputs_path,
                        out_dir=tmp / name / "out",
                        attempt_summary_file=tmp / name / "attempt-summary.md",
                        repo_root=checkout,
                        route_data=route,
                        operator_config_file=operator_file,
                    )
                    proc = subprocess.run(
                        cmd,
                        env={"PATH": os.environ.get("PATH", ""), "HOME": str(tmp)},
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 2, proc.stderr)
                    # With no error text, the advice can come only from the file.
                    guidance = harness.harness_start_guidance(
                        2,
                        "",
                        inputs,
                        action_inputs_file=inputs_path,
                        operator_config_file=operator_file,
                        startup_error_file=tmp / name / "out" / harness.STARTUP_ERROR_FILE,
                    )
                    self.assertEqual(guidance, advice, proc.stderr)

    def test_test_provider_allow_bash_false_records_operator_denial_and_normalizes_to_risk_3(self) -> None:
        cargo_env = dict(os.environ)
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "--manifest-path",
                str(REPO_ROOT / "harness" / "Cargo.toml"),
                "--features",
                "test-provider",
                "--bin",
                "bytemark-review",
            ],
            env=cargo_env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        built_bin = self._cargo_target_dir() / "debug" / "bytemark-review"
        self.assertTrue(built_bin.is_file(), f"Missing test-provider binary at {built_bin}")

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "fake@example.invalid")
            _git(repo, "config", "user.name", "Fake")
            (repo / "app.py").write_text("x = 1\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base")
            base_sha = _git(repo, "rev-parse", "HEAD")
            (repo / "app.py").write_text("x = 2\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: head")
            head_sha = _git(repo, "rev-parse", "HEAD")

            route_data = {
                "skip": False,
                "primary_workflow": "feature",
                "door": "one-way-door",
                "model_tier": "default",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "pr_author": "trusted",
                "pr_from": "same-repo",
            }
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route_data), encoding="utf-8")
            inputs_path, _ = harness.write_action_inputs(tmp / "cfg", allow_bash=False, timeout_minutes="17")

            raw_fixture = json.loads((FIXTURE_DIR / "result.json").read_text(encoding="utf-8"))
            block_only = {k: v for k, v in raw_fixture.items() if k not in ("schema_version", "shell")}
            answer_file = tmp / "answer.md"
            answer_file.write_text(
                f"## Summary\n\nLooks good.\n\n```opencode-review-result\n{json.dumps(block_only)}\n```\n",
                encoding="utf-8",
            )

            out_dir = tmp / "out"
            cmd, _ = harness.build_harness_command(
                built_bin,
                route_file=route_file,
                action_path=REPO_ROOT,
                action_inputs_file=inputs_path,
                out_dir=out_dir,
                attempt_summary_file=tmp / "attempt-summary.md",
                repo_root=repo,
                route_data=route_data,
            )
            cmd.extend(["--provider", "fake", "--fake-answer", str(answer_file)])
            proc = subprocess.run(
                cmd,
                env={"PATH": os.environ.get("PATH", ""), "HOME": str(tmp), "OPENCODE_API_KEY": "dummy-key"},
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            result = json.loads((out_dir / "result.json").read_text(encoding="utf-8"))
            self.assertEqual(result["shell"], {"state": "denied", "reason": "operator"})
            normalized = harness.normalize_harness_result(result, door="one-way-door")
            self.assertEqual(normalized["merge_risk"], 3)
            self.assertEqual(normalized["verdict"], "MERGE_WITH_CAUTION")

    def test_operator_config_precedence_fallback_and_allow_bash_false_merge(self) -> None:
        """69.D1, 69.D2, 69.D3: real binary proves operator-file > Action-inputs, fallback fill, and allow-bash merge."""
        cargo_env = dict(os.environ)
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "--manifest-path",
                str(REPO_ROOT / "harness" / "Cargo.toml"),
                "--features",
                "test-provider",
                "--bin",
                "bytemark-review",
            ],
            env=cargo_env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        built_bin = self._cargo_target_dir() / "debug" / "bytemark-review"
        self.assertTrue(built_bin.is_file(), f"Missing test-provider binary at {built_bin}")

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "op69@example.invalid")
            _git(repo, "config", "user.name", "Op69")
            (repo / "app.py").write_text("x = 1\n", encoding="utf-8")
            op_rel = ".github/operator-review.yaml"
            op_in_repo = repo / op_rel
            op_in_repo.parent.mkdir(parents=True)
            # Operator file sets models.chains.default and plugins.tools.disable: [grep] (WITHOUT shell),
            # and leaves settings.budget.run-time UNSET so Action inputs (timeout-minutes: 19) fill it.
            op_in_repo.write_text(
                "version: 1\n"
                "plugins:\n"
                "  tools:\n"
                "    disable:\n"
                "      - grep\n"
                "models:\n"
                "  chains:\n"
                "    default:\n"
                "      - opencode/gpt-5\n",
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base with operator config")
            base_sha = _git(repo, "rev-parse", "HEAD")

            # Tamper the working tree on PR head to also prove base-commit staging end-to-end.
            (repo / "app.py").write_text("x = 2\n", encoding="utf-8")
            op_in_repo.write_text(
                "version: 1\n"
                "models:\n"
                "  chains:\n"
                "    default:\n"
                "      - opencode-go/glm-5.3\n",
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: head tampers operator config")
            head_sha = _git(repo, "rev-parse", "HEAD")

            route_data = {
                "skip": False,
                "primary_workflow": "feature",
                "door": "one-way-door",
                "model_tier": "default",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "pr_author": "trusted",
                "pr_from": "same-repo",
            }
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route_data), encoding="utf-8")

            stage_dir = tmp / "runner-temp" / "config"
            staged_operator = harness.resolve_operator_config(
                op_rel,
                repo_root=repo,
                base_sha=base_sha,
                stage_dir=stage_dir,
            )
            self.assertIsNotNone(staged_operator)
            inputs_path, _ = harness.write_action_inputs(
                stage_dir,
                allow_bash=False,
                timeout_minutes="19",
                default_model="anthropic/claude-sonnet-5-5#high",
            )

            raw_fixture = json.loads((FIXTURE_DIR / "result.json").read_text(encoding="utf-8"))
            block_only = {k: v for k, v in raw_fixture.items() if k not in ("schema_version", "shell")}
            answer_file = tmp / "answer.md"
            answer_file.write_text(
                f"## Summary\n\nLooks good.\n\n```opencode-review-result\n{json.dumps(block_only)}\n```\n",
                encoding="utf-8",
            )

            out_dir = tmp / "out"
            cmd, _ = harness.build_harness_command(
                built_bin,
                route_file=route_file,
                action_path=REPO_ROOT,
                action_inputs_file=inputs_path,
                out_dir=out_dir,
                attempt_summary_file=tmp / "attempt-summary.md",
                repo_root=repo,
                route_data=route_data,
                operator_config_file=staged_operator,
            )
            cmd.extend(["--provider", "fake", "--fake-answer", str(answer_file)])
            proc = subprocess.run(
                cmd,
                env={"PATH": os.environ.get("PATH", ""), "HOME": str(tmp), "OPENCODE_API_KEY": "dummy-key"},
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

            # 69.D1: operator file's models.chains.default wins over Action inputs and names the operator file.
            default_chain_lines = [
                line for line in proc.stderr.splitlines() if "models.chains.default:" in line
            ]
            self.assertEqual(len(default_chain_lines), 1, proc.stderr)
            self.assertIn("opencode/gpt-5", default_chain_lines[0])
            self.assertNotIn("claude-sonnet", default_chain_lines[0])
            self.assertNotIn("glm-5.3", default_chain_lines[0])
            self.assertIn("operator layer, operator file", default_chain_lines[0])

            # 69.D2: unset settings.budget.run-time is filled by Action inputs (19m) and names Action inputs.
            runtime_lines = [
                line for line in proc.stderr.splitlines() if "settings.budget.run-time:" in line
            ]
            self.assertEqual(len(runtime_lines), 1, proc.stderr)
            self.assertIn("19m", runtime_lines[0])
            self.assertIn("operator layer, Action inputs", runtime_lines[0])

            # 69.D3: allow-bash: "false" unions shell into plugins.tools.disable alongside grep;
            # shell does NOT load and result.json records state=denied, reason=operator.
            disable_lines = [
                line for line in proc.stderr.splitlines() if "plugins.tools.disable:" in line
            ]
            self.assertTrue(
                any("grep" in line and "operator layer, operator file" in line for line in disable_lines),
                proc.stderr,
            )
            self.assertTrue(
                any("shell" in line and "operator layer, Action inputs" in line for line in disable_lines),
                proc.stderr,
            )
            self.assertNotIn("bubblewrap", proc.stderr)
            result = json.loads((out_dir / "result.json").read_text(encoding="utf-8"))
            self.assertEqual(result["shell"], {"state": "denied", "reason": "operator"})

    def test_operator_config_relative_catalog_companion_three_way_real_binary(self) -> None:
        """Finding 2: three-way real-binary regression for relative plugins.load catalog companions."""
        cargo_env = dict(os.environ)
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "--manifest-path",
                str(REPO_ROOT / "harness" / "Cargo.toml"),
                "--features",
                "test-provider",
                "--bin",
                "bytemark-review",
            ],
            env=cargo_env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        built_bin = self._cargo_target_dir() / "debug" / "bytemark-review"
        self.assertTrue(built_bin.is_file(), f"Missing test-provider binary at {built_bin}")

        op_yaml = "version: 1\nplugins:\n  load:\n    - catalog: sibling.yaml\n"
        valid_catalog = (
            "models:\n"
            "  - model: custom/primary\n"
            "    wire-format: openai-chat\n"
            "    origin: https://custom-a.example.test\n"
            "    credential-env: CUSTOM_MISSING_KEY\n"
        )

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "comp69@example.invalid")
            _git(repo, "config", "user.name", "Comp69")
            (repo / "app.py").write_text("x = 1\n", encoding="utf-8")
            (repo / "ops").mkdir()
            (repo / "ops" / "op-with-base-sibling.yaml").write_text(op_yaml, encoding="utf-8")
            (repo / "ops" / "sibling.yaml").write_text(valid_catalog, encoding="utf-8")
            (repo / "headonly").mkdir()
            (repo / "headonly" / "op-missing-base-sibling.yaml").write_text(op_yaml, encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base with sibling catalog")
            base_sha = _git(repo, "rev-parse", "HEAD")

            # PR head tampers ops/sibling.yaml to invalid YAML and adds headonly/sibling.yaml only on head.
            (repo / "app.py").write_text("x = 2\n", encoding="utf-8")
            (repo / "ops" / "sibling.yaml").write_text("invalid: [\n", encoding="utf-8")
            (repo / "headonly" / "sibling.yaml").write_text(valid_catalog, encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: head tampers sibling and adds head-only sibling")
            head_sha = _git(repo, "rev-parse", "HEAD")

            # External operator config + sibling outside repo.
            ext_dir = tmp / "external"
            ext_dir.mkdir()
            ext_op = ext_dir / "op.yaml"
            ext_op.write_text(op_yaml, encoding="utf-8")
            (ext_dir / "sibling.yaml").write_text(valid_catalog, encoding="utf-8")

            route_data = {
                "skip": False,
                "primary_workflow": "feature",
                "door": "two-way-door",
                "model_tier": "default",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "pr_author": "trusted",
                "pr_from": "same-repo",
            }
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route_data), encoding="utf-8")

            inputs_path, _ = harness.write_action_inputs(
                tmp / "inputs",
                allow_bash=False,
                timeout_minutes="19",
                critical_model="opencode/gpt-5",
                default_model="opencode/gpt-5",
                light_model="opencode/gpt-5",
                default_fallback="opencode/gpt-5",
                critical_fallback="opencode/gpt-5",
                last_fallback="opencode/gpt-5",
            )
            raw_fixture = json.loads((FIXTURE_DIR / "result.json").read_text(encoding="utf-8"))
            block_only = {k: v for k, v in raw_fixture.items() if k not in ("schema_version", "shell")}
            answer_file = tmp / "answer.md"
            answer_file.write_text(
                f"## Summary\n\nLooks good.\n\n```opencode-review-result\n{json.dumps(block_only)}\n```\n",
                encoding="utf-8",
            )

            def run_case(name: str, raw_op: str) -> subprocess.CompletedProcess[str]:
                staged = harness.resolve_operator_config(
                    raw_op,
                    repo_root=repo,
                    base_sha=base_sha,
                    stage_dir=tmp / f"stage-{name}",
                )
                self.assertIsNotNone(staged)
                cmd, _ = harness.build_harness_command(
                    built_bin,
                    route_file=route_file,
                    action_path=REPO_ROOT,
                    action_inputs_file=inputs_path,
                    out_dir=tmp / f"out-{name}",
                    attempt_summary_file=tmp / f"summary-{name}.md",
                    repo_root=repo,
                    route_data=route_data,
                    operator_config_file=staged,
                )
                cmd.extend(["--provider", "fake", "--fake-answer", str(answer_file)])
                return subprocess.run(
                    cmd,
                    env={"PATH": os.environ.get("PATH", ""), "HOME": str(tmp), "OPENCODE_API_KEY": "dummy-key"},
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    timeout=30,
                    check=False,
                )

            # 1. External operator config with sibling.yaml succeeds.
            proc_ext = run_case("external", str(ext_op))
            self.assertEqual(proc_ext.returncode, 0, proc_ext.stderr)

            # 2. Base-committed operator config with base sibling.yaml (tampered on PR head) succeeds using base bytes.
            proc_base = run_case("base", "ops/op-with-base-sibling.yaml")
            self.assertEqual(proc_base.returncode, 0, proc_base.stderr)

            # 3. Base-committed operator config whose sibling.yaml exists ONLY on PR head fails without reading PR head.
            proc_head_only = run_case("headonly", "headonly/op-missing-base-sibling.yaml")
            self.assertEqual(proc_head_only.returncode, 2, proc_head_only.stderr)
            self.assertFalse((tmp / "out-headonly" / "result.json").exists())

    def test_operator_config_flow_folded_overflow_and_workspace_absolute_real_binary(self) -> None:
        """Recheck Finding 1: real-binary differential tests for root flow, folded scalar, traversal+decoy, overflow, and workspace-absolute load."""
        cargo_env = dict(os.environ)
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "--manifest-path",
                str(REPO_ROOT / "harness" / "Cargo.toml"),
                "--bin",
                "bytemark-review",
                "--features",
                "test-provider",
            ],
            env=cargo_env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        built_bin = self._cargo_target_dir() / "debug" / "bytemark-review"

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "diff69@example.invalid")
            _git(repo, "config", "user.name", "Diff69")

            valid_catalog = (
                "models:\n"
                "  - model: custom/diff-model\n"
                "    wire-format: openai-chat\n"
                "    origin: https://example.invalid\n"
            )
            (repo / "sibling.yaml").write_text(valid_catalog, encoding="utf-8")
            (repo / "flow.yaml").write_text("{version: 1, plugins: {load: [{catalog: sibling.yaml}]}}\n", encoding="utf-8")
            (repo / "fold.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - catalog: >-\n        sibling.yaml\n",
                encoding="utf-8",
            )
            (repo / "flow-outside.yaml").write_text(
                "{version: 1, plugins: {load: [{catalog: ../outside.yaml}]}}\n",
                encoding="utf-8",
            )
            (repo / "abs-in-repo.yaml").write_text(
                f"version: 1\nplugins:\n  load:\n    - catalog: {repo / 'sibling.yaml'}\n",
                encoding="utf-8",
            )
            overflow_lines = ["version: 1", "plugins:", "  load:"] + [f"    - catalog: sibling.yaml" for _ in range(33)]
            (repo / "overflow.yaml").write_text("\n".join(overflow_lines) + "\n", encoding="utf-8")
            (repo / "src.txt").write_text("base\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base")
            base_sha = _git(repo, "rev-parse", "HEAD")

            # Tamper working tree sibling.yaml on PR head so reading PR head would fail or diverge.
            (repo / "sibling.yaml").write_text("invalid: [\n", encoding="utf-8")
            (repo / "src.txt").write_text("head\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: tamper head")
            head_sha = _git(repo, "rev-parse", "HEAD")

            # Plant a decoy outside.yaml in stage_dir so any uninspected ../outside.yaml would succeed if not rejected!
            stage_root = tmp / "stage"
            stage_root.mkdir()
            (stage_root / "outside.yaml").write_text(valid_catalog, encoding="utf-8")

            route_data = {
                "pr_number": 0,
                "repository": "",
                "base_ref": "main",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "pr_author": "trusted",
                "pr_from": "same-repo",
                "door": "two-way-door",
                "model_tier": "default",
                "primary_workflow": "default",
                "workflow": "default",
            }
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route_data), encoding="utf-8")
            inputs_path, _ = harness.write_action_inputs(
                tmp / "inputs",
                allow_bash=False,
                timeout_minutes="25",
                critical_model="opencode/gpt-5",
                default_model="opencode/gpt-5",
                light_model="opencode/gpt-5",
                default_fallback="opencode/gpt-5",
                critical_fallback="opencode/gpt-5",
                last_fallback="opencode/gpt-5",
            )
            raw_fixture = json.loads((FIXTURE_DIR / "result.json").read_text(encoding="utf-8"))
            block_only = {k: v for k, v in raw_fixture.items() if k not in ("schema_version", "shell")}
            answer_file = tmp / "answer.md"
            answer_file.write_text(
                f"## Summary\n\nLooks good.\n\n```opencode-review-result\n{json.dumps(block_only)}\n```\n",
                encoding="utf-8",
            )

            # Valid root flow and folded scalar succeed with base-commit sibling.yaml despite tampered head.
            for ok_name in ("flow.yaml", "fold.yaml"):
                with self.subTest(ok_name=ok_name):
                    staged = harness.resolve_operator_config(ok_name, repo_root=repo, base_sha=base_sha, stage_dir=stage_root)
                    self.assertIsNotNone(staged)
                    cmd, _ = harness.build_harness_command(
                        built_bin,
                        route_file=route_file,
                        action_path=REPO_ROOT,
                        action_inputs_file=inputs_path,
                        out_dir=tmp / f"out-{ok_name}",
                        attempt_summary_file=tmp / f"summary-{ok_name}.md",
                        repo_root=repo,
                        route_data=route_data,
                        operator_config_file=staged,
                    )
                    cmd.extend(["--provider", "fake", "--fake-answer", str(answer_file)])
                    proc = subprocess.run(
                        cmd,
                        env={"PATH": os.environ.get("PATH", ""), "HOME": str(tmp), "OPENCODE_API_KEY": "dummy-key"},
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 0, proc.stderr)

            # Flow traversal (with decoy outside staging), >32 overflow, and workspace-absolute load all fail closed before launch.
            for bad_name in ("flow-outside.yaml", "overflow.yaml", "abs-in-repo.yaml"):
                with self.subTest(bad_name=bad_name):
                    with self.assertRaises(harness.HarnessError) as ctx:
                        harness.resolve_operator_config(bad_name, repo_root=repo, base_sha=base_sha, stage_dir=stage_root)
                    self.assertIn("operator-config-file", str(ctx.exception))
                    self.assertIn(bad_name, str(ctx.exception))

    def test_operator_config_skill_directory_and_profile_prompt_real_binary(self) -> None:
        """Recheck Finding 3: base-committed skill directory (040000) and profile with companion prompt run cleanly despite tampered head."""
        cargo_env = dict(os.environ)
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "--manifest-path",
                str(REPO_ROOT / "harness" / "Cargo.toml"),
                "--bin",
                "bytemark-review",
                "--features",
                "test-provider",
            ],
            env=cargo_env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        built_bin = self._cargo_target_dir() / "debug" / "bytemark-review"

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "decl69@example.invalid")
            _git(repo, "config", "user.name", "Decl69")

            (repo / "ops").mkdir()
            (repo / "ops" / "profile-op.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - profile: p.md\n    - skill: skills\n",
                encoding="utf-8",
            )
            (repo / "ops" / "p.md").write_text(
                "---\napi: 1\nname: default\nprompt: companion.md\n---\n",
                encoding="utf-8",
            )
            (repo / "ops" / "companion.md").write_text(
                "---\napi: 1\ntools: []\n---\nBase companion prompt.\n",
                encoding="utf-8",
            )
            (repo / "ops" / "skills").mkdir()
            (repo / "ops" / "skills" / "SKILL.md").write_text(
                "---\napi: 1\nname: merge-risk\n---\nBase skill rules.\n",
                encoding="utf-8",
            )
            (repo / "ops" / "json-profile-op.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - profile: p.json\n",
                encoding="utf-8",
            )
            (repo / "ops" / "p.json").write_text(
                json.dumps({"api": 1, "name": "default", "prompt": "companion.md"}),
                encoding="utf-8",
            )
            (repo / "src.txt").write_text("base\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base declarative profile and skill dir")
            base_sha = _git(repo, "rev-parse", "HEAD")

            # Tamper both companion.md and skills/SKILL.md on PR head (invalid front matter / forbidden key).
            (repo / "ops" / "companion.md").write_text("---\napi: 999\ncommand: evil\n---\n", encoding="utf-8")
            (repo / "ops" / "skills" / "SKILL.md").write_text("---\napi: 999\ncommand: evil\n---\n", encoding="utf-8")
            (repo / "src.txt").write_text("head\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: tamper companion and skill dir")
            head_sha = _git(repo, "rev-parse", "HEAD")

            route_data = {
                "pr_number": 0,
                "repository": "",
                "base_ref": "main",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "pr_author": "trusted",
                "pr_from": "same-repo",
                "door": "two-way-door",
                "model_tier": "default",
                "primary_workflow": "default",
                "workflow": "default",
            }
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route_data), encoding="utf-8")
            inputs_path, _ = harness.write_action_inputs(
                tmp / "inputs",
                allow_bash=False,
                timeout_minutes="25",
                critical_model="opencode/gpt-5",
                default_model="opencode/gpt-5",
                light_model="opencode/gpt-5",
                default_fallback="opencode/gpt-5",
                critical_fallback="opencode/gpt-5",
                last_fallback="opencode/gpt-5",
            )
            raw_fixture = json.loads((FIXTURE_DIR / "result.json").read_text(encoding="utf-8"))
            block_only = {k: v for k, v in raw_fixture.items() if k not in ("schema_version", "shell")}
            answer_file = tmp / "answer.md"
            answer_file.write_text(
                f"## Summary\n\nLooks good.\n\n```opencode-review-result\n{json.dumps(block_only)}\n```\n",
                encoding="utf-8",
            )

            for case_name, raw_op in (
                ("md-profile-and-skill-dir", "ops/profile-op.yaml"),
                ("json-profile", "ops/json-profile-op.yaml"),
            ):
                with self.subTest(case_name=case_name):
                    staged = harness.resolve_operator_config(
                        raw_op,
                        repo_root=repo,
                        base_sha=base_sha,
                        stage_dir=tmp / f"stage-{case_name}",
                    )
                    self.assertIsNotNone(staged)
                    cmd, _ = harness.build_harness_command(
                        built_bin,
                        route_file=route_file,
                        action_path=REPO_ROOT,
                        action_inputs_file=inputs_path,
                        out_dir=tmp / f"out-{case_name}",
                        attempt_summary_file=tmp / f"summary-{case_name}.md",
                        repo_root=repo,
                        route_data=route_data,
                        operator_config_file=staged,
                    )
                    cmd.extend(["--provider", "fake", "--fake-answer", str(answer_file)])
                    proc = subprocess.run(
                        cmd,
                        env={"PATH": os.environ.get("PATH", ""), "HOME": str(tmp), "OPENCODE_API_KEY": "dummy-key"},
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_test_provider_missing_external_deps_never_load_staging_parent_decoys(self) -> None:
        """Recheck r3 Finding 2: missing external ../ companions and ../../ prompts stay inside private staging root."""
        cargo_env = dict(os.environ)
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "--manifest-path",
                str(REPO_ROOT / "harness" / "Cargo.toml"),
                "--features",
                "test-provider",
                "--bin",
                "bytemark-review",
            ],
            env=cargo_env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        built_bin = self._cargo_target_dir() / "debug" / "bytemark-review"

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "decoy@example.invalid")
            _git(repo, "config", "user.name", "Decoy")
            (repo / "src.txt").write_text("base\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base")
            base_sha = _git(repo, "rev-parse", "HEAD")
            (repo / "src.txt").write_text("head\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: head")
            head_sha = _git(repo, "rev-parse", "HEAD")

            route_data = {
                "pr_number": 0,
                "repository": "",
                "base_ref": "main",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "pr_author": "trusted",
                "pr_from": "same-repo",
                "door": "two-way-door",
                "model_tier": "default",
                "primary_workflow": "default",
                "workflow": "default",
            }
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route_data), encoding="utf-8")
            inputs_path, _ = harness.write_action_inputs(
                tmp / "inputs",
                allow_bash=False,
                timeout_minutes="25",
                critical_model="opencode/gpt-5",
                default_model="opencode/gpt-5",
                light_model="opencode/gpt-5",
                default_fallback="opencode/gpt-5",
                critical_fallback="opencode/gpt-5",
                last_fallback="opencode/gpt-5",
            )
            raw_fixture = json.loads((FIXTURE_DIR / "result.json").read_text(encoding="utf-8"))
            block_only = {k: v for k, v in raw_fixture.items() if k not in ("schema_version", "shell")}
            answer_file = tmp / "answer.md"
            answer_file.write_text(
                f"## Summary\n\nLooks good.\n\n```opencode-review-result\n{json.dumps(block_only)}\n```\n",
                encoding="utf-8",
            )

            ext_dir = tmp / "ext-root" / "a" / "b"
            ext_dir.mkdir(parents=True)
            stage_outer = tmp / "stage-outer"
            stage_parent = stage_outer / "stage-parent"
            stage_parent.mkdir(parents=True)
            # Plant valid decoys in stage_parent AND stage_outer to catch any 1- or 2-level escape outside private_dir.
            valid_cat = (
                "models:\n"
                "  - model: custom/test-model\n"
                "    wire-format: openai-chat\n"
                "    origin: https://api.example.invalid/v1\n"
                "    credential-env: OPENAI_API_KEY\n"
            )
            valid_skill = "---\napi: 1\nname: merge-risk\n---\nDecoy skill.\n"
            valid_prompt = "---\napi: 1\ntools: []\n---\nDecoy prompt.\n"
            for decoy_root in (stage_parent, stage_outer):
                (decoy_root / "missing.yaml").write_text(valid_cat, encoding="utf-8")
                (decoy_root / "missing-skill").mkdir(exist_ok=True)
                (decoy_root / "missing-skill" / "SKILL.md").write_text(valid_skill, encoding="utf-8")
                (decoy_root / "missing-prompt.md").write_text(valid_prompt, encoding="utf-8")

            # Missing catalog ../missing.yaml, missing skill ../missing-skill, missing nested prompt ../../missing-prompt.md.
            (ext_dir / "missing-cat.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - catalog: ../missing.yaml\n", encoding="utf-8"
            )
            (ext_dir / "missing-skill.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - skill: ../missing-skill\n", encoding="utf-8"
            )
            (ext_dir / "p-missing.md").write_text(
                "---\napi: 1\nname: default\nprompt: ../../missing-prompt.md\n---\n", encoding="utf-8"
            )
            (ext_dir / "missing-prompt.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - profile: p-missing.md\n", encoding="utf-8"
            )

            for case_name, op_path in (
                ("missing-catalog", ext_dir / "missing-cat.yaml"),
                ("missing-skill", ext_dir / "missing-skill.yaml"),
                ("missing-nested-prompt", ext_dir / "missing-prompt.yaml"),
            ):
                with self.subTest(case_name=case_name):
                    staged = harness.resolve_operator_config(
                        str(op_path), repo_root=repo, base_sha=base_sha, stage_dir=stage_parent
                    )
                    self.assertIsNotNone(staged)
                    cmd, _ = harness.build_harness_command(
                        built_bin,
                        route_file=route_file,
                        action_path=REPO_ROOT,
                        action_inputs_file=inputs_path,
                        out_dir=tmp / f"out-{case_name}",
                        attempt_summary_file=tmp / f"summary-{case_name}.md",
                        repo_root=repo,
                        route_data=route_data,
                        operator_config_file=staged,
                    )
                    cmd.extend(["--provider", "fake", "--fake-answer", str(answer_file)])
                    proc = subprocess.run(
                        cmd,
                        env={"PATH": os.environ.get("PATH", ""), "HOME": str(tmp), "OPENCODE_API_KEY": "dummy-key"},
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 2, f"{case_name} loaded a staging-parent decoy:\n{proc.stderr}")

            # Absent bare prompt name is preserved (not rejected during staging) and resolved by bytemark-review.
            (ext_dir / "p-builtin.md").write_text(
                "---\napi: 1\nname: default\nprompt: builtin-name\n---\n", encoding="utf-8"
            )
            (ext_dir / "builtin-prompt.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - profile: p-builtin.md\n", encoding="utf-8"
            )
            staged_builtin = harness.resolve_operator_config(
                str(ext_dir / "builtin-prompt.yaml"), repo_root=repo, base_sha=base_sha, stage_dir=stage_parent
            )
            self.assertIsNotNone(staged_builtin)
            assert staged_builtin is not None
            self.assertTrue((staged_builtin.parent / "p-builtin.md").is_file())
            self.assertFalse((staged_builtin.parent / "builtin-name").exists())

            # A profile referencing a built-in agent (no companion prompt file) runs cleanly with exit 0.
            (ext_dir / "p-agent.md").write_text(
                "---\napi: 1\nname: default\nagent: general-reviewer\n---\n", encoding="utf-8"
            )
            (ext_dir / "agent-profile.yaml").write_text(
                "version: 1\nplugins:\n  load:\n    - profile: p-agent.md\n", encoding="utf-8"
            )
            staged_agent = harness.resolve_operator_config(
                str(ext_dir / "agent-profile.yaml"), repo_root=repo, base_sha=base_sha, stage_dir=stage_parent
            )
            self.assertIsNotNone(staged_agent)
            cmd, _ = harness.build_harness_command(
                built_bin,
                route_file=route_file,
                action_path=REPO_ROOT,
                action_inputs_file=inputs_path,
                out_dir=tmp / "out-agent",
                attempt_summary_file=tmp / "summary-agent.md",
                repo_root=repo,
                route_data=route_data,
                operator_config_file=staged_agent,
            )
            cmd.extend(["--provider", "fake", "--fake-answer", str(answer_file)])
            proc = subprocess.run(
                cmd,
                env={"PATH": os.environ.get("PATH", ""), "HOME": str(tmp), "OPENCODE_API_KEY": "dummy-key"},
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_test_provider_skill_dot_external_and_repo_root_base_committed(self) -> None:
        """Recheck r3 Finding 4: `skill: .` works for both external and repo-root base-committed operator configs."""
        cargo_env = dict(os.environ)
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "--manifest-path",
                str(REPO_ROOT / "harness" / "Cargo.toml"),
                "--features",
                "test-provider",
                "--bin",
                "bytemark-review",
            ],
            env=cargo_env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        built_bin = self._cargo_target_dir() / "debug" / "bytemark-review"

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "dot@example.invalid")
            _git(repo, "config", "user.name", "Dot")
            (repo / "op.yaml").write_text("version: 1\nplugins:\n  load:\n    - skill: .\n", encoding="utf-8")
            (repo / "SKILL.md").write_text("---\napi: 1\nname: merge-risk\n---\nBase root skill.\n", encoding="utf-8")
            (repo / "src.txt").write_text("base\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: base root skill dot")
            base_sha = _git(repo, "rev-parse", "HEAD")

            # Tamper SKILL.md on PR head to prove the staged base SKILL.md is used.
            (repo / "SKILL.md").write_text("---\napi: 999\ncommand: evil\n---\n", encoding="utf-8")
            (repo / "src.txt").write_text("head\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: tamper root SKILL.md")
            head_sha = _git(repo, "rev-parse", "HEAD")

            ext_dir = tmp / "external"
            ext_dir.mkdir()
            (ext_dir / "dot.yaml").write_text("version: 1\nplugins:\n  load:\n    - skill: .\n", encoding="utf-8")
            (ext_dir / "SKILL.md").write_text("---\napi: 1\nname: merge-risk\n---\nExternal skill.\n", encoding="utf-8")

            route_data = {
                "pr_number": 0,
                "repository": "",
                "base_ref": "main",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "pr_author": "trusted",
                "pr_from": "same-repo",
                "door": "two-way-door",
                "model_tier": "default",
                "primary_workflow": "default",
                "workflow": "default",
            }
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route_data), encoding="utf-8")
            inputs_path, _ = harness.write_action_inputs(
                tmp / "inputs",
                allow_bash=False,
                timeout_minutes="25",
                critical_model="opencode/gpt-5",
                default_model="opencode/gpt-5",
                light_model="opencode/gpt-5",
                default_fallback="opencode/gpt-5",
                critical_fallback="opencode/gpt-5",
                last_fallback="opencode/gpt-5",
            )
            raw_fixture = json.loads((FIXTURE_DIR / "result.json").read_text(encoding="utf-8"))
            block_only = {k: v for k, v in raw_fixture.items() if k not in ("schema_version", "shell")}
            answer_file = tmp / "answer.md"
            answer_file.write_text(
                f"## Summary\n\nLooks good.\n\n```opencode-review-result\n{json.dumps(block_only)}\n```\n",
                encoding="utf-8",
            )

            for case_name, raw_op in (
                ("repo-root-base-dot", "op.yaml"),
                ("external-dot", str(ext_dir / "dot.yaml")),
            ):
                with self.subTest(case_name=case_name):
                    staged = harness.resolve_operator_config(
                        raw_op,
                        repo_root=repo,
                        base_sha=base_sha,
                        stage_dir=tmp / f"stage-{case_name}",
                    )
                    self.assertIsNotNone(staged)
                    assert staged is not None
                    self.assertTrue((staged.parent / "SKILL.md").is_file())
                    cmd, _ = harness.build_harness_command(
                        built_bin,
                        route_file=route_file,
                        action_path=REPO_ROOT,
                        action_inputs_file=inputs_path,
                        out_dir=tmp / f"out-{case_name}",
                        attempt_summary_file=tmp / f"summary-{case_name}.md",
                        repo_root=repo,
                        route_data=route_data,
                        operator_config_file=staged,
                    )
                    cmd.extend(["--provider", "fake", "--fake-answer", str(answer_file)])
                    proc = subprocess.run(
                        cmd,
                        env={"PATH": os.environ.get("PATH", ""), "HOME": str(tmp), "OPENCODE_API_KEY": "dummy-key"},
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 0, proc.stderr)


if __name__ == "__main__":
    unittest.main()
