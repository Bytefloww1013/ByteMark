#!/usr/bin/env python3
"""Probe ripgrep availability outside and inside the harness Rust shell sandbox.

Usage: python3 .github/scripts/probe_rg.py <path-to-bytemark-review>

The script prints the host PATH and the rg location it finds before provisioning. It then
checks `command -v rg` through the `bytemark-review` binary's shell tool, runs the Action's
`ensure-rg` path under `engine: harness`, and checks `command -v rg` inside the shell tool
again. It records each result in the job log and step summary. It exits 1 when the Rust
sandbox cannot run the command or when rg is missing inside it.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ACTION_ROOT = Path(__file__).resolve().parents[2]
if str(ACTION_ROOT) not in sys.path:
    sys.path.insert(0, str(ACTION_ROOT))

from bytemark import common, sandbox  # noqa: E402

FINAL_ANSWER = (
    "## Summary\nChecked.\n\n```opencode-review-result\n"
    '{"merge_risk": 1, "findings": []}\n```\n'
)
PROBE_COMMAND = (
    "command -v rg || echo 'command -v rg -> not found'; "
    "if command -v rg >/dev/null 2>&1; then rg --version | head -n 1; fi"
)
RG_ERROR = (
    "ripgrep (rg) is required for engine: harness and could not be installed automatically. "
    "Install ripgrep on the runner or use a GitHub-hosted Ubuntu runner."
)
INSIDE_ERROR = (
    "ripgrep (rg) is not visible inside the harness shell sandbox; "
    "engine: harness would report grep unavailable."
)


def _write_summary(env: dict[str, str], lines: list[str]) -> None:
    path = env.get("GITHUB_STEP_SUMMARY", "")
    if not path:
        return
    try:
        with open(path, "a", encoding="utf-8") as fh:
            fh.write("\n".join(lines) + "\n")
    except OSError:
        pass  # quiet-ok: the job log already has the probe output


def _git(repo: Path, env: dict[str, str], *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(repo), *args],
        env=env,
        capture_output=True,
        text=True,
        check=False,
        timeout=60,
    )
    if result.returncode != 0:
        detail = common.format_stderr_detail(result.stderr) or f"exit {result.returncode}"
        raise RuntimeError(f"git {' '.join(args[:2])} failed{detail}")
    return result.stdout.strip()


def _make_repo(root: Path, env: dict[str, str]) -> tuple[Path, str]:
    repo = root / "repo"
    repo.mkdir()
    git_env = {
        "PATH": env.get("PATH", "/usr/bin:/bin"),
        "HOME": str(root / "git-home"),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_AUTHOR_NAME": "probe",
        "GIT_AUTHOR_EMAIL": "probe@example.invalid",
        "GIT_COMMITTER_NAME": "probe",
        "GIT_COMMITTER_EMAIL": "probe@example.invalid",
    }
    os.makedirs(git_env["HOME"], exist_ok=True)
    _git(repo, git_env, "init", "-q", "-b", "main")
    (repo / "README.md").write_text("rg probe\n", encoding="utf-8")
    _git(repo, git_env, "add", "README.md")
    _git(repo, git_env, "commit", "-q", "-m", "probe")
    return repo, _git(repo, git_env, "rev-parse", "HEAD")


def _version_line(rg: str, env: dict[str, str]) -> str:
    try:
        result = subprocess.run(
            [rg, "--version"],
            env=env,
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )
    except (OSError, subprocess.TimeoutExpired):
        return ""
    output = result.stdout.strip() or result.stderr.strip()
    return output.splitlines()[0] if output else ""


def _run_inside_probe(
    binary: Path, root: Path, repo: Path, head: str, env: dict[str, str]
) -> tuple[dict[str, str] | None, int, str, str]:
    root.mkdir(parents=True, exist_ok=True)
    script_path = root / "script.json"
    script = {
        "turns": [
            {
                "tool_calls": [
                    {
                        "id": "probe-rg",
                        "tool": "shell",
                        "arguments": json.dumps({"command": PROBE_COMMAND}),
                    }
                ]
            },
            {"text": FINAL_ANSWER},
        ]
    }
    script_path.write_text(json.dumps(script), encoding="utf-8")
    events_path = root / "events.jsonl"
    run_env = dict(env)
    run_env["HOME"] = str(root / "home")
    run_env["RUNNER_TEMP"] = str(root / "runner-temp")
    os.makedirs(run_env["HOME"], exist_ok=True)
    os.makedirs(run_env["RUNNER_TEMP"], exist_ok=True)
    command = [
        str(binary),
        "--out-dir",
        str(root / "out"),
        "--provider",
        "fake",
        "--fake-script",
        str(script_path),
        "--fake-events",
        str(events_path),
        "--repo",
        str(repo),
        "--base",
        head,
        "--head",
        head,
    ]
    try:
        result = subprocess.run(
            command,
            cwd=str(root),
            env=run_env,
            capture_output=True,
            text=True,
            check=False,
            timeout=180,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return None, 1, f"cannot run the harness binary: {exc}", ""
    stderr_tail = result.stderr[-300:] if result.stderr else ""
    if result.returncode != 0:
        detail = common.format_stderr_detail(result.stderr)
        return (
            None,
            result.returncode,
            f"bytemark-review exited with {result.returncode}{detail}",
            stderr_tail,
        )
    if not events_path.is_file():
        return None, 1, "bytemark-review wrote no event log", stderr_tail
    for raw in events_path.read_text(encoding="utf-8").splitlines():
        if not raw.strip():
            continue
        try:
            event = json.loads(raw)
        except json.JSONDecodeError:
            continue
        if event.get("event") == "tool_result" and event.get("call") == "probe-rg":
            return event, 0, "", stderr_tail
    return None, 1, "the harness shell tool returned no result", stderr_tail


def _inside_lines(event: dict[str, str]) -> list[str]:
    output = str(event.get("result", ""))
    return [line.strip() for line in output.splitlines() if line.strip()]


def probe(binary: Path, env: dict[str, str]) -> int:
    lines: list[str] = []
    binary_stderr = ""

    def emit(line: str) -> None:
        lines.append(line)
        print(line, flush=True)

    def fail(message: str) -> int:
        if binary_stderr:
            message = f"{message} (stderr tail: {binary_stderr})"
        line = f"::error::{common.escape_annotation(message)}"
        lines.append(line)
        print(line, file=sys.stderr, flush=True)
        _write_summary(env, lines)
        return 1

    emit(f"runner: {env.get('PROBE_OS', 'unknown')}")
    emit(f"path: {env.get('PATH', '')}")
    outside = shutil.which("rg", path=env.get("PATH", ""))
    emit(f"outside bwrap: command -v rg -> {outside or 'not found'}")
    if outside:
        version = _version_line(outside, env)
        emit(f"outside bwrap: rg --version -> {version or 'unavailable'}")
    else:
        for candidate in ("/usr/bin/rg", "/usr/local/bin/rg", "/bin/rg"):
            emit(f"outside bwrap: {candidate} exists={os.path.exists(candidate)}")

    provisioned = sandbox.provision(env)
    emit(f"bwrap provisioned: {provisioned}")

    with tempfile.TemporaryDirectory(prefix="bytemark-rg-probe-") as td:
        root = Path(td)
        try:
            repo, head = _make_repo(root, env)
        except (OSError, RuntimeError, subprocess.TimeoutExpired) as exc:
            return fail(f"cannot create the probe repository: {exc}")

        event, code, detail, binary_stderr = _run_inside_probe(binary, root / "before", repo, head, env)
        if event is None:
            emit(f"inside bwrap before ensure-rg: probe failed: {detail or f'exit {code}'}")
        elif event.get("status") != "ok":
            output = str(event.get("result", ""))
            emit(f"inside bwrap before ensure-rg: shell tool failed: {output[:300]}")
        else:
            before_lines = _inside_lines(event)
            if before_lines and before_lines[0].startswith("/"):
                emit(f"inside bwrap before ensure-rg: command -v rg -> {before_lines[0]}")
                if len(before_lines) > 1:
                    emit(f"inside bwrap before ensure-rg: rg --version -> {before_lines[1]}")
            elif before_lines:
                for line in before_lines:
                    emit(f"inside bwrap before ensure-rg: {line}")
            else:
                emit("inside bwrap before ensure-rg: no output")

        rg_path = sandbox.ensure_ripgrep(env)
        if rg_path is None:
            return fail(RG_ERROR)
        emit(f"outside bwrap after ensure-rg: command -v rg -> {rg_path}")
        emit(f"outside bwrap after ensure-rg: rg --version -> {_version_line(rg_path, env) or 'unavailable'}")

        event, code, detail, binary_stderr = _run_inside_probe(binary, root / "after", repo, head, env)
        if event is None:
            return fail(detail or f"the Rust sandbox probe failed with exit {code}")
        status = event.get("status")
        output = str(event.get("result", ""))
        if status != "ok":
            return fail(f"the harness shell tool failed inside the sandbox: {output[:300]}")
        raw_lines = _inside_lines(event)
        rg_inside = raw_lines[0] if raw_lines else ""
        if not rg_inside or not rg_inside.startswith("/"):
            for line in raw_lines:
                emit(f"inside bwrap: {line}")
            return fail(INSIDE_ERROR)
        emit(f"inside bwrap: command -v rg -> {rg_inside}")
        if len(raw_lines) > 1:
            emit(f"inside bwrap: rg --version -> {raw_lines[1]}")
    _write_summary(env, lines)
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", type=Path, help="path to a bytemark-review build with test-provider")
    args = parser.parse_args(argv)
    env = dict(os.environ)
    return probe(args.binary.resolve(), env)


if __name__ == "__main__":
    raise SystemExit(main())
