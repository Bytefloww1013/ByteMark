"""Tests for bytemark.route: ported Bash routing scenarios plus D6, D13, and interim docs trigger."""

from __future__ import annotations

import io
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from typing import Any
from unittest import mock

import yaml

from bytemark import route, scans
from tests.harness_stubs import write_exec

REPO_ROOT = Path(__file__).resolve().parent.parent


def _make_event(
    path: Path,
    title: str,
    labels: list[str] | None = None,
    *,
    draft: bool = False,
    fork: bool = False,
    assoc: str = "OWNER",
    sha: str = "aaaa1111",
    user_type: str = "User",
    additions: int = 40,
    deletions: int = 10,
    changed_files: int = 3,
) -> str:
    head_repo = "stranger/demo" if fork else "Bytefloww1013/demo"
    event = {
        "action": "opened",
        "repository": {"full_name": "Bytefloww1013/demo"},
        "pull_request": {
            "number": 42,
            "title": title,
            "draft": draft,
            "author_association": assoc,
            "additions": additions,
            "deletions": deletions,
            "changed_files": changed_files,
            "user": {"type": user_type},
            "labels": [{"name": lbl} for lbl in (labels or [])],
            "base": {"ref": "main"},
            "head": {"sha": sha, "repo": {"full_name": head_repo}},
        },
    }
    path.write_text(json.dumps(event), encoding="utf-8")
    return str(path)


