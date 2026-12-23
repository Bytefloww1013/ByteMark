#!/usr/bin/env python3
"""Reusable harness release and pin-bump CLI with selectable plugin validation.

Single source of truth for:
  1. Parsing the releasable optional plugin allowlist from
     `harness/crates/bytemark-review/Cargo.toml` (`[features].default`) while
     strictly excluding `test-provider` and `test-support`.
  2. Validating plugin selections for both local invocations and
     `.github/workflows/harness-release.yml` (`--resolve-plugins`).
  3. Planning (`--dry-run`) and executing harness version bumps, release
     workflow dispatches, pin-bump tracking/updates, and optional Action tags.

Exit status: 0 on success, 1 on validation/policy error, 2 on CLI/I/O/tool error.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import re
import shlex
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_REPO_ROOT = SCRIPT_DIR.parent.parent
DEFAULT_WORKSPACE_CARGO = Path("harness/Cargo.toml")
DEFAULT_CRATE_CARGO = Path("harness/crates/bytemark-review/Cargo.toml")
DEFAULT_PIN_FILE = Path("bytemark/harness-pin.json")
WORKFLOW_FILENAME = "harness-release.yml"
ACCEPT_CATALOG_FLAG = "--accept-catalog-findings"

SEMVER_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
PLUGIN_NAME_RE = re.compile(r"^[a-z0-9][a-z0-9-]*$")
FEATURE_ASSIGN_RE = re.compile(r"^([A-Za-z0-9_-]+)\s*=\s*(.*)$")
STRING_LITERAL_RE = re.compile(r'"([^"\\]*)"')
VERSION_LINE_RE = re.compile(r'^(\s*version\s*=\s*")([^"]+)("(?:\s*#.*)?)$')

FORBIDDEN_PLUGINS: frozenset[str] = frozenset(
    {
        "test-provider",
        "fake-provider",
        "plugin-fake-provider",
        "test-support",
        "github-fixture",
    }
)
FORBIDDEN_DEP_SUBSTRINGS: tuple[str, ...] = (
    "plugin-fake-provider",
    "test-provider",
    "test-support",
    "github-fixture",
)


class ReleaseError(Exception):
    """Raised when validation or release policy fails (exit code 1)."""


class ToolError(Exception):
    """Raised when I/O, manifest loading, or an external command fails (exit code 2)."""


def _load_sibling_module(filename: str, module_name: str) -> Any:
    path = SCRIPT_DIR / filename
    spec = importlib.util.spec_from_file_location(module_name, path)
    if spec is None or spec.loader is None:
        raise ToolError(f"cannot load helper script {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = module
    spec.loader.exec_module(module)
    return module


CHECK_TAG = _load_sibling_module("check_release_tag.py", "bytemark_check_release_tag")
UPDATE_PIN = _load_sibling_module("update_harness_pin.py", "bytemark_update_harness_pin")


@dataclass(frozen=True)
class PluginManifest:
    """Allowlisted selectable releasable plugins parsed from `bytemark-review/Cargo.toml`."""

    default_plugins: tuple[str, ...]
    feature_deps: dict[str, tuple[str, ...]]


@dataclass(frozen=True)
class PluginSelection:
    """Resolved and validated plugin selection plus Cargo/workflow translations."""

    default_plugins: tuple[str, ...]
    selected: tuple[str, ...]
    excluded: tuple[str, ...]
    mode: str
    workflow_input: str
    no_default_features: bool
    cargo_features: str
    cargo_args: tuple[str, ...]
    summary: str

    def to_dict(self) -> dict[str, Any]:
        return {
            "mode": self.mode,
            "selected": list(self.selected),
            "excluded": list(self.excluded),
            "workflow_input": self.workflow_input,
            "no_default_features": self.no_default_features,
            "cargo_features": self.cargo_features,
            "cargo_args": list(self.cargo_args),
            "summary": self.summary,
        }


def _strip_toml_comment(line: str) -> str:
    """Strip an unquoted `# ...` comment from a single TOML line."""
    in_quotes = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and in_quotes:
            escaped = True
            continue
        if ch == '"':
            in_quotes = not in_quotes
            continue
        if ch == "#" and not in_quotes:
            return line[:idx]
    return line


def _parse_toml_string_array(raw: str, *, context: str) -> tuple[str, ...]:
    """Parse a TOML string array like `["a", "b"]` without requiring Python 3.11+ tomllib."""
    text = raw.strip()
    if not (text.startswith("[") and text.endswith("]")):
        raise ToolError(f"{context}: expected TOML array `[...]`, got {raw!r}")
    inner = text[1:-1].strip()
    if not inner:
        return ()

    items: list[str] = []
    pos = 0
    length = len(inner)
    while pos < length:
        while pos < length and inner[pos] in " \t\r\n":
            pos += 1
        if pos >= length:
            break
        match = STRING_LITERAL_RE.match(inner, pos)
        if match is None:
            raise ToolError(f"{context}: expected quoted string in array near {inner[pos:pos + 24]!r}")
        items.append(match.group(1))
        pos = match.end()
        while pos < length and inner[pos] in " \t\r\n":
            pos += 1
        if pos < length:
            if inner[pos] != ",":
                raise ToolError(f"{context}: expected `,` in array near {inner[pos:pos + 24]!r}")
            pos += 1
    return tuple(items)


def load_plugin_manifest(crate_cargo_toml: Path) -> PluginManifest:
    """Read `[features]` from `bytemark-review/Cargo.toml` as the single source of truth."""
    try:
        raw_text = crate_cargo_toml.read_text(encoding="utf-8")
    except OSError as exc:
        raise ToolError(f"cannot read {crate_cargo_toml}: {exc}") from exc

    features: dict[str, tuple[str, ...]] = {}
    in_features = False
    pending_key: str | None = None
    pending_buf: list[str] = []

    for line_no, raw_line in enumerate(raw_text.splitlines(), start=1):
        cleaned = _strip_toml_comment(raw_line).strip()
        if not cleaned:
            continue
        if pending_key is None and cleaned.startswith("[") and cleaned.endswith("]"):
            in_features = cleaned == "[features]"
            continue
        if not in_features:
            continue

        if pending_key is not None:
            pending_buf.append(cleaned)
            joined = " ".join(pending_buf)
            if "]" in cleaned:
                features[pending_key] = _parse_toml_string_array(
                    joined,
                    context=f"{crate_cargo_toml}:{line_no} feature {pending_key!r}",
                )
                pending_key = None
                pending_buf = []
            continue

        match = FEATURE_ASSIGN_RE.match(cleaned)
        if match is None:
            raise ToolError(f"{crate_cargo_toml}:{line_no}: unexpected line in [features]: {cleaned!r}")
        key, rhs = match.groups()
        if key in features:
            raise ToolError(f"{crate_cargo_toml}:{line_no}: duplicate feature {key!r}")
        rhs_stripped = rhs.strip()
        if "[" in rhs_stripped and "]" not in rhs_stripped:
            pending_key = key
            pending_buf = [rhs_stripped]
        else:
            features[key] = _parse_toml_string_array(
                rhs_stripped,
                context=f"{crate_cargo_toml}:{line_no} feature {key!r}",
            )

    if pending_key is not None:
        raise ToolError(f"{crate_cargo_toml}: unterminated array for feature {pending_key!r}")

    if "default" not in features:
        raise ToolError(f"{crate_cargo_toml}: [features] is missing `default`")

    default_plugins = features["default"]
    if not default_plugins:
        raise ToolError(f"{crate_cargo_toml}: [features].default must list selectable releasable plugins")

    seen: set[str] = set()
    for plugin in default_plugins:
        if plugin in seen:
            raise ToolError(f"{crate_cargo_toml}: duplicate plugin {plugin!r} in [features].default")
        seen.add(plugin)
        if not PLUGIN_NAME_RE.fullmatch(plugin):
            raise ToolError(f"{crate_cargo_toml}: invalid feature identifier {plugin!r} in [features].default")
        if plugin in FORBIDDEN_PLUGINS:
            raise ToolError(f"{crate_cargo_toml}: forbidden test feature {plugin!r} must not be in [features].default")
        if plugin not in features:
            raise ToolError(f"{crate_cargo_toml}: default plugin {plugin!r} has no feature definition")
        deps = features[plugin]
        if not deps or not any(dep.startswith("dep:plugin-") for dep in deps):
            raise ToolError(
                f"{crate_cargo_toml}: selectable plugin feature {plugin!r} must enable a `dep:plugin-*` dependency"
            )
        for dep in deps:
            if any(bad in dep for bad in FORBIDDEN_DEP_SUBSTRINGS):
                raise ToolError(
                    f"{crate_cargo_toml}: selectable plugin feature {plugin!r} references forbidden dependency {dep!r}"
                )

    return PluginManifest(
        default_plugins=default_plugins,
        feature_deps={name: features[name] for name in default_plugins},
    )


def _validate_plugin_token(token: str, manifest: PluginManifest, *, source: str) -> str:
    if any(ch in token for ch in ("\n", "\r", "\x00")):
        raise ReleaseError(f"{source}: control characters are not allowed in plugin input")
    cleaned = token.strip(" ")
    if not cleaned:
        raise ReleaseError(f"{source}: empty plugin name is not allowed")
    if cleaned in ("default", "none"):
        raise ReleaseError(
            f"{source}: {cleaned!r} must be passed alone to --plugins, not combined with plugin names"
        )
    if not PLUGIN_NAME_RE.fullmatch(cleaned):
        raise ReleaseError(
            f"{source}: invalid plugin name {cleaned!r}; only lowercase ASCII letters, digits, and `-` are allowed"
        )
    if cleaned in FORBIDDEN_PLUGINS:
        raise ReleaseError(
            f"{source}: plugin {cleaned!r} is test-only and strictly excluded from release builds"
        )
    if cleaned not in manifest.feature_deps:
        allowed = ", ".join(manifest.default_plugins)
        raise ReleaseError(f"{source}: unknown releasable plugin {cleaned!r} (allowed: {allowed})")
    return cleaned


def resolve_plugins(
    manifest: PluginManifest,
    *,
    raw_plugins: str | None = None,
    include_plugins: Sequence[str] = (),
    exclude_plugins: Sequence[str] = (),
) -> PluginSelection:
    """Validate and resolve selectable plugins against `manifest`."""
    if raw_plugins is not None and any(ch in raw_plugins for ch in ("\n", "\r", "\x00")):
        raise ReleaseError("plugins input must be a single line without control characters")

    stripped = "" if raw_plugins is None else raw_plugins.strip(" ")
    if stripped in ("", "default"):
        selected_set: set[str] = set(manifest.default_plugins)
    elif stripped == "none":
        selected_set = set()
    else:
        selected_set = set()
        for part in stripped.split(","):
            name = _validate_plugin_token(part, manifest, source="plugins")
            if name in selected_set:
                raise ReleaseError(f"plugins: duplicate plugin {name!r}")
            selected_set.add(name)

    included: set[str] = set()
    for raw_inc in include_plugins:
        name = _validate_plugin_token(raw_inc, manifest, source="--include-plugin")
        if name in included:
            raise ReleaseError(f"--include-plugin: duplicate plugin {name!r}")
        included.add(name)

    excluded_req: set[str] = set()
    for raw_exc in exclude_plugins:
        name = _validate_plugin_token(raw_exc, manifest, source="--exclude-plugin")
        if name in excluded_req:
            raise ReleaseError(f"--exclude-plugin: duplicate plugin {name!r}")
        excluded_req.add(name)

    conflict = sorted(included & excluded_req)
    if conflict:
        raise ReleaseError(
            f"conflicting plugin flags: {', '.join(conflict)} passed to both --include-plugin and --exclude-plugin"
        )

    selected_set |= included
    selected_set -= excluded_req

    # Preserve canonical manifest order for deterministic output and Cargo flags.
    selected = tuple(p for p in manifest.default_plugins if p in selected_set)
    excluded = tuple(p for p in manifest.default_plugins if p not in selected_set)

    if selected == manifest.default_plugins:
        mode = "default"
        workflow_input = "default"
        no_default_features = False
        cargo_features = ""
        cargo_args: tuple[str, ...] = ()
        summary = f"default ({', '.join(selected)})"
    elif not selected:
        mode = "none"
        workflow_input = "none"
        no_default_features = True
        cargo_features = ""
        cargo_args = ("--no-default-features",)
        summary = f"none (core plugins only; excluded: {', '.join(excluded)})"
    else:
        mode = "custom"
        workflow_input = ",".join(selected)
        no_default_features = True
        cargo_features = workflow_input
        cargo_args = ("--no-default-features", "--features", cargo_features)
        summary = f"custom ({', '.join(selected)}; excluded: {', '.join(excluded)})"

    return PluginSelection(
        default_plugins=manifest.default_plugins,
        selected=selected,
        excluded=excluded,
        mode=mode,
        workflow_input=workflow_input,
        no_default_features=no_default_features,
        cargo_features=cargo_features,
        cargo_args=cargo_args,
        summary=summary,
    )


def write_github_output(path: Path, selection: PluginSelection) -> None:
    """Append strictly single-line plugin outputs to `$GITHUB_OUTPUT`."""
    outputs = {
        "plugins_mode": selection.mode,
        "plugins_csv": ",".join(selection.selected),
        "plugins_summary": selection.summary,
        "excluded_plugins": ", ".join(selection.excluded) if selection.excluded else "none",
        "no_default_features": "true" if selection.no_default_features else "false",
        "cargo_features": selection.cargo_features,
    }
    lines: list[str] = []
    for key, value in outputs.items():
        if "\n" in value or "\r" in value:
            raise ToolError(f"refusing multiline GITHUB_OUTPUT value for {key!r}")
        lines.append(f"{key}={value}\n")
    try:
        with path.open("a", encoding="utf-8") as fh:
            fh.writelines(lines)
    except OSError as exc:
        raise ToolError(f"cannot write GitHub output file {path}: {exc}") from exc


def bump_semver(current: str, part: str) -> str:
    """Increment `X.Y.Z` by `patch`, `minor`, or `major`."""
    match = SEMVER_RE.fullmatch(current)
    if match is None:
        raise ReleaseError(f"current workspace version {current!r} is not strict semver `X.Y.Z`")
    major, minor, patch = (int(group) for group in match.groups())
    if part == "patch":
        return f"{major}.{minor}.{patch + 1}"
    if part == "minor":
        return f"{major}.{minor + 1}.0"
    if part == "major":
        return f"{major + 1}.0.0"
    raise ReleaseError(f"unknown bump level {part!r}; expected patch, minor, or major")


def resolve_target_version(
    workspace_cargo: Path,
    *,
    explicit_version: str | None,
    bump: str | None,
) -> tuple[str, str, str]:
    """Return `(current_version, target_version, tag)` validated against FF-0002-3."""
    if explicit_version and bump:
        raise ReleaseError("specify either --version or --bump, not both")
    try:
        current = CHECK_TAG.read_workspace_version(workspace_cargo)
    except CHECK_TAG.CheckInputError as exc:
        raise ToolError(str(exc)) from exc

    if bump is not None:
        target = bump_semver(current, bump)
    elif explicit_version is not None:
        target = explicit_version.strip()
        if not SEMVER_RE.fullmatch(target):
            raise ReleaseError(
                f"invalid --version {explicit_version!r}: expected strict semver `X.Y.Z` (without `v` or `harness-v` prefix)"
            )
    else:
        target = current

    tag = f"harness-v{target}"
    violations = CHECK_TAG.check_harness_tag(tag)
    if violations:
        raise ReleaseError("; ".join(violations))
    return current, target, tag


def resolve_action_tags(action_version: str | None) -> tuple[str | None, str | None]:
    """Validate optional `--action-version X.Y.Z` and return `(vX.Y.Z, vX_or_none)`."""
    if action_version is None:
        return None, None
    cleaned = action_version.strip()
    if not SEMVER_RE.fullmatch(cleaned):
        raise ReleaseError(f"invalid --action-version {action_version!r}: expected strict semver `X.Y.Z`")
    semver_tag = f"v{cleaned}"
    violations = CHECK_TAG.check_action_tag(semver_tag)
    if violations:
        raise ReleaseError("; ".join(violations))
    major = int(cleaned.split(".", 1)[0])
    major_tag = f"v{major}" if major >= 1 else None
    return semver_tag, major_tag


def update_workspace_cargo_version(workspace_cargo: Path, new_version: str) -> bool:
    """Update `[workspace.package].version` in `harness/Cargo.toml`. Returns True if changed."""
    if not SEMVER_RE.fullmatch(new_version):
        raise ReleaseError(f"invalid harness version {new_version!r}")
    try:
        original = workspace_cargo.read_text(encoding="utf-8")
    except OSError as exc:
        raise ToolError(f"cannot read {workspace_cargo}: {exc}") from exc

    lines = original.splitlines(keepends=True)
    in_workspace_pkg = False
    replaced = False
    changed = False

    for idx, raw_line in enumerate(lines):
        stripped = raw_line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            in_workspace_pkg = stripped == "[workspace.package]"
            continue
        if in_workspace_pkg:
            body = raw_line.rstrip("\r\n")
            eol = raw_line[len(body) :]
            match = VERSION_LINE_RE.match(body)
            if match is not None:
                prefix, old_ver, suffix = match.groups()
                replaced = True
                if old_ver != new_version:
                    lines[idx] = f"{prefix}{new_version}{suffix}{eol}"
                    changed = True
                break

    if not replaced:
        raise ToolError(f"{workspace_cargo}: missing [workspace.package] version")

    if changed:
        try:
            workspace_cargo.write_text("".join(lines), encoding="utf-8")
        except OSError as exc:
            raise ToolError(f"cannot write {workspace_cargo}: {exc}") from exc
    return changed


def _run_cmd(
    cmd: Sequence[str],
    *,
    cwd: Path,
    capture: bool = True,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    try:
        proc = subprocess.run(
            list(cmd),
            cwd=cwd,
            capture_output=capture,
            text=True,
            check=False,
        )
    except OSError as exc:
        raise ToolError(f"failed to run {cmd[0]!r}: {exc}") from exc
    if check and proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise ToolError(f"command failed (exit {proc.returncode}): {shlex.join(cmd)}\n{detail}")
    return proc


def _display_path(path: Path, repo_root: Path) -> str:
    try:
        return str(path.resolve().relative_to(repo_root.resolve()))
    except ValueError:
        return str(path)


def _helper_script_arg(filename: str, repo_root: Path) -> str:
    return _display_path(SCRIPT_DIR / filename, repo_root)


def _gh_repo_args(repo_slug: str | None) -> list[str]:
    return ["--repo", repo_slug] if repo_slug else []


def _build_cargo_update_cmd(workspace_cargo_arg: str) -> list[str]:
    return ["cargo", "update", "--workspace", "--manifest-path", workspace_cargo_arg]


def _build_cargo_metadata_cmd(workspace_cargo_arg: str) -> list[str]:
    return [
        "cargo",
        "metadata",
        "--format-version",
        "1",
        "--manifest-path",
        workspace_cargo_arg,
        "--locked",
    ]


def _build_check_harness_tag_cmd(
    check_tag_script_arg: str,
    tag: str,
    workspace_cargo_arg: str,
) -> list[str]:
    return [
        "python3",
        check_tag_script_arg,
        "--mode",
        "harness",
        "--tag",
        tag,
        "--cargo-toml",
        workspace_cargo_arg,
    ]


def _build_bump_pr_title(target_version: str) -> str:
    return f"chore(harness): bump harness version to {target_version}"


def _build_bump_pr_body(
    target_version: str, tag: str, selection: PluginSelection, accepted: Sequence[str] = ()
) -> str:
    body = (
        f"Bump harness workspace version to `{target_version}` for release `{tag}` "
        f"(plugins: `{selection.summary}`)."
    )
    if accepted:
        # In a code block, because the lines hold text from models.dev. Each starts with "- ", so none can close it.
        body += "\n".join(
            [f"\n\nModel catalog findings accepted with `{ACCEPT_CATALOG_FLAG}`:\n", "```text", *accepted, "```"]
        )
    return body


def _build_catalog_check_cmd(check_catalog_script_arg: str) -> list[str]:
    return ["python3", check_catalog_script_arg, "--repo-root", "."]


def _run_catalog_check(repo_root: Path, *, accept: bool) -> list[str]:
    """Run `check_model_catalog.py`. Stop the release unless nothing differs or the maintainer accepts the result.

    The maintainer can accept findings and an unreachable models.dev, but not a check that could not compare every
    row. Returns the accepted lines (empty when nothing differs) for the version-bump PR text.
    """
    cmd = _build_catalog_check_cmd(_helper_script_arg("check_model_catalog.py", repo_root))
    proc = _run_cmd(cmd, cwd=repo_root, check=False)
    if proc.returncode == 0:
        return []
    findings = [line for line in proc.stdout.splitlines() if line.startswith("- ")]
    errors = [f"- {line}" for line in proc.stderr.strip().splitlines()]
    if proc.returncode == 1 and findings:
        problem = "the model catalog check found rows that differ from models.dev:"
        how = f"Fix the rows, or pass {ACCEPT_CATALOG_FLAG} to go on and list these findings in the version PR."
    elif proc.returncode == 3:
        findings += errors
        problem = "the model catalog check could not reach models.dev:"
        how = f"Run it again when models.dev can be reached, or pass {ACCEPT_CATALOG_FLAG} to go on and say so in the version PR."
    elif proc.returncode == 2:
        problem = "the model catalog check could not compare every row:"
        raise ReleaseError("\n".join([problem, *findings, *errors, "Fix the cause, then run the release again."]))
    else:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise ToolError(f"command failed (exit {proc.returncode}): {shlex.join(cmd)}\n{detail}")
    if not accept:
        raise ReleaseError("\n".join([problem, *findings, how]))
    print("\n".join([f"Going on with {ACCEPT_CATALOG_FLAG}: {problem}", *findings]))
    return findings


def _build_bump_git_cmds(
    *,
    bump_branch: str,
    workspace_cargo_arg: str,
    workspace_lock_arg: str,
    target_version: str,
) -> list[list[str]]:
    return [
        ["git", "checkout", "-b", bump_branch],
        ["git", "add", workspace_cargo_arg, workspace_lock_arg],
        ["git", "commit", "-m", _build_bump_pr_title(target_version)],
        ["git", "push", "-u", "origin", bump_branch],
    ]


def _build_bump_pr_create_cmd(
    *,
    repo_slug: str | None,
    base_branch: str,
    bump_branch: str,
    target_version: str,
    tag: str,
    selection: PluginSelection,
    accepted: Sequence[str] = (),
) -> list[str]:
    return [
        "gh",
        "pr",
        "create",
        *_gh_repo_args(repo_slug),
        "--base",
        base_branch,
        "--head",
        bump_branch,
        "--title",
        _build_bump_pr_title(target_version),
        "--body",
        _build_bump_pr_body(target_version, tag, selection, accepted),
    ]


def _build_dispatch_cmd(
    *,
    repo_slug: str | None,
    dispatch_ref: str,
    tag: str,
    selection: PluginSelection,
) -> list[str]:
    return [
        "gh",
        "workflow",
        "run",
        WORKFLOW_FILENAME,
        *_gh_repo_args(repo_slug),
        "--ref",
        dispatch_ref,
        "-f",
        f"tag={tag}",
        "-f",
        f"plugins={selection.workflow_input}",
    ]


def _build_watch_run_cmd(run_id: str | int, repo_slug: str | None) -> list[str]:
    return ["gh", "run", "watch", str(run_id), *_gh_repo_args(repo_slug), "--exit-status"]


def _build_update_pin_cmd(
    *,
    update_pin_script_arg: str,
    checksums: Path,
    target_version: str,
    tag: str,
    pin_file_arg: str,
) -> list[str]:
    return [
        "python3",
        update_pin_script_arg,
        "--checksums",
        str(checksums),
        "--version",
        target_version,
        "--tag",
        tag,
        "--pin-file",
        pin_file_arg,
        "--print-markdown-table",
    ]


def _build_pin_pr_list_cmd(repo_slug: str | None, pin_branch: str) -> list[str]:
    return [
        "gh",
        "pr",
        "list",
        *_gh_repo_args(repo_slug),
        "--head",
        pin_branch,
        "--state",
        "open",
        "--json",
        "number,url,title,headRefName",
    ]


def _build_check_action_tag_cmd(check_tag_script_arg: str, action_semver_tag: str) -> list[str]:
    return [
        "python3",
        check_tag_script_arg,
        "--mode",
        "action",
        "--tag",
        action_semver_tag,
    ]


def _build_check_v2_engine_cmd(check_tag_script_arg: str, action_semver_tag: str) -> list[str]:
    return [
        "python3",
        check_tag_script_arg,
        "--mode",
        "v2-engine",
        "--tag",
        action_semver_tag,
        "--action-yml",
        "action.yml",
    ]


def _build_action_tag_create_cmd(action_semver_tag: str) -> list[str]:
    return ["git", "tag", "-a", action_semver_tag, "-m", f"Release {action_semver_tag}"]


def _build_action_tag_push_cmd(action_semver_tag: str) -> list[str]:
    return ["git", "push", "origin", action_semver_tag]


def _build_action_major_tag_cmds(action_semver_tag: str, action_major_tag: str) -> list[list[str]]:
    return [
        ["git", "tag", "-f", action_major_tag, action_semver_tag],
        ["git", "push", "--force", "origin", action_major_tag],
    ]


def _build_action_release_list_cmd(repo_slug: str | None) -> list[str]:
    return [
        "gh",
        "release",
        "list",
        *_gh_repo_args(repo_slug),
        "--limit",
        "1000",
        "--json",
        "tagName,isDraft",
    ]


def _build_action_release_create_cmd(
    *,
    action_semver_tag: str,
    repo_slug: str | None,
    tag: str,
    selection: PluginSelection,
    latest: bool = True,
) -> list[str]:
    return [
        "gh",
        "release",
        "create",
        action_semver_tag,
        *_gh_repo_args(repo_slug),
        f"--latest={'true' if latest else 'false'}",
        "--title",
        action_semver_tag,
        "--notes",
        f"ByteMark Action release `{action_semver_tag}` pinning harness `{tag}` ({selection.summary}).",
    ]


def _build_followup_dispatch_cmd(
    *,
    release_script_arg: str,
    target_version: str,
    selection: PluginSelection,
    dispatch_ref: str,
    repo_slug: str | None,
    wait: bool,
) -> str:
    cmd = [
        "python3",
        release_script_arg,
        "--stage",
        "dispatch",
        "--skip-bump",
        "--version",
        target_version,
    ]
    if selection.mode != "default":
        cmd.extend(["--plugins", selection.workflow_input])
    if dispatch_ref != "main":
        cmd.extend(["--ref", dispatch_ref])
    if repo_slug:
        cmd.extend(["--repo", repo_slug])
    if wait:
        cmd.append("--wait")
    return shlex.join(cmd)


def _build_followup_pin_cmd(
    *,
    release_script_arg: str,
    target_version: str,
    repo_slug: str | None,
    pin_file: Path,
    repo_root: Path,
) -> str:
    cmd = [
        "python3",
        release_script_arg,
        "--stage",
        "pin",
        "--version",
        target_version,
    ]
    if repo_slug:
        cmd.extend(["--repo", repo_slug])
    default_pin = (repo_root / DEFAULT_PIN_FILE).resolve()
    if pin_file.resolve() != default_pin:
        cmd.extend(["--pin-file", _display_path(pin_file, repo_root)])
    cmd.append("--wait")
    return shlex.join(cmd)


def _build_followup_action_cmd(
    *,
    release_script_arg: str,
    target_version: str,
    action_version: str,
    selection: PluginSelection,
    repo_slug: str | None,
    pin_file: Path,
    repo_root: Path,
) -> str:
    cmd = [
        "python3",
        release_script_arg,
        "--stage",
        "action",
        "--version",
        target_version,
        "--action-version",
        action_version,
        "--tag-action",
    ]
    if selection.mode != "default":
        cmd.extend(["--plugins", selection.workflow_input])
    if repo_slug:
        cmd.extend(["--repo", repo_slug])
    default_pin = (repo_root / DEFAULT_PIN_FILE).resolve()
    if pin_file.resolve() != default_pin:
        cmd.extend(["--pin-file", _display_path(pin_file, repo_root)])
    return shlex.join(cmd)


def _run_helper_cmd(cmd: Sequence[str], *, cwd: Path, capture: bool = True) -> subprocess.CompletedProcess[str]:
    proc = _run_cmd(cmd, cwd=cwd, capture=capture, check=False)
    if proc.returncode == 1:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise ReleaseError(detail or f"validation failed: {shlex.join(cmd)}")
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise ToolError(f"command failed (exit {proc.returncode}): {shlex.join(cmd)}\n{detail}")
    return proc


def sync_cargo_lock_and_verify(
    repo_root: Path,
    workspace_cargo: Path,
    tag: str,
) -> None:
    """Refresh workspace entries in `harness/Cargo.lock` and verify `--locked` + FF-0002-3."""
    workspace_cargo_arg = _display_path(workspace_cargo, repo_root)
    check_tag_script_arg = _helper_script_arg("check_release_tag.py", repo_root)
    _run_cmd(_build_cargo_update_cmd(workspace_cargo_arg), cwd=repo_root)
    _run_cmd(_build_cargo_metadata_cmd(workspace_cargo_arg), cwd=repo_root)
    _run_helper_cmd(
        _build_check_harness_tag_cmd(check_tag_script_arg, tag, workspace_cargo_arg),
        cwd=repo_root,
    )


def build_release_plan(
    *,
    current_version: str,
    target_version: str,
    tag: str,
    selection: PluginSelection,
    stage: str,
    skip_bump: bool,
    local_only: bool,
    base_branch: str,
    dispatch_ref: str,
    bump_branch: str,
    repo_slug: str | None,
    checksums: Path | None,
    pin_file: Path,
    action_semver_tag: str | None,
    action_major_tag: str | None,
    wait: bool,
    repo_root: Path = DEFAULT_REPO_ROOT,
    workspace_cargo: Path | None = None,
) -> dict[str, Any]:
    """Construct a deterministic, JSON-serializable execution plan."""
    version_bump_needed = target_version != current_version
    do_bump = (stage in ("all", "bump")) and not skip_bump and version_bump_needed
    do_dispatch = stage in ("all", "dispatch")
    do_pin = stage in ("all", "pin")
    pin_branch = f"chore/bump-harness-pin-{target_version}"

    resolved_workspace_cargo = workspace_cargo or (repo_root / DEFAULT_WORKSPACE_CARGO)
    workspace_cargo_arg = _display_path(resolved_workspace_cargo, repo_root)
    workspace_lock_arg = _display_path(resolved_workspace_cargo.parent / "Cargo.lock", repo_root)
    pin_file_arg = _display_path(pin_file, repo_root)
    check_tag_script_arg = _helper_script_arg("check_release_tag.py", repo_root)
    update_pin_script_arg = _helper_script_arg("update_harness_pin.py", repo_root)

    steps: list[dict[str, Any]] = []
    if do_bump:
        bump_cmds = [
            f"edit {workspace_cargo_arg} ([workspace.package] version {current_version} -> {target_version})",
            shlex.join(_build_cargo_update_cmd(workspace_cargo_arg)),
            shlex.join(_build_cargo_metadata_cmd(workspace_cargo_arg)),
            shlex.join(_build_check_harness_tag_cmd(check_tag_script_arg, tag, workspace_cargo_arg)),
        ]
        if not local_only:
            check_catalog_script_arg = _helper_script_arg("check_model_catalog.py", repo_root)
            bump_cmds.insert(0, shlex.join(_build_catalog_check_cmd(check_catalog_script_arg)))
            for git_cmd in _build_bump_git_cmds(
                bump_branch=bump_branch,
                workspace_cargo_arg=workspace_cargo_arg,
                workspace_lock_arg=workspace_lock_arg,
                target_version=target_version,
            ):
                bump_cmds.append(shlex.join(git_cmd))
            bump_cmds.append(
                shlex.join(
                    _build_bump_pr_create_cmd(
                        repo_slug=repo_slug,
                        base_branch=base_branch,
                        bump_branch=bump_branch,
                        target_version=target_version,
                        tag=tag,
                        selection=selection,
                    )
                )
            )
        steps.append(
            {
                "stage": "bump",
                "summary": f"Bump harness workspace version {current_version} -> {target_version}"
                + (" (local only)" if local_only else f" on branch {bump_branch}"),
                "commands": bump_cmds,
            }
        )
    elif stage in ("all", "bump"):
        reason = "skipped via --skip-bump" if skip_bump else f"{workspace_cargo_arg} is already at {target_version}"
        steps.append(
            {
                "stage": "bump",
                "summary": f"No version bump needed ({reason})",
                "commands": [
                    shlex.join(_build_check_harness_tag_cmd(check_tag_script_arg, tag, workspace_cargo_arg))
                ],
            }
        )

    if do_dispatch:
        dispatch_cmds = [
            shlex.join(
                _build_dispatch_cmd(
                    repo_slug=repo_slug,
                    dispatch_ref=dispatch_ref,
                    tag=tag,
                    selection=selection,
                )
            )
        ]
        if wait:
            dispatch_cmds.append(shlex.join(_build_watch_run_cmd("<run-id>", repo_slug)))
        steps.append(
            {
                "stage": "dispatch",
                "summary": f"Dispatch {WORKFLOW_FILENAME} for {tag} (plugins={selection.workflow_input})",
                "commands": dispatch_cmds,
            }
        )

    if do_pin:
        if checksums is not None:
            pin_cmd = _build_update_pin_cmd(
                update_pin_script_arg=update_pin_script_arg,
                checksums=checksums,
                target_version=target_version,
                tag=tag,
                pin_file_arg=pin_file_arg,
            )
            steps.append(
                {
                    "stage": "pin",
                    "summary": f"Update {pin_file_arg} from {checksums}",
                    "commands": [shlex.join(pin_cmd)],
                }
            )
        else:
            pr_list_cmd = _build_pin_pr_list_cmd(repo_slug, pin_branch)
            steps.append(
                {
                    "stage": "pin",
                    "summary": f"Locate bytemark-pin-bot pin-bump PR for branch {pin_branch}",
                    "commands": [shlex.join(pr_list_cmd)],
                }
            )

    action_commands: list[str] = []
    if action_semver_tag is not None:
        action_commands.append(
            shlex.join(_build_check_action_tag_cmd(check_tag_script_arg, action_semver_tag))
        )
        if CHECK_TAG.is_v2_action_tag(action_semver_tag):
            action_commands.append(
                shlex.join(_build_check_v2_engine_cmd(check_tag_script_arg, action_semver_tag))
            )
        action_commands.append(shlex.join(_build_action_tag_create_cmd(action_semver_tag)))
        action_commands.append(shlex.join(_build_action_tag_push_cmd(action_semver_tag)))
        action_commands.append(
            shlex.join(
                _build_action_release_create_cmd(
                    action_semver_tag=action_semver_tag,
                    repo_slug=repo_slug,
                    tag=tag,
                    selection=selection,
                )
            )
        )
        # The major tag moves last, so it never points at a version that has no release.
        if action_major_tag is not None:
            for tag_cmd in _build_action_major_tag_cmds(action_semver_tag, action_major_tag):
                action_commands.append(shlex.join(tag_cmd))
        steps.append(
            {
                "stage": "action-release",
                "summary": f"Cut ByteMark Action release {action_semver_tag}"
                + (f" and move {action_major_tag}" if action_major_tag else ""),
                "commands": action_commands,
            }
        )

    return {
        "current_version": current_version,
        "target_version": target_version,
        "tag": tag,
        "version_bump_needed": version_bump_needed,
        "stage": stage,
        "base_branch": base_branch,
        "dispatch_ref": dispatch_ref,
        "bump_branch": bump_branch,
        "pin_branch": pin_branch,
        "repo": repo_slug,
        "plugins": selection.to_dict(),
        "action_release": {
            "semver_tag": action_semver_tag,
            "major_tag": action_major_tag,
            "commands": action_commands,
        },
        "steps": steps,
    }


def format_plan_text(plan: dict[str, Any], *, dry_run: bool) -> str:
    plugins = plan["plugins"]
    cargo_preview = (
        "default features"
        if not plugins["cargo_args"]
        else " ".join(plugins["cargo_args"])
    )
    lines = [
        f"Harness release plan ({'dry-run' if dry_run else 'live'}):",
        f"  current version : {plan['current_version']}",
        f"  target version  : {plan['target_version']} (tag: {plan['tag']})",
        f"  stage           : {plan['stage']}",
        f"  dispatch ref    : {plan['dispatch_ref']}",
        f"  plugin mode     : {plugins['mode']}",
        f"  plugins input   : {plugins['workflow_input']}",
        f"  compiled plugins: {', '.join(plugins['selected']) if plugins['selected'] else 'none (core plugins only)'}",
        f"  excluded plugins: {', '.join(plugins['excluded']) if plugins['excluded'] else 'none'}",
        f"  cargo features  : {cargo_preview}",
        "",
        "Steps:",
    ]
    for idx, step in enumerate(plan["steps"], start=1):
        lines.append(f"  {idx}. [{step['stage']}] {step['summary']}")
        for cmd in step["commands"]:
            lines.append(f"       $ {cmd}")
    return "\n".join(lines) + "\n"


def _check_tag_does_not_exist(repo_root: Path, tag: str) -> None:
    proc = _run_cmd(["git", "rev-parse", "-q", "--verify", f"refs/tags/{tag}"], cwd=repo_root, check=False)
    if proc.returncode == 0:
        raise ReleaseError(f"tag {tag!r} already exists locally; harness tags are immutable and never move")


def _execute_bump_stage(
    repo_root: Path,
    workspace_cargo: Path,
    *,
    current_version: str,
    target_version: str,
    tag: str,
    selection: PluginSelection,
    base_branch: str,
    bump_branch: str,
    repo_slug: str | None,
    local_only: bool,
    accept_catalog_findings: bool = False,
) -> bool:
    """Perform the version bump stage. Returns True if a bump was created/modified."""
    workspace_cargo_arg = _display_path(workspace_cargo, repo_root)
    workspace_lock_arg = _display_path(workspace_cargo.parent / "Cargo.lock", repo_root)
    check_tag_script_arg = _helper_script_arg("check_release_tag.py", repo_root)

    if target_version == current_version:
        _run_helper_cmd(
            _build_check_harness_tag_cmd(check_tag_script_arg, tag, workspace_cargo_arg),
            cwd=repo_root,
        )
        print(f"{workspace_cargo_arg} is already at {target_version}; no version bump needed.")
        return False

    git_cmds = _build_bump_git_cmds(
        bump_branch=bump_branch,
        workspace_cargo_arg=workspace_cargo_arg,
        workspace_lock_arg=workspace_lock_arg,
        target_version=target_version,
    )

    if not local_only:
        status = _run_cmd(["git", "status", "--porcelain"], cwd=repo_root).stdout.strip()
        if status:
            raise ReleaseError(
                "working tree has uncommitted changes; commit/stash them or pass --local-only before bumping"
            )
        accepted = _run_catalog_check(repo_root, accept=accept_catalog_findings)
        _run_cmd(git_cmds[0], cwd=repo_root)

    update_workspace_cargo_version(workspace_cargo, target_version)
    sync_cargo_lock_and_verify(repo_root, workspace_cargo, tag)
    print(f"Updated {workspace_cargo_arg} and {workspace_lock_arg} to {target_version} ({tag}).")

    if local_only:
        return True

    for git_cmd in git_cmds[1:]:
        _run_cmd(git_cmd, cwd=repo_root)
    pr_proc = _run_cmd(
        _build_bump_pr_create_cmd(
            repo_slug=repo_slug,
            base_branch=base_branch,
            bump_branch=bump_branch,
            target_version=target_version,
            tag=tag,
            selection=selection,
            accepted=accepted,
        ),
        cwd=repo_root,
    )
    if pr_proc.stdout.strip():
        print(f"Opened version-bump PR: {pr_proc.stdout.strip()}")
    return True


def _list_workflow_run_ids(repo_root: Path, dispatch_ref: str, repo_slug: str | None) -> list[dict[str, Any]]:
    proc = _run_cmd(
        [
            "gh",
            "run",
            "list",
            *_gh_repo_args(repo_slug),
            "--workflow",
            WORKFLOW_FILENAME,
            "--event",
            "workflow_dispatch",
            "--branch",
            dispatch_ref,
            "--limit",
            "10",
            "--json",
            "databaseId,status,conclusion,url,createdAt",
        ],
        cwd=repo_root,
    )
    try:
        data = json.loads(proc.stdout or "[]")
    except ValueError as exc:
        raise ToolError(f"gh run list returned invalid JSON: {exc}") from exc
    if not isinstance(data, list):
        raise ToolError("gh run list JSON must be a list")
    return data


def _execute_dispatch_stage(
    repo_root: Path,
    *,
    tag: str,
    selection: PluginSelection,
    dispatch_ref: str,
    repo_slug: str | None,
    wait: bool,
    poll_interval: int,
    timeout: int,
) -> int | None:
    _check_tag_does_not_exist(repo_root, tag)
    before_ids: set[int] = set()
    if wait:
        before_ids = {
            int(run["databaseId"])
            for run in _list_workflow_run_ids(repo_root, dispatch_ref, repo_slug)
            if "databaseId" in run
        }

    _run_cmd(
        _build_dispatch_cmd(
            repo_slug=repo_slug,
            dispatch_ref=dispatch_ref,
            tag=tag,
            selection=selection,
        ),
        cwd=repo_root,
    )
    print(f"Dispatched {WORKFLOW_FILENAME} on {dispatch_ref!r} for {tag} (plugins={selection.workflow_input}).")

    if not wait:
        return None

    deadline = time.monotonic() + timeout
    run_id: int | None = None
    while time.monotonic() <= deadline:
        runs = _list_workflow_run_ids(repo_root, dispatch_ref, repo_slug)
        for run in runs:
            candidate = run.get("databaseId")
            if isinstance(candidate, int) and candidate not in before_ids:
                run_id = candidate
                if run.get("url"):
                    print(f"Tracking workflow run {run_id}: {run['url']}")
                break
        if run_id is not None:
            break
        time.sleep(poll_interval)

    if run_id is None:
        raise ToolError(f"timed out after {timeout}s waiting for {WORKFLOW_FILENAME} run to appear")

    _run_cmd(
        _build_watch_run_cmd(run_id, repo_slug),
        cwd=repo_root,
        capture=False,
    )
    return run_id


def _execute_pin_stage(
    repo_root: Path,
    *,
    target_version: str,
    tag: str,
    checksums: Path | None,
    pin_file: Path,
    repo_slug: str | None,
    wait: bool,
    poll_interval: int,
    timeout: int,
) -> str:
    """Execute the pin stage. Returns `'updated_from_checksums'` or `'open_pr'`."""
    if checksums is not None:
        update_pin_script_arg = _helper_script_arg("update_harness_pin.py", repo_root)
        pin_file_arg = _display_path(pin_file, repo_root)
        _run_helper_cmd(
            _build_update_pin_cmd(
                update_pin_script_arg=update_pin_script_arg,
                checksums=checksums,
                target_version=target_version,
                tag=tag,
                pin_file_arg=pin_file_arg,
            ),
            cwd=repo_root,
            capture=False,
        )
        return "updated_from_checksums"

    pin_branch = f"chore/bump-harness-pin-{target_version}"
    deadline = time.monotonic() + (timeout if wait else 0)
    pr_list_cmd = _build_pin_pr_list_cmd(repo_slug, pin_branch)
    while True:
        proc = _run_cmd(pr_list_cmd, cwd=repo_root)
        try:
            prs = json.loads(proc.stdout or "[]")
        except ValueError as exc:
            raise ToolError(f"gh pr list returned invalid JSON: {exc}") from exc
        if prs:
            pr = prs[0]
            print(f"Found pin-bump PR #{pr.get('number')}: {pr.get('url')} ({pr.get('title')})")
            return "open_pr"
        if not wait or time.monotonic() >= deadline:
            raise ToolError(f"no open pin-bump PR found for branch {pin_branch!r}")
        time.sleep(poll_interval)


def _parse_action_semver_tag(tag: str) -> tuple[int, int, int] | None:
    match = CHECK_TAG.ACTION_SEMVER_TAG_RE.fullmatch(tag)
    if match is None:
        return None
    major, minor, patch = (int(part) for part in match.groups())
    return major, minor, patch


def _format_action_tag(version: tuple[int, int, int]) -> str:
    return "v" + ".".join(str(part) for part in version)


def _read_origin_tags(repo_root: Path) -> dict[str, str]:
    """Map each tag on origin to the commit it points at."""
    listing = _run_cmd(["git", "ls-remote", "--tags", "origin"], cwd=repo_root).stdout
    tags: dict[str, str] = {}
    for line in listing.splitlines():
        sha, _, ref = line.partition("\t")
        listed = ref.removeprefix("refs/tags/")
        name = listed.removesuffix("^{}")
        # An annotated tag is listed twice; the `^{}` line holds the commit, not the tag object.
        if listed != name or name not in tags:
            tags[name] = sha
    return tags


def _action_releases(origin_tags: dict[str, str]) -> dict[tuple[int, int, int], str]:
    """Keep the `vX.Y.Z` tags, keyed by version."""
    versions = {_parse_action_semver_tag(name): sha for name, sha in origin_tags.items()}
    return {version: sha for version, sha in versions.items() if version is not None}


def _read_local_tag(repo_root: Path, tag: str) -> str | None:
    """The commit a local tag points at, or None when there is no such tag."""
    proc = _run_cmd(
        ["git", "rev-parse", "-q", "--verify", f"refs/tags/{tag}^{{commit}}"],
        cwd=repo_root,
        check=False,
    )
    return proc.stdout.strip() if proc.returncode == 0 else None


def _is_action_release_published(repo_root: Path, action_semver_tag: str, repo_slug: str | None) -> bool:
    proc = _run_cmd(_build_action_release_list_cmd(repo_slug), cwd=repo_root)
    try:
        releases = json.loads(proc.stdout)
        if not isinstance(releases, list):
            raise TypeError("expected a list")
        drafts = {release["tagName"]: release["isDraft"] for release in releases}
    except (ValueError, TypeError, KeyError) as exc:
        raise ToolError(f"gh release list returned unexpected JSON: {exc!r}") from exc
    if drafts.get(action_semver_tag):
        raise ReleaseError(
            f"GitHub has a draft release for {action_semver_tag}. "
            "Publish or delete the draft, then run --tag-action again"
        )
    return action_semver_tag in drafts


def _should_move_major_tag(
    repo_root: Path,
    *,
    action_major_tag: str,
    major_commit: str | None,
    head: str,
) -> bool:
    """Whether HEAD is ahead of the major tag on origin. The tag moves only forward."""
    if major_commit is None:
        return True
    if major_commit == head:
        return False
    _run_cmd(["git", "fetch", "--no-tags", "origin", f"refs/tags/{action_major_tag}"], cwd=repo_root)
    return _is_ancestor(repo_root, major_commit, head)


def _fetch_origin_branches(repo_root: Path) -> None:
    # --prune, so a branch deleted on origin cannot count as pushed.
    _run_cmd(
        ["git", "fetch", "--prune", "--no-tags", "origin", "+refs/heads/*:refs/remotes/origin/*"],
        cwd=repo_root,
    )


def _is_ancestor(repo_root: Path, ancestor: str, descendant: str) -> bool:
    cmd = ["git", "merge-base", "--is-ancestor", ancestor, descendant]
    proc = _run_cmd(cmd, cwd=repo_root, check=False)
    if proc.returncode not in (0, 1):
        raise ToolError(f"command failed (exit {proc.returncode}): {shlex.join(cmd)}\n{proc.stderr.strip()}")
    return proc.returncode == 0


def _check_action_version_is_highest(
    version: tuple[int, int, int],
    releases: dict[tuple[int, int, int], str],
) -> None:
    same_major = [released for released in releases if released[0] == version[0]]
    if same_major and version <= max(same_major):
        raise ReleaseError(
            f"action version {_format_action_tag(version)} is not higher than "
            f"{_format_action_tag(max(same_major))}, the last v{version[0]} release on origin"
        )


def _check_action_commit_on_release_line(
    repo_root: Path,
    version: tuple[int, int, int],
    releases: dict[tuple[int, int, int], str],
) -> None:
    """HEAD follows the release before it in its major, and is on origin/main (newest major) or pushed (older major).

    `releases` holds `version` itself, and maybe higher ones, when an earlier run already pushed the tag.
    """
    tag = _format_action_tag(version)
    major = version[0]
    _fetch_origin_branches(repo_root)
    same_major = [released for released in releases if released[0] == major and released < version]
    # The first release of a major came from origin/main, even if a newer major has shipped since.
    resumed_first_of_major = version in releases and not same_major
    if resumed_first_of_major or all(major >= released[0] for released in releases):
        if not _is_ancestor(repo_root, "HEAD", "refs/remotes/origin/main"):
            raise ReleaseError(
                f"cannot release {tag}: HEAD is not on origin/main. "
                "Merge the commit, then check out origin/main and run --tag-action again"
            )
        if not same_major:
            return
    else:
        if not same_major:
            raise ReleaseError(
                f"cannot release {tag}: v{major} is older than the newest major, "
                f"and origin has no v{major}.x.y release for the commit to follow"
            )
        pushed = _run_cmd(
            ["git", "for-each-ref", "--contains", "HEAD", "--format=%(refname)", "refs/remotes/origin"],
            cwd=repo_root,
        ).stdout.strip()
        if not pushed:
            raise ReleaseError(
                f"cannot release {tag}: HEAD is not on any origin branch. "
                "Push its branch, then run --tag-action again"
            )
    last = max(same_major)
    last_tag = _format_action_tag(last)
    # Fetch the objects only: the release may be on no branch, and a local tag may differ from origin's.
    _run_cmd(["git", "fetch", "--no-tags", "origin", f"refs/tags/{last_tag}"], cwd=repo_root)
    if not _is_ancestor(repo_root, releases[last], "HEAD"):
        raise ReleaseError(
            f"cannot release {tag}: HEAD does not descend from {last_tag}, "
            f"the last v{major} release before it on origin"
        )


def _check_v2_engine(repo_root: Path, action_semver_tag: str) -> None:
    if not CHECK_TAG.is_v2_action_tag(action_semver_tag):
        return
    check_tag_script_arg = _helper_script_arg("check_release_tag.py", repo_root)
    _run_helper_cmd(_build_check_v2_engine_cmd(check_tag_script_arg, action_semver_tag), cwd=repo_root)


@dataclass(frozen=True)
class ActionReleaseState:
    """What an earlier run left behind, read from the clone, origin and GitHub before any step runs."""

    tag_is_local: bool
    tag_on_origin: bool
    release_published: bool
    mark_latest: bool
    move_major_tag: bool

    @property
    def is_complete(self) -> bool:
        return self.tag_on_origin and self.release_published and not self.move_major_tag


def _verify_action_release_preconditions(
    repo_root: Path,
    *,
    action_semver_tag: str,
    action_major_tag: str | None,
    target_version: str,
    tag: str,
    pin_file: Path,
    repo_slug: str | None,
) -> ActionReleaseState:
    """Enforce F4 integrity checks before tagging or publishing, and return the steps already done."""
    status = _run_cmd(["git", "status", "--porcelain"], cwd=repo_root).stdout.strip()
    if status:
        raise ReleaseError(
            "working tree has uncommitted changes; commit or stash them before running --tag-action"
        )

    head = _run_cmd(["git", "rev-parse", "HEAD"], cwd=repo_root).stdout.strip()
    origin_tags = _read_origin_tags(repo_root)
    origin_commit = origin_tags.get(action_semver_tag)
    if origin_commit not in (None, head):
        raise ReleaseError(
            f"action tag {action_semver_tag!r} already exists on origin at {origin_commit}, but HEAD is {head}. "
            "To finish that release, check out its commit and run --tag-action again. "
            "To release HEAD, use a higher version"
        )
    local_commit = _read_local_tag(repo_root, action_semver_tag)
    if local_commit not in (None, head):
        raise ReleaseError(
            f"action tag {action_semver_tag!r} already exists locally at {local_commit}, but HEAD is {head}. "
            "Check out the tagged commit, or delete the local tag if it is wrong, then run --tag-action again"
        )

    if not pin_file.is_file():
        raise ReleaseError(f"pin file {pin_file} does not exist")
    try:
        pin_text = pin_file.read_text(encoding="utf-8")
    except OSError as exc:
        raise ToolError(f"cannot read pin file {pin_file}: {exc}") from exc
    try:
        pin_data = json.loads(pin_text)
    except ValueError as exc:
        raise ReleaseError(f"pin file {pin_file} is not valid JSON: {exc}") from exc

    pin_errors = UPDATE_PIN.validate_pin(pin_data, allow_empty_sha256=False)
    if pin_errors:
        raise ReleaseError(f"{pin_file} failed pin validation: {'; '.join(pin_errors)}")
    if pin_data.get("tag") != tag or pin_data.get("version") != target_version:
        raise ReleaseError(
            f"{pin_file} pins {pin_data.get('tag')!r} (version {pin_data.get('version')!r}), "
            f"expected {tag!r} (version {target_version!r}); merge the pin-bump PR before running --tag-action"
        )

    check_tag_script_arg = _helper_script_arg("check_release_tag.py", repo_root)
    _run_helper_cmd(
        _build_check_action_tag_cmd(check_tag_script_arg, action_semver_tag),
        cwd=repo_root,
    )

    version = _parse_action_semver_tag(action_semver_tag)
    if version is None:
        raise ReleaseError(f"action tag {action_semver_tag!r} is not `vX.Y.Z`")
    releases = _action_releases(origin_tags)
    if origin_commit is None:
        _check_action_version_is_highest(version, releases)
    _check_v2_engine(repo_root, action_semver_tag)

    major_commit = origin_tags.get(action_major_tag) if action_major_tag is not None else None
    state = ActionReleaseState(
        tag_is_local=local_commit is not None,
        tag_on_origin=origin_commit is not None,
        release_published=_is_action_release_published(repo_root, action_semver_tag, repo_slug),
        # "Latest" covers every major, so a resumed release must not take it from a higher version.
        mark_latest=origin_commit is None or version == max(releases),
        move_major_tag=action_major_tag is not None
        and _should_move_major_tag(
            repo_root,
            action_major_tag=action_major_tag,
            major_commit=major_commit,
            head=head,
        ),
    )
    # A finished release has nothing left to guard, and its branch may be gone.
    if not state.is_complete:
        _check_action_commit_on_release_line(repo_root, version, releases)

    has_higher_in_major = any(released[0] == version[0] and released > version for released in releases)
    if major_commit not in (None, head) and not state.move_major_tag and not has_higher_in_major:
        raise ReleaseError(
            f"the major tag {action_major_tag!r} on origin points at {major_commit}, "
            f"which is not an ancestor of HEAD ({head}), so the script cannot move it forward. "
            f"Release a commit that descends from {major_commit}, "
            f"or point {action_major_tag!r} back at the last good release, then run --tag-action again"
        )
    return state


def _execute_action_release(
    repo_root: Path,
    *,
    action_semver_tag: str,
    action_major_tag: str | None,
    target_version: str,
    tag: str,
    pin_file: Path,
    selection: PluginSelection,
    repo_slug: str | None,
) -> None:
    """Run the steps that are still missing, so a run after a failure completes the release."""
    state = _verify_action_release_preconditions(
        repo_root,
        action_semver_tag=action_semver_tag,
        action_major_tag=action_major_tag,
        target_version=target_version,
        tag=tag,
        pin_file=pin_file,
        repo_slug=repo_slug,
    )
    if state.is_complete:
        print(f"Action release {action_semver_tag} is already complete. Nothing changed.")
        return

    if not state.tag_on_origin:
        if not state.tag_is_local:
            _run_cmd(_build_action_tag_create_cmd(action_semver_tag), cwd=repo_root)
        _run_cmd(_build_action_tag_push_cmd(action_semver_tag), cwd=repo_root)
    if not state.release_published:
        _run_cmd(
            _build_action_release_create_cmd(
                action_semver_tag=action_semver_tag,
                repo_slug=repo_slug,
                tag=tag,
                selection=selection,
                latest=state.mark_latest,
            ),
            cwd=repo_root,
        )
    # The major tag moves last, so it never points at a version that has no release.
    if action_major_tag is not None and state.move_major_tag:
        if state.tag_on_origin and not state.tag_is_local:
            tag_ref = f"refs/tags/{action_semver_tag}"
            _run_cmd(["git", "fetch", "--no-tags", "origin", f"{tag_ref}:{tag_ref}"], cwd=repo_root)
        for tag_cmd in _build_action_major_tag_cmds(action_semver_tag, action_major_tag):
            _run_cmd(tag_cmd, cwd=repo_root)
    print(f"Published Action release {action_semver_tag}.")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=DEFAULT_REPO_ROOT,
        help="path to repository root (default: auto-detected from script location)",
    )
    parser.add_argument(
        "--cargo-toml",
        type=Path,
        default=None,
        help="path to harness workspace Cargo.toml (default: <repo-root>/harness/Cargo.toml)",
    )
    parser.add_argument(
        "--crate-manifest",
        type=Path,
        default=None,
        help="path to bytemark-review Cargo.toml (default: <repo-root>/harness/crates/bytemark-review/Cargo.toml)",
    )
    parser.add_argument(
        "--list-plugins",
        action="store_true",
        help="list selectable releasable plugins from bytemark-review/Cargo.toml and exit",
    )
    parser.add_argument(
        "--resolve-plugins",
        metavar="SPEC",
        default=None,
        help="validate a workflow `plugins` input (`default`, `none`, or comma-separated names) and exit",
    )
    parser.add_argument(
        "--github-output",
        type=Path,
        default=None,
        help="append resolved plugin key=value pairs to this GITHUB_OUTPUT file (used with --resolve-plugins)",
    )
    parser.add_argument(
        "--version",
        dest="explicit_version",
        default=None,
        help="explicit target harness semver `X.Y.Z` (produces tag `harness-vX.Y.Z`)",
    )
    parser.add_argument(
        "--bump",
        choices=("patch", "minor", "major"),
        default=None,
        help="increment current harness/Cargo.toml workspace version by patch, minor, or major",
    )
    parser.add_argument(
        "--plugins",
        default=None,
        help="selectable plugin set: `default`, `none`, or comma-separated allowlisted plugin names",
    )
    parser.add_argument(
        "--include-plugin",
        action="append",
        default=[],
        metavar="NAME",
        help="include an allowlisted selectable plugin (repeatable)",
    )
    parser.add_argument(
        "--exclude-plugin",
        action="append",
        default=[],
        metavar="NAME",
        help="exclude an allowlisted selectable plugin (repeatable)",
    )
    parser.add_argument(
        "--stage",
        choices=("all", "bump", "dispatch", "pin", "action"),
        default="all",
        help="release stage to plan or run (default: all)",
    )
    parser.add_argument(
        ACCEPT_CATALOG_FLAG,
        dest="accept_catalog_findings",
        action="store_true",
        help="open the version-bump PR even when check_model_catalog.py finds rows that differ from "
        "models.dev or cannot reach it; the PR text lists what was accepted. A check that cannot compare "
        "every row for another reason still stops the release",
    )
    parser.add_argument(
        "--skip-bump",
        action="store_true",
        help="skip the version bump stage even when --stage is all",
    )
    parser.add_argument(
        "--local-only",
        action="store_true",
        help="update harness/Cargo.toml and harness/Cargo.lock locally without git commit/push/PR",
    )
    parser.add_argument(
        "--base-branch",
        default="main",
        help="base branch for version-bump PRs (default: main)",
    )
    parser.add_argument(
        "--ref",
        dest="dispatch_ref",
        default="main",
        help="git ref to dispatch harness-release.yml on (default: main)",
    )
    parser.add_argument(
        "--branch",
        dest="bump_branch",
        default=None,
        help="branch name for the version-bump PR (default: chore/release-harness-vX.Y.Z)",
    )
    parser.add_argument(
        "--repo",
        dest="repo_slug",
        default=None,
        help="optional GitHub repository `owner/name` passed to `gh`",
    )
    parser.add_argument(
        "--wait",
        action="store_true",
        help="wait for dispatched harness-release.yml run and poll for the pin-bump PR",
    )
    parser.add_argument(
        "--poll-interval",
        type=int,
        default=10,
        help="polling interval in seconds when --wait is set (default: 10)",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=1800,
        help="timeout in seconds when --wait is set (default: 1800)",
    )
    parser.add_argument(
        "--pin-from-checksums",
        "--checksums",
        dest="checksums",
        type=Path,
        default=None,
        help="update bytemark/harness-pin.json directly from a local SHA256SUMS file",
    )
    parser.add_argument(
        "--pin-file",
        type=Path,
        default=None,
        help="path to harness-pin.json (default: <repo-root>/bytemark/harness-pin.json)",
    )
    parser.add_argument(
        "--action-version",
        default=None,
        help="optional ByteMark Action release version `X.Y.Z` to plan (or tag with --tag-action)",
    )
    parser.add_argument(
        "--tag-action",
        action="store_true",
        help="publish the Action release set by --action-version, or finish one that failed partway",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="validate inputs and print the deterministic release plan without modifying files or calling git/gh",
    )
    parser.add_argument(
        "--json",
        dest="as_json",
        action="store_true",
        help="print machine-readable JSON output for --list-plugins, --resolve-plugins, or --dry-run",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    repo_root = args.repo_root.resolve()
    workspace_cargo = args.cargo_toml or (repo_root / DEFAULT_WORKSPACE_CARGO)
    crate_manifest = args.crate_manifest or (repo_root / DEFAULT_CRATE_CARGO)
    pin_file = args.pin_file or (repo_root / DEFAULT_PIN_FILE)

    if args.poll_interval < 1:
        print("release_harness: --poll-interval must be >= 1", file=sys.stderr)
        return 1
    if args.timeout < 1:
        print("release_harness: --timeout must be >= 1", file=sys.stderr)
        return 1

    try:
        manifest = load_plugin_manifest(crate_manifest)

        if args.list_plugins:
            payload = {
                "crate_manifest": str(crate_manifest),
                "selectable_plugins": list(manifest.default_plugins),
                "forbidden_plugins": sorted(FORBIDDEN_PLUGINS),
            }
            if args.as_json:
                print(json.dumps(payload, indent=2))
            else:
                print("Selectable releasable plugins (default set):")
                for name in manifest.default_plugins:
                    deps = ", ".join(manifest.feature_deps[name])
                    print(f"  - {name} ({deps})")
            return 0

        if args.resolve_plugins is not None:
            selection = resolve_plugins(
                manifest,
                raw_plugins=args.resolve_plugins,
                include_plugins=args.include_plugin,
                exclude_plugins=args.exclude_plugin,
            )
            if args.github_output is not None:
                write_github_output(args.github_output, selection)
            if args.as_json:
                print(json.dumps(selection.to_dict(), indent=2))
            else:
                print(f"Resolved plugins [{selection.mode}]: {selection.summary}")
            return 0

        if args.tag_action and not args.action_version:
            raise ReleaseError("--tag-action requires --action-version X.Y.Z")
        if args.stage == "action" and not args.action_version:
            raise ReleaseError("--stage action requires --action-version X.Y.Z")

        current_version, target_version, tag = resolve_target_version(
            workspace_cargo,
            explicit_version=args.explicit_version,
            bump=args.bump,
        )
        selection = resolve_plugins(
            manifest,
            raw_plugins=args.plugins,
            include_plugins=args.include_plugin,
            exclude_plugins=args.exclude_plugin,
        )
        action_semver_tag, action_major_tag = resolve_action_tags(args.action_version)
        bump_branch = args.bump_branch or f"chore/release-{tag}"
        release_script_arg = _helper_script_arg("release_harness.py", repo_root)

        plan = build_release_plan(
            current_version=current_version,
            target_version=target_version,
            tag=tag,
            selection=selection,
            stage=args.stage,
            skip_bump=args.skip_bump,
            local_only=args.local_only,
            base_branch=args.base_branch,
            dispatch_ref=args.dispatch_ref,
            bump_branch=bump_branch,
            repo_slug=args.repo_slug,
            checksums=args.checksums,
            pin_file=pin_file,
            action_semver_tag=action_semver_tag,
            action_major_tag=action_major_tag,
            wait=args.wait,
            repo_root=repo_root,
            workspace_cargo=workspace_cargo,
        )

        if args.dry_run:
            if args.as_json:
                print(json.dumps(plan, indent=2))
            else:
                sys.stdout.write(format_plan_text(plan, dry_run=True))
            return 0

        if args.stage in ("all", "bump") and not args.skip_bump:
            bumped = _execute_bump_stage(
                repo_root,
                workspace_cargo,
                current_version=current_version,
                target_version=target_version,
                tag=tag,
                selection=selection,
                base_branch=args.base_branch,
                bump_branch=bump_branch,
                repo_slug=args.repo_slug,
                local_only=args.local_only,
                accept_catalog_findings=args.accept_catalog_findings,
            )
            if bumped and args.stage == "all":
                followup = _build_followup_dispatch_cmd(
                    release_script_arg=release_script_arg,
                    target_version=target_version,
                    selection=selection,
                    dispatch_ref=args.dispatch_ref,
                    repo_slug=args.repo_slug,
                    wait=args.wait,
                )
                print(
                    f"Stopping before workflow dispatch until the version bump to {target_version} is merged into {args.dispatch_ref!r}."
                )
                print(f"Next step once merged:\n  $ {followup}")
                return 0

        if args.stage in ("all", "dispatch"):
            _execute_dispatch_stage(
                repo_root,
                tag=tag,
                selection=selection,
                dispatch_ref=args.dispatch_ref,
                repo_slug=args.repo_slug,
                wait=args.wait,
                poll_interval=args.poll_interval,
                timeout=args.timeout,
            )
            if args.stage == "all" and not args.wait and args.checksums is None:
                followup = _build_followup_pin_cmd(
                    release_script_arg=release_script_arg,
                    target_version=target_version,
                    repo_slug=args.repo_slug,
                    pin_file=pin_file,
                    repo_root=repo_root,
                )
                print(
                    "Workflow dispatched asynchronously (--wait not set); skipping immediate pin-bump PR lookup."
                )
                print(f"Next step to track the pin-bump PR:\n  $ {followup}")
                return 0

        pin_status: str | None = None
        if args.stage in ("all", "pin"):
            pin_status = _execute_pin_stage(
                repo_root,
                target_version=target_version,
                tag=tag,
                checksums=args.checksums,
                pin_file=pin_file,
                repo_slug=args.repo_slug,
                wait=args.wait,
                poll_interval=args.poll_interval,
                timeout=args.timeout,
            )

        if action_semver_tag is not None:
            if args.tag_action:
                if pin_status == "open_pr":
                    followup = _build_followup_action_cmd(
                        release_script_arg=release_script_arg,
                        target_version=target_version,
                        action_version=args.action_version.strip(),
                        selection=selection,
                        repo_slug=args.repo_slug,
                        pin_file=pin_file,
                        repo_root=repo_root,
                    )
                    raise ReleaseError(
                        "refusing --tag-action while the pin-bump PR is still open/unmerged; "
                        f"merge the pin-bump PR, update {args.base_branch!r}, and run:\n  $ {followup}"
                    )
                _execute_action_release(
                    repo_root,
                    action_semver_tag=action_semver_tag,
                    action_major_tag=action_major_tag,
                    target_version=target_version,
                    tag=tag,
                    pin_file=pin_file,
                    selection=selection,
                    repo_slug=args.repo_slug,
                )
            else:
                print(f"Action release commands for {action_semver_tag} (pass --tag-action to execute):")
                for cmd in plan["action_release"]["commands"]:
                    print(f"  $ {cmd}")

        return 0
    except ReleaseError as exc:
        print(f"release_harness: {exc}", file=sys.stderr)
        return 1
    except ToolError as exc:
        print(f"release_harness: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
