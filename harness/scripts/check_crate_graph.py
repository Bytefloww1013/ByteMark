#!/usr/bin/env python3
"""Check the harness crate graph from `cargo metadata` (FF-0003-2 and FF-0003-3).

FF-0003-2: no plugin crate under crates/plugins/ depends on review-kernel, and review-kernel
depends on no plugin crate.
FF-0003-3: review-core has no HTTP or git crate in its dependency tree.

Both checks walk the whole resolved graph with every feature on. A crate's own dev-dependencies
count; the dev-dependencies of the crates it reaches do not, because Cargo never builds them for it.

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
    except (KeyError, TypeError) as exc:
        raise GraphError(f"cargo metadata output lacks an expected field: {exc}") from exc

    by_name = {names[pid]: pid for pid in members}
    if KERNEL not in by_name or CORE not in by_name:
        raise GraphError(f"the workspace has no `{KERNEL}` or no `{CORE}` crate")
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
    reached = _walk(kernel, edges)
    for plugin in sorted(plugins & reached.keys(), key=names.get):
        violations.append(
            f"FF-0003-2: `{KERNEL}` depends on plugin crate `{names[plugin]}`: {chain(reached, plugin)}"
        )
    reached = _walk(by_name[CORE], edges)
    for pid in sorted(reached, key=names.get):
        if names[pid] in FORBIDDEN_IN_CORE:
            violations.append(
                f"FF-0003-3: `{CORE}` depends on the HTTP or git crate `{names[pid]}`: {chain(reached, pid)}"
            )

    summary = [
        f"FF-0003-2: checked {len(plugins)} plugin crates against `{KERNEL}`",
        f"FF-0003-3: checked {len(reached) - 1} crates under `{CORE}` for {', '.join(FORBIDDEN_IN_CORE)}",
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
