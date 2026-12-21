#!/usr/bin/env python3
"""Check the harness crate graph from `cargo metadata` (FF-0003-2 and FF-0003-3).

FF-0003-2: no plugin crate under crates/plugins/ depends on review-kernel or on another plugin
crate, review-kernel depends on no plugin crate, and no shared leaf crate under crates/shared/
depends on a plugin crate, review-kernel or plugin-api.
FF-0003-3: neither review-core nor a shared leaf crate has an HTTP, git or async crate in its
dependency tree.

Both checks walk the whole resolved graph with every feature on. A crate's own dev-dependencies
count; the dev-dependencies of the crates it reaches do not, because Cargo never builds them for it.
A workspace with no shared leaf crate is valid.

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


def _walk(start: str, edges: dict[str, list[tuple[str, bool]]]) -> dict[str, str | None]:
    """Every node that `start` reaches, mapped to the node it was reached from."""
    parent: dict[str, str | None] = {start: None}
    queue = [start]
    while queue:
        node = queue.pop()
        for dep, dev_only in edges.get(node, []):
            if dev_only and node != start:
                continue
            if dep not in parent:
                parent[dep] = node
                queue.append(dep)
    return parent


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
        plugins_dir = root / "crates" / "plugins"
        plugins = {
            pid for pid in members if Path(packages[pid]["manifest_path"]).parent.parent == plugins_dir
        }
        shared_dir = root / "crates" / "shared"
        leaves = {
            pid for pid in members if Path(packages[pid]["manifest_path"]).parent.parent == shared_dir
        }
    except (KeyError, TypeError) as exc:
        raise GraphError(f"cargo metadata output lacks an expected field: {exc}") from exc

    by_name = {names[pid]: pid for pid in members}
    if KERNEL not in by_name or CORE not in by_name or API not in by_name:
        raise GraphError(f"the workspace has no `{KERNEL}`, no `{CORE}` or no `{API}` crate")
    if not plugins:
        raise GraphError(f"the workspace has no plugin crate under {plugins_dir}")

    def chain(parent: dict[str, str | None], end: str) -> str:
        path = []
        node: str | None = end
        while node is not None:
            path.append(names[node])
            node = parent[node]
        return " -> ".join(reversed(path))

    violations = []
    kernel = by_name[KERNEL]
    for plugin in sorted(plugins, key=names.get):
        reached = _walk(plugin, edges)
        if kernel in reached:
            violations.append(
                f"FF-0003-2: plugin crate `{names[plugin]}` depends on `{KERNEL}`: {chain(reached, kernel)}"
            )
        for other in sorted(plugins & reached.keys() - {plugin}, key=names.get):
            violations.append(
                f"FF-0003-2: plugin crate `{names[plugin]}` depends on plugin crate `{names[other]}`: "
                f"{chain(reached, other)}"
            )
    reached = _walk(kernel, edges)
    for plugin in sorted(plugins & reached.keys(), key=names.get):
        violations.append(
            f"FF-0003-2: `{KERNEL}` depends on plugin crate `{names[plugin]}`: {chain(reached, plugin)}"
        )
    leaf_walks = {leaf: _walk(leaf, edges) for leaf in sorted(leaves, key=names.get)}
    for leaf, reached in leaf_walks.items():
        for plugin in sorted(plugins & reached.keys(), key=names.get):
            violations.append(
                f"FF-0003-2: shared leaf crate `{names[leaf]}` depends on plugin crate `{names[plugin]}`: "
                f"{chain(reached, plugin)}"
            )
        for pid in (kernel, by_name[API]):
            if pid in reached:
                violations.append(
                    f"FF-0003-2: shared leaf crate `{names[leaf]}` depends on `{names[pid]}`: {chain(reached, pid)}"
                )
    reached = _walk(by_name[CORE], edges)
    for pid in sorted(reached, key=names.get):
        if names[pid] in FORBIDDEN_IN_CORE:
            violations.append(
                f"FF-0003-3: `{CORE}` depends on the HTTP or git crate `{names[pid]}`: {chain(reached, pid)}"
            )
    for leaf, leaf_reached in leaf_walks.items():
        for pid in sorted(leaf_reached, key=names.get):
            if names[pid] in FORBIDDEN_IN_CORE:
                violations.append(
                    f"FF-0003-3: shared leaf crate `{names[leaf]}` depends on the HTTP or git crate "
                    f"`{names[pid]}`: {chain(leaf_reached, pid)}"
                )

    forbidden = ", ".join(FORBIDDEN_IN_CORE)
    summary = [
        f"FF-0003-2: checked {_count(len(plugins), 'plugin crate')} against `{KERNEL}` and each other",
        f"FF-0003-2: checked {_count(len(leaves), 'shared leaf crate')} against the plugin crates, `{KERNEL}` and `{API}`",
        f"FF-0003-3: checked {_count(len(reached) - 1, 'crate')} under `{CORE}` for {forbidden}",
        f"FF-0003-3: checked {_count(len(leaves), 'shared leaf crate')} for {forbidden}",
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
