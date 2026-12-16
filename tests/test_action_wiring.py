"""End-to-end composite action wiring test for action.yml.

Parses action.yml with PyYAML, simulates GitHub Actions composite step execution (including
`if:` expressions, `${{ ... }}` interpolation, `env:`, `shell:`, `GITHUB_OUTPUT`, and stubbed
`uses:` steps), and exercises the real Python launcher with PATH-stubbed `gh`, `npm`, and
`opencode`.
"""

from __future__ import annotations

import hashlib
import http.server
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any

import yaml

from bytemark import harness

REPO_ROOT = Path(__file__).resolve().parent.parent
ACTION_YML = REPO_ROOT / "action.yml"

EXPR_BLOCK_RE = re.compile(r"\$\{\{\s*(.*?)\s*\}\}")
STEP_OUT_REF_RE = re.compile(r"\bsteps\.([A-Za-z0-9_-]+)\.outputs\.([A-Za-z0-9_-]+)\b")
TOKEN_RE = re.compile(
    r"""
    \s*(?:
        (?P<op>&&|\|\||==|!=|[()])
      | (?P<str>'(?:''|[^'])*')
      | (?P<ident>[A-Za-z_][A-Za-z0-9_.-]*)
      | (?P<bad>\S)
    )
    """,
    re.VERBOSE,
)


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


def _is_truthy(val: Any) -> bool:
    if isinstance(val, bool):
        return val
    if val is None:
        return False
    if isinstance(val, (int, float)):
        return val != 0
    if isinstance(val, str):
        return val != ""
    return bool(val)


def _to_str(val: Any) -> str:
    if val is None:
        return ""
    if isinstance(val, bool):
        return "true" if val else "false"
    return str(val)


class _ExprParser:
    """Strict recursive-descent evaluator for the GitHub Actions expression forms in action.yml."""

    def __init__(self, text: str, ctx: dict[str, Any]) -> None:
        self.text = text
        self.ctx = ctx
        self.tokens: list[tuple[str, str]] = []
        self.saw_status_func = False
        pos = 0
        while pos < len(text):
            m = TOKEN_RE.match(text, pos)
            if not m:
                break
            pos = m.end()
            kind = m.lastgroup
            if kind is None:
                continue
            val = m.group(kind)
            if kind == "bad":
                raise ValueError(f"Unsupported token {val!r} in expression: {text!r}")
            self.tokens.append((kind, val))
        self.idx = 0

    def _peek(self) -> tuple[str, str] | None:
        if self.idx < len(self.tokens):
            return self.tokens[self.idx]
        return None

    def _consume(self, expected_val: str | None = None) -> tuple[str, str]:
        tok = self._peek()
        if tok is None:
            raise ValueError(f"Unexpected end of expression: {self.text!r}")
        if expected_val is not None and tok[1] != expected_val:
            raise ValueError(f"Expected {expected_val!r} but got {tok[1]!r} in expression: {self.text!r}")
        self.idx += 1
        return tok

    def parse(self) -> Any:
        val = self._parse_or()
        if self._peek() is not None:
            raise ValueError(f"Trailing tokens starting at {self._peek()!r} in expression: {self.text!r}")
        return val

    def _parse_or(self) -> Any:
        left = self._parse_and()
        while self._peek() == ("op", "||"):
            self._consume("||")
            right = self._parse_and()
            left = left if _is_truthy(left) else right
        return left

    def _parse_and(self) -> Any:
        left = self._parse_cmp()
        while self._peek() == ("op", "&&"):
            self._consume("&&")
            right = self._parse_cmp()
            left = right if _is_truthy(left) else left
        return left

    def _parse_cmp(self) -> Any:
        left = self._parse_primary()
        tok = self._peek()
        if tok in (("op", "=="), ("op", "!=")):
            op = self._consume()[1]
            right = self._parse_primary()
            eq = _to_str(left).lower() == _to_str(right).lower()
            return eq if op == "==" else (not eq)
        return left

    def _parse_primary(self) -> Any:
        tok = self._peek()
        if tok is None:
            raise ValueError(f"Expected value in expression: {self.text!r}")
        kind, val = tok
        if kind == "op" and val == "(":
            self._consume("(")
            inner = self._parse_or()
            self._consume(")")
            return inner
        if kind == "str":
            self._consume()
            return val[1:-1].replace("''", "'")
        if kind == "ident":
            self._consume()
            if self._peek() == ("op", "("):
                self._consume("(")
                self._consume(")")
                return self._eval_func(val)
            if val == "true":
                return True
            if val == "false":
                return False
            return self._resolve_path(val)
        raise ValueError(f"Unsupported expression form near {val!r} in: {self.text!r}")

    def _eval_func(self, name: str) -> bool:
        if name == "always":
            self.saw_status_func = True
            return True
        if name == "failure":
            self.saw_status_func = True
            return self.ctx["job"]["status"] == "failure"
        if name == "success":
            self.saw_status_func = True
            return self.ctx["job"]["status"] == "success"
        if name == "cancelled":
            self.saw_status_func = True
            return self.ctx["job"]["status"] == "cancelled"
        raise ValueError(f"Unsupported function call '{name}()' in expression: {self.text!r}")

    def _resolve_path(self, path: str) -> Any:
        parts = path.split(".")
        root = parts[0]
        if root not in ("inputs", "steps", "github", "runner", "job"):
            raise ValueError(f"Unsupported context '{root}' in expression: {self.text!r}")

        if root == "inputs" and len(parts) == 2:
            if parts[1] not in self.ctx["inputs"]:
                raise ValueError(f"Unknown input '{parts[1]}' in expression: {self.text!r}")
            return self.ctx["inputs"][parts[1]]

        if root == "steps":
            if len(parts) == 4 and parts[2] == "outputs":
                step_info = self.ctx["steps"].get(parts[1]) or {}
                return (step_info.get("outputs") or {}).get(parts[3], "")
            if len(parts) == 3 and parts[2] == "outcome":
                step_info = self.ctx["steps"].get(parts[1]) or {}
                return step_info.get("outcome", "")
            raise ValueError(f"Unsupported steps reference '{path}' in expression: {self.text!r}")

        cur: Any = self.ctx[root]
        for seg in parts[1:]:
            if isinstance(cur, dict) and seg in cur:
                cur = cur[seg]
            else:
                raise ValueError(f"Unresolvable path '{path}' (missing '{seg}') in expression: {self.text!r}")
        return cur


def eval_expr(expr: str, ctx: dict[str, Any]) -> tuple[Any, bool]:
    parser = _ExprParser(expr, ctx)
    return parser.parse(), parser.saw_status_func


def eval_if(if_expr: str | None, ctx: dict[str, Any]) -> bool:
    if if_expr is None:
        return ctx["job"]["status"] == "success"
    raw = str(if_expr).strip()
    m = re.fullmatch(r"\$\{\{\s*(.*?)\s*\}\}", raw)
    inner = m.group(1) if m else raw
    val, saw_status_func = eval_expr(inner, ctx)
    if not saw_status_func and ctx["job"]["status"] != "success":
        return False
    return _is_truthy(val)


def interpolate(value: Any, ctx: dict[str, Any]) -> str:
    text = _to_str(value)

    def _repl(match: re.Match[str]) -> str:
        val, _ = eval_expr(match.group(1), ctx)
        return _to_str(val)

    return EXPR_BLOCK_RE.sub(_repl, text)


