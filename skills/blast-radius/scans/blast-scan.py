#!/usr/bin/env python3
"""Blast Radius scan: emits contract files, external symbol references, and symbol hit counts.

Self-contained stdlib Python scan run by ByteMark's harness. Prints compact NDJSON records.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile

CONTRACT_RE = re.compile(
    r"(migration|schema|\.sql$|\.proto$|\.graphql$|openapi|swagger|package\.json$|Cargo\.toml$|"
    r"go\.mod$|Dockerfile|docker-compose|\.github/workflows/|action\.yml$|auth|middleware|routes|"
    r"router|config\.)"
)
DECL_RE = re.compile(
    r"(?:function|class|interface|type|const|let|def|fn|struct|enum|trait|func)[ \t]+([A-Za-z_][A-Za-z0-9_]{2,})"
)
BASH_FN_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]{2,})[ \t]*\(\)[ \t]*\{")
IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")

STOPWORDS = frozenset(
    {
        "main",
        "init",
        "test",
        "setup",
        "teardown",
        "default",
        "index",
        "value",
        "result",
        "error",
        "data",
        "item",
        "items",
        "args",
        "opts",
        "options",
        "config",
        "state",
        "props",
        "return",
        "export",
    }
)


def emit_record(record: dict[str, object]) -> None:
    line = json.dumps(record, separators=(",", ":"), ensure_ascii=False).encode("utf-8", errors="replace").decode("utf-8")
    sys.stdout.write(line)
    sys.stdout.write("\n")
    sys.stdout.flush()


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


def extract_symbols(repo: str, diff_range: str) -> list[str]:
    proc = subprocess.Popen(
        [
            "git",
            "-C",
            repo,
            "diff",
            "-U0",
            "--no-color",
            diff_range,
            "--",
            ".",
            ":!package-lock.json",
            ":!pnpm-lock.yaml",
            ":!yarn.lock",
            ":!Cargo.lock",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    assert proc.stdout is not None
    assert proc.stderr is not None

    symbols: set[str] = set()
    for raw_line in proc.stdout:
        line = raw_line.rstrip("\r\n")
        if len(line) < 2 or line[0] not in ("+", "-") or line[1] in ("+", "-"):
            continue
        body = line[1:]
        match = DECL_RE.search(body)
        if match:
            tok = match.group(1)
            if tok not in STOPWORDS:
                symbols.add(tok)
            continue
        match = BASH_FN_RE.search(body)
        if match:
            tok = match.group(1)
            if tok not in STOPWORDS:
                symbols.add(tok)

    err_text = proc.stderr.read()
    rc = proc.wait()
    if rc != 0:
        sys.stderr.write(f"{err_text.strip() or f'git diff exited with status {rc}'}\n")
        raise SystemExit(rc)

    return sorted(symbols)


def find_external_references(
    repo: str,
    symbols: list[str],
    changed_set: set[str],
) -> dict[str, int]:
    """Run one git grep -f pass across all symbols, streaming reference records as hits arrive."""
    if not symbols:
        return {}

    symbols_set = set(symbols)
    hit_counts: dict[str, int] = {sym: 0 for sym in symbols}

    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", prefix="blast-syms.", suffix=".txt", delete=True) as pf:
        for sym in symbols:
            pf.write(f"{sym}\n")
        pf.flush()

        with subprocess.Popen(
            [
                "git",
                "-C",
                repo,
                "grep",
                "-n",
                "-I",
                "-F",
                "-w",
                "-f",
                pf.name,
                "--",
                ".",
                ":!node_modules",
                ":!dist",
                ":!build",
                ":!target",
                ":!*.lock",
                ":!package-lock.json",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
        ) as proc:
            assert proc.stdout is not None
            assert proc.stderr is not None

            for raw_line in proc.stdout:
                line = raw_line.rstrip("\r\n")
                first_colon = line.find(":")
                if first_colon <= 0:
                    continue
                second_colon = line.find(":", first_colon + 1)
                if second_colon <= first_colon + 1:
                    continue
                hit_file = line[:first_colon]
                if hit_file in changed_set:
                    continue
                line_num_str = line[first_colon + 1 : second_colon]
                if not line_num_str.isdigit():
                    continue
                line_num = int(line_num_str)
                text = line[second_colon + 1 :]

                matched_syms = sorted(set(IDENT_RE.findall(text)) & symbols_set)
                for sym in matched_syms:
                    hit_counts[sym] += 1
                    emit_record(
                        {
                            "kind": "reference",
                            "symbol": sym,
                            "file": hit_file,
                            "line": line_num,
                            "text": text,
                        }
                    )

            err_text = proc.stderr.read()
            rc = proc.wait()
            if rc not in (0, 1):
                sys.stderr.write(f"{err_text.strip() or f'git grep exited with status {rc}'}\n")
                raise SystemExit(rc)

    return hit_counts


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Emit blast-scan NDJSON records for a PR.")
    parser.add_argument("--repo", default=".", help="Repository path.")
    parser.add_argument("--base", required=True, help="Base git ref (required).")
    args = parser.parse_args(argv)

    repo = os.path.abspath(args.repo)
    base = args.base

    diff_range, fallback_record = resolve_diff_range(repo, base)
    diff_out = run_git(repo, ["diff", "--name-only", diff_range])
    changed_files = sorted({line.strip() for line in diff_out.splitlines() if line.strip()})

    if not changed_files:
        emit_record({"kind": "summary", "changed_files": 0, "symbols": 0})
        if fallback_record is not None:
            emit_record(fallback_record)
        return 0

    contract_files = [f for f in changed_files if CONTRACT_RE.search(f)]
    symbols = extract_symbols(repo, diff_range)

    emit_record({"kind": "summary", "changed_files": len(changed_files), "symbols": len(symbols)})
    if fallback_record is not None:
        emit_record(fallback_record)
    for path in contract_files:
        emit_record({"kind": "contract_file", "path": path})

    hit_counts = find_external_references(repo, symbols, set(changed_files))

    for sym in sorted(symbols, key=lambda s: (-hit_counts.get(s, 0), s)):
        emit_record({"kind": "symbol", "name": sym, "external_hits": hit_counts.get(sym, 0)})

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
