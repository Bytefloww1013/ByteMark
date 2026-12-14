"""Tests for issue #68: harness engine, FF-0002-5, contract tests, warnings, routing, and bwrap."""

from __future__ import annotations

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
import unittest
from contextlib import redirect_stderr
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import jsonschema
import yaml

from bytemark import collect_logs, harness, post_review, prepare_config, route, run_opencode, sandbox
from tests.test_action_wiring import eval_if, interpolate
from tests.test_run_and_post import SAMPLE_ROUTE

REPO_ROOT = Path(__file__).resolve().parent.parent
ACTION_YML = REPO_ROOT / "action.yml"
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "harness"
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


def _write_exec(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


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
    _write_exec(repo / "harness" / "build.sh", "#!/usr/bin/env bash\necho decoy-build\n")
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


def _make_recording_release_server(
    assets: dict[str, bytes],
) -> tuple[http.server.ThreadingHTTPServer, list[str]]:
    requested: list[str] = []
    lock = threading.Lock()

    class _Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            with lock:
                requested.append(self.path)
            payload = assets.get(self.path)
            if payload is None:
                self.send_response(404)
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, requested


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
    _write_exec(bin_dir / "gh", gh_body)

    for forbidden in ("opencode", "npm", "cargo", "rustc"):
        trap = (
            f"#!{sys.executable}\n"
            "import sys\n"
            f"with open({str(forbidden_log)!r}, 'a', encoding='utf-8') as fh:\n"
            f"    fh.write({forbidden!r} + ' ' + ' '.join(sys.argv[1:]) + '\\n')\n"
            f"sys.stderr.write('FORBIDDEN TOOL INVOKED: {forbidden}\\n')\n"
            "raise SystemExit(99)\n"
        )
        _write_exec(bin_dir / forbidden, trap)

    return {"reviews": reviews_log, "statuses": statuses_log, "forbidden": forbidden_log}


def _make_stub_harness_binary(
    launch_log: Path,
    *,
    exit_code: int = 0,
    stderr_lines: list[str] | None = None,
    shell_state: dict[str, str] | None = None,
    harmless_cargo_comment: bool = False,
) -> bytes:
    """Create an executable stub harness binary that records its launches and writes sink outputs."""
    shell_obj = shell_state or {"state": "on"}
    extra_stderr = "".join(f"sys.stderr.write({line!r} + '\\n')\n" for line in (stderr_lines or []))
    comment = "# Harmless mention of cargo in comment only.\n" if harmless_cargo_comment else ""
    body = (
        f"#!{sys.executable}\n"
        f"{comment}"
        "import json, pathlib, sys\n"
        f"with open({str(launch_log)!r}, 'a', encoding='utf-8') as fh:\n"
        "    fh.write(json.dumps(sys.argv) + '\\n')\n"
        f"{extra_stderr}"
        "args = sys.argv[1:]\n"
        "if '--attempt-summary' in args:\n"
        "    summary_path = pathlib.Path(args[args.index('--attempt-summary') + 1])\n"
        "    summary_path.write_text('| Attempt | Model | Status |\\n| --- | --- | --- |\\n| 1 | stub/model | ok |\\n', encoding='utf-8')\n"
        f"if {exit_code} != 0:\n"
        f"    raise SystemExit({exit_code})\n"
        "out_dir = pathlib.Path(args[args.index('--out-dir') + 1])\n"
        "out_dir.mkdir(parents=True, exist_ok=True)\n"
        f"result = json.loads({(FIXTURE_DIR / 'result.json').read_text(encoding='utf-8')!r})\n"
        f"result['shell'] = {shell_obj!r}\n"
        "(out_dir / 'result.json').write_text(json.dumps(result), encoding='utf-8')\n"
        f"(out_dir / 'review-body.md').write_text({(FIXTURE_DIR / 'review-body.md').read_text(encoding='utf-8')!r}, encoding='utf-8')\n"
    )
    return body.encode("utf-8")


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
) -> list[str]:
    """Validate every execve/execveat recorded for one step against the reviewed FF-0002-5 allowlist."""
    violations: list[str] = []
    action_str = str(action_path)
    repo_str = str(repo)
    temp_str = str(runner_temp)
    bytemark_script = str(action_path / "scripts" / "bytemark.py")
    gh_stub = str(stub_bin / "gh")
    python_names = {"python3", "python", os.path.basename(sys.executable)}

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

        # Every shell step starts with bash executing the generated step script under runner_temp.
        if is_bash_exe(ev.path) and len(ev.argv) >= 2 and ev.argv[-1].startswith(temp_str):
            continue

        if step_id == "python-check":
            if is_python_exe(ev.path) and len(ev.argv) >= 3 and ev.argv[1] == "-I" and ev.argv[2] == "-c":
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
            if is_python_exe(ev.path) and len(ev.argv) >= 3 and ev.argv[1] == "-I" and ev.argv[2].startswith(f"{action_str}/skills/"):
                continue
        elif step_id == "engine-warnings":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "harness-warnings"):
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
            if is_python_exe(ev.path) and len(ev.argv) >= 3 and ev.argv[1] == "-I" and ev.argv[2].startswith(f"{action_str}/skills/"):
                continue
            if is_git_exe(ev.path) and len(ev.argv) >= 3 and ev.argv[1] == "-C":
                continue
        elif step_id == "harness-run":
            if is_python_exe(ev.path) and ev.argv[1:] == ("-I", bytemark_script, "harness-run"):
                continue
            # Allow the verified pinned asset under runner_temp/harness-run-*/bin/<asset> (and its shebang interpreter).
            if ev.path.startswith(temp_str) and os.path.basename(ev.path) == expected_asset:
                continue
            if is_python_exe(ev.path) and len(ev.argv) >= 2 and ev.argv[1].startswith(temp_str) and os.path.basename(ev.argv[1]) == expected_asset:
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
        "GITHUB_EVENT_PATH": str(event_file),
        "GITHUB_REPOSITORY": str((event_data.get("repository") or {}).get("full_name") or "o/r"),
        "GITHUB_STEP_SUMMARY": str(summary_file),
        **extra_env,
    }
    (runner_temp / "runner-home").mkdir(exist_ok=True)

    executed: list[str] = []
    skipped: list[str] = []
    step_events: dict[str, list[ExecEvent]] = {}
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
        self.assertEqual(self.action_doc["inputs"]["engine"]["default"], "opencode")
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
            stub_bytes = _make_stub_harness_binary(launch_log, harmless_cargo_comment=True)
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
            server, requested = _make_recording_release_server(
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

                stub_bytes = _make_stub_harness_binary(launch_log)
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

                server, requested = _make_recording_release_server(served)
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
            stub_bytes = _make_stub_harness_binary(launch_log)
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
            server, _ = _make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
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

            violations = _check_step_exec_allowlist(
                "harness-run",
                res["step_events"]["harness-run"],
                action_path=action_copy,
                repo=repo,
                stub_bin=stub_bin,
                runner_temp=runner_temp,
                expected_asset=asset_name,
            )
            self.assertTrue(any("cargo" in v for v in violations), msg=str(violations))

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

        # Invalid schema_version or shell objects are rejected cleanly.
        for bad_patch in (
            {"schema_version": 2},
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
        # Disjoint sets
        self.assertEqual(set(harness.SHARED_INPUTS) & set(harness.OPENCODE_ONLY_INPUTS), set())
        self.assertEqual(set(harness.SHARED_INPUTS) & set(harness.HARNESS_ONLY_INPUTS), set())
        self.assertEqual(set(harness.OPENCODE_ONLY_INPUTS) & set(harness.HARNESS_ONLY_INPUTS), set())
        # Defaults match action.yml exactly
        for name, (_, default_val) in harness.OPENCODE_ONLY_INPUTS.items():
            self.assertEqual(default_val, all_action_inputs[name]["default"], name)

        # Every OpenCode-only input is wired into the engine-warnings step env.
        warn_step = next(s for s in action_doc["runs"]["steps"] if s.get("id") == "engine-warnings")
        warn_env = warn_step["env"]
        for name, (env_var, _) in harness.OPENCODE_ONLY_INPUTS.items():
            self.assertEqual(warn_env.get(env_var), f"${{{{ inputs.{name} }}}}")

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
                "GITHUB_STEP_SUMMARY": str(summary),
                "INPUT_OPERATOR_CONFIG_FILE": ".github/operator-review.yaml",
            }
            with redirect_stderr(buf):
                warnings = harness.check_engine_input_warnings(
                    "opencode",
                    env=env,
                    harness_only={"operator-config-file": ("INPUT_OPERATOR_CONFIG_FILE", "")},
                )
            self.assertEqual(len(warnings), 1)
            self.assertIn("operator-config-file", buf.getvalue())
            self.assertIn("::warning::", buf.getvalue())
            self.assertIn("operator-config-file", summary.read_text(encoding="utf-8"))

    def test_invalid_engine_fails_cleanly(self) -> None:
        buf = io.StringIO()
        with redirect_stderr(buf):
            rc = harness.main_warnings(env={"ENGINE": "bogus"})
        self.assertEqual(rc, 1)
        self.assertIn("::error::", buf.getvalue())
        self.assertIn("bogus", buf.getvalue())

        with tempfile.TemporaryDirectory() as td:
            event_file = Path(td) / "event.json"
            event_file.write_text("{}", encoding="utf-8")
            buf2 = io.StringIO()
            with redirect_stderr(buf2):
                rc2 = route.main(
                    env={
                        "GITHUB_EVENT_PATH": str(event_file),
                        "ACTION_PATH": str(REPO_ROOT),
                        "ENGINE": "bogus",
                    }
                )
            self.assertEqual(rc2, 1)
            self.assertIn("bogus", buf2.getvalue())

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

            opencode_route = route.route_pr(str(event_file), str(REPO_ROOT), str(repo), env={**common_env, "ENGINE": "opencode"})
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
            stub_bytes = _make_stub_harness_binary(
                launch_log,
                exit_code=1,
                stderr_lines=[
                    f"bytemark-review: warning: failed with secret {secret_token}",
                    "fatal: provider unreachable",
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

            server, _ = _make_recording_release_server({f"/{tag}/{asset_name}": stub_bytes})
            try:
                buf = io.StringIO()
                with redirect_stderr(buf):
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


if __name__ == "__main__":
    unittest.main()
