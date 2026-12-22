"""Tests for prepare_config, run_opencode, and post_review: ported Bash scenarios plus D5, D7, D11, I10, and body fit."""

from __future__ import annotations

import io
import json
import os
import shutil
import signal
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

from bytemark import post_review, prepare_config, route, run_opencode, sandbox
from tests import (
    expected_scan_review_line,
    expected_scan_review_row,
    load_scan_grade_fixture,
    patch_unprepared_shell_state,
    prepare_home_via_main,
    prepare_main_env,
)
from tests.harness_stubs import write_exec

REPO_ROOT = Path(__file__).resolve().parent.parent


SAMPLE_ROUTE = {
    "skip": False,
    "skip_reason": "",
    "repository": "Bytefloww1013/demo",
    "pr_number": 7,
    "pr_title": "feat: change auth token schema",
    "head_sha": "deadbeef1234",
    "base_ref": "main",
    "event_action": "opened",
    "door": "one-way-door",
    "title_type": "feat",
    "diff_lines": 120,
    "changed_files": 4,
    "large_diff": False,
    "linked_issues": [
        {
            "number": 3,
            "title": "Auth token schema",
            "body": "Keep existing refresh tokens valid during rollout.",
            "labels": ["one-way-door", "feature"],
        }
    ],
    "labels": ["feature", "one-way-door"],
    "primary_workflow": "architecture",
    "matched_workflows": ["architecture", "feature"],
    "agent": "arch-reviewer",
    "skills": ["architecture-review", "blast-radius", "feature-review", "merge-risk"],
    "prompt_focus": "Check schema and reversibility.",
    "model_tier": "critical",
    "model_chain": ["anthropic/claude-opus-4-6", "opencode-go/glm-5.3"],
    "review_mode": "initial",
    "prior_state": None,
}


def setUpModule() -> None:
    patch_unprepared_shell_state()