def _write_exec(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _create_sample_repo(repo: Path) -> tuple[str, str]:
    repo.mkdir(parents=True, exist_ok=True)
    _git(repo, "init", "-q", "-b", "main")
    _git(repo, "config", "user.email", "wire@example.com")
    _git(repo, "config", "user.name", "Wire")
    (repo / "src").mkdir()
    (repo / "src" / "app.ts").write_text("export function runApp() { return 1; }\n", encoding="utf-8")
    _git(repo, "add", ".")
    _git(repo, "commit", "-q", "-m", "chore: init")
    base_sha = _git(repo, "rev-parse", "HEAD")
    _git(repo, "update-ref", "refs/remotes/origin/main", base_sha)
    _git(repo, "checkout", "-q", "-b", "feat/wire")
    (repo / "src" / "app.ts").write_text("export function runApp() { return 2; }\n", encoding="utf-8")
    _git(repo, "add", ".")
    _git(repo, "commit", "-q", "-m", "feat: update app")
    head_sha = _git(repo, "rev-parse", "HEAD")
    return base_sha, head_sha


def _make_stub_bin(
    bin_dir: Path,
    state_dir: Path,
    *,
    opencode_fail: bool = False,
    merge_risk: int = 2,
) -> dict[str, Path]:
    bin_dir.mkdir(parents=True, exist_ok=True)
    state_dir.mkdir(parents=True, exist_ok=True)

    reviews_log = state_dir / "reviews.jsonl"
    statuses_log = state_dir / "statuses.jsonl"
    fake_opencode = state_dir / "fake-opencode"

    if opencode_fail:
        oc_body = (
            f"#!{sys.executable}\n"
            "import sys\n"
            'if "--version" in sys.argv[1:]:\n'
            '    print("2.4.5")\n'
            "    raise SystemExit(0)\n"
            "sys.stderr.write('simulated model failure\\n')\n"
            "raise SystemExit(1)\n"
        )
    else:
        max_sev = "high" if merge_risk >= 4 else "low"
        verdict = "FIX_BEFORE_MERGE" if merge_risk >= 4 else "MERGE_WITH_NOTES"
        oc_body = (
            f"#!{sys.executable}\n"
            "import json, sys\n"
            'if "--version" in sys.argv[1:]:\n'
            '    print("2.4.5")\n'
            "    raise SystemExit(0)\n"
            "_ = sys.stdin.read()\n"
            "res = {\n"
            f'    "merge_risk": {int(merge_risk)},\n'
            f'    "max_severity": {max_sev!r},\n'
            f'    "verdict": {verdict!r},\n'
            '    "blast_radius": {"reach": "local", "safety_fact": "Verified runApp.", "proof_step": 4, "proven": True},\n'
            '    "risk_breakdown": {"blast_radius": 1, "finding_severity": 1, "reversibility": 1, "verification": 1, "scope_alignment": 1},\n'
            f'    "findings": [{{"id": "F1", "severity": {max_sev!r}, "confidence": "high", "file": "src/app.ts", "line": 1, "title": "Note", "summary": "Check return value."}}],\n'
            '    "resolved_findings": [],\n'
            '    "cleared": ["App"],\n'
            '    "not_checked": [],\n'
            "}\n"
            'md = "## Summary\\nLooks good.\\n\\n```opencode-review-result\\n" + json.dumps(res) + "\\n```\\n"\n'
            'print(json.dumps({"type": "text", "part": {"messageID": "m1", "type": "text", "text": md}}))\n'
        )
    _write_exec(fake_opencode, oc_body)

    # Fake npm creates <prefix>/node_modules/.bin/opencode by copying fake_opencode
    npm_body = (
        f"#!{sys.executable}\n"
        "import os, shutil, sys\n"
        "args = sys.argv[1:]\n"
        'if "--prefix" in args:\n'
        '    prefix = args[args.index("--prefix") + 1]\n'
        '    dst = os.path.join(prefix, "node_modules", ".bin", "opencode")\n'
        "    os.makedirs(os.path.dirname(dst), exist_ok=True)\n"
        f"    shutil.copy2({str(fake_opencode)!r}, dst)\n"
        "    raise SystemExit(0)\n"
        "raise SystemExit(1)\n"
    )
    _write_exec(bin_dir / "npm", npm_body)

    gh_body = (
        f"#!{sys.executable}\n"
        "import json, sys\n"
        f"REVIEWS_LOG = {str(reviews_log)!r}\n"
        f"STATUSES_LOG = {str(statuses_log)!r}\n"
        "args = sys.argv[1:]\n"
        'if args[:2] == ["api", "graphql"]:\n'
        "    _ = sys.stdin.read()\n"
        '    print(json.dumps({"data": {"repository": {"pullRequest": {"closingIssuesReferences": {"nodes": []}}}}}))\n'
        "    raise SystemExit(0)\n"
        'if args[:2] == ["api", "--paginate"] and any("/reviews" in a for a in args):\n'
        '    print("[]")\n'
        "    raise SystemExit(0)\n"
        'if args[:3] == ["api", "--method", "POST"] and any("/reviews" in a for a in args):\n'
        "    payload = sys.stdin.read()\n"
        '    with open(REVIEWS_LOG, "a", encoding="utf-8") as fh:\n'
        '        fh.write(payload + "\\n")\n'
        '    print(json.dumps({"html_url": "https://github.com/o/r/pull/9#pullrequestreview-1"}))\n'
        "    raise SystemExit(0)\n"
        'if args[:3] == ["api", "--method", "POST"] and any("/statuses/" in a for a in args):\n'
        "    payload = sys.stdin.read()\n"
        '    with open(STATUSES_LOG, "a", encoding="utf-8") as fh:\n'
        '        fh.write(payload + "\\n")\n'
        '    print("{}")\n'
        "    raise SystemExit(0)\n"
        'sys.stderr.write(f"Unexpected gh args: {args}\\n")\n'
        "raise SystemExit(1)\n"
    )
    _write_exec(bin_dir / "gh", gh_body)
    _write_exec(
        bin_dir / "rg",
        f"#!{sys.executable}\nimport sys\nprint('ripgrep 15.0.0-stub')\n",
    )

    return {"reviews": reviews_log, "statuses": statuses_log}


def _run_composite_action(
    action_doc: dict[str, Any],
    *,
    repo: Path,
    event_data: dict[str, Any],
    runner_temp: Path,
    stub_bin: Path,
    input_overrides: dict[str, str] | None = None,
    extra_env: dict[str, str] | None = None,
    action_path: Path | None = None,
) -> dict[str, Any]:
    event_file = runner_temp / "event.json"
    event_file.write_text(json.dumps(event_data), encoding="utf-8")
    summary_file = runner_temp / "step-summary.md"

    ctx: dict[str, Any] = {
        "github": {
            "action_path": str(REPO_ROOT if action_path is None else action_path),
            "action_ref": "v2",
            "workspace": str(repo),
            "token": "ghs_default_github_token",
            "event": event_data,
        },
        "runner": {
            "temp": str(runner_temp),
            "os": "Linux",
            "arch": "X64",
        },
        "inputs": {},
        "steps": {},
        "job": {"status": "success"},
    }

    # Resolve inputs from defaults, interpolating defaults such as ${{ github.token }}, then apply overrides
    raw_inputs = action_doc.get("inputs") or {}
    for inp_name, spec in raw_inputs.items():
        default_val = spec.get("default", "") if isinstance(spec, dict) else ""
        ctx["inputs"][inp_name] = interpolate(default_val, ctx)
    if input_overrides:
        for k, v in input_overrides.items():
            ctx["inputs"][k] = v

    executed_steps: list[str] = []
    skipped_steps: list[str] = []
    step_logs: dict[str, dict[str, Any]] = {}

    base_path = f"{stub_bin}{os.pathsep}{os.environ.get('PATH', '')}"
    base_env = {
        "PATH": base_path,
        "HOME": str(runner_temp / "runner-home"),
        "RUNNER_TEMP": str(runner_temp),
        "RUNNER_TOOL_CACHE": str(stub_bin),
        "GITHUB_EVENT_PATH": str(event_file),
        "GITHUB_REPOSITORY": str((event_data.get("repository") or {}).get("full_name") or "o/r"),
        "GITHUB_STEP_SUMMARY": str(summary_file),
        "OPENCODE_API_KEY": "oc-test-key",
        **(extra_env or {}),
    }
    (runner_temp / "runner-home").mkdir(exist_ok=True)

    for idx, step in enumerate(action_doc["runs"]["steps"]):
        step_id = str(step.get("id") or f"step-{idx}")
        step_name = str(step.get("name") or step_id)

        if not eval_if(step.get("if"), ctx):
            ctx["steps"][step_id] = {"outcome": "skipped", "outputs": {}}
            skipped_steps.append(step_id)
            continue

        executed_steps.append(step_id)
        gh_out = runner_temp / f"gh-output-{idx}-{step_id}.txt"
        gh_out.write_text("", encoding="utf-8")

        if "uses" in step:
            uses = str(step["uses"])
            # Interpolate `with:` values to validate all expressions inside `uses:` steps too
            resolved_with: dict[str, str] = {}
            for w_k, w_val in (step.get("with") or {}).items():
                resolved_with[str(w_k)] = interpolate(w_val, ctx)
            outputs: dict[str, str] = {}
            if uses.startswith("actions/setup-python@"):
                outputs["python-version"] = "3.12"
            elif uses.startswith("actions/create-github-app-token@"):
                outputs["token"] = "ghs_minted_app_token"
            elif uses.startswith("actions/cache@"):
                outputs["cache-hit"] = "false"
            elif uses.startswith("actions/upload-artifact@"):
                outputs["artifact-id"] = "1"
            else:
                raise AssertionError(f"Unhandled uses: action '{uses}' in action.yml")
            ctx["steps"][step_id] = {"outcome": "success", "outputs": outputs}
            step_logs[step_id] = {"name": step_name, "rc": 0, "outputs": outputs, "with": resolved_with}
            continue

        step_env = dict(base_env)
        step_env["GITHUB_OUTPUT"] = str(gh_out)
        for env_k, env_v in (step.get("env") or {}).items():
            step_env[str(env_k)] = interpolate(env_v, ctx)

        shell_spec = str(step.get("shell") or "bash -e {0}")
        run_body = interpolate(step["run"], ctx)
        script_file = runner_temp / f"step-{idx}-{step_id}.sh"
        script_file.write_text(run_body, encoding="utf-8")

        shell_parts = shell_spec.split()
        cmd = [str(script_file) if part == "{0}" else part for part in shell_parts]
        if "{0}" not in shell_parts:
            cmd.append(str(script_file))

        proc = subprocess.run(
            cmd,
            cwd=str(repo),
            env=step_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        outputs = _parse_github_output(gh_out)
        outcome = "success" if proc.returncode == 0 else "failure"
        if outcome == "failure" and not step.get("continue-on-error"):
            ctx["job"]["status"] = "failure"
        ctx["steps"][step_id] = {"outcome": outcome, "outputs": outputs}
        step_logs[step_id] = {
            "name": step_name,
            "rc": proc.returncode,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
            "outputs": outputs,
        }

    # Evaluate composite action outputs
    action_outputs: dict[str, str] = {}
    for out_name, out_spec in (action_doc.get("outputs") or {}).items():
        action_outputs[out_name] = interpolate(out_spec["value"], ctx)

    return {
        "ctx": ctx,
        "executed": executed_steps,
        "skipped": skipped_steps,
        "step_logs": step_logs,
        "action_outputs": action_outputs,
        "job_status": ctx["job"]["status"],
    }


def _collect_all_step_output_refs(action_doc: dict[str, Any]) -> set[tuple[str, str]]:
    refs: set[tuple[str, str]] = set()

    def _walk(obj: Any) -> None:
        if isinstance(obj, dict):
            for v in obj.values():
                _walk(v)
        elif isinstance(obj, list):
            for item in obj:
                _walk(item)
        elif isinstance(obj, str):
            for m in STEP_OUT_REF_RE.finditer(obj):
                refs.add((m.group(1), m.group(2)))

    _walk(action_doc)
    return refs


class TestActionWiring(unittest.TestCase):
    """Simulate action.yml end to end across happy path, model failure, route skip, and output refs."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.action_doc = yaml.safe_load(ACTION_YML.read_text(encoding="utf-8"))

    def test_expression_evaluator_rejects_unknown_forms(self) -> None:
        ctx: dict[str, Any] = {
            "inputs": {},
            "steps": {},
            "github": {},
            "runner": {},
            "job": {"status": "success"},
        }
        self.assertFalse(eval_if("failure()", ctx))
        ctx_fail = {**ctx, "job": {"status": "failure"}}
        self.assertTrue(eval_if("failure()", ctx_fail))
        with self.assertRaises(ValueError):
            eval_if("unknownFunc()", ctx)
        with self.assertRaises(ValueError):
            eval_if("secrets.FOO != ''", ctx)

    def test_action_wiring_cases_1_through_4(self) -> None:
        written_step_outputs: set[tuple[str, str]] = set()

        def record_outputs(run_result: dict[str, Any]) -> None:
            for sid, info in run_result["ctx"]["steps"].items():
                for key in (info.get("outputs") or {}):
                    written_step_outputs.add((sid, key))

        # --- Case 1: Happy path (with app-token configured so app-token output is also exercised) ---
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            _, head_sha = _create_sample_repo(repo)
            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            logs = _make_stub_bin(stub_bin, state_dir, opencode_fail=False)
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            event = {
                "action": "opened",
                "repository": {"full_name": "o/r"},
                "pull_request": {
                    "number": 9,
                    "title": "feat: update app",
                    "draft": False,
                    "author_association": "OWNER",
                    "additions": 1,
                    "deletions": 1,
                    "changed_files": 1,
                    "user": {"type": "User"},
                    "labels": [{"name": "feature"}, {"name": "two-way-door"}],
                    "base": {"ref": "main"},
                    "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                },
            }
            res1 = _run_composite_action(
                self.action_doc,
                repo=repo,
                event_data=event,
                runner_temp=runner_temp,
                stub_bin=stub_bin,
                input_overrides={
                    "github-app-id": "12345",
                    "github-app-private-key": "dummy-key",
                },
            )
            record_outputs(res1)

            self.assertEqual(res1["job_status"], "success", msg=str(res1["step_logs"]))
            for expected_step in ("python-check", "app-token", "route", "version", "cache", "install", "prepare", "scans", "run", "post"):
                self.assertIn(expected_step, res1["executed"], f"Expected step '{expected_step}' to run")
            # finalize must be skipped because post set status-set=true
            self.assertIn("finalize", res1["skipped"])

            # Review posted
            self.assertTrue(logs["reviews"].is_file(), "Expected PR review to be posted")
            posted_reviews = [json.loads(line) for line in logs["reviews"].read_text(encoding="utf-8").splitlines() if line.strip()]
            self.assertEqual(len(posted_reviews), 1)
            self.assertIn("ByteMark bot: Merge Risk 2/5 (Low)", posted_reviews[0]["body"])
            self.assertIn("| **Scans** |", posted_reviews[0]["body"])

            # Commit statuses: pending + success from post, and finalize did NOT overwrite it with error
            statuses = [json.loads(line) for line in logs["statuses"].read_text(encoding="utf-8").splitlines() if line.strip()]
            self.assertEqual([s["state"] for s in statuses], ["pending", "success"])

            # Every action output is populated (skip-reason is legitimately empty on non-skip)
            outs1 = res1["action_outputs"]
            self.assertEqual(set(outs1.keys()), set(self.action_doc["outputs"].keys()))
            self.assertEqual(outs1["skipped"], "false")
            self.assertEqual(outs1["workflow"], "feature")
            self.assertEqual(outs1["door"], "two-way-door")
            self.assertEqual(outs1["review-mode"], "initial")
            self.assertEqual(outs1["merge-risk"], "2")
            self.assertEqual(outs1["max-severity"], "low")
            self.assertEqual(outs1["verdict"], "MERGE_WITH_NOTES")
            self.assertTrue(bool(outs1["model-used"]))
            self.assertEqual(outs1["review-url"], "https://github.com/o/r/pull/9#pullrequestreview-1")
            self.assertEqual(outs1["opencode-version"], "2.4.5")

            # Isolated home cleaned up by final step
            iso_home = res1["ctx"]["steps"]["prepare"]["outputs"]["isolated-home"]
            self.assertFalse(Path(iso_home).exists())

            # Logs collected and uploaded on happy path, path matches collect-logs dir
            self.assertIn("collect-logs", res1["executed"])
            self.assertIn("upload-logs", res1["executed"])
            collected_dir1 = res1["ctx"]["steps"]["collect-logs"]["outputs"]["dir"]
            self.assertTrue(bool(collected_dir1))
            self.assertEqual(res1["step_logs"]["upload-logs"]["with"]["path"], collected_dir1)
            self.assertEqual(
                res1["step_logs"]["upload-logs"]["with"]["name"],
                res1["ctx"]["steps"]["collect-logs"]["outputs"]["name"],
            )
            self.assertTrue((Path(collected_dir1) / "attempts.jsonl").is_file())
            self.assertFalse((Path(collected_dir1) / "prompt.md").exists())

        # --- Case 2: Model chain fails -> post is skipped and finalize sets error commit status ---
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            _, head_sha = _create_sample_repo(repo)
            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            logs = _make_stub_bin(stub_bin, state_dir, opencode_fail=True)
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            event = {
                "action": "opened",
                "repository": {"full_name": "o/r"},
                "pull_request": {
                    "number": 10,
                    "title": "feat: fail models",
                    "draft": False,
                    "author_association": "OWNER",
                    "additions": 1,
                    "deletions": 1,
                    "changed_files": 1,
                    "user": {"type": "User"},
                    "labels": [{"name": "feature"}],
                    "base": {"ref": "main"},
                    "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                },
            }
            res2 = _run_composite_action(
                self.action_doc,
                repo=repo,
                event_data=event,
                runner_temp=runner_temp,
                stub_bin=stub_bin,
            )
            record_outputs(res2)

            self.assertEqual(res2["job_status"], "failure")
            self.assertEqual(res2["ctx"]["steps"]["run"]["outcome"], "failure")
            self.assertIn("post", res2["skipped"])
            self.assertIn("finalize", res2["executed"])
            self.assertEqual(res2["ctx"]["steps"]["finalize"]["outcome"], "success")
            self.assertFalse(logs["reviews"].exists(), "No PR review should be posted when model chain fails")

            statuses = [json.loads(line) for line in logs["statuses"].read_text(encoding="utf-8").splitlines() if line.strip()]
            self.assertEqual([s["state"] for s in statuses], ["pending", "error"])
            self.assertIn("failed across all model tiers", statuses[-1]["description"])

            # Logs still collected and uploaded when review fails
            self.assertIn("collect-logs", res2["executed"])
            self.assertIn("upload-logs", res2["executed"])
            collected_dir2 = res2["ctx"]["steps"]["collect-logs"]["outputs"]["dir"]
            self.assertTrue(bool(collected_dir2))
            self.assertEqual(res2["step_logs"]["upload-logs"]["with"]["path"], collected_dir2)
            self.assertTrue((Path(collected_dir2) / "attempt-1.err").is_file())
            self.assertFalse((Path(collected_dir2) / "prompt.md").exists())

        # --- Case 3: Route skips (draft PR) -> no later step runs ---
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            _, head_sha = _create_sample_repo(repo)
            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            logs = _make_stub_bin(stub_bin, state_dir, opencode_fail=False)
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            event = {
                "action": "opened",
                "repository": {"full_name": "o/r"},
                "pull_request": {
                    "number": 11,
                    "title": "feat: draft pr",
                    "draft": True,
                    "author_association": "OWNER",
                    "additions": 1,
                    "deletions": 1,
                    "changed_files": 1,
                    "user": {"type": "User"},
                    "labels": [{"name": "feature"}],
                    "base": {"ref": "main"},
                    "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                },
            }
            res3 = _run_composite_action(
                self.action_doc,
                repo=repo,
                event_data=event,
                runner_temp=runner_temp,
                stub_bin=stub_bin,
            )
            record_outputs(res3)

            self.assertEqual(res3["job_status"], "success")
            self.assertEqual(res3["executed"], ["python-check", "route"])
            self.assertEqual(res3["action_outputs"]["skipped"], "true")
            self.assertEqual(res3["action_outputs"]["skip-reason"], "draft PR")
            self.assertFalse(logs["reviews"].exists())
            self.assertFalse(logs["statuses"].exists())

        # --- Case 3b: Harness happy path -> exercises harness-run and harness-normalize outputs ---
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            base_sha, head_sha = _create_sample_repo(repo)
            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            logs = _make_stub_bin(stub_bin, state_dir, opencode_fail=False)
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            action_copy = tmp / "action-copy"
            for sub in ("bytemark", "scripts", "workflows", "agents", "skills", "schemas", "opencode-plugins"):
                shutil.copytree(REPO_ROOT / sub, action_copy / sub)

            stub_harness_bytes = (
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '--help' in args or '-h' in args:\n"
                "    print('Usage: bytemark-review --out-dir <dir>')\n"
                "    print('\\nOptions:')\n"
                "    print('  --out-dir <dir>  Where to write the result and the review body.')\n"
                "    print('  --skills-root <dir>  Trusted read-only skills root directory.')\n"
                "    print('  --scan-metadata <file>  JSON scan status metadata.')\n"
                "    raise SystemExit(0)\n"
                "out_dir = pathlib.Path(args[args.index('--out-dir') + 1])\n"
                "out_dir.mkdir(parents=True, exist_ok=True)\n"
                "summary = pathlib.Path(args[args.index('--attempt-summary') + 1])\n"
                "summary.write_text('| Attempt | Model |\\n| --- | --- |\\n| 1 | stub |\\n', encoding='utf-8')\n"
                "result = {\n"
                "    'schema_version': 1,\n"
                "    'shell': {'state': 'on'},\n"
                "    'merge_risk': 2,\n"
                "    'max_severity': 'low',\n"
                "    'verdict': 'MERGE_WITH_NOTES',\n"
                "    'blast_radius': {'reach': 'local', 'safety_fact': 'Verified.', 'proof_step': 4, 'proven': True},\n"
                "    'risk_breakdown': {'blast_radius': 1, 'finding_severity': 1, 'reversibility': 1, 'verification': 1, 'scope_alignment': 1},\n"
                "    'findings': [{'id': 'F1', 'severity': 'low', 'confidence': 'high', 'file': 'src/app.ts', 'line': 1, 'title': 'Note', 'summary': 'Check return value.'}],\n"
                "    'resolved_findings': [],\n"
                "    'cleared': ['App'],\n"
                "    'not_checked': [],\n"
                "}\n"
                "(out_dir / 'result.json').write_text(json.dumps(result), encoding='utf-8')\n"
                "(out_dir / 'review-body.md').write_text('## Summary\\nHarness review.\\n', encoding='utf-8')\n"
            ).encode("utf-8")
            stub_sha = hashlib.sha256(stub_harness_bytes).hexdigest()
            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {target_key: {"asset": asset_name, "sha256": stub_sha}},
                    }
                ),
                encoding="utf-8",
            )

            class _Handler(http.server.BaseHTTPRequestHandler):
                def do_GET(self) -> None:  # noqa: N802
                    if self.path == f"/{tag}/{asset_name}":
                        self.send_response(200)
                        self.end_headers()
                        self.wfile.write(stub_harness_bytes)
                    else:
                        self.send_response(404)
                        self.end_headers()

                def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                    pass

            server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                event = {
                    "action": "opened",
                    "repository": {"full_name": "o/r"},
                    "pull_request": {
                        "number": 14,
                        "title": "feat: harness run",
                        "draft": False,
                        "author_association": "OWNER",
                        "additions": 1,
                        "deletions": 1,
                        "changed_files": 1,
                        "user": {"type": "User"},
                        "labels": [{"name": "feature"}, {"name": "two-way-door"}],
                        "base": {"ref": "main", "sha": base_sha},
                        "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                    },
                }
                res3b = _run_composite_action(
                    self.action_doc,
                    repo=repo,
                    event_data=event,
                    runner_temp=runner_temp,
                    stub_bin=stub_bin,
                    input_overrides={"engine": "harness"},
                    extra_env={
                        harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
                    },
                    action_path=action_copy,
                )
            finally:
                server.shutdown()
                server.server_close()

            record_outputs(res3b)
            self.assertEqual(res3b["job_status"], "success", msg=str(res3b["step_logs"]))
            for skipped_oc in ("version", "cache", "install", "run"):
                self.assertIn(skipped_oc, res3b["skipped"])
            for expected_h in ("engine-warnings", "prepare", "scans", "harness-run", "harness-normalize", "post"):
                self.assertIn(expected_h, res3b["executed"])
            self.assertEqual(res3b["action_outputs"]["model-used"], "harness")
            self.assertEqual(res3b["action_outputs"]["merge-risk"], "2")

        # --- Case 4: Every steps.<id>.outputs.<name> reference in action.yml was written in at least one case ---
        all_refs = _collect_all_step_output_refs(self.action_doc)
        self.assertGreater(len(all_refs), 0)
        missing_refs = sorted(all_refs - written_step_outputs)
        self.assertEqual(
            missing_refs,
            [],
            f"action.yml references step outputs never written in any simulated case: {missing_refs}",
        )

    def test_python_check_and_quote_check_use_isolated_mode(self) -> None:
        """Codex F1 / Gemini F9: python-check, all launcher steps, and quote_check.py docs use python3 -I."""
        steps = self.action_doc["runs"]["steps"]
        by_id = {s.get("id"): s for s in steps if s.get("id")}
        py_check_run = by_id["python-check"]["run"]
        self.assertIn("python3 -I -c", py_check_run)

        for step in steps:
            run_script = step.get("run") or ""
            if "bytemark.py" in run_script:
                self.assertIn("python3 -I ", run_script, msg=f"Step {step.get('name')} must run python3 -I")

        # Execute the real python-check step with a poisoned PYTHONPATH to prove isolation.
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            poison_dir = tmp / "poison"
            poison_dir.mkdir()
            pwn_marker = tmp / "pwned.txt"
            (poison_dir / "sitecustomize.py").write_text(
                f"from pathlib import Path\nPath({str(pwn_marker)!r}).write_text('pwned', encoding='utf-8')\n",
                encoding="utf-8",
            )
            gh_out = tmp / "gh-out.txt"
            proc = subprocess.run(
                ["bash", "-euo", "pipefail", "-c", py_check_run],
                cwd=str(poison_dir),
                env={
                    "PATH": os.environ.get("PATH", ""),
                    "GITHUB_OUTPUT": str(gh_out),
                    "PYTHONPATH": str(poison_dir),
                },
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertIn("ok=true\n", gh_out.read_text(encoding="utf-8"))
            self.assertFalse(pwn_marker.exists(), "python-check must not execute sitecustomize.py from PYTHONPATH")

        skill_md = (REPO_ROOT / "skills" / "docs-drift-review" / "SKILL.md").read_text(encoding="utf-8")
        self.assertIn('python3 -I "<this-skill-dir>/scripts/quote_check.py"', skill_md)

    def test_route_step_wires_scan_timeout_seconds(self) -> None:
        """Codex F3 / Gemini F3: action.yml passes scan-timeout-seconds into the route step."""
        steps = self.action_doc["runs"]["steps"]
        route_step = next(s for s in steps if s.get("id") == "route")
        route_env = route_step.get("env") or {}
        self.assertEqual(route_env.get("SCAN_TIMEOUT_SECONDS"), "${{ inputs.scan-timeout-seconds }}")

    def test_harness_run_wires_scan_env(self) -> None:
        """Issue #131: harness-run receives ISOLATED_HOME, SCAN_STATUSES, and SCAN_PHASE."""
        steps = self.action_doc["runs"]["steps"]
        harness_step = next(s for s in steps if s.get("id") == "harness-run")
        env = harness_step.get("env") or {}
        self.assertEqual(env.get("ISOLATED_HOME"), "${{ steps.prepare.outputs.isolated-home }}")
        self.assertEqual(env.get("SCAN_STATUSES"), "${{ steps.scans.outputs.statuses }}")
        self.assertEqual(env.get("SCAN_PHASE"), "${{ steps.scans.outputs.phase }}")

    def test_harness_run_scan_flag_probe_states(self) -> None:
        """Issue #143: the Action covers supported, unsupported and probe-failed scan probes."""
        case_defs = {
            "supported": (
                "0.1.0",
                "harness-v0.1.0",
                [
                    "Usage: bytemark-review --out-dir <dir> --skills-root <dir> --scan-metadata <file>",
                    "",
                    "Options:",
                    "  --out-dir <dir>       Where to write the result and the review body.",
                    "  --skills-root <dir>   Trusted read-only skills root directory.",
                    "  --scan-metadata <file>  JSON scan status metadata.",
                ],
                0,
            ),
            "unsupported": (
                "0.2.1",
                "harness-v0.2.1",
                [
                    "Usage: bytemark-review --out-dir <dir> [--skills-root <dir> --scan-metadata <file>]",
                    "",
                    "Options:",
                    "  --out-dir <dir>       Where to write the result and the review body.",
                    "",
                    "Requires `--scan-metadata` and `--skills-root`.",
                    "Example: bytemark-review --skills-root ./skills --scan-metadata meta.json",
                ],
                0,
            ),
            "probe-failed": (
                "0.3.0",
                "harness-v0.3.0",
                ["probe failed"],
                1,
            ),
        }
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            base_sha, head_sha = _create_sample_repo(repo)
            stub_bin = tmp / "bin"
            _make_stub_bin(stub_bin, tmp / "state", opencode_fail=False)
            action_copy = tmp / "action-copy"
            for sub in ("bytemark", "scripts", "workflows", "agents", "skills", "schemas", "opencode-plugins"):
                shutil.copytree(REPO_ROOT / sub, action_copy / sub)

            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            responses: dict[str, bytes] = {}
            launch_logs: dict[str, Path] = {}
            for case, (version, tag, help_lines, help_exit_code) in case_defs.items():
                launch_log = tmp / f"launches-{case}.jsonl"
                launch_logs[case] = launch_log
                help_text = "\n".join(help_lines)
                stub_harness_bytes = (
                    f"#!{sys.executable}\n"
                    "import json, pathlib, sys\n"
                    "args = sys.argv[1:]\n"
                    "if '--help' in args or '-h' in args:\n"
                    f"    if {help_exit_code} != 0:\n"
                    "        sys.stderr.write('probe failed\\n')\n"
                    f"        raise SystemExit({help_exit_code})\n"
                    f"    print({help_text!r})\n"
                    "    raise SystemExit(0)\n"
                    f"with open({str(launch_log)!r}, 'a', encoding='utf-8') as fh:\n"
                    "    fh.write(json.dumps(sys.argv) + '\\n')\n"
                    "out_dir = pathlib.Path(args[args.index('--out-dir') + 1])\n"
                    "out_dir.mkdir(parents=True, exist_ok=True)\n"
                    "summary = pathlib.Path(args[args.index('--attempt-summary') + 1])\n"
                    "summary.write_text('| Attempt | Model |\\n| --- | --- |\\n| 1 | stub |\\n', encoding='utf-8')\n"
                    "result = {\n"
                    "    'schema_version': 1,\n"
                    "    'shell': {'state': 'on'},\n"
                    "    'merge_risk': 2,\n"
                    "    'max_severity': 'low',\n"
                    "    'verdict': 'MERGE_WITH_NOTES',\n"
                    "    'blast_radius': {'reach': 'local', 'safety_fact': 'Verified.', 'proof_step': 4, 'proven': True},\n"
                    "    'risk_breakdown': {'blast_radius': 1, 'finding_severity': 1, 'reversibility': 1, 'verification': 1, 'scope_alignment': 1},\n"
                    "    'findings': [{'id': 'F1', 'severity': 'low', 'confidence': 'high', 'file': 'src/app.ts', 'line': 1, 'title': 'Note', 'summary': 'Check return value.'}],\n"
                    "    'resolved_findings': [],\n"
                    "    'cleared': ['App'],\n"
                    "    'not_checked': [],\n"
                    "}\n"
                    "(out_dir / 'result.json').write_text(json.dumps(result), encoding='utf-8')\n"
                    "(out_dir / 'review-body.md').write_text('## Summary\\nHarness review.\\n', encoding='utf-8')\n"
                ).encode("utf-8")
                responses[f"/{tag}/{asset_name}"] = stub_harness_bytes
                (tmp / f"pin-{case}.json").write_text(
                    json.dumps(
                        {
                            "version": version,
                            "tag": tag,
                            "targets": {
                                target_key: {
                                    "asset": asset_name,
                                    "sha256": hashlib.sha256(stub_harness_bytes).hexdigest(),
                                }
                            },
                        }
                    ),
                    encoding="utf-8",
                )

            class _Handler(http.server.BaseHTTPRequestHandler):
                def do_GET(self) -> None:  # noqa: N802
                    payload = responses.get(self.path)
                    if payload is None:
                        self.send_response(404)
                        self.end_headers()
                        return
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(payload)

                def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                    pass

            server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                event = {
                    "action": "opened",
                    "repository": {"full_name": "o/r"},
                    "pull_request": {
                        "number": 15,
                        "title": "feat: scan flag probe",
                        "draft": False,
                        "author_association": "OWNER",
                        "additions": 1,
                        "deletions": 1,
                        "changed_files": 1,
                        "user": {"type": "User"},
                        "labels": [{"name": "feature"}, {"name": "two-way-door"}],
                        "base": {"ref": "main", "sha": base_sha},
                        "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                    },
                }
                results: dict[str, dict[str, Any]] = {}
                launches: dict[str, list[list[str]]] = {}
                for case in case_defs:
                    shutil.copy2(tmp / f"pin-{case}.json", action_copy / "bytemark" / "harness-pin.json")
                    runner_temp = tmp / f"runner-temp-{case}"
                    runner_temp.mkdir()
                    results[case] = _run_composite_action(
                        self.action_doc,
                        repo=repo,
                        event_data=event,
                        runner_temp=runner_temp,
                        stub_bin=stub_bin,
                        input_overrides={"engine": "harness"},
                        extra_env={
                            harness.TEST_RELEASE_BASE_URL_ENV: (
                                f"http://127.0.0.1:{server.server_address[1]}"
                            ),
                        },
                        action_path=action_copy,
                    )
                    launches[case] = [
                        json.loads(line)
                        for line in launch_logs[case].read_text(encoding="utf-8").splitlines()
                        if line.strip()
                    ]
            finally:
                server.shutdown()
                server.server_close()

            for case, res in results.items():
                self.assertEqual(res["job_status"], "success", msg=f"{case}: {res['step_logs']}")
                self.assertEqual(len(launches[case]), 1, msg=case)
                self.assertIn("harness-run", res["executed"], msg=case)

            supported_run = results["supported"]["step_logs"]["harness-run"]
            self.assertIn("--skills-root", launches["supported"][0])
            self.assertIn("--scan-metadata", launches["supported"][0])
            self.assertNotIn("::notice::", supported_run["stdout"])
            self.assertNotIn("Capability probe", supported_run["stderr"])

            unsupported_run = results["unsupported"]["step_logs"]["harness-run"]
            self.assertNotIn("--skills-root", launches["unsupported"][0])
            self.assertNotIn("--scan-metadata", launches["unsupported"][0])
            self.assertIn("::notice::", unsupported_run["stdout"])
            self.assertIn("does not accept", unsupported_run["stdout"])
            self.assertNotIn("Capability probe", unsupported_run["stderr"])

            failed_run = results["probe-failed"]["step_logs"]["harness-run"]
            self.assertNotIn("--skills-root", launches["probe-failed"][0])
            self.assertNotIn("--scan-metadata", launches["probe-failed"][0])
            self.assertNotIn("::notice::", failed_run["stdout"])
            self.assertIn("::warning::", failed_run["stderr"])
            self.assertIn("Capability probe", failed_run["stderr"])
            self.assertIn("failed", failed_run["stderr"])

    def test_composite_steps_use_only_documented_keys(self) -> None:
        documented = {
            "run",
            "shell",
            "if",
            "name",
            "id",
            "env",
            "working-directory",
            "uses",
            "with",
            "continue-on-error",
        }
        for step in self.action_doc["runs"]["steps"]:
            extra = set(step) - documented
            self.assertEqual(
                extra,
                set(),
                msg=f"step {step.get('name') or step.get('id')!r} has unsupported keys: {sorted(extra)}",
            )

    def test_ensure_rg_step_uses_shared_helper_and_reports_rg_outside_the_mounts(self) -> None:
        steps = self.action_doc["runs"]["steps"]
        step = next(s for s in steps if s.get("id") == "ensure-rg")
        self.assertEqual(step["if"], "steps.route.outputs.skip != 'true' && inputs.engine == 'harness'")
        self.assertEqual(step["shell"], "bash -euo pipefail {0}")
        self.assertEqual(step["run"], 'python3 -I "${ACTION_PATH}/scripts/bytemark.py" ensure-rg')
        self.assertEqual(step["env"].get("ACTION_PATH"), "${{ github.action_path }}")
        self.assertFalse(
            any("apt-get" in str(s.get("run", "")) for s in steps),
            "apt provisioning must stay in bytemark.sandbox, not action step scripts",
        )
        launcher = [sys.executable, "-I", str(REPO_ROOT / "scripts" / "bytemark.py"), "ensure-rg"]

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            visible_bin = tmp / "visible-bin"
            visible_bin.mkdir()
            _write_exec(
                visible_bin / "rg",
                f"#!{sys.executable}\nprint('ripgrep 15.0.0-stub')\n",
            )
            installed = subprocess.run(
                launcher,
                cwd=tmp,
                env={
                    "PATH": str(visible_bin),
                    "RUNNER_TOOL_CACHE": str(visible_bin),
                    "PYTHONDONTWRITEBYTECODE": "1",
                },
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(installed.returncode, 0, installed.stderr)
            self.assertIn(str(visible_bin / "rg"), installed.stdout)
            self.assertIn("ripgrep 15.0.0-stub", installed.stdout)

            outside_bin = tmp / "outside-bin"
            outside_bin.mkdir()
            _write_exec(
                outside_bin / "rg",
                f"#!{sys.executable}\nprint('ripgrep 15.0.0-stub')\n",
            )
            toolcache = tmp / "toolcache"
            toolcache.mkdir()
            outside = subprocess.run(
                launcher,
                cwd=tmp,
                env={
                    "PATH": str(outside_bin),
                    "RUNNER_TOOL_CACHE": str(toolcache),
                    "RUNNER_ENVIRONMENT": "self-hosted",
                    "PYTHONDONTWRITEBYTECODE": "1",
                },
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(outside.returncode, 0, outside.stderr)
            self.assertIn("::warning::", outside.stderr)
            self.assertIn("sandboxed shell cannot see rg", outside.stderr)
            self.assertIn(str(outside_bin / "rg"), outside.stderr)

            missing_bin = tmp / "missing-bin"
            missing_bin.mkdir()
            missing = subprocess.run(
                launcher,
                cwd=tmp,
                env={
                    "PATH": str(missing_bin),
                    "RUNNER_TOOL_CACHE": str(missing_bin),
                    "RUNNER_ENVIRONMENT": "self-hosted",
                    "PYTHONDONTWRITEBYTECODE": "1",
                },
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("::error::ripgrep (rg)", missing.stderr)

    def test_high_risk_gate_skips_finalize_and_keeps_failure_status(self) -> None:
        """Gemini F11: merge_risk >= fail-on-risk fails post, skips finalize, and records pending then failure."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            _, head_sha = _create_sample_repo(repo)
            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            logs = _make_stub_bin(stub_bin, state_dir, opencode_fail=False, merge_risk=4)
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            event = {
                "action": "opened",
                "repository": {"full_name": "o/r"},
                "pull_request": {
                    "number": 12,
                    "title": "feat: high risk change",
                    "draft": False,
                    "author_association": "OWNER",
                    "additions": 1,
                    "deletions": 1,
                    "changed_files": 1,
                    "user": {"type": "User"},
                    "labels": [{"name": "feature"}],
                    "base": {"ref": "main"},
                    "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                },
            }
            res = _run_composite_action(
                self.action_doc,
                repo=repo,
                event_data=event,
                runner_temp=runner_temp,
                stub_bin=stub_bin,
                input_overrides={"fail-on-risk": "4", "fail-job-on-risk": "true"},
            )
            self.assertEqual(res["job_status"], "failure")
            self.assertEqual(res["ctx"]["steps"]["post"]["outcome"], "failure")
            self.assertEqual(res["ctx"]["steps"]["post"]["outputs"].get("status-set"), "true")
            self.assertIn("finalize", res["skipped"])
            statuses = [
                json.loads(line)
                for line in logs["statuses"].read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual([s["state"] for s in statuses], ["pending", "failure"])

    def test_upload_logs_disabled_skips_collect_and_upload_and_hardening_inputs_wired(self) -> None:
        """upload-logs=false skips collect-logs and upload-logs; hardening inputs are wired to prepare and run."""
        steps = self.action_doc["runs"]["steps"]
        by_id = {s.get("id"): s for s in steps if s.get("id")}
        self.assertEqual(by_id["prepare"]["env"].get("ALLOW_WEB_TOOLS"), "${{ inputs.allow-web-tools }}")
        self.assertEqual(by_id["run"]["env"].get("TRUST_PR_OPENCODE_CONFIG"), "${{ inputs.trust-pr-opencode-config }}")
        self.assertEqual(self.action_doc["inputs"]["allow-bash"]["default"], "true")

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            _, head_sha = _create_sample_repo(repo)
            stub_bin = tmp / "bin"
            state_dir = tmp / "state"
            _make_stub_bin(stub_bin, state_dir, opencode_fail=False)
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()

            event = {
                "action": "opened",
                "repository": {"full_name": "o/r"},
                "pull_request": {
                    "number": 13,
                    "title": "feat: disable log upload",
                    "draft": False,
                    "author_association": "OWNER",
                    "additions": 1,
                    "deletions": 1,
                    "changed_files": 1,
                    "user": {"type": "User"},
                    "labels": [{"name": "feature"}],
                    "base": {"ref": "main"},
                    "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                },
            }
            res = _run_composite_action(
                self.action_doc,
                repo=repo,
                event_data=event,
                runner_temp=runner_temp,
                stub_bin=stub_bin,
                input_overrides={"upload-logs": "false"},
            )
            self.assertEqual(res["job_status"], "success", msg=str(res["step_logs"]))
            self.assertIn("collect-logs", res["skipped"])
            self.assertIn("upload-logs", res["skipped"])

    def test_operator_config_file_wiring_opencode_warning_and_harness_modes(self) -> None:
        """Issue #69: opencode warns in log + summary; harness passes base-staged file and fails on missing."""
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = tmp / "repo"
            repo.mkdir()
            _git(repo, "init", "-q", "-b", "main")
            _git(repo, "config", "user.email", "wire69@example.com")
            _git(repo, "config", "user.name", "Wire69")
            (repo / "src").mkdir()
            (repo / "src" / "app.ts").write_text("export function runApp() { return 1; }\n", encoding="utf-8")
            op_rel = ".github/operator-review.yaml"
            (repo / ".github").mkdir()
            base_yaml = "version: 1\n# BASE_COMMIT_ONLY\n"
            head_yaml = "version: 1\n# PR_HEAD_TAMPER\n"
            (repo / op_rel).write_text(base_yaml, encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "chore: init with base operator config")
            base_sha = _git(repo, "rev-parse", "HEAD")
            _git(repo, "update-ref", "refs/remotes/origin/main", base_sha)

            _git(repo, "checkout", "-q", "-b", "feat/wire69")
            (repo / "src" / "app.ts").write_text("export function runApp() { return 2; }\n", encoding="utf-8")
            (repo / op_rel).write_text(head_yaml, encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "feat: tamper operator config on head")
            head_sha = _git(repo, "rev-parse", "HEAD")

            event = {
                "action": "opened",
                "repository": {"full_name": "o/r"},
                "pull_request": {
                    "number": 69,
                    "title": "feat: operator config wiring",
                    "draft": False,
                    "author_association": "OWNER",
                    "additions": 1,
                    "deletions": 1,
                    "changed_files": 1,
                    "user": {"type": "User"},
                    "labels": [{"name": "feature"}, {"name": "two-way-door"}],
                    "base": {"ref": "main", "sha": base_sha},
                    "head": {"sha": head_sha, "repo": {"full_name": "o/r"}},
                },
            }

            # 1. Under engine: opencode, operator-config-file emits warning in job log + step summary.
            stub_bin_oc = tmp / "bin-oc"
            _make_stub_bin(stub_bin_oc, tmp / "state-oc", opencode_fail=False)
            runner_temp_oc = tmp / "rt-oc"
            runner_temp_oc.mkdir()
            res_oc = _run_composite_action(
                self.action_doc,
                repo=repo,
                event_data=event,
                runner_temp=runner_temp_oc,
                stub_bin=stub_bin_oc,
                input_overrides={"engine": "opencode", "operator-config-file": op_rel},
            )
            self.assertEqual(res_oc["job_status"], "success", msg=str(res_oc["step_logs"]))
            warn_stderr = res_oc["step_logs"]["engine-warnings"]["stderr"]
            self.assertIn("::warning::", warn_stderr)
            self.assertIn("operator-config-file", warn_stderr)
            summary_oc = (runner_temp_oc / "step-summary.md").read_text(encoding="utf-8")
            self.assertIn("operator-config-file", summary_oc)
            self.assertIn("harness-run", res_oc["skipped"])

            # 2. Under engine: harness with valid base file: no warning, passes base-staged --operator-config.
            action_copy = tmp / "action-copy"
            for sub in ("bytemark", "scripts", "workflows", "agents", "skills", "schemas", "opencode-plugins"):
                shutil.copytree(REPO_ROOT / sub, action_copy / sub)
            shutil.copy2(ACTION_YML, action_copy / "action.yml")

            launch_log = tmp / "harness-launches.jsonl"
            target_key = harness.platform_target()
            asset_name = f"bytemark-review-{target_key}"
            tag = "harness-v0.1.0"
            stub_harness_bytes = (
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '--help' in args or '-h' in args:\n"
                "    print('Usage: bytemark-review --out-dir <dir>')\n"
                "    print('\\nOptions:')\n"
                "    print('  --out-dir <dir>  Where to write the result and the review body.')\n"
                "    print('  --skills-root <dir>  Trusted read-only skills root directory.')\n"
                "    print('  --scan-metadata <file>  JSON scan status metadata.')\n"
                "    raise SystemExit(0)\n"
                f"with open({str(launch_log)!r}, 'a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps(sys.argv) + '\\n')\n"
                "out_dir = pathlib.Path(args[args.index('--out-dir') + 1])\n"
                "out_dir.mkdir(parents=True, exist_ok=True)\n"
                'res = {"schema_version": 1, "shell": {"state": "on"}, "merge_risk": 2, "max_severity": "low", '
                '"verdict": "MERGE_WITH_NOTES", '
                '"blast_radius": {"reach": "local", "safety_fact": "Checked.", "proof_step": 4, "proven": True}, '
                '"risk_breakdown": {"blast_radius": 1, "finding_severity": 1, "reversibility": 1, "verification": 1, "scope_alignment": 1}, '
                '"findings": [{"id": "F1", "severity": "low", "confidence": "high", "file": "src/app.ts", "line": 1, "title": "Note", "summary": "Ok."}], '
                '"resolved_findings": [], "cleared": ["App"], "not_checked": []}\n'
                "(out_dir / 'result.json').write_text(json.dumps(res), encoding='utf-8')\n"
                "(out_dir / 'review-body.md').write_text('## Summary\\nHarness ok.\\n', encoding='utf-8')\n"
            ).encode("utf-8")
            (action_copy / "bytemark" / "harness-pin.json").write_text(
                json.dumps(
                    {
                        "version": "0.1.0",
                        "tag": tag,
                        "targets": {
                            target_key: {"asset": asset_name, "sha256": hashlib.sha256(stub_harness_bytes).hexdigest()}
                        },
                    }
                ),
                encoding="utf-8",
            )

            class _Handler(http.server.BaseHTTPRequestHandler):
                def do_GET(self) -> None:  # noqa: N802
                    if self.path == f"/{tag}/{asset_name}":
                        self.send_response(200)
                        self.end_headers()
                        self.wfile.write(stub_harness_bytes)
                    else:
                        self.send_response(404)
                        self.end_headers()

                def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                    pass

            server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                stub_bin_h = tmp / "bin-h"
                _make_stub_bin(stub_bin_h, tmp / "state-h", opencode_fail=False)
                runner_temp_h = tmp / "rt-h"
                runner_temp_h.mkdir()
                res_h = _run_composite_action(
                    self.action_doc,
                    repo=repo,
                    event_data=event,
                    runner_temp=runner_temp_h,
                    stub_bin=stub_bin_h,
                    input_overrides={"engine": "harness", "operator-config-file": op_rel},
                    extra_env={harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}"},
                    action_path=action_copy,
                )

                self.assertEqual(res_h["job_status"], "success", msg=str(res_h["step_logs"]))
                self.assertEqual(res_h["step_logs"]["engine-warnings"]["stderr"], "")
                launches = [json.loads(line) for line in launch_log.read_text(encoding="utf-8").splitlines() if line.strip()]
                self.assertEqual(len(launches), 1)
                self.assertIn("--operator-config", launches[0])
                staged_file = Path(launches[0][launches[0].index("--operator-config") + 1])
                self.assertEqual(staged_file.read_text(encoding="utf-8"), base_yaml)

                # 3. Under engine: harness with missing operator-config-file: fails before launch, skips post.
                runner_temp_miss = tmp / "rt-miss"
                runner_temp_miss.mkdir()
                res_miss = _run_composite_action(
                    self.action_doc,
                    repo=repo,
                    event_data=event,
                    runner_temp=runner_temp_miss,
                    stub_bin=stub_bin_h,
                    input_overrides={"engine": "harness", "operator-config-file": ".github/no-such-file.yaml"},
                    extra_env={harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}"},
                    action_path=action_copy,
                )
                self.assertEqual(res_miss["job_status"], "failure")
                self.assertIn("post", res_miss["skipped"])
                miss_err = res_miss["step_logs"]["harness-run"]["stderr"]
                self.assertIn("operator-config-file", miss_err)
                self.assertIn(".github/no-such-file.yaml", miss_err)
                # Still only 1 launch total (missing file never launched the binary).
                launches_after = [
                    json.loads(line) for line in launch_log.read_text(encoding="utf-8").splitlines() if line.strip()
                ]
                self.assertEqual(len(launches_after), 1)
            finally:
                server.shutdown()
                server.server_close()


if __name__ == "__main__":
    unittest.main()