class TestRoutingPortedScenarios(unittest.TestCase):
    """Core routing scenarios covering workflow matching, door labels, trust guards, and re-review modes."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.prior_file = self.tmp / "prior.json"
        self.issues_file = self.tmp / "issues.json"
        self.prior_file.write_text("[]", encoding="utf-8")
        self.issues_file.write_text("[]", encoding="utf-8")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _base_env(self, **extra: str) -> dict[str, str]:
        env = {
            "PATH": os.environ.get("PATH", ""),
            "OA_PRIOR_REVIEWS_FILE": str(self.prior_file),
            "OA_LINKED_ISSUES_FILE": str(self.issues_file),
            "RUNNER_TEMP": str(self.tmp / "runner"),
        }
        env.update(extra)
        return env

    def _run_cli(self, event: str, env: dict[str, str]) -> tuple[dict[str, str], dict[str, Any]]:
        """Run the route CLI and return its step outputs and the route.json it wrote."""
        gh_out = self.tmp / "gh-out.txt"
        route_file = self.tmp / "route.json"
        gh_out.write_text("", encoding="utf-8")
        cli_env = {
            **env,
            "GITHUB_EVENT_PATH": event,
            "ACTION_PATH": str(REPO_ROOT),
            "REPO_ROOT": str(self.tmp),
            "ROUTE_OUTPUT_FILE": str(route_file),
            "GITHUB_OUTPUT": str(gh_out),
        }
        self.assertEqual(route.main(cli_env), 0)
        outputs = dict(line.split("=", 1) for line in gh_out.read_text(encoding="utf-8").splitlines())
        return outputs, json.loads(route_file.read_text(encoding="utf-8"))

    def test_01_docs_issue_label_routes_to_docs_light(self) -> None:
        ev = _make_event(self.tmp / "ev-docs.json", "update readme")
        self.issues_file.write_text(
            json.dumps([{"number": 10, "title": "Update setup guide", "labels": ["docs"]}]),
            encoding="utf-8",
        )
        out = route.route_pr(
            ev,
            str(REPO_ROOT),
            str(self.tmp),
            env=self._base_env(ANTHROPIC_API_KEY="test-key", OPENCODE_API_KEY="oc-key"),
        )
        self.assertFalse(out["skip"])
        self.assertEqual(out["primary_workflow"], "docs")
        self.assertEqual(out["agent"], "docs-reviewer")
        self.assertEqual(out["model_tier"], "light")
        self.assertNotIn("architecture-review", out["skills"])
        self.assertIn("docs-drift-review", out["skills"])
        self.assertIn("merge-risk", out["skills"])

    def test_02_one_way_door_feature_overlays_architecture_critical(self) -> None:
        ev = _make_event(self.tmp / "ev-owd.json", "feat(db): new ledger table")
        self.issues_file.write_text(
            json.dumps([{"number": 11, "title": "Ledger schema", "labels": ["feature", "one-way-door"]}]),
            encoding="utf-8",
        )
        out = route.route_pr(
            ev,
            str(REPO_ROOT),
            str(self.tmp),
            env=self._base_env(ANTHROPIC_API_KEY="test-key", OPENCODE_API_KEY="oc-key"),
        )
        self.assertEqual(out["door"], "one-way-door")
        self.assertEqual(out["primary_workflow"], "architecture")
        self.assertEqual(out["model_tier"], "critical")
        self.assertIn("architecture-review", out["skills"])
        self.assertIn("feature-review", out["skills"])
        self.assertIn("blast-radius", out["skills"])

    def test_03_two_way_door_bug_and_variant_fallback_chain(self) -> None:
        ev = _make_event(self.tmp / "ev-twd.json", "fix: handle empty input")
        self.issues_file.write_text(
            json.dumps([{"number": 12, "title": "Fix parser crash", "labels": ["bug", "two-way-door"]}]),
            encoding="utf-8",
        )
        out = route.route_pr(
            ev,
            str(REPO_ROOT),
            str(self.tmp),
            env=self._base_env(OPENCODE_API_KEY="oc-key"),
        )
        self.assertEqual(out["door"], "two-way-door")
        self.assertEqual(out["primary_workflow"], "bug")
        self.assertEqual(out["agent"], "bug-reviewer")
        self.assertEqual(out["model_tier"], "default")
        self.assertEqual(out["model_chain"][0], "opencode-go/deepseek-v4.1-flash#max")
        self.assertEqual(
            out["model_chain"],
            [
                "opencode-go/deepseek-v4.1-flash#max",
                "opencode/deepseek-v4.1-flash-free#max",
            ],
        )

    def test_03b_critical_fallback_chain_deduplicates_shared_default_fallback(self) -> None:
        ev = _make_event(self.tmp / "ev-critical-dedup.json", "feat(db): new ledger table")
        self.issues_file.write_text(
            json.dumps([{"number": 13, "title": "Ledger schema", "labels": ["feature", "one-way-door"]}]),
            encoding="utf-8",
        )
        out = route.route_pr(
            ev,
            str(REPO_ROOT),
            str(self.tmp),
            env=self._base_env(OPENCODE_API_KEY="oc-key"),
        )
        self.assertEqual(out["model_tier"], "critical")
        self.assertEqual(
            out["model_chain"],
            [
                "opencode-go/deepseek-v4.1-flash#max",
                "opencode/deepseek-v4.1-flash-free#max",
            ],
        )

    def test_03c_default_chains_use_the_defaults_in_action_yml(self) -> None:
        inputs = yaml.safe_load((REPO_ROOT / "action.yml").read_text(encoding="utf-8"))["inputs"]
        defaults = {name: spec["default"] for name, spec in inputs.items() if name.endswith("-model")}
        tiers = {
            "critical": (["feature", "one-way-door"], ["critical", "critical-fallback", "default-fallback", "last-fallback"]),
            "default": (["bug", "two-way-door"], ["default", "default-fallback", "last-fallback"]),
            "light": (["docs"], ["light", "default-fallback", "default", "last-fallback"]),
        }
        # An empty last fallback means OpenCode's free model in OpenCode and no model in the harness (#246).
        self.assertEqual(defaults["last-fallback-model"], "")
        free = "opencode/deepseek-v4.1-flash-free#max"
        # Some defaults name the same model, and the chain keeps one copy. A default fallback of
        # its own shows the light model and the critical fallback too.
        for engine, last, fallback in (
            ("opencode", None, None),
            ("opencode", None, "opencode-go/glm-5.3#max"),
            ("opencode", "opencode/gpt-5#high", None),
            ("harness", None, None),
            ("harness", None, "opencode-go/glm-5.3#max"),
            ("harness", free, None),
        ):
            overrides = {"ENGINE": engine}
            models = {**defaults, "last-fallback-model": last or (free if engine == "opencode" else "")}
            if fallback:
                overrides["DEFAULT_FALLBACK_MODEL"] = models["default-fallback-model"] = fallback
            if last:
                overrides["LAST_FALLBACK_MODEL"] = last
            for tier, (labels, names) in tiers.items():
                with self.subTest(tier=tier, engine=engine, last=last, fallback=fallback):
                    ev = _make_event(self.tmp / f"ev-{tier}.json", "update")
                    self.issues_file.write_text(
                        json.dumps([{"number": 14, "title": "Defaults", "labels": labels}]), encoding="utf-8"
                    )
                    out = route.route_pr(
                        ev,
                        str(REPO_ROOT),
                        str(self.tmp),
                        env=self._base_env(ANTHROPIC_API_KEY="test-key", OPENCODE_API_KEY="oc-key", **overrides),
                    )
                    self.assertEqual(out["model_tier"], tier)
                    self.assertEqual(
                        out["model_chain"],
                        [model for model in dict.fromkeys(models[f"{name}-model"] for name in names) if model],
                    )

    def test_04_title_fallbacks_perf_refactor_and_default(self) -> None:
        env = self._base_env(OPENCODE_API_KEY="oc-key")
        out_perf = route.route_pr(
            _make_event(self.tmp / "ev-perf.json", "perf(cache): avoid quadratic scan"),
            str(REPO_ROOT),
            str(self.tmp),
            env=env,
        )
        self.assertEqual(out_perf["primary_workflow"], "performance")

        out_ref = route.route_pr(
            _make_event(self.tmp / "ev-ref.json", "refactor: simplify token parser"),
            str(REPO_ROOT),
            str(self.tmp),
            env=env,
        )
        self.assertEqual(out_ref["primary_workflow"], "refactor")

        out_def = route.route_pr(
            _make_event(self.tmp / "ev-def.json", "chore: bump action versions"),
            str(REPO_ROOT),
            str(self.tmp),
            env=env,
        )
        self.assertEqual(out_def["primary_workflow"], "default")

    def test_05_every_skip_cause_sets_its_skip_code_and_no_review_mode(self) -> None:
        env = self._base_env(OPENCODE_API_KEY="oc-key")
        low_risk_state = json.dumps(
            [
                'Review body\n<!-- bytemark-state: {"reviewed_sha":"aaaa1111","merge_risk":1,'
                '"max_severity":"none","open_findings":[]} -->'
            ]
        )
        # (code, event arguments, prior reviews, extra env, exact skip-reason)
        cases: list[tuple[str, dict[str, Any], str, dict[str, str], str]] = [
            ("draft", {"draft": True}, "[]", {}, "draft PR"),
            (
                "fork",
                {"fork": True, "assoc": "NONE"},
                "[]",
                {},
                "PR from a fork: GitHub Actions withholds secrets and untrusted fork code is not executed",
            ),
            ("bot", {"user_type": "Bot"}, "[]", {}, "PR opened by a bot"),
            ("untrusted-author", {"assoc": "NONE"}, "[]", {}, "author association NONE is not trusted"),
            ("same-sha", {"sha": "aaaa1111"}, low_risk_state, {}, "HEAD aaaa111 was already reviewed"),
            (
                "clean-rereview",
                {"sha": "bbbb2222"},
                low_risk_state,
                {"SKIP_CLEAN_REREVIEW": "true"},
                "prior review was low risk and skip-clean-rereview is enabled",
            ),
        ]
        seen_codes: set[str] = set()
        for code, event_args, prior, extra_env, reason in cases:
            with self.subTest(code=code):
                self.prior_file.write_text(prior, encoding="utf-8")
                ev = _make_event(self.tmp / f"ev-{code}.json", "feat: api change", ["feature"], **event_args)
                outputs, data = self._run_cli(ev, {**env, **extra_env})
                self.assertEqual(outputs["skip"], "true")
                self.assertEqual(outputs["skip-code"], code)
                self.assertEqual(outputs["skip-reason"], reason)
                self.assertEqual(outputs["review-mode"], "")
                self.assertTrue(data["skip"])
                self.assertEqual(data["skip_code"], code)
                self.assertEqual(data["review_mode"], "")
                seen_codes.add(outputs["skip-code"])
                # Without its entry in SKIP_CODES, the same skip stops the route step.
                with mock.patch.object(route, "SKIP_CODES", route.SKIP_CODES - {code}):
                    with self.assertRaises(KeyError):
                        self._run_cli(ev, {**env, **extra_env})
        # A code in SKIP_CODES that no skip path produces fails here.
        self.assertEqual(seen_codes, route.SKIP_CODES)

    def test_06_rereview_modes(self) -> None:
        env = self._base_env(OPENCODE_API_KEY="oc-key")
        ev_re = _make_event(self.tmp / "ev-re.json", "feat: api change", ["feature"], sha="bbbb2222")

        # Risk 4 -> full-rereview
        self.prior_file.write_text(
            json.dumps(
                [
                    'Review body\n<!-- bytemark-state: {"reviewed_sha":"aaaa1111","merge_risk":4,'
                    '"max_severity":"high","open_findings":[{"id":"F1","severity":"high",'
                    '"file":"src/a.ts","line":10,"title":"bug"}]} -->'
                ]
            ),
            encoding="utf-8",
        )
        out = route.route_pr(ev_re, str(REPO_ROOT), str(self.tmp), env=env)
        self.assertEqual(out["review_mode"], "full-rereview")

        # Legacy opencode-action-state risk 3 -> delta-rereview
        self.prior_file.write_text(
            json.dumps(
                [
                    'Review body\n<!-- opencode-action-state: {"reviewed_sha":"aaaa1111","merge_risk":3,'
                    '"max_severity":"medium","open_findings":[]} -->'
                ]
            ),
            encoding="utf-8",
        )
        out = route.route_pr(ev_re, str(REPO_ROOT), str(self.tmp), env=env)
        self.assertEqual(out["review_mode"], "delta-rereview")

        # Risk 1 -> quick-rereview and light downgrade
        self.prior_file.write_text(
            json.dumps(
                [
                    'Review body\n<!-- bytemark-state: {"reviewed_sha":"aaaa1111","merge_risk":1,'
                    '"max_severity":"none","open_findings":[]} -->'
                ]
            ),
            encoding="utf-8",
        )
        outputs, data = self._run_cli(ev_re, env)
        self.assertEqual(outputs["skip"], "false")
        self.assertEqual(outputs["skip-code"], "")
        self.assertEqual(outputs["review-mode"], "quick-rereview")
        self.assertEqual(outputs["model-tier"], "light")
        self.assertEqual(data["review_mode"], "quick-rereview")
        self.assertEqual(data["skip_code"], "")


class TestSkipCodeContract(unittest.TestCase):
    """action.yml lists the codes in route.SKIP_CODES, which route.py checks on every skip."""

    # The review-mode value that v2 set for each skip code. v3.0.0 removed these values, and the README maps them.
    # A code added after v2 had no such value, so it does not belong here.
    V2_REVIEW_MODE_BY_SKIP_CODE = {
        "draft": "skip",
        "fork": "skip",
        "bot": "skip",
        "untrusted-author": "skip",
        "same-sha": "skip-same-sha",
        "clean-rereview": "skip-clean",
    }

    @staticmethod
    def _action_output(name: str) -> str:
        """The action.yml text of one output, up to the next output."""
        outputs = (REPO_ROOT / "action.yml").read_text(encoding="utf-8").split("\noutputs:\n", 1)[1]
        return re.split(r"\n  [a-z]", outputs.split(f"  {name}:\n", 1)[1], maxsplit=1)[0]

    @staticmethod
    def _quoted(text: str) -> set[str]:
        return set(re.findall(r'"([^"\s]+)"', text))

    def test_action_yml_lists_every_skip_code(self) -> None:
        self.assertEqual(self._quoted(self._action_output("skip-code")) - {"false"}, route.SKIP_CODES)

    def test_action_yml_lists_only_the_active_review_modes(self) -> None:
        review_mode = self._action_output("review-mode")
        active_modes = {"initial", "full-rereview", "delta-rereview", "quick-rereview"}
        self.assertEqual(self._quoted(review_mode) - {"true"}, active_modes)
        self.assertIn('Empty when skipped is "true".', review_mode)

    def test_v2_review_mode_map_holds_only_skip_codes(self) -> None:
        self.assertLessEqual(set(self.V2_REVIEW_MODE_BY_SKIP_CODE), route.SKIP_CODES)

    def test_readme_maps_each_v2_review_mode_to_its_skip_code(self) -> None:
        readme = (REPO_ROOT / "README.md").read_text(encoding="utf-8")
        _, found, rest = readme.partition("\n| v2 `review-mode` value |")
        self.assertTrue(found, "the README has no upgrade table for the removed review-mode values")
        # The first two lines are the rest of the header row and the separator row.
        rows = [line.split("|") for line in rest.split("\n\n", 1)[0].splitlines()[2:]]
        mapping = {row[3].strip().strip("`"): row[1].strip().strip("`") for row in rows}
        self.assertEqual(len(rows), len(mapping), "a skip code appears in more than one README row")
        self.assertEqual(mapping, self.V2_REVIEW_MODE_BY_SKIP_CODE)


class TestRoutingFixesAndEdgeCases(unittest.TestCase):
    """Behavior tests for D6, D13, interim docs trigger, and additional routing flags."""

    def test_d6_prior_bodies_over_128kb_stream_without_argv_limit(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "bin"
            bin_dir.mkdir()
            # Stub gh emits three 60 KB trusted review bodies (>180 KB total > 128 KiB MAX_ARG_STRLEN).
            write_exec(
                bin_dir / "gh",
                """#!/usr/bin/env python3
import json, sys
pad = "z" * 60000
reviews = [
    {"body": pad, "user": {"type": "Bot"}, "author_association": "NONE"},
    {"body": pad, "user": {"type": "User"}, "author_association": "OWNER"},
    {
        "body": pad + '\\n<!-- bytemark-state: {"reviewed_sha":"abc123","merge_risk":2,"max_severity":"low"} -->',
        "user": {"type": "Bot"},
        "author_association": "NONE",
    },
]
print(json.dumps(reviews))
""",
            )
            env = {"PATH": f"{bin_dir}:{os.environ.get('PATH', '')}", "GH_TOKEN": "tok", "RUNNER_TEMP": td}
            bodies = route.fetch_prior_bodies("o/r", 1, env=env)
            self.assertEqual(len(bodies), 3)
            self.assertGreater(sum(len(b) for b in bodies), 180000)
            state = route.extract_prior_state(bodies)
            self.assertIsNotNone(state)
            assert state is not None
            self.assertEqual(state["reviewed_sha"], "abc123")
            self.assertEqual(state["merge_risk"], 2)

    def test_d6_gh_failure_warns_and_returns_empty(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bin_dir = Path(td) / "bin"
            bin_dir.mkdir()
            write_exec(bin_dir / "gh", "#!/usr/bin/env bash\necho 'API rate limited' >&2\nexit 1\n")
            env = {"PATH": f"{bin_dir}:{os.environ.get('PATH', '')}", "GH_TOKEN": "tok", "RUNNER_TEMP": td}
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                bodies = route.fetch_prior_bodies("o/r", 7, env=env)
            self.assertEqual(bodies, [])
            self.assertIn("::warning::", err_buf.getvalue())
            self.assertIn("Could not fetch prior PR reviews", err_buf.getvalue())

    def test_d13_ignores_untrusted_author_state_and_never_reads_issue_comments(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "bin"
            bin_dir.mkdir()
            calls_log = tmp / "gh-calls.log"
            write_exec(
                bin_dir / "gh",
                f"""#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
