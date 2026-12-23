"""Structural tests for `.github/workflows/harness-release.yml`."""

from __future__ import annotations

import copy
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from tests.harness_stubs import write_exec

try:
    import yaml
except ImportError:  # pragma: no cover - CI installs PyYAML
    yaml = None

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = ROOT / ".github" / "workflows" / "harness-release.yml"
CI_WORKFLOW = ROOT / ".github" / "workflows" / "ci.yml"

# Reviewed actions/attest v4+ commit SHAs (verified against upstream tags).
VERIFIED_ATTEST_V4_PLUS_SHAS = frozenset(
    {
        "1e69f48acb82d1966a394da916b4c1698aa569d6",  # v4
    }
)


def assert_verified_attest_v4_plus(test_case: unittest.TestCase, attest_uses: str, raw_workflow: str) -> None:
    if re.fullmatch(r"actions/attest@v([4-9]|[1-9][0-9]+)", attest_uses):
        return
    sha_match = re.fullmatch(r"actions/attest@([0-9a-f]{40})", attest_uses)
    test_case.assertIsNotNone(
        sha_match,
        f"automatic provenance requires actions/attest@v4+ or a reviewed v4+ SHA pin, got {attest_uses!r}",
    )
    assert sha_match is not None
    sha = sha_match.group(1)
    test_case.assertIn(
        sha,
        VERIFIED_ATTEST_V4_PLUS_SHAS,
        f"actions/attest SHA {sha!r} is not in VERIFIED_ATTEST_V4_PLUS_SHAS; verify upstream v4+ tag before pinning",
    )
    test_case.assertRegex(
        raw_workflow,
        rf"uses:\s*{re.escape(attest_uses)}\s+#\s*v([4-9]|[1-9][0-9]+)(\.\d+\.\d+)?\b",
        f"SHA-pinned {attest_uses!r} must carry a # v4+ version comment",
    )


def publish_latest_flag_problems(publish_job: dict) -> list[str]:
    """Validate that `gh release create` and `gh release edit` set `--latest=false` explicitly (FF-0002-4)."""
    problems: list[str] = []
    steps = publish_job.get("steps", [])
    for cmd in ("gh release create", "gh release edit"):
        matching_runs = [s.get("run", "") for s in steps if cmd in s.get("run", "")]
        if len(matching_runs) != 1:
            problems.append(f"expected exactly 1 `{cmd}` step, found {len(matching_runs)}")
            continue
        tokens = re.findall(r"--latest\S*", matching_runs[0])
        if not tokens:
            problems.append(f"`{cmd}` must pass `--latest=false` explicitly")
        elif any(token != "--latest=false" for token in tokens):
            problems.append(f"`{cmd}` must pass only `--latest=false`, found {tokens!r}")
    return problems


