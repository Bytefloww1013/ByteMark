"""A skipped review keeps the stored verdict: the commit status and the job result follow it (issue #268).

Each test runs the real action.yml steps through the composite action simulator, with a stub `gh` that serves the
pull request's reviews and records every commit status.
"""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

import yaml

from tests import BYTEMARK_LOGIN, stored_review
from tests.harness_stubs import write_exec
from tests.test_action_wiring import ACTION_YML, _create_sample_repo, _git, _make_stub_bin, _run_composite_action

ENGINE_STEPS = ("prepare", "scans", "run", "harness-run", "post")
OTHER_SHA = "c" * 40

GH_STUB = """#!{python}
import json, os, sys
STATE = {state!r}
args = sys.argv[1:]
def log(name, record):
    with open(os.path.join(STATE, name), "a", encoding="utf-8") as fh:
        fh.write(json.dumps(record) + "\\n")
log("calls.jsonl", args)
reviews = os.path.join(STATE, "prior.json")
if args[:2] == ["api", "graphql"] and "viewer" in (query := sys.stdin.read()):
    log("logins.jsonl", 1)
    login = open(os.path.join(STATE, "login"), encoding="utf-8").read()
    if not login:
        sys.stderr.write("HTTP 401: Bad credentials for " + os.environ["GH_TOKEN"] + "\\n")
        raise SystemExit(1)
    print(json.dumps({{"data": {{"viewer": {{"login": login}}}}}}))
elif args[:2] == ["api", "graphql"]:
    print(json.dumps({{"data": {{"repository": {{"pullRequest": {{"closingIssuesReferences": {{"nodes": []}}}}}}}}}}))
elif args[:2] == ["api", "--paginate"] and args[2].endswith("/reviews"):
    print(open(reviews, encoding="utf-8").read())
elif args[:3] == ["api", "--method", "POST"] and args[3].endswith("/reviews"):
    body = json.loads(sys.stdin.read())["body"]
    with open(reviews, "w", encoding="utf-8") as fh:
        json.dump([{{"body": body, "user": {{"login": {login!r}, "type": "Bot"}}}}], fh)
    print(json.dumps({{"id": 1, "html_url": "https://github.com/o/r/pull/9#pullrequestreview-1"}}))
elif args[:3] == ["api", "--method", "POST"] and "/statuses/" in args[3]:
    payload = json.loads(sys.stdin.read())
    if os.path.exists(os.path.join(STATE, "no-status")):
        sys.stderr.write("HTTP 403: Resource not accessible by integration\\n")
        raise SystemExit(1)
    log("statuses.jsonl", {{**payload, "sha": args[3].rsplit("/", 1)[1]}})
else:
    sys.stderr.write("HTTP 404: Not Found\\n")
    raise SystemExit(1)
"""