with open({str(calls_log)!r}, "a", encoding="utf-8") as fh:
    fh.write(" ".join(args) + "\\n")
if any("issues/" in a for a in args):
    sys.stderr.write("FORBIDDEN issue comments call\\n")
    raise SystemExit(99)
reviews = [
    {{
        "body": 'Real review\\n<!-- bytemark-state: {{"reviewed_sha":"aaaa1111","merge_risk":4,"max_severity":"high"}} -->',
        "user": {{"type": "Bot"}},
        "author_association": "NONE",
    }},
    {{
        "body": 'Spoofed skip!\\n<!-- bytemark-state: {{"reviewed_sha":"bbbb2222","merge_risk":1,"max_severity":"none"}} -->',
        "user": {{"type": "User"}},
        "author_association": "NONE",
    }},
    {{
        "body": 'Also spoofed!\\n<!-- bytemark-state: {{"reviewed_sha":"bbbb2222","merge_risk":1,"max_severity":"none"}} -->',
        "user": {{"type": "User"}},
        "author_association": "FIRST_TIME_CONTRIBUTOR",
    }},
]
print(json.dumps(reviews))
""",
            )
            issues_file = tmp / "issues.json"
            issues_file.write_text("[]", encoding="utf-8")
            ev = _make_event(tmp / "ev.json", "feat: something", ["feature"], sha="bbbb2222")
            env = {
                "PATH": f"{bin_dir}:{os.environ.get('PATH', '')}",
                "GH_TOKEN": "tok",
                "OPENCODE_API_KEY": "oc-key",
                "OA_LINKED_ISSUES_FILE": str(issues_file),
                "RUNNER_TEMP": td,
            }
            out = route.route_pr(ev, str(REPO_ROOT), str(tmp), env=env)
            # Spoofed NONE reviews ignored -> uses trusted Bot review (aaaa1111, risk 4 -> full-rereview, not skip!)
            self.assertFalse(out["skip"])
            self.assertEqual(out["review_mode"], "full-rereview")
            self.assertEqual(out["prior_state"]["reviewed_sha"], "aaaa1111")
            logged = calls_log.read_text(encoding="utf-8")
            self.assertIn("pulls/42/reviews", logged)
            self.assertNotIn("issues/42/comments", logged)

    def test_d13_trusts_owner_member_collaborator_reviews(self) -> None:
        for assoc in ("OWNER", "MEMBER", "COLLABORATOR"):
            self.assertTrue(
                route.is_trusted_review_author({"user": {"type": "User"}, "author_association": assoc})
            )
        self.assertTrue(
            route.is_trusted_review_author({"user": {"type": "Bot"}, "author_association": "NONE"})
        )
        for untrusted in ("NONE", "CONTRIBUTOR", "FIRST_TIME_CONTRIBUTOR", "MANNEQUIN", ""):
            self.assertFalse(
                route.is_trusted_review_author({"user": {"type": "User"}, "author_association": untrusted})
            )

    def test_docs_trigger_exact_broad_idempotent_and_d9_failure(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            (repo / "src").mkdir(parents=True)
            (repo / "docs").mkdir(parents=True)
            subprocess.run(["git", "-C", str(repo), "init", "-q", "-b", "main"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "t@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "T"], check=True)
            (repo / "src" / "app.ts").write_text("export const x = 1;\n", encoding="utf-8")
            (repo / "docs" / "guide.md").write_text("See `src/app.ts`.\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "init"], check=True)
            base_sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
            subprocess.run(
                ["git", "-C", str(repo), "update-ref", "refs/remotes/origin/main", base_sha], check=True
            )
            subprocess.run(["git", "-C", str(repo), "checkout", "-q", "-b", "feat"], check=True)
            (repo / "src" / "app.ts").write_text("export const x = 2;\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "commit", "-qam", "feat: bump x"], check=True)
            head_sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()

            scans_dir = tmp / "scans"
            hits = route.docs_trigger(str(REPO_ROOT), str(repo), "main", head_sha, str(scans_dir))
            self.assertEqual(hits, 1)
            status_file = scans_dir / "docs-drift-review" / "docs-manifest" / "status.json"
            self.assertTrue(status_file.is_file())

            # D9: a crashing docs-manifest scan warns and adds docs-drift-review so the failure appears in the review
            fake_action = tmp / "fake-action"
            scan_py = fake_action / "skills" / "docs-drift-review" / "scans" / "docs-manifest.py"
            scan_py.parent.mkdir(parents=True)
            scan_py.write_text("import sys\nsys.stderr.write('boom\\n')\nraise SystemExit(1)\n", encoding="utf-8")
            # Copy workflows so route_pr can load them
            wf_dir = fake_action / "workflows"
            wf_dir.mkdir(parents=True)
            for wf in (REPO_ROOT / "workflows").glob("*.json"):
                (wf_dir / wf.name).write_text(wf.read_text(encoding="utf-8"), encoding="utf-8")

            prior_file = tmp / "prior.json"
            issues_file = tmp / "issues.json"
            prior_file.write_text("[]", encoding="utf-8")
            issues_file.write_text("[]", encoding="utf-8")
            ev = _make_event(tmp / "ev.json", "feat: touch code", ["feature"], sha=head_sha)
            d9_scans_dir = tmp / "d9-scans"
            env = {
                "PATH": os.environ.get("PATH", ""),
                "OA_PRIOR_REVIEWS_FILE": str(prior_file),
                "OA_LINKED_ISSUES_FILE": str(issues_file),
                "OPENCODE_API_KEY": "oc-key",
                "SCANS_DIR": str(d9_scans_dir),
            }
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                out = route.route_pr(ev, str(fake_action), str(repo), env=env)
            self.assertIn("docs-drift-review", out["skills"])
            self.assertEqual(out["scans_dir"], str(d9_scans_dir))
            self.assertIn("::warning::", err_buf.getvalue())
            st = json.loads((d9_scans_dir / "docs-drift-review" / "docs-manifest" / "status.json").read_text())
            self.assertEqual(st["outcome"], "failed")

    def test_route_survives_docs_scan_io_error_and_adds_docs_skill(self) -> None:
        """Codex F2: I/O error in docs scan bookkeeping warns, adds docs-drift-review, and still returns route."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            subprocess.run(["git", "-C", str(repo), "init", "-q", "-b", "main"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "t@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)
            (repo / "src").mkdir()
            (repo / "src" / "app.ts").write_text("export const x = 1;\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "init"], check=True)
            base_sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
            subprocess.run(["git", "-C", str(repo), "update-ref", "refs/remotes/origin/main", base_sha], check=True)
            subprocess.run(["git", "-C", str(repo), "checkout", "-q", "-b", "feat"], check=True)
            (repo / "src" / "app.ts").write_text("export const x = 2;\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "commit", "-qam", "feat: edit"], check=True)
            head_sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()

            prior_file = tmp / "prior.json"
            issues_file = tmp / "issues.json"
            prior_file.write_text("[]", encoding="utf-8")
            issues_file.write_text("[]", encoding="utf-8")
            ev = _make_event(tmp / "ev.json", "feat: edit app", ["feature"], sha=head_sha)

            # Point SCANS_DIR at a regular file so mkdir inside run_scan fails with OSError.
            blocking_file = tmp / "not-a-dir"
            blocking_file.write_text("blocker\n", encoding="utf-8")
            env = {
                "PATH": os.environ.get("PATH", ""),
                "OA_PRIOR_REVIEWS_FILE": str(prior_file),
                "OA_LINKED_ISSUES_FILE": str(issues_file),
                "OPENCODE_API_KEY": "oc-key",
                "SCANS_DIR": str(blocking_file),
            }
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                out = route.route_pr(ev, str(REPO_ROOT), str(repo), env=env)
            self.assertFalse(out["skip"])
            self.assertIn("docs-drift-review", out["skills"])
            self.assertIn("::warning::", err_buf.getvalue())

    def test_route_scopes_scan_cache_per_invocation_and_base(self) -> None:
        """Codex F4: two route calls with same HEAD and RUNNER_TEMP but different bases do not share cache."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            subprocess.run(["git", "-C", str(repo), "init", "-q", "-b", "main"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "t@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)
            (repo / "src").mkdir()
            (repo / "docs").mkdir()
            (repo / "src" / "app.ts").write_text("export const x = 1;\n", encoding="utf-8")
            (repo / "src" / "other.ts").write_text("export const y = 1;\n", encoding="utf-8")
            (repo / "docs" / "guide.md").write_text("See `src/app.ts`.\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "c1"], check=True)
            c1 = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
            subprocess.run(["git", "-C", str(repo), "update-ref", "refs/remotes/origin/base-a", c1], check=True)

            (repo / "src" / "app.ts").write_text("export const x = 2;\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "commit", "-qam", "c2"], check=True)
            c2 = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
            subprocess.run(["git", "-C", str(repo), "update-ref", "refs/remotes/origin/base-b", c2], check=True)

            (repo / "src" / "other.ts").write_text("export const y = 2;\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "commit", "-qam", "c3"], check=True)
            head_sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()

            prior_file = tmp / "prior.json"
            issues_file = tmp / "issues.json"
            prior_file.write_text("[]", encoding="utf-8")
            issues_file.write_text("[]", encoding="utf-8")
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            def write_ev(name: str, base_ref: str) -> str:
                p = tmp / name
                data = json.loads(Path(_make_event(p, "feat: change", ["feature"], sha=head_sha)).read_text("utf-8"))
                data["pull_request"]["base"]["ref"] = base_ref
                p.write_text(json.dumps(data), encoding="utf-8")
                return str(p)

            base_env = {
                "PATH": os.environ.get("PATH", ""),
                "OA_PRIOR_REVIEWS_FILE": str(prior_file),
                "OA_LINKED_ISSUES_FILE": str(issues_file),
                "OPENCODE_API_KEY": "oc-key",
                "RUNNER_TEMP": str(runner_temp),
            }

            # First call: base-a..HEAD includes src/app.ts -> docs-drift-review added
            out_a = route.route_pr(write_ev("ev-a.json", "base-a"), str(REPO_ROOT), str(repo), env=base_env)
            self.assertIn("docs-drift-review", out_a["skills"])

            # Second call: same HEAD and RUNNER_TEMP, base-b..HEAD only touched src/other.ts -> NO docs-drift-review
            out_b = route.route_pr(write_ev("ev-b.json", "base-b"), str(REPO_ROOT), str(repo), env=base_env)
            self.assertNotIn("docs-drift-review", out_b["skills"])
            self.assertNotEqual(out_a["scans_dir"], out_b["scans_dir"])

    def test_route_temp_alloc_failure_leaves_scans_dir_unset_and_skips_shared_cache(self) -> None:
        """Codex F4: temp-dir allocation failure leaves scans_dir unset instead of reusing a shared cache."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            subprocess.run(["git", "-C", str(repo), "init", "-q", "-b", "main"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "t@example.com"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)
            (repo / "src").mkdir()
            (repo / "docs").mkdir()
            (repo / "src" / "app.ts").write_text("export const x = 1;\n", encoding="utf-8")
            (repo / "docs" / "guide.md").write_text("See `src/app.ts`.\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "init"], check=True)
            base_sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
            subprocess.run(["git", "-C", str(repo), "update-ref", "refs/remotes/origin/main", base_sha], check=True)
            subprocess.run(["git", "-C", str(repo), "checkout", "-q", "-b", "feat"], check=True)
            (repo / "src" / "app.ts").write_text("export const x = 2;\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "commit", "-qam", "feat: edit app"], check=True)
            head_sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()

            runner_temp = tmp / "runner-temp"
            stale_dir = runner_temp / "bytemark-scans" / "docs-drift-review" / "docs-manifest"
            stale_dir.mkdir(parents=True)
            stale_status = {
                "version": 1,
                "skill": "docs-drift-review",
                "scan": "docs-manifest",
                "head_sha": head_sha,
                "base": "origin/main",
                "outcome": "ok",
                "exit_code": 0,
                "seconds": 0,
                "reason": "",
                "records": {
                    "emitted": 0,
                    "kept": 0,
                    "shortened": 0,
                    "over_budget": 0,
                    "oversize": 0,
                    "invalid": 0,
                },
                "kinds": [],
            }
            (stale_dir / "status.json").write_text(json.dumps(stale_status), encoding="utf-8")
            (stale_dir / "result.ndjson").write_text(
                '{"kind":"scan-result","skill":"docs-drift-review","scan":"docs-manifest","grade":"complete","outcome":"ok","records":{"emitted":0,"kept":0,"shortened":0,"over_budget":0,"oversize":0,"invalid":0}}\n',
                encoding="utf-8",
            )

            prior_file = tmp / "prior.json"
            issues_file = tmp / "issues.json"
            prior_file.write_text("[]", encoding="utf-8")
            issues_file.write_text("[]", encoding="utf-8")
            ev = _make_event(tmp / "ev.json", "feat: edit app", ["feature"], sha=head_sha)
            env = {
                "PATH": os.environ.get("PATH", ""),
                "OA_PRIOR_REVIEWS_FILE": str(prior_file),
                "OA_LINKED_ISSUES_FILE": str(issues_file),
                "OPENCODE_API_KEY": "oc-key",
                "RUNNER_TEMP": str(runner_temp),
            }

            err_buf = io.StringIO()
            with redirect_stderr(err_buf), mock.patch(
                "bytemark.route.tempfile.mkdtemp", side_effect=OSError("temp allocation failed")
            ):
                out = route.route_pr(ev, str(REPO_ROOT), str(repo), env=env)

            self.assertEqual(out["scans_dir"], "")
            self.assertIn("docs-drift-review", out["skills"])
            self.assertIn("::warning::", err_buf.getvalue())

            # When the scans step runs next, empty scans_dir allocates fresh storage instead of reading stale cache.
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(out), encoding="utf-8")
            skills_root = tmp / "skills-root"
            skills_root.mkdir()
            summaries = scans.run_scans(route_file, REPO_ROOT, repo, skills_root, env=env)
            docs_summary = next(s for s in summaries if s["scan"] == "docs-manifest")
            self.assertEqual(docs_summary["outcome"], "ok")
            self.assertGreaterEqual(docs_summary["records"]["kept"], 1)
            published = (skills_root / "docs-drift-review" / "scan-results" / "docs-manifest.ndjson").read_text(
                encoding="utf-8"
            )
            self.assertIn("docs/guide.md", published)

    def test_a_route_without_runner_temp_fails_instead_of_leaving_a_scan_folder(self) -> None:
        """#262: the guard in tests/__init__.py stops a test whose scan folder would stay in the temp folder."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            (tmp / "none.json").write_text("[]", encoding="utf-8")
            env = {
                "PATH": os.environ.get("PATH", ""),
                "OA_PRIOR_REVIEWS_FILE": str(tmp / "none.json"),
                "OA_LINKED_ISSUES_FILE": str(tmp / "none.json"),
            }
            event = _make_event(tmp / "ev.json", "feat: add cache", ["feature"])
            with self.assertRaisesRegex(AssertionError, "RUNNER_TEMP"):
                route.route_pr(event, str(REPO_ROOT), str(tmp), env=env)

    def test_allow_bots_trusts_only_same_repo_bot_accounts(self) -> None:
        """#271: `allow-bots` lets a same-repo bot through and leaves the fork and author checks as they were."""
        # (name, event arguments, skip code)
        cases: list[tuple[str, dict[str, Any], str]] = [
            ("same-repo bot", {"user_type": "Bot", "assoc": "CONTRIBUTOR"}, ""),
            ("same-repo bot with no association", {"user_type": "Bot", "assoc": "NONE"}, ""),
            ("fork bot", {"user_type": "Bot", "assoc": "CONTRIBUTOR", "fork": True}, "fork"),
            ("person", {"user_type": "User", "assoc": "CONTRIBUTOR"}, "untrusted-author"),
        ]
        with tempfile.TemporaryDirectory() as td:
            for name, event_args, code in cases:
                with self.subTest(name=name):
                    path = _make_event(Path(td) / "ev.json", "chore: deps", **event_args)
                    event = json.loads(Path(path).read_text(encoding="utf-8"))
                    self.assertEqual(route.check_skip(event, allow_bots=True)[0], code)

    def test_route_overrides_bot_skip_and_repo_config(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            prior_file = tmp / "prior.json"
            issues_file = tmp / "issues.json"
            prior_file.write_text("[]", encoding="utf-8")
            issues_file.write_text("[]", encoding="utf-8")

            # Bot PR skipped unless ALLOW_BOTS=true. GitHub reports bots such as Dependabot as CONTRIBUTOR.
            ev_bot = _make_event(tmp / "ev-bot.json", "chore: deps", user_type="Bot", assoc="CONTRIBUTOR")
            base_env = {
                "PATH": os.environ.get("PATH", ""),
                "OA_PRIOR_REVIEWS_FILE": str(prior_file),
                "OA_LINKED_ISSUES_FILE": str(issues_file),
                "RUNNER_TEMP": str(tmp / "runner"),
                "OPENCODE_API_KEY": "oc-key",
            }
            out_skip = route.route_pr(ev_bot, str(REPO_ROOT), str(tmp), env=base_env)
            self.assertTrue(out_skip["skip"])
            self.assertEqual(out_skip["skip_reason"], "PR opened by a bot")

            out_allow = route.route_pr(ev_bot, str(REPO_ROOT), str(tmp), env={**base_env, "ALLOW_BOTS": "true"})
            self.assertFalse(out_allow["skip"])

            # Repo config override + EXTRA_SKILLS + AGENT_OVERRIDE
            (tmp / ".github").mkdir()
            (tmp / ".github" / "bytemark.json").write_text(
                json.dumps({"workflows": {"default": {"skills": ["custom-skill"]}}}),
                encoding="utf-8",
            )
            ev = _make_event(tmp / "ev.json", "chore: stuff")
            out_ov = route.route_pr(
                ev,
                str(REPO_ROOT),
                str(tmp),
                # The temp folder is not a git repo, so only the checkout copy (`head`) can be read.
                env={
                    **base_env,
                    "REPO_CONFIG_SOURCE": "head",
                    "EXTRA_SKILLS": "extra-a, extra-b",
                    "AGENT_OVERRIDE": "my-agent",
                },
            )
            self.assertEqual(out_ov["agent"], "my-agent")
            self.assertIn("custom-skill", out_ov["skills"])
            self.assertIn("extra-a", out_ov["skills"])
            self.assertIn("extra-b", out_ov["skills"])

    def test_route_cli_writes_file_outputs_and_summary(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            prior_file = tmp / "prior.json"
            issues_file = tmp / "issues.json"
            prior_file.write_text("[]", encoding="utf-8")
            issues_file.write_text("[]", encoding="utf-8")
            ev = _make_event(tmp / "ev.json", "feat: add cache", ["feature"])
            out_file = tmp / "route.json"
            gh_out = tmp / "gh-out.txt"
            summary = tmp / "summary.md"
            env = {
                "PATH": os.environ.get("PATH", ""),
                "GITHUB_EVENT_PATH": ev,
                "ACTION_PATH": str(REPO_ROOT),
                "REPO_ROOT": str(tmp),
                "ROUTE_OUTPUT_FILE": str(out_file),
                "GITHUB_OUTPUT": str(gh_out),
                "GITHUB_STEP_SUMMARY": str(summary),
                "OA_PRIOR_REVIEWS_FILE": str(prior_file),
                "OA_LINKED_ISSUES_FILE": str(issues_file),
                "RUNNER_TEMP": str(tmp / "runner"),
                "OPENCODE_API_KEY": "oc-key",
            }
            self.assertEqual(route.main(env), 0)
            data: dict[str, Any] = json.loads(out_file.read_text(encoding="utf-8"))
            self.assertEqual(data["primary_workflow"], "feature")
            outputs_text = gh_out.read_text(encoding="utf-8")
            self.assertIn("workflow=feature\n", outputs_text)
            self.assertIn("skip=false\n", outputs_text)
            self.assertIn("skip-code=\n", outputs_text)
            self.assertIn("review-mode=initial\n", outputs_text)
            self.assertIn("### OpenCode Action route", summary.read_text(encoding="utf-8"))

    def test_issue29_conflicting_door_labels_keep_one_way_door_and_warn(self) -> None:
        """Issue #29: conflicting one-way-door + two-way-door labels keep one-way-door and emit a warning."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            prior_file = tmp / "prior.json"
            issues_file = tmp / "issues.json"
            prior_file.write_text("[]", encoding="utf-8")
            issues_file.write_text("[]", encoding="utf-8")
            base_env = {
                "PATH": os.environ.get("PATH", ""),
                "OA_PRIOR_REVIEWS_FILE": str(prior_file),
                "OA_LINKED_ISSUES_FILE": str(issues_file),
                "RUNNER_TEMP": str(tmp / "runner"),
                "OPENCODE_API_KEY": "oc-key",
            }

            # Case 1: both labels directly on the PR.
            ev_both = _make_event(
                tmp / "ev-both.json",
                "feat: change storage format",
                ["feature", "one-way-door", "two-way-door"],
            )
            err_both = io.StringIO()
            with redirect_stderr(err_both):
                out_both = route.route_pr(ev_both, str(REPO_ROOT), str(tmp), env=base_env)
            self.assertEqual(out_both["door"], "one-way-door")
            self.assertEqual(out_both["primary_workflow"], "architecture")
            self.assertEqual(out_both["model_tier"], "critical")
            self.assertIn("::warning::", err_both.getvalue())
            self.assertIn("one-way-door", err_both.getvalue())
            self.assertIn("two-way-door", err_both.getvalue())

            # Case 2: two-way-door on PR and one-way-door on linked issue.
            issues_file.write_text(
                json.dumps([{"number": 29, "title": "Schema migration", "labels": ["one-way-door"]}]),
                encoding="utf-8",
            )
            ev_split = _make_event(
                tmp / "ev-split.json",
                "feat: schema migration",
                ["feature", "two-way-door"],
            )
            err_split = io.StringIO()
            with redirect_stderr(err_split):
                out_split = route.route_pr(ev_split, str(REPO_ROOT), str(tmp), env=base_env)
            self.assertEqual(out_split["door"], "one-way-door")
            self.assertIn("::warning::", err_split.getvalue())
            self.assertIn("one-way-door", err_split.getvalue())
            self.assertIn("two-way-door", err_split.getvalue())

            # Case 3: single door label emits no conflict warning.
            issues_file.write_text("[]", encoding="utf-8")
            ev_single = _make_event(tmp / "ev-single.json", "fix: small bug", ["bug", "two-way-door"])
            err_single = io.StringIO()
            with redirect_stderr(err_single):
                out_single = route.route_pr(ev_single, str(REPO_ROOT), str(tmp), env=base_env)
            self.assertEqual(out_single["door"], "two-way-door")
            self.assertEqual(err_single.getvalue(), "")


BASE_CFG: dict[str, Any] = {"workflows": {"feature": {"skills": ["feature-review", "base-only-skill"]}}}
HEAD_CFG: dict[str, Any] = {"workflows": {"feature": {"skills": ["feature-review", "head-only-skill"]}}}


def _git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


class TestRepoConfigSource(unittest.TestCase):
    """Issue #221: the `repo-config-source` input, the trusted-author rule, and the head config notice."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        (self.tmp / "prior.json").write_text("[]", encoding="utf-8")
        (self.tmp / "issues.json").write_text("[]", encoding="utf-8")
        (self.tmp / "runner").mkdir()
        self.summary_path = self.tmp / "step-summary.md"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _repo(self, base_text: str | None, head_text: str | None, name: str = "repo") -> tuple[Path, str]:
        """Commit `base_text` as the base config and leave `head_text` checked out; None means no file."""
        repo = self.tmp / name
        repo.mkdir()
        _git(repo, "init", "-q", "-b", "main")
        _git(repo, "config", "user.email", "route@example.invalid")
        _git(repo, "config", "user.name", "Route")
        cfg = repo / ".github" / "bytemark.json"
        cfg.parent.mkdir()
        (repo / "src.py").write_text("print('base')\n", encoding="utf-8")
        if base_text is not None:
            cfg.write_text(base_text, encoding="utf-8")
        _git(repo, "add", "-A")
        _git(repo, "commit", "-q", "-m", "chore: base")
        base_sha = _git(repo, "rev-parse", "HEAD")
        _git(repo, "update-ref", "refs/remotes/origin/main", base_sha)
        _git(repo, "checkout", "-q", "-b", "feat")
        (repo / "src.py").write_text("print('head')\n", encoding="utf-8")
        if head_text is None:
            cfg.unlink(missing_ok=True)
        else:
            cfg.write_text(head_text, encoding="utf-8")
        _git(repo, "add", "-A")
        _git(repo, "commit", "-q", "-m", "feat: head")
        return repo, base_sha

    def _event(self, base_sha: str, *, assoc: str = "OWNER") -> str:
        event = {
            "action": "opened",
            "repository": {"full_name": "o/r"},
            "pull_request": {
                "number": 221,
                "title": "feat: change repo config",
                "draft": False,
                "author_association": assoc,
                "additions": 2,
                "deletions": 1,
                "changed_files": 2,
                "user": {"type": "User"},
                "labels": [{"name": "feature"}],
                "base": {"ref": "main", "sha": base_sha},
                "head": {"sha": "f" * 40, "repo": {"full_name": "o/r"}},
            },
        }
        path = self.tmp / f"event-{assoc}-{base_sha[:8]}.json"
        path.write_text(json.dumps(event), encoding="utf-8")
        return str(path)

    def _route(self, repo: Path, event: str, **extra: str) -> tuple[dict[str, Any], str]:
        env = {
            "PATH": os.environ.get("PATH", ""),
            "OA_PRIOR_REVIEWS_FILE": str(self.tmp / "prior.json"),
            "OA_LINKED_ISSUES_FILE": str(self.tmp / "issues.json"),
            "OPENCODE_API_KEY": "oc-key",
            "RUNNER_TEMP": str(self.tmp / "runner"),
            "GITHUB_STEP_SUMMARY": str(self.summary_path),
        }
        env.update(extra)
        self.summary_path.unlink(missing_ok=True)
        err = io.StringIO()
        with redirect_stderr(err):
            out = route.route_pr(event, str(REPO_ROOT), str(repo), env=env)
        return out, err.getvalue()

    def _summary(self) -> str:
        """The step summary text that the last `_route` call wrote, or '' when it wrote none."""
        return self.summary_path.read_text(encoding="utf-8") if self.summary_path.exists() else ""

    def _assert_config(self, out: dict[str, Any], expected: str) -> None:
        skills = set(out["skills"])
        self.assertEqual("base-only-skill" in skills, expected == "base", out["skills"])
        self.assertEqual("head-only-skill" in skills, expected == "head", out["skills"])

    def _warning_lines(self, stderr: str) -> list[str]:
        lines = stderr.splitlines()
        self.assertTrue(all(line.startswith("::warning::") for line in lines), stderr)
        return lines

    def test_empty_or_unset_input_is_the_base_default(self) -> None:
        self.assertEqual(route.DEFAULT_REPO_CONFIG_SOURCE, "base")
        self.assertEqual(route.repo_config_source_from_env({}), "base")
        self.assertEqual(route.repo_config_source_from_env({"REPO_CONFIG_SOURCE": ""}), "base")
        self.assertEqual(route.repo_config_source_from_env({"REPO_CONFIG_SOURCE": "head"}), "head")
        self.assertEqual(route.repo_config_source_from_env({"REPO_CONFIG_SOURCE": "base"}), "base")

    def test_default_and_base_read_the_base_commit_config_without_warnings(self) -> None:
        repo, base_sha = self._repo(json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        for extra in ({}, {"REPO_CONFIG_SOURCE": ""}, {"REPO_CONFIG_SOURCE": "base"}):
            with self.subTest(extra=extra):
                out, err = self._route(repo, self._event(base_sha), **extra)
                self._assert_config(out, "base")
                self.assertEqual(err, "")

    def test_default_with_no_config_at_the_base_commit_prints_nothing(self) -> None:
        for name, head_text in (("adds", json.dumps(HEAD_CFG)), ("none", None)):
            repo, base_sha = self._repo(None, head_text, name=f"no-base-cfg-{name}")
            for extra in ({}, {"REPO_CONFIG_SOURCE": ""}, {"REPO_CONFIG_SOURCE": "base"}):
                with self.subTest(head=name, extra=extra):
                    out, err = self._route(repo, self._event(base_sha), **extra)
                    self._assert_config(out, "none")
                    self.assertEqual(err, "")

    def test_head_reads_the_pr_head_config_for_a_trusted_same_repo_author(self) -> None:
        repo, base_sha = self._repo(json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        out, err = self._route(repo, self._event(base_sha), REPO_CONFIG_SOURCE="head")
        self._assert_config(out, "head")
        self.assertEqual(len(self._warning_lines(err)), 1, err)

    def test_untrusted_author_gets_base_config_and_a_warning_only_under_head(self) -> None:
        repo, base_sha = self._repo(json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        event = self._event(base_sha, assoc="CONTRIBUTOR")
        out, err = self._route(repo, event, REPO_CONFIG_SOURCE="head", ALLOW_UNTRUSTED="true")
        self._assert_config(out, "base")
        lines = self._warning_lines(err)
        self.assertEqual(len(lines), 1, err)
        self.assertIn("not trusted (author association CONTRIBUTOR)", lines[0])
        self.assertIn("reads repo config from the base commit", lines[0])
        out, err = self._route(repo, event, ALLOW_UNTRUSTED="true")
        self._assert_config(out, "base")
        self.assertEqual(err, "")

    def test_fork_or_untrusted_under_head_chooses_base_with_a_reason(self) -> None:
        common_args = {"engine": "opencode", "config_source": "head", "base_sha_override": False}
        side, warning = route.choose_repo_config_side(
            **common_args, pr_author="trusted", pr_from="fork", assoc="OWNER"
        )
        self.assertEqual(side, "base")
        self.assertIn("the pull request is from a fork", warning)
        side, warning = route.choose_repo_config_side(
            **common_args, pr_author="untrusted", pr_from="fork", assoc=""
        )
        self.assertEqual(side, "base")
        self.assertIn("not trusted (author association NONE) and the pull request is from a fork", warning)
        self.assertEqual(
            route.choose_repo_config_side(**common_args, pr_author="trusted", pr_from="same-repo", assoc="OWNER"),
            ("head", ""),
        )

    def test_harness_reads_base_and_warns_only_for_an_explicit_head(self) -> None:
        repo, base_sha = self._repo(json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        event = self._event(base_sha)
        for value, warns in (("", False), ("base", False), ("head", True)):
            with self.subTest(value=value):
                out, err = self._route(repo, event, ENGINE="harness", REPO_CONFIG_SOURCE=value)
                self._assert_config(out, "base")
                if warns:
                    lines = self._warning_lines(err)
                    self.assertEqual(len(lines), 1, err)
                    self.assertIn("'repo-config-source: head' has no effect when engine is 'harness'", lines[0])
                    self.assertIn("does not pass this input to the harness", lines[0])
                    self.assertNotIn("always", lines[0])
                    self.assertEqual(
                        self._summary(),
                        "### ByteMark engine warnings (`engine: harness`)\n\n- "
                        + lines[0].removeprefix("::warning::")
                        + "\n\n",
                    )
                else:
                    self.assertEqual(err, "")
                    self.assertEqual(self._summary(), "")

    def test_invalid_value_stops_the_run(self) -> None:
        repo, base_sha = self._repo(json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        event = self._event(base_sha)
        for value in ("Head", " head", "base ", "both", "pr-head"):
            with self.subTest(value=value):
                with self.assertRaisesRegex(ValueError, "Invalid repo-config-source"):
                    self._route(repo, event, REPO_CONFIG_SOURCE=value)
        with self.assertRaisesRegex(ValueError, "Invalid repo-config-source"):
            self._route(repo, event, REPO_CONFIG_SOURCE="both", ALLOW_REPO_CONFIG="false")

        env = {
            "PATH": os.environ.get("PATH", ""),
            "GITHUB_EVENT_PATH": event,
            "ACTION_PATH": str(REPO_ROOT),
            "REPO_ROOT": str(repo),
            "REPO_CONFIG_SOURCE": "both",
            "GITHUB_OUTPUT": str(self.tmp / "gh_out.txt"),
            "ROUTE_OUTPUT_FILE": str(self.tmp / "route.json"),
        }
        err = io.StringIO()
        with redirect_stderr(err):
            rc = route.main(env)
        self.assertEqual(rc, 1)
        self.assertEqual(
            err.getvalue(), "::error::Invalid repo-config-source 'both'. Expected one of: head, base.\n"
        )
        self.assertFalse((self.tmp / "route.json").exists())

    def test_notice_names_differing_top_level_keys_never_values(self) -> None:
        head_cfg = {**HEAD_CFG, "notes": "head-secret-value"}
        repo, base_sha = self._repo(json.dumps(BASE_CFG), json.dumps(head_cfg))
        event = self._event(base_sha)

        out, err = self._route(repo, event, REPO_CONFIG_SOURCE="head")
        self._assert_config(out, "head")
        lines = self._warning_lines(err)
        self.assertEqual(len(lines), 1, err)
        self.assertIn("because 'repo-config-source' is 'head'", lines[0])
        self.assertIn("these top-level keys differ from the base commit: 'notes', 'workflows'.", lines[0])
        self.assertIn("set 'repo-config-source: base'", lines[0])
        self.assertNotIn("v3.0.0", lines[0])
        for value in ("head-secret-value", "head-only-skill", "base-only-skill"):
            self.assertNotIn(value, err)

    def test_notice_counts_a_config_missing_at_the_base_commit(self) -> None:
        repo, base_sha = self._repo(None, json.dumps(HEAD_CFG))
        out, err = self._route(repo, self._event(base_sha), REPO_CONFIG_SOURCE="head")
        self._assert_config(out, "head")
        lines = self._warning_lines(err)
        self.assertEqual(len(lines), 1, err)
        self.assertIn("these top-level keys differ from the base commit: 'workflows'.", lines[0])

    def test_notice_says_the_pr_head_has_no_config_when_the_pr_deletes_it(self) -> None:
        repo, base_sha = self._repo(json.dumps(BASE_CFG), None)
        out, err = self._route(repo, self._event(base_sha), REPO_CONFIG_SOURCE="head")
        self._assert_config(out, "none")
        lines = self._warning_lines(err)
        self.assertEqual(len(lines), 1, err)
        self.assertIn(
            "found no usable repo config '.github/bytemark.json' in the PR head and routed without one.",
            lines[0],
        )
        self.assertIn("The base commit's copy sets these top-level keys: 'workflows'.", lines[0])
        self.assertIn("set 'repo-config-source: base'", lines[0])
        self.assertNotIn("read repo config", lines[0])
        self.assertNotIn("base-only-skill", lines[0])
        self.assertNotIn("v3.0.0", lines[0])

    def test_no_notice_when_head_and_base_configs_match(self) -> None:
        # Same JSON with different formatting and key order is the same config.
        reordered = {"workflows": {"feature": {"skills": ["feature-review", "head-only-skill"]}}, "z": 1, "a": [1, 2]}
        base_text = json.dumps({"a": [1, 2], **HEAD_CFG, "z": 1}, indent=4)
        for name, base, head in (("same", base_text, json.dumps(reordered)), ("none", None, None)):
            with self.subTest(name=name):
                repo, base_sha = self._repo(base, head, name=name)
                out, err = self._route(repo, self._event(base_sha), REPO_CONFIG_SOURCE="head")
                self.assertEqual(err, "")
                self._assert_config(out, "head" if base is not None else "none")

    def test_unreadable_base_commit_or_config_prints_nothing(self) -> None:
        repo, _ = self._repo(json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        # The base commit is not in the checkout, as in a shallow clone.
        out, err = self._route(repo, self._event("0123456789abcdef" * 2 + "01234567"), REPO_CONFIG_SOURCE="head")
        self._assert_config(out, "head")
        self.assertEqual(err, "")
        # No base SHA at all, and no git checkout.
        plain = self.tmp / "plain"
        plain.mkdir()
        (plain / ".github").mkdir()
        (plain / ".github" / "bytemark.json").write_text(json.dumps(HEAD_CFG), encoding="utf-8")
        out, err = self._route(plain, self._event(""), REPO_CONFIG_SOURCE="head")
        self._assert_config(out, "head")
        self.assertEqual(err, "")

    def test_base_config_that_is_not_a_json_object_prints_nothing(self) -> None:
        for name, base_text in (("invalid", "{not json"), ("array", "[1, 2]")):
            with self.subTest(name=name):
                repo, base_sha = self._repo(base_text, json.dumps(HEAD_CFG), name=name)
                out, err = self._route(repo, self._event(base_sha), REPO_CONFIG_SOURCE="head")
                self._assert_config(out, "head")
                self.assertEqual(err, "")

    def test_deeply_nested_config_is_one_parse_warning_not_a_crash(self) -> None:
        deep = "[" * 100000
        cases = (
            ("default", deep, json.dumps(HEAD_CFG), {}),
            ("base", deep, json.dumps(HEAD_CFG), {"REPO_CONFIG_SOURCE": "base"}),
            ("harness", deep, json.dumps(HEAD_CFG), {"ENGINE": "harness"}),
            ("head", json.dumps(BASE_CFG), deep, {"REPO_CONFIG_SOURCE": "head"}),
        )
        for name, base_text, head_text, extra in cases:
            with self.subTest(name=name):
                repo, base_sha = self._repo(base_text, head_text, name=name)
                out, err = self._route(repo, self._event(base_sha), **extra)
                self._assert_config(out, "none")
                lines = self._warning_lines(err)
                self.assertEqual(len(lines), 1, err)
                self.assertIn("Could not parse repo workflow config", lines[0])

    def test_value_too_deep_to_compare_counts_as_different(self) -> None:
        deep: list[Any] = []
        for _ in range(100000):
            deep = [deep]
        same = {"agents": 1}
        self.assertEqual(route.differing_top_level_keys({**same, "deep": deep}, {**same, "deep": 1}), ["deep"])
        self.assertEqual(route.differing_top_level_keys({**same, "deep": deep}, same), ["deep"])

    def test_head_config_that_does_not_parse_or_is_not_an_object(self) -> None:
        for name, head_text, warns in (("invalid", "{not json", True), ("array", "[1, 2]", False)):
            with self.subTest(name=name):
                repo, base_sha = self._repo(json.dumps(BASE_CFG), head_text, name=f"head-{name}")
                out, err = self._route(repo, self._event(base_sha), REPO_CONFIG_SOURCE="head")
                self._assert_config(out, "none")
                if warns:
                    lines = self._warning_lines(err)
                    self.assertEqual(len(lines), 1, err)
                    self.assertIn("Could not parse repo workflow config", lines[0])
                else:
                    self.assertEqual(err, "")

    def test_head_symlink_out_of_the_repo_is_not_read(self) -> None:
        outside = {
            "workflows": {"feature": {"skills": ["outside-only-skill"]}},
            "outside-secret-key": "outside-secret-value",
        }
        (self.tmp / "outside.json").write_text(json.dumps(outside), encoding="utf-8")
        repo, base_sha = self._repo(json.dumps(BASE_CFG), json.dumps(HEAD_CFG), name="head-symlink")
        cfg = repo / ".github" / "bytemark.json"
        cfg.unlink()
        os.symlink(self.tmp / "outside.json", cfg)
        out, err = self._route(repo, self._event(base_sha), REPO_CONFIG_SOURCE="head")
        self._assert_config(out, "none")
        self.assertNotIn("outside-only-skill", out["skills"])
        for leaked in ("outside-only-skill", "outside-secret-key", "outside-secret-value"):
            self.assertNotIn(leaked, err)
        lines = self._warning_lines(err)
        self.assertEqual(len(lines), 1, err)
        self.assertIn("found no usable repo config", lines[0])

    def test_symlinked_base_config_is_refused(self) -> None:
        target = {"workflows": {"feature": {"skills": ["symlink-target-skill"]}}, "symlink-target-key": 1}
        repo = self.tmp / "base-symlink"
        repo.mkdir()
        _git(repo, "init", "-q", "-b", "main")
        _git(repo, "config", "user.email", "route@example.invalid")
        _git(repo, "config", "user.name", "Route")
        _git(repo, "config", "core.symlinks", "true")
        (repo / ".github").mkdir()
        (repo / "real.json").write_text(json.dumps(target), encoding="utf-8")
        os.symlink("../real.json", repo / ".github" / "bytemark.json")
        _git(repo, "add", "-A")
        _git(repo, "commit", "-q", "-m", "chore: base")
        base_sha = _git(repo, "rev-parse", "HEAD")
        self.assertTrue(_git(repo, "ls-tree", base_sha, ".github/bytemark.json").startswith("120000 "))
        _git(repo, "update-ref", "refs/remotes/origin/main", base_sha)
        _git(repo, "checkout", "-q", "-b", "feat")
        cfg = repo / ".github" / "bytemark.json"
        cfg.unlink()
        cfg.write_text(json.dumps(HEAD_CFG), encoding="utf-8")
        _git(repo, "add", "-A")
        _git(repo, "commit", "-q", "-m", "feat: head")
        event = self._event(base_sha)

        out, err = self._route(repo, event, REPO_CONFIG_SOURCE="head")
        self._assert_config(out, "head")
        self.assertEqual(err, "")

        for extra in ({}, {"REPO_CONFIG_SOURCE": "base"}):
            with self.subTest(extra=extra):
                out, err = self._route(repo, event, **extra)
                self._assert_config(out, "none")
                self.assertNotIn("symlink-target-skill", out["skills"])
                lines = self._warning_lines(err)
                self.assertEqual(len(lines), 1, err)
                self.assertIn("Refusing non-regular repo config '.github/bytemark.json' (mode 120000)", lines[0])
                self.assertNotIn("symlink-target-key", err)

    def test_crafted_key_names_are_bounded_and_sanitised(self) -> None:
        crafted = {
            "evil\n::error::pwned": 1,
            "pct%0A::warning::x": 2,
            "ctl\x1b[31m\x07\r": 3,
            "k" * 500: 4,
        }
        crafted.update({f"z{i:02d}": i for i in range(15)})
        repo, base_sha = self._repo(json.dumps(HEAD_CFG), json.dumps({**HEAD_CFG, **crafted}))
        out, err = self._route(repo, self._event(base_sha), REPO_CONFIG_SOURCE="head")
        self._assert_config(out, "head")
        lines = err.splitlines()
        self.assertEqual(len(lines), 1, err)
        self.assertTrue(lines[0].startswith("::warning::"), err)
        self.assertEqual(err.count("::"), 2, err)
        for bad in ("\x1b", "\x07", "\r", "%", "pwned\n"):
            self.assertNotIn(bad, err)
        self.assertIn("'z00', 'z01'", err)
        self.assertIn(f"'{'k' * route.NOTICE_MAX_KEY_CHARS}...'", err)
        self.assertNotIn("k" * (route.NOTICE_MAX_KEY_CHARS + 1), err)
        self.assertIn(f" and {len(crafted) - route.NOTICE_MAX_KEYS} more.", err)
        self.assertEqual(route._notice_key_name("evil\n::error::pwned"), "'evil???error??pwned'")
        self.assertLess(len(lines[0]), 1200)

    def test_repo_config_off_ignores_repo_config_and_prints_nothing(self) -> None:
        repo, base_sha = self._repo(json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        cases = (
            ({}, "OWNER"),
            ({"REPO_CONFIG_SOURCE": "base"}, "OWNER"),
            ({"ALLOW_UNTRUSTED": "true"}, "CONTRIBUTOR"),
            ({"ENGINE": "harness", "REPO_CONFIG_SOURCE": "head"}, "OWNER"),
            ({"REPO_CONFIG_SOURCE": "head"}, "OWNER"),
            ({"REPO_CONFIG_SOURCE": "head", "ALLOW_UNTRUSTED": "true"}, "CONTRIBUTOR"),
        )
        for extra, assoc in cases:
            with self.subTest(extra=extra, assoc=assoc):
                out, err = self._route(repo, self._event(base_sha, assoc=assoc), ALLOW_REPO_CONFIG="false", **extra)
                self._assert_config(out, "none")
                self.assertEqual(err, "")
                self.assertEqual(self._summary(), "")
        work, shallow_sha = self._shallow_checkout("off-shallow", json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        for extra in ({}, {"ENGINE": "harness"}):
            with self.subTest(shallow=True, extra=extra):
                code, data, err = self._route_main(work, self._event(shallow_sha), ALLOW_REPO_CONFIG="false", **extra)
                self.assertEqual(code, 0, err)
                self._assert_config(data, "none")
                self.assertEqual(err, "")

    def test_repo_config_base_sha_override_still_reads_the_base_commit(self) -> None:
        repo, base_sha = self._repo(json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        out, err = self._route(repo, self._event(""), REPO_CONFIG_BASE_SHA=base_sha)
        self._assert_config(out, "base")
        self.assertEqual(out["base_sha"], base_sha)
        self.assertEqual(err, "")

    def _shallow_checkout(self, name: str, base_text: str | None, head_text: str | None) -> tuple[Path, str]:
        """Make a pull request checkout the way actions/checkout does with its default `fetch-depth: 1`.

        An origin repo gets the base commit, a PR branch and its merge commit at `refs/pull/1/merge`. The
        checkout fetches only that merge commit with `--depth=1`, so the base commit is not in it.
        """
        origin = self.tmp / f"{name}-origin"
        origin.mkdir()
        _git(origin, "init", "-q", "-b", "main")
        _git(origin, "config", "user.email", "route@example.invalid")
        _git(origin, "config", "user.name", "Route")
        cfg = origin / ".github" / "bytemark.json"
        cfg.parent.mkdir()
        (origin / "src.py").write_text("print('base')\n", encoding="utf-8")
        if base_text is not None:
            cfg.write_text(base_text, encoding="utf-8")
        _git(origin, "add", "-A")
        _git(origin, "commit", "-q", "-m", "chore: base")
        base_sha = _git(origin, "rev-parse", "HEAD")
        _git(origin, "checkout", "-q", "-b", "feat")
        (origin / "src.py").write_text("print('head')\n", encoding="utf-8")
        if head_text is None:
            cfg.unlink(missing_ok=True)
        else:
            cfg.write_text(head_text, encoding="utf-8")
        _git(origin, "add", "-A")
        _git(origin, "commit", "-q", "-m", "feat: head")
        _git(origin, "checkout", "-q", "main")
        _git(origin, "merge", "-q", "--no-ff", "-m", "merge", "feat")
        _git(origin, "update-ref", "refs/pull/1/merge", "HEAD")
        merge_sha = _git(origin, "rev-parse", "HEAD")
        work = self.tmp / f"{name}-work"
        work.mkdir()
        _git(work, "init", "-q")
        _git(work, "remote", "add", "origin", origin.as_uri())
        _git(work, "-c", "protocol.version=2", "fetch", "--no-tags", "--prune", "--no-recurse-submodules",
             "--depth=1", "origin", f"+{merge_sha}:refs/remotes/pull/1/merge")
        _git(work, "checkout", "-q", "--force", "refs/remotes/pull/1/merge")
        self.assertFalse(self._has_commit(work, base_sha))
        return work, base_sha

    def _has_commit(self, repo: Path, sha: str) -> bool:
        proc = subprocess.run(["git", "-C", str(repo), "cat-file", "-e", f"{sha}^{{commit}}"], capture_output=True)
        return proc.returncode == 0

    def _route_main(self, repo: Path, event: str, **extra: str) -> tuple[int, dict[str, Any], str]:
        """Run `route.main` as the route step does; return its exit code, the route file and stderr."""
        out_file = self.tmp / "route-main.json"
        out_file.unlink(missing_ok=True)
        env = {
            "PATH": os.environ.get("PATH", ""),
            "GITHUB_EVENT_PATH": event,
            "ACTION_PATH": str(REPO_ROOT),
            "REPO_ROOT": str(repo),
            "ROUTE_OUTPUT_FILE": str(out_file),
            "GITHUB_OUTPUT": str(self.tmp / "gh-out.txt"),
            "GITHUB_STEP_SUMMARY": str(self.summary_path),
            "OA_PRIOR_REVIEWS_FILE": str(self.tmp / "prior.json"),
            "OA_LINKED_ISSUES_FILE": str(self.tmp / "issues.json"),
            "OPENCODE_API_KEY": "oc-key",
            "RUNNER_TEMP": str(self.tmp / "runner"),
            **extra,
        }
        err = io.StringIO()
        with redirect_stderr(err):
            code = route.main(env)
        data = json.loads(out_file.read_text(encoding="utf-8")) if out_file.exists() else {}
        # The docs-manifest scan has no base branch to diff against in these checkouts and warns on its own;
        # these tests check only the repo config warnings.
        kept = [line for line in err.getvalue().splitlines(keepends=True)
                if not line.startswith("::warning::docs-manifest scan")]
        return code, data, "".join(kept)

    def test_shallow_checkout_warns_with_the_fix_and_uses_no_repo_config(self) -> None:
        work, base_sha = self._shallow_checkout("shallow", json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        for extra in ({}, {"REPO_CONFIG_SOURCE": "base"}, {"ENGINE": "harness"}):
            with self.subTest(extra=extra):
                code, data, err = self._route_main(work, self._event(base_sha), **extra)
                self.assertEqual(code, 0, err)
                self._assert_config(data, "none")
                lines = self._warning_lines(err)
                self.assertEqual(len(lines), 1, err)
                self.assertIn(f"Base commit '{base_sha}' is not in this checkout.", lines[0])
                self.assertIn("ByteMark routes this run without repo config.", lines[0])
                self.assertIn("set 'fetch-depth: 0' on the actions/checkout step", lines[0])
                self.assertFalse(self._has_commit(work, base_sha), "route must not fetch the base commit")

    def test_shallow_checkout_without_repo_config_prints_nothing(self) -> None:
        work, base_sha = self._shallow_checkout("shallow-none", None, None)
        for extra in ({}, {"ENGINE": "harness"}):
            with self.subTest(extra=extra):
                code, data, err = self._route_main(work, self._event(base_sha), **extra)
                self.assertEqual(code, 0, err)
                self._assert_config(data, "none")
                self.assertEqual(err, "")

    def test_missing_git_checkout_warns_with_the_fix_only_when_the_checkout_has_the_file(self) -> None:
        plain = self.tmp / "plain"
        (plain / ".github").mkdir(parents=True)
        out, err = self._route(plain, self._event(""))
        self._assert_config(out, "none")
        self.assertEqual(err, "")
        (plain / ".github" / "bytemark.json").write_text(json.dumps(HEAD_CFG), encoding="utf-8")
        out, err = self._route(plain, self._event(""))
        self._assert_config(out, "none")
        lines = self._warning_lines(err)
        self.assertEqual(len(lines), 1, err)
        self.assertIn("The base commit SHA or the git repository is unavailable", lines[0])
        self.assertIn("ByteMark routes this run without repo config.", lines[0])
        self.assertIn("set 'fetch-depth: 0' on the actions/checkout step", lines[0])

    def test_base_sha_override_keeps_the_older_missing_base_warning(self) -> None:
        work, _ = self._shallow_checkout("shallow-override", None, None)
        missing = "0123456789abcdef" * 2 + "01234567"
        for extra in ({}, {"ENGINE": "harness"}):
            with self.subTest(extra=extra):
                code, data, err = self._route_main(work, self._event(""), REPO_CONFIG_BASE_SHA=missing, **extra)
                self.assertEqual(code, 0, err)
                self._assert_config(data, "none")
                self.assertEqual(
                    err,
                    f"::warning::Base commit '{missing}' is not available in git; skipping repo workflow config.\n",
                )

    def test_shallow_checkout_finds_the_config_under_an_equivalent_path(self) -> None:
        work, base_sha = self._shallow_checkout("shallow-paths", json.dumps(BASE_CFG), json.dumps(HEAD_CFG))
        for rel in ("./.github/bytemark.json", ".github\\bytemark.json"):
            with self.subTest(path=rel):
                code, data, err = self._route_main(work, self._event(base_sha), REPO_CONFIG_PATH=rel)
                self.assertEqual(code, 0, err)
                self._assert_config(data, "none")
                lines = self._warning_lines(err)
                self.assertEqual(len(lines), 1, err)
                self.assertIn("set 'fetch-depth: 0' on the actions/checkout step", lines[0])
        # The git read refuses an empty path segment as it does on a full checkout, before any missing-base check.
        code, data, err = self._route_main(work, self._event(base_sha), REPO_CONFIG_PATH=".github//bytemark.json")
        self.assertEqual(code, 0, err)
        self.assertEqual(err, "::warning::Ignoring invalid repo-config-path '.github//bytemark.json'.\n")

    def test_shallow_checkout_does_not_look_through_a_parent_symlink_out_of_the_repo(self) -> None:
        work, base_sha = self._shallow_checkout("shallow-escape", None, None)
        outside = self.tmp / "outside"
        outside.mkdir()
        (outside / "bytemark.json").write_text(json.dumps(HEAD_CFG), encoding="utf-8")
        shutil.rmtree(work / ".github", ignore_errors=True)
        (work / ".github").symlink_to(outside, target_is_directory=True)
        code, data, err = self._route_main(work, self._event(base_sha))
        self.assertEqual(code, 0, err)
        self._assert_config(data, "none")
        self.assertEqual(err, "")

    def test_missing_base_warning_follows_a_notice_that_named_the_base_copy(self) -> None:
        work, base_sha = self._shallow_checkout("shallow-announced", None, None)
        cases = (
            ("untrusted head", "CONTRIBUTOR", {"REPO_CONFIG_SOURCE": "head", "ALLOW_UNTRUSTED": "true"},
             "so ByteMark reads repo config from the base commit."),
            ("harness head", "OWNER", {"REPO_CONFIG_SOURCE": "head", "ENGINE": "harness"},
             "has no effect when engine is 'harness'"),
        )
        for name, assoc, extra, notice in cases:
            with self.subTest(case=name):
                code, data, err = self._route_main(work, self._event(base_sha, assoc=assoc), **extra)
                self.assertEqual(code, 0, err)
                self._assert_config(data, "none")
                lines = self._warning_lines(err)
                self.assertEqual(len(lines), 2, err)
                self.assertIn(notice, lines[0])
                self.assertIn(f"Base commit '{base_sha}' is not in this checkout.", lines[1])
                self.assertIn("set 'fetch-depth: 0' on the actions/checkout step", lines[1])

    def test_readme_has_one_upgrading_from_v2_heading(self) -> None:
        lines = (REPO_ROOT / "README.md").read_text(encoding="utf-8").splitlines()
        self.assertEqual(lines.count("## Upgrading from v2"), 1)

if __name__ == "__main__":
    unittest.main()