def latest_check_step(workflow: dict) -> dict:
    return next(s for s in workflow["jobs"]["verify-latest"]["steps"] if "--check-not-latest" in s.get("run", ""))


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
        # Issue #50 chose a hand-written release workflow over release-plz defaults.
        self.assertFalse((ROOT / "release-plz.toml").exists())
        self.assertFalse((ROOT / "harness" / "release-plz.toml").exists())
        self.assertIn("plugins", inputs)
        self.assertFalse(inputs["plugins"].get("required", False))
        self.assertEqual(inputs["plugins"].get("default"), "default")
        self.assertEqual(inputs["pin_bump_only"].get("type"), "boolean")
        self.assertIs(inputs["pin_bump_only"].get("default"), False)

    def test_job_dependency_order(self) -> None:
        jobs = self.workflow["jobs"]
        self.assertEqual(list(jobs.keys()), ["check-tag", "build", "publish", "verify-latest", "pin-bump"])
        self.assertNotIn("needs", jobs["check-tag"])
        self.assertEqual(jobs["build"]["needs"], "check-tag")
        self.assertEqual(jobs["publish"]["needs"], ["check-tag", "build"])
        self.assertEqual(jobs["verify-latest"]["needs"], ["check-tag", "publish"])
        self.assertNotIn("continue-on-error", jobs["verify-latest"], "a failed Latest check must fail the run")
        self.assertEqual(jobs["verify-latest"]["permissions"], {"contents": "read"})
        # pin-bump must not wait for verify-latest: a published release always gets its pin-bump PR (#275).
        self.assertEqual(jobs["pin-bump"]["needs"], ["check-tag", "publish"])

    def test_jobs_set_timeout_limits(self) -> None:
        expected = {"check-tag": 15, "build": 30, "publish": 30, "verify-latest": 15, "pin-bump": 30}
        jobs = self.workflow["jobs"]
        for name, minutes in expected.items():
            with self.subTest(job=name):
                self.assertEqual(jobs[name].get("timeout-minutes"), minutes)

    def test_check_tag_fetches_all_tags_and_runs_ff_0002_3_before_any_build(self) -> None:
        steps = self.workflow["jobs"]["check-tag"]["steps"]
        runs = "\n".join(s.get("run", "") for s in steps)
        self.assertIn("git fetch --no-recurse-submodules --tags origin", runs)
        self.assertIn("harness/scripts/check_release_tag.py", runs)
        self.assertIn("--mode harness", runs)
        self.assertIn("--cargo-toml harness/Cargo.toml", runs)
        self.assertIn("--mode all-tags", runs)

        idx_fetch = next(
            i for i, s in enumerate(steps)
            if "git fetch --no-recurse-submodules --tags origin" in s.get("run", "")
        )
        idx_tag = next(
            i for i, s in enumerate(steps)
            if "--mode harness" in s.get("run", "")
        )
        idx_all_tags = next(
            i for i, s in enumerate(steps)
            if "--mode all-tags" in s.get("run", "")
        )
        self.assertLess(idx_fetch, idx_tag)
        self.assertLess(idx_fetch, idx_all_tags)
        self.assertIn("harness/scripts/release_harness.py", runs)
        self.assertIn("--resolve-plugins", runs)
        outputs = self.workflow["jobs"]["check-tag"]["outputs"]
        for key in (
            "plugins_mode",
            "plugins_csv",
            "plugins_summary",
            "excluded_plugins",
            "no_default_features",
            "cargo_features",
        ):
            self.assertIn(key, outputs)

    def test_check_tag_plugin_step_validates_allowlist_and_blocks_test_provider(self) -> None:
        steps = self.workflow["jobs"]["check-tag"]["steps"]
        plugin_step = next(s for s in steps if s.get("id") == "plugins")
        with tempfile.TemporaryDirectory() as tmp:
            gh_out = Path(tmp) / "github_output.txt"
            gh_out.write_text("", encoding="utf-8")
            ok_proc = subprocess.run(
                ["bash", "-euo", "pipefail", "-c", plugin_step["run"]],
                cwd=ROOT,
                env={
                    **os.environ,
                    "RELEASE_PLUGINS": "read,find,shell",
                    "GITHUB_OUTPUT": str(gh_out),
                },
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(ok_proc.returncode, 0, ok_proc.stdout + ok_proc.stderr)
            out_map = dict(
                line.split("=", 1)
                for line in gh_out.read_text(encoding="utf-8").splitlines()
                if "=" in line
            )
            self.assertEqual(out_map["plugins_mode"], "custom")
            self.assertEqual(out_map["no_default_features"], "true")
            self.assertEqual(out_map["cargo_features"], "read,find,shell")
            self.assertIn("telemetry-log", out_map["excluded_plugins"])
            self.assertIn("grep", out_map["excluded_plugins"])

            for bad in ("test-provider", "read,test-provider", "unknown-plugin", "read;id", "read,read"):
                with self.subTest(bad=bad):
                    bad_out = Path(tmp) / "bad_output.txt"
                    bad_out.write_text("", encoding="utf-8")
                    bad_proc = subprocess.run(
                        ["bash", "-euo", "pipefail", "-c", plugin_step["run"]],
                        cwd=ROOT,
                        env={
                            **os.environ,
                            "RELEASE_PLUGINS": bad,
                            "GITHUB_OUTPUT": str(bad_out),
                        },
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertNotEqual(bad_proc.returncode, 0, f"expected failure for {bad!r}")
                    self.assertEqual(bad_out.read_text(encoding="utf-8"), "")

    def test_ci_verify_fetches_all_tags_before_ff_0002_3_check(self) -> None:
        ci = yaml.safe_load(CI_WORKFLOW.read_text(encoding="utf-8"))
        steps = ci["jobs"]["verify"]["steps"]
        tag_steps = [
            s.get("run", "")
            for s in steps
            if "check_release_tag.py" in s.get("run", "")
        ]
        self.assertEqual(len(tag_steps), 1)
        run_script = tag_steps[0]
        self.assertIn("git fetch --no-recurse-submodules --tags origin", run_script)
        self.assertLess(
            run_script.index("git fetch --no-recurse-submodules --tags origin"),
            run_script.index("git tag --list"),
        )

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

        # Both the cargo tree guard and cargo build must forward resolved plugin feature flags.
        tree_step = next(s for s in build["steps"] if "cargo tree" in s.get("run", ""))
        build_step = next(s for s in build["steps"] if "cargo build" in s.get("run", ""))
        for step_name, step in (("cargo tree", tree_step), ("cargo build", build_step)):
            env = step.get("env", {})
            self.assertEqual(env.get("NO_DEFAULT_FEATURES"), "${{ needs.check-tag.outputs.no_default_features }}", step_name)
            self.assertEqual(env.get("CARGO_FEATURES"), "${{ needs.check-tag.outputs.cargo_features }}", step_name)
            self.assertIn("--no-default-features", step["run"], step_name)
            self.assertIn('--features "$CARGO_FEATURES"', step["run"], step_name)
            self.assertIn('"${CARGO_FEATURE_ARGS[@]}"', step["run"], step_name)

    def test_publish_step_order_draft_upload_attest_publish_then_latest_job(self) -> None:
        self.assertNotIn("concurrency", self.workflow, "concurrency must scope only to publish, not workflow-wide")
        self.assertNotIn("concurrency", self.workflow["jobs"]["check-tag"], "check-tag must stay independent")
        build = self.workflow["jobs"]["build"]
        self.assertNotIn("concurrency", build, "builds must stay independent")
        self.assertNotIn("concurrency", self.workflow["jobs"]["pin-bump"], "pin-bump must stay independent")
        publish = self.workflow["jobs"]["publish"]
        self.assertEqual(
            publish.get("concurrency"),
            {"group": "release-publish", "cancel-in-progress": False},
            "publish job must queue overlapping publications without cancelling any (FF-0002-4)",
        )
        self.assertEqual(publish_latest_flag_problems(publish), [])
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
        idx_prior_latest = find_index(
            lambda s: "check_release_tag.py" in s.get("run", "") and "--print-latest" in s.get("run", "")
        )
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

        for label, idx in (
            ("sha256sum", idx_sums),
            ("ff-0002-4-pre-publish-latest", idx_prior_latest),
            ("draft", idx_draft),
            ("upload", idx_upload),
            ("attest", idx_attest),
            ("publish", idx_publish),
        ):
            self.assertGreaterEqual(idx, 0, f"missing {label} step in publish job")

        self.assertLess(idx_sums, idx_prior_latest)
        self.assertLess(idx_prior_latest, idx_draft)
        self.assertLess(idx_draft, idx_upload)
        self.assertLess(idx_upload, idx_attest)
        self.assertLess(idx_attest, idx_publish)

        draft_step = steps[idx_draft]
        self.assertEqual(
            draft_step.get("env", {}).get("PLUGINS_SUMMARY"),
            "${{ needs.check-tag.outputs.plugins_summary }}",
        )
        self.assertIn("Compiled plugins:", draft_step["run"])
        self.assertIn("$PLUGINS_SUMMARY", draft_step["run"])

        attest_step = steps[idx_attest]
        attest_uses = str(attest_step.get("uses", ""))
        assert_verified_attest_v4_plus(self, attest_uses, WORKFLOW.read_text(encoding="utf-8"))
        attest_subjects = attest_step["with"]["subject-path"]
        for asset in (
            "bytemark-review-linux-x64",
            "bytemark-review-linux-arm64",
            "SHA256SUMS",
            "review.schema.json",
        ):
            self.assertIn(asset, attest_subjects)

        prior_step = steps[idx_prior_latest]
        prior_id = prior_step.get("id")
        self.assertTrue(prior_id, "pre-publish Latest step must define an id for step output wiring")
        prior_run = prior_step.get("run", "")
        self.assertEqual(prior_step.get("shell"), "bash")
        self.assertIn("gh api graphql --paginate", prior_run)
        self.assertIn("isLatest", prior_run)
        self.assertIn("isDraft", prior_run)
        self.assertIn("isPrerelease", prior_run)
        self.assertNotIn("gh release list --limit", prior_run)
        self.assertNotIn("| python3 harness/scripts/check_release_tag.py", prior_run)
        self.assertIn('"$PRE_RELEASES_JSON"', prior_run)
        self.assertIn('"$GITHUB_OUTPUT"', prior_run)

        latest_step = latest_check_step(self.workflow)
        self.assertEqual(publish["outputs"]["prior_latest"], f"${{{{ steps.{prior_id}.outputs.tag }}}}")
        latest_run = latest_step.get("run", "")
        self.assertEqual(latest_step.get("shell"), "bash")
        self.assertEqual(
            latest_step.get("env", {}).get("PRIOR_LATEST"),
            "${{ needs.publish.outputs.prior_latest }}",
        )
        self.assertIn("gh api graphql --paginate", latest_run)
        self.assertIn("isLatest", latest_run)
        self.assertIn("isDraft", latest_run)
        self.assertIn("isPrerelease", latest_run)
        self.assertNotIn("gh release list --limit", latest_run)
        self.assertNotIn("| python3 harness/scripts/check_release_tag.py", latest_run)
        self.assertIn('"$RELEASES_JSON"', latest_run)
        self.assertIn('--expected-latest "$PRIOR_LATEST"', latest_run)

    def test_missing_or_wrong_latest_flag_fails_publish_guard(self) -> None:
        publish = self.workflow["jobs"]["publish"]
        self.assertEqual(publish_latest_flag_problems(publish), [])
        for label, target_cmd, replacement in (
            ("create-missing-flag", "gh release create", ""),
            ("create-latest-true", "gh release create", "--latest=true"),
            ("create-latest-TRUE", "gh release create", "--latest=TRUE"),
            ("create-latest-1", "gh release create", "--latest=1"),
            ("create-latest-falsehood", "gh release create", "--latest=falsehood"),
            ("create-bare-latest", "gh release create", "--latest"),
            ("create-duplicate-override", "gh release create", "--latest=false --latest=true"),
            ("edit-missing-flag", "gh release edit", ""),
            ("edit-latest-true", "gh release edit", "--latest=true"),
            ("edit-latest-TRUE", "gh release edit", "--latest=TRUE"),
            ("edit-latest-1", "gh release edit", "--latest=1"),
            ("edit-latest-falsehood", "gh release edit", "--latest=falsehood"),
            ("edit-bare-latest", "gh release edit", "--latest"),
            ("edit-duplicate-override", "gh release edit", "--latest=false --latest=true"),
        ):
            with self.subTest(label=label):
                mutated = copy.deepcopy(publish)
                for step in mutated["steps"]:
                    if target_cmd in step.get("run", ""):
                        step["run"] = step["run"].replace("--latest=false", replacement)
                self.assertTrue(publish_latest_flag_problems(mutated), label)

    def test_attest_pin_guard_rejects_v3_and_unreviewed_shas(self) -> None:
        v3_sha = "daf44fb950173508f38bd2406030372c1d1162b1"
        zero_sha = "0" * 40
        for bad_uses, raw in (
            ("actions/attest@v3", "uses: actions/attest@v3"),
            (f"actions/attest@{v3_sha}", f"uses: actions/attest@{v3_sha} # v4"),
            (f"actions/attest@{zero_sha}", f"uses: actions/attest@{zero_sha} # v4"),
            (
                "actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6",
                "uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6 # v3",
            ),
        ):
            with self.subTest(bad_uses=bad_uses):
                with self.assertRaises(AssertionError):
                    assert_verified_attest_v4_plus(self, bad_uses, raw)

    def test_interrupted_graphql_pagination_fails_latest_step_and_parser(self) -> None:
        publish = self.workflow["jobs"]["publish"]
        prior_step = next(
            s for s in publish["steps"] if "check_release_tag.py" in s.get("run", "") and "--print-latest" in s.get("run", "")
        )
        latest_step = latest_check_step(self.workflow)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            write_exec(
                fake_bin / "gh",
                "#!/usr/bin/env bash\n"
                'printf \'{"data":{"repository":{"releases":{"nodes":[{"tagName":"harness-v0.1.0","isLatest":false}],"pageInfo":{"hasNextPage":true,"endCursor":"c1"}}}}}\\n\'\n'
                "exit 1\n",
            )
            github_output = tmp_path / "github-output.txt"
            env = {
                **os.environ,
                "PATH": f"{fake_bin}:{os.environ.get('PATH', '')}",
                "GITHUB_REPOSITORY": "Bytefloww1013/ByteMark",
                "GITHUB_OUTPUT": str(github_output),
                "RELEASE_TAG": "harness-v0.1.0",
                "PRIOR_LATEST": "v2.0.0",
                "RUNNER_TEMP": str(tmp_path),
            }
            for step_label, step in (("pre-publish", prior_step), ("post-publish", latest_step)):
                with self.subTest(step=step_label):
                    proc = subprocess.run(
                        ["bash", "-eo", "pipefail", "-c", step["run"]],
                        cwd=ROOT,
                        env=env,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertNotEqual(proc.returncode, 0, f"interrupted gh pagination must fail {step_label} step")

            # Even if the file is passed directly, hasNextPage=true on the final page must fail.
            truncated = tmp_path / "truncated.json"
            truncated.write_text(
                '{"data":{"repository":{"releases":{"nodes":[{"tagName":"harness-v0.1.0","isLatest":false}],"pageInfo":{"hasNextPage":true,"endCursor":"c1"}}}}}\n',
                encoding="utf-8",
            )
            for flag_args in (
                ["--print-latest", str(truncated)],
                ["--check-not-latest", str(truncated), "--tag", "harness-v0.1.0"],
            ):
                check = subprocess.run(
                    [sys.executable, str(ROOT / "harness/scripts/check_release_tag.py"), *flag_args],
                    cwd=ROOT,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(check.returncode, 2, check.stdout + check.stderr)
                self.assertIn("hasNextPage=true", check.stderr)

    def test_pre_and_post_publish_latest_steps_wire_expected_latest(self) -> None:
        publish = self.workflow["jobs"]["publish"]
        prior_step = next(
            s for s in publish["steps"] if "check_release_tag.py" in s.get("run", "") and "--print-latest" in s.get("run", "")
        )
        latest_step = latest_check_step(self.workflow)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            write_exec(
                fake_bin / "gh",
                '#!/usr/bin/env bash\nprintf \'%s\\n\' "$STUB_GH_JSON"\n',
            )
            github_output = tmp_path / "github-output.txt"
            base_env = {
                **os.environ,
                "PATH": f"{fake_bin}:{os.environ.get('PATH', '')}",
                "GITHUB_REPOSITORY": "Bytefloww1013/ByteMark",
                "GITHUB_OUTPUT": str(github_output),
                "RELEASE_TAG": "harness-v0.1.0",
                "RUNNER_TEMP": str(tmp_path),
            }
            pre_json = (
                '{"data":{"repository":{"releases":{"nodes":['
                '{"tagName":"v2.0.0","isLatest":true,"isDraft":false,"isPrerelease":false}'
                '],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}'
            )
            pre_proc = subprocess.run(
                ["bash", "-eo", "pipefail", "-c", prior_step["run"]],
                cwd=ROOT,
                env={**base_env, "STUB_GH_JSON": pre_json},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(pre_proc.returncode, 0, pre_proc.stdout + pre_proc.stderr)
            self.assertEqual(github_output.read_text(encoding="utf-8").strip(), "tag=v2.0.0")

            post_ok_json = (
                '{"data":{"repository":{"releases":{"nodes":['
                '{"tagName":"v2.0.0","isLatest":true,"isDraft":false,"isPrerelease":false},'
                '{"tagName":"harness-v0.1.0","isLatest":false,"isDraft":false,"isPrerelease":false}'
                '],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}'
            )
            post_ok = subprocess.run(
                ["bash", "-eo", "pipefail", "-c", latest_step["run"]],
                cwd=ROOT,
                env={**base_env, "PRIOR_LATEST": "v2.0.0", "STUB_GH_JSON": post_ok_json},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(post_ok.returncode, 0, post_ok.stdout + post_ok.stderr)

            post_drifted_json = (
                '{"data":{"repository":{"releases":{"nodes":['
                '{"tagName":"v2.0.0","isLatest":false,"isDraft":false,"isPrerelease":false},'
                '{"tagName":"v2.0.1","isLatest":true,"isDraft":false,"isPrerelease":false},'
                '{"tagName":"harness-v0.1.0","isLatest":false,"isDraft":false,"isPrerelease":false}'
                '],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}'
            )
            post_drifted = subprocess.run(
                ["bash", "-eo", "pipefail", "-c", latest_step["run"]],
                cwd=ROOT,
                env={**base_env, "PRIOR_LATEST": "v2.0.0", "STUB_GH_JSON": post_drifted_json},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(post_drifted.returncode, 1, post_drifted.stdout + post_drifted.stderr)
            self.assertIn("expected Latest release 'v2.0.0'", post_drifted.stderr)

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
        self.assertIn("## Compiled Plugins", runs)
        self.assertIn("$PLUGINS_SUMMARY", runs)
        self.assertIn("Follow the harness change: patch for fixes only, minor for features, and major for a breaking change.", runs)
        self.assertNotIn("While `opencode` is the default", runs)


X64_SHA = "1" * 64
ARM64_SHA = "2" * 64
PIN_BRANCH = "chore/bump-harness-pin-9.9.9"

# Stands in for GitHub: releases and pull requests live as JSON files in $GH_STATE, and `--jq` runs the real jq.
FAKE_GH = f"""#!{sys.executable}
import json, os, pathlib, subprocess, sys

state = pathlib.Path(os.environ["GH_STATE"])
args = sys.argv[1:]


def opt(name):
    return args[args.index(name) + 1]


def load(name):
    return json.loads((state / name).read_text())


def save(name, value):
    (state / name).write_text(json.dumps(value))


def show(value):
    raise SystemExit(subprocess.run(["jq", "-r", opt("--jq")], input=json.dumps(value), text=True).returncode)


def fail_once(name):
    marker = state / name
    if marker.exists():
        marker.unlink()
        raise SystemExit("simulated failure: " + name)


if args[:2] == ["release", "download"]:
    target = pathlib.Path(opt("--dir"))
    target.mkdir(parents=True, exist_ok=True)
    (target / opt("--pattern")).write_text((state / opt("--pattern")).read_text())
elif args[0] == "api":
    show(load("releases.json"))
elif args[:2] == ["release", "view"]:
    found = [r for r in load("releases.json") if r["tag_name"] == args[2]]
    if not found:
        raise SystemExit("release not found")
    release = dict(
        isDraft=found[0]["draft"],
        isPrerelease=found[0].get("prerelease", False),
        assets=[dict(name=name) for name in found[0].get("assets", [])],
        body=found[0].get("body", ""),
    )
    if "--jq" in args:
        show(release)
    print(json.dumps(release))
elif args[:2] == ["release", "edit"]:
    fail_once("fail-edit-before-publish")
    releases = load("releases.json")
    releases[0]["draft"] = False
    save("releases.json", releases)
    fail_once("fail-edit-after-publish")
elif args[:2] == ["pr", "list"]:
    show([p for p in load("prs.json") if p["head"] == opt("--head") and p["base"] == opt("--base")])
elif args[:2] == ["pr", "create"]:
    fail_once("fail-pr-create")
    prs = load("prs.json")
    pr = dict(url="https://example.test/pull/" + str(len(prs) + 1), head=opt("--head"), base=opt("--base"))
    save("prs.json", prs + [dict(pr, isCrossRepository=False, body=pathlib.Path(opt("--body-file")).read_text())])
else:
    raise SystemExit("unexpected gh call: " + repr(args))
"""


def evaluate(expression: str, context: dict) -> object:
    """Evaluate the small part of GitHub's expression syntax that this workflow uses."""

    def lookup(match: re.Match) -> str:
        if match[0].startswith("'"):
            return match[0]
        value: object = context
        for key in match[0].split("."):
            value = value.get(key, "") if isinstance(value, dict) else ""
        return repr(value)

    source = expression.strip().removeprefix("${{").removesuffix("}}")
    source = source.replace("cancelled()", "False").replace("&&", " and ").replace("||", " or ")
    source = re.sub(r"!(?!=)", " not ", source)
    source = re.sub(r"'[^']*'|[a-z][\w-]*(?:\.[\w-]+)+", lookup, source)
    return eval(source.strip(), {"__builtins__": {}})


def render(value: object, context: dict) -> str:
    return re.sub(r"\$\{\{.*?\}\}", lambda m: str(evaluate(m[0], context)), str(value))


@unittest.skipIf(yaml is None, "PyYAML is not installed")
class HarnessReleaseRecoveryTests(unittest.TestCase):
    """Run the workflow's own shell steps against a local bare `origin` and a fake `gh` (#275)."""

    def setUp(self) -> None:
        self.jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.state = self.tmp / "gh-state"
        self.state.mkdir()
        write_exec(self.tmp / "bin" / "gh", FAKE_GH)
        self.save("prs.json", [])
        (self.state / "SHA256SUMS").write_text(
            f"{X64_SHA}  bytemark-review-linux-x64\n{ARM64_SHA}  bytemark-review-linux-arm64\n", encoding="utf-8"
        )
        self.env = {
            **os.environ,
            "PATH": f"{self.tmp / 'bin'}:{os.environ.get('PATH', '')}",
            "GH_STATE": str(self.state),
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_SYSTEM": os.devnull,
            **{f"GIT_{role}_{key}": value for role in ("AUTHOR", "COMMITTER") for key, value in
               (("NAME", "test"), ("EMAIL", "test@example.test"))},
            "GITHUB_REPOSITORY": "Bytefloww1013/ByteMark",
            "RELEASE_TAG": "harness-v9.9.9",
            "RELEASE_VERSION": "9.9.9",
            "PLUGINS_MODE": "default",
            "PLUGINS_SUMMARY": "all",
            "EXCLUDED_PLUGINS": "none",
        }

        self.origin = self.tmp / "origin.git"
        self.git(self.tmp, "init", "-q", "--bare", "-b", "main", str(self.origin))
        self.dev = self.tmp / "dev"
        self.git(self.tmp, "clone", "-q", str(self.origin), str(self.dev))
        self.git(self.dev, "checkout", "-q", "-B", "main")
        for name in ("bytemark/harness-pin.json", "harness/scripts/update_harness_pin.py"):
            (self.dev / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / name, self.dev / name)
        for name in ("harness/scripts", "harness/Cargo.toml", "harness/crates/bytemark-review/Cargo.toml"):
            source, target = ROOT / name, self.dev / name
            target.parent.mkdir(parents=True, exist_ok=True)
            if source.is_dir():
                shutil.copytree(source, target, dirs_exist_ok=True, ignore=shutil.ignore_patterns("__pycache__"))
            else:
                shutil.copy(source, target)
        self.push("main")

    def git(self, cwd: Path, *args: str) -> str:
        return subprocess.run(
            ["git", *args], cwd=cwd, env=self.env, capture_output=True, text=True, check=True
        ).stdout.strip()

    def save(self, name: str, value: object) -> None:
        (self.state / name).write_text(json.dumps(value), encoding="utf-8")

    def push(self, branch: str) -> None:
        self.git(self.dev, "add", "-A")
        self.git(self.dev, "commit", "-q", "-m", "change")
        self.git(self.dev, "push", "-q", "origin", f"HEAD:refs/heads/{branch}")

    def prs(self) -> list[dict]:
        return json.loads((self.state / "prs.json").read_text(encoding="utf-8"))

    def branch_head(self) -> str:
        return self.git(self.origin, "for-each-ref", "--format=%(objectname)", f"refs/heads/{PIN_BRANCH}")

    def run_steps(self, steps: list[dict], cwd: Path) -> subprocess.CompletedProcess:
        runner_temp = Path(tempfile.mkdtemp(dir=self.tmp))
        for step in steps:
            proc = subprocess.run(
                ["bash", "-e", "-c", step["run"]],
                cwd=cwd,
                env={**self.env, "RUNNER_TEMP": str(runner_temp)},
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode:
                break
        return proc

    def pin_bump(self) -> subprocess.CompletedProcess:
        """Run the pin-bump job's shell steps in a fresh checkout of main, as each attempt does."""
        steps = self.jobs["pin-bump"]["steps"]
        checkout = next(s for s in steps if str(s.get("uses", "")).startswith("actions/checkout@"))["with"]
        depth = checkout.get("fetch-depth", 1)
        work = Path(tempfile.mkdtemp(dir=self.tmp))
        clone_args = ["--depth", str(depth)] if depth else []
        self.git(self.tmp, "clone", "-q", *clone_args, "-b", checkout["ref"], self.origin.as_uri(), str(work))
        normal_mode = {"inputs": {"pin_bump_only": False}}
        return self.run_steps([s for s in steps if "run" in s and evaluate(s.get("if", "True"), normal_mode)], work)

    def jobs_that_run(self, pin_bump_only: bool, failed: str = "") -> set[str]:
        """Apply GitHub's `needs` and `if` rules, with every job but `failed` succeeding."""
        results: dict[str, dict] = {}
        for name, job in self.jobs.items():
            needs = [job["needs"]] if isinstance(job.get("needs"), str) else job.get("needs", [])
            condition = str(job.get("if", "True"))
            runs = bool(evaluate(condition, {"inputs": {"pin_bump_only": pin_bump_only}, "needs": results}))
            if "cancelled()" not in condition:
                runs = runs and all(results[need]["result"] == "success" for need in needs)
            results[name] = {"result": ("failure" if name == failed else "success") if runs else "skipped"}
        return {name for name, state in results.items() if state["result"] != "skipped"}

    def run_job(self, name: str, context: dict) -> tuple[subprocess.CompletedProcess, dict]:
        """Run a job's shell steps in a full clone of main, with each step's own `if`, env and outputs."""
        work = Path(tempfile.mkdtemp(dir=self.tmp))
        self.git(self.tmp, "clone", "-q", self.origin.as_uri(), str(work))
        runner_temp = Path(tempfile.mkdtemp(dir=self.tmp))
        context = {**context, "steps": {}}
        base_env = {k: v for k, v in self.env.items() if not k.startswith(("RELEASE_", "PLUGINS_", "EXCLUDED_"))}
        for index, step in enumerate(self.jobs[name]["steps"]):
            if "run" not in step or not evaluate(step.get("if", "True"), context):
                continue
            output = runner_temp / f"output-{index}"
            output.touch()
            step_env = {key: render(value, context) for key, value in step.get("env", {}).items()}
            proc = subprocess.run(
                ["bash", "-e", "-c", step["run"]],
                cwd=work,
                env={**base_env, **step_env, "RUNNER_TEMP": str(runner_temp), "GITHUB_OUTPUT": str(output)},
                capture_output=True,
                text=True,
                check=False,
            )
            lines = output.read_text(encoding="utf-8").splitlines()
            context["steps"][step.get("id", str(index))] = {"outputs": dict(line.split("=", 1) for line in lines)}
            if proc.returncode:
                return proc, {}
        return proc, {key: render(value, context) for key, value in self.jobs[name].get("outputs", {}).items()}

    def dispatch_pin_bump_only(self) -> subprocess.CompletedProcess:
        inputs = {"tag": "harness-v9.9.9", "plugins": "default", "pin_bump_only": True}
        proc, outputs = self.run_job("check-tag", {"inputs": inputs})
        if proc.returncode:
            return proc
        return self.run_job("pin-bump", {"inputs": inputs, "needs": {"check-tag": {"outputs": outputs}}})[0]

    def add_release(self, **changes: object) -> None:
        self.git(self.dev, "tag", "-f", "harness-v9.9.9")
        self.git(self.dev, "push", "-q", "-f", "origin", "refs/tags/harness-v9.9.9")
        release = {
            "tag_name": "harness-v9.9.9",
            "draft": False,
            "prerelease": False,
            "assets": ["SHA256SUMS"],
            "body": "ByteMark review harness release. Compiled plugins: `custom (read, jq; excluded: grep)`.",
        }
        self.save("releases.json", [{**release, **changes}])

    def assert_ok(self, proc: subprocess.CompletedProcess) -> None:
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    def test_pin_bump_opens_pull_request_with_release_digests(self) -> None:
        self.assert_ok(self.pin_bump())
        pin = json.loads(self.git(self.origin, "show", f"{PIN_BRANCH}:bytemark/harness-pin.json"))
        self.assertEqual(pin["tag"], "harness-v9.9.9")
        self.assertEqual(pin["targets"]["linux-x64"]["sha256"], X64_SHA)
        self.assertEqual(pin["targets"]["linux-arm64"]["sha256"], ARM64_SHA)
        (pr,) = self.prs()
        self.assertEqual((pr["head"], pr["base"]), (PIN_BRANCH, "main"))
        self.assertIn(X64_SHA, pr["body"])

    def test_pin_bump_rerun_after_push_opens_the_pull_request(self) -> None:
        (self.state / "fail-pr-create").touch()
        self.assertNotEqual(self.pin_bump().returncode, 0)
        pushed = self.branch_head()
        self.assertTrue(pushed)
        self.assertEqual(self.prs(), [])

        # main can move between the two attempts.
        (self.dev / "other.txt").write_text("other\n", encoding="utf-8")
        self.push("main")
        self.assert_ok(self.pin_bump())
        self.assertEqual(len(self.prs()), 1)
        self.assertEqual(self.branch_head(), pushed)

    def test_pin_bump_rerun_reuses_the_open_pull_request(self) -> None:
        self.assert_ok(self.pin_bump())
        proc = self.pin_bump()
        self.assert_ok(proc)
        self.assertEqual(len(self.prs()), 1)
        self.assertIn(self.prs()[0]["url"], proc.stdout)

    def test_pin_bump_does_not_reuse_a_fork_pull_request(self) -> None:
        self.save(
            "prs.json",
            [{"url": "https://example.test/pull/1", "head": PIN_BRANCH, "base": "main", "isCrossRepository": True}],
        )
        (self.state / "fail-pr-create").touch()
        self.assertNotEqual(self.pin_bump().returncode, 0)
        self.assert_ok(self.pin_bump())
        self.assertEqual([pr["isCrossRepository"] for pr in self.prs()], [True, False])

    def test_pin_bump_stops_when_the_branch_content_differs(self) -> None:
        def other_digest() -> None:
            pin_file = self.dev / "bytemark/harness-pin.json"
            pin_file.write_text(pin_file.read_text(encoding="utf-8").replace(X64_SHA, "3" * 64), encoding="utf-8")

        def extra_file() -> None:
            (self.dev / "extra.txt").write_text("extra\n", encoding="utf-8")

        self.assert_ok(self.pin_bump())
        original = self.branch_head()
        for change in (other_digest, extra_file):
            with self.subTest(change=change.__name__):
                self.git(self.dev, "fetch", "-q", "origin")
                self.git(self.dev, "checkout", "-q", "--detach", original)
                change()
                self.git(self.dev, "add", "-A")
                self.git(self.dev, "commit", "-q", "-m", "change")
                self.git(self.dev, "push", "-q", "-f", "origin", f"HEAD:refs/heads/{PIN_BRANCH}")
                changed = self.branch_head()
                self.save("prs.json", [])
                proc = self.pin_bump()
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn(PIN_BRANCH, proc.stdout)
                self.assertEqual(self.prs(), [])
                self.assertEqual(self.branch_head(), changed)

    def test_pin_bump_rerun_after_merge_succeeds_without_a_pull_request(self) -> None:
        self.assert_ok(self.pin_bump())
        self.git(self.origin, "update-ref", "refs/heads/main", self.branch_head())
        self.save("prs.json", [])
        self.assert_ok(self.pin_bump())
        self.assertEqual(self.prs(), [])

    def test_leftover_draft_stops_publish_with_its_url(self) -> None:
        steps = self.jobs["publish"]["steps"]
        create = next(i for i, s in enumerate(steps) if "gh release create" in s.get("run", ""))
        check = steps[create - 1]
        url = "https://example.test/releases/tag/untagged-1"
        other = {"tag_name": "harness-v9.9.8", "draft": True, "html_url": "https://example.test/other"}
        self.save("releases.json", [other, {"tag_name": "harness-v9.9.9", "draft": True, "html_url": url}])
        proc = self.run_steps([check], ROOT)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn(url, proc.stdout)
        self.assertNotIn(other["html_url"], proc.stdout)

        self.save("releases.json", [other])
        self.assert_ok(self.run_steps([check], ROOT))

    def test_jobs_that_run_in_each_mode(self) -> None:
        every_job = {"check-tag", "build", "publish", "verify-latest", "pin-bump"}
        for pin_bump_only, failed, expected in (
            (False, "", every_job),
            (False, "verify-latest", every_job),
            (False, "publish", {"check-tag", "build", "publish"}),
            (False, "build", {"check-tag", "build"}),
            (False, "check-tag", {"check-tag"}),
            (True, "", {"check-tag", "pin-bump"}),
            (True, "check-tag", {"check-tag"}),
        ):
            with self.subTest(pin_bump_only=pin_bump_only, failed=failed):
                self.assertEqual(self.jobs_that_run(pin_bump_only, failed), expected)

    def test_pin_bump_only_opens_pull_request_for_a_published_release(self) -> None:
        self.add_release()
        self.assert_ok(self.dispatch_pin_bump_only())
        pin = json.loads(self.git(self.origin, "show", f"{PIN_BRANCH}:bytemark/harness-pin.json"))
        self.assertEqual((pin["tag"], pin["targets"]["linux-x64"]["sha256"]), ("harness-v9.9.9", X64_SHA))
        (pr,) = self.prs()
        self.assertIn("- Plugins: `custom (read, jq; excluded: grep)`", pr["body"])
        self.assertNotIn("- Mode:", pr["body"])
        self.assertNotIn("- Excluded:", pr["body"])

    def test_pin_bump_only_leaves_out_plugins_that_the_release_does_not_record(self) -> None:
        self.add_release(body="Edited notes.")
        self.assert_ok(self.dispatch_pin_bump_only())
        (pr,) = self.prs()
        self.assertNotIn("Plugins", pr["body"])
        self.assertIn(X64_SHA, pr["body"])

    def test_pin_bump_only_stops_without_a_usable_release(self) -> None:
        for label, changes, message in (
            ("draft", {"draft": True}, "is a draft"),
            ("prerelease", {"prerelease": True}, "is a prerelease"),
            ("missing asset", {"assets": ["review.schema.json"]}, "has no SHA256SUMS asset"),
            ("missing release", {"tag_name": "harness-v9.9.8"}, "Could not read a published release"),
        ):
            with self.subTest(label=label):
                self.add_release(**changes)
                proc = self.dispatch_pin_bump_only()
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn(message, proc.stdout)
                self.assertEqual((self.branch_head(), self.prs()), ("", []))

    def test_pin_bump_only_stops_when_the_tag_does_not_exist(self) -> None:
        self.save("releases.json", [])
        proc = self.dispatch_pin_bump_only()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("harness-v9.9.9 does not exist", proc.stdout)

    def test_pin_bump_does_not_downgrade_the_pin(self) -> None:
        self.add_release()
        pin_file = self.dev / "bytemark/harness-pin.json"
        pin = json.loads(pin_file.read_text(encoding="utf-8"))
        # 9.9.10 is newer than 9.9.9 but sorts before it as text.
        pin_file.write_text(json.dumps({**pin, "version": "9.9.10", "tag": "harness-v9.9.10"}), encoding="utf-8")
        self.push("main")
        for mode, run in (("normal", self.pin_bump), ("pin_bump_only", self.dispatch_pin_bump_only)):
            with self.subTest(mode=mode):
                proc = run()
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("main already pins harness 9.9.10", proc.stdout)
                self.assertEqual((self.branch_head(), self.prs()), ("", []))

    def test_normal_mode_still_refuses_an_existing_tag(self) -> None:
        cargo = (ROOT / "harness/Cargo.toml").read_text(encoding="utf-8")
        version = re.search(r'^version = "([^"]+)"', cargo, re.M)[1]
        inputs = {"tag": f"harness-v{version}", "plugins": "default", "pin_bump_only": False}
        proc, outputs = self.run_job("check-tag", {"inputs": inputs})
        self.assert_ok(proc)
        self.assertEqual((outputs["version"], outputs["plugins_mode"]), (version, "default"))

        self.git(self.dev, "push", "-q", "origin", f"HEAD:refs/tags/harness-v{version}")
        proc, _ = self.run_job("check-tag", {"inputs": inputs})
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("already exists", proc.stdout)

    def test_publish_step_trusts_the_release_state_over_a_failed_request(self) -> None:
        step = next(s for s in self.jobs["publish"]["steps"] if "gh release edit" in s.get("run", ""))
        for marker, published in (("fail-edit-after-publish", True), ("fail-edit-before-publish", False)):
            with self.subTest(marker=marker):
                self.save("releases.json", [{"tag_name": "harness-v9.9.9", "draft": True}])
                (self.state / marker).touch()
                self.assertEqual(self.run_steps([step], ROOT).returncode == 0, published)



if __name__ == "__main__":
    unittest.main()
