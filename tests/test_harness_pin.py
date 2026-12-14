"""Tests for `bytemark/harness-pin.json` and `harness/scripts/update_harness_pin.py`."""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PIN_FILE = ROOT / "bytemark" / "harness-pin.json"
CARGO_TOML = ROOT / "harness" / "Cargo.toml"
UPDATER = ROOT / "harness" / "scripts" / "update_harness_pin.py"
TAG_SCRIPT = ROOT / "harness" / "scripts" / "check_release_tag.py"

X64_SHA = "a" * 64
ARM64_SHA = "b" * 64
SCHEMA_SHA = "c" * 64


def load_module(path: Path, name: str):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


UPDATER_MOD = load_module(UPDATER, "update_harness_pin")
TAG_MOD = load_module(TAG_SCRIPT, "check_release_tag")


def run_updater(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(UPDATER), *args],
        capture_output=True,
        text=True,
        check=False,
    )


class CommittedPinTests(unittest.TestCase):
    def test_committed_pin_matches_schema_and_cargo_version(self) -> None:
        data = json.loads(PIN_FILE.read_text(encoding="utf-8"))
        # Before the first harness release publishes, sha256 may be empty "".
        errors = UPDATER_MOD.validate_pin(data, allow_empty_sha256=True)
        self.assertEqual(errors, [], f"committed pin invalid: {errors}")

        workspace_version = TAG_MOD.read_workspace_version(CARGO_TOML)
        self.assertEqual(data["version"], workspace_version)
        self.assertEqual(data["tag"], f"harness-v{workspace_version}")
        self.assertEqual(data["targets"]["linux-x64"]["asset"], "bytemark-review-linux-x64")
        self.assertEqual(data["targets"]["linux-arm64"]["asset"], "bytemark-review-linux-arm64")

    def test_pin_file_is_outside_harness_shared_paths(self) -> None:
        selector_mod = load_module(ROOT / ".github" / "scripts" / "harness_select.py", "harness_select")
        self.assertFalse(selector_mod.is_shared(b"bytemark/harness-pin.json"))


class UpdaterScriptTests(unittest.TestCase):
    def test_updates_pin_deterministically_from_sha256sums(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            checksums = tmp_path / "SHA256SUMS"
            checksums.write_text(
                f"{X64_SHA}  bytemark-review-linux-x64\n"
                f"{ARM64_SHA}  bytemark-review-linux-arm64\n"
                f"{SCHEMA_SHA}  review.schema.json\n",
                encoding="utf-8",
            )
            pin_out = tmp_path / "harness-pin.json"
            proc = run_updater(
                "--checksums",
                str(checksums),
                "--version",
                "0.1.0",
                "--tag",
                "harness-v0.1.0",
                "--pin-file",
                str(pin_out),
                "--print-markdown-table",
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn(X64_SHA, proc.stdout)
            self.assertIn(ARM64_SHA, proc.stdout)

            written = json.loads(pin_out.read_text(encoding="utf-8"))
            self.assertEqual(UPDATER_MOD.validate_pin(written, allow_empty_sha256=False), [])
            self.assertEqual(written["version"], "0.1.0")
            self.assertEqual(written["tag"], "harness-v0.1.0")
            self.assertEqual(written["targets"]["linux-x64"]["sha256"], X64_SHA)
            self.assertEqual(written["targets"]["linux-arm64"]["sha256"], ARM64_SHA)

    def test_rejects_missing_target_asset(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            checksums = tmp_path / "SHA256SUMS"
            checksums.write_text(f"{X64_SHA}  bytemark-review-linux-x64\n", encoding="utf-8")
            proc = run_updater(
                "--checksums",
                str(checksums),
                "--version",
                "0.1.0",
                "--pin-file",
                str(tmp_path / "pin.json"),
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("bytemark-review-linux-arm64", proc.stderr)

    def test_rejects_bad_digest_or_uppercase_hex(self) -> None:
        cases = [
            f"{'A' * 64}  bytemark-review-linux-x64\n{ARM64_SHA}  bytemark-review-linux-arm64\n",
            f"not-a-sha  bytemark-review-linux-x64\n{ARM64_SHA}  bytemark-review-linux-arm64\n",
            f"{'a' * 63}  bytemark-review-linux-x64\n{ARM64_SHA}  bytemark-review-linux-arm64\n",
        ]
        for idx, body in enumerate(cases):
            with self.subTest(case=idx), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                checksums = tmp_path / "SHA256SUMS"
                checksums.write_text(body, encoding="utf-8")
                proc = run_updater(
                    "--checksums",
                    str(checksums),
                    "--version",
                    "0.1.0",
                    "--pin-file",
                    str(tmp_path / "pin.json"),
                )
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)

    def test_rejects_mismatched_tag_or_bad_version(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            checksums = tmp_path / "SHA256SUMS"
            checksums.write_text(
                f"{X64_SHA}  bytemark-review-linux-x64\n{ARM64_SHA}  bytemark-review-linux-arm64\n",
                encoding="utf-8",
            )
            bad_tag = run_updater(
                "--checksums",
                str(checksums),
                "--version",
                "0.1.0",
                "--tag",
                "v0.1.0",
                "--pin-file",
                str(tmp_path / "pin.json"),
            )
            self.assertEqual(bad_tag.returncode, 1, bad_tag.stdout + bad_tag.stderr)

            bad_ver = run_updater(
                "--checksums",
                str(checksums),
                "--version",
                "0.1",
                "--pin-file",
                str(tmp_path / "pin.json"),
            )
            self.assertEqual(bad_ver.returncode, 1, bad_ver.stdout + bad_ver.stderr)


if __name__ == "__main__":
    unittest.main()