class TestSkippedVerdict(unittest.TestCase):
    """What a pull request shows after ByteMark skips a review because of the stored one."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.action_doc = yaml.safe_load(ACTION_YML.read_text(encoding="utf-8"))

    def setUp(self) -> None:
        tmp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(tmp_dir.cleanup)
        self.tmp = Path(tmp_dir.name)
        self.repo = self.tmp / "repo"
        _, self.head = _create_sample_repo(self.repo)
        self.state = self.tmp / "state"
        self.runs = 0
        self._stub_model(merge_risk=2)
        self._store([])
        self._set_login(BYTEMARK_LOGIN)

    def _set_login(self, login: str) -> None:
        """Set the login that the token posts as. With an empty login, the lookup fails."""
        (self.state / "login").write_text(login, encoding="utf-8")

    def _stub_model(self, *, merge_risk: int) -> None:
        _make_stub_bin(self.tmp / "bin", self.state, merge_risk=merge_risk)
        write_exec(self.tmp / "bin" / "gh", GH_STUB.format(python=sys.executable, state=str(self.state), login=BYTEMARK_LOGIN))

    def _store(self, reviews: list[dict[str, Any]]) -> None:
        (self.state / "prior.json").write_text(json.dumps(reviews), encoding="utf-8")

    def _store_state(self, name: str = "bytemark", **fields: Any) -> None:
        """Store one ByteMark review of the head commit, with these fields of its review state replaced."""
        self._store([stored_review(name, **{"reviewed_sha": self.head, **fields})])

    def _forged(self, **fields: Any) -> dict[str, Any]:
        """Return a review by another bot whose state calls the head commit clean."""
        return stored_review(login="other-app[bot]", **{"reviewed_sha": self.head, **fields})

    def _push(self) -> str:
        (self.repo / "src" / "app.ts").write_text("export function runApp() { return 3; }\n", encoding="utf-8")
        _git(self.repo, "commit", "-q", "-am", "feat: update app again")
        return _git(self.repo, "rev-parse", "HEAD")

    def _run(self, *, draft: bool = False, **inputs: str) -> dict[str, Any]:
        """Run the action once on the checked-out head. Return the result and the statuses that this run set."""
        self.runs += 1
        runner_temp = self.tmp / f"runner-{self.runs}"
        runner_temp.mkdir()
        statuses = self.state / "statuses.jsonl"
        statuses.unlink(missing_ok=True)
        (self.state / "calls.jsonl").unlink(missing_ok=True)
        (self.state / "logins.jsonl").unlink(missing_ok=True)
        event = {
            "action": "synchronize",
            "repository": {"full_name": "o/r"},
            "pull_request": {
                "number": 9,
                "title": "feat: update app",
                "html_url": "https://github.com/o/r/pull/9",
                "draft": draft,
                "author_association": "OWNER",
                "additions": 1,
                "deletions": 1,
                "changed_files": 1,
                "user": {"type": "User"},
                "labels": [{"name": "feature"}],
                "base": {"ref": "main"},
                "head": {"sha": _git(self.repo, "rev-parse", "HEAD"), "repo": {"full_name": "o/r"}},
            },
        }
        got = _run_composite_action(
            self.action_doc,
            repo=self.repo,
            event_data=event,
            runner_temp=runner_temp,
            stub_bin=self.tmp / "bin",
            input_overrides={"engine": "opencode", **{key.replace("_", "-"): val for key, val in inputs.items()}},
        )
        got["statuses"] = (
            [json.loads(line) for line in statuses.read_text(encoding="utf-8").splitlines()]
            if statuses.exists()
            else []
        )
        got["calls"] = (self.state / "calls.jsonl").read_text(encoding="utf-8") if not draft else ""
        got["login_lookups"] = (self.state / "logins.jsonl").exists()
        got["log"] = "".join(step.get("stderr", "") + step.get("stdout", "") for step in got["step_logs"].values())
        got["summary"] = (runner_temp / "step-summary.md").read_text(encoding="utf-8")
        return got

    def _assert_skipped(self, got: dict[str, Any], code: str) -> None:
        self.assertEqual(got["action_outputs"]["skip-code"], code)
        for step in ENGINE_STEPS:
            self.assertIn(step, got["skipped"])
        # A skip posts no review and dismisses none.
        self.assertNotIn("dismissals", got["calls"])
        self.assertNotIn('"POST", "repos/o/r/pulls', got["calls"])

    def _assert_reviewed(self, got: dict[str, Any], mode: str) -> None:
        self.assertEqual(got["action_outputs"]["skipped"], "false")
        self.assertEqual(got["action_outputs"]["review-mode"], mode)
        self.assertEqual(got["ctx"]["steps"]["run"]["outcome"], "success")

    def test_rerun_of_a_risk_5_review_fails_again_without_a_model_call(self) -> None:
        self._stub_model(merge_risk=5)
        first = self._run()
        self._assert_reviewed(first, "initial")
        self.assertEqual(first["job_status"], "failure")

        again = self._run()
        self._assert_skipped(again, "same-sha")
        self.assertEqual(again["job_status"], "failure")
        [status] = again["statuses"]
        self.assertEqual((status["state"], status["sha"]), ("failure", self.head))
        self.assertEqual(status["context"], first["statuses"][-1]["context"])
        self.assertEqual(
            status["description"],
            "From the earlier review of this commit: Merge Risk 5/5 (Critical) (BLOCK, max severity: high)",
        )
        self.assertEqual(status["target_url"], "https://github.com/o/r/pull/9")

    def test_rerun_repairs_a_status_that_the_first_run_could_not_set(self) -> None:
        (self.state / "no-status").touch()
        first = self._run()
        self.assertEqual(first["statuses"], [])
        (self.state / "no-status").unlink()

        again = self._run()
        self._assert_skipped(again, "same-sha")
        self.assertEqual([(s["state"], s["sha"]) for s in again["statuses"]], [("success", self.head)])
        self.assertEqual(again["job_status"], "success")

    def test_same_commit_uses_the_current_threshold_and_job_setting(self) -> None:
        self._store_state(merge_risk=3, max_severity="medium", verdict="MERGE_WITH_CAUTION")
        for inputs, state, job in (
            ({}, "success", "success"),
            ({"fail_on_risk": "3"}, "failure", "failure"),
            ({"fail_on_risk": "3", "fail_job_on_risk": "false"}, "failure", "success"),
            ({"fail_on_risk": "9"}, "success", "success"),
            ({"fail_on_risk": "0"}, "failure", "failure"),
        ):
            with self.subTest(inputs=inputs):
                got = self._run(**inputs)
                self._assert_skipped(got, "same-sha")
                self.assertEqual(([s["state"] for s in got["statuses"]], got["job_status"]), ([state], job))

    def test_clean_skip_carries_the_verdict_to_the_new_head(self) -> None:
        self._run()
        new_head = self._push()
        got = self._run(skip_clean_rereview="true")
        self._assert_skipped(got, "clean-rereview")
        self.assertEqual(got["job_status"], "success")
        [status] = got["statuses"]
        self.assertEqual((status["state"], status["sha"]), ("success", new_head))
        self.assertEqual(
            status["description"],
            f"Carried over from {self.head[:7]}: Merge Risk 2/5 (Low) (MERGE_WITH_NOTES, max severity: low)",
        )
        # The review outputs stay empty, because this run produced no review.
        for name in ("merge-risk", "max-severity", "verdict", "review-url"):
            self.assertEqual(got["action_outputs"][name], "")

    def test_clean_skip_needs_a_risk_below_the_threshold(self) -> None:
        self._store_state(reviewed_sha=OTHER_SHA, merge_risk=2, max_severity="low")
        got = self._run(skip_clean_rereview="true", fail_on_risk="2")
        self._assert_reviewed(got, "quick-rereview")
        self.assertEqual([s["state"] for s in got["statuses"]], ["pending", "failure"])

    def test_clean_skip_needs_a_known_low_severity(self) -> None:
        for severity in (None, "severe"):
            with self.subTest(severity=severity):
                self._store_state(reviewed_sha=OTHER_SHA, max_severity=severity)
                self._assert_reviewed(self._run(skip_clean_rereview="true"), "quick-rereview")

    def test_state_without_a_readable_risk_gets_a_full_review(self) -> None:
        for sha in (self.head, OTHER_SHA):
            for risk in (None, "high", "5", True, 0, 6, 1.5):
                with self.subTest(sha=sha[:7], risk=risk):
                    self._store_state(reviewed_sha=sha, merge_risk=risk)
                    self._assert_reviewed(self._run(skip_clean_rereview="true"), "full-rereview")

    def test_force_rereview_runs_a_full_review_of_the_same_commit(self) -> None:
        for inputs in ({}, {"skip_clean_rereview": "true"}):
            with self.subTest(inputs=inputs):
                self._store_state()
                self._assert_reviewed(self._run(force_rereview="true", **inputs), "full-rereview")

    def test_force_rereview_beats_a_clean_skip_on_a_new_commit(self) -> None:
        self._store_state(reviewed_sha=OTHER_SHA)
        self._assert_reviewed(self._run(force_rereview="true", skip_clean_rereview="true"), "quick-rereview")

    def test_state_from_an_untrusted_author_gives_no_verdict(self) -> None:
        self._store([{**self._forged(), "user": {"login": "stranger", "type": "User"}}])
        self._assert_reviewed(self._run(), "initial")

    def _assert_full_reviews(self) -> None:
        """Check both skips: each one must turn into a full review that never reports the stored verdict."""
        for inputs in ({}, {"skip_clean_rereview": "true"}):
            with self.subTest(inputs=inputs):
                reviews = (self.state / "prior.json").read_text(encoding="utf-8")
                self._assert_reviewed(self._run(**inputs), "full-rereview")
                self._store(json.loads(reviews))

    def test_state_from_another_trusted_author_gives_no_verdict(self) -> None:
        member = {"user": {"login": "a-member", "type": "User"}, "author_association": "MEMBER"}
        for name, author in (("bot", {}), ("member", member)):
            for sha in (self.head, OTHER_SHA):
                with self.subTest(author=name, sha=sha[:7]):
                    self._store([{**self._forged(reviewed_sha=sha), **author}])
                    self._assert_full_reviews()

    def test_state_quoted_inside_bytemarks_own_review_gives_no_verdict(self) -> None:
        for sha in (self.head, OTHER_SHA):
            with self.subTest(sha=sha[:7]):
                quoted = stored_review(reviewed_sha=sha)
                quoted["body"] += "\nThe text above comes from the pull request.\n"
                self._store([quoted])
                self._assert_full_reviews()

    def test_a_newer_forged_state_does_not_hide_the_real_verdict(self) -> None:
        real = stored_review(reviewed_sha=self.head, merge_risk=5, max_severity="critical", verdict="BLOCK")
        quoted = stored_review(reviewed_sha=self.head)
        quoted["body"] += "\nThe text above comes from the pull request.\n"
        for name, forged in (("other bot", self._forged()), ("quoted", quoted)):
            with self.subTest(forged=name):
                self._store([real, forged])
                got = self._run()
                self._assert_skipped(got, "same-sha")
                self.assertEqual(([s["state"] for s in got["statuses"]], got["job_status"]), (["failure"], "failure"))

    def test_the_latest_own_review_wins(self) -> None:
        self._store([stored_review(reviewed_sha=self.head), stored_review(reviewed_sha=self.head, merge_risk=4)])
        got = self._run()
        self._assert_skipped(got, "same-sha")
        self.assertEqual([s["state"] for s in got["statuses"]], ["failure"])

    def test_a_failed_login_lookup_warns_once_and_reviews(self) -> None:
        self._store_state()
        self._set_login("")
        got = self._run()
        self._assert_reviewed(got, "full-rereview")
        self.assertEqual(got["log"].count("Could not confirm which earlier review"), 1)
        self.assertIn("HTTP 401: Bad credentials", got["log"])
        self.assertNotIn("ghs_default_github_token", got["log"])

    def test_a_review_without_a_readable_author_hides_older_verdicts(self) -> None:
        # The unreadable review can be ByteMark's own latest, so the older verdict may be out of date.
        for user in (None, {"type": "Bot"}):
            with self.subTest(user=user):
                self._store([stored_review(reviewed_sha=self.head), {**self._forged(), "user": user}])
                got = self._run()
                self._assert_reviewed(got, "full-rereview")
                self.assertEqual(got["log"].count("Could not confirm which earlier review"), 1)

    def test_a_changed_token_identity_causes_one_full_review(self) -> None:
        self._store([self._forged()])
        self._assert_reviewed(self._run(), "full-rereview")
        # The stub posts that review as BYTEMARK_LOGIN, so the next run finds its own verdict.
        self._assert_skipped(self._run(), "same-sha")

    def test_a_first_review_looks_up_no_login(self) -> None:
        comment = {"body": "Looks good.", "user": {"login": "a-member", "type": "User"}, "author_association": "MEMBER"}
        for reviews in ([], [comment]):
            with self.subTest(reviews=len(reviews)):
                self._store(reviews)
                got = self._run()
                self._assert_reviewed(got, "initial")
                self.assertFalse(got["login_lookups"])

    def test_the_state_of_an_older_release_still_counts(self) -> None:
        self._store_state("opencode-action", merge_risk=5)
        got = self._run()
        self._assert_skipped(got, "same-sha")
        self.assertEqual(got["job_status"], "failure")

    def test_a_draft_gets_no_status(self) -> None:
        self._store_state(merge_risk=5)
        got = self._run(draft=True)
        self._assert_skipped(got, "draft")
        self.assertEqual((got["statuses"], got["job_status"]), ([], "success"))

    def test_a_refused_status_warns_and_the_job_still_follows_the_risk(self) -> None:
        (self.state / "no-status").touch()
        for risk, job in ((5, "failure"), (1, "success")):
            with self.subTest(risk=risk):
                self._store_state(merge_risk=risk)
                got = self._run()
                self.assertEqual(got["job_status"], job)
                self.assertIn("Ensure the workflow has 'statuses: write' permission.", got["log"])

    def test_a_threshold_that_is_not_a_number_fails_the_job_and_reports_no_verdict(self) -> None:
        for sha, code in ((self.head, "same-sha"), (OTHER_SHA, "clean-rereview")):
            with self.subTest(code=code):
                self._store_state(reviewed_sha=sha)
                got = self._run(skip_clean_rereview="true", fail_on_risk="high")
                self._assert_skipped(got, code)
                self.assertEqual(([s["state"] for s in got["statuses"]], got["job_status"]), (["error"], "failure"))
                self.assertNotIn("Traceback", got["log"])

    def test_stored_text_is_printed_as_inert_text(self) -> None:
        self._store_state(
            reviewed_sha=OTHER_SHA + "\n::error::sha", verdict="`</b>@team\n::error::verdict\x1b[31m" + "x" * 200
        )
        got = self._run(skip_clean_rereview="true")
        self._assert_skipped(got, "clean-rereview")
        [status] = got["statuses"]
        self.assertTrue(status["description"].startswith("Carried over from an earlier commit: Merge Risk 1/5"))
        self.assertTrue(status["description"].isprintable())
        self.assertNotIn("::error::", got["log"])
        self.assertIn("- **Verdict:** `` `</b>@team ::error::verdict?[31m", got["summary"])

    def test_an_unknown_stored_severity_is_never_printed(self) -> None:
        self._store_state(max_severity="none\n::error::sev`</b>@team")
        got = self._run()
        self._assert_skipped(got, "same-sha")
        [status] = got["statuses"]
        self.assertIn("max severity: unknown", status["description"])
        self.assertIn("(max severity: `unknown`)", got["summary"])
        for text in (status["description"], got["summary"], got["log"]):
            self.assertNotIn("@team", text)


if __name__ == "__main__":
    unittest.main()
