"""FF-0002-6: the harness CI selector and the workflow values that keep harness CI from skipping.

The selector cases build a fixture repository, clone it at depth 2 over file:// as a runner's
checkout does, run the real selector and evaluate the job's actual step conditions with its output.
The loader half of FF-0002-6 runs in `harness/crates/bytemark-review/tests/route.rs`.
"""

from __future__ import annotations

import copy
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

from tests.harness_stubs import PINNED_HARNESS_TESTS_ENV, write_exec

try:
    import yaml
except ImportError:  # pragma: no cover - CI installs PyYAML
    yaml = None

ROOT = Path(__file__).resolve().parent.parent
SELECTOR = ROOT / ".github" / "scripts" / "harness_select.py"
CI = ROOT / ".github" / "workflows" / "ci.yml"
RUN_IF = "steps.selector.outputs.run == 'true'"
PR_TYPES = ["opened", "synchronize", "reopened", "edited"]
SELECTOR_RUN = "python3 .github/scripts/harness_select.py"
SELECTOR_ENV = {"PR_BASE_SHA": "${{ github.event.pull_request.base.sha }}"}
VERIFY = ROOT / "scripts" / "verify.sh"
VERIFY_PYTHON_ONLY_RUN = "bash scripts/verify.sh --python-only"
COMPILEALL = "python3 -m compileall -q bytemark scripts skills tests .github/scripts harness/scripts".split()
LAYOUT = "python3 .github/scripts/check_layout.py".split()
CRATE_GRAPH = "python3 harness/scripts/check_crate_graph.py --locked".split()
UNITTEST = "python3 -m unittest discover -s tests -t .".split()
CARGO_FMT = "cargo fmt --manifest-path harness/Cargo.toml --all --check".split()
CARGO_CLIPPY = (
    "cargo clippy --manifest-path harness/Cargo.toml --workspace --all-features --all-targets --locked -- -D warnings"
).split()
CARGO_TEST = "cargo test --manifest-path harness/Cargo.toml --workspace --all-features --locked".split()
CARGO_TEST_NO_DEFAULT_FEATURES = (
    "cargo test --manifest-path harness/Cargo.toml -p bytemark-review --no-default-features --locked"
).split()
# The harness job steps whose cargo commands verify.sh runs with the same flags.
HARNESS_CARGO_STEPS = (
    "Lint the harness",
    "Test the harness on the fake provider",
    "Test bytemark-review with no default features",
)
GIT_ENV = {
    **os.environ,
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Fixture",
    "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
    "GIT_COMMITTER_NAME": "Fixture",
    "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
}


def git(cwd: Path, *args: str, check: bool = True) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(["git", *args], cwd=cwd, capture_output=True, env=GIT_ENV, check=check)


def sha(cwd: Path, rev: str = "HEAD") -> str:
    return git(cwd, "rev-parse", rev).stdout.decode().strip()


def load_workflow() -> dict[Any, Any]:
    return yaml.safe_load(CI.read_text(encoding="utf-8"))


def run_verify(*flags: str) -> tuple[subprocess.CompletedProcess[str], list[list[str]]]:
    """Run scripts/verify.sh with stub python3 and cargo first on PATH; return its result and each stub call.

    The stubs only record their arguments, so no real check runs. A real unit-test step would run this test again.
    """
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        log = tmp / "calls.jsonl"
        for name in ("python3", "cargo"):
            write_exec(
                tmp / "bin" / name,
                f"#!{sys.executable}\n"
                "import json, os, sys\n"
                "with open(os.environ['VERIFY_STUB_LOG'], 'a', encoding='utf-8') as f:\n"
                "    f.write(json.dumps([os.path.basename(sys.argv[0]), *sys.argv[1:]]) + '\\n')\n",
            )
        env = {**os.environ, "PATH": f"{tmp / 'bin'}{os.pathsep}{os.environ['PATH']}", "VERIFY_STUB_LOG": str(log)}
        result = subprocess.run(
            ["bash", str(VERIFY), *flags], env=env, capture_output=True, text=True, check=False, timeout=60
        )
        calls = [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()] if log.exists() else []
    return result, calls


def evaluate(condition: str, outputs: dict[str, dict[str, str]]) -> bool:
    """Evaluate the one condition form that the harness job allows."""
    match = re.fullmatch(r"steps\.([\w-]+)\.outputs\.([\w-]+) == '([^']*)'", condition)
    if match is None:
        raise ValueError(f"unsupported step condition: {condition!r}")
    step, key, literal = match.groups()
    return outputs.get(step, {}).get(key, "") == literal


