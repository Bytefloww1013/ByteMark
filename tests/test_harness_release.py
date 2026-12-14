"""Structural tests for `.github/workflows/harness-release.yml`."""

from __future__ import annotations

import unittest
from pathlib import Path

try:
    import yaml
except ImportError:  # pragma: no cover - CI installs PyYAML
    yaml = None

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = ROOT / ".github" / "workflows" / "harness-release.yml"


@unittest.skipIf(yaml is None, "PyYAML is not installed")
class HarnessReleaseWorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        self.workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))

    def test_trigger_is_workflow_dispatch_only_with_required_tag_input(self) -> None:
        triggers = self.workflow.get(True, self.workflow.get("on"))
        self.assertEqual(set(triggers.keys()), {"workflow_dispatch"})
        inputs = triggers["workflow_dispatch"]["inputs"]
        self.assertIn("tag", inputs)
        self.assertTrue(inputs["tag"].get("required"))

    def test_job_dependency_order(self) -> None:
        jobs = self.workflow["jobs"]
        self.assertEqual(list(jobs.keys()), ["check-tag", "build", "publish", "pin-bump"])
        self.assertNotIn("needs", jobs["check-tag"])
        self.assertEqual(jobs["build"]["needs"], "check-tag")
        self.assertEqual(jobs["publish"]["needs"], ["check-tag", "build"])
        self.assertEqual(jobs["pin-bump"]["needs"], ["check-tag", "publish"])

    def test_check_tag_runs_ff_0002_3_before_any_build(self) -> None:
        runs = "\n".join(s.get("run", "") for s in self.workflow["jobs"]["check-tag"]["steps"])
        self.assertIn("harness/scripts/check_release_tag.py", runs)
        self.assertIn("--mode harness", runs)
        self.assertIn("--cargo-toml harness/Cargo.toml", runs)
        self.assertIn("--mode all-tags", runs)

    def test_build_matrix_targets_static_musl_without_test_provider(self) -> None:
        build = self.workflow["jobs"]["build"]
        matrix = build["strategy"]["matrix"]["include"]
        self.assertEqual(
            {(m["os"], m["target"], m["asset"]) for m in matrix},
            {
                ("ubuntu-24.04", "x86_64-unknown-linux-musl", "bytemark-review-linux-x64"),
                ("ubuntu-24.04-arm", "aarch64-unknown-linux-musl", "bytemark-review-linux-arm64"),
            },
        )
        runs = "\n".join(s.get("run", "") for s in build["steps"])
        self.assertIn("cargo build", runs)
        self.assertIn("--release", runs)
        self.assertIn("--locked", runs)
        self.assertIn("--bin bytemark-review", runs)
        self.assertNotIn("--all-features", runs)
        self.assertNotIn("--features test-provider", runs)
        self.assertIn("plugin-fake-provider", runs)
        self.assertIn("test-support", runs)
        self.assertIn("statically linked", runs)

    def test_publish_step_order_draft_upload_attest_publish_and_latest_check(self) -> None:
        publish = self.workflow["jobs"]["publish"]
        self.assertEqual(
            publish["permissions"],
            {"contents": "write", "id-token": "write", "attestations": "write"},
        )
        steps = publish["steps"]

        def find_index(predicate) -> int:
            for idx, step in enumerate(steps):
                if predicate(step):
                    return idx
            return -1

        idx_sums = find_index(lambda s: "sha256sum" in s.get("run", "") and "review.schema.json" in s.get("run", ""))
        idx_draft = find_index(
            lambda s: "gh release create" in s.get("run", "")
            and "--draft" in s.get("run", "")
            and "--latest=false" in s.get("run", "")
        )
        idx_upload = find_index(lambda s: "gh release upload" in s.get("run", ""))
        idx_attest = find_index(lambda s: str(s.get("uses", "")).startswith("actions/attest@"))
        idx_publish = find_index(
            lambda s: "gh release edit" in s.get("run", "")
            and "--draft=false" in s.get("run", "")
            and "--latest=false" in s.get("run", "")
        )
        idx_latest = find_index(
            lambda s: "check_release_tag.py" in s.get("run", "") and "--check-not-latest" in s.get("run", "")
        )

        for label, idx in (
            ("sha256sum", idx_sums),
            ("draft", idx_draft),
            ("upload", idx_upload),
            ("attest", idx_attest),
            ("publish", idx_publish),
            ("ff-0002-4", idx_latest),
        ):
            self.assertGreaterEqual(idx, 0, f"missing {label} step in publish job")

        self.assertLess(idx_sums, idx_draft)
        self.assertLess(idx_draft, idx_upload)
        self.assertLess(idx_upload, idx_attest)
        self.assertLess(idx_attest, idx_publish)
        self.assertLess(idx_publish, idx_latest)

        attest_subjects = steps[idx_attest]["with"]["subject-path"]
        for asset in (
            "bytemark-review-linux-x64",
            "bytemark-review-linux-arm64",
            "SHA256SUMS",
            "review.schema.json",
        ):
            self.assertIn(asset, attest_subjects)

    def test_pin_bump_uses_app_token_updater_and_version_rule(self) -> None:
        pin_bump = self.workflow["jobs"]["pin-bump"]
        steps = pin_bump["steps"]
        app_steps = [s for s in steps if str(s.get("uses", "")).startswith("actions/create-github-app-token@")]
        self.assertEqual(len(app_steps), 1)
        self.assertEqual(app_steps[0]["with"]["app-id"], "${{ secrets.HARNESS_PIN_APP_ID }}")
        self.assertEqual(app_steps[0]["with"]["private-key"], "${{ secrets.HARNESS_PIN_APP_PRIVATE_KEY }}")

        runs = "\n".join(s.get("run", "") for s in steps)
        self.assertIn("harness/scripts/update_harness_pin.py", runs)
        self.assertIn("bytemark/harness-pin.json", runs)
        self.assertIn("gh pr create", runs)
        self.assertIn("While `opencode` is the default, this pin bump ships as a patch Action release", runs)


if __name__ == "__main__":
    unittest.main()
