#!/usr/bin/env python3
"""Verify candidate doc/code quotes against repository files, streaming compact NDJSON verdicts.

Reads candidate JSON from a file path or stdin (default or '-'). Keeps only candidates whose
`doc` and `code` (or `evidence[]`) quotes appear verbatim starting on the stated line after
whitespace normalization. Rejects absolute paths, `..` traversal, and escaping symlinks.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from typing import Any

WINDOW_AFTER_START = 120
MAX_OUTPUT_LINE_CHARS = 2000


def normalize_ws(text: str) -> str:
    return " ".join(text.split())


def resolve_safe_file(root_real: str, rel_path: str) -> str | None:
    if not rel_path or rel_path.startswith("/") or os.path.isabs(rel_path):
        return None
    candidate = os.path.join(root_real, rel_path)
    if not os.path.isfile(candidate):
        return None
    try:
        real_path = os.path.realpath(candidate)
    except OSError:
        return None  # quiet-ok: unreadable or broken symlink is rejected as unverified
    if real_path.startswith(root_real + os.sep):
        return real_path
    return None


def quote_matches_file(root_real: str, rel_file: str, start_line: int, quote_text: str) -> bool:
    if start_line < 1:
        return False
    safe_path = resolve_safe_file(root_real, rel_file)
    if safe_path is None:
        return False

    norm_quote = normalize_ws(quote_text)
    if not norm_quote:
        return False

    end_line = start_line + WINDOW_AFTER_START
    first_line = ""
    window_lines: list[str] = []

    try:
        with open(safe_path, "r", encoding="utf-8", errors="replace") as fh:
            for nr, raw_line in enumerate(fh, start=1):
                if nr < start_line:
                    continue
                if nr > end_line:
                    break
                if nr == start_line:
                    first_line = raw_line
                window_lines.append(raw_line)
    except OSError:
        return False  # quiet-ok: unreadable file fails quote match

    first_line_norm = normalize_ws(first_line)
    if not first_line_norm:
        return False

    norm_window = normalize_ws(" ".join(window_lines))
    idx = norm_window.find(norm_quote)
    return idx != -1 and idx <= len(first_line_norm)


def check_quote_obj(root_real: str, q_obj: Any) -> int:
    """Return 0 if matched, 1 if not found, 2 if malformed."""
    if not isinstance(q_obj, dict):
        return 2
    rel_file = q_obj.get("file")
    quote_text = q_obj.get("quote")
    raw_line = q_obj.get("line")
    if not isinstance(rel_file, str) or not isinstance(quote_text, str):
        return 2
    if (
        isinstance(raw_line, bool)
        or not isinstance(raw_line, (int, float))
        or int(raw_line) != raw_line
    ):
        return 2
    line_num = int(raw_line)
    return 0 if quote_matches_file(root_real, rel_file, line_num, quote_text) else 1


def extract_items(parsed: Any) -> list[Any] | None:
    if isinstance(parsed, list):
        return parsed
    if isinstance(parsed, dict):
        if isinstance(parsed.get("findings"), list):
            return parsed["findings"]
        if isinstance(parsed.get("candidates"), list):
            return parsed["candidates"]
    return None


def verify_candidate(root_real: str, item: Any) -> str:
    """Return empty string when verified, else the drop reason."""
    if not isinstance(item, dict):
        return "malformed"
    if "evidence" in item:
        ev = item.get("evidence")
        if not isinstance(ev, list) or len(ev) == 0:
            return "malformed"
        for ev_q in ev:
            rc = check_quote_obj(root_real, ev_q)
            if rc == 2:
                return "malformed"
            if rc != 0:
                return "evidence quote not found"
        return ""

    rc_doc = check_quote_obj(root_real, item.get("doc"))
    if rc_doc == 2:
        return "malformed"
    if rc_doc != 0:
        return "doc quote not found"

    rc_code = check_quote_obj(root_real, item.get("code"))
    if rc_code == 2:
        return "malformed"
    if rc_code != 0:
        return "code quote not found"
    return ""


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="quote_check.py",
        description="Verify candidate doc/code quotes against files in a repository.",
    )
    parser.add_argument("--repo", default=".", help="Repository root directory.")
    parser.add_argument("findings", nargs="?", default="-", help="JSON file path or '-' for stdin.")
    args = parser.parse_args(argv)

    root_real = os.path.realpath(args.repo)
    if not os.path.isdir(root_real):
        sys.stderr.write(f"quote_check.py: repository directory not found: '{args.repo}'\n")
        return 1

    try:
        if args.findings == "-":
            if hasattr(sys.stdin, "buffer"):
                raw_text = sys.stdin.buffer.read().decode("utf-8", errors="replace")
            else:
                raw_text = sys.stdin.read()
        else:
            with open(args.findings, "r", encoding="utf-8", errors="replace") as fh:
                raw_text = fh.read()
    except OSError as exc:
        sys.stderr.write(f"quote_check.py: cannot read '{args.findings}': {exc}\n")
        return 1

    try:
        parsed = json.loads(raw_text)
    except json.JSONDecodeError as exc:
        sys.stderr.write(f"quote_check.py: input is not valid JSON: {exc}\n")
        return 1

    items = extract_items(parsed)
    if items is None:
        sys.stderr.write("quote_check.py: expected JSON list or object with findings/candidates array\n")
        return 1

    kept_count = 0
    dropped_count = 0
    dropped_details: list[str] = []

    for idx, item in enumerate(items):
        reason = verify_candidate(root_real, item)
        if not reason:
            line = (
                json.dumps(item, separators=(",", ":"), ensure_ascii=False)
                .encode("utf-8", errors="replace")
                .decode("utf-8")
            )
            if len(line) > MAX_OUTPUT_LINE_CHARS:
                reason = "verified, resubmit with a shorter quote"
            else:
                sys.stdout.write(line)
                sys.stdout.write("\n")
                sys.stdout.flush()
                kept_count += 1
                continue

        dropped_count += 1
        dropped_details.append(f"  dropped item {idx}: {reason}")
        dropped_line = (
            json.dumps({"dropped": idx, "reason": reason}, separators=(",", ":"), ensure_ascii=False)
            .encode("utf-8", errors="replace")
            .decode("utf-8")
        )
        sys.stdout.write(dropped_line)
        sys.stdout.write("\n")
        sys.stdout.flush()

    summary = {"summary": {"total": len(items), "kept": kept_count, "dropped": dropped_count}}
    sys.stdout.write(json.dumps(summary, separators=(",", ":"), ensure_ascii=False))
    sys.stdout.write("\n")
    sys.stdout.flush()

    sys.stderr.write(f"quote_check.py: kept {kept_count} of {len(items)}; dropped {dropped_count}\n")
    for detail in dropped_details:
        sys.stderr.write(f"{detail}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
