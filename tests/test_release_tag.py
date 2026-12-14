"""Unit tests for FF-0002-3 (tag shapes) and FF-0002-4 (Latest mark) in check_release_tag.py."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "harness" / "scripts" / "check_release_tag.py"


def run_cli(*args: str, stdin_text: str | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        input=stdin_text,
        capture_output=True,
        text=True,
        check=False,
    )


class HarnessTagModeTests(unittest.TestCase):
    def test_valid_harness_tags_pass(self) -> None:
        for tag in ("harness-v0.1.0", "harness-v1.0.0", "harness-v2.13.45", "harness-v0.0.1"):
            with self.subTest(tag=tag):
                proc = run_cli("--mode", "harness", "--tag", tag)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn("FF-0002-3 pass", proc.stdout)

    def test_action_tag_shape_fails_harness_mode_67_d2(self) -> None:
        for tag in (
            "v0.1.0",
            "v2.0.0",
            "v1",
            "v2",
            "harness-v1",
            "harness-v0.1",
            "harness-v01.0.0",
            "harness-v0.1.0-rc.1",
            "harness-v0.1.0+build.1",
            "harness-v0.1.0 ",
            " harness-v0.1.0",
            "harness-v0.1.0\n",
            "",
            "   ",
            "bytemark-review-v0.1.0",
        ):
            with self.subTest(tag=tag):
                proc = run_cli("--mode", "harness", "--tag", tag)
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertIn("FF-0002-3", proc.stderr)

    def test_cargo_toml_version_match_and_mismatch(self) -> None:
        cargo_toml = ROOT / "harness" / "Cargo.toml"
        ok = run_cli("--mode", "harness", "--tag", "harness-v0.1.0", "--cargo-toml", str(cargo_toml))
        self.assertEqual(ok.returncode, 0, ok.stderr)

        bad = run_cli("--mode", "harness", "--tag", "harness-v0.2.0", "--cargo-toml", str(cargo_toml))
        self.assertEqual(bad.returncode, 1, bad.stdout + bad.stderr)
        self.assertIn("workspace version", bad.stderr)


class ActionTagModeTests(unittest.TestCase):
    def test_valid_action_tags_pass(self) -> None:
        for tag in ("v0.1.0", "v2.0.0", "v10.20.30", "v1", "v2", "v12"):
            with self.subTest(tag=tag):
                proc = run_cli("--mode", "action", "--tag", tag)
                self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_invalid_action_tags_fail(self) -> None:
        for tag in (
            "harness-v0.1.0",
            "v0",
            "v01",
            "v0.1",
            "v1.0.0-alpha.1",
            "1.0.0",
            "",
            "v2 ",
        ):
            with self.subTest(tag=tag):
                proc = run_cli("--mode", "action", "--tag", tag)
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertIn("FF-0002-3", proc.stderr)


class AllTagsModeTests(unittest.TestCase):
    def test_all_valid_tags_from_stdin_pass(self) -> None:
        proc = run_cli("--mode", "all-tags", stdin_text="v0.1.0\nv1\nv2\nv2.0.0\nharness-v0.1.0\n")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("validated 5 repository tag(s)", proc.stdout)

    def test_empty_tag_list_passes(self) -> None:
        proc = run_cli("--mode", "all-tags", stdin_text="")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("validated 0 repository tag(s)", proc.stdout)

    def test_malformed_tag_in_all_tags_fails(self) -> None:
        proc = run_cli("--mode", "all-tags", stdin_text="v2.0.0\nharness-v1\nrelease-1\n")
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("'harness-v1'", proc.stderr)
        self.assertIn("'release-1'", proc.stderr)

    def test_tags_file_argument_works(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tags_file = Path(tmp) / "tags.txt"
            tags_file.write_text("v1\nv2.0.0\nharness-v0.1.0\n", encoding="utf-8")
            proc = run_cli("--mode", "all-tags", "--tags-file", str(tags_file))
            self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_real_repo_tags_pass(self) -> None:
        git_tags = subprocess.run(
            ["git", "tag", "--list"], cwd=ROOT, capture_output=True, text=True, check=True
        ).stdout
        proc = run_cli("--mode", "all-tags", stdin_text=git_tags)
        self.assertEqual(proc.returncode, 0, proc.stderr)


class LatestMarkTests(unittest.TestCase):
    def test_latest_on_action_release_only_passes(self) -> None:
        payload = json.dumps(
            [
                {"tagName": "v2.0.0", "isLatest": True},
                {"tagName": "harness-v0.1.0", "isLatest": False},
            ]
        )
        proc = run_cli("--check-not-latest", "-", "--tag", "harness-v0.1.0", stdin_text=payload)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("FF-0002-4 pass", proc.stdout)

    def test_latest_on_target_harness_release_fails(self) -> None:
        payload = json.dumps(
            [
                {"tagName": "v2.0.0", "isLatest": False},
                {"tagName": "harness-v0.1.0", "isLatest": True},
            ]
        )
        proc = run_cli("--check-not-latest", "-", "--tag", "harness-v0.1.0", stdin_text=payload)
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("harness-v0.1.0", proc.stderr)
        self.assertIn("isLatest=true", proc.stderr)

    def test_latest_on_any_other_harness_release_fails(self) -> None:
        payload = json.dumps(
            [
                {"tagName": "harness-v0.0.9", "isLatest": True},
                {"tagName": "harness-v0.1.0", "isLatest": False},
            ]
        )
        proc = run_cli("--check-not-latest", "-", "--tag", "harness-v0.1.0", stdin_text=payload)
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("harness-v0.0.9", proc.stderr)

    def test_missing_target_tag_in_release_list_fails(self) -> None:
        payload = json.dumps([{"tagName": "v2.0.0", "isLatest": True}])
        proc = run_cli("--check-not-latest", "-", "--tag", "harness-v0.1.0", stdin_text=payload)
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("not found in release list", proc.stderr)

    def test_check_not_latest_reads_json_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "releases.json"
            path.write_text(
                json.dumps([{"tagName": "harness-v0.1.0", "isLatest": False}]),
                encoding="utf-8",
            )
            proc = run_cli("--check-not-latest", str(path), "--tag", "harness-v0.1.0")
            self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_invalid_json_returns_exit_2(self) -> None:
        proc = run_cli("--check-not-latest", "-", stdin_text="{not json")
        self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)


if __name__ == "__main__":
    unittest.main()
