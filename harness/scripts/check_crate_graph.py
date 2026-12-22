#!/usr/bin/env python3
"""Check the harness crate graph from `cargo metadata` (FF-0003-2 and FF-0003-3).

FF-0003-2: a plugin crate reaches no in-repo crate other than plugin-api and shared leaf crates. A
shared leaf crate reaches no in-repo crate other than shared leaf crates, and at least one plugin
crate reaches it. review-kernel reaches no plugin crate, and neither review-kernel nor review-core
reaches a shared leaf crate. None of these four kinds of crate reaches a crate with a git source. An
in-repo crate is any package without a registry or git source, workspace member or
not. A plugin crate has its Cargo.toml in a folder at any depth under crates/plugins/, and a shared
leaf crate in a folder at any depth under crates/shared/, as check_kernel_review_label.py matches.
FF-0003-3: neither review-core nor a shared leaf crate has an HTTP, git or async crate in its
dependency tree. Clippy checks the I/O calls of FF-0003-3, from crates/shared/clippy.toml.

Both checks read the resolved graph with every feature on. A crate's own normal, build and dev
dependencies count. The normal and build dependencies of the crates it reaches count too, but their
dev-dependencies do not, because Cargo never builds them for it. FF-0003-2 reports each forbidden
edge once: a walk stops at the first forbidden in-repo crate, so the crates behind it are not
reported, and a plugin crate's walk stops at a shared leaf crate, which is checked on its own. A
workspace with no shared leaf crate is valid.

Exit status: 0 when both checks pass, 1 on a forbidden edge, 2 when `cargo metadata` fails or its
output does not describe the harness workspace.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

FORBIDDEN_IN_CORE = ("reqwest", "ureq", "hyper", "tokio", "gix", "git2", "octocrab")
KERNEL = "review-kernel"
CORE = "review-core"
API = "plugin-api"


class GraphError(Exception):
    """`cargo metadata` failed, or its output does not describe the harness workspace."""


def load_metadata(manifest_path: Path, *, locked: bool = False) -> dict[str, Any]:
    cmd = [
        "cargo",
        "metadata",
        "--format-version",
        "1",
        "--all-features",
        "--manifest-path",
        str(manifest_path),
    ]
    if locked:
        cmd.append("--locked")
    try:
        proc = subprocess.run(cmd, capture_output=True, check=False)
    except OSError as exc:
        raise GraphError(f"cannot run cargo: {exc}") from exc
    if proc.returncode != 0:
        stderr = proc.stderr.decode("utf-8", "replace").strip()
        raise GraphError(f"cargo metadata exited {proc.returncode}: {stderr}")
    try:
        return json.loads(proc.stdout)
    except ValueError as exc:
        raise GraphError(f"cargo metadata printed invalid JSON: {exc}") from exc


def _walk(
    start: str,
    edges: dict[str, list[tuple[str, bool]]],
    *,
    forbidden: frozenset[str] | set[str] = frozenset(),
    stop: frozenset[str] | set[str] = frozenset(),
) -> tuple[dict[str, str | None], list[tuple[str, str]]]:
    """Walk from `start`. Return every node reached, mapped to the node it was reached from, and
    each edge (from, to) that reaches a node in `forbidden`. The walk goes on from neither a
    forbidden node nor a node in `stop`."""
    parent: dict[str, str | None] = {start: None}
    hits: list[tuple[str, str]] = []
    queue = [start]
    while queue:
        node = queue.pop()
        for dep, dev_only in edges.get(node, []):
            if dev_only and node != start:
                continue
            if dep in forbidden:
                hits.append((node, dep))
            elif dep not in parent:
                parent[dep] = node
                if dep not in stop:
                    queue.append(dep)
    return parent, hits


def _below(manifest: Path, folder: Path) -> bool:
    """Whether `manifest` sits in a folder at any depth under `folder`."""
    return manifest.parent != folder and manifest.parent.is_relative_to(folder)


def _count(count: int, noun: str) -> str:
    """`count` and `noun`, with an "s" on `noun` unless `count` is 1."""
    return f"{count} {noun}" if count == 1 else f"{count} {noun}s"


def check(metadata: dict[str, Any]) -> tuple[list[str], list[str]]:
    """Return (violations, summary lines). Raises GraphError on metadata it cannot read."""
    try:
        root = Path(metadata["workspace_root"])
        packages = {p["id"]: p for p in metadata["packages"]}
        members = list(metadata["workspace_members"])
        nodes = metadata["resolve"]["nodes"]
        edges: dict[str, list[tuple[str, bool]]] = {}
        for node in nodes:
            out = []
            for dep in node["deps"]:
                kinds = [k.get("kind") for k in dep["dep_kinds"]]
                out.append((dep["pkg"], bool(kinds) and all(k == "dev" for k in kinds)))
            edges[node["id"]] = out
        names = {pid: packages[pid]["name"] for pid in packages}
        by_name = {names[pid]: pid for pid in members}
        manifests = {pid: Path(packages[pid]["manifest_path"]) for pid in packages}
        # Cargo gives a registry or git crate a source, and a workspace member or path crate none.
        local = {pid for pid in packages if packages[pid]["source"] is None}
        git = {pid for pid in packages if (packages[pid]["source"] or "").startswith("git+")}
    except (KeyError, TypeError) as exc:
        raise GraphError(f"cargo metadata output lacks an expected field: {exc}") from exc

    plugins_dir = root / "crates" / "plugins"
    shared_dir = root / "crates" / "shared"
    plugins = {pid for pid in packages if _below(manifests[pid], plugins_dir)}
    leaves = {pid for pid in packages if _below(manifests[pid], shared_dir)}
    if KERNEL not in by_name or CORE not in by_name or API not in by_name:
        raise GraphError(f"the workspace has no `{KERNEL}`, no `{CORE}` or no `{API}` crate")
    if not plugins:
        raise GraphError(f"the workspace has no plugin crate under {plugins_dir}")
    kernel, core, api = by_name[KERNEL], by_name[CORE], by_name[API]

    def chain(parent: dict[str, str | None], end: str) -> str:
        path = []
        node: str | None = end
        while node is not None:
            path.append(names[node])
            node = parent[node]
        return " -> ".join(reversed(path))

    violations: list[str] = []
    reported: set[tuple[str, str]] = set()

    def report(start: str, forbidden: set[str], stop: set[str], describe: Any) -> None:
        parent, hits = _walk(start, edges, forbidden=forbidden, stop=stop)
        for node, dep in sorted(hits, key=lambda hit: (names[hit[1]], names[hit[0]])):
            if (node, dep) not in reported:
                reported.add((node, dep))
                violations.append(f"FF-0003-2: {describe(dep)}: {chain(parent, node)} -> {names[dep]}")

    for plugin in sorted(plugins, key=names.get):

        def describe_plugin(dep: str, plugin: str = plugin) -> str:
            if dep in git:
                return f"plugin crate `{names[plugin]}` depends on `{names[dep]}`, a crate with a git source"
            if dep == kernel:
                return f"plugin crate `{names[plugin]}` depends on `{KERNEL}`"
            if dep in plugins:
                return f"plugin crate `{names[plugin]}` depends on plugin crate `{names[dep]}`"
            return (
                f"plugin crate `{names[plugin]}` depends on `{names[dep]}`, "
                f"an in-repo crate that is neither `{API}` nor a shared leaf crate"
            )

        report(plugin, (local - leaves - {plugin, api}) | git, leaves, describe_plugin)
    for leaf in sorted(leaves, key=names.get):

        def describe_leaf(dep: str, leaf: str = leaf) -> str:
            if dep in git:
                return f"shared leaf crate `{names[leaf]}` depends on `{names[dep]}`, a crate with a git source"
            if dep in plugins:
                return f"shared leaf crate `{names[leaf]}` depends on plugin crate `{names[dep]}`"
            if dep in (kernel, api):
                return f"shared leaf crate `{names[leaf]}` depends on `{names[dep]}`"
            return (
                f"shared leaf crate `{names[leaf]}` depends on `{names[dep]}`, "
                "an in-repo crate that is not a shared leaf crate"
            )

        report(leaf, (local - leaves) | git, leaves, describe_leaf)
    # review-core comes first, so an edge that review-kernel reaches through it is reported there.
    def describe_core(dep: str) -> str:
        if dep in git:
            return f"`{CORE}` depends on `{names[dep]}`, a crate with a git source"
        return f"`{CORE}` depends on shared leaf crate `{names[dep]}`"

    report(core, leaves | git, set(), describe_core)

    def describe_kernel(dep: str) -> str:
        if dep in git:
            return f"`{KERNEL}` depends on `{names[dep]}`, a crate with a git source"
        kind = "plugin crate" if dep in plugins else "shared leaf crate"
        return f"`{KERNEL}` depends on {kind} `{names[dep]}`"

    report(kernel, plugins | leaves | git, set(), describe_kernel)
    used = {pid for plugin in plugins for pid in _walk(plugin, edges)[0]}
    for leaf in sorted(leaves - used, key=names.get):
        violations.append(f"FF-0003-2: no plugin crate uses shared leaf crate `{names[leaf]}`")

    core_reached, _ = _walk(core, edges)
    for pid in sorted(core_reached, key=names.get):
        if names[pid] in FORBIDDEN_IN_CORE:
            violations.append(
                f"FF-0003-3: `{CORE}` depends on the HTTP, git or async crate `{names[pid]}`: "
                f"{chain(core_reached, pid)}"
            )
    for leaf in sorted(leaves, key=names.get):
        leaf_reached, _ = _walk(leaf, edges)
        for pid in sorted(leaf_reached, key=names.get):
            if names[pid] in FORBIDDEN_IN_CORE:
                violations.append(
                    f"FF-0003-3: shared leaf crate `{names[leaf]}` depends on the HTTP, git or async crate "
                    f"`{names[pid]}`: {chain(leaf_reached, pid)}"
                )

    forbidden_crates = ", ".join(FORBIDDEN_IN_CORE)
    summary = [
        f"FF-0003-2: checked {_count(len(plugins), 'plugin crate')} for in-repo crates other than "
        f"`{API}` and shared leaf crates",
        f"FF-0003-2: checked {_count(len(leaves), 'shared leaf crate')} for in-repo crates other than "
        "shared leaf crates",
        f"FF-0003-2: checked {_count(len(leaves), 'shared leaf crate')} for a plugin crate that uses it",
        f"FF-0003-2: checked plugin crates, shared leaf crates, `{KERNEL}` and `{CORE}` for crates with a git source",
        f"FF-0003-2: checked `{KERNEL}` for plugin crates and shared leaf crates",
        f"FF-0003-2: checked `{CORE}` for shared leaf crates",
        f"FF-0003-3: checked {_count(len(core_reached) - 1, 'crate')} under `{CORE}` for {forbidden_crates}",
        f"FF-0003-3: checked {_count(len(leaves), 'shared leaf crate')} for {forbidden_crates}",
    ]
    return violations, summary


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--manifest-path",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "Cargo.toml",
        help="the workspace Cargo.toml (default: the harness workspace)",
    )
    parser.add_argument(
        "--locked",
        action="store_true",
        help="pass --locked to cargo metadata so stale Cargo.lock files fail instead of updating",
    )
    args = parser.parse_args(argv)
    try:
        violations, summary = check(load_metadata(args.manifest_path, locked=args.locked))
    except GraphError as exc:
        print(f"check_crate_graph: {exc}", file=sys.stderr)
        return 2
    for line in summary:
        print(line)
    for line in violations:
        print(line, file=sys.stderr)
    if violations:
        return 1
    print("FF-0003-2 and FF-0003-3 pass.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
