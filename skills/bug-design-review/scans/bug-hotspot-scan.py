#!/usr/bin/env python3
"""Bug hotspot scan: emits error paths, concurrency, state mutations, boundary ops, and high-churn files.

Self-contained stdlib Python scan run by ByteMark's harness. Prints compact NDJSON records.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys

TEST_DIR_RE = re.compile(r"(^|/)(tests?|__tests__|spec)/")
TEST_NAME_RE = re.compile(r"(\.test\.|\.spec\.|_test\.|test_[^/]+\.)")
NON_CODE_EXT_RE = re.compile(r"\.(md|txt|json|yaml|yml|lock)$")
HUNK_NEW_RE = re.compile(r"\+(\d+)")

HOTSPOT_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "error_path",
        re.compile(
            r"(catch|throw|except|panic!|unwrap\(|expect\(|err[ \t]*!=|"
            r"return[ \t]+(null|nil|None|undefined|false))"
        ),
    ),
    (
        "concurrency",
        re.compile(
            r"(async|await|Promise\.|setTimeout|setInterval|Mutex|RwLock|Lock|"
            r"go[ \t]+func|chan[ \t]|atomic\.|spawn)"
        ),
    ),
    (
        "state_mutation",
        re.compile(
            r"(DELETE[ \t]+FROM|UPDATE[ \t]+[A-Za-z_]|INSERT[ \t]+INTO|DROP[ \t]+TABLE|"
            r"ALTER[ \t]+TABLE|fs\.write|unlink|rm[ \t]+-rf)"
        ),
    ),
    (
        "boundary_op",
        re.compile(
            r"(<=|>=|slice\(|substring\(|substr\(|splice\(|indexOf|parseInt|JSON\.parse|eval\(|exec\()"
        ),
    ),
)

CHURN_THRESHOLD = 5
PER_FILE_REVLIST_LIMIT = 20


def emit_record(record: dict[str, object]) -> None:
    line = json.dumps(record, separators=(",", ":"), ensure_ascii=False).encode("utf-8", errors="replace").decode("utf-8")
    sys.stdout.write(line)
    sys.stdout.write("\n")


def run_git(repo: str, args: list[str]) -> str:
    proc = subprocess.run(
        ["git", "-C", repo, *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode != 0:
        err = proc.stderr.strip() or f"git {' '.join(args)} exited with status {proc.returncode}"
        sys.stderr.write(f"{err}\n")
        raise SystemExit(proc.returncode)
    return proc.stdout


def resolve_diff_range(repo: str, base: str) -> tuple[str, dict[str, object] | None]:
    """Resolve <base>...HEAD, or visibly fall back to HEAD~1..HEAD when base is missing."""
    check_base = subprocess.run(
        ["git", "-C", repo, "rev-parse", "--verify", base],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if check_base.returncode == 0:
        return f"{base}...HEAD", None

    check_prev = subprocess.run(
        ["git", "-C", repo, "rev-parse", "--verify", "HEAD~1"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if check_prev.returncode == 0:
        return (
            "HEAD~1..HEAD",
            {
                "kind": "base_fallback",
                "requested_base": base,
                "range": "HEAD~1..HEAD",
                "reason": f"Base ref '{base}' did not resolve; scanned HEAD~1..HEAD instead.",
            },
        )

    err = check_base.stderr.strip() or f"git rev-parse --verify {base} exited with status {check_base.returncode}"
    sys.stderr.write(f"{err}\n")
    raise SystemExit(check_base.returncode)


def collect_high_churn(repo: str, code_files: list[str]) -> list[tuple[str, int]]:
    if not code_files:
        return []

    counts: dict[str, int] = {}
    if len(code_files) <= PER_FILE_REVLIST_LIMIT:
        for f in code_files:
            out = run_git(repo, ["rev-list", "--count", "HEAD", "--", f]).strip()
            if out.isdigit():
                c = int(out)
                if c >= CHURN_THRESHOLD:
                    counts[f] = c
    else:
        wanted = set(code_files)
        proc = subprocess.Popen(
            ["git", "-C", repo, "log", "--format=", "--name-only", "HEAD"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
        )
        assert proc.stdout is not None
        assert proc.stderr is not None
        for raw_line in proc.stdout:
            path = raw_line.strip()
            if path and path in wanted:
                counts[path] = counts.get(path, 0) + 1
        err_text = proc.stderr.read()
        rc = proc.wait()
        if rc != 0:
            sys.stderr.write(f"{err_text.strip() or f'git log exited with status {rc}'}\n")
            raise SystemExit(rc)
        counts = {f: c for f, c in counts.items() if c >= CHURN_THRESHOLD}

    return sorted(counts.items(), key=lambda item: (-item[1], item[0]))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Emit bug-hotspot-scan NDJSON records for a PR.")
    parser.add_argument("--repo", default=".", help="Repository path.")
    parser.add_argument("--base", required=True, help="Base git ref (required).")
    args = parser.parse_args(argv)

    repo = os.path.abspath(args.repo)
    base = args.base

    diff_range, fallback_record = resolve_diff_range(repo, base)
    diff_names = run_git(repo, ["diff", "--name-only", diff_range])
    changed_files = sorted({line.strip() for line in diff_names.splitlines() if line.strip()})

    if not changed_files:
        emit_record({"kind": "summary", "code_files": 0, "test_files": 0, "tests_modified": False})
        if fallback_record is not None:
            emit_record(fallback_record)
        return 0

    code_files: list[str] = []
    test_files: list[str] = []
    for f in changed_files:
        if TEST_DIR_RE.search(f) or TEST_NAME_RE.search(f):
            test_files.append(f)
        elif not NON_CODE_EXT_RE.search(f):
            code_files.append(f)

    tests_modified = len(test_files) > 0
    emit_record(
        {
            "kind": "summary",
            "code_files": len(code_files),
            "test_files": len(test_files),
            "tests_modified": tests_modified,
        }
    )
    if fallback_record is not None:
        emit_record(fallback_record)

    if code_files:
        code_set = set(code_files)
        proc = subprocess.Popen(
            ["git", "-C", repo, "diff", "-U0", "--no-color", diff_range],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
        )
        assert proc.stdout is not None
        assert proc.stderr is not None

        current_file = ""
        include_current = False
        line_no = 0
        buckets: dict[str, list[dict[str, object]]] = {kind: [] for kind, _ in HOTSPOT_PATTERNS}

        for raw_line in proc.stdout:
            line = raw_line.rstrip("\r\n")
            if line.startswith("+++ b/"):
                current_file = line[6:]
                include_current = current_file in code_set
                continue
            if line.startswith("+++ "):
                current_file = ""
                include_current = False
                continue
            if line.startswith("@@ "):
                match = HUNK_NEW_RE.search(line)
                if match:
                    line_no = int(match.group(1))
                continue
            if line.startswith("+") and not line.startswith("+++"):
                if include_current:
                    text = line[1:]
                    for kind, pat in HOTSPOT_PATTERNS:
                        if pat.search(text):
                            buckets[kind].append({"kind": kind, "file": current_file, "line": line_no, "text": text})
                line_no += 1

        err_text = proc.stderr.read()
        rc = proc.wait()
        if rc != 0:
            sys.stderr.write(f"{err_text.strip() or f'git diff exited with status {rc}'}\n")
            raise SystemExit(rc)

        for kind, _ in HOTSPOT_PATTERNS:
            for rec in buckets[kind]:
                emit_record(rec)

        for path, commits in collect_high_churn(repo, code_files):
            emit_record({"kind": "high_churn_file", "file": path, "commits": commits})

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