class TestRunAndPostPortedScenarios(unittest.TestCase):
    """Core run and post scenarios covering isolation, fallback chains, guardrails, inline comments, and posting."""

    def test_01_prepare_isolates_skills_and_enforces_deny(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso-home"

            cfg_path = prepare_home_via_main(str(REPO_ROOT), str(route_file), str(iso_home))
            self.assertTrue(Path(cfg_path).is_file())
            self.assertTrue((iso_home / ".config/opencode/skills/architecture-review/SKILL.md").is_file())
            self.assertTrue((iso_home / ".config/opencode/skills/blast-radius/SKILL.md").is_file())
            self.assertFalse((iso_home / ".config/opencode/skills/performance-review").exists())

            cfg = json.loads(Path(cfg_path).read_text(encoding="utf-8"))
            self.assertEqual(cfg["permission"]["edit"], "deny")
            self.assertEqual(cfg["permission"]["write"], "deny")

    def test_02_and_03_chain_fallback_guardrails_post_and_state_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso-home"
            prepare_home_via_main(str(REPO_ROOT), str(route_file), str(iso_home))

            mock_bin = write_exec(
                tmp / "mock-opencode",
                """#!/usr/bin/env bash
set -euo pipefail
if [[ -n "${GH_TOKEN:-}" || -n "${GITHUB_TOKEN:-}" ]]; then
  echo "LEAKED_GITHUB_TOKEN" >&2
  exit 99
fi
model=""
while (($# > 0)); do
  if [[ "$1" == "--model" ]]; then
    model="$2"; shift 2
  else
    shift
  fi
done
# Verify prompt arrived on stdin
prompt="$(cat)"
if [[ -z "${prompt}" ]]; then
  echo "EMPTY_STDIN" >&2
  exit 98
fi
if [[ "${model}" == "anthropic/claude-opus-4-6" ]]; then
  echo "rate limit exceeded" >&2
  exit 1
fi
cat <<'JSONL'
{"type":"step_start","part":{"messageID":"msg_1","type":"step-start"}}
{"type":"text","part":{"messageID":"msg_1","type":"text","text":"Now I have all the evidence. Let me summarize:\\n\\n## Summary\\nUpdated auth token schema. Fix the unproven safety check before merge.\\n\\n## Action items\\nNone.\\n\\n```opencode-review-result\\n{\\"merge_risk\\":2,\\"max_severity\\":\\"none\\",\\"blast_radius\\":{\\"reach\\":\\"contract-or-data\\",\\"safety_fact\\":\\"Existing sessions remain valid\\",\\"proof_step\\":2,\\"proven\\":false},\\"risk_breakdown\\":{\\"blast_radius\\":4,\\"finding_severity\\":1,\\"reversibility\\":4,\\"verification\\":3,\\"scope_alignment\\":1},\\"findings\\":[],\\"resolved_findings\\":[],\\"cleared\\":[\\"Token parser\\"],\\"not_checked\\":[\\"Live DB migration\\"]}\\n```\\n"}}
JSONL
""",
            )
            run_out = tmp / "run-out"
            env = {
                "PATH": os.environ.get("PATH", ""),
                "GH_TOKEN": "secret-should-not-leak",
                "GITHUB_TOKEN": "secret-should-not-leak",
            }
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                ok = run_opencode.run_opencode_chain(
                    str(mock_bin), str(route_file), str(iso_home), str(run_out), timeout_minutes=5, env=env
                )
            self.assertTrue(ok)
            self.assertEqual((run_out / "model-used.txt").read_text(encoding="utf-8").strip(), "opencode-go/glm-5.3")

            res = json.loads((run_out / "result.json").read_text(encoding="utf-8"))
            self.assertEqual(res["merge_risk"], 4)
            self.assertEqual(res["raw_merge_risk"], 2)
            self.assertEqual(len(res["guardrail_notes"]), 1)

            prompt_md = (run_out / "prompt.md").read_text(encoding="utf-8")
            self.assertIn("Keep existing refresh tokens valid during rollout.", prompt_md)
            self.assertIn("ASD-STE100", prompt_md)

            body_lines = (run_out / "review-body.md").read_text(encoding="utf-8").splitlines()
            self.assertEqual(body_lines[0], "## Summary")

            # Scenario 3: post_review renders state, fails at risk >= 4, and writes status-set=true
            gh_out = tmp / "gh-out.txt"
            post_env = {
                "PATH": os.environ.get("PATH", ""),
                "OA_DRY_RUN": "true",
                "RUNNER_TEMP": str(tmp),
                "GITHUB_OUTPUT": str(gh_out),
            }
            with redirect_stderr(io.StringIO()):
                posted = post_review.post_review(
                    str(route_file),
                    str(run_out / "result.json"),
                    str(run_out / "review-body.md"),
                    model_used="opencode-go/glm-5.3",
                    fail_on_risk=4,
                    status_context="opencode/review",
                    review_event_mode="auto",
                    post_pr_review=True,
                    fail_job_on_risk=True,
                    env=post_env,
                )
            self.assertFalse(posted)
            self.assertIn("status-set=true\n", gh_out.read_text(encoding="utf-8"))

            final_md = (tmp / "opencode-review-final.md").read_text(encoding="utf-8")
            self.assertIn("ByteMark bot: Merge Risk 4/5 (High)", final_md)
            self.assertIn("assets/bytemark-avatar.jpg", final_md)
            self.assertIn("<!-- bytemark-state: ", final_md)
            self.assertIn(
                "| **Scores** | blast 4/5, severity 1/5, reversibility 4/5, verification 3/5, scope 1/5 |",
                final_md,
            )

            parsed_state = route.extract_prior_state([final_md])
            self.assertIsNotNone(parsed_state)
            assert parsed_state is not None
            self.assertEqual(parsed_state["reviewed_sha"], "deadbeef1234")
            self.assertEqual(parsed_state["merge_risk"], 4)
            self.assertEqual(parsed_state["door"], "one-way-door")

    def test_04_inline_comments_in_hunk_only(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            diff_file = tmp / "sample.diff"
            diff_file.write_text(
                "diff --git a/src/auth.ts b/src/auth.ts\n"
                "--- a/src/auth.ts\n"
                "+++ b/src/auth.ts\n"
                "@@ -10,0 +11,3 @@\n"
                "+export function verifyToken() {\n"
                "+  return true\n"
                "+}\n",
                encoding="utf-8",
            )
            findings_file = tmp / "findings.json"
            findings_file.write_text(
                json.dumps(
                    {
                        "findings": [
                            {
                                "id": "F1",
                                "severity": "high",
                                "file": "src/auth.ts",
                                "line": 12,
                                "title": "Always returns true",
                                "summary": "Verify signature. Fix: Validate token signature.",
                            },
                            {
                                "id": "F2",
                                "severity": "low",
                                "file": "src/auth.ts",
                                "line": 99,
                                "title": "Outside diff",
                                "summary": "Should not become inline comment.",
                            },
                        ]
                    }
                ),
                encoding="utf-8",
            )
            comments = post_review.build_inline_comments(
                findings_file, "main", str(tmp), env={"OA_DIFF_FILE": str(diff_file)}
            )
            self.assertEqual(len(comments), 1)
            self.assertEqual(comments[0]["path"], "src/auth.ts")
            self.assertEqual(comments[0]["line"], 12)
            self.assertEqual(comments[0]["side"], "RIGHT")

    def test_04b_inline_comments_skip_marked_outside_diff_finding(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            diff_file = tmp / "sample.diff"
            diff_file.write_text(
                "diff --git a/src/auth.ts b/src/auth.ts\n"
                "--- a/src/auth.ts\n"
                "+++ b/src/auth.ts\n"
                "@@ -10,0 +11,3 @@\n"
                "+export function verifyToken() {\n"
                "+  return true\n"
                "+}\n",
                encoding="utf-8",
            )
            result_file = tmp / "result.json"
            result = {
                "findings": [
                    {
                        "id": "F1",
                        "severity": "high",
                        "file": "src/auth.ts",
                        "line": 12,
                        "title": "Always returns true",
                        "summary": "Verify signature.",
                    },
                    {
                        "id": "F2",
                        "severity": "low",
                        "file": "src/auth.ts",
                        "line": 99,
                        "title": "Outside diff",
                        "summary": "[outside-diff] Should stay in result.json only.",
                    },
                ]
            }
            result_file.write_text(json.dumps(result), encoding="utf-8")
            comments = post_review.build_inline_comments(
                result_file, "main", str(tmp), env={"OA_DIFF_FILE": str(diff_file)}
            )
            self.assertEqual(len(comments), 1)
            self.assertEqual(comments[0]["line"], 12)
            self.assertEqual(json.loads(result_file.read_text(encoding="utf-8")), result)

    def test_05_critical_finding_forces_merge_risk_5(self) -> None:
        crit = {
            "merge_risk": 2,
            "max_severity": "low",
            "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
            "findings": [{"id": "F1", "severity": "critical", "file": "a.sh", "line": 1, "title": "RCE"}],
        }
        norm = run_opencode.validate_and_normalize_result(crit, "two-way-door")
        self.assertEqual(norm["merge_risk"], 5)
        self.assertEqual(norm["max_severity"], "critical")


class TestDefectFixesAndInvariants(unittest.TestCase):
    """Behavior tests for D5, D7, D11, I10, body fitting, prepare hardening, and gh retry ladder."""

    def test_d5_inline_comments_handles_6000_added_lines(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            diff_file = tmp / "wide.diff"
            with open(diff_file, "w", encoding="utf-8") as fh:
                for i in range(1, 3001):
                    p = f"src/generated/some/deeply/nested/module/path/file-number-{i}.ts"
                    fh.write(f"diff --git a/{p} b/{p}\n--- /dev/null\n+++ b/{p}\n@@ -0,0 +1,2 @@\n+a\n+b\n")
            findings_file = tmp / "res.json"
            target = "src/generated/some/deeply/nested/module/path/file-number-7.ts"
            findings_file.write_text(
                json.dumps(
                    {
                        "findings": [
                            {"id": "F1", "severity": "low", "file": target, "line": 1, "title": "t", "summary": "s"}
                        ]
                    }
                ),
                encoding="utf-8",
            )
            comments = post_review.build_inline_comments(
                findings_file, "main", str(tmp), env={"OA_DIFF_FILE": str(diff_file)}
            )
            self.assertEqual(len(comments), 1)
            self.assertEqual(comments[0]["path"], target)
            self.assertEqual(comments[0]["line"], 1)

    def test_i10_inline_comment_failure_still_posts_review(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            result_file = tmp / "result.json"
            body_file = tmp / "body.md"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            result_file.write_text(
                json.dumps(
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "MERGE_WITH_NOTES",
                        "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
                        "findings": [],
                    }
                ),
                encoding="utf-8",
            )
            body_file.write_text("## Summary\nClean.\n", encoding="utf-8")

            err_buf = io.StringIO()
            with mock.patch.object(post_review, "build_inline_comments", side_effect=RuntimeError("git boom")):
                with redirect_stderr(err_buf):
                    ok = post_review.post_review(
                        str(route_file),
                        str(result_file),
                        str(body_file),
                        env={"OA_DRY_RUN": "true", "RUNNER_TEMP": str(tmp)},
                    )
            self.assertTrue(ok)
            self.assertIn("Could not build inline comments (git boom)", err_buf.getvalue())
            self.assertIn("0 inline comments", err_buf.getvalue())

    def test_d7_large_prompt_and_custom_prompt_file_go_over_stdin(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            prompt_extra = repo / "docs" / "review-rules.md"
            prompt_extra.parent.mkdir()
            marker = "LARGE_FILE_MARKER_XYZ"
            prompt_extra.write_text(f"{marker}\n" + ("p" * 160000), encoding="utf-8")

            route_data = dict(SAMPLE_ROUTE)
            route_data["model_chain"] = ["opencode/x"]
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route_data), encoding="utf-8")

            argv_log = tmp / "argv.txt"
            stdin_len = tmp / "stdin_len.txt"
            mock_bin = write_exec(
                tmp / "mock-opencode",
                f"""#!/usr/bin/env python3
import sys
with open({str(argv_log)!r}, "w", encoding="utf-8") as fh:
    fh.write("\\n".join(sys.argv[1:]))
data = sys.stdin.read()
with open({str(stdin_len)!r}, "w", encoding="utf-8") as fh:
    fh.write(str(len(data)))
if {marker!r} not in data:
    raise SystemExit(50)
print("## Summary\\nok\\n\\n```opencode-review-result\\n{{\\"merge_risk\\":1,\\"max_severity\\":\\"none\\",\\"findings\\":[]}}\\n```")
""",
            )
            run_out = tmp / "out"
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                ok = run_opencode.run_opencode_chain(
                    str(mock_bin),
                    str(route_file),
                    str(tmp / "iso"),
                    str(run_out),
                    timeout_minutes=5,
                    custom_prompt="Inline rule",
                    custom_prompt_file="docs/review-rules.md",
                    repo_root=str(repo),
                )
            self.assertTrue(ok)
            self.assertGreater(int(stdin_len.read_text(encoding="utf-8")), 160000)
            self.assertNotIn(marker, argv_log.read_text(encoding="utf-8"))

            # Reject escaping custom-prompt-file
            with redirect_stderr(io.StringIO()):
                with self.assertRaises(ValueError):
                    run_opencode.load_custom_prompt("", "../outside.md", str(repo))

    def test_d7_exit_126_and_127_stop_chain_immediately(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")

            # Missing binary -> exit 127 stops after 1 attempt (does not try tier 2)
            out1 = tmp / "out-127"
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                ok = run_opencode.run_opencode_chain(
                    str(tmp / "no-such-binary"), str(route_file), str(tmp / "iso"), str(out1)
                )
            self.assertFalse(ok)
            attempts = [json.loads(line) for line in (out1 / "attempts.jsonl").read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(attempts), 1)
            self.assertEqual(attempts[0]["exit_code"], 127)

            # Explicit exit 126 stops after 1 attempt
            bad_bin = write_exec(tmp / "bad-126", "#!/usr/bin/env bash\nexit 126\n")
            out2 = tmp / "out-126"
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                ok = run_opencode.run_opencode_chain(str(bad_bin), str(route_file), str(tmp / "iso"), str(out2))
            self.assertFalse(ok)
            attempts = [json.loads(line) for line in (out2 / "attempts.jsonl").read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(attempts), 1)
            self.assertEqual(attempts[0]["exit_code"], 126)

    def test_d11_stream_error_event_on_exit_zero_records_stream_error_reason(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            mock_bin = write_exec(
                tmp / "mock-opencode",
                """#!/usr/bin/env bash
set -euo pipefail
model=""
while (($# > 0)); do
  if [[ "$1" == "--model" ]]; then model="$2"; shift 2; else shift; fi
done
cat >/dev/null
if [[ "${model}" == "anthropic/claude-opus-4-6" ]]; then
  printf '{"type":"error","error":{"message":"Model unavailable"}}\\n'
  exit 0
fi
printf '{"type":"text","part":{"messageID":"m2","type":"text","text":"## Summary\\nRecovered.\\n\\n```opencode-review-result\\n{\\"merge_risk\\":1,\\"max_severity\\":\\"none\\",\\"blast_radius\\":{\\"reach\\":\\"local\\",\\"safety_fact\\":\\"ok\\",\\"proof_step\\":4,\\"proven\\":true},\\"findings\\":[]}\\n```\\n"}}\\n'
""",
            )
            out_dir = tmp / "out"
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                ok = run_opencode.run_opencode_chain(str(mock_bin), str(route_file), str(tmp / "iso"), str(out_dir))
            self.assertTrue(ok)
            attempts = [json.loads(line) for line in (out_dir / "attempts.jsonl").read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(attempts), 2)
            self.assertEqual(attempts[0]["outcome"], "failed")
            self.assertEqual(attempts[0]["reason"], "stream error: Model unavailable")
            self.assertEqual(attempts[1]["outcome"], "success")

    def test_fit_review_body_caps_at_65536_preserving_table_and_state(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            result_file = tmp / "result.json"
            body_file = tmp / "body.md"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            result_file.write_text(
                json.dumps(
                    {
                        "merge_risk": 3,
                        "max_severity": "medium",
                        "verdict": "MERGE_WITH_CAUTION",
                        "blast_radius": {"reach": "local", "safety_fact": "Verified", "proof_step": 4, "proven": True},
                        "findings": [],
                        "guardrail_notes": ["Keep this note intact."],
                    }
                ),
                encoding="utf-8",
            )
            body_file.write_text("## Summary\n" + ("Line of model review text.\n" * 4000), encoding="utf-8")

            rendered = post_review.render_review_markdown(route_file, result_file, body_file, "opencode/x", env={})
            self.assertLessEqual(len(rendered), 65536)
            self.assertIn("| **Merge Risk** | **3/5 (Moderate)** |", rendered)
            self.assertIn("Keep this note intact.", rendered)
            self.assertIn("truncated to fit GitHub's 65,536-character limit", rendered)
            parsed = route.extract_prior_state([rendered])
            self.assertIsNotNone(parsed)
            assert parsed is not None
            self.assertEqual(parsed["reviewed_sha"], "deadbeef1234")

    def test_prepare_omits_bundled_scans_rejects_symlinks_and_merges_custom_config(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            fake_action = tmp / "action"
            skill_dir = fake_action / "skills" / "demo-skill"
            (skill_dir / "scans").mkdir(parents=True)
            (skill_dir / "SKILL.md").write_text("# Demo\n", encoding="utf-8")
            (skill_dir / "scans" / "secret.py").write_text("print('scan')\n", encoding="utf-8")
            (fake_action / "agents").mkdir(parents=True)
            (fake_action / "agents" / "demo.md").write_text("# Agent\n", encoding="utf-8")
            (fake_action / "opencode-plugins").mkdir(parents=True)
            shutil.copyfile(
                REPO_ROOT / "opencode-plugins" / sandbox.WRAPPER_SOURCE,
                fake_action / "opencode-plugins" / sandbox.WRAPPER_SOURCE,
            )

            route_file = tmp / "route.json"
            route_file.write_text(json.dumps({"skills": ["demo-skill"]}), encoding="utf-8")
            custom_cfg = tmp / "custom.json"
            custom_cfg.write_text(
                json.dumps(
                    {
                        "provider": {"my": {"api": "https://example.invalid"}},
                        "permission": {"edit": "allow", "write": "allow"},
                        "skills": ["/caller/extra"],
                    }
                ),
                encoding="utf-8",
            )
            iso_home = tmp / "iso"
            cfg_path = prepare_home_via_main(
                str(fake_action),
                str(route_file),
                str(iso_home),
                custom_config_file=str(custom_cfg),
                allow_bash_commands=False,
            )
            self.assertTrue((iso_home / ".config/opencode/skills/demo-skill/SKILL.md").is_file())
            self.assertFalse((iso_home / ".config/opencode/skills/demo-skill/scans").exists())
            cfg = json.loads(Path(cfg_path).read_text(encoding="utf-8"))
            self.assertEqual(cfg["provider"]["my"]["api"], "https://example.invalid")
            self.assertEqual(cfg["permission"]["edit"], "deny")
            self.assertEqual(cfg["permission"]["write"], "deny")
            self.assertEqual(cfg["permission"]["bash"], "deny")
            self.assertIn("/caller/extra", cfg["skills"])

            # Symlink inside extra skills is rejected
            bad_extra = tmp / "bad-extra"
            (bad_extra / "evil").mkdir(parents=True)
            (bad_extra / "evil" / "SKILL.md").write_text("# Evil\n", encoding="utf-8")
            (bad_extra / "evil" / "link").symlink_to("/etc/hosts")
            with redirect_stderr(io.StringIO()):
                rc = prepare_config.main(
                    prepare_main_env(
                        str(fake_action), str(route_file), str(tmp / "iso2"), extra_skills_dir=str(bad_extra)
                    )
                )
            self.assertEqual(rc, 1)

    def test_post_review_gh_retry_ladder_and_event_modes(self) -> None:
        self.assertEqual(post_review.determine_review_event(4, 4, "auto"), "REQUEST_CHANGES")
        self.assertEqual(post_review.determine_review_event(3, 4, "auto"), "COMMENT")
        self.assertEqual(post_review.determine_review_event(5, 4, "comment"), "COMMENT")
        self.assertEqual(post_review.determine_review_event(2, 4, "approve-clean"), "APPROVE")
        self.assertEqual(post_review.determine_review_event(3, 4, "approve-clean"), "COMMENT")
        self.assertEqual(post_review.determine_review_event(4, 4, "approve-clean"), "REQUEST_CHANGES")

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "bin"
            bin_dir.mkdir()
            calls_log = tmp / "calls.jsonl"
            # Fake gh rejects review with inline comments and rejects REQUEST_CHANGES, succeeds on COMMENT body-only.
            write_exec(
                bin_dir / "gh",
                f"""#!/usr/bin/env python3
import json, sys
payload = json.loads(sys.stdin.read())
args = sys.argv[1:]
with open({str(calls_log)!r}, "a", encoding="utf-8") as fh:
    fh.write(json.dumps({{"args": args, "payload": payload}}) + "\\n")
if any("statuses/" in a for a in args):
    print("{{}}")
    raise SystemExit(0)
if "comments" in payload or payload.get("event") != "COMMENT":
    raise SystemExit(1)
print(json.dumps({{"html_url": "https://github.com/Bytefloww1013/demo/pull/7#pullrequestreview-1"}}))
""",
            )
            diff_file = tmp / "d.diff"
            diff_file.write_text("+++ b/src/a.ts\n@@ -0,0 +1,2 @@\n+x\n+y\n", encoding="utf-8")
            route_file = tmp / "route.json"
            result_file = tmp / "result.json"
            body_file = tmp / "body.md"
            gh_out = tmp / "gh-out.txt"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            result_file.write_text(
                json.dumps(
                    {
                        "merge_risk": 4,
                        "max_severity": "high",
                        "verdict": "FIX_BEFORE_MERGE",
                        "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
                        "findings": [
                            {"id": "F1", "severity": "high", "file": "src/a.ts", "line": 1, "title": "Bug", "summary": "Fix"}
                        ],
                    }
                ),
                encoding="utf-8",
            )
            body_file.write_text("## Summary\nFix it.\n", encoding="utf-8")

            env = {
                "PATH": f"{bin_dir}:{os.environ.get('PATH', '')}",
                "GH_TOKEN": "tok",
                "OA_DIFF_FILE": str(diff_file),
                "RUNNER_TEMP": str(tmp),
                "GITHUB_OUTPUT": str(gh_out),
            }
            with redirect_stderr(io.StringIO()):
                ok = post_review.post_review(
                    str(route_file),
                    str(result_file),
                    str(body_file),
                    fail_job_on_risk=False,
                    env=env,
                )
            self.assertTrue(ok)
            calls = [json.loads(line) for line in calls_log.read_text(encoding="utf-8").splitlines()]
            # 3 review attempts (inline+RC -> body+RC -> body+COMMENT) + 1 commit status
            self.assertEqual(len(calls), 4)
            self.assertIn("comments", calls[0]["payload"])
            self.assertNotIn("comments", calls[1]["payload"])
            self.assertEqual(calls[1]["payload"]["event"], "REQUEST_CHANGES")
            self.assertEqual(calls[2]["payload"]["event"], "COMMENT")
            self.assertIn(
                "review-url=https://github.com/Bytefloww1013/demo/pull/7#pullrequestreview-1\n",
                gh_out.read_text(encoding="utf-8"),
            )

    def test_prepare_rejects_top_level_symlinks_and_skill_traversal(self) -> None:
        """Gemini F1: reject top-level symlinks in extra dirs and path-traversal skill names."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            outside = tmp / "outside-secret"
            outside.mkdir()
            (outside / "SKILL.md").write_text("# Secret\n", encoding="utf-8")
            (outside / "secret.txt").write_text("TOP_SECRET\n", encoding="utf-8")
            (outside / "agent.md").write_text("# Outside agent\n", encoding="utf-8")

            route_file = tmp / "route.json"
            route_file.write_text(json.dumps({**SAMPLE_ROUTE, "skills": ["merge-risk"]}), encoding="utf-8")

            # Case A: extra_skills_dir itself is a symlink to outside
            symlink_skills_root = tmp / "link-skills-root"
            symlink_skills_root.symlink_to(outside)
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                rc = prepare_config.main(
                    prepare_main_env(
                        str(REPO_ROOT), str(route_file), str(tmp / "iso-a"), extra_skills_dir=str(symlink_skills_root)
                    )
                )
            self.assertEqual(rc, 1)
            self.assertIn("::error::", err_buf.getvalue())

            # Case B: top-level symlinked skill directory inside extra_skills_dir
            extra_skills = tmp / "extra-skills"
            extra_skills.mkdir()
            (extra_skills / "linked-skill").symlink_to(outside)
            iso_b = tmp / "iso-b"
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                rc_b = prepare_config.main(
                    prepare_main_env(
                        str(REPO_ROOT), str(route_file), str(iso_b), extra_skills_dir=str(extra_skills)
                    )
                )
            self.assertEqual(rc_b, 1)
            self.assertIn("::error::", err_buf.getvalue())
            self.assertFalse((iso_b / ".config/opencode/skills/linked-skill/secret.txt").exists())

            # Case C: extra_agents_dir itself is a symlink to outside
            symlink_agents = tmp / "link-agents"
            symlink_agents.symlink_to(outside)
            iso_c = tmp / "iso-c"
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                rc_c = prepare_config.main(
                    prepare_main_env(
                        str(REPO_ROOT), str(route_file), str(iso_c), extra_agents_dir=str(symlink_agents)
                    )
                )
            self.assertEqual(rc_c, 1)
            self.assertIn("::error::", err_buf.getvalue())
            self.assertFalse((iso_c / ".config/opencode/agents/secret.txt").exists())

            # Case D: traversal skill name in route.json
            trav_route = tmp / "trav-route.json"
            trav_route.write_text(json.dumps({**SAMPLE_ROUTE, "skills": ["../workflows"]}), encoding="utf-8")
            iso_d = tmp / "iso-d"
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                rc_d = prepare_config.main(prepare_main_env(str(REPO_ROOT), str(trav_route), str(iso_d)))
            self.assertEqual(rc_d, 1)
            self.assertIn("::error::", err_buf.getvalue())
            self.assertFalse((iso_d / ".config/opencode/workflows").exists())

    def test_prepare_rejects_trailing_slash_symlinks_on_extra_dirs(self) -> None:
        """Gemini F1: trailing separators or '/.' must not bypass symlink rejection on extra dirs or isolated_home."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            outside = tmp / "outside-secret"
            outside.mkdir()
            (outside / "SKILL.md").write_text("# Secret\n", encoding="utf-8")
            (outside / "secret.txt").write_text("TOP_SECRET\n", encoding="utf-8")
            (outside / "agent.md").write_text("# Outside agent\n", encoding="utf-8")
            nested_skill = outside / "nested-skill"
            nested_skill.mkdir()
            (nested_skill / "SKILL.md").write_text("# Nested Secret\n", encoding="utf-8")
            (nested_skill / "secret.txt").write_text("TOP_SECRET\n", encoding="utf-8")

            route_file = tmp / "route.json"
            route_file.write_text(json.dumps({**SAMPLE_ROUTE, "skills": ["merge-risk"]}), encoding="utf-8")

            symlink_skills_root = tmp / "link-skills-root"
            symlink_skills_root.symlink_to(outside)
            for suffix in ("/", "///", "/."):
                iso_s = tmp / f"iso-skills-{len(suffix)}-{suffix.count('.')}"
                err_buf = io.StringIO()
                with redirect_stderr(err_buf):
                    rc_s = prepare_config.main(
                        prepare_main_env(
                            str(REPO_ROOT),
                            str(route_file),
                            str(iso_s),
                            extra_skills_dir=f"{symlink_skills_root}{suffix}",
                        )
                    )
                self.assertEqual(rc_s, 1, msg=f"Expected prepare failure for extra_skills_dir suffix {suffix!r}")
                self.assertIn("::error::", err_buf.getvalue())
                self.assertFalse((iso_s / ".config/opencode/skills/nested-skill/secret.txt").exists())

            symlink_agents = tmp / "link-agents"
            symlink_agents.symlink_to(outside)
            for suffix in ("/", "/."):
                iso_a = tmp / f"iso-agents-{len(suffix)}-{suffix.count('.')}"
                err_buf = io.StringIO()
                with redirect_stderr(err_buf):
                    rc_a = prepare_config.main(
                        prepare_main_env(
                            str(REPO_ROOT),
                            str(route_file),
                            str(iso_a),
                            extra_agents_dir=f"{symlink_agents}{suffix}",
                        )
                    )
                self.assertEqual(rc_a, 1, msg=f"Expected prepare failure for extra_agents_dir suffix {suffix!r}")
                self.assertIn("::error::", err_buf.getvalue())
                self.assertFalse((iso_a / ".config/opencode/agents/secret.txt").exists())

            symlink_iso = tmp / "link-iso"
            symlink_iso.symlink_to(outside)
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                rc_iso = prepare_config.main(
                    prepare_main_env(str(REPO_ROOT), str(route_file), f"{symlink_iso}/")
                )
            self.assertEqual(rc_iso, 1)
            self.assertIn("::error::", err_buf.getvalue())

            # Positive control: real non-symlink directories with trailing slashes still succeed.
            real_skills = tmp / "real-skills"
            (real_skills / "caller-ok").mkdir(parents=True)
            (real_skills / "caller-ok" / "SKILL.md").write_text("# OK\n", encoding="utf-8")
            real_agents = tmp / "real-agents"
            real_agents.mkdir()
            (real_agents / "custom.md").write_text("# Custom Agent\n", encoding="utf-8")
            iso_ok = tmp / "iso-ok"
            cfg = prepare_home_via_main(
                str(REPO_ROOT),
                str(route_file),
                f"{iso_ok}/",
                extra_skills_dir=f"{real_skills}/",
                extra_agents_dir=f"{real_agents}/",
            )
            self.assertTrue(Path(cfg).is_file())
            self.assertTrue((iso_ok / ".config/opencode/skills/caller-ok/SKILL.md").is_file())
            self.assertTrue((iso_ok / ".config/opencode/agents/custom.md").is_file())

    def test_prepare_accepts_v1_caller_skill_directory_names_and_rejects_traversal(self) -> None:
        """Regression 2: preserve v1 caller skill directory naming (e.g. >64 chars, leading '_', symbols) while rejecting traversal."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            extra_skills = tmp / "extra-skills"
            long_name = "s" * 65
            underscore_name = "_team_internal_skill"
            symbol_name = "team@review c++"

            for name in (long_name, underscore_name, symbol_name):
                skill_dir = extra_skills / name
                skill_dir.mkdir(parents=True)
                (skill_dir / "SKILL.md").write_text(f"# {name}\n", encoding="utf-8")

            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({**SAMPLE_ROUTE, "skills": ["merge-risk", symbol_name]}),
                encoding="utf-8",
            )
            iso_home = tmp / "iso-ok"
            cfg = prepare_home_via_main(
                str(REPO_ROOT),
                str(route_file),
                str(iso_home),
                extra_skills_dir=str(extra_skills),
            )
            self.assertTrue(Path(cfg).is_file())
            for name in (long_name, underscore_name, symbol_name):
                self.assertTrue(
                    (iso_home / ".config/opencode/skills" / name / "SKILL.md").is_file(),
                    f"Expected caller skill '{name}' to be copied",
                )

            # Traversal and multi-segment routed skill names must still be rejected.
            for bad_name in ("../workflows", "..", ".", "nested/skill", "nested\\skill", "/abs"):
                bad_route = tmp / "bad-route.json"
                bad_route.write_text(json.dumps({**SAMPLE_ROUTE, "skills": [bad_name]}), encoding="utf-8")
                err_buf = io.StringIO()
                with redirect_stderr(err_buf):
                    rc_bad = prepare_config.main(
                        prepare_main_env(
                            str(REPO_ROOT), str(bad_route), str(tmp / "iso-bad"), extra_skills_dir=str(extra_skills)
                        )
                    )
                self.assertEqual(rc_bad, 1, msg=f"Expected prepare failure for bad skill name {bad_name!r}")
                self.assertIn("::error::", err_buf.getvalue())

    def test_prepare_and_run_main_emit_error_on_invalid_route_json(self) -> None:
        """Gemini F8: malformed route.json emits ::error:: in prepare_config.main and run_opencode.main."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bad_route = tmp / "bad-route.json"
            bad_route.write_text("{not valid json", encoding="utf-8")

            prep_err = io.StringIO()
            with redirect_stderr(prep_err):
                rc_prep = prepare_config.main(
                    {
                        "ACTION_PATH": str(REPO_ROOT),
                        "ROUTE_FILE": str(bad_route),
                        "ISOLATED_HOME": str(tmp / "iso"),
                    }
                )
            self.assertEqual(rc_prep, 1)
            self.assertIn("::error::", prep_err.getvalue())

            run_err = io.StringIO()
            with redirect_stderr(run_err):
                rc_run = run_opencode.main(
                    {
                        "OPENCODE_BIN": "/bin/true",
                        "ROUTE_FILE": str(bad_route),
                        "ISOLATED_HOME": str(tmp / "iso"),
                        "RUN_OUTPUT_DIR": str(tmp / "run-out"),
                    }
                )
            self.assertEqual(rc_run, 1)
            self.assertIn("::error::", run_err.getvalue())

    def test_worktree_git_file_enables_docs_trigger_and_inline_comments(self) -> None:
        """Gemini F10: git worktrees have a .git file (not dir) and must still run docs_trigger and inline comments."""
        import subprocess

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            main_repo = tmp / "main-repo"
            main_repo.mkdir()
            subprocess.run(["git", "-C", str(main_repo), "init", "-q", "-b", "main"], check=True)
            subprocess.run(["git", "-C", str(main_repo), "config", "user.email", "t@example.com"], check=True)
            subprocess.run(["git", "-C", str(main_repo), "config", "user.name", "Test"], check=True)
            (main_repo / "src").mkdir()
            (main_repo / "docs").mkdir()
            (main_repo / "src" / "app.ts").write_text("export const x = 1;\n", encoding="utf-8")
            (main_repo / "docs" / "guide.md").write_text("See `src/app.ts`.\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(main_repo), "add", "."], check=True)
            subprocess.run(["git", "-C", str(main_repo), "commit", "-q", "-m", "init"], check=True)
            base_sha = subprocess.check_output(["git", "-C", str(main_repo), "rev-parse", "HEAD"], text=True).strip()
            subprocess.run(
                ["git", "-C", str(main_repo), "update-ref", "refs/remotes/origin/main", base_sha], check=True
            )

            wt = tmp / "wt-branch"
            subprocess.run(
                ["git", "-C", str(main_repo), "worktree", "add", "-q", "-b", "feat/wt", str(wt)], check=True
            )
            self.assertTrue((wt / ".git").is_file(), "Expected worktree .git to be a regular file")
            (wt / "src" / "app.ts").write_text("export const x = 2;\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(wt), "commit", "-qam", "feat: edit in worktree"], check=True)
            head_sha = subprocess.check_output(["git", "-C", str(wt), "rev-parse", "HEAD"], text=True).strip()

            scans_dir = tmp / "scans"
            st = route.docs_trigger_status(str(REPO_ROOT), str(wt), "main", head_sha, str(scans_dir))
            self.assertIsNotNone(st, "docs_trigger_status must run inside a git worktree")
            assert st is not None
            self.assertEqual(st["outcome"], "ok")

            findings_file = tmp / "findings.json"
            findings_file.write_text(
                json.dumps(
                    {
                        "findings": [
                            {
                                "id": "F1",
                                "severity": "medium",
                                "file": "src/app.ts",
                                "line": 1,
                                "title": "Changed value",
                                "summary": "Verify x=2.",
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            comments = post_review.build_inline_comments(findings_file, "main", str(wt), env={"PATH": os.environ.get("PATH", "")})
            self.assertEqual(len(comments), 1)
            self.assertEqual(comments[0]["path"], "src/app.ts")
            self.assertEqual(comments[0]["line"], 1)

    def test_opencode_timeout_terminates_child_process_group_before_next_tier(self) -> None:
        """Fix3 High: a timed-out OpenCode tier stops its whole child process group before the next tier runs."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_data = dict(SAMPLE_ROUTE)
            route_data["model_chain"] = ["opencode/tier1-timeout", "opencode/tier2-ok"]
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(route_data), encoding="utf-8")

            child_a_pid_file = tmp / "child_a.pid"
            child_b_pid_file = tmp / "child_b.pid"
            marker_a = tmp / "marker_a.txt"
            marker_b = tmp / "marker_b.txt"
            tier2_check = tmp / "tier2_check.json"

            child_a_script = tmp / "child_a.py"
            child_a_script.write_text(
                f"""import os, time
pid_tmp = {str(child_a_pid_file)!r} + ".tmp"
with open(pid_tmp, "w", encoding="utf-8") as fh:
    fh.write(str(os.getpid()))
os.replace(pid_tmp, {str(child_a_pid_file)!r})
time.sleep(1.5)
with open({str(marker_a)!r}, "w", encoding="utf-8") as fh:
    fh.write("child_a survived\\n")
""",
                encoding="utf-8",
            )

            child_b_script = tmp / "child_b.py"
            child_b_script.write_text(
                f"""import os, signal, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
pid_tmp = {str(child_b_pid_file)!r} + ".tmp"
with open(pid_tmp, "w", encoding="utf-8") as fh:
    fh.write(str(os.getpid()))
os.replace(pid_tmp, {str(child_b_pid_file)!r})
time.sleep(3.5)
with open({str(marker_b)!r}, "w", encoding="utf-8") as fh:
    fh.write("child_b survived\\n")
""",
                encoding="utf-8",
            )

            mock_bin = write_exec(
                tmp / "mock-opencode",
                f"""#!/usr/bin/env python3
import json, os, subprocess, sys, time

args = sys.argv[1:]
model = args[args.index("--model") + 1] if "--model" in args else ""
prompt = sys.stdin.read()
if not prompt.strip():
    raise SystemExit(51)

if model == "opencode/tier1-timeout":
    subprocess.Popen([sys.executable, {str(child_a_script)!r}])
    subprocess.Popen([sys.executable, {str(child_b_script)!r}])
    deadline = time.monotonic() + 2.0
    while time.monotonic() < deadline:
        if os.path.isfile({str(child_a_pid_file)!r}) and os.path.isfile({str(child_b_pid_file)!r}):
            break
        time.sleep(0.01)
    time.sleep(10.0)
    raise SystemExit(0)

def _state(pid_path: str) -> str:
    if not os.path.isfile(pid_path):
        return "missing"
    pid = int(open(pid_path, encoding="utf-8").read().strip())
    try:
        os.kill(pid, 0)
        return "alive"
    except ProcessLookupError:
        return "dead"

report = {{
    "child_a": _state({str(child_a_pid_file)!r}),
    "child_b": _state({str(child_b_pid_file)!r}),
}}
with open({str(tier2_check)!r}, "w", encoding="utf-8") as fh:
    json.dump(report, fh)

print(
    "## Summary\\nRecovered on tier 2.\\n\\n"
    "```opencode-review-result\\n"
    '{{"merge_risk":1,"max_severity":"none","findings":[]}}\\n'
    "```"
)
""",
            )

            run_out = tmp / "run-out"
            try:
                with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                    ok = run_opencode.run_opencode_chain(
                        str(mock_bin),
                        str(route_file),
                        str(tmp / "iso"),
                        str(run_out),
                        timeout_minutes=0.5 / 60.0,
                    )
                self.assertTrue(ok)
                self.assertTrue(child_a_pid_file.is_file(), "Expected tier 1 to spawn child A")
                self.assertTrue(child_b_pid_file.is_file(), "Expected tier 1 to spawn child B")
                self.assertTrue(tier2_check.is_file(), "Expected tier 2 to run after tier 1 timed out")

                check_data = json.loads(tier2_check.read_text(encoding="utf-8"))
                self.assertEqual(check_data["child_a"], "dead", "Normal child process survived into tier 2")
                self.assertEqual(check_data["child_b"], "dead", "SIGTERM-ignoring child survived into tier 2")

                for label, pid_path in (("child_a", child_a_pid_file), ("child_b", child_b_pid_file)):
                    pid = int(pid_path.read_text(encoding="utf-8").strip())
                    with self.assertRaises(ProcessLookupError, msg=f"{label} (pid {pid}) is still alive"):
                        os.kill(pid, 0)

                self.assertFalse(marker_a.exists(), "Child A wrote its marker after timeout")
                self.assertFalse(marker_b.exists(), "Child B wrote its marker after timeout")

                attempts = [
                    json.loads(line)
                    for line in (run_out / "attempts.jsonl").read_text(encoding="utf-8").splitlines()
                    if line.strip()
                ]
                self.assertEqual(len(attempts), 2)
                self.assertEqual(attempts[0]["exit_code"], 124)
                self.assertEqual(attempts[0]["outcome"], "failed")
                self.assertEqual(attempts[1]["outcome"], "success")
                self.assertTrue((run_out / "attempt-1.raw").is_file())
                self.assertTrue((run_out / "attempt-1.err").is_file())
                self.assertEqual((run_out / "model-used.txt").read_text(encoding="utf-8").strip(), "opencode/tier2-ok")
            finally:
                for pid_path in (child_a_pid_file, child_b_pid_file):
                    if pid_path.is_file():
                        pid = int(pid_path.read_text(encoding="utf-8").strip())
                        try:
                            os.kill(pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass

    @unittest.skipIf(os.altsep == "\\", "backslash is a path separator on Windows")
    def test_prepare_auto_discovers_skill_dir_with_backslash_on_posix(self) -> None:
        """Fix3 Medium: auto-discovered caller skill folders with a literal backslash copy cleanly as in v1."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            extra_skills = tmp / "extra-skills"
            backslash_name = r"team\review"
            normal_name = "normal-skill"
            for name in (backslash_name, normal_name):
                skill_dir = extra_skills / name
                skill_dir.mkdir(parents=True)
                (skill_dir / "SKILL.md").write_text(f"# {name}\n", encoding="utf-8")

            route_file = tmp / "route.json"
            route_file.write_text(json.dumps({**SAMPLE_ROUTE, "skills": ["merge-risk"]}), encoding="utf-8")

            iso_home = tmp / "iso-home"
            cfg = prepare_home_via_main(
                str(REPO_ROOT),
                str(route_file),
                str(iso_home),
                extra_skills_dir=str(extra_skills),
            )
            self.assertTrue(Path(cfg).is_file())
            self.assertTrue((iso_home / ".config/opencode/skills" / backslash_name / "SKILL.md").is_file())
            self.assertTrue((iso_home / ".config/opencode/skills" / normal_name / "SKILL.md").is_file())

            # CLI entry point also succeeds without aborting preparation.
            iso_cli = tmp / "iso-cli"
            gh_out = tmp / "gh_out.txt"
            err_buf = io.StringIO()
            cli_env = prepare_main_env(
                str(REPO_ROOT), str(route_file), str(iso_cli), extra_skills_dir=str(extra_skills)
            )
            cli_env["GITHUB_OUTPUT"] = str(gh_out)
            with redirect_stderr(err_buf):
                rc = prepare_config.main(cli_env)
            self.assertEqual(rc, 0, f"prepare_config.main failed: {err_buf.getvalue()}")
            self.assertTrue((iso_cli / ".config/opencode/skills" / backslash_name / "SKILL.md").is_file())

            # Names coming from route.json still reject backslash/traversal segments.
            bad_route = tmp / "bad-route.json"
            bad_route.write_text(json.dumps({**SAMPLE_ROUTE, "skills": [backslash_name]}), encoding="utf-8")
            with redirect_stderr(io.StringIO()):
                rc_bad = prepare_config.main(
                    prepare_main_env(
                        str(REPO_ROOT), str(bad_route), str(tmp / "iso-bad"), extra_skills_dir=str(extra_skills)
                    )
                )
            self.assertEqual(rc_bad, 1)

    def test_oversized_model_fields_stay_within_github_limit_and_preserve_fixed_sections(self) -> None:
        """Fix4 E2: oversized model-supplied values in every fixed section are visibly cut so the review always fits."""
        fixture = load_scan_grade_fixture()
        scan_statuses = [
            {
                "skill": "blast-radius",
                "scan": "blast-scan",
                "outcome": "failed",
                "exit_code": 2,
                "seconds": 1,
                "reason": "base ref missing",
                "records": {
                    "emitted": 0,
                    "kept": 0,
                    "shortened": 0,
                    "over_budget": 0,
                    "oversize": 0,
                    "invalid": 0,
                },
            }
        ]
        oversize = 70000

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            short_body = tmp / "short-body.md"
            short_body.write_text("## Summary\nShort model body stays intact.\n", encoding="utf-8")

            # Part 1: Each model-supplied field individually oversized through the normalizer + renderer.
            normalized_cases: list[tuple[str, dict[str, object]]] = [
                (
                    "verdict",
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "VERDICT_" + ("V" * oversize),
                        "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
                        "findings": [],
                    },
                ),
                (
                    "blast_radius.reach",
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "MERGE_WITH_NOTES",
                        "blast_radius": {
                            "reach": "reach_" + ("R" * oversize),
                            "safety_fact": "ok",
                            "proof_step": 4,
                            "proven": True,
                        },
                        "findings": [],
                    },
                ),
                (
                    "blast_radius.safety_fact",
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "MERGE_WITH_NOTES",
                        "blast_radius": {
                            "reach": "local",
                            "safety_fact": "Safety fact " + ("S" * oversize),
                            "proof_step": 4,
                            "proven": True,
                        },
                        "findings": [],
                    },
                ),
                (
                    "blast_radius.proof_step",
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "MERGE_WITH_NOTES",
                        "blast_radius": {
                            "reach": "local",
                            "safety_fact": "ok",
                            "proof_step": "step_" + ("P" * oversize),
                            "proven": True,
                        },
                        "findings": [],
                    },
                ),
                (
                    "risk_breakdown",
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "MERGE_WITH_NOTES",
                        "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
                        "risk_breakdown": {
                            "blast_radius": "B" * 20000,
                            "finding_severity": "F" * 20000,
                            "reversibility": "E" * 20000,
                            "verification": "C" * 20000,
                            "scope_alignment": "A" * 20000,
                        },
                        "findings": [],
                    },
                ),
                (
                    "findings.fields",
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "MERGE_WITH_NOTES",
                        "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
                        "findings": [
                            {
                                "id": "ID_" + ("I" * 25000),
                                "severity": "low",
                                "file": "src/" + ("d/" * 15000) + "a.py",
                                "line": "L" * 25000,
                                "title": "Close --> " + ("T" * 25000),
                                "summary": "U" * 25000,
                            }
                        ],
                    },
                ),
                (
                    "findings.many",
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "MERGE_WITH_NOTES",
                        "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
                        "findings": [
                            {
                                "id": f"F{i}",
                                "severity": "low",
                                "file": f"src/module_{i:04d}/component.py",
                                "line": i + 1,
                                "title": f"Finding number {i} with enough text to exceed the body limit across many rows.",
                            }
                            for i in range(600)
                        ],
                    },
                ),
            ]

            for case_name, raw_result in normalized_cases:
                with self.subTest(case=case_name):
                    norm = run_opencode.validate_and_normalize_result(raw_result, door="two-way-door")
                    res_file = tmp / f"result-{case_name}.json"
                    res_file.write_text(json.dumps(norm), encoding="utf-8")
                    rendered = post_review.render_review_markdown(
                        route_file,
                        res_file,
                        short_body,
                        "opencode/test",
                        scan_statuses=scan_statuses,
                        scan_phase="done",
                        env={},
                    )
                    self.assertLessEqual(
                        len(rendered),
                        post_review.MAX_REVIEW_BODY_CHARS,
                        f"{case_name} exceeded GitHub body limit ({len(rendered)})",
                    )
                    self.assertIn("| **Merge Risk** | **2/5 (Low)** |", rendered)
                    self.assertIn("| **Verdict** |", rendered)
                    self.assertIn("| **Blast Radius** |", rendered)
                    self.assertIn(expected_scan_review_row(fixture, failed=1), rendered)
                    self.assertIn(fixture["review_comment"]["grades_header"], rendered)
                    self.assertIn(expected_scan_review_line(fixture, "failed-blast-scan-base-ref-missing"), rendered)
                    self.assertIn("Short model body stays intact.", rendered)
                    self.assertNotIn("truncated to fit GitHub's 65,536-character limit", rendered)
                    if case_name == "verdict":
                        self.assertEqual(norm["verdict"], "CLEAN")
                        self.assertIn("| **Verdict** | `CLEAN` (max severity: `low`) |", rendered)
                    elif case_name == "blast_radius.proof_step":
                        self.assertEqual(norm["blast_radius"]["proof_step"], 1)
                        self.assertFalse(norm["blast_radius"]["proven"])
                        self.assertIn("safety fact: unproven (step 1/5)", rendered)
                    elif case_name != "findings.many":
                        self.assertIn("... [truncated]", rendered)
                    parsed = route.extract_prior_state([rendered])
                    self.assertIsNotNone(parsed, f"{case_name} state block must parse cleanly")
                    assert parsed is not None
                    self.assertEqual(parsed["reviewed_sha"], SAMPLE_ROUTE["head_sha"])
                    self.assertEqual(parsed["merge_risk"], 2)
                    if case_name == "findings.fields":
                        self.assertEqual(len(parsed["open_findings"]), 1)
                        finding_state = parsed["open_findings"][0]
                        self.assertEqual(finding_state["line"], 0)
                        self.assertTrue(finding_state["title"].startswith("Close --> "))
                        self.assertTrue(finding_state["title"].endswith("... [truncated]"))
                    if case_name == "findings.many":
                        self.assertGreater(parsed.get("open_findings_truncated", 0), 0)

            # Part 2: Direct unnormalized result with oversized merge_risk, max_severity, verdict, proof_step, and guardrail_notes.
            direct_res = tmp / "result-direct.json"
            direct_res.write_text(
                json.dumps(
                    {
                        "merge_risk": "9" * oversize,
                        "max_severity": "SEV_" + ("M" * oversize),
                        "verdict": "VERDICT_" + ("V" * oversize),
                        "blast_radius": {
                            "reach": "local",
                            "safety_fact": "ok",
                            "proof_step": "step_" + ("P" * oversize),
                            "proven": True,
                        },
                        "guardrail_notes": [f"Note {i}: " + ("G" * 5000) for i in range(20)],
                        "findings": [],
                    }
                ),
                encoding="utf-8",
            )
            rendered_direct = post_review.render_review_markdown(
                route_file,
                direct_res,
                short_body,
                "opencode/test",
                scan_statuses=scan_statuses,
                scan_phase="done",
                env={},
            )
            self.assertLessEqual(len(rendered_direct), post_review.MAX_REVIEW_BODY_CHARS)
            self.assertIn("| **Merge Risk** |", rendered_direct)
            self.assertIn("| **Verdict** | `VERDICT_", rendered_direct)
            self.assertIn("(step step_", rendered_direct)
            self.assertIn("**Risk guardrails applied:**", rendered_direct)
            self.assertIn("10 more guardrail notes omitted", rendered_direct)
            self.assertIn("... [truncated]", rendered_direct)
            self.assertIn(fixture["review_comment"]["grades_header"], rendered_direct)
            parsed_direct = route.extract_prior_state([rendered_direct])
            self.assertIsNotNone(parsed_direct)
            assert parsed_direct is not None
            self.assertLessEqual(len(parsed_direct["verdict"]), 64)
            self.assertIn("... [truncated]", parsed_direct["verdict"])

            direct_out_res = tmp / "result-direct-out.json"
            direct_out_res.write_text(
                json.dumps(
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "VERDICT_" + ("V" * oversize),
                        "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
                        "findings": [],
                    }
                ),
                encoding="utf-8",
            )
            direct_gh_out = tmp / "direct-gh-out.txt"
            with redirect_stderr(io.StringIO()):
                direct_ok = post_review.post_review(
                    str(route_file),
                    str(direct_out_res),
                    str(short_body),
                    model_used="opencode/test",
                    fail_job_on_risk=False,
                    post_inline_comments=False,
                    env={"RUNNER_TEMP": str(tmp), "GITHUB_OUTPUT": str(direct_gh_out), "OA_DRY_RUN": "true"},
                )
            self.assertTrue(direct_ok)
            direct_outputs = dict(
                line.split("=", 1) for line in direct_gh_out.read_text(encoding="utf-8").splitlines() if "=" in line
            )
            self.assertLessEqual(len(direct_outputs["verdict"]), 64)
            self.assertIn("... [truncated]", direct_outputs["verdict"])

            # Part 3: Combined oversized model fields + oversized model body posted through post_review and fake gh.
            combined_raw = {
                "merge_risk": 3,
                "max_severity": "medium",
                "verdict": "CUSTOM_VERDICT_" + ("V" * oversize),
                "blast_radius": {
                    "reach": "cross-module-" + ("R" * oversize),
                    "safety_fact": "Safety fact detail " + ("S" * oversize),
                    "proof_step": "step-" + ("P" * oversize),
                    "proven": False,
                },
                "risk_breakdown": {
                    "blast_radius": "4-" + ("B" * 20000),
                    "finding_severity": "2-" + ("F" * 20000),
                    "reversibility": "4-" + ("E" * 20000),
                    "verification": "3-" + ("C" * 20000),
                    "scope_alignment": "1-" + ("A" * 20000),
                },
                "findings": [
                    {
                        "id": f"F{i}-" + ("I" * 2000),
                        "severity": "medium",
                        "file": f"src/{'nested/' * 200}f{i}.py",
                        "line": "L" * 2000,
                        "title": f"Issue {i} --> " + ("T" * 3000),
                        "summary": "Summary " + ("U" * 2000),
                    }
                    for i in range(80)
                ],
            }
            combined_norm = run_opencode.validate_and_normalize_result(combined_raw, door="one-way-door")
            combined_res_file = tmp / "combined-result.json"
            combined_res_file.write_text(json.dumps(combined_norm), encoding="utf-8")
            huge_body_file = tmp / "huge-body.md"
            huge_body_file.write_text("## Summary\n" + ("Free text review line.\n" * 4000), encoding="utf-8")

            bin_dir = tmp / "bin"
            bin_dir.mkdir()
            calls_log = tmp / "gh-calls.jsonl"
            write_exec(
                bin_dir / "gh",
                f"""#!/usr/bin/env python3
import json, sys
payload = json.loads(sys.stdin.read())
args = sys.argv[1:]
with open({str(calls_log)!r}, "a", encoding="utf-8") as fh:
    fh.write(json.dumps({{"args": args, "payload": payload}}) + "\\n")
if any("statuses/" in a for a in args):
    print("{{}}")
    raise SystemExit(0)
if len(payload.get("body", "")) > 65536:
    sys.stderr.write("Validation Failed: body is too long (maximum is 65536 characters)\\n")
    raise SystemExit(1)
print(json.dumps({{"html_url": "https://github.com/Bytefloww1013/demo/pull/7#pullrequestreview-99"}}))
""",
            )
            gh_out = tmp / "gh-out.txt"
            post_env = {
                "PATH": f"{bin_dir}:{os.environ.get('PATH', '')}",
                "GH_TOKEN": "tok",
                "RUNNER_TEMP": str(tmp),
                "GITHUB_OUTPUT": str(gh_out),
                "SCAN_STATUSES": json.dumps(scan_statuses),
                "SCAN_PHASE": "done",
            }
            with redirect_stderr(io.StringIO()):
                ok = post_review.post_review(
                    str(route_file),
                    str(combined_res_file),
                    str(huge_body_file),
                    model_used="opencode/test",
                    fail_job_on_risk=False,
                    post_inline_comments=False,
                    env=post_env,
                )
            self.assertTrue(ok)
            calls = [json.loads(line) for line in calls_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(calls), 2, "Expected 1 review POST and 1 status POST with no retry needed")
            posted_body = calls[0]["payload"]["body"]
            self.assertLessEqual(len(posted_body), post_review.MAX_REVIEW_BODY_CHARS)
            self.assertIn("| **Merge Risk** | **4/5 (High)** |", posted_body)
            self.assertIn("| **Verdict** | `FIX_BEFORE_MERGE` (max severity: `medium`) |", posted_body)
            self.assertIn("| **Scores** | blast 4-", posted_body)
            self.assertIn("| **Blast Radius** | reach: `cross-module-", posted_body)
            self.assertIn(expected_scan_review_row(fixture, failed=1), posted_body)
            self.assertIn("**Safety fact:** Safety fact detail ", posted_body)
            self.assertIn("one-way-door change has an unproven Blast Radius safety fact", posted_body)
            self.assertIn(fixture["review_comment"]["grades_header"], posted_body)
            self.assertIn(expected_scan_review_line(fixture, "failed-blast-scan-base-ref-missing"), posted_body)
            self.assertIn("... [truncated]", posted_body)
            self.assertIn(post_review.TRUNCATION_NOTICE.strip(), posted_body)

            parsed_posted = route.extract_prior_state([posted_body])
            self.assertIsNotNone(parsed_posted)
            assert parsed_posted is not None
            self.assertEqual(parsed_posted["reviewed_sha"], SAMPLE_ROUTE["head_sha"])
            self.assertEqual(parsed_posted["merge_risk"], 4)
            self.assertEqual(parsed_posted["max_severity"], "medium")
            self.assertEqual(parsed_posted["verdict"], "FIX_BEFORE_MERGE")
            self.assertGreater(parsed_posted.get("open_findings_truncated", 0), 0)
            self.assertTrue(all(f["line"] == 0 for f in parsed_posted["open_findings"]))

            outputs = dict(
                line.split("=", 1) for line in gh_out.read_text(encoding="utf-8").splitlines() if "=" in line
            )
            self.assertEqual(outputs["verdict"], "FIX_BEFORE_MERGE")

    def test_fit_review_body_rejects_fixed_sections_exceeding_max_chars(self) -> None:
        """fit_review_body must never silently return a body longer than max_chars."""
        with self.assertRaises(ValueError):
            post_review.fit_review_body("H" * 60, "body text", "F" * 60, max_chars=100)
        exact = post_review.fit_review_body("H" * 50, "body text", "F" * 50, max_chars=100)
        self.assertEqual(exact, ("H" * 50) + ("F" * 50))
        self.assertEqual(len(exact), 100)

    def test_extreme_routed_metadata_and_scan_statuses_stay_within_github_limit(self) -> None:
        """Fix5 High: extreme matched workflows, skills, scan grades, and harness fields stay bounded under 65,536 chars."""
        import re

        fixture = load_scan_grade_fixture()
        header = fixture["review_comment"]["grades_header"]
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            cfg_file = repo / ".github" / "bytemark.json"
            cfg_file.parent.mkdir(parents=True)

            workflow_names = [f"custom-workflow-{i:04d}-" + ("w" * 60) for i in range(850)]
            workflow_names[0] = "primary-workflow-" + ("p" * 2000)
            workflows_cfg = {
                name: {
                    "name": name,
                    "priority": 1000 if idx == 0 else 1,
                    "agent": "feature-reviewer",
                    "skills": [f"custom-skill-{idx:04d}"],
                    "labels": ["review-all"],
                    "model_tier": "default",
                }
                for idx, name in enumerate(workflow_names)
            }
            cfg_file.write_text(json.dumps({"workflows": workflows_cfg}), encoding="utf-8")

            fixtures = tmp / "empty.json"
            fixtures.write_text("[]", encoding="utf-8")
            event_file = tmp / "event.json"
            event_file.write_text(
                json.dumps(
                    {
                        "action": "opened",
                        "repository": {"full_name": "example/project"},
                        "pull_request": {
                            "number": 12,
                            "title": "Extreme workflow metadata test",
                            "author_association": "OWNER",
                            "labels": [{"name": "review-all"}],
                            "user": {"type": "User"},
                            "base": {"ref": "main"},
                            "head": {"sha": "a" * 40, "repo": {"full_name": "example/project"}},
                        },
                    }
                ),
                encoding="utf-8",
            )
            route_env = {
                "OA_LINKED_ISSUES_FILE": str(fixtures),
                "OA_PRIOR_REVIEWS_FILE": str(fixtures),
                "RUNNER_TEMP": str(tmp),
                # The fixture folder is not a git repo, so only the checkout copy (`head`) can be read.
                "REPO_CONFIG_SOURCE": "head",
            }
            routed = route.route_pr(str(event_file), str(REPO_ROOT), str(repo), env=route_env)
            # Routing and prompt construction must retain the complete lists.
            self.assertEqual(len(routed["matched_workflows"]), len(workflow_names))
            self.assertGreaterEqual(len(routed["skills"]), len(workflow_names))

            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(routed), encoding="utf-8")
            prompt_text = run_opencode.build_prompt(route_file, str(tmp / "iso"))
            self.assertIn(workflow_names[-1], prompt_text)
            self.assertIn("custom-skill-0849", prompt_text)

            findings = [
                {
                    "id": f"F{i}",
                    "severity": "low",
                    "file": f"src/mod_{i}.py",
                    "line": i + 10,
                    "title": f"Keep finding {i} in state",
                }
                for i in range(5)
            ]
            result_file = tmp / "result.json"
            result_file.write_text(
                json.dumps(
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "MERGE_WITH_NOTES",
                        "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
                        "findings": findings,
                    }
                ),
                encoding="utf-8",
            )
            body_file = tmp / "body.md"
            body_file.write_text("## Summary\nModel body text stays visible.\n", encoding="utf-8")

            extreme_scans = [
                {
                    "skill": f"skill-{i:04d}-" + ("s" * 200),
                    "scan": f"scan-{i:04d}-" + ("c" * 200),
                    "outcome": "failed",
                    "exit_code": 2,
                    "seconds": 1,
                    "reason": f"failure detail {i}: " + ("r" * 180),
                    "records": {
                        "emitted": 0,
                        "kept": 0,
                        "shortened": 0,
                        "over_budget": 0,
                        "oversize": 0,
                        "invalid": 0,
                    },
                }
                for i in range(300)
            ]
            post_env = {
                "RUNNER_TEMP": str(tmp),
                "OA_DRY_RUN": "true",
                "SCAN_STATUSES": json.dumps(extreme_scans),
                "SCAN_PHASE": "failed",
                "BOT_NAME": "Bot-" + ("B" * 5000),
                "BOT_AVATAR_URL": "https://example.invalid/" + ("a" * 5000),
            }
            with redirect_stderr(io.StringIO()):
                published = post_review.post_review(
                    str(route_file),
                    str(result_file),
                    str(body_file),
                    model_used="provider/" + ("m" * 5000),
                    fail_job_on_risk=False,
                    post_inline_comments=False,
                    env=post_env,
                )
            self.assertTrue(published, "post_review must succeed even with extreme routed metadata and scan grades")
            final_file = tmp / "opencode-review-final.md"
            self.assertTrue(final_file.is_file(), "Expected rendered review file to be written")
            rendered = final_file.read_text(encoding="utf-8")

            self.assertLessEqual(len(rendered), post_review.MAX_REVIEW_BODY_CHARS)
            self.assertIn("Model body text stays visible.", rendered)
            self.assertIn("| **Merge Risk** | **2/5 (Low)** |", rendered)
            self.assertIn("| **Workflow** |", rendered)
            self.assertIn(expected_scan_review_row(fixture, failed=300, phase_incomplete=True), rendered)
            self.assertIn(header, rendered)
            self.assertIn(fixture["phase_incomplete_line"], rendered)

            workflow_line = next(line for line in rendered.splitlines() if line.startswith("| **Workflow** |"))
            self.assertRegex(workflow_line, r"\+\d+ more")
            scan_block = rendered.split(header, 1)[1].split("---", 1)[0]
            self.assertRegex(scan_block, r"\+\d+ more")

            parsed = route.extract_prior_state([rendered])
            self.assertIsNotNone(parsed, "Hidden state block must remain parseable for the next run")
            assert parsed is not None
            self.assertEqual(parsed["reviewed_sha"], "a" * 40)
            self.assertEqual(parsed["merge_risk"], 2)
            self.assertGreater(len(parsed["matched_workflows"]), 0)
            self.assertLess(len(parsed["matched_workflows"]), len(workflow_names))
            self.assertEqual(
                parsed["matched_workflows_truncated"],
                len(workflow_names) - len(parsed["matched_workflows"]),
            )
            # Variable workflow metadata budget must not crowd out open_findings.
            self.assertEqual(len(parsed["open_findings"]), 5)

            # Combined with a huge model body, the body still fits and retains some model text plus all fixed sections.
            huge_body = tmp / "huge-body.md"
            huge_body.write_text("## Summary\nKEEP_MODEL_LEAD\n" + ("Detail line.\n" * 6000), encoding="utf-8")
            rendered_huge = post_review.render_review_markdown(
                route_file,
                result_file,
                huge_body,
                model_used="provider/" + ("m" * 5000),
                scan_statuses=extreme_scans,
                scan_phase="failed",
                env=post_env,
            )
            self.assertLessEqual(len(rendered_huge), post_review.MAX_REVIEW_BODY_CHARS)
            self.assertIn("KEEP_MODEL_LEAD", rendered_huge)
            self.assertIn(post_review.TRUNCATION_NOTICE.strip(), rendered_huge)
            self.assertIsNotNone(route.extract_prior_state([rendered_huge]))

    def test_unpaired_unicode_surrogate_in_model_and_scan_output_never_aborts_chain(self) -> None:
        """Fix5 Medium: unpaired Unicode surrogates in model output fall back to the next tier; scans tolerate them."""
        import sys
        from bytemark import scans

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)

            # Part 1: Candidate 1 emits an escaped unpaired surrogate in structured result JSON -> candidate 2 succeeds.
            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({**SAMPLE_ROUTE, "model_chain": ["stub/bad-result", "stub/good"]}),
                encoding="utf-8",
            )
            bad_plain = (
                "## Summary\nFirst candidate output.\n\n```opencode-review-result\n"
                + json.dumps(
                    {
                        "merge_risk": 1,
                        "blast_radius": {"reach": "local", "safety_fact": "\ud800", "proof_step": 4, "proven": True},
                    }
                )
                + "\n```\n"
            )
            good_plain = (
                "## Summary\nSecond candidate clean.\n\n```opencode-review-result\n"
                + json.dumps(
                    {
                        "merge_risk": 1,
                        "verdict": "CLEAN",
                        "blast_radius": {"reach": "local", "safety_fact": "ok", "proof_step": 4, "proven": True},
                    }
                )
                + "\n```\n"
            )
            fake_bin = write_exec(
                tmp / "fake-opencode-1",
                f"#!{sys.executable}\n"
                "import sys\n"
                "sys.stdin.read()\n"
                f"print({bad_plain!r} if 'stub/bad-result' in sys.argv else {good_plain!r})\n",
            )
            out1 = tmp / "out-1"
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                ok = run_opencode.run_opencode_chain(
                    str(fake_bin), str(route_file), str(tmp / "iso-1"), str(out1), env=os.environ
                )
            self.assertTrue(ok, "Chain must recover on tier 2 after tier 1 emits an unpaired surrogate in result JSON")
            self.assertTrue((out1 / "attempt-2.raw").is_file(), "Tier 2 must be attempted")
            self.assertEqual((out1 / "model-used.txt").read_text(encoding="utf-8").strip(), "stub/good")
            attempts = [
                json.loads(line)
                for line in (out1 / "attempts.jsonl").read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(attempts), 2)
            self.assertEqual(attempts[0]["outcome"], "failed")
            self.assertEqual(attempts[1]["outcome"], "success")
            res1 = json.loads((out1 / "result.json").read_text(encoding="utf-8"))
            self.assertEqual(res1["verdict"], "CLEAN")

            # Part 2: JSON event stream with surrogate in error event (tier 1) and assistant text (tier 2) -> tier 3 succeeds.
            route_file_2 = tmp / "route-2.json"
            route_file_2.write_text(
                json.dumps(
                    {
                        **SAMPLE_ROUTE,
                        "model_chain": ["stub/err-surrogate", "stub/text-surrogate", "stub/good"],
                    }
                ),
                encoding="utf-8",
            )
            err_event = json.dumps({"type": "error", "error": {"message": "upstream \ud800 failure"}})
            text_event = json.dumps(
                {
                    "type": "text",
                    "part": {
                        "messageID": "m1",
                        "type": "text",
                        "text": "## Summary\nBad char \ud800 here.\n\n```opencode-review-result\n"
                        '{"merge_risk":1,"verdict":"CLEAN"}\n```\n',
                    },
                }
            )
            good_event = json.dumps(
                {
                    "type": "text",
                    "part": {
                        "messageID": "m2",
                        "type": "text",
                        "text": "## Summary\nTier 3 recovered.\n\n```opencode-review-result\n"
                        '{"merge_risk":1,"verdict":"CLEAN"}\n```\n',
                    },
                }
            )
            fake_bin_2 = write_exec(
                tmp / "fake-opencode-2",
                f"#!{sys.executable}\n"
                "import sys\n"
                "sys.stdin.read()\n"
                "args = sys.argv\n"
                f"if 'stub/err-surrogate' in args:\n    print({err_event!r})\n"
                f"elif 'stub/text-surrogate' in args:\n    print({text_event!r})\n"
                f"else:\n    print({good_event!r})\n",
            )
            out2 = tmp / "out-2"
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                ok2 = run_opencode.run_opencode_chain(
                    str(fake_bin_2), str(route_file_2), str(tmp / "iso-2"), str(out2), env=os.environ
                )
            self.assertTrue(ok2, "Chain must recover on tier 3 after surrogates in error and text events")
            self.assertEqual((out2 / "model-used.txt").read_text(encoding="utf-8").strip(), "stub/good")
            attempts2 = [
                json.loads(line)
                for line in (out2 / "attempts.jsonl").read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual([a["outcome"] for a in attempts2], ["failed", "failed", "success"])
            self.assertTrue((out2 / "attempt-2.md").is_file())

            # Part 3: Scan output containing an escaped unpaired surrogate in NDJSON is tolerated without crashing.
            scan_script = write_exec(
                tmp / "surrogate-scan.py",
                f"#!{sys.executable}\n"
                "import sys\n"
                r'sys.stdout.write("{\"kind\":\"finding\",\"text\":\"bad \\ud800 surrogate\"}\n")'
                "\n"
                "sys.stdout.flush()\n",
            )
            status = scans.run_scan(
                scan_script,
                tmp,
                "origin/main",
                "b" * 40,
                tmp / "scans-out",
                skill="demo-skill",
                scan_id="surrogate-scan",
            )
            self.assertEqual(status["outcome"], "ok")
            self.assertEqual(status["records"]["kept"], 1)
            ndjson_lines = (tmp / "scans-out" / "demo-skill" / "surrogate-scan" / "result.ndjson").read_text(
                encoding="utf-8"
            ).splitlines()
            self.assertEqual(len(ndjson_lines), 2)
            record = json.loads(ndjson_lines[1])
            self.assertNotIn("\ud800", record["text"])
            self.assertTrue(record["text"].startswith("bad "))
            self.assertTrue(record["text"].endswith(" surrogate"))
            record["text"].encode("utf-8")

    def test_issue29_verdict_is_derived_deterministically_after_guardrails(self) -> None:
        """Issue #29: deterministic verdict overrides contradictory model-supplied verdicts after guardrails."""
        proven_br = {"reach": "local", "safety_fact": "Verified by tests.", "proof_step": 4, "proven": True}
        unproven_br = {"reach": "contract-or-data", "safety_fact": "Claimed only.", "proof_step": 1, "proven": False}

        # Critical finding escalates risk 2 -> 5 and overrides model verdict "CLEAN" -> "BLOCK".
        crit = run_opencode.validate_and_normalize_result(
            {
                "merge_risk": 2,
                "max_severity": "low",
                "verdict": "CLEAN",
                "blast_radius": proven_br,
                "findings": [{"id": "F1", "severity": "critical", "file": "a.py", "line": 1, "title": "RCE"}],
            },
            door="two-way-door",
        )
        self.assertEqual(crit["merge_risk"], 5)
        self.assertEqual(crit["verdict"], "BLOCK")

        # High finding escalates risk 2 -> 4 and overrides model verdict "CLEAN" -> "FIX_BEFORE_MERGE".
        high = run_opencode.validate_and_normalize_result(
            {
                "merge_risk": 2,
                "max_severity": "low",
                "verdict": "CLEAN",
                "blast_radius": proven_br,
                "findings": [{"id": "F1", "severity": "high", "file": "a.py", "line": 2, "title": "Auth bypass"}],
            },
            door="two-way-door",
        )
        self.assertEqual(high["merge_risk"], 4)
        self.assertEqual(high["verdict"], "FIX_BEFORE_MERGE")

        # One-way-door unproven blast radius escalates risk 2 -> 4 and overrides "CLEAN" -> "FIX_BEFORE_MERGE".
        owd = run_opencode.validate_and_normalize_result(
            {
                "merge_risk": 2,
                "max_severity": "none",
                "verdict": "CLEAN",
                "blast_radius": unproven_br,
                "findings": [],
            },
            door="one-way-door",
        )
        self.assertEqual(owd["merge_risk"], 4)
        self.assertEqual(owd["verdict"], "FIX_BEFORE_MERGE")

        # Risk 3 overrides "CLEAN" -> "MERGE_WITH_CAUTION".
        caution = run_opencode.validate_and_normalize_result(
            {
                "merge_risk": 3,
                "max_severity": "medium",
                "verdict": "CLEAN",
                "blast_radius": proven_br,
                "findings": [],
            },
            door="two-way-door",
        )
        self.assertEqual(caution["verdict"], "MERGE_WITH_CAUTION")

        # Risk <= 2 with findings overrides "CLEAN" -> "MERGE_WITH_NOTES".
        notes = run_opencode.validate_and_normalize_result(
            {
                "merge_risk": 2,
                "max_severity": "low",
                "verdict": "CLEAN",
                "blast_radius": proven_br,
                "findings": [{"id": "F1", "severity": "low", "file": "a.py", "line": 3, "title": "Nit"}],
            },
            door="two-way-door",
        )
        self.assertEqual(notes["verdict"], "MERGE_WITH_NOTES")

        # Risk <= 2 with no findings overrides contradictory "BLOCK" -> "CLEAN".
        clean = run_opencode.validate_and_normalize_result(
            {
                "merge_risk": 1,
                "max_severity": "none",
                "verdict": "BLOCK",
                "blast_radius": proven_br,
                "findings": [],
            },
            door="two-way-door",
        )
        self.assertEqual(clean["verdict"], "CLEAN")

    def test_issue29_proof_step_governs_blast_radius_proven_and_guardrail(self) -> None:
        """Issue #29: blast_radius.proven is True only when proven=True and proof_step is an integer in 4..5."""
        unproven_cases = [
            (1, 1),
            (2, 2),
            (3, 3),
            (0, 1),
            (-1, 1),
            (6, 1),
            (99, 1),
            (10**9, 1),
            (6.0, 1),
            (True, 1),
            (False, 1),
            (None, 1),
            ("4", 1),
            (3.5, 1),
            (4.5, 1),
            (float("inf"), 1),
            (float("nan"), 1),
        ]
        for step, expected_step in unproven_cases:
            with self.subTest(unproven_step=step):
                norm = run_opencode.validate_and_normalize_result(
                    {
                        "merge_risk": 2,
                        "max_severity": "none",
                        "verdict": "CLEAN",
                        "blast_radius": {
                            "reach": "contract-or-data",
                            "safety_fact": "Claimed safe.",
                            "proof_step": step,
                            "proven": True,
                        },
                        "findings": [],
                    },
                    door="one-way-door",
                )
                self.assertFalse(norm["blast_radius"]["proven"], f"step={step!r} must normalize proven to False")
                self.assertEqual(norm["blast_radius"]["proof_step"], expected_step)
                self.assertEqual(norm["merge_risk"], 4, f"step={step!r} must trigger one-way-door guardrail")
                self.assertEqual(norm["verdict"], "FIX_BEFORE_MERGE")
                self.assertEqual(len(norm["guardrail_notes"]), 1)

        for step in (4, 5, 4.0, 5.0):
            with self.subTest(proven_step=step):
                norm = run_opencode.validate_and_normalize_result(
                    {
                        "merge_risk": 2,
                        "max_severity": "none",
                        "verdict": "CLEAN",
                        "blast_radius": {
                            "reach": "contract-or-data",
                            "safety_fact": "Ran integration check.",
                            "proof_step": step,
                            "proven": True,
                        },
                        "findings": [],
                    },
                    door="one-way-door",
                )
                self.assertTrue(norm["blast_radius"]["proven"], f"step={step!r} with proven=True must remain True")
                self.assertEqual(norm["blast_radius"]["proof_step"], int(step))
                self.assertIsInstance(norm["blast_radius"]["proof_step"], int)
                self.assertEqual(norm["merge_risk"], 2)
                self.assertEqual(norm["verdict"], "CLEAN")
                self.assertEqual(norm["guardrail_notes"], [])

        # proven=False with proof_step >= 4 still stays False and fires one-way-door guardrail.
        unproven_high_step = run_opencode.validate_and_normalize_result(
            {
                "merge_risk": 2,
                "max_severity": "none",
                "verdict": "CLEAN",
                "blast_radius": {
                    "reach": "contract-or-data",
                    "safety_fact": "Command failed.",
                    "proof_step": 4,
                    "proven": False,
                },
                "findings": [],
            },
            door="one-way-door",
        )
        self.assertFalse(unproven_high_step["blast_radius"]["proven"])
        self.assertEqual(unproven_high_step["merge_risk"], 4)
        self.assertEqual(unproven_high_step["verdict"], "FIX_BEFORE_MERGE")

    def test_issue29_fallback_chain_logs_refer_to_candidates_not_tiers(self) -> None:
        """Issue #29: run_opencode_chain logs refer to model chain candidates rather than model tiers."""
        import sys

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps(
                    {
                        **SAMPLE_ROUTE,
                        "model_chain": [
                            "stub/exit-1",
                            "stub/stream-err",
                            "stub/no-block",
                            "stub/bad-json",
                        ],
                    }
                ),
                encoding="utf-8",
            )
            mock_bin = write_exec(
                tmp / "mock-opencode",
                f"#!{sys.executable}\n"
                "import json, sys\n"
                "sys.stdin.read()\n"
                "args = sys.argv[1:]\n"
                "model = args[args.index('--model') + 1]\n"
                "if model == 'stub/exit-1':\n"
                "    raise SystemExit(1)\n"
                "if model == 'stub/stream-err':\n"
                "    print(json.dumps({'type': 'error', 'error': {'message': 'boom'}}))\n"
                "    raise SystemExit(0)\n"
                "if model == 'stub/no-block':\n"
                "    print('## Summary\\nNo result block.')\n"
                "    raise SystemExit(0)\n"
                "print('## Summary\\nBad JSON.\\n\\n```opencode-review-result\\n{\"merge_risk\":99}\\n```')\n",
            )
            out_dir = tmp / "out"
            stdout_buf = io.StringIO()
            stderr_buf = io.StringIO()
            with redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                ok = run_opencode.run_opencode_chain(
                    str(mock_bin),
                    str(route_file),
                    str(tmp / "iso"),
                    str(out_dir),
                    env={"PATH": os.environ.get("PATH", "")},
                )
            self.assertFalse(ok)
            notices = stdout_buf.getvalue()
            errors_and_warns = stderr_buf.getvalue()

            self.assertIn("Running OpenCode model 1/4 in the model chain", notices)
            self.assertIn("Running OpenCode model 4/4 in the model chain", notices)
            self.assertNotIn("tier", notices.lower())

            self.assertIn("falling back if another model is available in the model chain.", errors_and_warns)
            self.assertIn("trying next model.", errors_and_warns)
            self.assertIn("All 4 model(s) in the model chain failed to produce a valid review.", errors_and_warns)
            self.assertNotIn("tier", errors_and_warns.lower())


if __name__ == "__main__":
    unittest.main()
