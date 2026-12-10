#!/usr/bin/env python3
"""Docs drift manifest scan: maps affected Markdown docs and their exact/broad citations.

Self-contained stdlib Python scan run by ByteMark's harness. Prints compact NDJSON records.
"""

from __future__ import annotations

import argparse
import json
import os
import posixpath
import re
import subprocess
import sys

EXCLUDED_DOC_RE = re.compile(
    r"(^|/)(node_modules|vendor|dist|build|target|handoff|\.git|\.claude/skills|\.agents/skills)/"
)
FM_DELIM_RE = re.compile(r"^---[ \t]*$")
FM_INLINE_SOURCES_RE = re.compile(r"^sources:[ \t]*\[(.*)\][ \t]*$")
FM_BLOCK_SOURCES_RE = re.compile(r"^sources:[ \t]*$")
FM_LIST_ITEM_RE = re.compile(r"^[ \t]*-[ \t]+(.+)$")
FM_KEY_RE = re.compile(r"^[A-Za-z0-9_-]+:")
BACKTICK_RE = re.compile(r"`([^`\s]+)`")
LINK_RE = re.compile(r"\]\(([^)\s]+)\)")
EXT_RE = re.compile(r"\.[A-Za-z0-9]{1,8}$")
SKIP_URL_RE = re.compile(r"^(?:https?:|mailto:|file:|#)")

