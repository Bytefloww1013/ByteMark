"""Unit and workflow tests for FF-0003-9 (`check_kernel_review_label.py` and `harness-ff-0003-9.yml`)."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

try:
    import yaml
except ImportError:  # pragma: no cover - CI installs PyYAML
    yaml = None

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "harness" / "scripts" / "check_kernel_review_label.py"
WORKFLOW = ROOT / ".github" / "workflows" / "harness-ff-0003-9.yml"
CI_WORKFLOW = ROOT / ".github" / "workflows" / "ci.yml"


def run_gate(
    *args: str,
    labels_json: list[dict[str, str]] | None = None,
) -> subprocess.CompletedProcess[str]:
    env = dict(os.environ)
    if labels_json is not None:
        env["PR_LABELS_JSON"] = json.dumps(labels_json)
    else:
        env.pop("PR_LABELS_JSON", None)
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )


class KernelReviewLabelGateTests(unittest.TestCase):
    def _write_temp(self, tmp: Path, name: str, content: str) -> Path:
        path = tmp / name
        path.write_text(content, encoding="utf-8")
        return path

    def test_pre_activation_skips_cleanly_without_enforce(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            tags = self._write_temp(tmp_path, "tags.txt", "v0.1.0\nv1\nv2\nv2.0.0\n")
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "A\tharness/crates/plugins/new-plug/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            proc = run_gate("--tags-file", str(tags), "--diff-file", str(diff))
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("skipping kernel-review label enforcement", proc.stdout)

    def test_pre_activation_with_enforce_flag_blocks_missing_label(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "A\tharness/crates/plugins/new-plug/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            proc = run_gate("--enforce", "--diff-file", str(diff))
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("kernel-reviewed", proc.stderr)
            self.assertIn("new-plug", proc.stderr)

    def test_plugin_only_change_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "A\tharness/crates/plugins/new-plug/Cargo.toml\n"
                "A\tharness/crates/plugins/new-plug/src/lib.rs\n",
            )
            proc = run_gate("--enforce", "--diff-file", str(diff))
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("not triggered", proc.stdout)

    def test_kernel_only_change_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "M\tharness/crates/review-kernel/src/lib.rs\n"
                "M\tharness/crates/plugins/diff/src/lib.rs\n",
            )
            proc = run_gate("--enforce", "--diff-file", str(diff))
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("not triggered", proc.stdout)

    def test_existing_plugin_manifest_edit_plus_kernel_change_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "M\tharness/crates/plugins/diff/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            proc = run_gate("--enforce", "--diff-file", str(diff))
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("not triggered", proc.stdout)

    def test_new_plugin_plus_kernel_change_after_activation_without_label_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            tags = self._write_temp(tmp_path, "tags.txt", "v2.0.0\nharness-v0.1.0\n")
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "A\tharness/crates/plugins/markdown/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            proc = run_gate(
                "--tags-file",
                str(tags),
                "--diff-file",
                str(diff),
                labels_json=[{"name": "harness"}, {"name": "enhancement"}],
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("FF-0003-9 fail", proc.stderr)
            self.assertIn("kernel-reviewed", proc.stderr)

    def test_new_plugin_plus_kernel_change_with_kernel_reviewed_label_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            tags = self._write_temp(tmp_path, "tags.txt", "v2.0.0\nharness-v0.1.0\n")
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "A\tharness/crates/plugins/markdown/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            proc = run_gate(
                "--tags-file",
                str(tags),
                "--diff-file",
                str(diff),
                labels_json=[{"name": "harness"}, {"name": "kernel-reviewed"}],
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("FF-0003-9 pass", proc.stdout)


@unittest.skipIf(yaml is None, "PyYAML is not installed")
class KernelReviewWorkflowTests(unittest.TestCase):
    def test_workflow_triggers_and_separation_from_ci(self) -> None:
        wf = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
        triggers = wf.get(True, wf.get("on"))
        self.assertEqual(set(triggers.keys()), {"pull_request"})
        self.assertEqual(
            triggers["pull_request"]["types"],
            ["opened", "synchronize", "reopened", "labeled", "unlabeled"],
        )

        job = wf["jobs"]["kernel-review-label"]
        runs = "\n".join(s.get("run", "") for s in job["steps"])
        self.assertIn("harness/scripts/check_kernel_review_label.py", runs)

        # FF-0003-9 must live in its own workflow file, never in ci.yml.
        ci_text = CI_WORKFLOW.read_text(encoding="utf-8")
        self.assertNotIn("check_kernel_review_label.py", ci_text)
        self.assertNotIn("FF-0003-9", ci_text)


if __name__ == "__main__":
    unittest.main()
