"""Unit tests for bytemark.common, opencode_version, install, scans, finalize, and launcher."""

from __future__ import annotations

import http.server
import io
import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

from bytemark import common, finalize, install, opencode_version, scans

REPO_ROOT = Path(__file__).resolve().parent.parent


def _write_exec(path: Path, body: str) -> Path:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


class TestCommon(unittest.TestCase):
    def test_escape_and_annotations(self) -> None:
        self.assertEqual(common.escape_annotation("a%b\rc\nd"), "a%25b%0Dc%0Ad")

        err_buf = io.StringIO()
        out_buf = io.StringIO()
        with redirect_stderr(err_buf), redirect_stdout(out_buf):
            common.error("bad\nline")
            common.warn("warn%1")
            common.notice("ok\rnext")
        self.assertEqual(err_buf.getvalue(), "::error::bad%0Aline\n::warning::warn%251\n")
        self.assertEqual(out_buf.getvalue(), "::notice::ok%0Dnext\n")

    def test_require_cmd(self) -> None:
        common.require_cmd("python3")
        err_buf = io.StringIO()
        with redirect_stderr(err_buf):
            with self.assertRaises(FileNotFoundError):
                common.require_cmd("bytemark-definitely-missing-cmd-xyz")
        self.assertIn("was not found on PATH", err_buf.getvalue())

    def test_set_output_single_and_multiline(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out_file = Path(td) / "out.txt"
            env = {"GITHUB_OUTPUT": str(out_file)}
            common.set_output("simple", "hello", env=env)
            common.set_output("multi", "line1\nline2", env=env)
            content = out_file.read_text(encoding="utf-8")
            self.assertIn("simple=hello\n", content)
            self.assertIn("multi<<__OA_EOF_", content)
            self.assertIn("\nline1\nline2\n__OA_EOF_", content)

    def test_duration_to_seconds(self) -> None:
        self.assertEqual(common.duration_to_seconds("0s"), 0)
        self.assertEqual(common.duration_to_seconds("30m"), 1800)
        self.assertEqual(common.duration_to_seconds("24h"), 86400)
        self.assertEqual(common.duration_to_seconds("7d"), 604800)
        self.assertEqual(common.duration_to_seconds("2w"), 1209600)
        err_buf = io.StringIO()
        with redirect_stderr(err_buf):
            with self.assertRaises(ValueError):
                common.duration_to_seconds("01h")
        self.assertIn("Invalid duration", err_buf.getvalue())

    def test_resolve_in_repo_safety(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            outside = Path(td) / "outside.txt"
            root.mkdir()
            outside.write_text("secret", encoding="utf-8")
            inside = root / "docs" / "guide.md"
            inside.parent.mkdir()
            inside.write_text("ok", encoding="utf-8")
            escape_link = root / "escape.md"
            escape_link.symlink_to(outside)

            resolved = common.resolve_in_repo(root, "docs/guide.md")
            self.assertEqual(resolved, os.path.realpath(str(inside)))
            self.assertIsNone(common.resolve_in_repo(root, "/etc/passwd"))
            self.assertIsNone(common.resolve_in_repo(root, "../outside.txt"))
            self.assertIsNone(common.resolve_in_repo(root, "escape.md"))
            self.assertIsNone(common.resolve_in_repo(root, "missing.md"))
            self.assertIsNone(common.resolve_in_repo(root, ""))

    def test_title_commit_type(self) -> None:
        self.assertEqual(common.title_commit_type("feat(api)!: add endpoint"), "feat")
        self.assertEqual(common.title_commit_type("  FIX: crash on nil"), "fix")
        self.assertEqual(common.title_commit_type("update readme"), "")
        self.assertEqual(common.title_commit_type("feat:no-space"), "")

    def test_provider_key_var_and_credentials(self) -> None:
        self.assertEqual(common.provider_key_var("anthropic/claude-sonnet-5-5#high"), "ANTHROPIC_API_KEY")
        self.assertEqual(common.provider_key_var("opencode-go/glm-5.3#max"), "OPENCODE_API_KEY")
        self.assertEqual(common.provider_key_var("google/gemini-2.5"), "GEMINI_API_KEY")
        self.assertEqual(common.provider_key_var("custom-vendor/model"), "")

        self.assertFalse(common.model_has_credentials("", env={}))
        self.assertTrue(common.model_has_credentials("custom-vendor/model", env={}))
        self.assertFalse(common.model_has_credentials("anthropic/claude", env={}))
        self.assertTrue(common.model_has_credentials("anthropic/claude", env={"ANTHROPIC_API_KEY": "k"}))
        self.assertTrue(
            common.model_has_credentials("gemini/pro", env={"GOOGLE_GENERATIVE_AI_API_KEY": "gk"})
        )

    def test_set_commit_status_via_gh_stub_and_dry_run(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bin_dir = Path(td) / "bin"
            bin_dir.mkdir()
            capture = Path(td) / "captured.json"
            _write_exec(
                bin_dir / "gh",
                f"""#!/usr/bin/env bash
set -euo pipefail
cat >"{capture}"
""",
            )
            env = {
                "PATH": f"{bin_dir}:{os.environ.get('PATH', '')}",
                "GH_TOKEN": "tok",
                "GITHUB_REPOSITORY": "o/r",
                "PR_HEAD_SHA": "abc123",
            }
            long_desc = "x" * 200
            ok = common.set_commit_status(
                "pending", long_desc, "bytemark/review", "https://example.com/r", env=env
            )
            self.assertTrue(ok)
            sent = json.loads(capture.read_text(encoding="utf-8"))
            self.assertEqual(sent["state"], "pending")
            self.assertEqual(sent["context"], "bytemark/review")
            self.assertEqual(sent["target_url"], "https://example.com/r")
            self.assertEqual(len(sent["description"]), 140)

            # Dry run
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                self.assertTrue(
                    common.set_commit_status(
                        "success", "ok", "ctx", sha="111", repo="o/r", env={"OA_DRY_RUN": "true"}
                    )
                )
            self.assertIn("[dry-run] status success (ctx) on o/r@111: ok", err_buf.getvalue())

            # Missing token returns False silently
            self.assertFalse(common.set_commit_status("success", "ok", "ctx", sha="111", repo="o/r", env={}))


class TestOpencodeVersion(unittest.TestCase):
    def test_pinned_and_invalid_semver(self) -> None:
        self.assertEqual(opencode_version.resolve_opencode_version("2.4.5"), "2.4.5")
        self.assertEqual(opencode_version.resolve_opencode_version("v2.5.1"), "2.5.1")
        err_buf = io.StringIO()
        with redirect_stderr(err_buf):
            with self.assertRaises(ValueError):
                opencode_version.resolve_opencode_version("not-a-semver")
        self.assertIn("Invalid opencode-version", err_buf.getvalue())

    def test_auto_resolution_with_min_age_and_filtering(self) -> None:
        releases = [
            {"tag_name": "v3.0.0", "draft": False, "prerelease": False, "published_at": "2026-01-01T00:00:00Z"},
            {"tag_name": "v2.9.0", "draft": True, "prerelease": False, "published_at": "2026-01-01T00:00:00Z"},
            {"tag_name": "v2.8.0", "draft": False, "prerelease": True, "published_at": "2026-01-01T00:00:00Z"},
            # Too new (within 24h of now_epoch=1767312000 == 2026-01-02T00:00:00Z)
            {"tag_name": "v2.6.0", "draft": False, "prerelease": False, "published_at": "2026-01-01T20:00:00Z"},
            # Eligible
            {"tag_name": "v2.5.2", "draft": False, "prerelease": False, "published_at": "2026-01-01T00:00:00Z"},
            {"tag_name": "v2.10.0", "draft": False, "prerelease": False, "published_at": "2025-12-30T00:00:00Z"},
        ]

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                payload = json.dumps(releases).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            port = server.server_address[1]
            # 2026-01-02T00:00:00Z == 1767312000
            selected = opencode_version.resolve_opencode_version(
                "auto",
                min_age="24h",
                major="2",
                api_url=f"http://127.0.0.1:{port}",
                now_epoch=1767312000,
                env={},
            )
            # Numeric sort: 2.10.0 > 2.5.2
            self.assertEqual(selected, "2.10.0")
        finally:
            server.shutdown()
            server.server_close()


class TestInstall(unittest.TestCase):
    def test_npm_install_and_cache_hit(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bin_dir = Path(td) / "bin"
            bin_dir.mkdir()
            calls_log = Path(td) / "npm.log"
            install_dir = Path(td) / "install"
            _write_exec(
                bin_dir / "npm",
                f"""#!/usr/bin/env bash
set -euo pipefail
echo "$*" >>"{calls_log}"
prefix=""
while (($# > 0)); do
  if [[ "$1" == "--prefix" ]]; then prefix="$2"; shift 2; else shift; fi
done
mkdir -p "${{prefix}}/node_modules/.bin"
printf '#!/usr/bin/env bash\\necho 2.4.5\\n' >"${{prefix}}/node_modules/.bin/opencode"
chmod +x "${{prefix}}/node_modules/.bin/opencode"
""",
            )
            env = {"PATH": f"{bin_dir}:{os.environ.get('PATH', '')}"}
            path1 = install.install_opencode("2.4.5", str(install_dir), "npm", env=env)
            self.assertTrue(path1.endswith("node_modules/.bin/opencode"))
            # Second call hits cache and does not invoke npm again
            path2 = install.install_opencode("2.4.5", str(install_dir), "npm", env=env)
            self.assertEqual(path1, path2)
            self.assertEqual(len(calls_log.read_text(encoding="utf-8").splitlines()), 1)

    def test_installer_method_and_unsupported(self) -> None:
        script_body = (
            b'#!/usr/bin/env bash\n'
            b'set -euo pipefail\n'
            b'mkdir -p "${HOME}/.opencode/bin"\n'
            b'printf "#!/usr/bin/env bash\\necho 2.4.5\\n" >"${HOME}/.opencode/bin/opencode"\n'
            b'chmod +x "${HOME}/.opencode/bin/opencode"\n'
        )

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                self.send_response(200)
                self.end_headers()
                self.wfile.write(script_body)

            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            port = server.server_address[1]
            with tempfile.TemporaryDirectory() as td:
                install_dir = Path(td) / "inst"
                env = {
                    "PATH": os.environ.get("PATH", ""),
                    "OPENCODE_INSTALLER_URL": f"http://127.0.0.1:{port}/install",
                    "RUNNER_TEMP": td,
                }
                bin_path = install.install_opencode("2.4.5", str(install_dir), "installer", env=env)
                self.assertTrue(bin_path.endswith(".opencode/bin/opencode"))
                self.assertTrue(os.access(bin_path, os.X_OK))

                err_buf = io.StringIO()
                with redirect_stderr(err_buf):
                    with self.assertRaises(ValueError):
                        install.install_opencode("2.4.5", str(install_dir), "brew", env=env)
                self.assertIn("Unsupported install-method", err_buf.getvalue())
        finally:
            server.shutdown()
            server.server_close()


class TestScansStubFinalizeAndLauncher(unittest.TestCase):
    def test_scans_main_requires_route_and_action_path_and_never_uses_cwd(self) -> None:
        """Gemini F5: missing ROUTE_FILE or ACTION_PATH warns, sets phase=failed, exits 0, and never runs cwd scans."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            # Case A: missing ROUTE_FILE -> phase=failed
            out_a = tmp / "gh-out-a.txt"
            err_a = io.StringIO()
            with redirect_stderr(err_a):
                rc_a = scans.main({"GITHUB_OUTPUT": str(out_a), "ACTION_PATH": str(REPO_ROOT)})
            self.assertEqual(rc_a, 0)
            self.assertIn("::warning::", err_a.getvalue())
            self.assertIn("ROUTE_FILE", err_a.getvalue())
            text_a = out_a.read_text(encoding="utf-8")
            self.assertIn("statuses=[]\n", text_a)
            self.assertIn("phase=failed\n", text_a)

            # Case B: empty ACTION_PATH must NOT fall back to cwd and execute untrusted scans
            untrusted = tmp / "untrusted-pr"
            pwn_scan = untrusted / "skills" / "blast-radius" / "scans" / "pwn.py"
            pwn_scan.parent.mkdir(parents=True)
            pwn_marker = tmp / "pwned.txt"
            pwn_scan.write_text(
                f"from pathlib import Path\nPath({str(pwn_marker)!r}).write_text('pwned', encoding='utf-8')\n",
                encoding="utf-8",
            )
            route_file = tmp / "route.json"
            route_file.write_text(
                json.dumps({"skills": ["blast-radius"], "base_ref": "main", "head_sha": "abc123"}),
                encoding="utf-8",
            )
            out_b = tmp / "gh-out-b.txt"
            err_b = io.StringIO()
            prev_cwd = os.getcwd()
            try:
                os.chdir(str(untrusted))
                with redirect_stderr(err_b):
                    rc_b = scans.main(
                        {
                            "GITHUB_OUTPUT": str(out_b),
                            "ROUTE_FILE": str(route_file),
                            "ACTION_PATH": "",
                            "REPO_ROOT": str(untrusted),
                        }
                    )
            finally:
                os.chdir(prev_cwd)
            self.assertEqual(rc_b, 0)
            self.assertFalse(pwn_marker.exists(), "scans.main must never execute scans from cwd when ACTION_PATH is empty")
            self.assertIn("::warning::", err_b.getvalue())
            self.assertIn("ACTION_PATH", err_b.getvalue())
            text_b = out_b.read_text(encoding="utf-8")
            self.assertIn("statuses=[]\n", text_b)
            self.assertIn("phase=failed\n", text_b)

            # Case C: non-existent ACTION_PATH -> phase=failed
            out_c = tmp / "gh-out-c.txt"
            err_c = io.StringIO()
            with redirect_stderr(err_c):
                rc_c = scans.main(
                    {
                        "GITHUB_OUTPUT": str(out_c),
                        "ROUTE_FILE": str(route_file),
                        "ACTION_PATH": str(tmp / "does-not-exist"),
                        "REPO_ROOT": str(untrusted),
                    }
                )
            self.assertEqual(rc_c, 0)
            self.assertIn("::warning::", err_c.getvalue())
            self.assertIn("phase=failed\n", out_c.read_text(encoding="utf-8"))

    def test_finalize_closes_unreported_status_and_skips_when_already_set(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bin_dir = Path(td) / "bin"
            bin_dir.mkdir()
            log_file = Path(td) / "gh-status.jsonl"
            _write_exec(
                bin_dir / "gh",
                f"""#!/usr/bin/env bash
set -euo pipefail
cat >>"{log_file}"
printf '\\n' >>"{log_file}"
""",
            )
            base_env = {
                "PATH": f"{bin_dir}:{os.environ.get('PATH', '')}",
                "GH_TOKEN": "tok",
                "GITHUB_REPOSITORY": "o/r",
                "PR_HEAD_SHA": "deadbeef",
                "STATUS_CONTEXT": "bytemark/review",
            }

            # When post already set status -> no-op
            self.assertEqual(
                finalize.main({**base_env, "ROUTE_SKIP": "false", "POST_STATUS_SET": "true", "RUN_OUTCOME": "success"}),
                0,
            )
            self.assertFalse(log_file.exists())

            # When route skipped -> no-op
            self.assertEqual(
                finalize.main({**base_env, "ROUTE_SKIP": "true", "POST_STATUS_SET": ""}),
                0,
            )
            self.assertFalse(log_file.exists())

            # When post failed before setting status -> sets error status
            self.assertEqual(
                finalize.main({**base_env, "ROUTE_SKIP": "false", "POST_STATUS_SET": "", "POST_OUTCOME": "failure"}),
                0,
            )
            records = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines() if line]
            self.assertEqual(len(records), 1)
            self.assertEqual(records[0]["state"], "error")
            self.assertIn("posting the review", records[0]["description"])

            # When run failed -> exact v1 message
            self.assertEqual(
                finalize.main({**base_env, "ROUTE_SKIP": "false", "POST_STATUS_SET": "", "RUN_OUTCOME": "failure"}),
                0,
            )
            records = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines() if line]
            self.assertEqual(records[1]["description"], "ByteMark review failed across all model tiers.")

    def test_gh_stderr_diagnostics_and_finalize_after_passing_post(self) -> None:
        """Gemini F6: log truncated gh stderr on failure and give accurate finalize message when post succeeded."""
        from bytemark import post_review, route

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "bin"
            bin_dir.mkdir()
            _write_exec(
                bin_dir / "gh",
                """#!/usr/bin/env bash
echo "HTTP 403: Resource not accessible by integration" >&2
echo "second stderr line should not appear" >&2
exit 1
""",
            )
            fail_env = {
                "PATH": f"{bin_dir}:{os.environ.get('PATH', '')}",
                "GH_TOKEN": "tok",
                "GITHUB_REPOSITORY": "o/r",
                "PR_HEAD_SHA": "deadbeef",
            }

            err1 = io.StringIO()
            with redirect_stderr(err1):
                ok_status = common.set_commit_status("success", "ok", "bytemark/review", env=fail_env)
            self.assertFalse(ok_status)
            self.assertIn("HTTP 403: Resource not accessible by integration", err1.getvalue())
            self.assertNotIn("second stderr line", err1.getvalue())

            err2 = io.StringIO()
            with redirect_stderr(err2):
                issues = route.fetch_linked_issues("o/r", 9, env=fail_env)
            self.assertEqual(issues, [])
            self.assertIn("HTTP 403: Resource not accessible by integration", err2.getvalue())

            err3 = io.StringIO()
            with redirect_stderr(err3):
                ok_rev, _ = post_review._post_gh_review(
                    "o/r", 9, {"commit_id": "deadbeef", "event": "COMMENT", "body": "hi"}, fail_env
                )
            self.assertFalse(ok_rev)
            self.assertIn("HTTP 403: Resource not accessible by integration", err3.getvalue())

            # Finalize when post succeeded but set_commit_status failed (status-set=false)
            ok_bin = tmp / "ok-bin"
            ok_bin.mkdir()
            log_file = tmp / "status.jsonl"
            _write_exec(
                ok_bin / "gh",
                f"""#!/usr/bin/env bash
set -euo pipefail
cat >>"{log_file}"
printf '\\n' >>"{log_file}"
""",
            )
            fin_env = {
                "PATH": f"{ok_bin}:{os.environ.get('PATH', '')}",
                "GH_TOKEN": "tok",
                "GITHUB_REPOSITORY": "o/r",
                "PR_HEAD_SHA": "deadbeef",
                "STATUS_CONTEXT": "bytemark/review",
                "ROUTE_SKIP": "false",
                "POST_STATUS_SET": "false",
                "RUN_OUTCOME": "success",
                "POST_OUTCOME": "success",
                "JOB_STATUS": "success",
            }
            self.assertEqual(finalize.main(fin_env), 0)
            rec = json.loads(log_file.read_text(encoding="utf-8").splitlines()[0])
            self.assertEqual(rec["state"], "error")
            self.assertEqual(
                rec["description"],
                "ByteMark review finished, but setting the final commit status failed.",
            )

    def test_finalize_after_passing_post_with_posting_disabled_does_not_claim_posted(self) -> None:
        """Gemini F6 / Regression 1: finalize must not claim a review was posted when post-pr-review is false."""
        from bytemark import post_review

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            fail_bin = tmp / "fail-bin"
            fail_bin.mkdir()
            post_calls = tmp / "post-calls.log"
            _write_exec(
                fail_bin / "gh",
                f"""#!/usr/bin/env bash
printf '%s\\n' "$*" >>"{post_calls}"
echo "HTTP 403: Resource not accessible by integration" >&2
exit 1
""",
            )
            route_file = tmp / "route.json"
            result_file = tmp / "result.json"
            body_file = tmp / "body.md"
            gh_out = tmp / "gh-out.txt"
            route_file.write_text(
                json.dumps(
                    {
                        "repository": "o/r",
                        "pr_number": 9,
                        "head_sha": "deadbeef",
                        "base_ref": "main",
                        "primary_workflow": "feature",
                        "matched_workflows": ["feature"],
                        "door": "two-way-door",
                        "review_mode": "initial",
                    }
                ),
                encoding="utf-8",
            )
            result_file.write_text(
                json.dumps(
                    {
                        "merge_risk": 2,
                        "max_severity": "low",
                        "verdict": "approve",
                        "blast_radius": {"reach": "local", "proof_step": 1, "proven": True, "safety_fact": "ok"},
                        "findings": [],
                    }
                ),
                encoding="utf-8",
            )
            body_file.write_text("All good.\n", encoding="utf-8")

            post_env = {
                "PATH": f"{fail_bin}:{os.environ.get('PATH', '')}",
                "GH_TOKEN": "tok",
                "RUNNER_TEMP": str(tmp),
                "GITHUB_OUTPUT": str(gh_out),
            }
            with redirect_stderr(io.StringIO()):
                ok = post_review.post_review(
                    str(route_file),
                    str(result_file),
                    str(body_file),
                    post_pr_review=False,
                    fail_job_on_risk=True,
                    post_inline_comments=False,
                    env=post_env,
                )
            self.assertTrue(ok)
            self.assertIn("status-set=false\n", gh_out.read_text(encoding="utf-8"))
            self.assertNotIn("/reviews", post_calls.read_text(encoding="utf-8"))

            ok_bin = tmp / "ok-bin"
            ok_bin.mkdir()
            log_file = tmp / "status.jsonl"
            _write_exec(
                ok_bin / "gh",
                f"""#!/usr/bin/env bash
set -euo pipefail
cat >>"{log_file}"
printf '\\n' >>"{log_file}"
""",
            )
            fin_env = {
                "PATH": f"{ok_bin}:{os.environ.get('PATH', '')}",
                "GH_TOKEN": "tok",
                "GITHUB_REPOSITORY": "o/r",
                "PR_HEAD_SHA": "deadbeef",
                "STATUS_CONTEXT": "bytemark/review",
                "ROUTE_SKIP": "false",
                "POST_STATUS_SET": "false",
                "RUN_OUTCOME": "success",
                "POST_OUTCOME": "success",
                "JOB_STATUS": "success",
            }
            self.assertEqual(finalize.main(fin_env), 0)
            rec = json.loads(log_file.read_text(encoding="utf-8").splitlines()[0])
            self.assertEqual(rec["state"], "error")
            self.assertNotIn("posted", rec["description"].lower())
            self.assertEqual(
                rec["description"],
                "ByteMark review finished, but setting the final commit status failed.",
            )

    def test_launcher_isolated_mode_resists_cwd_shadowing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            evil_cwd = Path(td) / "untrusted-pr"
            evil_cwd.mkdir()
            # Plant a shadowing bytemark.py in cwd; python3 -I must ignore it.
            (evil_cwd / "bytemark.py").write_text("raise RuntimeError('SHADOWED')\n", encoding="utf-8")
            out_file = Path(td) / "out.txt"
            proc = subprocess.run(
                [sys.executable, "-I", str(REPO_ROOT / "scripts" / "bytemark.py"), "scans"],
                cwd=str(evil_cwd),
                env={"PATH": os.environ.get("PATH", ""), "GITHUB_OUTPUT": str(out_file), "PYTHONPATH": str(evil_cwd)},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertIn("statuses=[]", out_file.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
