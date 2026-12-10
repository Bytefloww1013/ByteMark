"""FF-1 argument and environment guard test.

Places strict wrapper executables on PATH for git, gh, opencode, npm, and bash that fail
(exit 97) whenever any command argument or environment string carries the planted content
marker, or whenever any command's arguments carry the changed-path marker more than once.
Drives route, prepare, scans, run, post, finalize, and quote_check end to end with the
content marker planted in every content field.
"""

from __future__ import annotations

import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
LAUNCHER = REPO_ROOT / "scripts" / "bytemark.py"
QUOTE_CHECK = REPO_ROOT / "skills" / "docs-drift-review" / "scripts" / "quote_check.py"

CONTENT_CANARY = "BYTEMARK_CONTENT_CANARY_9f8e7d6c"
PATH_CANARY = "bmpathcanary"


def _write_exec(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _guard_preamble(
    *,
    content_canary: str = CONTENT_CANARY,
    path_canary: str = PATH_CANARY,
    log_file: str = "",
    calls_log: str = "",
) -> str:
    return (
        f"#!{sys.executable}\n"
        "import json, os, sys\n"
        f'CONTENT = os.environ.get("ARGV_CONTENT_CANARY") or {content_canary!r}\n'
        f'PATH_MARK = os.environ.get("ARGV_PATH_CANARY") or {path_canary!r}\n'
        f'LOG_FILE = os.environ.get("ARGV_GUARD_LOG") or {log_file!r}\n'
        f"CALLS_LOG = {calls_log!r}\n"
        'TOOL = os.path.basename(sys.argv[0])\n'
        "if CALLS_LOG:\n"
        '    with open(CALLS_LOG, "a", encoding="utf-8") as cfh:\n'
        '        cfh.write(TOOL + "\\n")\n'
        "violations = []\n"
        "for idx, arg in enumerate(sys.argv[1:], start=1):\n"
        "    if CONTENT and CONTENT in arg:\n"
        '        violations.append(f"{TOOL}: content marker in argv[{idx}]")\n'
        "if PATH_MARK:\n"
        "    joined = ' '.join(sys.argv[1:])\n"
        "    hits = joined.count(PATH_MARK)\n"
        "    if hits > 1:\n"
        '        violations.append(f"{TOOL}: path marker appeared {hits} times in argv")\n'
        'SKIP_ENV = {"ARGV_CONTENT_CANARY", "ARGV_PATH_CANARY", "ARGV_GUARD_LOG"}\n'
        "for k, v in os.environ.items():\n"
        "    if k in SKIP_ENV:\n"
        "        continue\n"
        "    if CONTENT and CONTENT in v:\n"
        '        violations.append(f"{TOOL}: content marker in env {k}")\n'
        "if violations:\n"
        "    if LOG_FILE:\n"
        '        with open(LOG_FILE, "a", encoding="utf-8") as fh:\n'
        "            for v in violations:\n"
        '                fh.write(v + "\\n")\n'
        '    sys.stderr.write("; ".join(violations) + "\\n")\n'
        "    raise SystemExit(97)\n"
    )


def _make_guard_shims(
    shim_dir: Path,
    *,
    state_dir: Path,
    changed_file_rel: str,
    log_file: Path | None = None,
    calls_log: Path | None = None,
) -> dict[str, Path]:
    shim_dir.mkdir(parents=True, exist_ok=True)
    state_dir.mkdir(parents=True, exist_ok=True)
    effective_log = log_file if log_file is not None else state_dir / "violations.log"
    effective_calls = calls_log if calls_log is not None else state_dir / "calls.log"
    preamble = _guard_preamble(
        content_canary=CONTENT_CANARY,
        path_canary=PATH_CANARY,
        log_file=str(effective_log),
        calls_log=str(effective_calls),
    )

    real_git = shutil.which("git")
    assert real_git is not None, "git must be installed"
    _write_exec(
        shim_dir / "git",
        preamble + f"os.execv({real_git!r}, [{real_git!r}, *sys.argv[1:]])\n",
    )

    real_bash = shutil.which("bash")
    if real_bash:
        _write_exec(
            shim_dir / "bash",
            preamble + f"os.execv({real_bash!r}, [{real_bash!r}, *sys.argv[1:]])\n",
        )

    posted_review_file = state_dir / "posted-review.json"
    posted_statuses_file = state_dir / "posted-statuses.jsonl"
    opencode_stdin_file = state_dir / "opencode-stdin.txt"

    gh_body = (
        preamble
        + f"POSTED_REVIEW = {str(posted_review_file)!r}\n"
        + f"POSTED_STATUSES = {str(posted_statuses_file)!r}\n"
        + f"CANARY = {CONTENT_CANARY!r}\n"
        + """args = sys.argv[1:]
if args[:2] == ["api", "graphql"]:
    _ = sys.stdin.read()
    resp = {
        "data": {
            "repository": {
                "pullRequest": {
                    "closingIssuesReferences": {
                        "nodes": [
                            {
                                "number": 42,
                                "title": f"Fix auth flow {CANARY}",
                                "body": f"Issue details carrying {CANARY} across lines.",
                                "labels": {"nodes": [{"name": "bug"}, {"name": "architecture"}]},
                            }
                        ]
                    }
                }
            }
        }
    }
    sys.stdout.write(json.dumps(resp))
    raise SystemExit(0)

if args[:2] == ["api", "--paginate"] and any("/reviews" in a for a in args):
    prior = [
        {
            "user": {"type": "Bot", "login": "bytemark-bot[bot]"},
            "author_association": "NONE",
            "body": (
                f"Prior review commentary with {CANARY}.\\n"
                '<!-- bytemark-state: {"version":1,"reviewed_sha":"0000000old","merge_risk":3,'
                '"max_severity":"medium","verdict":"MERGE_WITH_CAUTION","open_findings":['
                '{"id":"F0","severity":"medium","file":"src/old.ts","line":1,"title":"Prior ' + CANARY + '"}]} -->'
            ),
        }
    ]
    sys.stdout.write(json.dumps(prior))
    raise SystemExit(0)

if args[:3] == ["api", "--method", "POST"] and any("/reviews" in a for a in args):
    payload = sys.stdin.read()
    with open(POSTED_REVIEW, "w", encoding="utf-8") as fh:
        fh.write(payload)
    sys.stdout.write(json.dumps({"html_url": "https://github.com/o/r/pull/9#pullrequestreview-101"}))
    raise SystemExit(0)

if args[:3] == ["api", "--method", "POST"] and any("/statuses/" in a for a in args):
    payload = sys.stdin.read()
    with open(POSTED_STATUSES, "a", encoding="utf-8") as fh:
        fh.write(payload + "\\n")
    sys.stdout.write("{}")
    raise SystemExit(0)

sys.stderr.write(f"Unexpected gh invocation: {args}\\n")
raise SystemExit(1)
"""
    )
    _write_exec(shim_dir / "gh", gh_body)

    opencode_body = (
        preamble
        + f"STDIN_OUT = {str(opencode_stdin_file)!r}\n"
        + f"CANARY = {CONTENT_CANARY!r}\n"
        + f"TARGET_FILE = {changed_file_rel!r}\n"
        + """if "--version" in sys.argv[1:]:
    sys.stdout.write("2.4.5\\n")
    raise SystemExit(0)
prompt_text = sys.stdin.read()
with open(STDIN_OUT, "w", encoding="utf-8") as fh:
    fh.write(prompt_text)
review_md = (
    "## Summary\\n"
    f"Reviewed change carrying {CANARY}.\\n\\n"
    "## Action items\\n"
    f"1. **[medium] `" + TARGET_FILE + f":2` - Check {CANARY}.** Guard the branch ({CANARY}). **Fix:** Return error.\\n\\n"
    "## Blast Radius\\n"
    "- **Reach:** `cross-module`\\n"
    f"- **Safety fact:** Verified caller contract ({CANARY}).\\n"
    "- **Proof:** Step 4/5 (`proven`) - unit test.\\n\\n"
    "## Checked\\n"
    "Auth and docs checked.\\n\\n"
    "```opencode-review-result\\n"
    + json.dumps({
        "merge_risk": 2,
        "max_severity": "medium",
        "verdict": "MERGE_WITH_NOTES",
        "blast_radius": {
            "reach": "cross-module",
            "safety_fact": f"Verified caller contract ({CANARY}).",
            "proof_step": 4,
            "proven": True,
        },
        "risk_breakdown": {
            "blast_radius": 2,
            "finding_severity": 2,
            "reversibility": 1,
            "verification": 1,
            "scope_alignment": 1,
        },
        "findings": [
            {
                "id": "F1",
                "severity": "medium",
                "confidence": "high",
                "file": TARGET_FILE,
                "line": 2,
                "title": f"Guarded issue {CANARY}",
                "summary": f"Impact involves {CANARY}. Fix: Handle error cleanly.",
            }
        ],
        "resolved_findings": [],
        "cleared": ["Auth"],
        "not_checked": [],
    })
    + "\\n```\\n"
)
ev = {"type": "text", "part": {"messageID": "m1", "type": "text", "text": review_md}}
sys.stdout.write(json.dumps(ev) + "\\n")
"""
    )
    _write_exec(shim_dir / "opencode", opencode_body)

    return {
        "posted_review": posted_review_file,
        "posted_statuses": posted_statuses_file,
        "opencode_stdin": opencode_stdin_file,
        "violations_log": effective_log,
        "calls_log": effective_calls,
    }


def _git_real(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _parse_github_output(path: Path) -> dict[str, str]:
    outputs: dict[str, str] = {}
    if not path.is_file():
        return outputs
    lines = path.read_text(encoding="utf-8").splitlines()
    idx = 0
    while idx < len(lines):
        line = lines[idx]
        if "<<" in line and ("=" not in line or line.index("<<") < line.index("=")):
            key, delim = line.split("<<", 1)
            idx += 1
            buf: list[str] = []
            while idx < len(lines) and lines[idx] != delim:
                buf.append(lines[idx])
                idx += 1
            outputs[key] = "\n".join(buf)
        elif "=" in line:
            key, val = line.split("=", 1)
            outputs[key] = val
        idx += 1
    return outputs


class TestArgvGuardFF1(unittest.TestCase):
    """FF-1: prove no content crosses exec in argv or env across the entire ByteMark pipeline."""

    def test_ff1_guard_wrapper_itself_fails_on_violations(self) -> None:
        """Self-test: prove the PATH wrappers reject argv content, env content, and duplicate path markers."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            shim_dir = tmp / "shims"
            log_file = tmp / "violations.log"
            _make_guard_shims(shim_dir, state_dir=tmp / "state", changed_file_rel="src/a.ts")

            base_env = {
                "PATH": str(shim_dir),
                "ARGV_CONTENT_CANARY": CONTENT_CANARY,
                "ARGV_PATH_CANARY": PATH_CANARY,
                "ARGV_GUARD_LOG": str(log_file),
            }

            p_arg = subprocess.run(
                [str(shim_dir / "git"), "status", CONTENT_CANARY],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=base_env,
                check=False,
            )
            self.assertEqual(p_arg.returncode, 97)

            p_env = subprocess.run(
                [str(shim_dir / "git"), "--version"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env={**base_env, "LEAKED_VAR": f"prefix-{CONTENT_CANARY}"},
                check=False,
            )
            self.assertEqual(p_env.returncode, 97)

            p_dup = subprocess.run(
                [str(shim_dir / "git"), "diff", f"src/{PATH_CANARY}_1.ts", f"src/{PATH_CANARY}_2.ts"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=base_env,
                check=False,
            )
            self.assertEqual(p_dup.returncode, 97)

            logged = log_file.read_text(encoding="utf-8")
            self.assertIn("content marker in argv", logged)
            self.assertIn("content marker in env LEAKED_VAR", logged)
            self.assertIn("path marker appeared 2 times", logged)

    def test_ff1_guard_catches_leaky_scan_under_minimal_scan_env(self) -> None:
        """Gemini F2: shims must still reject argv violations when scans.run_scan strips custom env vars."""
        from bytemark import scans

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            shim_dir = tmp / "shims"
            log_file = tmp / "violations.log"
            _make_guard_shims(shim_dir, state_dir=tmp / "state", changed_file_rel="src/a.ts", log_file=log_file)

            repo = tmp / "repo"
            repo.mkdir()
            leaky_content = tmp / "leaky-content.py"
            leaky_content.write_text(
                "import subprocess, sys\n"
                f"p = subprocess.run(['git', 'status', {CONTENT_CANARY!r}], check=False)\n"
                "raise SystemExit(p.returncode)\n",
                encoding="utf-8",
            )
            leaky_paths = tmp / "leaky-paths.py"
            leaky_paths.write_text(
                "import subprocess, sys\n"
                f"p = subprocess.run(['git', 'diff', 'src/{PATH_CANARY}_1.ts', 'src/{PATH_CANARY}_2.ts'], check=False)\n"
                "raise SystemExit(p.returncode)\n",
                encoding="utf-8",
            )
            scans_dir = tmp / "scans"
            st_content = scans.run_scan(
                leaky_content,
                repo,
                "main",
                "sha-leaky-content",
                scans_dir,
                skill="blast-radius",
                scan_id="leaky-content",
                env={"PATH": str(shim_dir)},
            )
            self.assertEqual(
                st_content["exit_code"], 97, msg=f"Expected FF-1 shim exit 97 under minimal_scan_env: {st_content}"
            )
            self.assertEqual(st_content["outcome"], "failed")

            st_paths = scans.run_scan(
                leaky_paths,
                repo,
                "main",
                "sha-leaky-paths",
                scans_dir,
                skill="blast-radius",
                scan_id="leaky-paths",
                env={"PATH": str(shim_dir)},
            )
            self.assertEqual(
                st_paths["exit_code"], 97, msg=f"Expected FF-1 shim exit 97 for duplicate path markers: {st_paths}"
            )
            logged = log_file.read_text(encoding="utf-8")
            self.assertIn("content marker in argv", logged)
            self.assertIn("path marker appeared 2 times", logged)

    def test_ff1_end_to_end_pipeline_never_passes_content_in_argv_or_env(self) -> None:
        """Drive route -> prepare -> pending -> scans -> run -> post -> finalize + quote_check under FF-1."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git_real(repo, "init", "-q", "-b", "main")
            _git_real(repo, "config", "user.email", "ff1@example.com")
            _git_real(repo, "config", "user.name", "FF1")

            file_a = f"src/auth/{PATH_CANARY}_token.ts"
            file_b = f"src/auth/{PATH_CANARY}_session.ts"
            (repo / "src" / "auth").mkdir(parents=True)
            (repo / "src" / "api").mkdir(parents=True)
            (repo / "docs" / "adr").mkdir(parents=True)
            (repo / "docs" / "directives").mkdir(parents=True)
            (repo / ".github").mkdir(parents=True)

            (repo / file_a).write_text(
                f'export function verifyToken(raw: string) {{ return "{CONTENT_CANARY}"; }}\n',
                encoding="utf-8",
            )
            (repo / file_b).write_text(
                f'export function loadSession() {{ return "{CONTENT_CANARY}"; }}\n',
                encoding="utf-8",
            )
            # Unchanged file mentioning changed symbol + content marker
            (repo / "src" / "api" / "caller.ts").write_text(
                f'// caller note {CONTENT_CANARY}\nexport function callIt() {{ return verifyToken("x"); }}\n',
                encoding="utf-8",
            )
            # Doc text with content marker citing changed files
            (repo / "docs" / "auth.md").write_text(
                f"---\nsources: [{file_a}]\n---\n# Auth {CONTENT_CANARY}\n\n"
                f"Tokens are verified in `{file_a}` ({CONTENT_CANARY}).\n",
                encoding="utf-8",
            )
            (repo / "docs" / "adr" / "001.md").write_text(f"# ADR {CONTENT_CANARY}\n", encoding="utf-8")
            (repo / "docs" / "directives" / "rules.md").write_text(
                f"- [judgment] Never swallow errors ({CONTENT_CANARY}).\n",
                encoding="utf-8",
            )
            # Repo workflow override carrying content marker
            (repo / ".github" / "bytemark.json").write_text(
                json.dumps({"workflows": {"bug": {"focus": f"Inspect carefully ({CONTENT_CANARY})."}}}),
                encoding="utf-8",
            )
            # Custom prompt file carrying content marker
            (repo / ".github" / "custom-prompt.md").write_text(
                f"Extra custom file instructions with {CONTENT_CANARY}.\n",
                encoding="utf-8",
            )

            _git_real(repo, "add", ".")
            _git_real(repo, "commit", "-q", "-m", "chore: init")
            base_sha = _git_real(repo, "rev-parse", "HEAD")
            _git_real(repo, "update-ref", "refs/remotes/origin/main", base_sha)

            _git_real(repo, "checkout", "-q", "-b", "feat/canary")
            (repo / file_a).write_text(
                f"// @ts-ignore {CONTENT_CANARY}\n"
                f"export async function verifyToken(raw: string) {{\n"
                f"  try {{ return raw.startsWith('{CONTENT_CANARY}'); }} catch (e) {{}}\n"
                f"  return false;\n"
                f"}}\n",
                encoding="utf-8",
            )
            (repo / file_b).write_text(
                f"export function loadSession() {{ return JSON.parse('{CONTENT_CANARY}'); }}\n",
                encoding="utf-8",
            )
            _git_real(repo, "add", ".")
            _git_real(repo, "commit", "-q", "-m", f"fix: update token {CONTENT_CANARY}")
            head_sha = _git_real(repo, "rev-parse", "HEAD")

            # PR event JSON with content marker in title and body
            event_file = tmp / "event.json"
            event_file.write_text(
                json.dumps(
                    {
                        "action": "synchronize",
                        "repository": {"full_name": "o/r"},
                        "pull_request": {
                            "number": 9,
                            "title": f"fix: harden tokens {CONTENT_CANARY}",
                            "body": f"PR body text carrying {CONTENT_CANARY}.",
                            "draft": False,
                            "author_association": "OWNER",
                            "additions": 6,
                            "deletions": 2,
                            "changed_files": 2,
                            "user": {"type": "User"},
                            "labels": [{"name": "bug"}, {"name": "architecture"}],
                            "base": {"ref": "main"},
                            "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                        },
                    }
                ),
                encoding="utf-8",
            )

            shim_dir = tmp / "shims"
            state_dir = tmp / "state"
            log_file = tmp / "violations.log"
            calls_log = tmp / "calls.log"
            artifacts = _make_guard_shims(
                shim_dir,
                state_dir=state_dir,
                changed_file_rel=file_a,
                log_file=log_file,
                calls_log=calls_log,
            )

            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            guard_base_env = {
                "PATH": str(shim_dir),
                "HOME": str(tmp / "home"),
                "RUNNER_TEMP": str(runner_temp),
                "ACTION_PATH": str(REPO_ROOT),
                "REPO_ROOT": str(repo),
                "GITHUB_REPOSITORY": "o/r",
                "GH_TOKEN": "ghs_test_token",
                "OPENCODE_API_KEY": "oc-key",
                "ARGV_CONTENT_CANARY": CONTENT_CANARY,
                "ARGV_PATH_CANARY": PATH_CANARY,
                "ARGV_GUARD_LOG": str(log_file),
            }
            (tmp / "home").mkdir()

            def run_step(cmd: str, extra_env: dict[str, str]) -> dict[str, str]:
                gh_out = tmp / f"out-{cmd}.txt"
                step_env = {**guard_base_env, **extra_env, "GITHUB_OUTPUT": str(gh_out)}
                proc = subprocess.run(
                    [sys.executable, "-I", str(LAUNCHER), cmd],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    env=step_env,
                    cwd=str(repo),
                    check=False,
                )
                self.assertEqual(
                    proc.returncode,
                    0,
                    msg=f"Step '{cmd}' exited {proc.returncode}.\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}",
                )
                return _parse_github_output(gh_out)

            # 1. route
            route_out = run_step("route", {"GITHUB_EVENT_PATH": str(event_file)})
            self.assertEqual(route_out["skip"], "false")

            # 2. prepare
            prep_out = run_step("prepare", {"ROUTE_FILE": route_out["route-file"]})

            # 3. pending
            run_step(
                "pending",
                {
                    "PR_HEAD_SHA": head_sha,
                    "STATUS_CONTEXT": "bytemark/review",
                    "WORKFLOW_NAME": route_out["workflow"],
                    "REVIEW_MODE": route_out["review-mode"],
                },
            )

            # 4. scans (runs all 4 routed bundled scans under the PATH shims!)
            git_calls_before_scans = (
                calls_log.read_text(encoding="utf-8").splitlines().count("git") if calls_log.exists() else 0
            )
            scans_out = run_step(
                "scans",
                {
                    "ROUTE_FILE": route_out["route-file"],
                    "ISOLATED_HOME": prep_out["isolated-home"],
                    "SCAN_TIMEOUT_SECONDS": "60",
                },
            )
            self.assertEqual(scans_out["phase"], "done")
            scan_list = json.loads(scans_out["statuses"])
            self.assertGreaterEqual(len(scan_list), 4, f"Expected all 4 bundled scans to run: {scan_list}")
            for st in scan_list:
                self.assertEqual(st["outcome"], "ok", f"Scan failed under FF-1 guard: {st}")
            git_calls_after_scans = calls_log.read_text(encoding="utf-8").splitlines().count("git")
            self.assertGreater(
                git_calls_after_scans,
                git_calls_before_scans,
                "Expected bundled scans to invoke the guarded git shim",
            )

            # 5. run (both inline CUSTOM_PROMPT and CUSTOM_PROMPT_FILE carry the content marker!)
            run_out = run_step(
                "run",
                {
                    "OPENCODE_BIN": str(shim_dir / "opencode"),
                    "ROUTE_FILE": route_out["route-file"],
                    "ISOLATED_HOME": prep_out["isolated-home"],
                    "TIMEOUT_MINUTES": "5",
                    "CUSTOM_PROMPT": f"Inline prompt with {CONTENT_CANARY}",
                    "CUSTOM_PROMPT_FILE": ".github/custom-prompt.md",
                    "SCAN_STATUSES": scans_out["statuses"],
                    "SCAN_PHASE": scans_out["phase"],
                },
            )
            sent_prompt = artifacts["opencode_stdin"].read_text(encoding="utf-8")
            self.assertIn(CONTENT_CANARY, sent_prompt)
            self.assertIn("Extra custom file instructions", sent_prompt)
            self.assertIn("Inline prompt with", sent_prompt)

            # 6. post
            post_out = run_step(
                "post",
                {
                    "ROUTE_FILE": route_out["route-file"],
                    "RESULT_FILE": run_out["result-file"],
                    "REVIEW_BODY_FILE": run_out["review-body-file"],
                    "MODEL_USED": run_out["model-used"],
                    "FAIL_ON_RISK": "4",
                    "STATUS_CONTEXT": "bytemark/review",
                    "REVIEW_EVENT_MODE": "auto",
                    "POST_PR_REVIEW": "true",
                    "POST_INLINE_COMMENTS": "true",
                    "FAIL_JOB_ON_RISK": "true",
                    "SCAN_STATUSES": scans_out["statuses"],
                    "SCAN_PHASE": scans_out["phase"],
                },
            )
            self.assertEqual(post_out["status-set"], "true")

            # 7. finalize
            run_step(
                "finalize",
                {
                    "PR_HEAD_SHA": head_sha,
                    "STATUS_CONTEXT": "bytemark/review",
                    "ROUTE_SKIP": route_out["skip"],
                    "POST_STATUS_SET": post_out["status-set"],
                    "RUN_OUTCOME": "success",
                    "POST_OUTCOME": "success",
                    "JOB_STATUS": "success",
                },
            )

            # 8. quote_check.py on stdin with content marker
            qc_proc = subprocess.run(
                [sys.executable, "-I", str(QUOTE_CHECK), "--repo", str(repo)],
                input=json.dumps(
                    [
                        {
                            "doc": {"file": "docs/auth.md", "line": 4, "quote": f"# Auth {CONTENT_CANARY}"},
                            "code": {"file": file_a, "line": 1, "quote": f"// @ts-ignore {CONTENT_CANARY}"},
                        }
                    ]
                ),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=guard_base_env,
                check=False,
            )
            self.assertEqual(qc_proc.returncode, 0, msg=qc_proc.stderr)

            # Verify posted review and inline comments actually carried the content marker
            posted: dict[str, Any] = json.loads(artifacts["posted_review"].read_text(encoding="utf-8"))
            self.assertIn(CONTENT_CANARY, posted["body"])
            self.assertEqual(len(posted.get("comments") or []), 1)
            self.assertIn(CONTENT_CANARY, posted["comments"][0]["body"])

            # Verify guarded git, gh, and opencode shims all executed
            invoked_tools = set(calls_log.read_text(encoding="utf-8").splitlines()) if calls_log.exists() else set()
            for required_tool in ("git", "gh", "opencode"):
                self.assertIn(required_tool, invoked_tools, f"Expected guarded {required_tool} shim to run")

            # Verify ZERO FF-1 guard violations were logged
            self.assertFalse(
                log_file.exists() and bool(log_file.read_text(encoding="utf-8").strip()),
                f"FF-1 violations logged:\n{log_file.read_text(encoding='utf-8') if log_file.exists() else ''}",
            )


if __name__ == "__main__":
    unittest.main()
