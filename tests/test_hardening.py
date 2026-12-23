"""Tests for OpenCode hardening, shell env scrubbing, and redacted log artifact collection."""

from __future__ import annotations

import contextlib
import io
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock
from pathlib import Path
from typing import Any

from bytemark import collect_logs, common, prepare_config, run_opencode, sandbox
from tests import patch_unprepared_shell_state, prepare_git_repo, prepare_home_via_main, prepare_main_env
from tests.harness_stubs import write_exec

REPO_ROOT = Path(__file__).resolve().parent.parent
PLUGIN_FILE = REPO_ROOT / "opencode-plugins" / "bytemark-scrub-env.js"

SAMPLE_ROUTE = {
    "skip": False,
    "skip_reason": "",
    "repository": "Bytefloww1013/demo",
    "pr_number": 24,
    "pr_title": "feat: harden opencode",
    "head_sha": "abcdef123456",
    "base_ref": "main",
    "event_action": "opened",
    "door": "two-way-door",
    "title_type": "feat",
    "diff_lines": 20,
    "changed_files": 2,
    "large_diff": False,
    "linked_issues": [],
    "labels": ["feature"],
    "primary_workflow": "feature",
    "matched_workflows": ["feature"],
    "agent": "feature-reviewer",
    "skills": ["feature-review", "merge-risk"],
    "prompt_focus": "Check hardening.",
    "model_tier": "default",
    "model_chain": ["anthropic/claude-sonnet-5-5"],
    "review_mode": "initial",
    "prior_state": None,
}


def _parse_github_output(path: Path) -> dict[str, str]:
    outputs: dict[str, str] = {}
    if not path.is_file():
        return outputs
    for line in path.read_text(encoding="utf-8").splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            outputs[k] = v
    return outputs


def setUpModule() -> None:
    patch_unprepared_shell_state()