CONVENTIONS = (
    "AGENTS.md",
    "CLAUDE.md",
    "docs/README.md",
    "docs/directives/writing-docs.md",
    ".byte-stack/references/byte-docs-review/criteria.md",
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


def glob_to_regex(pattern: str) -> re.Pattern[str] | None:
    """Convert a shell glob (*, ?, [...]) to an anchored regex matching Bash [[ == ]] semantics."""
    out: list[str] = ["^"]
    i = 0
    n = len(pattern)
    while i < n:
        ch = pattern[i]
        if ch == "*":
            out.append(".*")
            i += 1
        elif ch == "?":
            out.append(".")
            i += 1
        elif ch == "[":
            end = pattern.find("]", i + 1)
            if end == -1:
                out.append(r"\[")
                i += 1
            else:
                body = pattern[i + 1 : end]
                if body.startswith("!"):
                    body = "^" + body[1:]
                out.append("[" + body + "]")
                i = end + 1
        else:
            out.append(re.escape(ch))
            i += 1
    out.append("$")
    try:
        return re.compile("".join(out))
    except re.error:
        return None  # quiet-ok: malformed glob bracket expression in doc text matches no changed files


def normalize_raw_ref(raw: str) -> str:
    ref = raw.split("#", 1)[0].split("?", 1)[0]
    while ref.startswith("./"):
        ref = ref[2:]
    if not ref or SKIP_URL_RE.match(ref):
        return ""
    return ref


def normalize_doc_relative(doc_dir: str, ref: str) -> str | None:
    if doc_dir == "." or "/" not in ref or ref.startswith("/"):
        return None
    trailing_slash = ref.endswith("/")
    joined = f"{doc_dir}/{ref}"
    norm = posixpath.normpath(joined)
    if norm == "." or norm == ".." or norm.startswith("../"):
        return None
    if trailing_slash and not norm.endswith("/"):
        norm += "/"
    return norm


def extract_doc_refs(doc_path: str) -> tuple[int, int, list[tuple[str, int]]]:
    """Read doc_path once and return (bytes, lines, list of (raw_ref, 1-based line))."""
    size_bytes = os.path.getsize(doc_path)
    refs: list[tuple[str, int]] = []
    line_count = 0
    in_fm = False
    in_sources = False

    with open(doc_path, "r", encoding="utf-8", errors="replace") as fh:
        for nr, raw_line in enumerate(fh, start=1):
            line_count = nr
            line = raw_line.rstrip("\r\n")
            if nr == 1 and FM_DELIM_RE.match(line):
                in_fm = True
                continue
            if in_fm and FM_DELIM_RE.match(line):
                in_fm = False
                in_sources = False
                continue
            if in_fm:
                inline = FM_INLINE_SOURCES_RE.match(line)
                if inline:
                    for part in inline.group(1).split(","):
                        cleaned = part.strip(" \t\"'")
                        if cleaned:
                            refs.append((cleaned, nr))
                    in_sources = False
                    continue
                if FM_BLOCK_SOURCES_RE.match(line):
                    in_sources = True
                    continue
                if in_sources:
                    item = FM_LIST_ITEM_RE.match(line)
                    if item:
                        cleaned = item.group(1).strip(" \t\"'")
                        if cleaned:
                            refs.append((cleaned, nr))
                        continue
                if FM_KEY_RE.match(line):
                    in_sources = False
                continue

            for match in BACKTICK_RE.finditer(line):
                tok = match.group(1)
                if "/" in tok or EXT_RE.search(tok):
                    refs.append((tok, nr))
            for match in LINK_RE.finditer(line):
                refs.append((match.group(1), nr))

    return size_bytes, line_count, refs


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Emit docs-manifest NDJSON records for a PR.")
    parser.add_argument("--repo", default=".", help="Repository path.")
    parser.add_argument("--base", required=True, help="Base git ref (required).")
    args = parser.parse_args(argv)

    repo = os.path.abspath(args.repo)
    base = args.base

    diff_range, fallback_record = resolve_diff_range(repo, base)
    diff_out = run_git(repo, ["diff", "--name-only", diff_range])
    changed_files = sorted({line.strip() for line in diff_out.splitlines() if line.strip()})

    if not changed_files:
        emit_record({"kind": "summary", "changed_files": 0, "docs_matched": 0})
        if fallback_record is not None:
            emit_record(fallback_record)
        return 0

    ls_out = run_git(repo, ["ls-files", "--", "*.md", "**/*.md"])
    all_docs = sorted(
        {
            line.strip()
            for line in ls_out.splitlines()
            if line.strip() and not EXCLUDED_DOC_RE.search(line.strip())
        }
    )

    changed_set = set(changed_files)
    under_dir: dict[str, int] = {}
    for cf in changed_files:
        parent = posixpath.dirname(cf)
        while parent and parent != ".":
            under_dir[parent] = under_dir.get(parent, 0) + 1
            next_parent = posixpath.dirname(parent)
            if next_parent == parent:
                break
            parent = next_parent

    glob_cache: dict[str, int] = {}

    def match_glob_count(ref: str) -> int:
        if ref in glob_cache:
            return glob_cache[ref]
        regex = glob_to_regex(ref)
        if regex is None:
            glob_cache[ref] = 0
            return 0
        count = sum(1 for cf in changed_files if regex.match(cf))
        glob_cache[ref] = count
        return count

    matched_docs: list[dict[str, object]] = []
    for doc in all_docs:
        full_doc = os.path.join(repo, doc)
        if not os.path.isfile(full_doc):
            continue

        directly_edited = doc in changed_set
        doc_dir = posixpath.dirname(doc) or "."
        size_bytes, line_count, raw_refs = extract_doc_refs(full_doc)

        exact_cites: dict[str, set[int]] = {}
        broad_cites: dict[str, tuple[int, set[int]]] = {}

        def check_candidate(ref: str, lineno: int) -> None:
            if ref in changed_set:
                exact_cites.setdefault(ref, set()).add(lineno)
                return
            folder_key = ref.rstrip("/")
            if folder_key and folder_key in under_dir:
                count = under_dir[folder_key]
                entry = broad_cites.get(ref)
                if entry is None:
                    broad_cites[ref] = (count, {lineno})
                else:
                    entry[1].add(lineno)
                return
            if "*" in ref or "?" in ref or "[" in ref:
                count = match_glob_count(ref)
                if count > 0:
                    entry = broad_cites.get(ref)
                    if entry is None:
                        broad_cites[ref] = (count, {lineno})
                    else:
                        entry[1].add(lineno)

        for raw_ref, lineno in raw_refs:
            norm = normalize_raw_ref(raw_ref)
            if not norm:
                continue
            check_candidate(norm, lineno)
            rel = normalize_doc_relative(doc_dir, norm)
            if rel and rel != norm:
                check_candidate(rel, lineno)

        if directly_edited or exact_cites or broad_cites:
            cites_str = "; ".join(
                f"{src}: {', '.join(str(n) for n in sorted(lines))}"
                for src, lines in sorted(exact_cites.items())
            )
            broad_str = "; ".join(
                f"{ref} ({count} changed {'file' if count == 1 else 'files'}): {', '.join(str(n) for n in sorted(lines))}"
                for ref, (count, lines) in sorted(broad_cites.items())
            )
            matched_docs.append(
                {
                    "kind": "doc",
                    "path": doc,
                    "bytes": size_bytes,
                    "lines": line_count,
                    "directly_edited": directly_edited,
                    "exact_sources": len(exact_cites),
                    "broad_refs": len(broad_cites),
                    "cites": cites_str,
                    "broad": broad_str,
                }
            )

    matched_docs.sort(
        key=lambda d: (
            0 if d["directly_edited"] else 1,
            -int(d["exact_sources"]),  # type: ignore[arg-type]
            -int(d["broad_refs"]),  # type: ignore[arg-type]
            str(d["path"]),
        )
    )

    emit_record({"kind": "summary", "changed_files": len(changed_files), "docs_matched": len(matched_docs)})
    if fallback_record is not None:
        emit_record(fallback_record)
    for doc_rec in matched_docs:
        emit_record(doc_rec)

    for conv in CONVENTIONS:
        if os.path.isfile(os.path.join(repo, conv)):
            emit_record({"kind": "convention", "path": conv})

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
