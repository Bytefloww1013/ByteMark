"""FF-0003-2 and FF-0003-3: the harness crate-graph check, with the shared leaf crate rules of #223.

The synthetic cases run everywhere. The cases that plant a crate edge in a copy of the real
workspace and read it with `cargo metadata` run when BYTEMARK_HARNESS_CARGO_TESTS=1, as the harness
CI job sets it, and fail there if cargo is missing.
"""

from __future__ import annotations

import importlib.util
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HARNESS = ROOT / "harness"
SCRIPT = HARNESS / "scripts" / "check_crate_graph.py"

_spec = importlib.util.spec_from_file_location("check_crate_graph", SCRIPT)
assert _spec is not None and _spec.loader is not None
graph = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(graph)

CARGO_TESTS = os.environ.get("BYTEMARK_HARNESS_CARGO_TESTS") == "1"


def metadata(edges: dict[str, list[tuple[str, str | None]]], members: list[str] | None = None) -> dict:
    """Synthetic `cargo metadata` output. Plugin crates are the names that start with `plugin-`
    other than plugin-api; their manifests sit under crates/plugins/. Shared leaf crates are the
    names that start with `shared-`; their manifests sit under crates/shared/."""
    names = set(edges) | {dep for deps in edges.values() for dep, _ in deps}
    members = members if members is not None else [
        n
        for n in names
        if n in {"plugin-api", "review-core", "review-kernel", "bin"} or n.startswith(("plugin-", "shared-"))
    ]

    def manifest(name: str) -> str:
        if name.startswith("plugin-") and name != "plugin-api":
            return f"/w/crates/plugins/{name[len('plugin-'):]}/Cargo.toml"
        if name.startswith("shared-"):
            return f"/w/crates/shared/{name[len('shared-'):]}/Cargo.toml"
        if name in members:
            return f"/w/crates/{name}/Cargo.toml"
        return f"/registry/{name}/Cargo.toml"

    return {
        "workspace_root": "/w",
        "packages": [{"id": f"id:{n}", "name": n, "manifest_path": manifest(n)} for n in sorted(names)],
        "workspace_members": [f"id:{n}" for n in members],
        "resolve": {
            "nodes": [
                {
                    "id": f"id:{n}",
                    "deps": [{"pkg": f"id:{d}", "dep_kinds": [{"kind": kind}]} for d, kind in edges.get(n, [])],
                }
                for n in sorted(names)
            ]
        },
    }


CLEAN = {
    "bin": [("review-kernel", None), ("plugin-schema", None)],
    "review-kernel": [("review-core", None), ("plugin-api", None), ("serde_json", None)],
    "review-core": [("plugin-api", None)],
    "plugin-schema": [("plugin-api", None), ("jsonschema", None)],
    "plugin-api": [("serde", None)],
}


def with_edges(**extra: list[tuple[str, str | None]]) -> dict:
    edges = {k: list(v) for k, v in CLEAN.items()}
    for name, deps in extra.items():
        edges.setdefault(name.replace("_", "-"), []).extend(deps)
    return metadata(edges)


