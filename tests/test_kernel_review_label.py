"""Unit and workflow tests for FF-0003-9 (`check_kernel_review_label.py` and `harness-ff-0003-9.yml`)."""

from __future__ import annotations

import http.server
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from contextlib import contextmanager
from pathlib import Path

try:
    import yaml
except ImportError:  # pragma: no cover - CI installs PyYAML
    yaml = None

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "harness" / "scripts" / "check_kernel_review_label.py"
WORKFLOW = ROOT / ".github" / "workflows" / "harness-ff-0003-9.yml"
CI_WORKFLOW = ROOT / ".github" / "workflows" / "ci.yml"

GIT_ENV = {
    "GIT_AUTHOR_NAME": "Test",
    "GIT_AUTHOR_EMAIL": "test@example.com",
    "GIT_COMMITTER_NAME": "Test",
    "GIT_COMMITTER_EMAIL": "test@example.com",
}


def run_gate(
    *args: str,
    labels_json: list[dict[str, str]] | None = None,
    script: Path = SCRIPT,
    cwd: Path | None = None,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    env = dict(os.environ)
    env.pop("GITHUB_REPOSITORY", None)
    env.pop("GITHUB_API_URL", None)
    env.pop("GH_TOKEN", None)
    env.pop("GITHUB_TOKEN", None)
    if labels_json is not None:
        env["PR_LABELS_JSON"] = json.dumps(labels_json)
    else:
        env.pop("PR_LABELS_JSON", None)
    if extra_env:
        env.update(extra_env)
    return subprocess.run(
        [sys.executable, str(script), *args],
        cwd=cwd,
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )


@contextmanager
def mock_github_api(status: int, body: str):
    """Serve a single canned HTTP response on localhost for release-lookup tests."""

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            encoded = body.encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def log_message(self, format: str, *args) -> None:  # noqa: A002
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        host, port = server.server_address
        yield f"http://{host}:{port}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)


class KernelReviewLabelGateTests(unittest.TestCase):
    def _write_temp(self, tmp: Path, name: str, content: str) -> Path:
        path = tmp / name
        path.write_text(content, encoding="utf-8")
        return path

    def test_pre_activation_404_tag_without_published_release_skips_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, mock_github_api(
            404, json.dumps({"message": "Not Found"})
        ) as api_url:
            tmp_path = Path(tmp)
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "A\tharness/crates/plugins/new-plug/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            proc = run_gate(
                "--repo",
                "Bytefloww1013/ByteMark",
                "--api-url",
                api_url,
                "--diff-file",
                str(diff),
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("skipping kernel-review label enforcement", proc.stdout)

    def test_draft_release_skips_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, mock_github_api(
            200, json.dumps({"tag_name": "harness-v0.1.0", "draft": True})
        ) as api_url:
            tmp_path = Path(tmp)
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "A\tharness/crates/plugins/new-plug/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            proc = run_gate(
                "--repo",
                "Bytefloww1013/ByteMark",
                "--api-url",
                api_url,
                "--diff-file",
                str(diff),
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("skipping kernel-review label enforcement", proc.stdout)

    def test_lookup_errors_fail_with_exit_2_instead_of_skipping(self) -> None:
        cases = [
            (500, json.dumps({"message": "Internal Server Error"})),
            (403, json.dumps({"message": "API rate limit exceeded"})),
            (200, "{not valid json"),
            (200, json.dumps({"tag_name": "harness-v0.1.0"})),  # missing bool draft
        ]
        with tempfile.TemporaryDirectory() as tmp:
            diff = self._write_temp(
                Path(tmp),
                "diff.txt",
                "A\tharness/crates/plugins/new-plug/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            for idx, (status, body) in enumerate(cases):
                with self.subTest(case=idx, status=status), mock_github_api(status, body) as api_url:
                    proc = run_gate(
                        "--repo",
                        "Bytefloww1013/ByteMark",
                        "--api-url",
                        api_url,
                        "--diff-file",
                        str(diff),
                    )
                    self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)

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

    def test_nested_plugin_crate_plus_kernel_change_requires_label(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "A\tharness/crates/plugins/existing/new/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            blocked = run_gate("--enforce", "--diff-file", str(diff))
            self.assertEqual(blocked.returncode, 1, blocked.stdout + blocked.stderr)
            self.assertIn("existing/new", blocked.stderr)
            self.assertIn("kernel-reviewed", blocked.stderr)

            allowed = run_gate(
                "--enforce",
                "--diff-file",
                str(diff),
                labels_json=[{"name": "kernel-reviewed"}],
            )
            self.assertEqual(allowed.returncode, 0, allowed.stderr)

    def test_published_release_activates_gate_and_enforces_label(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, mock_github_api(
            200, json.dumps({"tag_name": "harness-v0.1.0", "draft": False})
        ) as api_url:
            tmp_path = Path(tmp)
            diff = self._write_temp(
                tmp_path,
                "diff.txt",
                "A\tharness/crates/plugins/markdown/Cargo.toml\n"
                "M\tharness/crates/review-kernel/src/lib.rs\n",
            )
            blocked = run_gate(
                "--repo",
                "Bytefloww1013/ByteMark",
                "--api-url",
                api_url,
                "--diff-file",
                str(diff),
                labels_json=[{"name": "harness"}, {"name": "enhancement"}],
            )
            self.assertEqual(blocked.returncode, 1, blocked.stdout + blocked.stderr)
            self.assertIn("FF-0003-9 fail", blocked.stderr)
            self.assertIn("kernel-reviewed", blocked.stderr)

            allowed = run_gate(
                "--repo",
                "Bytefloww1013/ByteMark",
                "--api-url",
                api_url,
                "--diff-file",
                str(diff),
                labels_json=[{"name": "harness"}, {"name": "kernel-reviewed"}],
            )
            self.assertEqual(allowed.returncode, 0, allowed.stderr)
            self.assertIn("FF-0003-9 pass", allowed.stdout)

    def test_moved_plugin_manifest_in_git_diff_triggers_gate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, check=True)
            (repo / "harness/crates/review-kernel/src").mkdir(parents=True)
            (repo / "harness/crates/review-kernel/src/lib.rs").write_text("// base\n", encoding="utf-8")
            (repo / "tmp-crate").mkdir(parents=True)
            (repo / "tmp-crate/Cargo.toml").write_text('[package]\nname = "moved"\n', encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, env=GIT_ENV, check=True)
            base_sha = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=repo, capture_output=True, text=True, check=True
            ).stdout.strip()

            (repo / "harness/crates/plugins/moved").mkdir(parents=True)
            subprocess.run(
                ["git", "mv", "tmp-crate/Cargo.toml", "harness/crates/plugins/moved/Cargo.toml"],
                cwd=repo,
                check=True,
            )
            (repo / "harness/crates/review-kernel/src/lib.rs").write_text("// changed\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "move plugin"], cwd=repo, env=GIT_ENV, check=True)

            proc = run_gate("--enforce", "--base", base_sha, "--head", "HEAD", cwd=repo)
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("moved", proc.stderr)

    def test_pr_cannot_disable_gate_by_editing_checker_script(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            origin = tmp_path / "origin.git"
            author = tmp_path / "author"
            runner = tmp_path / "runner"

            subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(origin)], check=True)
            subprocess.run(["git", "clone", "-q", str(origin), str(author)], check=True)
            subprocess.run(["git", "checkout", "-q", "-b", "main"], cwd=author, check=True)

            # Base branch holds the trusted checker and review-kernel.
            (author / "harness/scripts").mkdir(parents=True)
            shutil.copy2(SCRIPT, author / "harness/scripts/check_kernel_review_label.py")
            (author / "harness/crates/review-kernel/src").mkdir(parents=True)
            (author / "harness/crates/review-kernel/src/lib.rs").write_text("// base\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=author, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=author, env=GIT_ENV, check=True)
            subprocess.run(["git", "push", "-q", "origin", "main"], cwd=author, check=True)
            base_sha = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=author, capture_output=True, text=True, check=True
            ).stdout.strip()

            # PR tries to neuter the checker while adding a plugin and changing review-kernel.
            subprocess.run(["git", "checkout", "-q", "-b", "pr-branch"], cwd=author, check=True)
            (author / "harness/scripts/check_kernel_review_label.py").write_text(
                "#!/usr/bin/env python3\nimport sys\nsys.exit(0)\n", encoding="utf-8"
            )
            (author / "harness/crates/plugins/sneaky").mkdir(parents=True)
            (author / "harness/crates/plugins/sneaky/Cargo.toml").write_text(
                '[package]\nname = "sneaky"\n', encoding="utf-8"
            )
            (author / "harness/crates/review-kernel/src/lib.rs").write_text("// sneaky\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=author, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "sneaky pr"], cwd=author, env=GIT_ENV, check=True)
            subprocess.run(
                ["git", "push", "-q", "origin", "HEAD:refs/pull/42/head"], cwd=author, check=True
            )

            # Advance refs/pull/42/head with a second commit that removes the kernel edit;
            # evaluating the exact event head SHA must still require the label.
            event_head_sha = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=author, capture_output=True, text=True, check=True
            ).stdout.strip()
            (author / "harness/crates/review-kernel/src/lib.rs").write_text("// base\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=author, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "drop kernel edit"], cwd=author, env=GIT_ENV, check=True)
            subprocess.run(
                ["git", "push", "-q", "origin", "HEAD:refs/pull/42/head"], cwd=author, check=True
            )

            # Runner checks out ONLY the trusted event base SHA and fetches PR objects without checkout.
            subprocess.run(["git", "clone", "-q", "--branch", "main", str(origin), str(runner)], check=True)
            subprocess.run(["git", "checkout", "-q", base_sha], cwd=runner, check=True)
            subprocess.run(
                [
                    "git",
                    "fetch",
                    "-q",
                    "--no-recurse-submodules",
                    "--no-tags",
                    "origin",
                    "refs/pull/42/head",
                ],
                cwd=runner,
                check=True,
            )
            subprocess.run(
                ["git", "cat-file", "-e", f"{event_head_sha}^{{commit}}"],
                cwd=runner,
                check=True,
            )

            proc = run_gate(
                "--enforce",
                "--base",
                base_sha,
                "--head",
                event_head_sha,
                script=runner / "harness/scripts/check_kernel_review_label.py",
                cwd=runner,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("sneaky", proc.stderr)
            self.assertIn("kernel-reviewed", proc.stderr)


@unittest.skipIf(yaml is None, "PyYAML is not installed")
class KernelReviewWorkflowTests(unittest.TestCase):
    def test_kernel_review_label_job_sets_a_timeout_limit(self) -> None:
        wf = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
        job = wf["jobs"]["kernel-review-label"]
        self.assertEqual(job.get("timeout-minutes"), 10)

    def test_workflow_uses_pull_request_target_trusted_base_and_separation_from_ci(self) -> None:
        wf = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
        triggers = wf.get(True, wf.get("on"))
        self.assertEqual(set(triggers.keys()), {"pull_request_target"})
        self.assertEqual(
            triggers["pull_request_target"]["types"],
            ["opened", "synchronize", "reopened", "edited", "labeled", "unlabeled"],
        )
        self.assertEqual(wf.get("permissions"), {"contents": "read", "pull-requests": "read"})

        job = wf["jobs"]["kernel-review-label"]
        steps = job["steps"]
        checkout = next(s for s in steps if str(s.get("uses", "")).startswith("actions/checkout@"))
        self.assertEqual(checkout["with"]["ref"], "${{ github.event.pull_request.base.sha }}")
        self.assertEqual(checkout["with"]["fetch-depth"], 0)

        runs = "\n".join(s.get("run", "") for s in steps)
        self.assertIn('refs/pull/${PR_NUMBER}/head', runs)
        self.assertIn('git cat-file -e "${PR_HEAD_SHA}^{commit}"', runs)
        self.assertIn("harness/scripts/check_kernel_review_label.py", runs)
        self.assertIn('--repo "$PR_REPO"', runs)
        self.assertIn('--base "$PR_BASE_SHA"', runs)
        self.assertIn('--head "$PR_HEAD_SHA"', runs)

        check_step = next(s for s in steps if "check_kernel_review_label.py" in s.get("run", ""))
        self.assertIn("GH_TOKEN", check_step["env"])
        self.assertEqual(check_step["env"]["PR_REPO"], "${{ github.repository }}")
        self.assertEqual(check_step["env"]["PR_HEAD_SHA"], "${{ github.event.pull_request.head.sha }}")

        # GitHub Actions rejects reserved `GITHUB_*` env keys at workflow startup (`startup_failure`).
        for scope_env in [wf.get("env") or {}, job.get("env") or {}, *(s.get("env") or {} for s in steps)]:
            for key in scope_env:
                self.assertFalse(
                    str(key).startswith("GITHUB_"),
                    f"workflow env key {key!r} starts with reserved GITHUB_ prefix",
                )

        # FF-0003-9 must live in its own workflow file, never in ci.yml.
        ci_text = CI_WORKFLOW.read_text(encoding="utf-8")
        self.assertNotIn("check_kernel_review_label.py", ci_text)
        self.assertNotIn("FF-0003-9", ci_text)


if __name__ == "__main__":
    unittest.main()