class Fixture:
    """A fixture repository with a main branch and helpers to build pull request merges."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.path = root / "origin"
        self.path.mkdir()
        git(self.path, "init", "-q", "-b", "main")
        self.write({"README.md": "readme\n", "agents/reviewer.md": "reviewer\n", "docs/a.md": "a\n"})
        self.base = self.commit("base")

    def write(self, files: dict[str, str | None]) -> None:
        for rel, text in files.items():
            path = self.path / rel
            if text is None:
                git(self.path, "rm", "-q", "--", rel)
                continue
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
            git(self.path, "add", "--", rel)

    def commit(self, message: str) -> str:
        git(self.path, "commit", "-q", "--allow-empty", "-m", message)
        return sha(self.path)

    def branch(self, start: str, name: str, changes: list[dict[str, str | None]]) -> str:
        git(self.path, "checkout", "-q", "-B", name, start)
        for i, files in enumerate(changes):
            self.write(files)
            self.commit(f"{name} {i}")
        head = sha(self.path)
        git(self.path, "checkout", "-q", "main")
        return head

    def merge(self, base: str, head: str, name: str, tree_from: str | None = None) -> str:
        """A merge commit with first parent `base` and second parent `head`, as GitHub builds it."""
        if tree_from is None:
            tree = git(self.path, "merge-tree", "--write-tree", base, head).stdout.decode().split()[0]
        else:
            tree = sha(self.path, f"{tree_from}^{{tree}}")
        merge = git(self.path, "commit-tree", tree, "-p", base, "-p", head, "-m", f"merge {name}")
        merge_sha = merge.stdout.decode().strip()
        git(self.path, "branch", "-f", name, merge_sha)
        return merge_sha

    def clone(self, ref: str, depth: int = 2) -> Path:
        dest = self.root / f"clone-{ref}-{depth}"
        git(self.root, "clone", "-q", f"--depth={depth}", "--branch", ref, f"file://{self.path}", str(dest))
        return dest


class SelectorTests(unittest.TestCase):
    def setUp(self) -> None:
        if shutil.which("git") is None:
            self.skipTest("git is not installed")
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.repo = Fixture(self.tmp)

    def select(self, checkout: Path, event: str, merge_sha: str, base_sha: str) -> tuple[bool, str]:
        output = self.tmp / f"output-{checkout.name}"
        output.write_text("", encoding="utf-8")
        env = {**GIT_ENV, "GITHUB_EVENT_NAME": event, "GITHUB_SHA": merge_sha, "PR_BASE_SHA": base_sha}
        env["GITHUB_OUTPUT"] = str(output)
        proc = subprocess.run([sys.executable, str(SELECTOR)], cwd=checkout, capture_output=True, text=True, env=env)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        lines = output.read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(lines), 1, lines)
        key, _, value = lines[0].partition("=")
        self.assertEqual(key, "run")
        self.assertIn(value, ("true", "false"))
        self.assert_steps_follow({"selector": {key: value}}, value == "true")
        return value == "true", proc.stdout

    def assert_steps_follow(self, outputs: dict[str, dict[str, str]], expected: bool) -> None:
        if yaml is None:
            return
        workflow = load_workflow()
        for job_name in ("harness", "probe-rg"):
            later = workflow["jobs"][job_name]["steps"][2:]
            self.assertTrue(later, job_name)
            for step in later:
                self.assertEqual(
                    evaluate(step["if"], outputs), expected, f"{job_name}: {step.get('name')}"
                )

    def pull_request(self, changes: list[dict[str, str | None]], name: str = "pr") -> tuple[Path, str, str]:
        head = self.repo.branch(self.repo.base, f"{name}-head", changes)
        merge = self.repo.merge(self.repo.base, head, name)
        return self.repo.clone(name), merge, self.repo.base

    def test_control_readme_only_merge_skips(self) -> None:
        checkout, merge, base = self.pull_request([{"README.md": "new\n"}])
        run, out = self.select(checkout, "pull_request", merge, base)
        self.assertFalse(run, out)
        self.assertIn("none of the 1 changed paths is shared", out)

    def test_each_shared_path_runs(self) -> None:
        for i, path in enumerate(
            (
                ".github/workflows/ci.yml",
                ".github/scripts/harness_select.py",
                "tests/test_harness_crate_graph.py",
                "tests/test_harness_engine.py",
                "tests/harness_stubs.py",
                "action.yml",
                "harness/Cargo.toml",
                "agents/new.md",
                "skills/review/SKILL.md",
                "skills/docs-drift-review/scans/docs-manifest.py",
                "workflows/default.json",
                "bytemark/post_review.py",
                "bytemark/run_opencode.py",
                "bytemark/run_trace.py",
                "bytemark/token_shapes.py",
                "bytemark/harness.py",
                "bytemark/common.py",
                "bytemark/sandbox.py",
                ".github/scripts/probe_rg.py",
                "scripts/bytemark.py",
                "schemas/review-result.schema.json",
                "tests/fixtures/verdict-parity.json",
                "tests/fixtures/scan-grade-parity.json",
                "tests/fixtures/run_trace/redaction-cases.json",
            )
        ):
            with self.subTest(path=path):
                checkout, merge, base = self.pull_request([{path: "x\n"}], name=f"shared{i}")
                run, out = self.select(checkout, "pull_request", merge, base)
                self.assertTrue(run, out)
                self.assertIn(f"first `{path}`", out)

    def test_near_miss_paths_skip(self) -> None:
        checkout, merge, base = self.pull_request(
            [{"harness-old/x": "x\n", "bytemark/post_review.py.bak": "x\n", "docs/agents/x.md": "x\n"}]
        )
        run, out = self.select(checkout, "pull_request", merge, base)
        self.assertFalse(run, out)

    def test_rename_out_of_agents_runs(self) -> None:
        head = self.repo.branch(self.repo.base, "rename-head", [])
        git(self.repo.path, "checkout", "-q", "rename-head")
        git(self.repo.path, "mv", "agents/reviewer.md", "docs/reviewer.md")
        head = self.repo.commit("rename")
        git(self.repo.path, "checkout", "-q", "main")
        merge = self.repo.merge(self.repo.base, head, "rename")
        run, out = self.select(self.repo.clone("rename"), "pull_request", merge, self.repo.base)
        self.assertTrue(run, out)
        self.assertIn("first `agents/reviewer.md`", out)

    def test_large_merge_with_the_shared_path_last_runs(self) -> None:
        files: dict[str, str | None] = {f"bulk/{i:04d}.txt": f"{i}\n" for i in range(3001)}
        files["workflows/zz-last.json"] = "{}\n"
        checkout, merge, base = self.pull_request([files], name="large")
        names = git(checkout, "diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD").stdout.split(b"\0")
        names = [n for n in names if n]
        self.assertGreater(len(names), 3000)
        self.assertEqual(names[-1], b"workflows/zz-last.json")
        run, out = self.select(checkout, "pull_request", merge, base)
        self.assertTrue(run, out)

    def test_depth_one_clone_runs(self) -> None:
        head = self.repo.branch(self.repo.base, "shallow-head", [{"README.md": "new\n"}])
        merge = self.repo.merge(self.repo.base, head, "shallow")
        checkout = self.repo.clone("shallow", depth=1)
        self.assertNotEqual(git(checkout, "diff", "--name-only", "HEAD^1", "HEAD", check=False).returncode, 0)
        run, out = self.select(checkout, "pull_request", merge, self.repo.base)
        self.assertTrue(run, out)
        self.assertIn("first parent is unreadable", out)

    def test_merge_with_no_changed_path_runs(self) -> None:
        head = self.repo.branch(self.repo.base, "empty-head", [{}])
        merge = self.repo.merge(self.repo.base, head, "empty", tree_from=self.repo.base)
        run, out = self.select(self.repo.clone("empty"), "pull_request", merge, self.repo.base)
        self.assertTrue(run, out)
        self.assertIn("diff against the base is empty", out)

    def test_push_to_main_runs(self) -> None:
        git(self.repo.path, "checkout", "-q", "main")
        self.repo.write({"README.md": "pushed\n"})
        pushed = self.repo.commit("push")
        run, out = self.select(self.repo.clone("main"), "push", pushed, "")
        self.assertTrue(run, out)

    def test_head_checkout_instead_of_the_merge_commit_runs(self) -> None:
        head = self.repo.branch(
            self.repo.base, "headco", [{"agents/reviewer.md": "changed\n"}, {"docs/a.md": "b\n"}, {"README.md": "x\n"}]
        )
        merge = self.repo.merge(self.repo.base, head, "headco-merge")
        checkout = self.repo.clone("headco")
        diff = git(checkout, "diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD")
        self.assertEqual(diff.stdout, b"README.md\0")
        self.assertEqual(sha(checkout), head)
        self.assertNotEqual(head, merge)
        run, out = self.select(checkout, "pull_request", merge, self.repo.base)
        self.assertTrue(run, out)
        self.assertIn(f"HEAD {head} is not the merge commit {merge}", out)

    def test_changed_base_with_the_same_head_runs(self) -> None:
        first_base = self.repo.branch(self.repo.base, "base-one", [{"agents/reviewer.md": "from base one\n"}])
        head = self.repo.branch(first_base, "retarget-head", [{"README.md": "x\n"}])
        merge_one = self.repo.merge(first_base, head, "against-one")
        run, out = self.select(self.repo.clone("against-one"), "pull_request", merge_one, first_base)
        self.assertFalse(run, out)

        second_base = self.repo.base
        merge_two = self.repo.merge(second_base, head, "against-two")
        checkout = self.repo.clone("against-two")
        diff = git(checkout, "diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD").stdout
        self.assertEqual(sorted(p for p in diff.split(b"\0") if p), [b"README.md", b"agents/reviewer.md"])
        run, out = self.select(checkout, "pull_request", merge_two, second_base)
        self.assertTrue(run, out)

    def test_first_parent_that_is_not_the_payload_base_runs(self) -> None:
        checkout, merge, base = self.pull_request([{"README.md": "x\n"}], name="wrongbase")
        other = self.repo.branch(self.repo.base, "other-base", [{"docs/a.md": "other\n"}])
        run, out = self.select(checkout, "pull_request", merge, other)
        self.assertTrue(run, out)
        self.assertIn(f"is not the pull request base {other}", out)

    def test_missing_values_run(self) -> None:
        checkout, merge, base = self.pull_request([{"README.md": "x\n"}], name="missing")
        for event, merge_sha, base_sha in (("pull_request", "", base), ("pull_request", merge, ""), ("", merge, base)):
            with self.subTest(event=event, merge=merge_sha, base=base_sha):
                run, out = self.select(checkout, event, merge_sha, base_sha)
                self.assertTrue(run, out)

    def test_selector_crash_fails_the_step(self) -> None:
        env = {**GIT_ENV, "GITHUB_EVENT_NAME": "push"}
        env.pop("GITHUB_OUTPUT", None)
        proc = subprocess.run([sys.executable, str(SELECTOR)], cwd=self.tmp, capture_output=True, text=True, env=env)
        self.assertNotEqual(proc.returncode, 0)


def workflow_problems(workflow: dict[Any, Any]) -> list[str]:
    """Every way the parsed workflow lets harness CI skip a change, hide a failure or use a stale base."""
    problems = []
    # PyYAML reads the unquoted key `on` as True.
    triggers = workflow.get(True, workflow.get("on"))
    if not isinstance(triggers, dict) or set(triggers) != {"push", "pull_request"}:
        problems.append(f"triggers must be exactly push and pull_request, got {triggers!r}")
    else:
        if triggers["push"] != {"branches": ["main"]}:
            problems.append(f"push must be exactly branches: [main], got {triggers['push']!r}")
        if triggers["pull_request"] != {"types": PR_TYPES}:
            problems.append(f"pull_request must be exactly types: {PR_TYPES}, got {triggers['pull_request']!r}")
    if "concurrency" in workflow:
        problems.append("the workflow sets concurrency")

    job = (workflow.get("jobs") or {}).get("harness")
    if not isinstance(job, dict):
        return problems + ["the workflow has no harness job"]
    extra = set(job) - {"name", "runs-on", "steps", "permissions", "timeout-minutes", "env"}
    if extra:
        problems.append(f"the harness job has keys outside the allowlist: {sorted(extra)}")
    steps = job.get("steps") or []
    if len(steps) < 3:
        return problems + ["the harness job needs a checkout, the selector and at least one check"]

    checkout, selector, later = steps[0], steps[1], steps[2:]
    if not str(checkout.get("uses", "")).startswith("actions/checkout@"):
        problems.append("the first step must be actions/checkout")
    if checkout.get("with") != {"fetch-depth": 2}:
        problems.append(f"checkout `with` must be exactly fetch-depth: 2, got {checkout.get('with')!r}")
    if "if" in checkout:
        problems.append("the checkout step has an if")
    if selector.get("id") != "selector" or ".github/scripts/harness_select.py" not in str(selector.get("run", "")):
        problems.append("the second step must be the selector, with id selector")
    if selector.get("run") != SELECTOR_RUN or selector.get("env") != SELECTOR_ENV:
        problems.append("the selector step must run the selector script with only PR_BASE_SHA from the event")
    if "if" in selector:
        problems.append("the selector step has an if")
    for i, step in enumerate(steps):
        if "continue-on-error" in step:
            problems.append(f"step {i} sets continue-on-error")
    for step in later:
        if step.get("if") != RUN_IF:
            problems.append(f"step {step.get('name')!r} must have exactly `if: {RUN_IF}`, got {step.get('if')!r}")
    return problems


@unittest.skipIf(yaml is None, "PyYAML is not installed")
class WorkflowValueTests(unittest.TestCase):
    def setUp(self) -> None:
        self.workflow = load_workflow()

    def mutated(self, change) -> list[str]:
        workflow = copy.deepcopy(self.workflow)
        change(workflow)
        return workflow_problems(workflow)

    def test_real_workflow_passes(self) -> None:
        self.assertEqual(workflow_problems(self.workflow), [])

    def test_probe_rg_job_runs_the_rust_sandbox_probe_on_both_runner_images(self) -> None:
        job = self.workflow["jobs"].get("probe-rg")
        self.assertIsNotNone(job)
        self.assertEqual(job["timeout-minutes"], 20)
        self.assertEqual(job["strategy"]["matrix"]["os"], ["ubuntu-latest", "ubuntu-24.04"])
        self.assertEqual(job["runs-on"], "${{ matrix.os }}")
        checkout, selector, later = job["steps"][0], job["steps"][1], job["steps"][2:]
        self.assertEqual(checkout["with"], {"fetch-depth": 2})
        self.assertEqual(selector.get("id"), "selector")
        self.assertEqual(selector.get("run"), SELECTOR_RUN)
        self.assertEqual(selector.get("env"), SELECTOR_ENV)
        self.assertTrue(later)
        for step in later:
            self.assertEqual(step.get("if"), RUN_IF, step.get("name"))
        runs = [str(step.get("run", "")) for step in later]
        self.assertTrue(
            any("cargo build" in run and "test-provider" in run for run in runs), runs
        )
        self.assertTrue(
            any(
                ".github/scripts/probe_rg.py" in run and "harness/target/debug/bytemark-review" in run
                for run in runs
            ),
            runs,
        )

    def test_harness_job_sets_a_timeout_limit(self) -> None:
        job = self.workflow["jobs"].get("harness")
        self.assertIsNotNone(job)
        self.assertEqual(job["timeout-minutes"], 15)

    def test_verify_job_sets_a_timeout_limit(self) -> None:
        job = self.workflow["jobs"].get("verify")
        self.assertIsNotNone(job)
        self.assertEqual(job["timeout-minutes"], 10)

    def test_live_opencode_job_sets_a_timeout_limit(self) -> None:
        job = self.workflow["jobs"].get("live-opencode")
        self.assertIsNotNone(job)
        self.assertEqual(job["timeout-minutes"], 10)

    def test_harness_job_runs_bytemark_review_tests_with_no_default_features(self) -> None:
        steps = self.workflow["jobs"]["harness"]["steps"]
        index = [step.get("name") for step in steps].index("Test the harness on the fake provider")
        step = steps[index + 1]
        self.assertEqual(step.get("name"), "Test bytemark-review with no default features")
        self.assertEqual(
            step.get("run"),
            "cargo test --manifest-path harness/Cargo.toml -p bytemark-review --no-default-features --locked",
        )
        self.assertEqual(step.get("if"), RUN_IF)

    def test_harness_job_ensures_rg_with_the_shared_command(self) -> None:
        job = self.workflow["jobs"]["harness"]
        ensure_steps = [step for step in job["steps"] if "ensure-rg" in str(step.get("run", ""))]
        self.assertEqual(len(ensure_steps), 1, ensure_steps)
        self.assertEqual(ensure_steps[0]["run"], "python3 scripts/bytemark.py ensure-rg")
        self.assertFalse(any("apt-get" in str(step.get("run", "")) for step in job["steps"]))

    def test_probe_rg_script_uses_the_harness_binary_and_fails_when_rg_is_missing_inside(self) -> None:
        script = ROOT / ".github" / "scripts" / "probe_rg.py"
        self.assertTrue(script.is_file())
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            stub_bin = tmp / "stub-bin"
            stub_bin.mkdir()
            write_exec(
                stub_bin / "rg",
                f"#!{sys.executable}\nprint('ripgrep 15.0.0-stub')\n",
            )
            fake_binary = write_exec(
                stub_bin / "bytemark-review",
                f"#!{sys.executable}\n"
                "import json, os, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "err = os.environ.get('PROBE_STUB_STDERR')\n"
                "if err:\n"
                "    sys.stderr.write(err)\n"
                "log = os.environ.get('PROBE_STUB_LOG')\n"
                "if log:\n"
                "    pathlib.Path(log).write_text(json.dumps(args), encoding='utf-8')\n"
                "events = pathlib.Path(args[args.index('--fake-events') + 1])\n"
                "out = pathlib.Path(args[args.index('--out-dir') + 1])\n"
                "out.mkdir(parents=True, exist_ok=True)\n"
                "payload = {\n"
                "    'event': 'tool_result',\n"
                "    'call': 'probe-rg',\n"
                "    'status': os.environ.get('PROBE_STUB_STATUS', 'ok'),\n"
                "    'result': os.environ.get('PROBE_STUB_INSIDE', '/usr/bin/rg\\nripgrep 15.0.0-stub'),\n"
                "}\n"
                "events.write_text(json.dumps(payload) + '\\n', encoding='utf-8')\n",
            )
            git_dir = shutil.which("git")
            git_path = str(Path(git_dir).parent) if git_dir else "/usr/bin"
            summary = tmp / "summary.md"
            log = tmp / "args.json"
            env = {
                "PATH": f"{stub_bin}{os.pathsep}{git_path}{os.pathsep}/usr/bin:/bin",
                "RUNNER_ENVIRONMENT": "self-hosted",
                "RUNNER_TOOL_CACHE": str(stub_bin),
                "PROBE_OS": "ubuntu-latest",
                "GITHUB_STEP_SUMMARY": str(summary),
                "PROBE_STUB_LOG": str(log),
                "PYTHONDONTWRITEBYTECODE": "1",
            }

            ok = subprocess.run(
                [sys.executable, str(script), str(fake_binary)],
                cwd=tmp,
                env=env,
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(ok.returncode, 0, ok.stderr + ok.stdout)
            self.assertIn("outside bwrap: command -v rg ->", ok.stdout)
            self.assertIn("inside bwrap before ensure-rg: command -v rg -> /usr/bin/rg", ok.stdout)
            self.assertIn("inside bwrap: command -v rg -> /usr/bin/rg", ok.stdout)
            self.assertIn("inside bwrap before ensure-rg: command -v rg -> /usr/bin/rg", summary.read_text(encoding="utf-8"))
            self.assertIn("inside bwrap: command -v rg -> /usr/bin/rg", summary.read_text(encoding="utf-8"))
            self.assertIn("--provider", json.loads(log.read_text(encoding="utf-8")))

            summary.unlink()
            long_stderr = "EARLY_MARKER" + "s" * 300 + "TAIL_MARKER"
            missing = subprocess.run(
                [sys.executable, str(script), str(fake_binary)],
                cwd=tmp,
                env={
                    **env,
                    "PROBE_STUB_INSIDE": "command -v rg -> not found",
                    "PROBE_STUB_STDERR": long_stderr,
                },
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("::error::", missing.stderr)
            self.assertIn("not visible inside the harness shell sandbox", missing.stderr)
            self.assertIn("TAIL_MARKER", missing.stderr)
            self.assertNotIn("EARLY_MARKER", missing.stderr)
            self.assertIn("not visible inside the harness shell sandbox", summary.read_text(encoding="utf-8"))

            summary.unlink()
            unavailable = subprocess.run(
                [sys.executable, str(script), str(fake_binary)],
                cwd=tmp,
                env={
                    **env,
                    "PROBE_STUB_STATUS": "error",
                    "PROBE_STUB_INSIDE": "the shell sandbox is not available for this review",
                    "PROBE_STUB_STDERR": "UNAVAILABLE_TAIL",
                },
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertNotEqual(unavailable.returncode, 0)
            self.assertIn("::error::", unavailable.stderr)
            self.assertIn("shell tool failed inside the sandbox", unavailable.stderr)
            self.assertIn("UNAVAILABLE_TAIL", unavailable.stderr)

    def test_verify_runs_the_layout_check_without_a_path_filter(self) -> None:
        verify = self.workflow["jobs"]["verify"]
        runs = [s.get("run", "") for s in verify["steps"]]
        self.assertEqual(runs.count(VERIFY_PYTHON_ONLY_RUN), 1, runs)
        self.assertNotIn("if", verify)
        for step in verify["steps"]:
            self.assertNotIn("if", step)
            self.assertNotIn("continue-on-error", step)
            run = str(step.get("run") or "")
            if run != VERIFY_PYTHON_ONLY_RUN:
                # verify.sh runs these, so a second copy in the job only repeats them.
                self.assertNotIn("compileall", run)
                self.assertNotIn("check_layout.py", run)
        result, calls = run_verify(*VERIFY_PYTHON_ONLY_RUN.split()[2:])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls.count(LAYOUT), 1, calls)
        self.assertEqual(calls.count(COMPILEALL), 1, calls)

    def test_verify_turns_on_the_pinned_release_tests(self) -> None:
        """Without the variable those tests skip, so the job would pass without running the pinned release."""
        steps = [s for s in self.workflow["jobs"]["verify"]["steps"] if s.get("run") == VERIFY_PYTHON_ONLY_RUN]
        self.assertEqual([s.get("env") for s in steps], [{PINNED_HARNESS_TESTS_ENV: "1"}])

    def test_verify_sh_runs_the_harness_job_cargo_commands_with_the_same_flags(self) -> None:
        steps = {step.get("name"): step for step in self.workflow["jobs"]["harness"]["steps"]}
        expected = [
            line.split()
            for name in HARNESS_CARGO_STEPS
            for line in steps[name]["run"].splitlines()
            if line.strip()
        ]
        result, calls = run_verify()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call for call in calls if call[0] == "cargo"], expected)

    def test_trigger_filters_fail(self) -> None:
        cases = {
            "paths": lambda w: w[True]["pull_request"].update(paths=["harness/**", "agents/**"]),
            "negated path": lambda w: w[True]["pull_request"].update(
                paths=["harness/**", "agents/**", "skills/**", "workflows/**", "!agents/**"]
            ),
            "paths-ignore": lambda w: w[True]["pull_request"].update({"paths-ignore": ["docs/**"]}),
            "branches": lambda w: w[True]["pull_request"].update(branches=["main"]),
            "branches-ignore": lambda w: w[True]["pull_request"].update({"branches-ignore": ["release"]}),
            "push paths": lambda w: w[True]["push"].update(paths=["harness/**"]),
            "missing edited": lambda w: w[True]["pull_request"].update(types=PR_TYPES[:3]),
            "default types": lambda w: w[True].update(pull_request=None),
            "workflow concurrency": lambda w: w.update(concurrency={"group": "ci", "cancel-in-progress": True}),
        }
        for label, change in cases.items():
            with self.subTest(label):
                self.assertTrue(self.mutated(change), label)

    def test_job_keys_that_skip_or_hide_fail(self) -> None:
        for key, value in (
            ("if", "github.event_name == 'push'"),
            ("needs", ["verify"]),
            ("concurrency", {"group": "harness"}),
            ("continue-on-error", True),
            ("strategy", {"matrix": {"x": [1]}}),
        ):
            with self.subTest(key):
                self.assertTrue(self.mutated(lambda w: w["jobs"]["harness"].update({key: value})), key)

    def test_checkout_of_the_head_or_at_depth_one_fails(self) -> None:
        cases = {
            "head ref": lambda w: w["jobs"]["harness"]["steps"][0]["with"].update(
                ref="${{ github.event.pull_request.head.sha }}"
            ),
            "depth 1": lambda w: w["jobs"]["harness"]["steps"][0]["with"].update({"fetch-depth": 1}),
            "no with": lambda w: w["jobs"]["harness"]["steps"][0].pop("with"),
            "conditional": lambda w: w["jobs"]["harness"]["steps"][0].update({"if": "always()"}),
        }
        for label, change in cases.items():
            with self.subTest(label):
                self.assertTrue(self.mutated(change), label)

    def test_step_conditions_fail_unless_exact(self) -> None:
        cases = {
            "selector base from the head": lambda w: w["jobs"]["harness"]["steps"][1]["env"].update(
                PR_BASE_SHA="${{ github.event.pull_request.head.sha }}"
            ),
            "selector output forced": lambda w: w["jobs"]["harness"]["steps"][1].update(
                run='echo "run=false" >> "$GITHUB_OUTPUT"'
            ),
            "selector if": lambda w: w["jobs"]["harness"]["steps"][1].update({"if": "github.event_name == 'push'"}),
            "continue-on-error": lambda w: w["jobs"]["harness"]["steps"][2].update({"continue-on-error": True}),
            "missing if": lambda w: w["jobs"]["harness"]["steps"][3].pop("if"),
            "weaker if": lambda w: w["jobs"]["harness"]["steps"][3].update(
                {"if": "always() || steps.selector.outputs.run == 'true'"}
            ),
            "extra step without if": lambda w: w["jobs"]["harness"]["steps"].append({"run": "true"}),
        }
        for label, change in cases.items():
            with self.subTest(label):
                self.assertTrue(self.mutated(change), label)

    def test_the_condition_evaluator_reads_the_selector_output(self) -> None:
        self.assertTrue(evaluate(RUN_IF, {"selector": {"run": "true"}}))
        self.assertFalse(evaluate(RUN_IF, {"selector": {"run": "false"}}))
        self.assertFalse(evaluate(RUN_IF, {}))
        with self.assertRaises(ValueError):
            evaluate("always()", {})


class VerifyScriptTests(unittest.TestCase):
    def test_each_mode_runs_its_checks_once(self) -> None:
        contract = [["python3", f"scripts/verify/{p.name}"] for p in sorted((ROOT / "scripts" / "verify").glob("*.py"))]
        every_mode = [*contract, COMPILEALL, LAYOUT, CRATE_GRAPH]
        lint = [CARGO_FMT, CARGO_CLIPPY]
        cases = {
            (): [*every_mode, UNITTEST, *lint, CARGO_TEST, CARGO_TEST_NO_DEFAULT_FEATURES],
            ("--python-only",): [*every_mode, UNITTEST],
            ("--fast",): [*every_mode, *lint],
            ("--fast", "--python-only"): every_mode,
        }
        for flags, expected in cases.items():
            with self.subTest(flags=flags):
                result, calls = run_verify(*flags)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(calls, expected)

    def test_help_names_the_ci_only_checks_and_no_hooks(self) -> None:
        result = subprocess.run(
            ["bash", str(VERIFY), "--help"], capture_output=True, text=True, check=False, timeout=10
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("hook", result.stdout.lower())
        for text in ("--fast", "--python-only", "--no-default-features", "check_release_tag.py"):
            self.assertIn(text, result.stdout)

    def test_help_ci_facts_match_the_ci_workflow(self) -> None:
        # Each fact the help states about CI, with the text that makes it true in ci.yml.
        # A renamed job, env var or step then fails here instead of leaving the help stale.
        result = subprocess.run(
            ["bash", str(VERIFY), "--help"], capture_output=True, text=True, check=False, timeout=10
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        jobs = set(re.findall(r"^  ([a-z][a-z-]*):$", ci, flags=re.MULTILINE))
        for job in ("verify", "harness", "live-opencode", "probe-rg"):
            self.assertIn(job, result.stdout)
            self.assertIn(job, jobs)
        facts = {
            "check_release_tag.py --mode all-tags": "check_release_tag.py --mode all-tags",
            "BYTEMARK_REQUIRE_SANDBOX=1": 'BYTEMARK_REQUIRE_SANDBOX: "1"',
            "tests.test_shell_sandbox": "tests.test_shell_sandbox",
            "BYTEMARK_HARNESS_CARGO_TESTS=1": 'BYTEMARK_HARNESS_CARGO_TESTS: "1"',
            f"{PINNED_HARNESS_TESTS_ENV}=1": f'{PINNED_HARNESS_TESTS_ENV}: "1"',
            "(1 passed)": "test result: ok. 1 passed",
            "cargo tree": "cargo tree --manifest-path harness/Cargo.toml -p bytemark-review",
        }
        for help_text, ci_text in facts.items():
            self.assertIn(help_text, result.stdout)
            self.assertIn(ci_text, ci)


@unittest.skipIf(yaml is None, "PyYAML is not installed")
class WorkflowTimeoutTests(unittest.TestCase):
    def test_every_workflow_job_sets_a_timeout_limit(self) -> None:
        workflows = ROOT / ".github" / "workflows"
        paths = sorted(p for p in workflows.iterdir() if p.suffix in {".yml", ".yaml"})
        self.assertTrue(paths)
        for path in paths:
            workflow = yaml.safe_load(path.read_text(encoding="utf-8"))
            for name, job in workflow["jobs"].items():
                with self.subTest(workflow=path.name, job=name):
                    self.assertIs(type(job.get("timeout-minutes")), int)
                    self.assertGreater(job["timeout-minutes"], 0)


if __name__ == "__main__":
    unittest.main()
