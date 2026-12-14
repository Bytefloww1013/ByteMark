"""Tests for `bytemark/harness-pin.json` and `harness/scripts/update_harness_pin.py`."""

from __future__ import annotations

import importlib.util
import json
import os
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


def base_branch_has_populated_pin(
    repo_root: Path = ROOT,
    base_refs: tuple[str, ...] | None = None,
) -> bool:
    """Return True if the base branch already carries a populated `bytemark/harness-pin.json`."""
    if base_refs is None:
        candidates: list[str] = []
        base_ref_env = os.environ.get("GITHUB_BASE_REF", "").strip()
        if base_ref_env:
            candidates.append(f"origin/{base_ref_env}")
            candidates.append(base_ref_env)
        candidates.extend(["origin/main", "main"])
        base_refs = tuple(dict.fromkeys(candidates))

    for ref in base_refs:
        proc = subprocess.run(
            ["git", "show", f"{ref}:bytemark/harness-pin.json"],
            cwd=repo_root,
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            continue
        try:
            base_pin = json.loads(proc.stdout)
        except ValueError:
            continue
        if UPDATER_MOD.has_populated_digests(base_pin):
            return True
        return False
    return False


class CommittedPinTests(unittest.TestCase):
    def test_committed_pin_matches_schema_independent_of_workspace_version(self) -> None:
        data = json.loads(PIN_FILE.read_text(encoding="utf-8"))
        # Empty digests are only permitted for the exact 0.1.0 bootstrap placeholder
        # before the base branch carries a populated pin.
        allow_bootstrap = not base_branch_has_populated_pin()
        errors = UPDATER_MOD.validate_pin(data, allow_empty_sha256=allow_bootstrap)
        self.assertEqual(errors, [], f"committed pin invalid: {errors}")

        self.assertEqual(data["tag"], f"harness-v{data['version']}")
        self.assertEqual(data["targets"]["linux-x64"]["asset"], "bytemark-review-linux-x64")
        self.assertEqual(data["targets"]["linux-arm64"]["asset"], "bytemark-review-linux-arm64")

    def test_pin_at_0_1_0_coexists_with_0_1_1_workspace_cargo_toml(self) -> None:
        pin = UPDATER_MOD.build_pin(
            "0.1.0",
            {
                "bytemark-review-linux-x64": X64_SHA,
                "bytemark-review-linux-arm64": ARM64_SHA,
            },
            tag="harness-v0.1.0",
        )
        self.assertEqual(UPDATER_MOD.validate_pin(pin, allow_empty_sha256=False), [])

        with tempfile.TemporaryDirectory() as tmp:
            cargo_toml = Path(tmp) / "Cargo.toml"
            cargo_toml.write_text('[workspace.package]\nversion = "0.1.1"\n', encoding="utf-8")
            self.assertEqual(TAG_MOD.read_workspace_version(cargo_toml), "0.1.1")
            self.assertEqual(TAG_MOD.check_harness_tag("harness-v0.1.1", cargo_toml=cargo_toml), [])
            # Pin stays valid at 0.1.0 while workspace advances to 0.1.1.
            self.assertEqual(UPDATER_MOD.validate_pin(pin, allow_empty_sha256=False), [])

    def test_pin_file_is_outside_harness_shared_paths(self) -> None:
        selector_mod = load_module(ROOT / ".github" / "scripts" / "harness_select.py", "harness_select")
        self.assertFalse(selector_mod.is_shared(b"bytemark/harness-pin.json"))


class PinBootstrapAndDigestPolicyTests(unittest.TestCase):
    def _bootstrap_pin(self) -> dict:
        return {
            "version": "0.1.0",
            "tag": "harness-v0.1.0",
            "targets": {
                "linux-x64": {"asset": "bytemark-review-linux-x64", "sha256": ""},
                "linux-arm64": {"asset": "bytemark-review-linux-arm64", "sha256": ""},
            },
        }

    def test_rejects_mixed_populated_and_empty_digests_even_with_allow_empty(self) -> None:
        pin = UPDATER_MOD.build_pin(
            "0.1.0",
            {
                "bytemark-review-linux-x64": X64_SHA,
                "bytemark-review-linux-arm64": ARM64_SHA,
            },
            tag="harness-v0.1.0",
        )
        pin["targets"]["linux-x64"]["sha256"] = ""
        errors = UPDATER_MOD.validate_pin(pin, allow_empty_sha256=True)
        self.assertTrue(errors, "clearing one digest in a populated pin must fail validation")
        self.assertTrue(any("linux-x64" in err for err in errors), errors)

    def test_rejects_non_bootstrap_empty_digests(self) -> None:
        pin = self._bootstrap_pin()
        pin["version"] = "0.1.1"
        pin["tag"] = "harness-v0.1.1"
        errors = UPDATER_MOD.validate_pin(pin, allow_empty_sha256=True)
        self.assertEqual(len(errors), 2, errors)

    def test_bootstrap_placeholder_fails_when_empty_not_allowed(self) -> None:
        errors = UPDATER_MOD.validate_pin(self._bootstrap_pin(), allow_empty_sha256=False)
        self.assertEqual(len(errors), 2, errors)

    def test_populated_base_branch_disables_bootstrap_empty_exception(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            git_env = {
                "GIT_AUTHOR_NAME": "Test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "Test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }
            subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, check=True)
            pin_path = repo / "bytemark" / "harness-pin.json"
            pin_path.parent.mkdir(parents=True)

            # Before digests are populated on main, bootstrap placeholder is allowed.
            pin_path.write_text(UPDATER_MOD.format_pin_json(self._bootstrap_pin()), encoding="utf-8")
            subprocess.run(["git", "add", "bytemark/harness-pin.json"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "bootstrap"], cwd=repo, env=git_env, check=True)
            self.assertFalse(base_branch_has_populated_pin(repo, base_refs=("main",)))

            # Once main has populated digests, bootstrap empty exception ends.
            populated = UPDATER_MOD.build_pin(
                "0.1.0",
                {
                    "bytemark-review-linux-x64": X64_SHA,
                    "bytemark-review-linux-arm64": ARM64_SHA,
                },
                tag="harness-v0.1.0",
            )
            pin_path.write_text(UPDATER_MOD.format_pin_json(populated), encoding="utf-8")
            subprocess.run(["git", "add", "bytemark/harness-pin.json"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "populate"], cwd=repo, env=git_env, check=True)
            self.assertTrue(base_branch_has_populated_pin(repo, base_refs=("main",)))
            allow_bootstrap = not base_branch_has_populated_pin(repo, base_refs=("main",))
            self.assertFalse(allow_bootstrap)
            self.assertTrue(UPDATER_MOD.validate_pin(self._bootstrap_pin(), allow_empty_sha256=allow_bootstrap))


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
