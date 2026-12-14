#!/usr/bin/env python3
"""Enforce FF-0003-9: require `kernel-reviewed` when a PR adds a plugin crate and changes `review-kernel`.

Per issue #67 (67.R11, 67.D8), FF-0003-9 activates after `harness-v0.1.0` publishes.
Before a published (non-draft) `harness-v0.1.0` release exists in the base repository,
this check logs a notice and exits 0 unless `--enforce` is passed. Lookup errors fail
with exit status 2 rather than silently skipping.

Exit status: 0 on pass or pre-activation skip, 1 when the required label is missing,
2 on git, release-lookup, or input parsing errors.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

DEFAULT_LABEL = "kernel-reviewed"
DEFAULT_ACTIVATION_TAG = "harness-v0.1.0"
DEFAULT_API_URL = "https://api.github.com"
NEW_PLUGIN_MANIFEST_RE = re.compile(r"^harness/crates/plugins/(.+)/Cargo\.toml$")
REPO_SLUG_RE = re.compile(r"^[^/\s]+/[^/\s]+$")
KERNEL_PREFIX = "harness/crates/review-kernel/"


class GateError(Exception):
    """Raised when git inspection, release lookup, or label parsing fails."""


def parse_release_published(payload: Any, *, activation_tag: str) -> bool:
    """Return True if a GitHub release JSON payload represents a published release for activation_tag."""
    if not isinstance(payload, dict):
        raise GateError("release payload must be a JSON object")
    draft = payload.get("draft")
    if not isinstance(draft, bool):
        raise GateError("release payload must contain boolean `draft`")
    tag_name = payload.get("tag_name")
    if tag_name != activation_tag:
        raise GateError(
            f"release payload tag_name {tag_name!r} does not match expected {activation_tag!r}"
        )
    return not draft


def is_release_published(
    repo: str,
    activation_tag: str,
    *,
    api_url: str | None = None,
    token: str | None = None,
    timeout: float = 15.0,
) -> bool:
    """Query GitHub REST API for a published release matching `activation_tag`.

    Returns False only on confirmed 404 (not found / unpublished draft) or a response
    with `draft: true`. Raises GateError on network, auth, or unexpected API errors.
    """
    if not REPO_SLUG_RE.fullmatch(repo):
        raise GateError(f"invalid repository slug {repo!r}: expected `owner/repo`")

    base_url = (api_url or os.environ.get("GITHUB_API_URL") or DEFAULT_API_URL).rstrip("/")
    quoted_tag = urllib.parse.quote(activation_tag, safe="")
    url = f"{base_url}/repos/{repo}/releases/tags/{quoted_tag}"

    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "bytemark-ff-0003-9",
    }
    resolved_token = token if token is not None else (os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN"))
    if resolved_token:
        headers["Authorization"] = f"Bearer {resolved_token}"

    request = urllib.request.Request(url, headers=headers, method="GET")
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = response.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return False
        detail = ""
        try:
            detail = exc.read().decode("utf-8", "replace").strip()
        except OSError:
            pass
        suffix = f": {detail}" if detail else ""
        raise GateError(
            f"GitHub release lookup for {repo}@{activation_tag} failed with HTTP {exc.code}{suffix}"
        ) from exc
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        raise GateError(
            f"GitHub release lookup for {repo}@{activation_tag} failed: {exc}"
        ) from exc

    try:
        payload = json.loads(body)
    except ValueError as exc:
        raise GateError(f"invalid JSON from GitHub release lookup: {exc}") from exc

    return parse_release_published(payload, activation_tag=activation_tag)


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
        [
            "git",
            "-c",
            "core.hooksPath=/dev/null",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--name-status",
            "--no-renames",
            "-z",
            f"{base_ref}...{head_ref}",
        ],
        cwd=cwd,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        stderr = proc.stderr.decode("utf-8", "replace").strip()
        raise GateError(f"git diff {base_ref}...{head_ref} failed ({proc.returncode}): {stderr}")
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
    parser.add_argument(
        "--repo",
        default=os.environ.get("GITHUB_REPOSITORY", ""),
        help="GitHub repository slug `owner/repo` for release lookup (default: GITHUB_REPOSITORY)",
    )
    parser.add_argument(
        "--api-url",
        default=os.environ.get("GITHUB_API_URL", DEFAULT_API_URL),
        help="GitHub REST API base URL (default: GITHUB_API_URL or https://api.github.com)",
    )
    parser.add_argument(
        "--release-json",
        type=Path,
        help="optional GitHub release JSON file instead of querying the GitHub API",
    )
    parser.add_argument("--activation-tag", default=DEFAULT_ACTIVATION_TAG, help="release tag that activates FF-0003-9")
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
        help="enforce even if the activation release is not published yet",
    )
    args = parser.parse_args(argv)

    try:
        if not args.enforce:
            if args.release_json is not None:
                try:
                    release_payload = json.loads(args.release_json.read_text(encoding="utf-8"))
                except ValueError as exc:
                    raise GateError(f"invalid release JSON in {args.release_json}: {exc}") from exc
                published = parse_release_published(release_payload, activation_tag=args.activation_tag)
            else:
                if not args.repo:
                    raise GateError("--repo or GITHUB_REPOSITORY is required to check release activation")
                published = is_release_published(
                    args.repo,
                    args.activation_tag,
                    api_url=args.api_url,
                )
            if not published:
                print(
                    f"FF-0003-9 notice: published release `{args.activation_tag}` is not available yet; "
                    "skipping kernel-review label enforcement until the first harness release publishes."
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
