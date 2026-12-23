"""Tests that a new review ends ByteMark's own earlier approval or change request, and nobody else's."""

from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from typing import Any

from bytemark import post_review
from tests.harness_stubs import write_exec

BOT = "github-actions[bot]"
TOKEN = "tok-value-for-tests-1234567890"
HEAD = "c" * 40
NEWER_HEAD = "d" * 40
APPROVE_CLEAN = "approve-clean"


def state_line(merge_risk: int = 4, *, name: str = "bytemark") -> str:
    """Return the hidden line that ends a ByteMark review, with the keys that every release has written."""
    state = {
        "version": 1,
        "reviewed_sha": "aaaa",
        "workflow": "feature",
        "matched_workflows": ["feature"],
        "door": "two-way-door",
        "review_mode": "initial",
        "model": "opencode/test",
        "merge_risk": merge_risk,
        "max_severity": "low",
        "verdict": "comment",
        "blast_radius_proven": True,
        "open_findings": [],
    }
    return f"<!-- {name}-state: {json.dumps(state, separators=(',', ':'))} -->"


STATE_LINE = state_line()

# A stand-in for the GitHub API that keeps its state in one JSON file. The status codes and response fields for
# posting, listing and dismissing follow what a workflow's GITHUB_TOKEN got from the live API.
FAKE_GH = """#!{python}
import json, re, sys
STORE = {store!r}
args = sys.argv[1:]
with open(STORE, encoding="utf-8") as fh:
    db = json.load(fh)

def finish(value, *more):
    with open(STORE, "w", encoding="utf-8") as fh:
        json.dump(db, fh)
    for item in (value, *more):
        sys.stdout.write(json.dumps(item))
    raise SystemExit(0)

def refuse(text):
    sys.stderr.write("gh: " + text + "\\n")
    raise SystemExit(1)

method = args[args.index("--method") + 1] if "--method" in args else "GET"
path = next(a for a in args if a.startswith("repos/"))
body = json.loads(sys.stdin.read()) if "--input" in args else None
dismissal = re.fullmatch(r"repos/o/r/pulls/9/reviews/(\\d+)/dismissals", path)
single = re.fullmatch(r"repos/o/r/pulls/9/reviews/(\\d+)", path)
if "/statuses/" in path:
    finish({{}})
if path == "repos/o/r/pulls/9":
    finish({{"head": {{"sha": db["head"]}}}})
if dismissal and method == "PUT":
    if db["deny_dismissal"]:
        refuse(db["deny_dismissal"])
    review = next(r for r in db["reviews"] if r["id"] == int(dismissal.group(1)))
    if db["dismissed_by_other_run"]:
        review["state"] = "DISMISSED"
        with open(STORE, "w", encoding="utf-8") as fh:
            json.dump(db, fh)
    if review["state"] not in ("APPROVED", "CHANGES_REQUESTED"):
        refuse("Validation Failed (HTTP 422)")
    review["state"] = "DISMISSED"
    db["messages"].append(body["message"])
    finish(review)
if single and method == "GET":
    finish(next(r for r in db["reviews"] if r["id"] == int(single.group(1))))
if path.split("?")[0] == "repos/o/r/pulls/9/reviews" and method == "GET":
    if db["deny_list"]:
        refuse("Server Error (HTTP 502)")
    if "--paginate" not in args:
        finish(db["reviews"][:1])
    finish(db["reviews"][:1], db["reviews"][1:])
if path == "repos/o/r/pulls/9/reviews" and method == "POST":
    if db["deny_post"] or body["event"] in db["deny_events"]:
        refuse(db["post_error"])
    states = {{"COMMENT": "COMMENTED", "APPROVE": "APPROVED", "REQUEST_CHANGES": "CHANGES_REQUESTED"}}
    review = {{"id": db["next_id"], "state": states[body["event"]], "body": body["body"],
              "commit_id": body["commit_id"],
              "user": {{"login": {bot!r}, "type": "Bot"}}}}
    review["html_url"] = "https://github.com/o/r/pull/9#pullrequestreview-" + str(review["id"])
    db["reviews"].append(review)
    db["next_id"] += 1
    if db["anonymous_response"]:
        finish({{"html_url": review["html_url"]}})
    finish(review)
refuse("Unexpected call: " + repr(args))
"""


