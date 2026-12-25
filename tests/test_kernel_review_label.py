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
import urllib.parse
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
    for name in ("PR_NUMBER", "PR_HEAD_REPO", "PR_HEAD_REF"):
        env.pop(name, None)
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
def serve(handler: type[http.server.BaseHTTPRequestHandler]):
    """Run an HTTP server on localhost and yield its base URL."""
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True)
    thread.start()
    try:
        host, port = server.server_address
        yield f"http://{host}:{port}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)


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

    with serve(Handler) as api_url:
        yield api_url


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


BASE_REPO = "octo/base"
HEAD_REPO = "author/fork"
HEAD_REF = "feature/a+b"
RELEASE_PATH = f"/repos/{BASE_REPO}/releases/tags/harness-v0.1.0"
EVENTS_PATH = f"/repos/{BASE_REPO}/issues/42/events"
ACTIVITY_PATH = f"/repos/{HEAD_REPO}/activity"
KERNEL_FILE = "harness/crates/review-kernel/src/lib.rs"


def at(minute: int) -> str:
    return f"2026-12-23T10:{minute:02d}:00Z"


class FakePullRequest:
    """A pull request in a real git repository, with the GitHub event and activity logs behind an HTTP server."""

    def __init__(self, tmp: Path) -> None:
        self.author = tmp / "author"
        self.origin = tmp / "origin.git"
        self.runner = tmp / "runner"
        self.runner_head = ""
        self.events: list[dict] = []
        self.activity: list[dict] = []
        self.overrides: dict[str, tuple[int, str]] = {}
        self.requests: list[str] = []
        self.page_size = 100

        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(self.origin)], check=True)
        # GitHub serves any commit by SHA, also one that a force-push dropped.
        subprocess.run(["git", "config", "uploadpack.allowAnySHA1InWant", "true"], cwd=self.origin, check=True)
        subprocess.run(["git", "init", "-q", "-b", "main", str(self.author)], check=True)
        self.git("remote", "add", "origin", str(self.origin))
        self.base = self.commit({KERNEL_FILE: "// base\n"})
        self.git("push", "-q", "origin", "main")
        self.git("checkout", "-q", "-b", "pr")
        self.head = self.base

    def git(self, *args: str, date: str | None = None) -> str:
        env = {**os.environ, **GIT_ENV}
        if date is not None:
            env |= {"GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date}
        proc = subprocess.run(["git", *args], cwd=self.author, env=env, capture_output=True, text=True, check=True)
        return proc.stdout.strip()

    def commit(self, files: dict[str, str], *, date: str | None = None) -> str:
        for name, content in files.items():
            path = self.author / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")
        self.git("add", ".")
        self.git("commit", "-q", "-m", "change", date=date)
        return self.git("rev-parse", "HEAD")

    def push(self, files: dict[str, str], when: str, *, date: str | None = None, force: bool = False) -> str:
        """Push one commit. With `force`, it replaces every earlier commit of the pull request."""
        if force:
            self.git("reset", "-q", "--hard", self.base)
        before, self.head = self.head, self.commit(files, date=date)
        self.git("push", "-q", "--force", "origin", "HEAD:refs/pull/42/head")
        self.activity.insert(
            0,
            {
                "ref": f"refs/heads/{HEAD_REF}",
                "before": before,
                "after": self.head,
                "timestamp": when,
                "activity_type": "force_push" if force else "push",
            },
        )
        return self.head

    def event(self, kind: str, when: str, label: str | None = None) -> None:
        self.events.append({"event": kind, "created_at": when} | ({"label": {"name": label}} if label else {}))

    def open_reviewed(self) -> None:
        """Add a plugin crate and a kernel change, then the label."""
        self.push(
            {"harness/crates/plugins/new/Cargo.toml": "[package]\n", KERNEL_FILE: "// reviewed\n"}, at(1)
        )
        self.event("labeled", at(5), "kernel-reviewed")

    def response(self, target: str, host: str) -> tuple[int, str, str]:
        url = urllib.parse.urlsplit(target)
        query = dict(urllib.parse.parse_qsl(url.query))
        self.requests.append(url.path)
        if url.path in self.overrides:
            return *self.overrides[url.path], ""
        if url.path == RELEASE_PATH:
            return 200, json.dumps({"tag_name": "harness-v0.1.0", "draft": False}), ""
        if url.path == EVENTS_PATH:
            items = self.events
        elif url.path == ACTIVITY_PATH and query.get("ref") == f"refs/heads/{HEAD_REF}":
            items = self.activity
        else:
            return 404, "{}", ""
        start = int(query.get("start", "0"))
        end = start + self.page_size
        link = ""
        if end < len(items):
            following = urllib.parse.urlencode({**query, "start": end})
            link = f'<http://{host}{url.path}?{following}>; rel="next"'
        return 200, json.dumps(items[start:end]), link

    def run(self) -> subprocess.CompletedProcess[str]:
        """Run the gate as the workflow does: base checkout, fetched pull request head, inputs in the environment."""
        if self.runner_head != self.head:
            # A fresh clone per head, so the runner never holds a commit that a force-push dropped.
            shutil.rmtree(self.runner, ignore_errors=True)
            subprocess.run(["git", "clone", "-q", self.origin.as_uri(), str(self.runner)], check=True)
            subprocess.run(["git", "fetch", "-q", "origin", "refs/pull/42/head"], cwd=self.runner, check=True)
            self.runner_head = self.head
        fake = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                status, body, link = fake.response(self.path, self.headers["Host"])
                encoded = body.encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Length", str(len(encoded)))
                if link:
                    self.send_header("Link", link)
                self.end_headers()
                self.wfile.write(encoded)

            def log_message(self, format: str, *args) -> None:  # noqa: A002
                return

        labels = {event["label"]["name"] for event in self.events if event["event"] == "labeled"}
        with serve(Handler) as api_url:
            return run_gate(
                "--repo",
                BASE_REPO,
                "--base",
                self.base,
                "--head",
                self.head,
                labels_json=[{"name": name} for name in sorted(labels)],
                cwd=self.runner,
                extra_env={
                    "GITHUB_API_URL": api_url,
                    "PR_NUMBER": "42",
                    "PR_HEAD_REPO": HEAD_REPO,
                    "PR_HEAD_REF": HEAD_REF,
                },
            )


class KernelReviewedCommitTests(unittest.TestCase):
    """The label covers only the kernel files that were at the head when it was added."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.pr = FakePullRequest(Path(tmp.name))

    def assert_gate(self, code: int, text: str) -> None:
        proc = self.pr.run()
        self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
        self.assertIn(text, proc.stdout if code == 0 else proc.stderr)

    def test_label_on_the_current_kernel_files_passes(self) -> None:
        self.pr.open_reviewed()
        self.assert_gate(0, "FF-0003-9 pass: label `kernel-reviewed`")

    def test_kernel_commit_after_the_label_fails_until_the_label_is_added_again(self) -> None:
        self.pr.open_reviewed()
        self.pr.push({KERNEL_FILE: "// unreviewed\n"}, at(10))
        self.assert_gate(1, "review-kernel changed after")

        # A later push elsewhere does not hide the unreviewed kernel commit.
        self.pr.push({"README.md": "docs\n"}, at(11))
        self.assert_gate(1, "review-kernel changed after")

        self.pr.event("unlabeled", at(12), "kernel-reviewed")
        self.pr.event("labeled", at(13), "kernel-reviewed")
        self.assert_gate(0, "FF-0003-9 pass")

    def test_commit_elsewhere_after_the_label_passes(self) -> None:
        self.pr.open_reviewed()
        self.pr.push({"harness/crates/plugins/new/src/lib.rs": "// more\n"}, at(10))
        self.assert_gate(0, "FF-0003-9 pass")

    def test_backdated_kernel_commit_after_the_label_fails(self) -> None:
        self.pr.open_reviewed()
        self.pr.push({KERNEL_FILE: "// unreviewed\n"}, at(10), date="2001-01-01T00:00:00Z")
        self.assert_gate(1, "review-kernel changed after")

    def test_push_in_the_same_second_as_the_label_counts_as_later(self) -> None:
        self.pr.open_reviewed()
        self.pr.push({KERNEL_FILE: "// unreviewed\n"}, at(5))
        self.assert_gate(1, "review-kernel changed after")

    def test_force_push_compares_with_the_dropped_reviewed_commit(self) -> None:
        self.pr.open_reviewed()
        plugin = {"harness/crates/plugins/new/Cargo.toml": "[package]\n"}
        self.pr.push({**plugin, KERNEL_FILE: "// reviewed\n", "README.md": "docs\n"}, at(10), force=True)
        self.assert_gate(0, "FF-0003-9 pass")
        self.pr.push({**plugin, KERNEL_FILE: "// unreviewed\n"}, at(11), force=True)
        self.assert_gate(1, "review-kernel changed after")

    def test_reviewed_commit_that_cannot_be_fetched_fails_with_exit_2(self) -> None:
        self.pr.open_reviewed()
        self.pr.activity[0]["after"] = "1" * 40
        self.assert_gate(2, "git fetch of reviewed commit")

    def test_events_that_end_the_review_fail(self) -> None:
        self.pr.open_reviewed()
        reviewed = list(self.pr.events)
        for kind in ("unlabeled", "reopened", "base_ref_changed", "automatic_base_change_succeeded"):
            with self.subTest(kind=kind):
                self.pr.events = list(reviewed)
                self.pr.event(kind, at(10), "kernel-reviewed" if kind == "unlabeled" else None)
                self.assert_gate(1, "label was removed, or the pull request was reopened")
        self.pr.events = list(reviewed)
        self.pr.event("labeled", at(10), "harness")
        self.pr.event("unlabeled", at(11), "harness")
        self.assert_gate(0, "FF-0003-9 pass")

    def test_every_page_of_both_logs_is_read(self) -> None:
        self.pr.page_size = 1
        self.pr.open_reviewed()
        self.pr.push({"README.md": "docs\n"}, at(10))
        self.assert_gate(0, "FF-0003-9 pass")
        self.pr.event("reopened", at(11))
        self.assert_gate(1, "reopened")

    def test_api_errors_and_unusable_logs_fail_with_exit_2(self) -> None:
        self.pr.open_reviewed()
        push = self.pr.activity[0]
        responses = [
            (500, "{}"),
            (403, "{}"),
            (404, "{}"),
            (200, "{not valid json"),
            (200, "{}"),
        ]
        cases = [(path, *response) for path in (EVENTS_PATH, ACTIVITY_PATH) for response in responses]
        cases += [
            (EVENTS_PATH, 200, json.dumps([{"event": "labeled", "created_at": at(5)}])),
            (EVENTS_PATH, 200, json.dumps([{"event": "labeled", "label": {"name": "kernel-reviewed"}}])),
            (ACTIVITY_PATH, 200, "[]"),
            (ACTIVITY_PATH, 200, json.dumps([push | {"timestamp": at(6)}])),
            (ACTIVITY_PATH, 200, json.dumps([push | {"timestamp": "yesterday"}])),
            (ACTIVITY_PATH, 200, json.dumps([push | {"after": "0" * 40}])),
            (ACTIVITY_PATH, 200, json.dumps([push | {"ref": "refs/heads/other"}])),
        ]
        for path, status, body in cases:
            with self.subTest(path=path, status=status, body=body):
                self.pr.overrides = {path: (status, body)}
                self.assert_gate(2, "check_kernel_review_label:")

    def test_pull_request_without_a_new_plugin_passes_without_reading_the_logs(self) -> None:
        self.pr.push({KERNEL_FILE: "// changed\n"}, at(1))
        self.assert_gate(0, "not triggered")
        self.assertEqual(self.pr.requests, [RELEASE_PATH])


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
        # A required check must report on every pull request: no branch or path filter, no job condition.
        self.assertEqual(set(triggers["pull_request_target"]), {"types"})
        self.assertNotIn("if", wf["jobs"]["kernel-review-label"])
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
        self.assertEqual(check_step["env"]["PR_NUMBER"], "${{ github.event.pull_request.number }}")
        self.assertEqual(check_step["env"]["PR_HEAD_REPO"], "${{ github.event.pull_request.head.repo.full_name }}")
        self.assertEqual(check_step["env"]["PR_HEAD_REF"], "${{ github.event.pull_request.head.ref }}")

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