class SyntheticGraphTests(unittest.TestCase):
    def test_clean_graph_passes(self) -> None:
        violations, _ = graph.check(metadata(CLEAN))
        self.assertEqual(violations, [])

    def test_plugin_to_kernel_edge_fails(self) -> None:
        violations, _ = graph.check(with_edges(plugin_schema=[("review-kernel", None)]))
        self.assertEqual(len(violations), 1)
        self.assertIn("FF-0003-2: plugin crate `plugin-schema` depends on `review-kernel`", violations[0])

    def test_transitive_plugin_to_kernel_edge_fails(self) -> None:
        violations, _ = graph.check(with_edges(plugin_schema=[("helper", None)], helper=[("review-kernel", None)]))
        self.assertEqual(len(violations), 1)
        self.assertIn("plugin-schema -> helper -> review-kernel", violations[0])

    def test_kernel_to_plugin_edge_fails_for_every_kind(self) -> None:
        for kind in (None, "build", "dev"):
            with self.subTest(kind=kind):
                violations, _ = graph.check(with_edges(review_kernel=[("plugin-schema", kind)]))
                self.assertEqual(len(violations), 1)
                self.assertIn("FF-0003-2: `review-kernel` depends on plugin crate `plugin-schema`", violations[0])

    def test_core_with_http_or_git_crate_fails_even_transitively(self) -> None:
        for crate in graph.FORBIDDEN_IN_CORE:
            with self.subTest(crate=crate):
                violations, _ = graph.check(with_edges(review_core=[("wrapper", None)], wrapper=[(crate, None)]))
                self.assertEqual(len(violations), 1)
                self.assertIn(f"`review-core` depends on the HTTP or git crate `{crate}`", violations[0])

    def test_dev_dependency_of_a_reached_crate_does_not_count(self) -> None:
        violations, _ = graph.check(with_edges(plugin_api=[("reqwest", "dev")]))
        self.assertEqual(violations, [])

    def test_workspace_without_a_shared_leaf_crate_is_valid(self) -> None:
        violations, summary = graph.check(metadata(CLEAN))
        self.assertEqual(violations, [])
        self.assertIn(
            "FF-0003-2: checked 0 shared leaf crates against the plugin crates, `review-kernel` and `plugin-api`",
            summary,
        )

    def test_plugins_may_share_a_leaf_crate(self) -> None:
        violations, summary = graph.check(
            with_edges(
                plugin_schema=[("shared-syntax", None)],
                plugin_diff=[("plugin-api", None), ("shared-syntax", None)],
                shared_syntax=[("shared-text", None), ("tree-sitter", None)],
                shared_text=[("serde", None)],
                bin=[("plugin-diff", None)],
            )
        )
        self.assertEqual(violations, [])
        self.assertIn("FF-0003-3: checked 2 shared leaf crates for " + ", ".join(graph.FORBIDDEN_IN_CORE), summary)

    def test_summary_counts_one_shared_leaf_crate_in_the_singular(self) -> None:
        _, summary = graph.check(with_edges(plugin_schema=[("shared-syntax", None)]))
        self.assertIn("FF-0003-3: checked 1 shared leaf crate for " + ", ".join(graph.FORBIDDEN_IN_CORE), summary)

    def test_plugin_to_plugin_edge_fails_for_every_kind(self) -> None:
        for kind in (None, "build", "dev"):
            with self.subTest(kind=kind):
                violations, _ = graph.check(with_edges(plugin_schema=[("plugin-diff", kind)]))
                self.assertEqual(
                    violations,
                    [
                        "FF-0003-2: plugin crate `plugin-schema` depends on plugin crate `plugin-diff`: "
                        "plugin-schema -> plugin-diff"
                    ],
                )

    def test_transitive_plugin_to_plugin_edge_fails(self) -> None:
        violations, _ = graph.check(with_edges(plugin_schema=[("helper", None)], helper=[("plugin-diff", None)]))
        self.assertEqual(len(violations), 1)
        self.assertIn("plugin-schema -> helper -> plugin-diff", violations[0])

    def test_dev_dependency_of_a_reached_crate_does_not_join_two_plugins(self) -> None:
        # The leaf crate's own dev-dependency counts for the leaf crate only.
        violations, _ = graph.check(
            with_edges(plugin_schema=[("shared-syntax", None)], shared_syntax=[("plugin-diff", "dev")])
        )
        self.assertEqual(
            violations,
            [
                "FF-0003-2: shared leaf crate `shared-syntax` depends on plugin crate `plugin-diff`: "
                "shared-syntax -> plugin-diff"
            ],
        )

    def test_shared_leaf_to_plugin_kernel_or_plugin_api_fails_for_every_kind(self) -> None:
        cases = {
            "plugin-diff": "FF-0003-2: shared leaf crate `shared-syntax` depends on plugin crate `plugin-diff`",
            "review-kernel": "FF-0003-2: shared leaf crate `shared-syntax` depends on `review-kernel`",
            "plugin-api": "FF-0003-2: shared leaf crate `shared-syntax` depends on `plugin-api`",
        }
        for target, message in cases.items():
            for kind in (None, "build", "dev"):
                with self.subTest(target=target, kind=kind):
                    violations, _ = graph.check(with_edges(shared_syntax=[("helper", kind)], helper=[(target, None)]))
                    self.assertIn(f"{message}: shared-syntax -> helper -> {target}", violations)

    def test_plugin_reaching_another_plugin_through_a_leaf_crate_fails_twice(self) -> None:
        violations, _ = graph.check(
            with_edges(plugin_schema=[("shared-syntax", None)], shared_syntax=[("plugin-diff", None)])
        )
        self.assertEqual(
            violations,
            [
                "FF-0003-2: plugin crate `plugin-schema` depends on plugin crate `plugin-diff`: "
                "plugin-schema -> shared-syntax -> plugin-diff",
                "FF-0003-2: shared leaf crate `shared-syntax` depends on plugin crate `plugin-diff`: "
                "shared-syntax -> plugin-diff",
            ],
        )

    def test_shared_leaf_with_http_git_or_async_crate_fails_even_transitively(self) -> None:
        for crate in graph.FORBIDDEN_IN_CORE:
            with self.subTest(crate=crate):
                violations, _ = graph.check(
                    with_edges(shared_syntax=[("wrapper", None)], wrapper=[(crate, None)])
                )
                self.assertEqual(
                    violations,
                    [
                        f"FF-0003-3: shared leaf crate `shared-syntax` depends on the HTTP or git crate `{crate}`: "
                        f"shared-syntax -> wrapper -> {crate}"
                    ],
                )

    def test_unreadable_metadata_is_an_error(self) -> None:
        with self.assertRaises(graph.GraphError):
            graph.check({"packages": []})
        no_plugins = metadata({"review-kernel": [("review-core", None)]})
        with self.assertRaises(graph.GraphError):
            graph.check(no_plugins)
        no_api = metadata({k: [d for d in v if d[0] != "plugin-api"] for k, v in CLEAN.items() if k != "plugin-api"})
        with self.assertRaises(graph.GraphError):
            graph.check(no_api)

    def test_cargo_failure_exits_2(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "Cargo.toml"
            proc = subprocess.run(
                [sys.executable, str(SCRIPT), "--manifest-path", str(missing)],
                capture_output=True,
                text=True,
                env={**os.environ, "PATH": tmp},
            )
        self.assertEqual(proc.returncode, 2, proc.stderr)


@unittest.skipUnless(CARGO_TESTS, "set BYTEMARK_HARNESS_CARGO_TESTS=1 to read the real workspace with cargo")
class PlantedWorkspaceTests(unittest.TestCase):
    """Copies the real workspace manifests, plants one edge and runs the script on the copy."""

    def setUp(self) -> None:
        if shutil.which("cargo") is None:
            self.fail("cargo is not on PATH")
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.ws = self.tmp / "harness"
        shutil.copytree(HARNESS, self.ws, ignore=shutil.ignore_patterns("target"))

    def run_check(self, *extra_args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--manifest-path", str(self.ws / "Cargo.toml"), *extra_args],
            capture_output=True,
            text=True,
        )

    def add_dependency(self, crate_dir: str, line: str) -> None:
        manifest = self.ws / crate_dir / "Cargo.toml"
        text = manifest.read_text(encoding="utf-8")
        self.assertIn("[dependencies]\n", text)
        manifest.write_text(text.replace("[dependencies]\n", f"[dependencies]\n{line}\n", 1), encoding="utf-8")

    def test_real_workspace_passes(self) -> None:
        proc = self.run_check()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("FF-0003-2 and FF-0003-3 pass.", proc.stdout)

    def test_planted_plugin_to_kernel_edge_fails(self) -> None:
        self.add_dependency("crates/plugins/json-file", "review-kernel.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("FF-0003-2: plugin crate `plugin-json-file` depends on `review-kernel`", proc.stderr)

    def test_planted_kernel_to_plugin_edge_fails(self) -> None:
        self.add_dependency("crates/review-kernel", "plugin-schema.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("FF-0003-2: `review-kernel` depends on plugin crate `plugin-schema`", proc.stderr)

    def test_planted_plugin_to_plugin_edge_fails(self) -> None:
        self.add_dependency("crates/plugins/json-file", "plugin-schema.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: plugin crate `plugin-json-file` depends on plugin crate `plugin-schema`: "
            "plugin-json-file -> plugin-schema",
            proc.stderr,
        )

    def test_planted_shared_leaf_to_plugin_edge_fails(self) -> None:
        self.add_dependency("crates/shared/syntax", "plugin-schema.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: shared leaf crate `shared-syntax` depends on plugin crate `plugin-schema`: "
            "shared-syntax -> plugin-schema",
            proc.stderr,
        )

    def test_planted_shared_leaf_to_kernel_edge_fails(self) -> None:
        self.add_dependency("crates/shared/syntax", "review-kernel.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: shared leaf crate `shared-syntax` depends on `review-kernel`: shared-syntax -> review-kernel",
            proc.stderr,
        )

    def test_planted_shared_leaf_to_plugin_api_edge_fails(self) -> None:
        self.add_dependency("crates/shared/syntax", "plugin-api.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: shared leaf crate `shared-syntax` depends on `plugin-api`: shared-syntax -> plugin-api",
            proc.stderr,
        )

    def test_planted_ureq_in_shared_leaf_fails(self) -> None:
        self.add_dependency("crates/shared/syntax", "ureq.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-3: shared leaf crate `shared-syntax` depends on the HTTP or git crate `ureq`: shared-syntax -> ureq",
            proc.stderr,
        )

    def test_planted_http_crate_in_review_core_fails(self) -> None:
        planted = self.ws / "planted" / "reqwest"
        (planted / "src").mkdir(parents=True)
        (planted / "Cargo.toml").write_text(
            '[package]\nname = "reqwest"\nversion = "0.0.0"\nedition = "2024"\npublish = false\n',
            encoding="utf-8",
        )
        (planted / "src" / "lib.rs").write_text("", encoding="utf-8")
        self.add_dependency("crates/review-core", 'reqwest = { path = "../../planted/reqwest" }')
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("FF-0003-3: `review-core` depends on the HTTP or git crate `reqwest`", proc.stderr)

    def test_planted_ureq_in_review_core_fails(self) -> None:
        self.add_dependency("crates/review-core", "ureq.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("FF-0003-3: `review-core` depends on the HTTP or git crate `ureq`", proc.stderr)

    def test_locked_rejects_stale_lockfile_without_modifying_it(self) -> None:
        lockfile = self.ws / "Cargo.lock"
        original_lock = lockfile.read_bytes()
        manifest = self.ws / "Cargo.toml"
        text = manifest.read_text(encoding="utf-8")
        updated, count = re.subn(r'(?m)^version = "[^"]+"$', 'version = "9.9.9"', text, count=1)
        self.assertEqual(count, 1, "expected workspace version in Cargo.toml")
        manifest.write_text(updated, encoding="utf-8")

        proc = self.run_check("--locked")
        self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
        self.assertEqual(lockfile.read_bytes(), original_lock)


if __name__ == "__main__":
    unittest.main()
