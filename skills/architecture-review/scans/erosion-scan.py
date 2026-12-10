#!/usr/bin/env python3
"""Architecture erosion scan: emits structural erosion candidates, ADRs, and judgment rules.

Self-contained stdlib Python scan run by ByteMark's harness. Prints compact NDJSON records.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys

LOCKFILE_RE = re.compile(r"(^|/)(package-lock\.json|pnpm-lock\.yaml|yarn\.lock|Cargo\.lock|go\.sum)$")
GENERATED_RE = re.compile(r"\.(snap|gen\.[a-z]+)$")
HUNK_NEW_RE = re.compile(r"\+(\d+)")
TWO_SEGMENT_ROOTS = frozenset({"src", "packages", "modules", "plugins", "apps", "internal"})

CATEGORY_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "suppression",
        re.compile(
            r"(@ts-ignore|@ts-expect-error|eslint-disable|biome-ignore|noqa|"
            r"type:[ \t]*ignore|#\[allow\(|//nolint|shellcheck disable=)"
        ),
    ),
    (
        "swallowed_error",
        re.compile(
            r"(catch[ \t]*(\([^)]*\))?[ \t]*\{[ \t]*\}|except([ \t]+Exception)?[ \t]*:[ \t]*pass|"
            r"rescue[ \t]*=>?[ \t]*nil|\|\|[ \t]*true[ \t]*$)"
        ),
    ),
    (
        "weakened_test",
        re.compile(
            r"(\.(skip|only)\(|^[ \t]*(xit|xdescribe|xtest)\(|pytest\.mark\.skip|t\.Skip\(|#\[ignore\])"
        ),
    ),
    (
        "deep_import",
        re.compile(
            r"(from[ \t]+[\"']\.\./\.\./\.\./|require\([\"']\.\./\.\./\.\./|import[ \t]+.*internal/)"
        ),
    ),
)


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


def area_for_path(rel_path: str) -> str:
    parts = rel_path.split("/")
    if len(parts) >= 2 and parts[0] in TWO_SEGMENT_ROOTS:
        return f"{parts[0]}/{parts[1]}"
    return parts[0]


def collect_adrs(repo: str) -> list[str]:
    adr_root = os.path.join(repo, "docs", "adr")
    if not os.path.isdir(adr_root):
        return []
    found: list[str] = []
    for entry in sorted(os.listdir(adr_root)):
        full = os.path.join(adr_root, entry)
        if os.path.isfile(full) and entry.endswith(".md"):
            found.append(f"docs/adr/{entry}")
        elif os.path.isdir(full) and not os.path.islink(full):
            for sub in sorted(os.listdir(full)):
                sub_full = os.path.join(full, sub)
                if os.path.isfile(sub_full) and sub.endswith(".md"):
                    found.append(f"docs/adr/{entry}/{sub}")
    return sorted(found)


def collect_judgment_rules(repo: str) -> list[dict[str, object]]:
    directives_dir = os.path.join(repo, "docs", "directives")
    if not os.path.isdir(directives_dir):
        return []
    proc = subprocess.run(
        ["git", "-C", repo, "grep", "-n", "-I", "-F", "[judgment]", "--", "docs/directives"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode not in (0, 1):
        err = proc.stderr.strip() or f"git grep exited with status {proc.returncode}"
        sys.stderr.write(f"{err}\n")
        raise SystemExit(proc.returncode)

    rules: list[dict[str, object]] = []
    for raw_line in proc.stdout.splitlines():
        first_colon = raw_line.find(":")
        if first_colon <= 0:
            continue
        second_colon = raw_line.find(":", first_colon + 1)
        if second_colon <= first_colon + 1:
            continue
        line_str = raw_line[first_colon + 1 : second_colon]
        if not line_str.isdigit():
            continue
        rules.append(
            {
                "kind": "judgment_rule",
                "file": raw_line[:first_colon],
                "line": int(line_str),
                "text": raw_line[second_colon + 1 :],
            }
        )
    return rules


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Emit erosion-scan NDJSON records for a PR.")
    parser.add_argument("--repo", default=".", help="Repository path.")
    parser.add_argument("--base", required=True, help="Base git ref (required).")
    args = parser.parse_args(argv)

    repo = os.path.abspath(args.repo)
    base = args.base

    diff_range, fallback_record = resolve_diff_range(repo, base)
    diff_names = run_git(repo, ["diff", "--name-only", diff_range])
    changed_files = sorted(
        {
            line.strip()
            for line in diff_names.splitlines()
            if line.strip() and not LOCKFILE_RE.search(line.strip()) and not GENERATED_RE.search(line.strip())
        }
    )

    if not changed_files:
        emit_record({"kind": "summary", "changed_files": 0, "areas": []})
        if fallback_record is not None:
            emit_record(fallback_record)
        return 0

    areas = sorted({area_for_path(f) for f in changed_files})
    included_set = set(changed_files)

    emit_record({"kind": "summary", "changed_files": len(changed_files), "areas": areas})
    if fallback_record is not None:
        emit_record(fallback_record)

    # Stream git diff without passing changed paths in argv (D8).
    proc = subprocess.Popen(
        ["git", "-C", repo, "diff", "-U0", "--no-color", diff_range],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    assert proc.stdout is not None
    assert proc.stderr is not None

    current_file = ""
    include_current = False
    line_no = 0
    buckets: dict[str, list[dict[str, object]]] = {kind: [] for kind, _ in CATEGORY_PATTERNS}

    for raw_line in proc.stdout:
        line = raw_line.rstrip("\r\n")
        if line.startswith("+++ b/"):
            current_file = line[6:]
            include_current = current_file in included_set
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
                for kind, pat in CATEGORY_PATTERNS:
                    if pat.search(text):
                        buckets[kind].append({"kind": kind, "file": current_file, "line": line_no, "text": text})
            line_no += 1

    err_text = proc.stderr.read()
    rc = proc.wait()
    if rc != 0:
        sys.stderr.write(f"{err_text.strip() or f'git diff exited with status {rc}'}\n")
        raise SystemExit(rc)

    for kind, _ in CATEGORY_PATTERNS:
        for rec in buckets[kind]:
            emit_record(rec)

    for adr_path in collect_adrs(repo):
        emit_record({"kind": "adr", "path": adr_path})

    for rule in collect_judgment_rules(repo):
        emit_record(rule)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
