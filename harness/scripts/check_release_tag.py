#!/usr/bin/env python3
"""Check release tag shapes (FF-0002-3) and the GitHub Latest mark (FF-0002-4).

ADR-0002 invariant 3 allows exactly three tag shapes in this repository:
  - Harness releases: harness-vX.Y.Z (strict semver, no moving harness tag)
  - ByteMark Action releases: vX.Y.Z (strict semver) and vX (moving major, X >= 1)

ADR-0002 invariant 4 requires every harness release to publish with --latest=false
and never hold the GitHub "Latest" release mark.

The v2 engine check (--mode v2-engine) fails a tag that is `v2` or starts with `v2.`
when its action.yml sets the `engine` default to anything but exactly `opencode`. The
harness becomes the default in v3.0.0, so a `v2` tag must keep `opencode`. Other tags
pass without a read of action.yml. .github/workflows/action-tag-check.yml runs the
check when such a `v2` tag is pushed. That run starts after the tag exists, so it reports the mistake and cannot
block the tag. GitHub reads the workflow from the tagged commit, so the check runs
only for tags on commits that contain the workflow file.
When the check fails:
  1. Point the moving `v2` tag back at the last good `v2.x.y` tag, so `@v2` callers
     keep OpenCode.
  2. Publish the `v2` fix again as a new `v2.x.y` from a commit whose action.yml keeps
     `default: "opencode"`, and point `v2` at it.
  3. Delete the bad `v2.x.y` tag only if no published release holds it.

Exit status: 0 on pass, 1 on a policy violation, 2 on bad input or I/O failure.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

HARNESS_TAG_RE = re.compile(r"harness-v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
ACTION_SEMVER_TAG_RE = re.compile(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
ACTION_MAJOR_TAG_RE = re.compile(r"v[1-9][0-9]*")
V2_DEFAULT_ENGINE = "opencode"
WORKSPACE_VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"\s*(?:#.*)?$')


class CheckInputError(Exception):
    """Raised when an input file, Cargo manifest, or JSON payload cannot be parsed."""


def is_harness_tag(tag: str) -> bool:
    return bool(HARNESS_TAG_RE.fullmatch(tag))


def is_action_tag(tag: str) -> bool:
    return bool(ACTION_SEMVER_TAG_RE.fullmatch(tag) or ACTION_MAJOR_TAG_RE.fullmatch(tag))


def is_valid_repo_tag(tag: str) -> bool:
    return is_harness_tag(tag) or is_action_tag(tag)


def harness_version_from_tag(tag: str) -> str | None:
    match = HARNESS_TAG_RE.fullmatch(tag)
    if match is None:
        return None
    return ".".join(match.groups())


def read_workspace_version(cargo_toml: Path) -> str:
    """Read `[workspace.package].version` from a Cargo.toml without Python 3.11+ tomllib."""
    try:
        text = cargo_toml.read_text(encoding="utf-8")
    except OSError as exc:
        raise CheckInputError(f"cannot read {cargo_toml}: {exc}") from exc

    in_workspace_pkg = False
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("[") and line.endswith("]"):
            in_workspace_pkg = line == "[workspace.package]"
            continue
        if in_workspace_pkg:
            match = WORKSPACE_VERSION_RE.match(line)
            if match is not None:
                return match.group(1)

    raise CheckInputError(f"{cargo_toml}: missing [workspace.package] version")


def check_harness_tag(tag: str, cargo_toml: Path | None = None) -> list[str]:
    violations: list[str] = []
    if not is_harness_tag(tag):
        violations.append(
            f"FF-0002-3: harness tag {tag!r} does not match required shape `harness-vX.Y.Z`"
        )
        return violations

    if cargo_toml is not None:
        expected = read_workspace_version(cargo_toml)
        actual = harness_version_from_tag(tag)
        if actual != expected:
            violations.append(
                f"FF-0002-3: harness tag {tag!r} version {actual!r} does not match "
                f"{cargo_toml} workspace version {expected!r}"
            )
    return violations


def check_action_tag(tag: str) -> list[str]:
    if not is_action_tag(tag):
        return [
            f"FF-0002-3: action tag {tag!r} does not match `vX.Y.Z` or moving major `vX`"
        ]
    return []


def is_v2_action_tag(tag: str) -> bool:
    """Match the tags that the v2 engine workflow filters on: `v2` and `v2.**`."""
    return tag == "v2" or tag.startswith("v2.")


def read_engine_default(action_yml: Path) -> str:
    """Return the `default` of the `engine` input in action.yml, exactly as written."""
    try:
        import yaml  # Only this check needs PyYAML; the other modes use the standard library alone.
    except ImportError as exc:
        raise CheckInputError("the v2 engine check needs PyYAML: run `python -m pip install pyyaml`") from exc
    try:
        doc = yaml.safe_load(action_yml.read_text(encoding="utf-8"))
    except OSError as exc:
        raise CheckInputError(f"cannot read {action_yml}: {exc}") from exc
    except yaml.YAMLError as exc:
        raise CheckInputError(f"cannot parse {action_yml} as YAML: {exc}") from exc
    inputs = doc.get("inputs") if isinstance(doc, dict) else None
    engine = inputs.get("engine") if isinstance(inputs, dict) else None
    default = engine.get("default") if isinstance(engine, dict) else None
    if not isinstance(default, str) or not default.strip():
        raise CheckInputError(
            f"{action_yml} has no string `default` for the `engine` input, "
            "so the v2 engine check cannot tell which engine the tag ships"
        )
    return default


def check_v2_engine_default(tag: str, action_yml: Path) -> tuple[list[str], str | None]:
    """Return (violations, engine default); the default is None for a tag outside `v2` and `v2.**`."""
    if not tag.strip() or tag.startswith("refs/"):
        # Neither can be a tag name here, and a skip would report success for a tag nobody checked.
        raise CheckInputError(f"--tag needs a short tag name such as `v2.1.6`, not {tag!r}")
    if not is_v2_action_tag(tag):
        return [], None
    default = read_engine_default(action_yml)
    if default != V2_DEFAULT_ENGINE:
        return [
            f"v2 engine check: tag {tag!r} ships {action_yml} with `engine` default {default!r}. "
            "The harness default belongs to v3.0.0; a v2 tag must keep exactly `opencode`. "
            "See the steps in the docstring of harness/scripts/check_release_tag.py."
        ], default
    return [], default


def parse_tag_lines(text: str) -> list[str]:
    if not text:
        return []
    # Strip only a single trailing newline as produced by `git tag --list`.
    if text.endswith("\r\n"):
        text = text[:-2]
    elif text.endswith("\n"):
        text = text[:-1]
    if not text:
        return []
    return text.split("\n")


def check_all_tags(tags: list[str]) -> list[str]:
    violations: list[str] = []
    for tag in tags:
        if not is_valid_repo_tag(tag):
            violations.append(
                f"FF-0002-3: repository tag {tag!r} does not match `harness-vX.Y.Z`, `vX.Y.Z`, or `vX`"
            )
    return violations


def _extract_graphql_release_nodes(page: dict[str, Any]) -> tuple[list[Any], bool]:
    errors = page.get("errors")
    if errors:
        raise CheckInputError(f"GraphQL release query returned errors: {errors!r}")
    data = page.get("data")
    if not isinstance(data, dict):
        raise CheckInputError("GraphQL release page must contain object `data`")
    repo = data.get("repository")
    if not isinstance(repo, dict):
        raise CheckInputError("GraphQL release page must contain object `data.repository`")
    releases_conn = repo.get("releases")
    if not isinstance(releases_conn, dict):
        raise CheckInputError("GraphQL release page must contain object `data.repository.releases`")
    nodes = releases_conn.get("nodes")
    if not isinstance(nodes, list):
        raise CheckInputError("GraphQL release page must contain array `data.repository.releases.nodes`")
    has_next_page = False
    page_info = releases_conn.get("pageInfo")
    if page_info is not None:
        if not isinstance(page_info, dict):
            raise CheckInputError("GraphQL release page `pageInfo` must be an object")
        raw_has_next = page_info.get("hasNextPage", False)
        if not isinstance(raw_has_next, bool):
            raise CheckInputError("GraphQL release page `pageInfo.hasNextPage` must be a boolean")
        has_next_page = raw_has_next
    return nodes, has_next_page


def parse_releases_json(raw: str) -> list[Any]:
    """Parse release JSON from either `gh release list --json` or `gh api graphql --paginate`.

    Accepts:
    - a single JSON array of `{tagName, isLatest}` objects,
    - a stream of JSON arrays (concatenated pages),
    - one or more GraphQL response objects containing `data.repository.releases.nodes`,
    - a JSON array of GraphQL response objects (as produced by `gh api --paginate --slurp`).
    """
    decoder = json.JSONDecoder()
    idx = 0
    length = len(raw)
    values: list[Any] = []

    while idx < length:
        while idx < length and raw[idx].isspace():
            idx += 1
        if idx >= length:
            break
        try:
            value, end = decoder.raw_decode(raw, idx)
        except ValueError as exc:
            raise CheckInputError(f"invalid release list JSON: {exc}") from exc
        values.append(value)
        idx = end

    if not values:
        raise CheckInputError("invalid release list JSON: empty input")

    releases: list[Any] = []
    saw_graphql = False
    last_has_next_page = False
    for value in values:
        if isinstance(value, list):
            if value and all(
                isinstance(item, dict) and ("data" in item or "errors" in item)
                for item in value
            ):
                saw_graphql = True
                for page in value:
                    nodes, last_has_next_page = _extract_graphql_release_nodes(page)
                    releases.extend(nodes)
            else:
                releases.extend(value)
        elif isinstance(value, dict) and ("data" in value or "errors" in value):
            saw_graphql = True
            nodes, last_has_next_page = _extract_graphql_release_nodes(value)
            releases.extend(nodes)
        else:
            raise CheckInputError(
                "release list JSON must be a release array or paginated GraphQL response"
            )
    if saw_graphql and last_has_next_page:
        raise CheckInputError(
            "GraphQL release pagination ended with hasNextPage=true (incomplete stream)"
        )
    return releases


def _inspect_releases(releases: Any) -> tuple[list[str], set[str], list[str]]:
    if not isinstance(releases, list):
        raise CheckInputError("release list JSON must be an array")

    violations: list[str] = []
    latest_tags: list[str] = []
    seen_tags: set[str] = set()

    for idx, entry in enumerate(releases):
        if not isinstance(entry, dict):
            raise CheckInputError(f"release list entry {idx} must be an object")
        tag_name = entry.get("tagName")
        is_latest = entry.get("isLatest")
        if not isinstance(tag_name, str) or not isinstance(is_latest, bool):
            raise CheckInputError(
                f"release list entry {idx} must have string `tagName` and boolean `isLatest`"
            )
        if "isDraft" in entry and not isinstance(entry["isDraft"], bool):
            raise CheckInputError(f"release list entry {idx} `isDraft` must be a boolean")
        is_draft = entry.get("isDraft")
        if "isPrerelease" in entry and not isinstance(entry["isPrerelease"], bool):
            raise CheckInputError(f"release list entry {idx} `isPrerelease` must be a boolean")
        is_prerelease = entry.get("isPrerelease")

        seen_tags.add(tag_name)

        if is_latest:
            latest_tags.append(tag_name)
            if tag_name.startswith("harness-v"):
                violations.append(
                    f"FF-0002-4: harness release {tag_name!r} has isLatest=true"
                )
            elif not ACTION_SEMVER_TAG_RE.fullmatch(tag_name):
                violations.append(
                    f"FF-0002-4: Latest release {tag_name!r} does not match stable Action tag shape `vX.Y.Z`"
                )
            if is_draft is True:
                violations.append(
                    f"FF-0002-4: Latest release {tag_name!r} is a draft (isDraft=true)"
                )
            if is_prerelease is True:
                violations.append(
                    f"FF-0002-4: Latest release {tag_name!r} is a prerelease (isPrerelease=true)"
                )

    if len(latest_tags) > 1:
        violations.append(
            f"FF-0002-4: multiple releases have isLatest=true: {latest_tags!r}"
        )

    return latest_tags, seen_tags, violations


def resolve_latest_tag(releases: Any) -> tuple[str | None, list[str]]:
    latest_tags, _seen_tags, violations = _inspect_releases(releases)
    if not latest_tags:
        violations.append("FF-0002-4: no release is marked Latest (isLatest=true)")
    if violations:
        return None, violations
    return latest_tags[0], []


def check_not_latest(
    releases: Any,
    *,
    tag: str | None = None,
    expected_latest: str | None = None,
) -> list[str]:
    latest_tags, seen_tags, entry_violations = _inspect_releases(releases)

    violations: list[str] = []

    if tag is not None and not is_harness_tag(tag):
        violations.append(
            f"FF-0002-4: checked tag {tag!r} is not a valid harness tag (`harness-vX.Y.Z`)"
        )

    if expected_latest is not None and not ACTION_SEMVER_TAG_RE.fullmatch(expected_latest):
        violations.append(
            f"FF-0002-4: expected Latest tag {expected_latest!r} does not match stable Action shape `vX.Y.Z`"
        )

    violations.extend(entry_violations)

    if tag is not None and tag not in seen_tags:
        violations.append(
            f"FF-0002-4: published harness release {tag!r} was not found in release list"
        )
    if expected_latest is not None and latest_tags != [expected_latest]:
        violations.append(
            f"FF-0002-4: expected Latest release {expected_latest!r}, found {latest_tags!r}"
        )
    return violations


def _read_text_source(source: str | None) -> str:
    if source is None or source == "-":
        return sys.stdin.read()
    try:
        return Path(source).read_text(encoding="utf-8")
    except OSError as exc:
        raise CheckInputError(f"cannot read {source}: {exc}") from exc


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--mode",
        choices=("harness", "action", "all-tags", "v2-engine"),
        help="FF-0002-3 tag-shape check mode, or v2-engine for the engine default of a v2 tag",
    )
    parser.add_argument(
        "--tag",
        help="tag name to validate (required for --mode harness/action; optional with --check-not-latest)",
    )
    parser.add_argument(
        "--cargo-toml",
        type=Path,
        help="optional harness/Cargo.toml path to verify workspace version matches --tag in harness mode",
    )
    parser.add_argument(
        "--action-yml",
        type=Path,
        help="action.yml path for --mode v2-engine",
    )
    parser.add_argument(
        "--tags-file",
        help="newline-separated tags file for --mode all-tags (default: stdin, or `-` for stdin)",
    )
    parser.add_argument(
        "--check-not-latest",
        metavar="JSON_FILE_OR_STDIN",
        help="FF-0002-4: path to `gh release list --json` or `gh api graphql --paginate` output, or `-` for stdin",
    )
    parser.add_argument(
        "--print-latest",
        metavar="JSON_FILE_OR_STDIN",
        help="FF-0002-4: read release JSON (or `-` for stdin), verify exactly one valid stable Action Latest release, and print its tagName",
    )
    parser.add_argument(
        "--expected-latest",
        help="FF-0002-4: optional expected stable Action tag (`vX.Y.Z`) that must uniquely hold Latest",
    )
    args = parser.parse_args(argv)

    selected_modes = sum(
        1 for value in (args.mode, args.check_not_latest, args.print_latest) if value is not None
    )
    if selected_modes != 1:
        parser.error("specify exactly one of --mode, --check-not-latest, or --print-latest")
    if args.expected_latest is not None and args.check_not_latest is None:
        parser.error("--expected-latest requires --check-not-latest")
    if args.print_latest is not None and (
        args.tag is not None or args.cargo_toml is not None or args.tags_file is not None
    ):
        parser.error("--print-latest does not accept --tag, --cargo-toml, or --tags-file")

    try:
        if args.print_latest is not None:
            raw = _read_text_source(args.print_latest)
            releases = parse_releases_json(raw)
            latest_tag, violations = resolve_latest_tag(releases)
            if violations or latest_tag is None:
                for line in violations:
                    print(line, file=sys.stderr)
                return 1
            print(latest_tag)
            return 0

        if args.check_not_latest is not None:
            raw = _read_text_source(args.check_not_latest)
            releases = parse_releases_json(raw)
            violations = check_not_latest(
                releases,
                tag=args.tag,
                expected_latest=args.expected_latest,
            )
            if violations:
                for line in violations:
                    print(line, file=sys.stderr)
                return 1
            scope = f" (verified {args.tag})" if args.tag else ""
            print(f"FF-0002-4 pass: no harness-v* release is marked Latest{scope}.")
            return 0

        if args.mode == "harness":
            if args.tag is None:
                parser.error("--mode harness requires --tag")
            violations = check_harness_tag(args.tag, cargo_toml=args.cargo_toml)
        elif args.mode == "action":
            if args.tag is None:
                parser.error("--mode action requires --tag")
            violations = check_action_tag(args.tag)
        elif args.mode == "v2-engine":
            if args.tag is None or args.action_yml is None:
                parser.error("--mode v2-engine requires --tag and --action-yml")
            violations, engine_default = check_v2_engine_default(args.tag, args.action_yml)
        else:
            tags = parse_tag_lines(_read_text_source(args.tags_file))
            violations = check_all_tags(tags)
    except CheckInputError as exc:
        print(f"check_release_tag: {exc}", file=sys.stderr)
        return 2

    if violations:
        for line in violations:
            print(line, file=sys.stderr)
        return 1

    if args.mode == "v2-engine":
        if engine_default is None:
            print(f"v2 engine check skipped: {args.tag!r} is not `v2` and does not start with `v2.`.")
        else:
            print(f"v2 engine check pass: tag {args.tag!r} keeps `engine` default {engine_default!r}.")
    elif args.mode == "all-tags":
        print(f"FF-0002-3 pass: validated {len(tags)} repository tag(s).")
    else:
        print(f"FF-0002-3 pass: {args.mode} tag {args.tag!r} is valid.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
