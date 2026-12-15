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
            "v2.0",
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
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "Cargo.toml"
            fixture.write_text('[workspace.package]\nversion = "0.1.0"\n', encoding="utf-8")
            ok = run_cli("--mode", "harness", "--tag", "harness-v0.1.0", "--cargo-toml", str(fixture))
            self.assertEqual(ok.returncode, 0, ok.stderr)

            bad = run_cli("--mode", "harness", "--tag", "harness-v0.2.0", "--cargo-toml", str(fixture))
            self.assertEqual(bad.returncode, 1, bad.stdout + bad.stderr)
            self.assertIn("workspace version", bad.stderr)

            fixture.write_text('[workspace.package]\nversion = "0.1.1"\n', encoding="utf-8")
            ok_next = run_cli("--mode", "harness", "--tag", "harness-v0.1.1", "--cargo-toml", str(fixture))
            self.assertEqual(ok_next.returncode, 0, ok_next.stderr)

            bad_old = run_cli("--mode", "harness", "--tag", "harness-v0.1.0", "--cargo-toml", str(fixture))
            self.assertEqual(bad_old.returncode, 1, bad_old.stdout + bad_old.stderr)

    def test_real_workspace_cargo_toml_parses_and_checks_dynamically(self) -> None:
        cargo_toml = ROOT / "harness" / "Cargo.toml"
        text = cargo_toml.read_text(encoding="utf-8")
        self.assertIn("[workspace.package]", text)
        import importlib.util

        spec = importlib.util.spec_from_file_location("check_release_tag", SCRIPT)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        actual_version = mod.read_workspace_version(cargo_toml)
        ok = run_cli("--mode", "harness", "--tag", f"harness-v{actual_version}", "--cargo-toml", str(cargo_toml))
        self.assertEqual(ok.returncode, 0, ok.stderr)

        bad = run_cli("--mode", "harness", "--tag", "harness-v999.0.0", "--cargo-toml", str(cargo_toml))
        self.assertEqual(bad.returncode, 1, bad.stdout + bad.stderr)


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
            "v2.0",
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
        proc = run_cli(
            "--mode",
            "all-tags",
            stdin_text="v2.0.0\nv2.0\nharness-v1\nbytemark-review-v0.1.0\nrelease-1\n",
        )
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("'v2.0'", proc.stderr)
        self.assertIn("'harness-v1'", proc.stderr)
        self.assertIn("'bytemark-review-v0.1.0'", proc.stderr)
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

    def test_shallow_clone_fetches_older_tags_with_explicit_tags_fetch(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            origin = tmp_path / "origin"
            shallow = tmp_path / "shallow"
            origin.mkdir()
            shallow.mkdir()
            git_env = {
                "GIT_AUTHOR_NAME": "Test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "Test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }
            subprocess.run(["git", "init", "-q", "-b", "main"], cwd=origin, check=True)
            (origin / "a.txt").write_text("1\n", encoding="utf-8")
            subprocess.run(["git", "add", "a.txt"], cwd=origin, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "first"], cwd=origin, env=git_env, check=True)
            subprocess.run(["git", "tag", "bad-older-tag"], cwd=origin, check=True)
            (origin / "b.txt").write_text("2\n", encoding="utf-8")
            subprocess.run(["git", "add", "b.txt"], cwd=origin, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "second"], cwd=origin, env=git_env, check=True)

            head_sha = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=origin, capture_output=True, text=True, check=True
            ).stdout.strip()
            subprocess.run(["git", "init", "-q"], cwd=shallow, check=True)
            subprocess.run(["git", "remote", "add", "origin", str(origin)], cwd=shallow, check=True)
            subprocess.run(
                ["git", "fetch", "-q", "--depth=1", "origin", f"+{head_sha}:refs/remotes/origin/main"],
                cwd=shallow,
                check=True,
            )
            before = subprocess.run(
                ["git", "tag", "--list"], cwd=shallow, capture_output=True, text=True, check=True
            ).stdout
            self.assertEqual(before.strip(), "")

            subprocess.run(
                ["git", "fetch", "-q", "--no-recurse-submodules", "--tags", "origin"],
                cwd=shallow,
                check=True,
            )
            after = subprocess.run(
                ["git", "tag", "--list"], cwd=shallow, capture_output=True, text=True, check=True
            ).stdout
            self.assertIn("bad-older-tag", after)
            proc = run_cli("--mode", "all-tags", stdin_text=after)
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("bad-older-tag", proc.stderr)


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

    def test_paginated_graphql_stream_passes_when_no_harness_is_latest(self) -> None:
        page1 = json.dumps(
            {
                "data": {
                    "repository": {
                        "releases": {
                            "nodes": [{"tagName": "v2.0.0", "isLatest": True}],
                            "pageInfo": {"hasNextPage": True, "endCursor": "c1"},
                        }
                    }
                }
            }
        )
        page2 = json.dumps(
            {
                "data": {
                    "repository": {
                        "releases": {
                            "nodes": [{"tagName": "harness-v0.1.0", "isLatest": False}],
                            "pageInfo": {"hasNextPage": False, "endCursor": None},
                        }
                    }
                }
            }
        )
        proc = run_cli("--check-not-latest", "-", "--tag", "harness-v0.1.0", stdin_text=page1 + "\n" + page2)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("FF-0002-4 pass", proc.stdout)

    def test_paginated_graphql_stream_fails_when_harness_on_later_page_is_latest(self) -> None:
        page1 = json.dumps(
            {
                "data": {
                    "repository": {
                        "releases": {
                            "nodes": [{"tagName": "v2.0.0", "isLatest": False}],
                            "pageInfo": {"hasNextPage": True, "endCursor": "c1"},
                        }
                    }
                }
            }
        )
        page2 = json.dumps(
            {
                "data": {
                    "repository": {
                        "releases": {
                            "nodes": [
                                {"tagName": "harness-v0.1.0", "isLatest": False},
                                {"tagName": "harness-v0.0.9", "isLatest": True},
                            ],
                            "pageInfo": {"hasNextPage": False, "endCursor": None},
                        }
                    }
                }
            }
        )
        proc = run_cli("--check-not-latest", "-", "--tag", "harness-v0.1.0", stdin_text=page1 + page2)
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("harness-v0.0.9", proc.stderr)

    def test_paginated_graphql_errors_return_exit_2(self) -> None:
        payload = json.dumps({"errors": [{"message": "API rate limit exceeded"}]})
        proc = run_cli("--check-not-latest", "-", "--tag", "harness-v0.1.0", stdin_text=payload)
        self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)

    def test_latest_rejects_draft_prerelease_and_non_semver_action_tags(self) -> None:
        cases = (
            (
                "draft",
                [
                    {"tagName": "v2.1.0", "isLatest": True, "isDraft": True, "isPrerelease": False},
                    {"tagName": "harness-v0.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
                ],
                "isDraft=true",
            ),
            (
                "prerelease",
                [
                    {"tagName": "v2.1.0", "isLatest": True, "isDraft": False, "isPrerelease": True},
                    {"tagName": "harness-v0.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
                ],
                "isPrerelease=true",
            ),
            (
                "moving-major-as-latest",
                [
                    {"tagName": "v2", "isLatest": True, "isDraft": False, "isPrerelease": False},
                    {"tagName": "harness-v0.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
                ],
                "does not match stable Action tag shape",
            ),
            (
                "two-part-as-latest",
                [
                    {"tagName": "v2.0", "isLatest": True, "isDraft": False, "isPrerelease": False},
                    {"tagName": "harness-v0.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
                ],
                "does not match stable Action tag shape",
            ),
        )
        for label, releases, expected_err in cases:
            with self.subTest(label=label):
                proc = run_cli(
                    "--check-not-latest",
                    "-",
                    "--tag",
                    "harness-v0.1.0",
                    stdin_text=json.dumps(releases),
                )
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertIn(expected_err, proc.stderr)

    def test_expected_latest_rejects_stale_action_tag_and_accepts_new_stable_tag(self) -> None:
        stale_payload = json.dumps(
            [
                {"tagName": "v2.1.0", "isLatest": True, "isDraft": False, "isPrerelease": False},
                {"tagName": "v2.1.1", "isLatest": False, "isDraft": False, "isPrerelease": False},
            ]
        )
        bad = run_cli("--check-not-latest", "-", "--expected-latest", "v2.1.1", stdin_text=stale_payload)
        self.assertEqual(bad.returncode, 1, bad.stdout + bad.stderr)
        self.assertIn("expected Latest release 'v2.1.1'", bad.stderr)

        good_payload = json.dumps(
            [
                {"tagName": "v2.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
                {"tagName": "v2.1.1", "isLatest": True, "isDraft": False, "isPrerelease": False},
                {"tagName": "harness-v0.1.1", "isLatest": False, "isDraft": False, "isPrerelease": False},
            ]
        )
        ok = run_cli(
            "--check-not-latest",
            "-",
            "--tag",
            "harness-v0.1.1",
            "--expected-latest",
            "v2.1.1",
            stdin_text=good_payload,
        )
        self.assertEqual(ok.returncode, 0, ok.stderr)

    def test_non_boolean_draft_or_prerelease_returns_exit_2(self) -> None:
        for bad_entry in (
            {"tagName": "v2.1.0", "isLatest": True, "isDraft": "false"},
            {"tagName": "v2.1.0", "isLatest": True, "isPrerelease": 0},
            {"tagName": "v2.1.0", "isLatest": True, "isDraft": None},
            {"tagName": "v2.1.0", "isLatest": True, "isPrerelease": None},
        ):
            with self.subTest(bad_entry=bad_entry):
                proc = run_cli("--check-not-latest", "-", stdin_text=json.dumps([bad_entry]))
                self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
                proc_print = run_cli("--print-latest", "-", stdin_text=json.dumps([bad_entry]))
                self.assertEqual(proc_print.returncode, 2, proc_print.stdout + proc_print.stderr)

    def test_duplicate_latest_fails_even_without_expected_latest(self) -> None:
        payload = json.dumps(
            [
                {"tagName": "v2.0.0", "isLatest": True, "isDraft": False, "isPrerelease": False},
                {"tagName": "v2.1.0", "isLatest": True, "isDraft": False, "isPrerelease": False},
                {"tagName": "harness-v0.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
            ]
        )
        proc = run_cli("--check-not-latest", "-", "--tag", "harness-v0.1.0", stdin_text=payload)
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("multiple releases have isLatest=true", proc.stderr)

    def test_print_latest_happy_path_array_and_paginated_graphql(self) -> None:
        array_payload = json.dumps(
            [
                {"tagName": "v2.0.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
                {"tagName": "v2.1.0", "isLatest": True, "isDraft": False, "isPrerelease": False},
                {"tagName": "harness-v0.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
            ]
        )
        proc = run_cli("--print-latest", "-", stdin_text=array_payload)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout.strip(), "v2.1.0")

        page1 = json.dumps(
            {
                "data": {
                    "repository": {
                        "releases": {
                            "nodes": [
                                {"tagName": "harness-v0.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False}
                            ],
                            "pageInfo": {"hasNextPage": True, "endCursor": "c1"},
                        }
                    }
                }
            }
        )
        page2 = json.dumps(
            {
                "data": {
                    "repository": {
                        "releases": {
                            "nodes": [
                                {"tagName": "v2.1.1", "isLatest": True, "isDraft": False, "isPrerelease": False}
                            ],
                            "pageInfo": {"hasNextPage": False, "endCursor": None},
                        }
                    }
                }
            }
        )
        proc_gql = run_cli("--print-latest", "-", stdin_text=page1 + "\n" + page2)
        self.assertEqual(proc_gql.returncode, 0, proc_gql.stderr)
        self.assertEqual(proc_gql.stdout.strip(), "v2.1.1")

    def test_print_latest_fails_closed_on_missing_duplicate_or_invalid_latest(self) -> None:
        cases = (
            (
                "missing-latest",
                [
                    {"tagName": "v2.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
                    {"tagName": "harness-v0.1.0", "isLatest": False, "isDraft": False, "isPrerelease": False},
                ],
                "no release is marked Latest",
            ),
            (
                "empty-releases",
                [],
                "no release is marked Latest",
            ),
            (
                "duplicate-latest",
                [
                    {"tagName": "v2.0.0", "isLatest": True, "isDraft": False, "isPrerelease": False},
                    {"tagName": "v2.1.0", "isLatest": True, "isDraft": False, "isPrerelease": False},
                ],
                "multiple releases have isLatest=true",
            ),
            (
                "draft-latest",
                [
                    {"tagName": "v2.1.0", "isLatest": True, "isDraft": True, "isPrerelease": False},
                ],
                "isDraft=true",
            ),
            (
                "prerelease-latest",
                [
                    {"tagName": "v2.1.0", "isLatest": True, "isDraft": False, "isPrerelease": True},
                ],
                "isPrerelease=true",
            ),
            (
                "harness-latest",
                [
                    {"tagName": "harness-v0.1.0", "isLatest": True, "isDraft": False, "isPrerelease": False},
                ],
                "harness release 'harness-v0.1.0' has isLatest=true",
            ),
            (
                "moving-major-latest",
                [
                    {"tagName": "v2", "isLatest": True, "isDraft": False, "isPrerelease": False},
                ],
                "does not match stable Action tag shape",
            ),
            (
                "two-part-latest",
                [
                    {"tagName": "v2.0", "isLatest": True, "isDraft": False, "isPrerelease": False},
                ],
                "does not match stable Action tag shape",
            ),
        )
        for label, releases, expected_err in cases:
            with self.subTest(label=label):
                proc = run_cli("--print-latest", "-", stdin_text=json.dumps(releases))
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertEqual(proc.stdout, "")
                self.assertIn(expected_err, proc.stderr)


if __name__ == "__main__":
    unittest.main()
