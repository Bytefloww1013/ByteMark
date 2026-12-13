"""FF-0002-1 and FF-0002-2: the layout check on planted fixture trees and on the real tree.

Each fixture is a temporary Git repository. `git add` is enough, because the check reads
`git ls-files`. No fixture file is tracked in this repo, so the real tree stays valid.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / ".github" / "scripts" / "check_layout.py"
GIT_ENV = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
VALID_OUTPUT = "FF-0002-1 [b'action.yml']\nFF-0002-2 []\n"


def run_check(cwd: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run([sys.executable, str(SCRIPT)], cwd=cwd, capture_output=True, text=True, env=GIT_ENV)


class LayoutFixtureTests(unittest.TestCase):
    def tree(self, *paths: str) -> Path:
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        subprocess.run(["git", "init", "-q", str(tmp)], check=True, env=GIT_ENV)
        for rel in paths:
            path = tmp / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("x\n", encoding="utf-8")
        if paths:
            subprocess.run(["git", "add", "--", *paths], cwd=tmp, check=True, env=GIT_ENV)
        return tmp

    def assert_fails(self, proc: subprocess.CompletedProcess[str], *names: str) -> None:
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        for n in names:
            self.assertIn(n, proc.stdout)

    def test_valid_tree_prints_the_exact_output(self) -> None:
        proc = run_check(self.tree("action.yml", "transaction.yml", "OtherCargo.toml", "harness/Cargo.toml"))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout, VALID_OUTPUT)

    def test_missing_root_action_fails(self) -> None:
        self.assert_fails(run_check(self.tree("README.md")), "FF-0002-1 []")

    def test_extra_action_metadata_at_any_depth_fails(self) -> None:
        for extra in ("sub/action.yml", "a/b/action.yaml", "action.yaml"):
            with self.subTest(extra=extra):
                self.assert_fails(run_check(self.tree("action.yml", extra)), repr(extra.encode()))

    def test_git_quoted_path_is_read_as_bytes(self) -> None:
        proc = run_check(self.tree("action.yml", "café/action.yaml"))
        self.assert_fails(proc, repr("café/action.yaml".encode()))

    def test_exact_basenames_only(self) -> None:
        proc = run_check(self.tree("action.yml", "transaction.yml", "my-action.yaml", "action.yml.bak"))
        self.assertEqual(proc.returncode, 0, proc.stdout)

    def test_rust_files_outside_harness_fail(self) -> None:
        planted = (
            "café/outside.rs",
            "café/rust-toolchain.toml",
            "harness-old/Cargo.lock",
            "Cargo.toml",
            "tools/rust-toolchain",
            "lib.rs",
        )
        proc = run_check(self.tree("action.yml", *planted))
        self.assert_fails(proc, *(repr(p.encode()) for p in planted))

    def test_rust_files_under_harness_pass(self) -> None:
        proc = run_check(
            self.tree(
                "action.yml",
                "harness/Cargo.toml",
                "harness/Cargo.lock",
                "harness/rust-toolchain.toml",
                "harness/rust-toolchain",
                "harness/crates/x/src/lib.rs",
            )
        )
        self.assertEqual(proc.returncode, 0, proc.stdout)
        self.assertEqual(proc.stdout, VALID_OUTPUT)

    def test_git_ls_files_failure_fails(self) -> None:
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        env = {**GIT_ENV, "GIT_CEILING_DIRECTORIES": str(tmp.parent)}
        proc = subprocess.run([sys.executable, str(SCRIPT)], cwd=tmp, capture_output=True, text=True, env=env)
        self.assertNotEqual(proc.returncode, 0)
        self.assertNotIn("FF-0002-1", proc.stdout)


class RealTreeTests(unittest.TestCase):
    def test_real_tree_passes_with_the_exact_output(self) -> None:
        proc = run_check(ROOT)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(proc.stdout, VALID_OUTPUT)


if __name__ == "__main__":
    unittest.main()
