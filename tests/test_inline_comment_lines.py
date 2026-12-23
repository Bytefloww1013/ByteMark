"""Inline comments land on the PR head's lines when the checkout is a merge commit with other line numbers."""

from __future__ import annotations

import io
import json
import os
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

from bytemark import post_review, prepare_config, sandbox
from tests.test_run_and_post import REPO_ROOT, SAMPLE_ROUTE

GIT_ENV = {
    "PATH": os.environ.get("PATH", ""),
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_AUTHOR_NAME": "t",
    "GIT_AUTHOR_EMAIL": "t@example.invalid",
    "GIT_COMMITTER_NAME": "t",
    "GIT_COMMITTER_EMAIL": "t@example.invalid",
}


def _git(cwd: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(cwd), *args], env=GIT_ENV, capture_output=True, text=True, check=True
    ).stdout.strip()


APP = "app.py"
ODD_PATHS = ("my app.py", 'weird"name.py', "caf\u00e9.py", 'my "caf\u00e9" app.py')


class TestInlineCommentLines(unittest.TestCase):
    """The PR changes lines 50 and 90 of app.py, and of files with the same content whose paths git quotes.

    After it branched, main inserted 10 lines at the top and deleted old lines 70 to 74. The merge commit holds the
    PR's two lines at 60 and 95.
    """

    def setUp(self) -> None:
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        self.tmp = Path(td.name)
        origin = self.tmp / "origin"
        origin.mkdir()
        base = [f"line {n}" for n in range(1, 101)]
        _git(origin, "init", "-q", "-b", "main")
        self._write(origin, base)
        _git(origin, "add", ".")
        _git(origin, "commit", "-qm", "base")
        _git(origin, "checkout", "-q", "-b", "feature")
        changed = list(base)
        changed[49], changed[89] = "PR change A", "PR change B"
        self._write(origin, changed)
        _git(origin, "commit", "-qam", "feature")
        self.head = _git(origin, "rev-parse", "HEAD")
        _git(origin, "checkout", "-q", "main")
        moved = [f"new {n}" for n in range(10)] + base[:69] + base[74:]
        self._write(origin, moved)
        _git(origin, "commit", "-qam", "main moves on")
        _git(origin, "checkout", "-q", "--detach")
        _git(origin, "merge", "-q", "--no-ff", "-m", "merge", "feature")
        _git(origin, "update-ref", "refs/pull/7/merge", "HEAD")
        self.origin = origin

        # What actions/checkout does for a pull_request event with `fetch-depth: 0`.
        self.repo = self.tmp / "checkout"
        self.repo.mkdir()
        _git(self.repo, "init", "-q")
        _git(self.repo, "fetch", "-q", str(origin), "+refs/heads/*:refs/remotes/origin/*",
             "+refs/pull/7/merge:refs/remotes/pull/7/merge")
        _git(self.repo, "checkout", "-q", "refs/remotes/pull/7/merge")
        merged = (self.repo / "app.py").read_text(encoding="utf-8").splitlines()
        self.assertEqual((merged[59], merged[94]), ("PR change A", "PR change B"))

    @staticmethod
    def _write(repo: Path, lines: list[str]) -> None:
        for name in (APP, *ODD_PATHS):
            (repo / name).write_text("\n".join(lines) + "\n", encoding="utf-8")

    def _review(
        self, engine: str, lines: list[int], head_sha: str = "", broken: tuple[str, ...] = (), how: str = "", path: str = APP
    ) -> tuple[dict[str, object], str]:
        """Run prepare and post for one engine; return the review payload that GitHub receives and the log."""
        run = Path(tempfile.mkdtemp(dir=self.tmp))
        route = {**SAMPLE_ROUTE, "head_sha": head_sha or self.head, "base_ref": "main"}
        result = {
            "merge_risk": 2,
            "max_severity": "low",
            "verdict": "comment",
            "findings": [
                {"id": f"F{n}", "severity": "low", "file": path, "line": n, "title": str(n), "summary": "s"}
                for n in lines
            ],
        }
        (run / "route.json").write_text(json.dumps(route), encoding="utf-8")
        (run / "result.json").write_text(json.dumps(result), encoding="utf-8")
        (run / "body.md").write_text("## Summary\nOk.\n", encoding="utf-8")
        gh = run / "bin" / "gh"
        gh.parent.mkdir()
        gh.write_text(
            "#!/bin/sh\ncase \"$*\" in */reviews*) cat > \"$GH_PAYLOAD\";; esac\necho '{}'\n", encoding="utf-8"
        )
        gh.chmod(0o755)
        env = {
            "PATH": f"{gh.parent}:{os.environ['PATH']}",
            "HOME": str(run),
            "ACTION_PATH": str(REPO_ROOT),
            "ENGINE": engine,
            "ROUTE_FILE": str(run / "route.json"),
            "RUNNER_TEMP": str(run),
            "ISOLATED_HOME": str(run / "iso"),
            "REPO_ROOT": str(self.repo),
            "ALLOW_BASH": "false",
            "GITHUB_OUTPUT": str(run / "out.txt"),
        }
        log = io.StringIO()
        with redirect_stdout(log), redirect_stderr(log):
            self.assertEqual(prepare_config.main(env), 0)
            diff_file = run / "iso" / prepare_config.TRUSTED_DIFF_FILENAME
            for suffix in broken:
                saved = Path(f"{diff_file}{suffix}")
                if how == "unreadable":
                    saved.chmod(0)
                else:
                    saved.unlink()
                if how == "folder":
                    saved.mkdir()
            post_env = {
                **env,
                "RESULT_FILE": str(run / "result.json"),
                "REVIEW_BODY_FILE": str(run / "body.md"),
                "OA_DIFF_FILE": str(diff_file) if diff_file.exists() else "",
                "OA_DIFF_REQUIRED": "true",
                "GH_TOKEN": "x",
                "GH_PAYLOAD": str(run / "payload.json"),
            }
            self.assertEqual(post_review.main(post_env), 0)
        self.skills_dir = run / "iso" / ".config" / "opencode" / "skills"
        return json.loads((run / "payload.json").read_text(encoding="utf-8")), log.getvalue()

    def _comments(self, payload: dict[str, object]) -> list[tuple[str, int]]:
        """Return (finding title, commented line) pairs."""
        comments = payload.get("comments", [])
        assert isinstance(comments, list)
        return [(c["body"].split("] ")[1].split("**")[0], c["line"]) for c in comments]

    def test_harness_findings_use_head_lines(self) -> None:
        payload, _ = self._review("harness", [50, 60, 90, 95])
        self.assertEqual(payload["commit_id"], self.head)
        self.assertEqual(self._comments(payload), [("50", 50), ("90", 90)])

    def test_opencode_findings_move_from_checkout_lines_to_head_lines(self) -> None:
        payload, _ = self._review("opencode", [5, 50, 60, 90, 95])
        self.assertEqual(payload["commit_id"], self.head)
        self.assertEqual(self._comments(payload), [("60", 50), ("95", 90)])

    def test_opencode_patch_without_bash_matches_the_checked_out_files(self) -> None:
        self._review("opencode", [60])
        patch = Path(sandbox.review_patch_path(str(self.skills_dir))).read_text(encoding="utf-8")
        self.assertIn("+60 @@", patch)

    def test_checkout_of_the_pr_head_needs_no_move(self) -> None:
        _git(self.repo, "checkout", "-q", self.head)
        for engine in ("harness", "opencode"):
            with self.subTest(engine=engine):
                payload, _ = self._review(engine, [50, 60, 90])
                self.assertEqual(self._comments(payload), [("50", 50), ("90", 90)])

    def _assert_one_warning_and_no_comments(self, payload: dict[str, object], log: str, expected: str) -> None:
        self.assertNotIn("comments", payload)
        warnings = [line for line in log.splitlines() if line.startswith("::warning::") and "inline comments" in line]
        self.assertEqual(len(warnings), 1, log)
        self.assertIn(expected, warnings[0])

    def test_harness_missing_head_commit_warns_once_and_posts_without_inline_comments(self) -> None:
        payload, log = self._review("harness", [50, 60], head_sha="f" * 40)
        self.assertEqual(payload["commit_id"], "f" * 40)
        self._assert_one_warning_and_no_comments(payload, log, "fetch-depth: 0")

    def test_opencode_missing_head_commit_warns_once_and_keeps_the_patch(self) -> None:
        payload, log = self._review("opencode", [50, 60], head_sha="f" * 40)
        self.assertEqual(payload["commit_id"], "f" * 40)
        self._assert_one_warning_and_no_comments(payload, log, "fetch-depth: 0")
        patch = Path(sandbox.review_patch_path(str(self.skills_dir))).read_text(encoding="utf-8")
        self.assertIn("+PR change A", patch)

    def test_shallow_clone_of_the_merge_commit_warns_once(self) -> None:
        _git(self.origin, "branch", "merged", "refs/pull/7/merge")
        for with_base in (False, True):
            self.repo = self.tmp / f"shallow-{with_base}"
            _git(self.tmp, "clone", "-q", "--depth", "1", "--branch", "merged", f"file://{self.origin}", str(self.repo))
            if with_base:
                _git(self.repo, "fetch", "-q", "--depth", "1", "origin", "+refs/heads/main:refs/remotes/origin/main")
            for engine in ("harness", "opencode"):
                with self.subTest(engine=engine, with_base=with_base):
                    payload, log = self._review(engine, [50, 60])
                    self.assertEqual(payload["commit_id"], self.head)
                    self._assert_one_warning_and_no_comments(payload, log, "fetch-depth: 0")

    def test_opencode_never_posts_an_unmoved_line_when_saved_diffs_are_broken(self) -> None:
        # The main file holds the checkout's diff, so line 60 would match there without a move.
        head, lines = post_review.HEAD_DIFF_SUFFIX, post_review.LINE_MAP_SUFFIX
        for broken in ((head,), (lines,), (head, lines), ("", head, lines)):
            for how in ("missing", "folder", "unreadable"):
                if how == "unreadable" and os.geteuid() == 0:
                    continue  # Root can read a file with mode 0.
                with self.subTest(broken=broken, how=how):
                    payload, log = self._review("opencode", [60], broken=broken, how=how)
                    self.assertEqual(payload["commit_id"], self.head)
                    self._assert_one_warning_and_no_comments(payload, log, "without inline comments")

    def test_paths_that_git_quotes_get_comments_on_head_lines(self) -> None:
        for path in ODD_PATHS:
            for engine, reported in (("harness", 50), ("opencode", 60)):
                with self.subTest(path=path, engine=engine):
                    payload, _ = self._review(engine, [reported], path=path)
                    self.assertEqual(self._comments(payload), [(str(reported), 50)])
                    self.assertEqual([c["path"] for c in payload["comments"]], [path])  # type: ignore[attr-defined]

    def test_line_map_reads_quoted_paths(self) -> None:
        diff = _git(self.repo, "diff", "-U0", "--no-renames", self.head, "HEAD").splitlines(keepends=True)
        for path in ODD_PATHS:
            with self.subTest(path=path):
                self.assertEqual(post_review._lines_at_head(diff, {path: {5, 60}}), {(path, 60): 50})

    def test_added_lines_that_look_like_diff_headers_do_not_change_the_file(self) -> None:
        for added in ("++ b/other.py", "++ /dev/null", "x\r+y\r+++ b/other.py"):
            hunks = f"--- a/{APP}\n+++ b/{APP}\n@@ -20 +20,2 @@\n-old\n+new\n+{added}\n@@ -79 +80 @@\n-old\n+new\n"
            saved = self.tmp / "headers.diff"
            saved.write_bytes(hunks.encode())
            with self.subTest(added=added), post_review._open_saved_diff(str(saved)) as diff:
                self.assertEqual(post_review._match_diff_stream(diff, {APP: {80}}), {(APP, 80)})
            with self.subTest(added=added, use="line map"), post_review._open_saved_diff(str(saved)) as diff:
                wanted = {APP: {90}, "other.py": {90}}
                self.assertEqual(post_review._lines_at_head(diff, wanted), {(APP, 90): 89, ("other.py", 90): 90})

    def test_findings_after_an_added_line_that_looks_like_a_header_get_comments(self) -> None:
        _git(self.origin, "checkout", "-q", "feature")
        source = (self.origin / APP).read_text(encoding="utf-8").splitlines()
        source[49] = "++ b/other.py"
        (self.origin / APP).write_text("\n".join(source) + "\n", encoding="utf-8")
        _git(self.origin, "commit", "-qam", "add a line that looks like a diff header")
        head = _git(self.origin, "rev-parse", "HEAD")
        _git(self.origin, "checkout", "-q", "--detach", "main")
        _git(self.origin, "merge", "-q", "--no-ff", "-m", "merge", "feature")
        _git(self.origin, "update-ref", "refs/pull/8/merge", "HEAD")
        _git(self.repo, "fetch", "-q", str(self.origin), "+refs/heads/*:refs/remotes/origin/*", "refs/pull/8/merge")
        _git(self.repo, "checkout", "-q", "--detach", _git(self.origin, "rev-parse", "HEAD"))
        self.head = head
        for engine, line in (("harness", 90), ("opencode", 95)):
            with self.subTest(engine=engine):
                payload, _ = self._review(engine, [line])
                self.assertEqual(self._comments(payload), [(str(line), 90)])

    def test_post_outside_the_action_uses_head_lines(self) -> None:
        result = self.tmp / "result.json"
        result.write_text(
            json.dumps({"findings": [{"file": "app.py", "line": n, "title": str(n)} for n in (50, 60)]}),
            encoding="utf-8",
        )
        comments = post_review.build_inline_comments(
            result, "main", str(self.repo), head_sha=self.head, env={"PATH": os.environ["PATH"]}
        )
        self.assertEqual([c["line"] for c in comments], [50])

    def test_post_outside_the_action_keeps_a_carriage_return_inside_its_line(self) -> None:
        source = _git(self.repo, "show", f"{self.head}:{APP}").splitlines()
        source[49] = "x\r+++ b/other.py"
        _git(self.repo, "checkout", "-q", "--detach", self.head)
        (self.repo / APP).write_text("\n".join(source) + "\n", encoding="utf-8")
        _git(self.repo, "commit", "-qam", "add a carriage return and text that looks like a diff header")
        result = self.tmp / "result.json"
        result.write_text(json.dumps({"findings": [{"file": APP, "line": 90, "title": "90"}]}), encoding="utf-8")
        comments = post_review.build_inline_comments(result, "main", str(self.repo), env={"PATH": os.environ["PATH"]})
        self.assertEqual([c["line"] for c in comments], [90])


if __name__ == "__main__":
    unittest.main()
