#!/usr/bin/env python3
"""Enforce FF-0003-9: require `kernel-reviewed` when a PR adds a plugin crate and changes `review-kernel`.

Per issue #67 (67.R11, 67.D8), FF-0003-9 activates after `harness-v0.1.0` publishes.
Before `harness-v0.1.0` exists in the repository tags, this check logs a notice and exits 0
unless `--enforce` is passed.

Exit status: 0 on pass or pre-activation skip, 1 when the required label is missing,
2 on git or input parsing errors.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path

DEFAULT_LABEL = "kernel-reviewed"
DEFAULT_ACTIVATION_TAG = "harness-v0.1.0"
NEW_PLUGIN_MANIFEST_RE = re.compile(r"^harness/crates/plugins/([^/]+)/Cargo\.toml$")
KERNEL_PREFIX = "harness/crates/review-kernel/"


class GateError(Exception):
    """Raised when git inspection or label parsing fails."""


def read_repo_tags(cwd: Path | None = None) -> set[str]:
    proc = subprocess.run(
        ["git", "tag", "--list"],
        cwd=cwd,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise GateError(f"git tag --list failed ({proc.returncode}): {proc.stderr.strip()}")
    return {line.strip() for line in proc.stdout.splitlines() if line.strip()}


def parse_name_status_z(raw: bytes) -> list[tuple[str, str]]:
    """Parse `git diff --name-status --no-renames -z` output into `(status, path)` pairs."""
    tokens = [tok for tok in raw.split(b"\0") if tok]
    if len(tokens) % 2 != 0:
        raise GateError("malformed NUL-delimited git diff --name-status output")
    entries: list[tuple[str, str]] = []
    for idx in range(0, len(tokens), 2):
        status = tokens[idx].decode("utf-8", "replace")
        path = tokens[idx + 1].decode("utf-8", "replace")
        entries.append((status, path))
    return entries


def parse_name_status_lines(text: str) -> list[tuple[str, str]]:
    """Parse line-oriented `STATUS<tab>PATH` diff input (used in tests or `--diff-file`)."""
    entries: list[tuple[str, str]] = []
    for line_no, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.strip()
        if not line:
            continue
        parts = line.split("\t", 1)
        if len(parts) != 2:
            parts = line.split(None, 1)
        if len(parts) != 2:
            raise GateError(f"diff line {line_no}: expected `<status> <path>`, got {raw_line!r}")
        entries.append((parts[0].strip(), parts[1].strip()))
    return entries


def read_git_diff(base_ref: str, head_ref: str, cwd: Path | None = None) -> list[tuple[str, str]]:
    proc = subprocess.run(
        ["git", "diff", "--name-status", "--no-renames", "-z", base_ref, head_ref],
        cwd=cwd,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        stderr = proc.stderr.decode("utf-8", "replace").strip()
        raise GateError(f"git diff {base_ref}..{head_ref} failed ({proc.returncode}): {stderr}")
    return parse_name_status_z(proc.stdout)


def parse_labels_json(raw: str) -> set[str]:
    if not raw.strip():
        return set()
    try:
        parsed = json.loads(raw)
    except ValueError as exc:
        raise GateError(f"invalid PR_LABELS_JSON: {exc}") from exc
    if not isinstance(parsed, list):
        raise GateError("PR_LABELS_JSON must be a JSON array")
    labels: set[str] = set()
    for item in parsed:
        if isinstance(item, str):
            labels.add(item)
        elif isinstance(item, dict) and isinstance(item.get("name"), str):
            labels.add(item["name"])
        else:
            raise GateError(f"unexpected label entry in PR_LABELS_JSON: {item!r}")
    return labels


def evaluate_diff(
    changes: list[tuple[str, str]],
    labels: set[str],
    *,
    required_label: str = DEFAULT_LABEL,
) -> tuple[bool, str]:
    new_plugins: list[str] = []
    kernel_changes: list[str] = []

    for status, path in changes:
        if status.startswith("A"):
            match = NEW_PLUGIN_MANIFEST_RE.match(path)
            if match is not None:
                new_plugins.append(match.group(1))
        if path.startswith(KERNEL_PREFIX):
            kernel_changes.append(path)

    if not new_plugins or not kernel_changes:
        return (
            True,
            f"FF-0003-9 pass: not triggered (new plugin crates: {len(new_plugins)}, "
            f"review-kernel files changed: {len(kernel_changes)}).",
        )

    if required_label in labels:
        return (
            True,
            f"FF-0003-9 pass: label `{required_label}` is present for new plugin crate(s) "
            f"{', '.join(sorted(new_plugins))} with review-kernel changes.",
        )

    return (
        False,
        f"FF-0003-9 fail: PR adds plugin crate(s) [{', '.join(sorted(new_plugins))}] and modifies "
        f"review-kernel ({len(kernel_changes)} file(s), first `{kernel_changes[0]}`), "
        f"which requires the `{required_label}` label.",
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", default="HEAD^1", help="base git revision (default: HEAD^1)")
    parser.add_argument("--head", default="HEAD", help="head git revision (default: HEAD)")
    parser.add_argument("--diff-file", type=Path, help="optional `<status>\\t<path>` file instead of git diff")
    parser.add_argument("--tags-file", type=Path, help="optional newline-separated tags file instead of git tag --list")
    parser.add_argument("--activation-tag", default=DEFAULT_ACTIVATION_TAG, help="tag that activates FF-0003-9")
    parser.add_argument("--label", default=DEFAULT_LABEL, help="required PR label name")
    parser.add_argument(
        "--pr-label",
        action="append",
        default=[],
        help="PR label present on the pull request (repeatable; combined with PR_LABELS_JSON)",
    )
    parser.add_argument(
        "--enforce",
        action="store_true",
        help="enforce even if the activation tag does not exist yet",
    )
    args = parser.parse_args(argv)

    try:
        if not args.enforce:
            if args.tags_file is not None:
                tags = {
                    line.strip()
                    for line in args.tags_file.read_text(encoding="utf-8").splitlines()
                    if line.strip()
                }
            else:
                tags = read_repo_tags()
            if args.activation_tag not in tags:
                print(
                    f"FF-0003-9 notice: activation tag `{args.activation_tag}` is not published yet; "
                    "skipping kernel-review label enforcement until the first harness release."
                )
                return 0

        if args.diff_file is not None:
            changes = parse_name_status_lines(args.diff_file.read_text(encoding="utf-8"))
        else:
            changes = read_git_diff(args.base, args.head)

        labels = set(args.pr_label)
        labels |= parse_labels_json(os.environ.get("PR_LABELS_JSON", ""))
    except (GateError, OSError) as exc:
        print(f"check_kernel_review_label: {exc}", file=sys.stderr)
        return 2

    passed, message = evaluate_diff(changes, labels, required_label=args.label)
    stream = sys.stdout if passed else sys.stderr
    print(message, file=stream)
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
