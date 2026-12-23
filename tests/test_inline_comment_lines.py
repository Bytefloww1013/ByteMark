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


class TestInlineCommentLines(unittest.TestCase):
    """The PR changes lines 50 and 90 of app.py.

    After it branched, main inserted 10 lines at the top and deleted old lines 70 to 74. The merge commit holds the
    PR's two lines at 60 and 95.
    """

    def setUp(self) -> None:
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        self.tmp = Path(td.name)
        origin = self.tmp / "origin"
        origin.mkdir()
        app = origin / "app.py"
        base = [f"line {n}" for n in range(1, 101)]
        _git(origin, "init", "-q", "-b", "main")
        app.write_text("\n".join(base) + "\n", encoding="utf-8")
        _git(origin, "add", "app.py")
        _git(origin, "commit", "-qm", "base")
        _git(origin, "checkout", "-q", "-b", "feature")
        changed = list(base)
        changed[49], changed[89] = "PR change A", "PR change B"
        app.write_text("\n".join(changed) + "\n", encoding="utf-8")
        _git(origin, "commit", "-qam", "feature")
        self.head = _git(origin, "rev-parse", "HEAD")
        _git(origin, "checkout", "-q", "main")
        moved = [f"new {n}" for n in range(10)] + base[:69] + base[74:]
        app.write_text("\n".join(moved) + "\n", encoding="utf-8")
        _git(origin, "commit", "-qam", "main moves on")
        _git(origin, "checkout", "-q", "--detach")
        _git(origin, "merge", "-q", "--no-ff", "-m", "merge", "feature")
        _git(origin, "update-ref", "refs/pull/7/merge", "HEAD")

        # What actions/checkout does for a pull_request event with `fetch-depth: 0`.
        self.repo = self.tmp / "checkout"
        self.repo.mkdir()
        _git(self.repo, "init", "-q")
        _git(self.repo, "fetch", "-q", str(origin), "+refs/heads/*:refs/remotes/origin/*",
             "+refs/pull/7/merge:refs/remotes/pull/7/merge")
        _git(self.repo, "checkout", "-q", "refs/remotes/pull/7/merge")
        merged = (self.repo / "app.py").read_text(encoding="utf-8").splitlines()
        self.assertEqual((merged[59], merged[94]), ("PR change A", "PR change B"))

    def _review(
        self, engine: str, lines: list[int], head_sha: str = "", break_line_map: str = ""
    ) -> tuple[dict[str, object], str]:
        """Run prepare and post for one engine; return the review payload that GitHub receives and the log."""
        run = Path(tempfile.mkdtemp(dir=self.tmp))
        route = {**SAMPLE_ROUTE, "head_sha": head_sha or self.head, "base_ref": "main"}
        result = {
            "merge_risk": 2,
            "max_severity": "low",
            "verdict": "comment",
            "findings": [
                {"id": f"F{n}", "severity": "low", "file": "app.py", "line": n, "title": str(n), "summary": "s"}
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
            if break_line_map:
                line_map = Path(f"{diff_file}{post_review.LINE_MAP_SUFFIX}")
                line_map.unlink()
                if break_line_map == "unreadable":
                    line_map.mkdir()  # A folder fails to open for every user, root included.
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

    def _assert_missing_head_warns_once(self, engine: str) -> None:
        payload, log = self._review(engine, [50, 60], head_sha="f" * 40)
        self.assertEqual(payload["commit_id"], "f" * 40)
        self.assertNotIn("comments", payload)
        warnings = [line for line in log.splitlines() if line.startswith("::warning::") and "inline comments" in line]
        self.assertEqual(len(warnings), 1, log)
        self.assertIn("head commit", warnings[0])

    def test_harness_missing_head_commit_warns_once_and_posts_without_inline_comments(self) -> None:
        self._assert_missing_head_warns_once("harness")

    def test_opencode_missing_head_commit_warns_once_and_posts_without_inline_comments(self) -> None:
        self._assert_missing_head_warns_once("opencode")

    def test_missing_or_unreadable_line_map_still_posts_the_review(self) -> None:
        for case in ("missing", "unreadable"):
            with self.subTest(case=case):
                payload, log = self._review("opencode", [60], break_line_map=case)
                self.assertEqual(payload["commit_id"], self.head)
                self.assertNotIn("comments", payload)
                self.assertRegex(log, r"::warning::.*without inline comments")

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


if __name__ == "__main__":
    unittest.main()
