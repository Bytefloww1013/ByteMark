"""Resolve the OpenCode CLI version to install (pinned semver or auto)."""

from __future__ import annotations

import json
import os
import re
import time
import urllib.error
import urllib.request
from collections.abc import Mapping
from datetime import datetime, timezone

from bytemark import common

SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.-]+)?$")


def _parse_iso_epoch(raw: str) -> int | None:
    """Parse an ISO-8601 timestamp string into UTC epoch seconds."""
    if not raw:
        return None
    try:
        normalized = raw[:-1] + "+00:00" if raw.endswith("Z") else raw
        dt = datetime.fromisoformat(normalized)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        return int(dt.timestamp())
    except ValueError as exc:
        common.warn(f"Ignoring release with invalid published_at timestamp '{raw}': {exc}")
        return None


def resolve_opencode_version(
    requested: str = "2.4.5",
    min_age: str = "24h",
    major: str = "2",
    *,
    api_url: str | None = None,
    token: str | None = None,
    now_epoch: int | None = None,
    env: Mapping[str, str] | None = None,
) -> str:
    """Resolve an explicit semver or query GitHub Releases for the latest eligible major release."""
    source = os.environ if env is None else env
    effective_api = (
        api_url if api_url is not None else common.env_str(source, "GITHUB_API_URL", "https://api.github.com")
    ).rstrip("/")

    if requested != "auto":
        cleaned = requested[1:] if requested.startswith("v") else requested
        if not SEMVER_RE.match(cleaned):
            msg = f"Invalid opencode-version '{cleaned}'. Provide a semver like '2.4.5' or 'auto'."
            common.error(msg)
            raise ValueError(msg)
        return cleaned

    age_secs = common.duration_to_seconds(min_age)
    current_epoch = int(time.time()) if now_epoch is None else now_epoch
    cutoff_epoch = current_epoch - age_secs

    effective_token = token if token is not None else common.github_token(source)
    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "Bytefloww1013-ByteMark",
    }
    if effective_token:
        headers["Authorization"] = f"Bearer {effective_token}"

    tag_re = re.compile(rf"^v{re.escape(str(major))}\.([0-9]+)\.([0-9]+)$")

    for page in range(1, 6):
        url = f"{effective_api}/repos/anomalyco/opencode/releases?per_page=100&page={page}"
        req = urllib.request.Request(url, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                releases = json.loads(resp.read().decode("utf-8", errors="replace"))
        except (urllib.error.URLError, TimeoutError, json.JSONDecodeError, OSError) as exc:
            msg = f"Failed to fetch OpenCode releases from GitHub API: {exc}"
            common.error(msg)
            raise RuntimeError(msg) from exc

        if not isinstance(releases, list):
            msg = "Failed to fetch OpenCode releases from GitHub API: unexpected response shape."
            common.error(msg)
            raise RuntimeError(msg)

        eligible: list[tuple[tuple[int, int, int], str]] = []
        for item in releases:
            if not isinstance(item, dict):
                continue
            if item.get("draft") or item.get("prerelease"):
                continue
            tag = item.get("tag_name") or ""
            match = tag_re.match(tag)
            if not match:
                continue
            published = _parse_iso_epoch(str(item.get("published_at") or ""))
            if published is None or published > cutoff_epoch:
                continue
            ver = tag[1:]
            nums = (int(major), int(match.group(1)), int(match.group(2)))
            eligible.append((nums, ver))

        if eligible:
            eligible.sort(key=lambda pair: pair[0])
            return eligible[-1][1]

        if len(releases) < 100:
            break

    msg = f"No stable OpenCode v{major}.x release satisfied minimum-release-age={min_age}."
    common.error(msg)
    raise RuntimeError(msg)


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for the version command."""
    source = os.environ if env is None else env
    requested = common.env_str(source, "OPENCODE_VERSION", "2.4.5")
    min_age = common.env_str(source, "MINIMUM_RELEASE_AGE", "24h")
    major = common.env_str(source, "OPENCODE_MAJOR", "2")
    try:
        version = resolve_opencode_version(requested, min_age, major, env=source)
    except (ValueError, RuntimeError):  # quiet-ok: resolve_opencode_version already emitted ::error::
        return 1
    common.set_output("opencode-version", version, env=source)
    common.notice(f"Resolved OpenCode version {version}.")
    return 0
