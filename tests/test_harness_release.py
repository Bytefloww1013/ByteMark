"""Structural tests for `.github/workflows/harness-release.yml`."""

from __future__ import annotations

import copy
import os
import re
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

    def test_job_dependency_order(self) -> None:
        jobs = self.workflow["jobs"]
        self.assertEqual(list(jobs.keys()), ["check-tag", "build", "publish", "pin-bump"])
        self.assertNotIn("needs", jobs["check-tag"])
        self.assertEqual(jobs["build"]["needs"], "check-tag")
        self.assertEqual(jobs["publish"]["needs"], ["check-tag", "build"])
        self.assertEqual(jobs["pin-bump"]["needs"], ["check-tag", "publish"])

    def test_jobs_set_timeout_limits(self) -> None:
        expected = {"check-tag": 15, "build": 30, "publish": 30, "pin-bump": 30}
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

    def test_publish_step_order_draft_upload_attest_publish_and_latest_check(self) -> None:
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
        idx_latest = find_index(
            lambda s: "check_release_tag.py" in s.get("run", "") and "--check-not-latest" in s.get("run", "")
        )

        for label, idx in (
            ("sha256sum", idx_sums),
            ("ff-0002-4-pre-publish-latest", idx_prior_latest),
            ("draft", idx_draft),
            ("upload", idx_upload),
            ("attest", idx_attest),
            ("publish", idx_publish),
            ("ff-0002-4", idx_latest),
        ):
            self.assertGreaterEqual(idx, 0, f"missing {label} step in publish job")

        self.assertLess(idx_sums, idx_prior_latest)
        self.assertLess(idx_prior_latest, idx_draft)
        self.assertLess(idx_draft, idx_upload)
        self.assertLess(idx_upload, idx_attest)
        self.assertLess(idx_attest, idx_publish)
        self.assertLess(idx_publish, idx_latest)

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

        latest_step = steps[idx_latest]
        latest_run = latest_step.get("run", "")
        self.assertEqual(latest_step.get("shell"), "bash")
        self.assertEqual(
            latest_step.get("env", {}).get("PRIOR_LATEST"),
            f"${{{{ steps.{prior_id}.outputs.tag }}}}",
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
        latest_step = next(
            s for s in publish["steps"] if "check_release_tag.py" in s.get("run", "") and "--check-not-latest" in s.get("run", "")
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            stub_gh = fake_bin / "gh"
            stub_gh.write_text(
                "#!/usr/bin/env bash\n"
                'printf \'{"data":{"repository":{"releases":{"nodes":[{"tagName":"harness-v0.1.0","isLatest":false}],"pageInfo":{"hasNextPage":true,"endCursor":"c1"}}}}}\\n\'\n'
                "exit 1\n",
                encoding="utf-8",
            )
            stub_gh.chmod(0o755)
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
        latest_step = next(
            s for s in publish["steps"] if "check_release_tag.py" in s.get("run", "") and "--check-not-latest" in s.get("run", "")
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            stub_gh = fake_bin / "gh"
            stub_gh.write_text(
                '#!/usr/bin/env bash\nprintf \'%s\\n\' "$STUB_GH_JSON"\n',
                encoding="utf-8",
            )
            stub_gh.chmod(0o755)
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
        self.assertIn("While `opencode` is the default, this pin bump ships as a patch Action release", runs)


if __name__ == "__main__":
    unittest.main()