def old_review(
    review_id: int,
    state: str,
    *,
    login: str = BOT,
    body: str = f"Old review\n\n{STATE_LINE}",
    commit_id: str = "b" * 40,
) -> dict[str, Any]:
    """Return a review as the GitHub reviews API lists it."""
    return {
        "id": review_id,
        "state": state,
        "body": body,
        "commit_id": commit_id,
        "user": {"login": login, "type": "Bot"},
        "html_url": f"https://github.com/o/r/pull/9#pullrequestreview-{review_id}",
    }


FORBIDDEN = "Resource not accessible by integration (HTTP 403)"


class TestReplacedDecisions(unittest.TestCase):
    """Post reviews through post_review.main against a stateful fake of the GitHub API."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.store = self.tmp / "github.json"
        self.seed()
        (self.tmp / "bin").mkdir()
        write_exec(self.tmp / "bin" / "gh", FAKE_GH.format(python=sys.executable, store=str(self.store), bot=BOT))

    def seed(self, *reviews: dict[str, Any], **changes: Any) -> None:
        db = {
            "reviews": list(reviews),
            "next_id": 100,
            "head": HEAD,
            "messages": [],
            "deny_dismissal": "",
            "dismissed_by_other_run": False,
            "post_error": "Unprocessable Entity (HTTP 422)",
            "deny_list": False,
            "deny_post": False,
            "deny_events": [],
            "anonymous_response": False,
        }
        self.store.write_text(json.dumps({**db, **changes}), encoding="utf-8")

    def github(self) -> dict[str, Any]:
        return json.loads(self.store.read_text(encoding="utf-8"))

    def states(self) -> dict[int, str]:
        return {review["id"]: review["state"] for review in self.github()["reviews"]}

    def post(self, merge_risk: int, mode: str = "auto") -> tuple[int, str]:
        """Post a review with the given Merge Risk. Return the exit code and the annotations."""
        route = {
            "repository": "o/r",
            "pr_number": 9,
            "head_sha": HEAD,
            "base_ref": "main",
            "primary_workflow": "feature",
            "matched_workflows": ["feature"],
            "door": "two-way-door",
            "review_mode": "initial",
        }
        result = {
            "merge_risk": merge_risk,
            "max_severity": "low",
            "verdict": "comment",
            "blast_radius": {"reach": "local", "proof_step": 1, "proven": True, "safety_fact": "ok"},
            "findings": [],
        }
        (self.tmp / "route.json").write_text(json.dumps(route), encoding="utf-8")
        (self.tmp / "result.json").write_text(json.dumps(result), encoding="utf-8")
        (self.tmp / "body.md").write_text("Review text.\n", encoding="utf-8")
        env = {
            "PATH": f"{self.tmp / 'bin'}:{os.environ.get('PATH', '')}",
            "GH_TOKEN": TOKEN,
            "RUNNER_TEMP": str(self.tmp),
            "ROUTE_FILE": str(self.tmp / "route.json"),
            "RESULT_FILE": str(self.tmp / "result.json"),
            "REVIEW_BODY_FILE": str(self.tmp / "body.md"),
            "REVIEW_EVENT_MODE": mode,
            "FAIL_JOB_ON_RISK": "false",
            "POST_INLINE_COMMENTS": "false",
        }
        stderr = io.StringIO()
        with redirect_stderr(stderr), redirect_stdout(io.StringIO()):
            code = post_review.main(env)
        return code, stderr.getvalue()

    def test_risk_4_then_1_ends_the_change_request(self) -> None:
        self.post(4)
        self.assertEqual(self.states(), {100: "CHANGES_REQUESTED"})
        code, log = self.post(1)
        self.assertEqual(code, 0)
        self.assertNotIn("::warning::", log)
        self.assertEqual(self.states(), {100: "DISMISSED", 101: "COMMENTED"})
        self.assertIn("https://github.com/o/r/pull/9#pullrequestreview-101", self.github()["messages"][0])

    def test_approve_clean_risk_1_then_3_ends_the_approval(self) -> None:
        self.post(1, APPROVE_CLEAN)
        self.assertEqual(self.states(), {100: "APPROVED"})
        self.post(3, APPROVE_CLEAN)
        self.assertEqual(self.states(), {100: "DISMISSED", 101: "COMMENTED"})

    def test_approval_and_change_request_replace_each_other(self) -> None:
        self.post(4, APPROVE_CLEAN)
        self.post(1, APPROVE_CLEAN)
        self.assertEqual(self.states(), {100: "DISMISSED", 101: "APPROVED"})
        self.post(4, APPROVE_CLEAN)
        self.assertEqual(self.states(), {100: "DISMISSED", 101: "DISMISSED", 102: "CHANGES_REQUESTED"})

    def test_same_decision_again_is_left_alone(self) -> None:
        self.post(4)
        self.post(5)
        self.assertEqual(self.states(), {100: "CHANGES_REQUESTED", 101: "CHANGES_REQUESTED"})

    def test_reviews_that_are_not_bytemarks_are_left_alone(self) -> None:
        self.seed(
            old_review(1, "CHANGES_REQUESTED", login="a-person", body="Please fix this."),
            old_review(2, "APPROVED", login="other-app[bot]"),
            old_review(3, "CHANGES_REQUESTED", login="a-person"),
            old_review(4, "CHANGES_REQUESTED", body="Another action that posts with the same token."),
            old_review(5, "APPROVED", body=f"Quoting ByteMark:\n{STATE_LINE}\nEnd of the quote."),
            {**old_review(6, "APPROVED"), "user": None},
            old_review(8, "APPROVED", body="<!-- bytemark-state: {not json} -->"),
            old_review(9, "APPROVED", body='<!-- bytemark-state: {"version":1,"reviewed_sha":"aaaa"} -->'),
            old_review(7, "CHANGES_REQUESTED"),
        )
        self.post(3)
        states = self.states()
        self.assertEqual(states.pop(7), "DISMISSED")
        self.assertEqual(states.pop(100), "COMMENTED")
        self.assertEqual(
            states,
            {
                1: "CHANGES_REQUESTED",
                2: "APPROVED",
                3: "CHANGES_REQUESTED",
                4: "CHANGES_REQUESTED",
                5: "APPROVED",
                6: "APPROVED",
                8: "APPROVED",
                9: "APPROVED",
            },
        )

    def test_review_with_the_first_releases_state_line_is_dismissed(self) -> None:
        self.seed(old_review(50, "CHANGES_REQUESTED", body=f"Old\n\n{state_line(name='opencode-action')}"))
        self.post(1)
        self.assertEqual(self.states(), {50: "DISMISSED", 100: "COMMENTED"})

    def test_only_reviews_older_than_the_posted_one_are_dismissed(self) -> None:
        self.seed(old_review(50, "CHANGES_REQUESTED"), old_review(150, "CHANGES_REQUESTED"))
        self.post(1)
        self.assertEqual(self.states(), {50: "DISMISSED", 150: "CHANGES_REQUESTED", 100: "COMMENTED"})

    def late_run(self, newer_state: str, newer_risk: int, late_risk: int, mode: str = "auto") -> dict[int, str]:
        """Post a late review of HEAD after ByteMark's review 60 of NEWER_HEAD. Return the final states."""
        body = f"Newer review\n\n{state_line(newer_risk)}"
        self.seed(
            old_review(50, "CHANGES_REQUESTED"),
            old_review(60, newer_state, body=body, commit_id=NEWER_HEAD),
            head=NEWER_HEAD,
        )
        code, log = self.post(late_risk, mode)
        self.assertEqual(code, 0)
        self.assertNotIn("::warning::", log)
        states = self.states()
        self.assertEqual(states.pop(50), "CHANGES_REQUESTED", "a late run must not dismiss an earlier review")
        self.assertEqual(states.pop(60), newer_state, "a late run must not dismiss the newer review")
        return states

    def test_late_decision_is_dismissed_when_the_newer_review_does_not_make_it(self) -> None:
        for newer_state, newer_risk, late_risk, mode in (
            ("COMMENTED", 1, 4, "auto"),
            ("CHANGES_REQUESTED", 4, 1, APPROVE_CLEAN),
            ("APPROVED", 1, 4, APPROVE_CLEAN),
            ("DISMISSED", 4, 4, "auto"),
        ):
            with self.subTest(newer_state=newer_state, late_risk=late_risk):
                self.assertEqual(self.late_run(newer_state, newer_risk, late_risk, mode), {100: "DISMISSED"})
                self.assertIn("https://github.com/o/r/pull/9#pullrequestreview-60", self.github()["messages"][0])

    def test_late_decision_stays_when_the_newer_review_makes_it_too(self) -> None:
        self.assertEqual(self.late_run("CHANGES_REQUESTED", 5, 4), {100: "CHANGES_REQUESTED"})
        self.assertEqual(self.late_run("APPROVED", 1, 2, APPROVE_CLEAN), {100: "APPROVED"})

    def test_late_decision_stays_when_github_rejected_the_same_event_on_the_newer_review(self) -> None:
        self.assertEqual(self.late_run("COMMENTED", 4, 4), {100: "CHANGES_REQUESTED"})

    def test_late_comment_changes_nothing(self) -> None:
        self.assertEqual(self.late_run("CHANGES_REQUESTED", 4, 1), {100: "COMMENTED"})

    def test_late_decision_stays_without_a_bytemark_review_of_the_newer_head(self) -> None:
        self.seed(
            old_review(50, "APPROVED"),
            old_review(60, "COMMENTED", login="a-person", commit_id=NEWER_HEAD),
            old_review(61, "COMMENTED", body="Another action.", commit_id=NEWER_HEAD),
            head=NEWER_HEAD,
        )
        self.post(4)
        self.assertEqual(
            self.states(), {50: "APPROVED", 60: "COMMENTED", 61: "COMMENTED", 100: "CHANGES_REQUESTED"}
        )

    def test_late_decision_follows_the_last_review_of_the_newer_head(self) -> None:
        self.seed(
            old_review(60, "CHANGES_REQUESTED", commit_id=NEWER_HEAD),
            old_review(61, "COMMENTED", body=state_line(1), commit_id=NEWER_HEAD),
            head=NEWER_HEAD,
        )
        self.post(4)
        self.assertEqual(self.states(), {60: "CHANGES_REQUESTED", 61: "COMMENTED", 100: "DISMISSED"})

    def test_rejected_event_posted_as_a_comment_keeps_the_same_decision(self) -> None:
        self.seed(old_review(50, "APPROVED"), old_review(51, "CHANGES_REQUESTED"), deny_events=["REQUEST_CHANGES"])
        self.post(4)
        self.assertEqual(self.states(), {50: "DISMISSED", 51: "CHANGES_REQUESTED", 100: "COMMENTED"})

    def test_failed_dismissal_warns_and_keeps_the_review(self) -> None:
        self.seed(old_review(50, "CHANGES_REQUESTED"), deny_dismissal=FORBIDDEN)
        code, log = self.post(1)
        self.assertEqual(code, 0)
        self.assertEqual(self.states(), {50: "CHANGES_REQUESTED", 100: "COMMENTED"})
        self.assertIn("::warning::", log)
        self.assertIn("HTTP 403", log)
        self.assertIn("pullrequestreview-50", log)

    def test_review_that_another_run_dismissed_first_gives_no_warning(self) -> None:
        self.seed(old_review(50, "CHANGES_REQUESTED"), dismissed_by_other_run=True)
        code, log = self.post(1)
        self.assertEqual(code, 0)
        self.assertEqual(self.states(), {50: "DISMISSED", 100: "COMMENTED"})
        self.assertNotIn("::warning::", log)

    def test_warnings_hide_the_token(self) -> None:
        # The padding puts the 160-character cut of the message inside the token.
        leak = "x" * 140 + f" {TOKEN} (HTTP 403)"
        for change in ({"deny_dismissal": leak}, {"deny_post": True, "post_error": leak}):
            with self.subTest(list(change)):
                self.seed(old_review(50, "CHANGES_REQUESTED"), **change)
                _, log = self.post(1)
                self.assertIn("::warning::", log)
                self.assertIn("xxx", log)
                self.assertNotIn(TOKEN[:6], log)

    def test_failed_list_or_unnamed_author_warns_and_dismisses_nothing(self) -> None:
        for change in ({"deny_list": True}, {"anonymous_response": True}):
            with self.subTest(change):
                self.seed(old_review(50, "CHANGES_REQUESTED"), **change)
                code, log = self.post(1)
                self.assertEqual(code, 0)
                self.assertEqual(self.states(), {50: "CHANGES_REQUESTED", 100: "COMMENTED"})
                self.assertIn("::warning::", log)

    def test_failed_post_dismisses_nothing(self) -> None:
        self.seed(old_review(50, "CHANGES_REQUESTED"), deny_post=True)
        code, _ = self.post(1)
        self.assertEqual(code, 1)
        self.assertEqual(self.states(), {50: "CHANGES_REQUESTED"})


if __name__ == "__main__":
    unittest.main()
