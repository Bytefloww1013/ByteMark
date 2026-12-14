#!/usr/bin/env python3
"""Update and validate `bytemark/harness-pin.json` from a release `SHA256SUMS` file.

Never copy SHA-256 digests by hand: the release workflow runs this script against the
generated `SHA256SUMS` asset so the pin-bump PR writes deterministic JSON with verified
64-char lowercase hex digests for every required target.

Exit status: 0 on success, 1 on validation failure, 2 on I/O or CLI error.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

SEMVER_RE = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
SHA256_HEX_RE = re.compile(r"[0-9a-f]{64}")
SHA256SUM_LINE_RE = re.compile(r"^([0-9a-f]{64}) [ *](\S+)$")

BOOTSTRAP_PLACEHOLDER_VERSION = "0.1.0"
BOOTSTRAP_PLACEHOLDER_TAG = f"harness-v{BOOTSTRAP_PLACEHOLDER_VERSION}"

REQUIRED_TARGETS: dict[str, str] = {
    "linux-x64": "bytemark-review-linux-x64",
    "linux-arm64": "bytemark-review-linux-arm64",
}


class PinError(Exception):
    """Raised when SHA256SUMS, version/tag, or pin JSON fails validation."""


def parse_sha256sums(text: str) -> dict[str, str]:
    """Parse standard `sha256sum` output into `{asset_name: sha256_hex}`."""
    digests: dict[str, str] = {}
    for line_no, raw_line in enumerate(text.splitlines(), start=1):
        if not raw_line.strip():
            continue
        match = SHA256SUM_LINE_RE.match(raw_line)
        if match is None:
            raise PinError(
                f"SHA256SUMS line {line_no}: expected `<64-lowercase-hex>  <filename>`, got {raw_line!r}"
            )
        digest, asset = match.groups()
        if asset in digests:
            raise PinError(f"SHA256SUMS line {line_no}: duplicate entry for asset {asset!r}")
        digests[asset] = digest
    if not digests:
        raise PinError("SHA256SUMS is empty")
    return digests


def build_pin(version: str, digests: dict[str, str], *, tag: str | None = None) -> dict[str, Any]:
    if not SEMVER_RE.fullmatch(version):
        raise PinError(f"invalid harness version {version!r}: expected strict semver `X.Y.Z`")
    expected_tag = f"harness-v{version}"
    if tag is not None and tag != expected_tag:
        raise PinError(f"tag {tag!r} does not match version {version!r} (expected {expected_tag!r})")

    targets: dict[str, dict[str, str]] = {}
    for target_key, asset_name in REQUIRED_TARGETS.items():
        if asset_name not in digests:
            raise PinError(f"SHA256SUMS is missing required target asset {asset_name!r}")
        digest = digests[asset_name]
        if not SHA256_HEX_RE.fullmatch(digest):
            raise PinError(f"invalid sha256 digest for {asset_name!r}: {digest!r}")
        targets[target_key] = {"asset": asset_name, "sha256": digest}

    return {
        "version": version,
        "tag": expected_tag,
        "targets": targets,
    }


def is_bootstrap_placeholder(data: Any) -> bool:
    """Return True iff `data` is the exact unpopulated 0.1.0 bootstrap pin placeholder."""
    if not isinstance(data, dict):
        return False
    if set(data.keys()) != {"version", "tag", "targets"}:
        return False
    if data.get("version") != BOOTSTRAP_PLACEHOLDER_VERSION:
        return False
    if data.get("tag") != BOOTSTRAP_PLACEHOLDER_TAG:
        return False
    targets = data.get("targets")
    if not isinstance(targets, dict) or set(targets.keys()) != set(REQUIRED_TARGETS.keys()):
        return False
    for target_key, expected_asset in REQUIRED_TARGETS.items():
        entry = targets.get(target_key)
        if not isinstance(entry, dict) or set(entry.keys()) != {"asset", "sha256"}:
            return False
        if entry.get("asset") != expected_asset or entry.get("sha256") != "":
            return False
    return True


def has_populated_digests(data: Any) -> bool:
    """Return True if any required target in `data` already carries a non-empty sha256 digest."""
    if not isinstance(data, dict):
        return False
    targets = data.get("targets")
    if not isinstance(targets, dict):
        return False
    for target_key in REQUIRED_TARGETS:
        entry = targets.get(target_key)
        if isinstance(entry, dict):
            sha = entry.get("sha256")
            if isinstance(sha, str) and sha != "":
                return True
    return False


def validate_pin(data: Any, *, allow_empty_sha256: bool = False) -> list[str]:
    """Validate a parsed `harness-pin.json` object against the C5 contract.

    When `allow_empty_sha256=True`, empty digests are accepted ONLY for the exact
    unpopulated bootstrap placeholder (`version == "0.1.0"`, `tag == "harness-v0.1.0"`,
    and every required target having `sha256 == ""`). Mixed populated/empty states and
    non-bootstrap empty digests are always rejected.
    """
    errors: list[str] = []
    if not isinstance(data, dict):
        return ["pin root must be a JSON object"]

    expected_top_keys = {"version", "tag", "targets"}
    actual_top_keys = set(data.keys())
    if actual_top_keys != expected_top_keys:
        errors.append(
            f"pin top-level keys must be {sorted(expected_top_keys)}, got {sorted(actual_top_keys)}"
        )

    version = data.get("version")
    tag = data.get("tag")
    if not isinstance(version, str) or not SEMVER_RE.fullmatch(version):
        errors.append(f"pin version must be strict semver `X.Y.Z`, got {version!r}")
    if not isinstance(tag, str):
        errors.append(f"pin tag must be a string, got {tag!r}")
    elif isinstance(version, str) and SEMVER_RE.fullmatch(version) and tag != f"harness-v{version}":
        errors.append(f"pin tag {tag!r} must match `harness-v{version}`")

    targets = data.get("targets")
    if not isinstance(targets, dict):
        errors.append("pin targets must be a JSON object")
        return errors

    if set(targets.keys()) != set(REQUIRED_TARGETS.keys()):
        errors.append(
            f"pin target keys must be {sorted(REQUIRED_TARGETS.keys())}, got {sorted(targets.keys())}"
        )

    allow_bootstrap = allow_empty_sha256 and is_bootstrap_placeholder(data)

    for target_key, expected_asset in REQUIRED_TARGETS.items():
        entry = targets.get(target_key)
        if not isinstance(entry, dict):
            errors.append(f"pin target {target_key!r} must be an object")
            continue
        if set(entry.keys()) != {"asset", "sha256"}:
            errors.append(
                f"pin target {target_key!r} keys must be ['asset', 'sha256'], got {sorted(entry.keys())}"
            )
        if entry.get("asset") != expected_asset:
            errors.append(
                f"pin target {target_key!r} asset must be {expected_asset!r}, got {entry.get('asset')!r}"
            )
        sha = entry.get("sha256")
        if not isinstance(sha, str):
            errors.append(f"pin target {target_key!r} sha256 must be a string")
        elif sha == "" and allow_bootstrap:
            continue
        elif not SHA256_HEX_RE.fullmatch(sha):
            errors.append(
                f"pin target {target_key!r} sha256 must be 64 lowercase hex chars, got {sha!r}"
            )

    return errors


def format_pin_json(pin: dict[str, Any]) -> str:
    return json.dumps(pin, indent=2) + "\n"


def format_markdown_table(pin: dict[str, Any]) -> str:
    lines = [
        "| Target | Asset | SHA-256 |",
        "| --- | --- | --- |",
    ]
    for target_key in REQUIRED_TARGETS:
        entry = pin["targets"][target_key]
        lines.append(f"| `{target_key}` | `{entry['asset']}` | `{entry['sha256']}` |")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--checksums",
        required=True,
        type=Path,
        help="path to the release SHA256SUMS file",
    )
    parser.add_argument(
        "--version",
        required=True,
        help="released harness version (X.Y.Z)",
    )
    parser.add_argument(
        "--tag",
        help="optional release tag to cross-check against `harness-v<version>`",
    )
    parser.add_argument(
        "--pin-file",
        required=True,
        type=Path,
        help="path to bytemark/harness-pin.json to write",
    )
    parser.add_argument(
        "--print-markdown-table",
        action="store_true",
        help="print a Markdown SHA-256 verification table to stdout after updating",
    )
    args = parser.parse_args(argv)

    try:
        checksums_text = args.checksums.read_text(encoding="utf-8")
    except OSError as exc:
        print(f"update_harness_pin: cannot read {args.checksums}: {exc}", file=sys.stderr)
        return 2

    try:
        digests = parse_sha256sums(checksums_text)
        pin = build_pin(args.version, digests, tag=args.tag)
        errors = validate_pin(pin, allow_empty_sha256=False)
        if errors:
            raise PinError("; ".join(errors))
    except PinError as exc:
        print(f"update_harness_pin: {exc}", file=sys.stderr)
        return 1

    try:
        args.pin_file.parent.mkdir(parents=True, exist_ok=True)
        args.pin_file.write_text(format_pin_json(pin), encoding="utf-8")
    except OSError as exc:
        print(f"update_harness_pin: cannot write {args.pin_file}: {exc}", file=sys.stderr)
        return 2

    if args.print_markdown_table:
        sys.stdout.write(format_markdown_table(pin))
    else:
        print(f"Updated {args.pin_file} for {pin['tag']}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
