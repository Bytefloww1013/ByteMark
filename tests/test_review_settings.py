"""Tests for issue #272: ByteMark warns about invalid review settings and routes nameless profiles by key."""

from __future__ import annotations

import io
import json
import os
import re
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from typing import Any

import yaml

from bytemark import post_review, route

REPO_ROOT = Path(__file__).resolve().parents[1]
SETTING_WARNING = "::warning::Input `"
SUMMARY_HEADING = "### ByteMark setting warnings"
# A name that tries to leave its code span, start a heading, add HTML and mention a user, and how it must look.
BAD_NAME = "`**x**\n# H <img src=x> @someone ``|y`"
BAD_SPAN = "``` `**x**?# H <img src=x> @someone ``|y` ```"
BUNDLED = ("architecture", "bug", "default", "docs", "feature", "performance", "refactor")


class TestReviewSettings(unittest.TestCase):
    """Run the route step as action.yml does and check its warnings, its outputs and the review event."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.repo = self.tmp / "repo"
        self.repo.mkdir()
        (self.tmp / "empty.json").write_text("[]", encoding="utf-8")

    def _commit_config(self, config: dict[str, Any]) -> str:
        """Commit a repo config and return the commit, for use as the pull request's base."""
        (self.repo / ".github").mkdir()
        (self.repo / ".github" / "bytemark.json").write_text(json.dumps(config), encoding="utf-8")
        git = ["git", "-c", "user.name=T", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"]
        for args in (["init", "-q", "-b", "main"], ["add", "."], ["commit", "-qm", "config"]):
            subprocess.run([*git, *args], cwd=self.repo, check=True, capture_output=True)
        done = subprocess.run(["git", "rev-parse", "HEAD"], cwd=self.repo, check=True, capture_output=True, text=True)
        return done.stdout.strip()

    def _route(self, *, base_sha: str = "", labels: tuple[str, ...] = ("bug",), **env: str) -> dict[str, Any]:
        """Run `route.main` and return the route, the step outputs, the setting warnings and the step summary."""
        event = {
            "action": "opened",
            "repository": {"full_name": "o/r"},
            "pull_request": {
                "number": 1,
                "title": "update",
                "author_association": "OWNER",
                "user": {"type": "User"},
                "labels": [{"name": label} for label in labels],
                "base": {"ref": "main", "sha": base_sha},
                "head": {"sha": "a" * 40, "repo": {"full_name": "o/r"}},
            },
        }
        event_file, out, summary = (self.tmp / name for name in ("event.json", "out.txt", "summary.md"))
        event_file.write_text(json.dumps(event), encoding="utf-8")
        out.write_text("", encoding="utf-8")
        summary.write_text("", encoding="utf-8")
        err = io.StringIO()
        with redirect_stderr(err):
            code = route.main({
                "PATH": os.environ.get("PATH", ""),
                "ACTION_PATH": str(REPO_ROOT),
                "GITHUB_EVENT_PATH": str(event_file),
                "GITHUB_OUTPUT": str(out),
                "GITHUB_STEP_SUMMARY": str(summary),
                "OA_LINKED_ISSUES_FILE": str(self.tmp / "empty.json"),
                "OA_PRIOR_REVIEWS_FILE": str(self.tmp / "empty.json"),
                "OPENCODE_API_KEY": "key",
                "REPO_ROOT": str(self.repo),
                "ROUTE_OUTPUT_FILE": str(self.tmp / "route.json"),
                "RUNNER_TEMP": str(self.tmp / "runner"),
                **env,
            })
        self.assertEqual(code, 0, err.getvalue())
        return {
            "route": json.loads((self.tmp / "route.json").read_text(encoding="utf-8")),
            "outputs": dict(line.partition("=")[::2] for line in out.read_text(encoding="utf-8").splitlines()),
            "warnings": [line for line in err.getvalue().splitlines() if line.startswith(SETTING_WARNING)],
            "log": err.getvalue(),
            "summary": summary.read_text(encoding="utf-8"),
        }

    def _assert_one_warning(self, got: dict[str, Any], *parts: str) -> None:
        """The log and the summary each hold the same single warning, and it has every part."""
        self.assertEqual(len(got["warnings"]), 1, got["log"])
        text = got["warnings"][0].removeprefix("::warning::")
        for part in (*parts, "next major release"):
            self.assertIn(part, text)
        self.assertEqual(got["summary"].count(SUMMARY_HEADING), 1)
        self.assertEqual(got["summary"].count(f"- {text}\n"), 1)

    def test_unknown_workflow_warns_and_routes_by_label(self) -> None:
        got = self._route(WORKFLOW_OVERRIDE="architectur")
        self._assert_one_warning(got, "`workflow`", "`architectur`", *(f"`{name}`" for name in BUNDLED), "labels")
        self.assertEqual(got["outputs"]["workflow"], "bug")

    def test_unknown_event_mode_warns_and_keeps_the_comment_event(self) -> None:
        got = self._route(REVIEW_EVENT_MODE="Auto")
        self._assert_one_warning(got, "`review-event-mode`", "`Auto`", "`auto`", "`comment`", "`approve-clean`",
                                 "uses `comment` instead", "never requests changes")
        mode = got["outputs"]["review-event-mode"]
        self.assertEqual(mode, "comment")
        self.assertEqual([post_review.determine_review_event(risk, 4, mode) for risk in range(1, 6)], ["COMMENT"] * 5)

    def test_fail_on_risk_outside_the_range_warns(self) -> None:
        for value, effect in (("6", "No Merge Risk"), ("0", "Every Merge Risk"), ("-1", "Every Merge Risk"),
                              ("high", "job fails"), ("4.5", "job fails"), (" ", "job fails")):
            with self.subTest(value=value):
                got = self._route(FAIL_ON_RISK=value)
                self._assert_one_warning(got, "`fail-on-risk`", value, "`1` to `5`", effect)
                self.assertEqual(got["outputs"]["workflow"], "bug")

    def test_each_invalid_setting_gets_its_own_warning(self) -> None:
        got = self._route(WORKFLOW_OVERRIDE="x", REVIEW_EVENT_MODE="y", FAIL_ON_RISK="9")
        self.assertEqual(len(got["warnings"]), 3, got["log"])
        self.assertEqual(got["summary"].count(SUMMARY_HEADING), 1)

    def test_valid_and_empty_settings_give_no_warning(self) -> None:
        cases = [({}, "bug", "auto"),
                 ({"WORKFLOW_OVERRIDE": "", "REVIEW_EVENT_MODE": "", "FAIL_ON_RISK": ""}, "bug", "auto")]
        cases += [({"WORKFLOW_OVERRIDE": name}, name, "auto") for name in BUNDLED]
        cases += [({"REVIEW_EVENT_MODE": mode}, "bug", mode) for mode in ("auto", "comment", "approve-clean")]
        cases += [({"FAIL_ON_RISK": str(risk)}, "bug", "auto") for risk in range(1, 6)]
        for env, workflow, mode in cases:
            with self.subTest(env=env):
                got = self._route(**env)
                self.assertEqual(got["warnings"], [], got["log"])
                self.assertNotIn(SUMMARY_HEADING, got["summary"])
                self.assertEqual(got["outputs"]["workflow"], workflow)
                self.assertEqual(got["outputs"]["review-event-mode"], mode)

    def test_a_value_cannot_add_a_command_or_markup(self) -> None:
        value = "x`\n::error::boom\r\n# Heading\n``<img src=x> [a](http://e.invalid) %0A::error::two\u202e"
        for name in ("WORKFLOW_OVERRIDE", "REVIEW_EVENT_MODE", "FAIL_ON_RISK"):
            with self.subTest(name=name):
                got = self._route(**{name: value})
                self.assertEqual(len(got["warnings"]), 1, got["log"])
                self.assertFalse([line for line in got["log"].splitlines() if line.startswith("::error::")])
                self.assertIn("%250A::error::two?", got["warnings"][0])
                items = [line for line in got["summary"].splitlines() if "boom" in line]
                self.assertEqual(len(items), 1, got["summary"])
                self.assertNotIn("\n# Heading", got["summary"])
                # The value's longest backtick run is 2, so only a fence of 3 keeps it inside one code span.
                start, inner, end = items[0].split("```")
                self.assertIn("<img src=x>", inner)
                self.assertNotIn("<img", start + end)

    def test_a_long_value_is_cut(self) -> None:
        got = self._route(WORKFLOW_OVERRIDE="w" * 5000)
        self.assertEqual(len(got["warnings"]), 1)
        self.assertLess(len(got["warnings"][0]), 1000)

    def test_a_warning_shows_the_exact_value(self) -> None:
        for value, span in ((" auto ", "`  auto  `"), (" auto", "` auto`"), ("auto ", "`auto `"), ("   ", "`   `"),
                            ("`x", "`` `x ``"), ("x`", "`` x` ``"), ("`**x**`", "`` `**x**` ``")):
            with self.subTest(value=value):
                got = self._route(REVIEW_EVENT_MODE=value)
                self._assert_one_warning(got, f"has the invalid value {span}. Allowed")

    def _render_header(self) -> str:
        """Render the review for the last route and return its workflow row."""
        result = {"merge_risk": 1, "max_severity": "none", "verdict": "SAFE_TO_MERGE", "findings": [],
                  "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True}}
        (self.tmp / "result.json").write_text(json.dumps(result), encoding="utf-8")
        (self.tmp / "body.md").write_text("Text.\n", encoding="utf-8")
        files = [str(self.tmp / name) for name in ("route.json", "result.json", "body.md")]
        rendered = post_review.render_review_markdown(*files, "opencode/x", env={})
        rows = [line for line in rendered.splitlines() if line.startswith("| **Workflow** |")]
        self.assertEqual(len(rows), 1)
        return rows[0]

    def test_repo_config_names_stay_inside_code_spans(self) -> None:
        long_name = "n" * 5000
        base = self._commit_config({"workflows": {
            BAD_NAME: {"labels": ["bad"], "priority": 200, "skills": [BAD_NAME], "agent": BAD_NAME,
                       "model_tier": BAD_NAME},
            long_name: {"labels": ["long"]},
        }})
        warned = self._route(base_sha=base, WORKFLOW_OVERRIDE="typo")
        self._assert_one_warning(warned, f"Allowed values: {BAD_SPAN}, `architecture`", f", `{'n' * 100}...`, ")

        got = self._route(base_sha=base, labels=("bad",), DEFAULT_MODEL="opencode-go/`<b>")
        lines = got["summary"].splitlines()
        self.assertIn(f"- **Workflow:** {BAD_SPAN} (matched: {BAD_SPAN})", lines)
        self.assertIn(f"- **Agent:** {BAD_SPAN}", lines)
        self.assertEqual([line.count(BAD_SPAN) for line in lines if line.startswith("- **Skills:**")], [1])
        tier = [line for line in lines if line.startswith("- **Model tier:**")]
        self.assertEqual(len(tier), 1)
        self.assertTrue(tier[0].startswith(f"- **Model tier:** {BAD_SPAN} (candidates: "), tier[0])
        self.assertIn("`` opencode-go/`<b> ``", tier[0])

        # The review replaces the line break with a space, and a table cell needs `|` escaped.
        cell = "``` `**x** # H <img src=x> @someone ``\\|y` ```"
        self.assertEqual(self._render_header(), f"| **Workflow** | {cell} (matched: {cell}) |")

    def test_normal_names_look_the_same_as_before(self) -> None:
        got = self._route(labels=("bug", "feature"), DEFAULT_MODEL="opencode-go/a#max",
                          DEFAULT_FALLBACK_MODEL="opencode-go/b", LAST_FALLBACK_MODEL="opencode-go/c")
        summary = got["summary"]
        self.assertIn("- **Workflow:** `bug` (matched: `bug`, `feature`)\n", summary)
        self.assertIn("- **Agent:** `bug-reviewer`\n", summary)
        self.assertIn("- **Skills:** `blast-radius`, `bug-design-review`, ", summary)
        self.assertIn("- **Model tier:** `default` (candidates: `opencode-go/a#max` -> `opencode-go/b` -> "
                      "`opencode-go/c`)\n", summary)
        self.assertEqual(self._render_header(), "| **Workflow** | `bug` (matched: `bug, feature`) |")

    def test_an_empty_name_does_not_open_the_next_code_span(self) -> None:
        # Two bare backticks for the empty name would pair with the fence of the name after it.
        bad = "zz`<h1>Injected</h1> @someone"
        base = self._commit_config({"workflows": {
            "": {"labels": ["x"], "priority": 200, "skills": ["", bad], "agent": "general-reviewer"},
            bad: {"labels": ["x"], "priority": 100},
        }})
        got = self._route(base_sha=base, labels=("x",), WORKFLOW_OVERRIDE="typo")
        lines = got["summary"].splitlines()
        shown = [line for line in lines if line.startswith(("- **Workflow:**", "- **Skills:**", "- Input `workflow`"))]
        self.assertEqual(len(shown), 3, got["summary"])
        for line in (*shown, self._render_header()):
            with self.subTest(line=line):
                self.assertIn(bad, line)
                # Remove the code spans as Markdown finds them: a run of backticks pairs with the next equal run.
                outside = re.sub(r"(?<!`)(`+)(?!`).*?(?<!`)\1(?!`)", "", line)
                self.assertNotRegex(outside, r"[`<@]")

    def test_a_repo_profile_with_no_name_routes_under_its_key(self) -> None:
        profiles: dict[str, Any] = {
            "security": {"labels": ["sec"], "priority": 200, "agent": "general-reviewer"},
            "keyed": {"name": "own-name", "labels": ["named"], "priority": 200},
            "bug": {"skills": ["bug-design-review"]},
        }
        cases = [("sec", "security"), ("named", "own-name"), ("bug", "bug")]
        for i, bad in enumerate((None, "", "   ", 123, True, [], ["x"])):
            profiles[f"key{i}"] = {"name": bad, "labels": [f"label{i}"], "priority": 200}
            cases.append((f"label{i}", f"key{i}"))
        base = self._commit_config({"workflows": profiles})
        for label, name in cases:
            with self.subTest(label=label):
                got = self._route(base_sha=base, labels=(label,))
                self.assertEqual(got["outputs"]["workflow"], name)
                self.assertEqual(got["route"]["matched_workflows"], [name])
        forced = self._route(base_sha=base, WORKFLOW_OVERRIDE="security")
        self.assertEqual(forced["outputs"]["workflow"], "security")
        self.assertEqual(forced["warnings"], [])
        self._assert_one_warning(self._route(base_sha=base, WORKFLOW_OVERRIDE="secrity"), "`secrity`", "`security`")

    def test_action_checks_the_inputs_in_the_route_step(self) -> None:
        steps = yaml.safe_load((REPO_ROOT / "action.yml").read_text(encoding="utf-8"))["runs"]["steps"]
        env = {step["id"]: step.get("env") or {} for step in steps if "id" in step}
        self.assertEqual(env["route"]["FAIL_ON_RISK"], "${{ inputs.fail-on-risk }}")
        self.assertEqual(env["route"]["REVIEW_EVENT_MODE"], "${{ inputs.review-event-mode }}")
        self.assertEqual(env["post"]["FAIL_ON_RISK"], "${{ inputs.fail-on-risk }}")
        self.assertEqual(env["post"]["REVIEW_EVENT_MODE"], "${{ steps.route.outputs.review-event-mode }}")


if __name__ == "__main__":
    unittest.main()
