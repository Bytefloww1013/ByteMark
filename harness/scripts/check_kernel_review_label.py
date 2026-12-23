#!/usr/bin/env python3
"""Enforce FF-0003-9: require `kernel-reviewed` when a PR adds a plugin crate and changes `review-kernel`.

Per issue #67 (67.R11, 67.D8), FF-0003-9 activates after `harness-v0.1.0` publishes.
Before a published (non-draft) `harness-v0.1.0` release exists in the base repository,
this check logs a notice and exits 0 unless `--enforce` is passed. Lookup errors fail
with exit status 2 rather than silently skipping.

The label covers the kernel files as they were when it was added. The check reads the time of the
label from the pull request's events, and the head branch's commit at that time from the head
repository's activity log. GitHub sets both times. Commit dates are never read, because the author
sets them. The check fails when `review-kernel` differs between that commit and the head. A reopened
pull request or a changed base branch also needs the label again.

Exit status: 0 on pass or pre-activation skip, 1 when the label is missing or no longer covers the head,
2 on git, GitHub API, or input parsing errors.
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
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

DEFAULT_LABEL = "kernel-reviewed"
DEFAULT_ACTIVATION_TAG = "harness-v0.1.0"
DEFAULT_API_URL = "https://api.github.com"
NEW_PLUGIN_MANIFEST_RE = re.compile(r"^harness/crates/plugins/(.+)/Cargo\.toml$")
REPO_SLUG_RE = re.compile(r"^[^/\s]+/[^/\s]+$")
KERNEL_PREFIX = "harness/crates/review-kernel/"
SHA_RE = re.compile(r"^[0-9a-f]{40}$")
TIMESTAMP_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")
NEXT_LINK_RE = re.compile(r'<([^>]+)>;\s*rel="next"')
MAX_API_PAGES = 50
# After these events the reviewer may not have seen the head, or the base it is compared with.
LABEL_RESET_EVENTS = frozenset({"unlabeled", "reopened", "base_ref_changed", "automatic_base_change_succeeded"})


class GateError(Exception):
    """Raised when git inspection, a GitHub API lookup, or label parsing fails."""


class NotFoundError(GateError):
    """Raised when the GitHub API answers HTTP 404."""


def api_get(url: str, *, what: str, token: str | None = None, timeout: float = 15.0) -> tuple[Any, str]:
    """Return the decoded JSON body and the `Link` header of a GitHub REST API response."""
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
            link = response.headers.get("Link") or ""
    except urllib.error.HTTPError as exc:
        detail = ""
        try:
            detail = exc.read().decode("utf-8", "replace").strip()
        except OSError:
            pass
        suffix = f": {detail}" if detail else ""
        error = NotFoundError if exc.code == 404 else GateError
        raise error(f"GitHub {what} failed with HTTP {exc.code}{suffix}") from exc
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        raise GateError(f"GitHub {what} failed: {exc}") from exc

    try:
        return json.loads(body), link
    except ValueError as exc:
        raise GateError(f"invalid JSON from GitHub {what}: {exc}") from exc


def api_list(url: str, *, what: str) -> Iterator[dict[str, Any]]:
    """Yield each object of a paginated GitHub REST API list, in the order the API returns them."""
    for _ in range(MAX_API_PAGES):
        payload, link = api_get(url, what=what)
        if not isinstance(payload, list) or not all(isinstance(item, dict) for item in payload):
            raise GateError(f"GitHub {what} did not return a list of objects")
        yield from payload
        following = NEXT_LINK_RE.search(link)
        if following is None:
            return
        url = following.group(1)
    raise GateError(f"GitHub {what} returned more than {MAX_API_PAGES} pages")


def parse_timestamp(value: Any, *, what: str) -> str:
    """Return a GitHub UTC timestamp, which sorts as text in time order."""
    if not isinstance(value, str) or TIMESTAMP_RE.fullmatch(value) is None:
        raise GateError(f"{what} has an unexpected timestamp {value!r}")
    return value


def find_label_time(api_url: str, repo: str, pr_number: str, label: str) -> str | None:
    """Return when `label` was last added, or None when a later event ended the review."""
    if not REPO_SLUG_RE.fullmatch(repo):
        raise GateError(f"invalid repository slug {repo!r}: expected `owner/repo`")
    if not pr_number.isdecimal():
        raise GateError("--pr-number or PR_NUMBER must be the pull request number")
    labeled_at: str | None = None
    for event in api_list(
        f"{api_url}/repos/{repo}/issues/{pr_number}/events?per_page=100",
        what=f"event lookup for {repo}#{pr_number}",
    ):
        kind = event.get("event")
        if kind in ("labeled", "unlabeled"):
            details = event.get("label")
            if not isinstance(details, dict) or not isinstance(details.get("name"), str):
                raise GateError(f"{kind} event on {repo}#{pr_number} names no label")
            if details["name"] != label:
                continue
        if kind == "labeled":
            labeled_at = parse_timestamp(event.get("created_at"), what=f"label event on {repo}#{pr_number}")
        elif kind in LABEL_RESET_EVENTS:
            labeled_at = None
    return labeled_at


def find_head_at(api_url: str, head_repo: str, head_ref: str, when: str) -> str:
    """Return the commit that `head_ref` pointed to just before `when`, from the activity log.

    A push in the same second as `when` counts as later, because its order is unknown.
    """
    if not REPO_SLUG_RE.fullmatch(head_repo) or not head_ref:
        raise GateError("the head repository and branch are required (PR_HEAD_REPO, PR_HEAD_REF)")
    query = urllib.parse.urlencode({"ref": f"refs/heads/{head_ref}", "direction": "desc", "per_page": 100})
    for activity in api_list(
        f"{api_url}/repos/{head_repo}/activity?{query}",
        what=f"activity lookup for {head_repo}",
    ):
        if activity.get("ref") != f"refs/heads/{head_ref}":
            raise GateError(f"activity lookup for {head_repo} returned another branch")
        if parse_timestamp(activity.get("timestamp"), what=f"activity in {head_repo}") >= when:
            continue
        sha = activity.get("after")
        if not isinstance(sha, str) or SHA_RE.fullmatch(sha) is None or set(sha) == {"0"}:
            raise GateError(f"activity in {head_repo} names no commit for the time of the label")
        return sha
    raise GateError(f"activity in {head_repo} has no push before the label was added")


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

    try:
        payload, _ = api_get(
            url, what=f"release lookup for {repo}@{activation_tag}", token=token, timeout=timeout
        )
    except NotFoundError:
        return False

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


def kernel_changed_between(reviewed_sha: str, head_ref: str, cwd: Path | None = None) -> bool:
    """Return True if any `review-kernel` file differs between the reviewed commit and the head."""
    git = ["git", "-c", "core.hooksPath=/dev/null"]
    commit = f"{reviewed_sha}^{{commit}}"
    if subprocess.run([*git, "cat-file", "-e", commit], cwd=cwd, capture_output=True, check=False).returncode:
        # A force-push can drop the reviewed commit from the pull request's history.
        fetch = subprocess.run(
            [*git, "fetch", "--no-recurse-submodules", "--no-tags", "origin", reviewed_sha],
            cwd=cwd,
            capture_output=True,
            check=False,
        )
        if fetch.returncode != 0:
            stderr = fetch.stderr.decode("utf-8", "replace").strip()
            raise GateError(f"git fetch of reviewed commit {reviewed_sha} failed ({fetch.returncode}): {stderr}")
    proc = subprocess.run(
        [
            *git,
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--quiet",
            commit,
            f"{head_ref}^{{commit}}",
            "--",
            KERNEL_PREFIX,
        ],
        cwd=cwd,
        capture_output=True,
        check=False,
    )
    if proc.returncode not in (0, 1):
        stderr = proc.stderr.decode("utf-8", "replace").strip()
        raise GateError(f"git diff {reviewed_sha} {head_ref} failed ({proc.returncode}): {stderr}")
    return proc.returncode == 1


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
    find_stale_reason: Callable[[], str | None],
    required_label: str = DEFAULT_LABEL,
) -> tuple[bool, str]:
    """Decide the gate. `find_stale_reason` says why a present label no longer covers the head, or None."""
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
        stale_reason = find_stale_reason()
        if stale_reason is not None:
            return (
                False,
                f"FF-0003-9 fail: {stale_reason} Review the `{KERNEL_PREFIX}` changes, then remove the "
                f"`{required_label}` label and add it again.",
            )
        return (
            True,
            f"FF-0003-9 pass: label `{required_label}` covers the current review-kernel files for new "
            f"plugin crate(s) {', '.join(sorted(new_plugins))}.",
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
        "--pr-number",
        default=os.environ.get("PR_NUMBER", ""),
        help="pull request number, to find when the label was added (default: PR_NUMBER)",
    )
    parser.add_argument(
        "--head-repo",
        default=os.environ.get("PR_HEAD_REPO", ""),
        help="repository slug that holds the pull request's head branch (default: PR_HEAD_REPO)",
    )
    parser.add_argument(
        "--head-ref",
        default=os.environ.get("PR_HEAD_REF", ""),
        help="name of the pull request's head branch (default: PR_HEAD_REF)",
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

    def find_stale_reason() -> str | None:
        api_url = args.api_url.rstrip("/")
        labeled_at = find_label_time(api_url, args.repo, args.pr_number, args.label)
        if labeled_at is None:
            return (
                f"the `{args.label}` label was removed, or the pull request was reopened or changed its "
                "base branch after the label was added."
            )
        reviewed_sha = find_head_at(api_url, args.head_repo, args.head_ref, labeled_at)
        if kernel_changed_between(reviewed_sha, args.head):
            return f"review-kernel changed after the `{args.label}` label was added at commit {reviewed_sha}."
        return None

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
        passed, message = evaluate_diff(
            changes, labels, find_stale_reason=find_stale_reason, required_label=args.label
        )
    except (GateError, OSError) as exc:
        print(f"check_kernel_review_label: {exc}", file=sys.stderr)
        return 2

    stream = sys.stdout if passed else sys.stderr
    print(message, file=stream)
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