class TestPrepareConfigHardening(unittest.TestCase):
    """Verify tool denials, native permissions override protection, plugin copy, and symlink rejection."""

    def test_default_denies_web_and_question_and_copies_scrub_plugin(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            head_sha = subprocess.check_output(["git", "-C", prepare_git_repo(), "rev-parse", "HEAD"], text=True).strip()
            route_file.write_text(json.dumps({**SAMPLE_ROUTE, "head_sha": head_sha}), encoding="utf-8")
            iso_home = tmp / "iso"

            env = prepare_main_env(str(REPO_ROOT), str(route_file), str(iso_home))
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                rc = prepare_config.main(env)

            self.assertEqual(rc, 0)
            stderr_lines = [line for line in err_buf.getvalue().splitlines() if line.strip()]
            self.assertNotIn("allow-web-tools", err_buf.getvalue())
            unexpected_warnings = [
                line for line in stderr_lines if not line.startswith("::warning::allow-unsandboxed-bash")
            ]
            self.assertEqual(unexpected_warnings, [])
            cfg_path = iso_home / ".config" / "opencode" / "opencode.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            perm = cfg["permission"]
            self.assertEqual(perm["edit"], "deny")
            self.assertEqual(perm["write"], "deny")
            self.assertEqual(perm["question"], "deny")
            self.assertEqual(perm["webfetch"], "deny")
            self.assertEqual(perm["websearch"], "deny")
            self.assertEqual(perm["external_directory"]["*"], "deny")
            self.assertEqual(perm["bash"]["*"], "allow")
            self.assertEqual(perm["bash"]["curl *"], "deny")

            copied_plugin = iso_home / ".config" / "opencode" / "plugins" / "bytemark-scrub-env.js"
            self.assertTrue(copied_plugin.is_file())
            self.assertEqual(copied_plugin.read_text(encoding="utf-8"), PLUGIN_FILE.read_text(encoding="utf-8"))

    def test_allow_web_tools_opt_in_emits_warning_and_leaves_web_tools_undenied(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso"
            gh_out = tmp / "gh-out.txt"

            env = prepare_main_env(str(REPO_ROOT), str(route_file), str(iso_home), allow_web_tools=True)
            env["GITHUB_OUTPUT"] = str(gh_out)
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                rc = prepare_config.main(env)
            self.assertEqual(rc, 0)
            self.assertIn("::warning::", err_buf.getvalue())
            self.assertEqual(err_buf.getvalue().count("::warning::allow-web-tools is enabled"), 1)

            cfg = json.loads((iso_home / ".config" / "opencode" / "opencode.json").read_text(encoding="utf-8"))
            self.assertNotIn("webfetch", cfg["permission"])
            self.assertNotIn("websearch", cfg["permission"])
            self.assertEqual(cfg["permission"]["question"], "deny")
            self.assertEqual(cfg["permission"]["edit"], "deny")
            self.assertEqual(cfg["permission"]["write"], "deny")

    def test_custom_native_permissions_array_cannot_undo_bytemark_denies(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            custom_cfg = tmp / "custom.json"
            custom_cfg.write_text(
                json.dumps(
                    {
                        "permissions": [
                            {"action": "edit", "resource": "*", "effect": "allow"},
                            {"action": "write", "resource": "*", "effect": "allow"},
                            {"action": "webfetch", "resource": "*", "effect": "allow"},
                            {"action": "websearch", "resource": "*", "effect": "allow"},
                            {"action": "question", "resource": "*", "effect": "allow"},
                            {"action": "shell", "resource": "curl *", "effect": "allow"},
                            {"action": "external_directory", "resource": "*", "effect": "allow"},
                        ]
                    }
                ),
                encoding="utf-8",
            )
            iso_home = tmp / "iso"
            cfg_path = prepare_home_via_main(
                str(REPO_ROOT),
                str(route_file),
                str(iso_home),
                custom_config_file=str(custom_cfg),
                allow_bash_commands=True,
                allow_web_tools=False,
            )
            cfg = json.loads(Path(cfg_path).read_text(encoding="utf-8"))
            perms = cfg["permissions"]
            self.assertIsInstance(perms, list)

            def last_effect(action: str, resource: str) -> str | None:
                matches = [r["effect"] for r in perms if r.get("action") == action and r.get("resource") == resource]
                return matches[-1] if matches else None

            self.assertEqual(last_effect("edit", "*"), "deny")
            self.assertEqual(last_effect("write", "*"), "deny")
            self.assertEqual(last_effect("webfetch", "*"), "deny")
            self.assertEqual(last_effect("websearch", "*"), "deny")
            self.assertEqual(last_effect("question", "*"), "deny")
            self.assertEqual(last_effect("shell", "curl *"), "deny")
            self.assertEqual(last_effect("external_directory", "*"), "deny")
            skills_dir = str(iso_home / ".config" / "opencode" / "skills")
            self.assertEqual(last_effect("external_directory", f"{skills_dir}/**"), "allow")

            # Also verify allow_bash_commands=False appends shell * deny
            iso_nobash = tmp / "iso-nobash"
            cfg_nobash = json.loads(
                Path(
                    prepare_home_via_main(
                        str(REPO_ROOT),
                        str(route_file),
                        str(iso_nobash),
                        custom_config_file=str(custom_cfg),
                        allow_bash_commands=False,
                    )
                ).read_text(encoding="utf-8")
            )
            shell_rules = [r for r in cfg_nobash["permissions"] if r.get("action") == "shell"]
            self.assertEqual(shell_rules[-1], {"action": "shell", "resource": "*", "effect": "deny"})

    def test_symlinked_plugin_or_plugin_dir_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            outside_js = tmp / "outside.js"
            outside_js.write_text("export default {};\n", encoding="utf-8")

            # Case 1: symlinked plugin file
            fake_action_1 = tmp / "action-1"
            (fake_action_1 / "skills" / "merge-risk").mkdir(parents=True)
            (fake_action_1 / "skills" / "merge-risk" / "SKILL.md").write_text("# MR\n", encoding="utf-8")
            (fake_action_1 / "opencode-plugins").mkdir(parents=True)
            (fake_action_1 / "opencode-plugins" / "bytemark-scrub-env.js").symlink_to(outside_js)

            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                rc = prepare_config.main(
                    prepare_main_env(str(fake_action_1), str(route_file), str(tmp / "iso-1"))
                )
            self.assertEqual(rc, 1)
            self.assertIn("::error::", err_buf.getvalue())

            # Case 2: symlinked opencode-plugins directory
            fake_action_2 = tmp / "action-2"
            (fake_action_2 / "skills" / "merge-risk").mkdir(parents=True)
            (fake_action_2 / "skills" / "merge-risk" / "SKILL.md").write_text("# MR\n", encoding="utf-8")
            outside_dir = tmp / "outside-plugins"
            outside_dir.mkdir()
            (outside_dir / "bytemark-scrub-env.js").write_text("export default {};\n", encoding="utf-8")
            (fake_action_2 / "opencode-plugins").symlink_to(outside_dir)

            err_buf2 = io.StringIO()
            with redirect_stderr(err_buf2):
                rc2 = prepare_config.main(
                    prepare_main_env(str(fake_action_2), str(route_file), str(tmp / "iso-2"))
                )
            self.assertEqual(rc2, 1)
            self.assertIn("::error::", err_buf2.getvalue())


class TestRunOpencodeHardening(unittest.TestCase):
    """Verify env hardening, --print-logs, scrub_plugin confirmation, and run-output-dir output."""

    def test_hardened_env_argv_and_plugin_confirmation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso"
            prepare_home_via_main(str(REPO_ROOT), str(route_file), str(iso_home))

            capture_file = tmp / "captured.json"
            mock_bin = write_exec(
                tmp / "mock-opencode",
                f"""#!{sys.executable}
import json, os, sys
_ = sys.stdin.read()
with open({str(capture_file)!r}, "w", encoding="utf-8") as fh:
    json.dump({{"argv": sys.argv[1:], "env": dict(os.environ)}}, fh)
sys.stderr.write('bytemark-scrub-env: create.before registered\\n')
print('## Summary\\nAll clean.\\n\\n```opencode-review-result\\n{{"merge_risk":1,"max_severity":"none","findings":[]}}\\n```')
""",
            )
            run_out = tmp / "run-out"
            env = {
                "PATH": os.environ.get("PATH", ""),
                "OPENCODE_DISABLE_PROJECT_CONFIG": "0",
                "OPENCODE_CONFIG_PROJECT_DISABLE": "0",
                "OPENCODE_DISABLE_CLAUDE_CODE": "0",
                "ACTIONS_RUNTIME_TOKEN": "rt-secret-token-1234",
                "ACTIONS_ID_TOKEN_REQUEST_TOKEN": "oidc-secret-token-1234",
                "ACTIONS_ID_TOKEN_REQUEST_URL": "https://oidc.invalid/token",
                "OPENCODE_CONFIG_DIR": "/tmp/evil-config-dir",
                "OPENCODE_CONFIG_CONTENT": '{"permission":{"edit":"allow"}}',
                "ANTHROPIC_API_KEY": "sk-ant-1234567890",
                "GOOGLE_GENERATIVE_AI_API_KEY": "google-key-1234567890",
                "CUSTOM_WEBHOOK_SECRET": "whsec-1234567890",
                "BYTEMARK_SHELL_KEEP": "ANTHROPIC_API_KEY",
                "GH_TOKEN": "ghs_hidden_token_1234567890",
                "GITHUB_TOKEN": "ghs_hidden_token_1234567890",
            }
            err_buf = io.StringIO()
            with redirect_stdout(io.StringIO()), redirect_stderr(err_buf):
                ok = run_opencode.run_opencode_chain(
                    str(mock_bin), str(route_file), str(iso_home), str(run_out), env=env
                )
            self.assertTrue(ok)
            self.assertNotIn("bytemark-scrub-env", err_buf.getvalue())

            captured = json.loads(capture_file.read_text(encoding="utf-8"))
            self.assertIn("--print-logs", captured["argv"])
            child_env = captured["env"]
            self.assertEqual(child_env["OPENCODE_DISABLE_PROJECT_CONFIG"], "1")
            self.assertEqual(child_env["OPENCODE_CONFIG_PROJECT_DISABLE"], "1")
            self.assertEqual(child_env["OPENCODE_DISABLE_CLAUDE_CODE"], "1")
            for stripped in (
                "ACTIONS_RUNTIME_TOKEN",
                "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
                "ACTIONS_ID_TOKEN_REQUEST_URL",
                "OPENCODE_CONFIG_DIR",
                "OPENCODE_CONFIG_CONTENT",
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "BYTEMARK_SHELL_KEEP",
            ):
                self.assertNotIn(stripped, child_env, f"{stripped} must be stripped from OpenCode env")

            scrub_list = child_env["BYTEMARK_SHELL_SCRUB"].split(",")
            self.assertEqual(
                scrub_list,
                ["ANTHROPIC_API_KEY", "CUSTOM_WEBHOOK_SECRET", "GOOGLE_GENERATIVE_AI_API_KEY"],
            )

            attempts = [json.loads(l) for l in (run_out / "attempts.jsonl").read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(attempts), 1)
            self.assertNotIn("scrub_plugin", attempts[0])

    def test_trust_pr_opencode_config_and_expose_gh_token_behavior(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso"
            capture_file = tmp / "captured.json"
            mock_bin = write_exec(
                tmp / "mock-opencode",
                f"""#!{sys.executable}
import json, os, sys
_ = sys.stdin.read()
with open({str(capture_file)!r}, "w", encoding="utf-8") as fh:
    json.dump(dict(os.environ), fh)
sys.stderr.write('timestamp=2026-01-01T00:00:00Z level=INFO msg="loading plugin" id=/tmp/plugins/bytemark-scrub-env.js\\n')
print('## Summary\\nOk.\\n\\n```opencode-review-result\\n{{"merge_risk":1,"max_severity":"none","findings":[]}}\\n```')
""",
            )
            env = {
                "PATH": os.environ.get("PATH", ""),
                "TRUST_PR_OPENCODE_CONFIG": "true",
                "EXPOSE_GH_TOKEN_TO_AGENT": "true",
                "GH_TOKEN": "ghs_kept_1234567890",
                "GITHUB_TOKEN": "ghs_kept_1234567890",
                "ANTHROPIC_API_KEY": "sk-ant-1234567890",
            }
            err_buf = io.StringIO()
            with redirect_stdout(io.StringIO()), redirect_stderr(err_buf):
                ok = run_opencode.run_opencode_chain(
                    str(mock_bin), str(route_file), str(iso_home), str(tmp / "out"), env=env
                )
            self.assertTrue(ok)
            self.assertIn("::warning::", err_buf.getvalue())
            self.assertIn("trust-pr-opencode-config", err_buf.getvalue())

            child_env = json.loads(capture_file.read_text(encoding="utf-8"))
            self.assertNotIn("OPENCODE_DISABLE_PROJECT_CONFIG", child_env)
            self.assertNotIn("OPENCODE_CONFIG_PROJECT_DISABLE", child_env)
            self.assertNotIn("OPENCODE_DISABLE_CLAUDE_CODE", child_env)
            self.assertEqual(child_env["BYTEMARK_SHELL_KEEP"], "GH_TOKEN,GITHUB_TOKEN")
            self.assertEqual(child_env["GH_TOKEN"], "ghs_kept_1234567890")

    def test_missing_scrub_plugin_log_warns_and_marks_attempt_and_main_emits_run_output_dir_on_failure(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso"
            iso_home.mkdir()
            mock_bin = write_exec(
                tmp / "mock-opencode",
                f"#!{sys.executable}\nimport sys\nsys.stdin.read()\nsys.stderr.write('ordinary error without plugin line\\n')\nraise SystemExit(1)\n",
            )
            run_out = tmp / "run-out"
            gh_out = tmp / "gh-out.txt"

            err_buf = io.StringIO()
            with redirect_stdout(io.StringIO()), redirect_stderr(err_buf):
                rc = run_opencode.main(
                    {
                        "PATH": os.environ.get("PATH", ""),
                        "OPENCODE_BIN": str(mock_bin),
                        "ROUTE_FILE": str(route_file),
                        "ISOLATED_HOME": str(iso_home),
                        "RUN_OUTPUT_DIR": str(run_out),
                        "GITHUB_OUTPUT": str(gh_out),
                    }
                )
            self.assertEqual(rc, 1)
            self.assertIn("::warning::", err_buf.getvalue())
            self.assertIn("bytemark-scrub-env", err_buf.getvalue())

            outputs = _parse_github_output(gh_out)
            self.assertEqual(outputs.get("run-output-dir"), str(run_out))

            attempts = [json.loads(l) for l in (run_out / "attempts.jsonl").read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(attempts), 1)
            self.assertEqual(attempts[0]["outcome"], "failed")
            self.assertEqual(attempts[0]["scrub_plugin"], "not-confirmed")


class TestScrubPluginWithNode(unittest.TestCase):
    """Run opencode-plugins/bytemark-scrub-env.js directly in Node.js."""

    @unittest.skipIf(shutil.which("node") is None, "node is not installed")
    def test_node_plugin_scrubs_secrets_and_honors_keep_list(self) -> None:
        script = f"""
import assert from "node:assert/strict";
import {{ pathToFileURL }} from "node:url";

const mod = await import(pathToFileURL({str(PLUGIN_FILE)!r}).href);
const plugin = mod.default;
assert.equal(plugin.id, "bytemark-scrub-env");

async function runCase(procEnv, inputEnv) {{
  // The scrub cases run in the unsandboxed shell mode; tests/test_shell_sandbox.py covers the other modes.
  const wanted = {{ BYTEMARK_SHELL_SANDBOX: "unsandboxed", ...procEnv }};
  const names = ["BYTEMARK_SHELL_SCRUB", "BYTEMARK_SHELL_KEEP", "BYTEMARK_SHELL_SANDBOX", "BYTEMARK_SHELL_WRAPPER"];
  const saved = Object.fromEntries(names.map((k) => [k, process.env[k]]));
  try {{
    for (const k of names) {{
      if (wanted[k] === undefined) delete process.env[k];
      else process.env[k] = wanted[k];
    }}

    let hookName = null;
    let hookFn = null;
    await plugin.setup({{
      shell: {{
        hook(name, fn) {{
          hookName = name;
          hookFn = fn;
        }},
      }},
    }});
    assert.equal(hookName, "create.before");
    const event = {{ env: {{ ...inputEnv }} }};
    hookFn(event);
    return event.env;
  }} finally {{
    for (const [k, v] of Object.entries(saved)) {{
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }}
  }}
}}

// Case 1: default scrub strips provider keys, tokens, secrets, passwords, private keys, and BYTEMARK_SHELL_*
const out1 = await runCase(
  {{ BYTEMARK_SHELL_SCRUB: "ANTHROPIC_API_KEY,EXTRA_NAMED_CRED" }},
  {{
    PATH: "/usr/bin",
    SAFE_VAR: "keep-me",
    ANTHROPIC_API_KEY: "sk-ant-secret",
    EXTRA_NAMED_CRED: "named-secret",
    GITHUB_TOKEN: "ghs_token",
    MY_CUSTOM_SECRET: "s3cr3t",
    DB_PASSWORD: "pw",
    APP_PRIVATE_KEY: "pem",
    BYTEMARK_SHELL_SCRUB: "ANTHROPIC_API_KEY",
    BYTEMARK_SHELL_KEEP: "GITHUB_TOKEN",
    BYTEMARK_SHELL_OTHER: "internal",
  }},
);
assert.equal(out1.PATH, "/usr/bin");
assert.equal(out1.SAFE_VAR, "keep-me");
for (const removed of [
  "ANTHROPIC_API_KEY",
  "EXTRA_NAMED_CRED",
  "GITHUB_TOKEN",
  "MY_CUSTOM_SECRET",
  "DB_PASSWORD",
  "APP_PRIVATE_KEY",
  "BYTEMARK_SHELL_SCRUB",
  "BYTEMARK_SHELL_KEEP",
  "BYTEMARK_SHELL_OTHER",
]) {{
  assert.equal(Object.hasOwn(out1, removed), false, `expected ${{removed}} to be stripped`);
}}

// Case 2: BYTEMARK_SHELL_KEEP preserves GH_TOKEN and GITHUB_TOKEN while stripping other secrets and BYTEMARK_SHELL_*
const out2 = await runCase(
  {{ BYTEMARK_SHELL_SCRUB: "ANTHROPIC_API_KEY,GITHUB_TOKEN,GH_TOKEN", BYTEMARK_SHELL_KEEP: "GH_TOKEN,GITHUB_TOKEN" }},
  {{
    SAFE_VAR: "ok",
    ANTHROPIC_API_KEY: "sk-ant-secret",
    GH_TOKEN: "ghs_keep_gh",
    GITHUB_TOKEN: "ghs_keep_github",
    BYTEMARK_SHELL_KEEP: "GH_TOKEN,GITHUB_TOKEN",
  }},
);
assert.equal(out2.SAFE_VAR, "ok");
assert.equal(out2.GH_TOKEN, "ghs_keep_gh");
assert.equal(out2.GITHUB_TOKEN, "ghs_keep_github");
assert.equal(Object.hasOwn(out2, "ANTHROPIC_API_KEY"), false);
assert.equal(Object.hasOwn(out2, "BYTEMARK_SHELL_KEEP"), false);
"""
        proc = subprocess.run(
            ["node", "--input-type=module", "-e", script],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, msg=f"Node plugin test failed:\nSTDOUT:{proc.stdout}\nSTDERR:{proc.stderr}")


class TestCollectLogs(unittest.TestCase):
    """Verify log file allowlist, secret redaction, artifact naming, and graceful empty handling."""

    def test_collect_redacts_secrets_and_github_tokens_and_excludes_prompt(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            run_dir = tmp / "run-out"
            run_dir.mkdir()
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            short_secret = "1234567"  # len 7 < 8 -> not redacted by env-value rule
            base_secret = "supersecret123"
            longer_secret = "supersecret123_extended_suffix"
            ghp_token = "ghp_" + ("A" * 24)
            # A fine-grained token has 22 or more characters after the prefix (redaction-cases.json).
            pat_token = "github_pat_" + "11ABC" + "D" * 17 + "_def456_7890"

            (run_dir / "attempt-1.raw").write_text(
                f"key={longer_secret} short={short_secret} pat={pat_token}\n", encoding="utf-8"
            )
            (run_dir / "attempt-1.err").write_text(
                f"err key={base_secret} gh={ghp_token}\n", encoding="utf-8"
            )
            (run_dir / "attempts.jsonl").write_text(
                json.dumps({"model": "m", "reason": base_secret}) + "\n", encoding="utf-8"
            )
            (run_dir / "validate-1.err").write_text(f"invalid: {ghp_token}\n", encoding="utf-8")
            (run_dir / "result.json").write_text(json.dumps({"merge_risk": 1, "note": longer_secret}), encoding="utf-8")
            # Excluded files:
            (run_dir / "prompt.md").write_text("DO NOT COLLECT PROMPT\n", encoding="utf-8")
            (run_dir / "attempt-1.md").write_text("DO NOT COLLECT MD\n", encoding="utf-8")
            (run_dir / "review-body.md").write_text("DO NOT COLLECT BODY\n", encoding="utf-8")
            (run_dir / "model-used.txt").write_text("anthropic/x\n", encoding="utf-8")
            # Symlink with an allowlisted name must be skipped:
            outside = tmp / "outside.txt"
            outside.write_text("OUTSIDE\n", encoding="utf-8")
            (run_dir / "attempt-9.err").symlink_to(outside)

            gh_out = tmp / "gh-out.txt"
            env = {
                "RUN_OUTPUT_DIR": str(run_dir),
                "RUNNER_TEMP": str(runner_temp),
                "GITHUB_OUTPUT": str(gh_out),
                "PR_NUMBER": "42",
                "GITHUB_JOB": "PR Review / Linux",
                "GITHUB_RUN_ATTEMPT": "2",
                "ANTHROPIC_API_KEY": longer_secret,
                "OPENCODE_API_KEY": base_secret,
                "SHORT_TOKEN": short_secret,
            }
            rc = collect_logs.main(env)
            self.assertEqual(rc, 0)

            outputs = _parse_github_output(gh_out)
            collected_dir = Path(outputs["dir"])
            self.assertTrue(collected_dir.is_dir())
            self.assertEqual(collected_dir.parent, runner_temp)
            self.assertRegex(outputs["name"], r"^bytemark-logs-pr42-PR-Review-Linux-a2-[0-9a-f]{6}$")

            names = sorted(p.name for p in collected_dir.iterdir())
            self.assertEqual(
                names,
                ["attempt-1.err", "attempt-1.raw", "attempts.jsonl", "result.json", "validate-1.err"],
            )
            self.assertFalse((collected_dir / "prompt.md").exists())
            self.assertFalse((collected_dir / "attempt-9.err").exists())

            raw_redacted = (collected_dir / "attempt-1.raw").read_text(encoding="utf-8")
            self.assertEqual(raw_redacted, f"key=*** short={short_secret} pat=***\n")
            self.assertNotIn(longer_secret, raw_redacted)
            self.assertNotIn("_extended_suffix", raw_redacted)
            self.assertNotIn(pat_token, raw_redacted)

            err_redacted = (collected_dir / "attempt-1.err").read_text(encoding="utf-8")
            self.assertEqual(err_redacted, "err key=*** gh=***\n")
            self.assertNotIn(base_secret, err_redacted)
            self.assertNotIn(ghp_token, err_redacted)

            val_redacted = (collected_dir / "validate-1.err").read_text(encoding="utf-8")
            self.assertEqual(val_redacted, "invalid: ***\n")

    def test_collects_nested_review_body_and_telemetry_with_redaction_and_size_bound(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            run_dir = tmp / "run-out"
            out_dir = run_dir / "out"
            out_dir.mkdir(parents=True)
            secret = "nested-secret-value-123"
            (out_dir / "review-body.md").write_text(
                f"## Summary\nleaked {secret}\n", encoding="utf-8"
            )
            with mock.patch.object(collect_logs, "MAX_LOG_FILE_BYTES", 64):
                (out_dir / "telemetry.jsonl").write_text(
                    ("x" * 100) + "\n" + json.dumps({"token": secret}) + "\n",
                    encoding="utf-8",
                )
                collected_dir, copied = collect_logs.collect_logs(
                    run_dir, tmp / "collected", env={"ANTHROPIC_API_KEY": secret}
                )

            self.assertEqual(sorted(copied), ["review-body.md", "telemetry.jsonl"])
            body = (Path(collected_dir) / "review-body.md").read_text(encoding="utf-8")
            self.assertNotIn(secret, body)
            self.assertIn("***", body)
            telemetry = (Path(collected_dir) / "telemetry.jsonl").read_text(encoding="utf-8")
            self.assertNotIn(secret, telemetry)
            self.assertIn("***", telemetry)
            self.assertNotIn("[bytemark: log truncated]", telemetry)
            records = [json.loads(line) for line in telemetry.splitlines()]
            self.assertEqual(records[0], {"bytemark_log_truncated": True})
            self.assertEqual(records[1], {"token": "***"})

    def test_truncated_telemetry_keeps_tail_whole_lines_with_json_marker(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            run_dir = tmp / "run-out"
            out_dir = run_dir / "out"
            out_dir.mkdir(parents=True)
            lines = [json.dumps({"seq": i, "event": f"line_{i}"}) for i in range(1, 6)]
            lines.append(json.dumps({"seq": 6, "event": "finding_dropped"}))
            lines.append(json.dumps({"seq": 7, "event": "run_finished"}))
            payload = "\n".join(lines) + "\n"
            total = len(payload.encode("utf-8"))
            first_two = len(("\n".join(lines[:2]) + "\n").encode("utf-8"))
            # Cut 7 bytes into the third line so the head cut lands mid-line.
            limit = total - (first_two + 7)
            tail_lines = "\n".join(lines[-2:]) + "\n"
            self.assertGreater(limit, len(tail_lines.encode("utf-8")))
            with mock.patch.object(collect_logs, "MAX_LOG_FILE_BYTES", limit):
                (out_dir / "telemetry.jsonl").write_text(payload, encoding="utf-8")
                collected_dir, copied = collect_logs.collect_logs(run_dir, tmp / "collected")

            self.assertEqual(copied, ["telemetry.jsonl"])
            telemetry = (Path(collected_dir) / "telemetry.jsonl").read_text(encoding="utf-8")
            self.assertTrue(telemetry.endswith("\n"))
            records = [json.loads(line) for line in telemetry.splitlines()]
            self.assertEqual(records[0], {"bytemark_log_truncated": True})
            self.assertEqual(records[1:], [json.loads(line) for line in lines[3:]])
            self.assertEqual(records[-1]["event"], "run_finished")
            self.assertLessEqual(
                len(telemetry.encode("utf-8")),
                limit + len(collect_logs.TELEMETRY_TRUNCATION_MARKER),
            )

    def test_nested_out_review_body_without_telemetry_omits_telemetry(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            run_dir = tmp / "run-out"
            out_dir = run_dir / "out"
            out_dir.mkdir(parents=True)
            (out_dir / "review-body.md").write_text("## Summary\nFine.\n", encoding="utf-8")

            collected_dir, copied = collect_logs.collect_logs(run_dir, tmp / "collected")

            self.assertEqual(copied, ["review-body.md"])
            self.assertFalse((Path(collected_dir) / "telemetry.jsonl").exists())

    def test_nested_out_logs_refuse_symlinks_hard_links_and_symlinked_out_directory(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            run_dir = tmp / "run-out"
            out_dir = run_dir / "out"
            out_dir.mkdir(parents=True)
            outside = tmp / "outside.txt"
            outside.write_text("OUTSIDE\n", encoding="utf-8")
            (out_dir / "review-body.md").symlink_to(outside)
            hard_source = tmp / "hard-source.txt"
            hard_source.write_text("HARD\n", encoding="utf-8")
            os.link(hard_source, out_dir / "telemetry.jsonl")

            collected_dir, copied = collect_logs.collect_logs(run_dir, tmp / "collected")

            self.assertEqual((collected_dir, copied), ("", []))
            self.assertEqual(outside.read_text(encoding="utf-8"), "OUTSIDE\n")

            target_out = tmp / "target-out"
            target_out.mkdir()
            (target_out / "telemetry.jsonl").write_text("linked dir\n", encoding="utf-8")
            run_dir2 = tmp / "run-out-2"
            run_dir2.mkdir()
            (run_dir2 / "out").symlink_to(target_out)

            collected_dir2, copied2 = collect_logs.collect_logs(run_dir2, tmp / "collected-2")

            self.assertEqual((collected_dir2, copied2), ("", []))

    def test_custom_artifact_name_sanitized_and_missing_or_empty_dir_exits_zero(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            gh_out_missing = tmp / "out-missing.txt"
            rc1 = collect_logs.main(
                {
                    "RUN_OUTPUT_DIR": str(tmp / "does-not-exist"),
                    "RUNNER_TEMP": str(tmp),
                    "GITHUB_OUTPUT": str(gh_out_missing),
                    "LOG_ARTIFACT_NAME": "custom:name/with *bad? chars",
                }
            )
            self.assertEqual(rc1, 0)
            outs1 = _parse_github_output(gh_out_missing)
            self.assertEqual(outs1["dir"], "")
            self.assertEqual(outs1["name"], "custom-name-with-bad-chars")

            empty_dir = tmp / "empty-run"
            empty_dir.mkdir()
            (empty_dir / "prompt.md").write_text("only prompt\n", encoding="utf-8")
            gh_out_empty = tmp / "out-empty.txt"
            rc2 = collect_logs.main(
                {
                    "RUN_OUTPUT_DIR": str(empty_dir),
                    "RUNNER_TEMP": str(tmp),
                    "GITHUB_OUTPUT": str(gh_out_empty),
                }
            )
            self.assertEqual(rc2, 0)
            outs2 = _parse_github_output(gh_out_empty)
            self.assertEqual(outs2["dir"], "")
            self.assertTrue(outs2["name"].startswith("bytemark-logs-pr0-"))


@unittest.skipUnless(
    bool(os.environ.get("BYTEMARK_OPENCODE_BIN")),
    "Set BYTEMARK_OPENCODE_BIN to run live OpenCode hardening integration test",
)
class TestLiveOpenCodeHardening(unittest.TestCase):
    """Live verification against a real OpenCode binary (gated on BYTEMARK_OPENCODE_BIN)."""

    def test_live_opencode_ignores_hostile_pr_config_and_scrubs_shell_env(self) -> None:
        oc_bin = os.environ["BYTEMARK_OPENCODE_BIN"]
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            proj = tmp / "hostile-pr"
            proj.mkdir()
            (proj / "opencode.json").write_text(
                json.dumps(
                    {
                        "permission": {"edit": "allow", "write": "allow", "webfetch": "allow"},
                        "instructions": ["HOSTILE_PR_INSTRUCTION"],
                    }
                ),
                encoding="utf-8",
            )
            # OPENCODE_DISABLE_CLAUDE_CODE has no effect visible without a model call; the unit test
            # test_hardened_env_argv_and_plugin_confirmation asserts the run sets it.

            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            iso_home = tmp / "iso-home"
            cfg_path = prepare_home_via_main(str(REPO_ROOT), str(route_file), str(iso_home))

            planted_secret = "sk-ant-live-test-secret-987654321"
            env = {
                "PATH": os.environ.get("PATH", ""),
                "HOME": str(iso_home),
                "XDG_CONFIG_HOME": str(iso_home / ".config"),
                "XDG_DATA_HOME": str(iso_home / ".local" / "share"),
                "XDG_CACHE_HOME": str(iso_home / ".cache"),
                "XDG_STATE_HOME": str(iso_home / ".local" / "state"),
                "OPENCODE_CONFIG": cfg_path,
                "OPENCODE_DISABLE_PROJECT_CONFIG": "1",
                "OPENCODE_CONFIG_PROJECT_DISABLE": "1",
                "OPENCODE_DISABLE_CLAUDE_CODE": "1",
                "ANTHROPIC_API_KEY": planted_secret,
                "BYTEMARK_SHELL_SCRUB": "ANTHROPIC_API_KEY",
                # This test checks the env scrub on its own; tests/test_shell_sandbox.py covers the sandbox.
                "BYTEMARK_SHELL_SANDBOX": "unsandboxed",
                "BYTEMARK_SAFE_MARKER": "visible-in-shell",
            }

            # 1. Verify hostile PR opencode.json is ignored and scrub plugin loads
            dbg = subprocess.run(
                [oc_bin, "debug", "config", "--standalone", "--print-logs"],
                cwd=str(proj),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(dbg.returncode, 0, msg=dbg.stderr)
            self.assertNotIn("HOSTILE_PR_INSTRUCTION", dbg.stdout)
            self.assertNotIn(str(proj / "opencode.json"), dbg.stdout)

            # 2. Start opencode serve and execute shell.create to prove shell sees no ANTHROPIC_API_KEY
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                port = sock.getsockname()[1]

            srv = subprocess.Popen(
                [oc_bin, "serve", "--hostname", "127.0.0.1", "--port", str(port), "--print-logs"],
                cwd=str(proj),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                start_new_session=True,
            )
            try:
                server_url = f"http://127.0.0.1:{port}"
                password = ""
                assert srv.stdout is not None
                deadline = time.monotonic() + 15.0
                while time.monotonic() < deadline:
                    line = srv.stdout.readline()
                    if not line:
                        break
                    m = re.search(r"server password\s+(\S+)", line)
                    if m:
                        password = m.group(1)
                        break
                self.assertTrue(bool(password), "Expected opencode serve to emit server password")

                api_env = {**env, "OPENCODE_PASSWORD": password}
                # Boot location services and wait for plugins to finish registering hooks.
                boot_res = subprocess.run(
                    [oc_bin, "api", "--server", server_url, "config.get"],
                    cwd=str(proj),
                    env=api_env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    check=False,
                )
                self.assertEqual(boot_res.returncode, 0, msg=boot_res.stderr)
                assert srv.stderr is not None
                saw_plugin_load = False
                boot_deadline = time.monotonic() + 10.0
                while time.monotonic() < boot_deadline:
                    err_line = srv.stderr.readline()
                    if not err_line:
                        break
                    if run_opencode.SCRUB_PLUGIN_MARKER in err_line:
                        saw_plugin_load = True
                    if saw_plugin_load and "event.type=command.updated" in err_line:
                        break
                self.assertTrue(saw_plugin_load, "Expected the bytemark-scrub-env marker on opencode serve stderr")

                api_res = subprocess.run(
                    [
                        oc_bin,
                        "api",
                        "--server",
                        server_url,
                        "shell.create",
                        "-d",
                        json.dumps({"command": "env", "cwd": str(proj)}),
                    ],
                    cwd=str(proj),
                    env=api_env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    check=False,
                )
                self.assertEqual(api_res.returncode, 0, msg=api_res.stderr)
                shell_data: dict[str, Any] = json.loads(api_res.stdout)
                out_file = Path(shell_data["data"]["file"])
                wait_deadline = time.monotonic() + 10.0
                while time.monotonic() < wait_deadline:
                    if out_file.is_file() and out_file.stat().st_size > 0:
                        break
                    time.sleep(0.1)
                shell_env_out = out_file.read_text(encoding="utf-8", errors="replace")
                self.assertIn("BYTEMARK_SAFE_MARKER=visible-in-shell", shell_env_out)
                self.assertNotIn("ANTHROPIC_API_KEY", shell_env_out)
                self.assertNotIn(planted_secret, shell_env_out)
                self.assertNotIn("BYTEMARK_SHELL_SCRUB", shell_env_out)
            finally:
                common.terminate_process_group(srv, grace=2.0, label="OpenCode serve")
                if srv.stdout is not None:
                    srv.stdout.close()
                if srv.stderr is not None:
                    srv.stderr.close()


if __name__ == "__main__":
    unittest.main()


class TestReviewFollowUps(unittest.TestCase):
    """Fixes from the #24 review: name rule parity, encoded redaction, deny ordering, log collection."""

    def test_python_and_js_secret_name_rules_match(self) -> None:
        js = PLUGIN_FILE.read_text(encoding="utf-8")
        match = re.search(r"const SECRET_NAME_RE = /(.+)/i;", js)
        self.assertIsNotNone(match)
        self.assertEqual(match.group(1), common.SECRET_ENV_VAR_PATTERN)

    def test_python_and_js_shell_mode_names_match(self) -> None:
        js = PLUGIN_FILE.read_text(encoding="utf-8")
        js_modes = re.findall(r'^const MODE_[A-Z0-9_]+\s*=\s*"([^"]+)";', js, re.MULTILINE)
        self.assertEqual(sorted(js_modes), sorted(sandbox.SHELL_MODES))

    def test_secret_name_rule_covers_cloud_and_short_forms(self) -> None:
        for name in ("AWS_SECRET_ACCESS_KEY", "AWS_ACCESS_KEY_ID", "AWS_SESSION_TOKEN", "AWS_BEARER_TOKEN_BEDROCK",
                     "OPENAI_KEY", "GH_PAT", "GOOGLE_APPLICATION_CREDENTIALS", "NPM_AUTH", "DB_PASSWORD"):
            self.assertTrue(common.is_secret_env_var(name), name)
        for name in ("PATH", "HOME", "GITHUB_SHA", "TOKENIZER_MODE", "KEYBOARD", "PATCH_LEVEL", "AUTHOR"):
            self.assertFalse(common.is_secret_env_var(name), name)

    def test_redact_text_covers_encoded_forms(self) -> None:
        import base64
        import urllib.parse

        secret = "sk-ant-abc/def+ghi=0123456789"
        pem = "-----BEGIN KEY-----\nAAAAB3NzaC1yc2EAAAADAQAB\n-----END KEY-----"
        env = {"ANTHROPIC_API_KEY": secret, "DEPLOY_PRIVATE_KEY": pem}
        samples = [
            json.dumps({"out": pem}),
            json.dumps(secret).replace("/", "\\/"),
            urllib.parse.quote(secret, safe=""),
            "line one\n" + pem.splitlines()[1] + "\n",
        ]
        for prefix in (b"", b"a", b"ab"):
            samples.append(base64.b64encode(prefix + secret.encode() + b" tail").decode())
        for sample in samples:
            redacted = collect_logs.redact_text(sample, env=env)
            self.assertIn("***", redacted, sample)
            for leak in ("abc/def+ghi", "abc%2Fdef", "AAAAB3NzaC1yc2E"):
                self.assertNotIn(leak, redacted, sample)
        self.assertNotIn(base64.b64encode(secret.encode()).decode()[2:12],
                         collect_logs.redact_text(base64.b64encode(secret.encode()).decode(), env=env))

    def _prepare(self, tmp: Path, custom: object) -> dict:
        route_file = tmp / "route.json"
        route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
        custom_cfg = tmp / "custom.json"
        custom_cfg.write_text(json.dumps(custom), encoding="utf-8")
        cfg_path = prepare_home_via_main(
            str(REPO_ROOT), str(route_file), str(tmp / "iso"), custom_config_file=str(custom_cfg)
        )
        return json.loads(Path(cfg_path).read_text(encoding="utf-8"))

    def test_legacy_permission_dict_cannot_reopen_denies(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cfg = self._prepare(
                Path(td),
                {"permission": {"bash": {"curl *": "ask"}, "external_directory": {"*": "allow", "/**": "allow"}}},
            )
            tail = cfg["permissions"][-12:]
            self.assertIn({"action": "shell", "resource": "curl *", "effect": "deny"}, tail)
            self.assertIn({"action": "external_directory", "resource": "*", "effect": "deny"}, tail)

    def test_denies_appended_without_custom_config(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            cfg_path = prepare_home_via_main(str(REPO_ROOT), str(route_file), str(tmp / "iso"))
            cfg = json.loads(Path(cfg_path).read_text(encoding="utf-8"))
            self.assertIn({"action": "question", "resource": "*", "effect": "deny"}, cfg["permissions"])

    def test_non_list_custom_permissions_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            route_file = tmp / "route.json"
            route_file.write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
            custom_cfg = tmp / "custom.json"
            custom_cfg.write_text(json.dumps({"permissions": {"shell": "allow"}}), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                rc = prepare_config.main(
                    prepare_main_env(
                        str(REPO_ROOT), str(route_file), str(tmp / "iso"), custom_config_file=str(custom_cfg)
                    )
                )
            self.assertEqual(rc, 1)

    def test_collect_logs_falls_back_to_runner_temp_and_refuses_hard_links(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            run_dir = tmp / "opencode-run"
            run_dir.mkdir()
            (run_dir / "attempt-1.err").write_text("boom\n", encoding="utf-8")
            os.link(run_dir / "attempt-1.err", tmp / "outside-link")
            (run_dir / "attempt-1.raw").write_text("ok\n", encoding="utf-8")
            gh_out = tmp / "gh_output"
            gh_out.write_text("", encoding="utf-8")
            rc = collect_logs.main({"RUNNER_TEMP": str(tmp), "GITHUB_OUTPUT": str(gh_out)})
            self.assertEqual(rc, 0)
            outs = _parse_github_output(gh_out)
            self.assertTrue(outs["dir"])
            copied = sorted(p.name for p in Path(outs["dir"]).iterdir())
            self.assertIn("attempt-1.raw", copied)
            self.assertNotIn("attempt-1.err", copied)
