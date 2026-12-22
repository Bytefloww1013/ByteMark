"""FF-0003-2 and FF-0003-3: the harness crate-graph check, with the allowlists of #223 and the shared
leaf crate rules of #232, and the clippy configuration that refuses I/O calls (#232).

The synthetic cases run everywhere. The cases that plant a crate edge or an I/O call in a copy of the
real workspace and read it with cargo run when BYTEMARK_HARNESS_CARGO_TESTS=1, as the harness CI job
sets it, and fail there if cargo is missing.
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


REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
GIT = "git+https://example.invalid/repo#0123456"


def metadata(
    edges: dict[str, list[tuple[str, str | None]]],
    members: list[str] | None = None,
    *,
    paths: dict[str, str] | None = None,
    non_members: frozenset[str] | set[str] = frozenset(),
) -> dict:
    """Synthetic `cargo metadata` output. Plugin crates are the names that start with `plugin-`
    other than plugin-api; their manifests sit under crates/plugins/. Shared leaf crates are the
    names that start with `shared-`; their manifests sit under crates/shared/. `paths` gives the
    manifest folder under /w of any other in-repo crate, such as a nested crate or a helper crate.
    A crate under /w has no source, as a workspace member or path crate has in Cargo. A crate whose
    name starts with `git-` has a git source, and any other crate comes from the registry.
    A crate in `non_members` is in the repo but not a member."""
    paths = paths or {}
    names = set(edges) | {dep for deps in edges.values() for dep, _ in deps}
    members = members if members is not None else [
        n
        for n in names
        if (n in {"plugin-api", "review-core", "review-kernel", "bin"} or n.startswith(("plugin-", "shared-")) or n in paths)
        and n not in non_members
    ]

    def manifest(name: str) -> str:
        if name in paths:
            return f"/w/{paths[name]}/Cargo.toml"
        if name.startswith("plugin-") and name != "plugin-api":
            return f"/w/crates/plugins/{name[len('plugin-'):]}/Cargo.toml"
        if name.startswith("shared-"):
            return f"/w/crates/shared/{name[len('shared-'):]}/Cargo.toml"
        if name in members:
            return f"/w/crates/{name}/Cargo.toml"
        return f"/registry/{name}/Cargo.toml"

    def package(name: str) -> dict:
        path = manifest(name)
        source = None if path.startswith("/w/") else GIT if name.startswith("git-") else REGISTRY
        return {"id": f"id:{name}", "name": name, "manifest_path": path, "source": source}

    return {
        "workspace_root": "/w",
        "packages": [package(n) for n in sorted(names)],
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


def with_edges(
    *,
    paths: dict[str, str] | None = None,
    non_members: frozenset[str] | set[str] = frozenset(),
    **extra: list[tuple[str, str | None]],
) -> dict:
    edges = {k: list(v) for k, v in CLEAN.items()}
    for name, deps in extra.items():
        edges.setdefault(name.replace("_", "-"), []).extend(deps)
    return metadata(edges, paths=paths, non_members=non_members)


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
                self.assertIn(f"`review-core` depends on the HTTP, git or async crate `{crate}`", violations[0])

    def test_dev_dependency_of_a_reached_crate_does_not_count(self) -> None:
        violations, _ = graph.check(with_edges(plugin_api=[("reqwest", "dev")]))
        self.assertEqual(violations, [])

    def test_workspace_without_a_shared_leaf_crate_is_valid(self) -> None:
        violations, summary = graph.check(metadata(CLEAN))
        self.assertEqual(violations, [])
        self.assertIn(
            "FF-0003-2: checked 0 shared leaf crates for in-repo crates other than shared leaf crates",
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

    def test_plugin_reaching_another_plugin_through_a_leaf_crate_is_reported_once_at_the_leaf_crate(self) -> None:
        # The leaf crate's edge is the root cause. The plugin crate's walk stops at the leaf crate,
        # which the leaf rule checks on its own.
        violations, _ = graph.check(
            with_edges(plugin_schema=[("shared-syntax", None)], shared_syntax=[("plugin-diff", None)])
        )
        self.assertEqual(
            violations,
            [
                "FF-0003-2: shared leaf crate `shared-syntax` depends on plugin crate `plugin-diff`: "
                "shared-syntax -> plugin-diff",
            ],
        )

    def test_shared_leaf_with_http_git_or_async_crate_fails_even_transitively(self) -> None:
        for crate in graph.FORBIDDEN_IN_CORE:
            with self.subTest(crate=crate):
                violations, _ = graph.check(
                    with_edges(
                        plugin_schema=[("shared-syntax", None)],
                        shared_syntax=[("wrapper", None)],
                        wrapper=[(crate, None)],
                    )
                )
                self.assertEqual(
                    violations,
                    [
                        f"FF-0003-3: shared leaf crate `shared-syntax` depends on the HTTP, git or async crate `{crate}`: "
                        f"shared-syntax -> wrapper -> {crate}"
                    ],
                )

    # Round 2 (#223 review): classify crates by folder at any depth, and check in-repo crates
    # against an allowlist.

    def test_nested_shared_leaf_crate_is_checked_as_member_or_path_crate(self) -> None:
        for non_members in (set(), {"shared-sub"}):
            with self.subTest(non_members=non_members):
                violations, summary = graph.check(
                    with_edges(
                        paths={"shared-sub": "crates/shared/syntax/sub"},
                        non_members=non_members,
                        plugin_schema=[("shared-sub", None)],
                        shared_sub=[("plugin-api", None)],
                    )
                )
                self.assertEqual(
                    violations,
                    ["FF-0003-2: shared leaf crate `shared-sub` depends on `plugin-api`: shared-sub -> plugin-api"],
                )
                self.assertIn(
                    "FF-0003-2: checked 1 shared leaf crate for in-repo crates other than shared leaf crates", summary
                )

    def test_nested_plugin_crate_is_checked_as_member_or_path_crate(self) -> None:
        for non_members in (set(), {"plugin-nested"}):
            with self.subTest(non_members=non_members):
                violations, summary = graph.check(
                    with_edges(
                        paths={"plugin-nested": "crates/plugins/schema/nested"},
                        non_members=non_members,
                        bin=[("plugin-nested", None)],
                        plugin_nested=[("review-kernel", None), ("plugin-schema", None)],
                    )
                )
                self.assertEqual(
                    violations,
                    [
                        "FF-0003-2: plugin crate `plugin-nested` depends on plugin crate `plugin-schema`: "
                        "plugin-nested -> plugin-schema",
                        "FF-0003-2: plugin crate `plugin-nested` depends on `review-kernel`: "
                        "plugin-nested -> review-kernel",
                    ],
                )
                self.assertIn(
                    "FF-0003-2: checked 2 plugin crates for in-repo crates other than `plugin-api` and shared leaf "
                    "crates",
                    summary,
                )

    def test_plugin_to_review_core_fails_for_every_kind(self) -> None:
        for kind in (None, "build", "dev"):
            with self.subTest(kind=kind):
                violations, _ = graph.check(with_edges(plugin_schema=[("review-core", kind)]))
                self.assertEqual(
                    violations,
                    [
                        "FF-0003-2: plugin crate `plugin-schema` depends on `review-core`, an in-repo crate that is "
                        "neither `plugin-api` nor a shared leaf crate: plugin-schema -> review-core"
                    ],
                )

    def test_plugin_to_helper_crate_fails_in_or_outside_the_workspace(self) -> None:
        for folder in ("crates/helper", "planted/helper"):
            for non_members in (set(), {"helper"}):
                with self.subTest(folder=folder, non_members=non_members):
                    violations, _ = graph.check(
                        with_edges(
                            paths={"helper": folder},
                            non_members=non_members,
                            plugin_schema=[("helper", None)],
                            helper=[("plugin-api", None), ("ureq", None)],
                        )
                    )
                    self.assertEqual(
                        violations,
                        [
                            "FF-0003-2: plugin crate `plugin-schema` depends on `helper`, an in-repo crate that is "
                            "neither `plugin-api` nor a shared leaf crate: plugin-schema -> helper"
                        ],
                    )

    def test_shared_leaf_to_helper_crate_fails_for_every_kind(self) -> None:
        for kind in (None, "build", "dev"):
            with self.subTest(kind=kind):
                violations, _ = graph.check(
                    with_edges(
                        paths={"helper": "crates/helper"},
                        plugin_schema=[("shared-syntax", None)],
                        shared_syntax=[("helper", kind)],
                    )
                )
                self.assertEqual(
                    violations,
                    [
                        "FF-0003-2: shared leaf crate `shared-syntax` depends on `helper`, an in-repo crate that is "
                        "not a shared leaf crate: shared-syntax -> helper"
                    ],
                )

    def test_nested_shared_leaf_crates_may_use_each_other(self) -> None:
        violations, _ = graph.check(
            with_edges(
                paths={"shared-sub": "crates/shared/syntax/sub"},
                plugin_schema=[("shared-syntax", None)],
                shared_syntax=[("shared-sub", None)],
                shared_sub=[("shared-text", "build")],
            )
        )
        self.assertEqual(violations, [])

    def test_leaf_crate_reaching_a_helper_through_another_leaf_crate_is_reported_once_at_that_leaf(self) -> None:
        violations, _ = graph.check(
            with_edges(
                paths={"helper": "crates/helper"},
                plugin_schema=[("shared-syntax", None)],
                shared_syntax=[("shared-text", None)],
                shared_text=[("helper", None)],
            )
        )
        self.assertEqual(
            violations,
            [
                "FF-0003-2: shared leaf crate `shared-text` depends on `helper`, an in-repo crate that is "
                "not a shared leaf crate: shared-text -> helper"
            ],
        )

    def test_crates_behind_a_forbidden_crate_are_not_reported(self) -> None:
        # helper reaches review-core, review-kernel and a plugin crate, but the plugin crate's
        # edge to helper is the one root cause.
        violations, _ = graph.check(
            with_edges(
                paths={"helper": "crates/helper"},
                plugin_schema=[("helper", None)],
                helper=[("review-kernel", None), ("plugin-diff", None)],
                plugin_diff=[("plugin-api", None)],
            )
        )
        self.assertEqual(
            violations,
            [
                "FF-0003-2: plugin crate `plugin-schema` depends on `helper`, an in-repo crate that is "
                "neither `plugin-api` nor a shared leaf crate: plugin-schema -> helper"
            ],
        )

    def test_kernel_reaching_two_plugin_crates_reports_each_root_cause_once(self) -> None:
        violations, _ = graph.check(
            with_edges(review_kernel=[("plugin-diff", None)], plugin_diff=[("plugin-schema", None)])
        )
        self.assertEqual(
            violations,
            [
                "FF-0003-2: plugin crate `plugin-diff` depends on plugin crate `plugin-schema`: "
                "plugin-diff -> plugin-schema",
                "FF-0003-2: `review-kernel` depends on plugin crate `plugin-diff`: review-kernel -> plugin-diff",
            ],
        )

    def test_build_dependency_of_a_reached_crate_counts_once_for_all_plugins(self) -> None:
        # Every plugin crate reaches helper through plugin-api. The edge from plugin-api is one root
        # cause, so it is reported once, at the first plugin crate by name.
        violations, _ = graph.check(
            with_edges(
                paths={"helper": "crates/helper"},
                plugin_diff=[("plugin-api", None)],
                plugin_api=[("helper", "build")],
            )
        )
        self.assertEqual(
            violations,
            [
                "FF-0003-2: plugin crate `plugin-diff` depends on `helper`, an in-repo crate that is "
                "neither `plugin-api` nor a shared leaf crate: plugin-diff -> plugin-api -> helper"
            ],
        )

    def test_dev_dependency_of_a_reached_crate_does_not_count_for_the_allowlist(self) -> None:
        violations, _ = graph.check(with_edges(paths={"helper": "crates/helper"}, plugin_api=[("helper", "dev")]))
        self.assertEqual(violations, [])

    # #232: the kernel rule, the git source rule and the rule that a plugin crate uses each leaf crate.

    def test_kernel_or_core_to_shared_leaf_fails_for_every_kind(self) -> None:
        for crate in ("review-kernel", "review-core"):
            for kind in (None, "build", "dev"):
                with self.subTest(crate=crate, kind=kind):
                    violations, _ = graph.check(
                        with_edges(plugin_schema=[("shared-syntax", None)], **{crate: [("shared-syntax", kind)]})
                    )
                    self.assertEqual(
                        violations,
                        [f"FF-0003-2: `{crate}` depends on shared leaf crate `shared-syntax`: {crate} -> shared-syntax"],
                    )

    def test_core_reaching_a_shared_leaf_through_plugin_api_is_reported_once(self) -> None:
        violations, _ = graph.check(with_edges(plugin_api=[("shared-syntax", None)]))
        self.assertEqual(
            violations,
            [
                "FF-0003-2: `review-core` depends on shared leaf crate `shared-syntax`: "
                "review-core -> plugin-api -> shared-syntax"
            ],
        )

    def test_plugin_or_shared_leaf_to_git_source_fails_for_every_kind(self) -> None:
        cases = {"plugin-schema": "plugin crate", "shared-syntax": "shared leaf crate"}
        for crate, noun in cases.items():
            for kind in (None, "build", "dev"):
                with self.subTest(crate=crate, kind=kind):
                    violations, _ = graph.check(
                        with_edges(
                            plugin_diff=[("shared-syntax", None)],
                            **{crate: [("wrapper", kind)]},
                            wrapper=[("git-kernel", None)],
                        )
                    )
                    self.assertEqual(
                        violations,
                        [
                            f"FF-0003-2: {noun} `{crate}` depends on `git-kernel`, a crate with a git source: "
                            f"{crate} -> wrapper -> git-kernel"
                        ],
                    )

    def test_kernel_or_core_to_git_source_fails_for_every_kind(self) -> None:
        # A git copy of a shared leaf crate or a plugin crate lies outside the workspace folders.
        for crate in ("review-kernel", "review-core"):
            for kind in (None, "build", "dev"):
                with self.subTest(crate=crate, kind=kind):
                    violations, _ = graph.check(
                        with_edges(**{crate: [("wrapper", kind)]}, wrapper=[("git-shared-syntax", None)])
                    )
                    self.assertEqual(
                        violations,
                        [
                            f"FF-0003-2: `{crate}` depends on `git-shared-syntax`, a crate with a git source: "
                            f"{crate} -> wrapper -> git-shared-syntax"
                        ],
                    )

    def test_git_source_under_the_binary_crate_only_passes(self) -> None:
        violations, _ = graph.check(with_edges(bin=[("git-tool", None)]))
        self.assertEqual(violations, [])

    def test_shared_leaf_that_no_plugin_uses_fails(self) -> None:
        # A use by the binary crate, or only by the tests of another leaf crate, is no plugin's use.
        violations, _ = graph.check(
            with_edges(
                bin=[("shared-lone", None)],
                plugin_schema=[("shared-syntax", None)],
                shared_syntax=[("shared-text", None), ("shared-fixtures", "dev")],
            )
        )
        self.assertEqual(
            violations,
            [
                "FF-0003-2: no plugin crate uses shared leaf crate `shared-fixtures`",
                "FF-0003-2: no plugin crate uses shared leaf crate `shared-lone`",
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
        no_source = metadata(CLEAN)
        del no_source["packages"][0]["source"]
        with self.assertRaises(graph.GraphError):
            graph.check(no_source)
        unknown_member = metadata(CLEAN)
        unknown_member["workspace_members"].append("not-in-packages")
        with self.assertRaises(graph.GraphError):
            graph.check(unknown_member)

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


class ClippyConfigTests(unittest.TestCase):
    def test_the_io_rule_has_one_config_that_no_deeper_file_replaces(self) -> None:
        # clippy reads only the nearest file, so a deeper one would turn the rule off for its crate.
        found = {
            path.relative_to(HARNESS / "crates").as_posix()
            for folder in ("shared", "review-core")
            for name in ("clippy.toml", ".clippy.toml")
            for path in (HARNESS / "crates" / folder).rglob(name)
        }
        self.assertEqual(found, {"shared/clippy.toml", "review-core/clippy.toml"})
        self.assertTrue((HARNESS / "crates/review-core/clippy.toml").samefile(HARNESS / "crates/shared/clippy.toml"))


# A module of planted I/O calls. Clippy must report each line that ends in `// I/O`, and no other.
PLANTED_IO = """
pub mod planted_io {
    use std::fs as disk;
    use std::{fs, io};
    // std::fs::write("x", "y") in a comment is no call.
    pub fn function() -> io::Result<Vec<u8>> {
        fs::read("x") // I/O
    }
    pub fn renamed() -> io::Result<()> {
        disk::write("x", "y") // I/O
    }
    pub fn function_value() -> fn(&'static str) -> io::Result<bool> {
        fs::exists // I/O
    }
    pub fn method_of_a_type() -> bool {
        fs::File::open("x").is_ok() // I/O
    }
    pub fn net() -> bool {
        std::net::TcpStream::connect("localhost:1").is_ok() // I/O
    }
    pub fn trait_method() -> bool {
        use std::net::*;
        "localhost:1".to_socket_addrs().is_ok() // I/O
    }
    pub fn process() -> bool {
        std::process::Command::new("x").status().is_ok() // I/O
    }
    #[test]
    fn in_a_test() {
        assert!(fs::metadata("x").is_err()); // I/O
    }
}
"""


@unittest.skipUnless(CARGO_TESTS, "set BYTEMARK_HARNESS_CARGO_TESTS=1 to read the real workspace with cargo")
class PlantedWorkspaceTests(unittest.TestCase):
    """Copies the real workspace manifests, plants one edge and runs the script on the copy."""

    def setUp(self) -> None:
        if shutil.which("cargo") is None:
            self.fail("cargo is not on PATH")
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.ws = self.tmp / "harness"
        # symlinks=True keeps crates/review-core/clippy.toml a link, as clippy meets it in the repo.
        shutil.copytree(HARNESS, self.ws, symlinks=True, ignore=shutil.ignore_patterns("target"))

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

    def make_crate(self, folder: Path, name: str, dependencies: str = "") -> None:
        (folder / "src").mkdir(parents=True)
        (folder / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.0.0"\nedition = "2024"\npublish = false\n\n'
            f"[dependencies]\n{dependencies}",
            encoding="utf-8",
        )
        (folder / "src" / "lib.rs").write_text("", encoding="utf-8")

    def edit_workspace(self, old: str, new: str) -> None:
        manifest = self.ws / "Cargo.toml"
        text = manifest.read_text(encoding="utf-8")
        self.assertIn(old, text)
        manifest.write_text(text.replace(old, new, 1), encoding="utf-8")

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
            "FF-0003-3: shared leaf crate `shared-syntax` depends on the HTTP, git or async crate `ureq`: "
            "shared-syntax -> ureq",
            proc.stderr,
        )

    def test_planted_nested_shared_leaf_crate_fails(self) -> None:
        # Cargo makes a path crate under the workspace root a member by itself.
        self.make_crate(self.ws / "crates/shared/syntax/sub", "shared-sub", 'plugin-api = { path = "../../../plugin-api" }\n')
        self.add_dependency("crates/plugins/outline", 'shared-sub = { path = "../../shared/syntax/sub" }')
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: shared leaf crate `shared-sub` depends on `plugin-api`: shared-sub -> plugin-api", proc.stderr
        )

    def test_planted_nested_shared_leaf_crate_outside_the_members_fails(self) -> None:
        self.make_crate(self.ws / "crates/shared/syntax/sub", "shared-sub", 'plugin-api = { path = "../../../plugin-api" }\n')
        self.add_dependency("crates/plugins/outline", 'shared-sub = { path = "../../shared/syntax/sub" }')
        self.edit_workspace('resolver = "3"\n', 'resolver = "3"\nexclude = ["crates/shared/syntax/sub"]\n')
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: shared leaf crate `shared-sub` depends on `plugin-api`: shared-sub -> plugin-api", proc.stderr
        )

    def test_planted_nested_plugin_crate_fails(self) -> None:
        self.make_crate(self.ws / "crates/plugins/outline/sub", "plugin-nested", "review-kernel.workspace = true\n")
        self.edit_workspace('    "crates/plugins/*",\n', '    "crates/plugins/*",\n    "crates/plugins/outline/sub",\n')
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: plugin crate `plugin-nested` depends on `review-kernel`: plugin-nested -> review-kernel",
            proc.stderr,
        )

    def test_planted_plugin_to_review_core_edge_fails(self) -> None:
        self.add_dependency("crates/plugins/json-file", "review-core.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: plugin crate `plugin-json-file` depends on `review-core`, an in-repo crate that is "
            "neither `plugin-api` nor a shared leaf crate: plugin-json-file -> review-core",
            proc.stderr,
        )

    def test_planted_plugin_to_helper_crate_fails(self) -> None:
        self.make_crate(self.ws / "crates/helper", "helper", 'plugin-api = { path = "../plugin-api" }\n')
        self.add_dependency("crates/plugins/json-file", 'helper = { path = "../../helper" }')
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: plugin crate `plugin-json-file` depends on `helper`, an in-repo crate that is "
            "neither `plugin-api` nor a shared leaf crate: plugin-json-file -> helper",
            proc.stderr,
        )

    def test_planted_plugin_to_path_crate_outside_the_workspace_fails(self) -> None:
        self.make_crate(self.tmp / "outside/helper", "helper")
        self.add_dependency("crates/plugins/json-file", 'helper = { path = "../../../../outside/helper" }')
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: plugin crate `plugin-json-file` depends on `helper`, an in-repo crate that is "
            "neither `plugin-api` nor a shared leaf crate: plugin-json-file -> helper",
            proc.stderr,
        )

    def test_planted_shared_leaf_to_helper_crate_fails(self) -> None:
        self.make_crate(self.ws / "crates/helper", "helper")
        self.add_dependency("crates/shared/syntax", 'helper = { path = "../../helper" }')
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: shared leaf crate `shared-syntax` depends on `helper`, an in-repo crate that is "
            "not a shared leaf crate: shared-syntax -> helper",
            proc.stderr,
        )

    def test_planted_plugin_to_leaf_to_leaf_passes(self) -> None:
        self.make_crate(self.ws / "crates/shared/text", "shared-text")
        self.add_dependency("crates/shared/syntax", 'shared-text = { path = "../text" }')
        proc = self.run_check()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn(
            "FF-0003-2: checked 2 shared leaf crates for in-repo crates other than shared leaf crates", proc.stdout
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
        self.assertIn("FF-0003-3: `review-core` depends on the HTTP, git or async crate `reqwest`", proc.stderr)

    def test_planted_ureq_in_review_core_fails(self) -> None:
        self.add_dependency("crates/review-core", "ureq.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("FF-0003-3: `review-core` depends on the HTTP, git or async crate `ureq`", proc.stderr)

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

    def test_planted_kernel_or_core_to_shared_leaf_edge_fails(self) -> None:
        self.add_dependency("crates/review-kernel", "shared-syntax.workspace = true")
        self.add_dependency("crates/review-core", "shared-syntax.workspace = true")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        for crate in ("review-kernel", "review-core"):
            self.assertIn(
                f"FF-0003-2: `{crate}` depends on shared leaf crate `shared-syntax`: {crate} -> shared-syntax",
                proc.stderr,
            )

    def test_planted_git_source_of_the_kernel_fails(self) -> None:
        repo = self.tmp / "repo"
        self.make_crate(repo, "review-kernel")
        git = ["git", "-C", str(repo), "-c", "user.name=Test", "-c", "user.email=test@example.com"]
        for args in (["init", "-q"], ["add", "."], ["commit", "-q", "-m", "first"]):
            subprocess.run([*git, *args], check=True)
        line = f'by-git = {{ package = "review-kernel", git = "{repo.as_uri()}" }}'
        self.add_dependency("crates/plugins/json-file", line)
        self.add_dependency("crates/shared/syntax", line)
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        for crate in ("plugin crate `plugin-json-file`", "shared leaf crate `shared-syntax`"):
            self.assertIn(f"FF-0003-2: {crate} depends on `review-kernel`, a crate with a git source: ", proc.stderr)

    def test_planted_shared_leaf_that_no_plugin_uses_fails(self) -> None:
        self.make_crate(self.ws / "crates/shared/lone", "shared-lone")
        proc = self.run_check()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("FF-0003-2: no plugin crate uses shared leaf crate `shared-lone`", proc.stderr)

    def test_planted_io_calls_fail_clippy_in_shared_leaf_crates_and_review_core_only(self) -> None:
        # plugin-api is the control: the same calls pass there. The build script is in a new crate, so
        # the test also shows that a new shared leaf crate needs no configuration of its own.
        expected = set()
        for crate in ("shared/syntax", "review-core", "plugin-api"):
            source = self.ws / "crates" / crate / "src/lib.rs"
            text = source.read_text(encoding="utf-8") + PLANTED_IO
            source.write_text(text, encoding="utf-8")
            if crate != "plugin-api":
                expected |= {
                    f"crates/{crate}/src/lib.rs:{number}"
                    for number, line in enumerate(text.splitlines(), 1)
                    if line.endswith("// I/O")
                }
        self.make_crate(self.ws / "crates/shared/new", "shared-new")
        build_script = "fn main() {\n    std::process::exit(0);\n}\n"
        (self.ws / "crates/shared/new/build.rs").write_text(build_script, encoding="utf-8")
        expected.add("crates/shared/new/build.rs:2")
        packages = [arg for name in ("shared-syntax", "shared-new", "review-core", "plugin-api") for arg in ("-p", name)]
        # The flags of the clippy step in the harness CI job and scripts/verify.sh.
        proc = subprocess.run(
            ["cargo", "clippy", "--manifest-path", str(self.ws / "Cargo.toml"), *packages, "--all-features"]
            + ["--all-targets", "--keep-going", "--message-format", "short", "--", "-D", "warnings"],
            capture_output=True,
            text=True,
            env={**os.environ, "CARGO_TARGET_DIR": str(self.tmp / "target")},
        )
        self.assertNotEqual(proc.returncode, 0, proc.stderr)
        # An error in code that rustc generates has no place, and gives an empty string here.
        found = re.findall(r"^(?:(\S+:\d+):\d+: )?error: use of a disallowed (?:method|type) ", proc.stderr, re.M)
        self.assertEqual(set(found), expected, proc.stderr)
        self.assertNotIn("does not refer to a reachable", proc.stderr)


if __name__ == "__main__":
    unittest.main()
