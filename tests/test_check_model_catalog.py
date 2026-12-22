"""Tests for `harness/scripts/check_model_catalog.py` and its place in the release script (#208).

Every test is offline: models.dev data comes from small made-up fixtures.
"""

from __future__ import annotations

import contextlib
import copy
import email.message
import http.client
import importlib.util
import io
import json
import os
import socket
import subprocess
import sys
import tempfile
import unittest
import urllib.error
import urllib.response
from pathlib import Path
from unittest import mock

from tests.harness_stubs import write_exec

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "harness" / "scripts" / "check_model_catalog.py"
RELEASE_SCRIPT = ROOT / "harness" / "scripts" / "release_harness.py"
CRATE_CARGO = ROOT / "harness" / "crates" / "bytemark-review" / "Cargo.toml"
OC_LIB = "harness/crates/plugins/opencode/src/lib.rs"
GO_LIB = "harness/crates/plugins/opencode-go/src/lib.rs"
OC = "https://opencode.ai/inference"
GO = "https://opencode.ai/inference/go"


def _load_check_module():
    spec = importlib.util.spec_from_file_location("check_model_catalog_under_test", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


CHECK = _load_check_module()


def rust_catalog(origin: str, calls: list[str]) -> str:
    rows = "\n".join(f"            {call}" for call in calls)
    return (
        f'pub const ORIGIN: &str = "{origin}";\n\n'
        "impl Catalog for Fixture {\n"
        "    fn rows(&self) -> Vec<CatalogRow> {\n"
        "        vec![\n"
        "            // Paid models.\n"
        f"{rows}\n"
        "        ]\n"
        "    }\n"
        "}\n"
    )


OC_CALLS = [
    'paid("opencode/paid-a", WireFormat::OpenAiChat),',
    'paid("opencode/claude-x", WireFormat::AnthropicMessages),',
    'free(\n                "opencode/free-a",\n                WireFormat::OpenAiChat,\n                &["reasoning-content"],\n            ),',
    'free("opencode/resp-a", WireFormat::OpenAiResponses, &[]),',
]
GO_CALLS = ['row("opencode-go/go-a", WireFormat::OpenAiChat, &[]),']

HARNESS_PY = """
DEFAULT_MODEL_VALUE = "anthropic/claude-a#high"
LIGHT_MODEL_VALUE = "LIGHT_DEFAULT"
OPENCODE_LAST_FALLBACK_MODEL_VALUE = "opencode/open-only#max"
MODEL_INPUTS: tuple[tuple[str, str, str], ...] = (
    ("model", "MODEL_OVERRIDE", ""),
    ("default-model", "DEFAULT_MODEL", DEFAULT_MODEL_VALUE),
    ("light-model", "LIGHT_MODEL", LIGHT_MODEL_VALUE),
    ("default-fallback-model", "DEFAULT_FALLBACK_MODEL", "opencode-go/go-a#max"),
)
PROVIDER_SPECS: dict[str, dict[str, str]] = {
    "anthropic": {
        "id": "anthropic",
        "origin": "https://api.anthropic.com",
        "credential-env": "ANTHROPIC_API_KEY",
        "wire-format": "anthropic-messages",
    },
    "opencode": {"id": "opencode", "origin": "https://opencode.ai/inference"},
}
"""

UPSTREAM = {
    "anthropic": {"id": "anthropic", "npm": "@ai-sdk/anthropic", "models": {"claude-a": {"id": "claude-a"}}},
    "opencode": {
        "id": "opencode",
        "npm": "@ai-sdk/openai-compatible",
        "api": f"{OC}/openai/v1",
        "models": {
            "paid-a": {"id": "paid-a"},
            "claude-x": {"id": "claude-x", "provider": {"npm": "@ai-sdk/anthropic", "api": f"{OC}/anthropic/v1"}},
            "free-a": {"id": "free-a", "provider": {"api": f"{OC}/openai/v1"}},
            "resp-a": {"id": "resp-a", "provider": {"npm": "@ai-sdk/openai"}},
            "open-only": {"id": "open-only", "provider": {"npm": "@example/other", "api": None}},
        },
    },
    "opencode-go": {
        "id": "opencode-go",
        "npm": "@ai-sdk/openai-compatible",
        "api": f"{GO}/openai/v1",
        "models": {"go-a": {"id": "go-a", "status": "beta"}},
    },
}


def write_repo(root: Path, *, oc_calls: list[str] | None = None, light: str = "opencode/free-a#max") -> None:
    """Write the three files the check reads under `root`."""
    for rel, text in (
        (OC_LIB, rust_catalog(OC, OC_CALLS if oc_calls is None else oc_calls)),
        (GO_LIB, rust_catalog(GO, GO_CALLS)),
        ("bytemark/harness.py", HARNESS_PY.replace("LIGHT_DEFAULT", light)),
    ):
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")


def write_upstream(path: Path, data: object) -> Path:
    path.write_text(json.dumps(data), encoding="utf-8")
    return path


def write_python_stub(fake_bin: Path, models_file: Path) -> None:
    """A `python3` on PATH that runs the real one and gives the catalog check a local models.dev copy.

    With no copy at `models_file`, the check fetches, and the test's proxy settings must refuse that.
    """
    write_exec(
        fake_bin / "python3",
        f"#!{sys.executable}\n"
        "import os, sys\n"
        "args = sys.argv[1:]\n"
        f"if args and args[0].endswith('check_model_catalog.py') and os.path.exists({str(models_file)!r}):\n"
        f"    args += ['--file', {str(models_file)!r}]\n"
        f"os.execv({sys.executable!r}, [{sys.executable!r}, *args])\n",
    )


class FakeResponse:
    def __init__(self, body: bytes) -> None:
        self.body = body

    def read(self, limit: int) -> bytes:
        return self.body[:limit]

    def __enter__(self) -> "FakeResponse":
        return self

    def __exit__(self, *exc: object) -> None:
        return None


def run_main(*args: str) -> tuple[int, str, str]:
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = CHECK.main(list(args))
    return code, out.getvalue(), err.getvalue()


class CheckTestCase(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        write_repo(self.root)
        self.data = copy.deepcopy(UPSTREAM)

    def check(self) -> tuple[int, str, str]:
        models = write_upstream(self.root / "api.json", self.data)
        return run_main("--repo-root", str(self.root), "--file", str(models))

    def assert_finding(self, expected_line: str) -> None:
        code, out, err = self.check()
        self.assertEqual(code, 1, out + err)
        self.assertIn(expected_line, out.splitlines())
        self.assertEqual(err, "")


class FindingTests(CheckTestCase):
    def test_matching_rows_and_defaults_exit_0(self) -> None:
        code, out, err = self.check()
        self.assertEqual((code, err), (0, ""), out + err)
        self.assertNotIn("- ", out)
        self.assertIn("5 rows and 4 default models match", out)

    def test_the_header_counts_the_findings(self) -> None:
        del self.data["opencode"]["models"]["paid-a"]
        self.assertIn("model catalog check: 1 finding against ", self.check()[1])
        del self.data["opencode"]["models"]["resp-a"]
        self.assertIn("model catalog check: 2 findings against ", self.check()[1])

    def test_provider_missing_upstream_is_a_finding_for_each_of_its_models(self) -> None:
        del self.data["opencode-go"]
        self.data["opencode"]["models"]["paid-a"]["status"] = "deprecated"
        self.assert_finding(f"- opencode-go/go-a ({GO_LIB}): provider missing upstream")
        self.assert_finding("- opencode-go/go-a (bytemark/harness.py, default-fallback-model): provider missing upstream")
        self.assert_finding(f"- opencode/paid-a ({OC_LIB}): deprecated upstream")

    def test_row_missing_upstream(self) -> None:
        del self.data["opencode"]["models"]["paid-a"]
        self.assert_finding(f"- opencode/paid-a ({OC_LIB}): missing upstream")

    def test_deprecated_row_and_the_default_that_uses_it(self) -> None:
        self.data["opencode-go"]["models"]["go-a"]["status"] = "deprecated"
        self.assert_finding(f"- opencode-go/go-a ({GO_LIB}): deprecated upstream")
        self.assert_finding("- opencode-go/go-a (bytemark/harness.py, default-fallback-model): deprecated upstream")

    def test_the_default_that_only_the_opencode_program_runs(self) -> None:
        where = "opencode/open-only (bytemark/harness.py, last-fallback-model of the OpenCode engine)"
        self.data["opencode"]["models"]["open-only"]["status"] = "deprecated"
        self.assert_finding(f"- {where}: deprecated upstream")
        del self.data["opencode"]["models"]["open-only"]
        self.assert_finding(f"- {where}: missing upstream")

    def test_another_wire_format_from_npm(self) -> None:
        del self.data["opencode"]["models"]["resp-a"]["provider"]
        self.assert_finding(f"- opencode/resp-a ({OC_LIB}): upstream wire format is openai-chat, ours is openai-responses")

    def test_another_wire_format_from_shape_in_the_row_and_the_default_that_uses_it(self) -> None:
        self.data["opencode"]["models"]["free-a"]["provider"]["shape"] = "responses"
        self.assert_finding(f"- opencode/free-a ({OC_LIB}): upstream wire format is openai-responses, ours is openai-chat")
        self.assert_finding(
            "- opencode/free-a (bytemark/harness.py, light-model): upstream wire format is openai-responses, ours is openai-chat"
        )

    def test_another_origin(self) -> None:
        self.data["opencode"]["models"]["claude-x"]["provider"]["api"] = "https://elsewhere.example/v1"
        self.assert_finding(
            f"- opencode/claude-x ({OC_LIB}): upstream API is https://elsewhere.example/v1, ours is {OC}/anthropic/v1"
        )

    def test_action_default_missing_upstream(self) -> None:
        del self.data["anthropic"]["models"]["claude-a"]
        self.assert_finding("- anthropic/claude-a (bytemark/harness.py, default-model): missing upstream")

    def test_action_default_not_in_a_built_in_catalog(self) -> None:
        write_repo(self.root, light="opencode/gone#max")
        self.assert_finding("- opencode/gone (bytemark/harness.py, light-model): not in a built-in catalog")

    def test_upstream_text_that_fails_the_pattern_is_not_printed(self) -> None:
        self.data["opencode"]["models"]["paid-a"]["provider"] = {"npm": "\x1b]0;evil\x07"}
        code, out, _ = self.check()
        self.assertEqual(code, 1)
        self.assertIn(f"- opencode/paid-a ({OC_LIB}): upstream wire format is <not shown>, ours is openai-chat", out)
        self.assertNotIn("\x1b", out)
        self.assertNotIn("evil", out)


class CouldNotRunTests(CheckTestCase):
    def assert_could_not_run(
        self, args: tuple[str, ...] | None = None, *, code: int = 2, findings: tuple[str, ...] = ()
    ) -> str:
        """The check ends with `code`, says why on stderr, and still prints the findings that it made."""
        got, out, err = run_main(*args) if args is not None else self.check()
        self.assertEqual(got, code, out + err)
        self.assertEqual(tuple(line for line in out.splitlines() if line.startswith("- ")), findings)
        self.assertIn("model catalog check could not run:", err)
        return err

    def fetch_with(self, opener: mock.Mock, *, code: int = 2, findings: tuple[str, ...] = ()) -> str:
        with mock.patch.object(CHECK.urllib.request, "build_opener", return_value=opener):
            return self.assert_could_not_run(("--repo-root", str(self.root)), code=code, findings=findings)

    def test_failed_fetch_has_its_own_exit_code(self) -> None:
        reading = mock.MagicMock()
        reading.__enter__.return_value.read.side_effect = http.client.IncompleteRead(b"{")
        for reply in (urllib.error.URLError("\x1b[2Jdown"), TimeoutError("slow"), [reading]):
            with self.subTest(reply=reply):
                opener = mock.Mock()
                opener.open.side_effect = reply
                err = self.fetch_with(opener, code=3)
                self.assertIn("cannot fetch https://models.dev/api.json", err)
                self.assertNotIn("\x1b", err)

    def test_failed_fetch_keeps_the_finding_that_needs_no_fetch(self) -> None:
        write_repo(self.root, light="opencode/gone#max")
        opener = mock.Mock()
        opener.open.side_effect = urllib.error.URLError("down")
        self.fetch_with(
            opener, code=3, findings=("- opencode/gone (bytemark/harness.py, light-model): not in a built-in catalog",)
        )

    def test_body_over_the_size_cap(self) -> None:
        opener = mock.Mock()
        opener.open.return_value = FakeResponse(b"{" + b" " * 20 + b"}")
        with mock.patch.object(CHECK, "MAX_BYTES", 10):
            self.assertIn("over 10 bytes", self.fetch_with(opener))

    def test_redirect_to_another_host(self) -> None:
        handler = CHECK.SameHostRedirect()
        with self.assertRaises(CHECK.CatalogError):
            handler.redirect_request(mock.Mock(), None, 302, "Found", {}, "https://elsewhere.example/api.json")
        with self.assertRaises(CHECK.CatalogError):
            handler.redirect_request(mock.Mock(), None, 302, "Found", {}, "http://models.dev/api.json")

    def test_fetch_sends_a_generic_user_agent_over_https_with_a_timeout(self) -> None:
        opener = mock.Mock()
        opener.open.return_value = FakeResponse(b"{}")
        with mock.patch.object(CHECK.urllib.request, "build_opener", return_value=opener):
            self.assertEqual(CHECK.fetch(), b"{}")
        request = opener.open.call_args.args[0]
        self.assertEqual(request.full_url, "https://models.dev/api.json")
        self.assertNotIn("bytemark", request.get_header("User-agent").lower())
        self.assertGreater(opener.open.call_args.kwargs["timeout"], 0)

    def test_fetch_refuses_a_redirect_that_it_cannot_follow(self) -> None:
        for location, expected in (
            ("https://elsewhere.example/api.json", "models.dev redirected to https://elsewhere.example/api.json"),
            ("https://[bad", "models.dev sent a redirect that cannot be read"),
        ):
            def redirect(_handler: object, request: urllib.request.Request) -> urllib.response.addinfourl:
                headers = email.message.Message()
                headers["Location"] = location
                reply = urllib.response.addinfourl(io.BytesIO(b""), headers, request.full_url, code=302)
                reply.msg = "Found"
                return reply

            with self.subTest(location), mock.patch.object(CHECK.urllib.request.HTTPSHandler, "https_open", redirect):
                self.assertIn(expected, self.assert_could_not_run(("--repo-root", str(self.root))))

    def test_malformed_upstream_data_keeps_the_findings_of_the_other_rows(self) -> None:
        opencode, go = UPSTREAM["opencode"], UPSTREAM["opencode-go"]
        models = opencode["models"]
        self.data["anthropic"]["models"]["claude-a"]["status"] = "deprecated"
        finding = "- anthropic/claude-a (bytemark/harness.py, default-model): deprecated upstream"
        for place, bad in (
            ("opencode/paid-a", {"opencode": {**opencode, "models": {**models, "paid-a": "paid-a"}}}),
            ("opencode/paid-a", {"opencode": {**opencode, "models": {**models, "paid-a": None}}}),
            ("opencode/paid-a", {"opencode": {**opencode, "models": {**models, "paid-a": {"provider": "x"}}}}),
            ("opencode/paid-a", {"opencode": {**opencode, "models": {**models, "paid-a": {"status": ["x"]}}}}),
            ("opencode/free-a", {"opencode": {**opencode, "models": {**models, "free-a": {"provider": {"shape": {}}}}}}),
            ("opencode/paid-a", {"opencode": {**opencode, "npm": ["x"]}}),
            ("opencode-go/go-a", {"opencode-go": {**go, "api": 1}}),
            ("opencode-go", {"opencode-go": {**go, "models": []}}),
            ("opencode-go", {"opencode-go": None}),
        ):
            with self.subTest(bad=bad):
                path = write_upstream(self.root / "bad.json", {**self.data, **bad})
                err = self.assert_could_not_run(
                    ("--repo-root", str(self.root), "--file", str(path)), findings=(finding,)
                )
                self.assertIn(f"models.dev entry for {place} is malformed", err)

    def test_deprecated_row_with_another_malformed_field_is_still_a_finding(self) -> None:
        self.data["opencode"]["models"]["paid-a"] = {"status": "deprecated", "provider": {"npm": ["x"]}}
        self.assert_could_not_run(findings=(f"- opencode/paid-a ({OC_LIB}): deprecated upstream",))

    def test_body_that_is_not_the_models_dev_object(self) -> None:
        valid = json.dumps(self.data)
        duplicate = valid.replace('"go-a": {"id": "go-a"', '"go-a": {"id": "go-a", "id": "go-a"', 1)
        self.assertNotEqual(duplicate, valid)
        deep, long_number = "[" * 200_000, '{"opencode": ' + "9" * 5000 + "}"
        for body in (duplicate, "<html>", "[]", '{"error": "x"}', deep, long_number):
            with self.subTest(body=body[:40]):
                (self.root / "api.json").write_text(body, encoding="utf-8")
                self.assert_could_not_run(("--repo-root", str(self.root), "--file", str(self.root / "api.json")))

    def test_row_the_parser_does_not_understand(self) -> None:
        for calls in (
            ['paid("opencode/paid-a", WireFormat::OpenAiChat),', 'CatalogRow::new("opencode/x", WireFormat::OpenAiChat, ORIGIN),'],
            ['paid("opencode/x", WireFormat::Gemini),'],
            ['paid("opencode/x", WireFormat::OpenAiChat),', 'paid("opencode/x", WireFormat::OpenAiChat),'],
            [],
        ):
            with self.subTest(calls=calls):
                write_repo(self.root, oc_calls=calls)
                err = self.assert_could_not_run()
                self.assertIn(OC_LIB, err)

    def test_file_of_the_repo_that_is_missing_or_not_readable(self) -> None:
        for rel, raw in ((GO_LIB, b"\xff"), ("bytemark/harness.py", b"\xff"), ("bytemark/harness.py", b"x = (")):
            with self.subTest(rel=rel, raw=raw):
                write_repo(self.root)
                (self.root / rel).write_bytes(raw)
                self.assert_could_not_run()
        (self.root / GO_LIB).unlink()
        self.assert_could_not_run()


class RealCatalogTests(unittest.TestCase):
    def test_real_lib_rs_files_give_the_rust_row_counts(self) -> None:
        # The Rust tests pin the same counts with `rows.len()`.
        self.assertEqual(len(CHECK.read_rows(ROOT / OC_LIB)), 3)
        self.assertEqual(len(CHECK.read_rows(ROOT / GO_LIB)), 5)


class ReleaseStopTests(unittest.TestCase):
    """The version-bump stage runs the check before it changes anything."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        write_repo(self.root)
        self.cargo = self.root / "harness" / "Cargo.toml"
        self.cargo.write_text('[workspace]\nmembers = []\n\n[workspace.package]\nversion = "0.1.1"\n', encoding="utf-8")
        fake_bin = self.root / "bin"
        fake_bin.mkdir()
        self.git_log = self.root / "git.jsonl"
        self.gh_log = self.root / "gh.jsonl"
        for name, log, extra in (
            ("git", self.git_log, ""),
            ("gh", self.gh_log, "print('https://example.test/pull/7')\n"),
        ):
            write_exec(
                fake_bin / name,
                f"#!{sys.executable}\nimport json, sys\n"
                f"open({str(log)!r}, 'a', encoding='utf-8').write(json.dumps(sys.argv[1:]) + '\\n')\n{extra}",
            )
        write_exec(fake_bin / "cargo", f"#!{sys.executable}\nimport sys\nif sys.argv[1:2] == ['metadata']:\n    print('{{}}')\n")
        self.data: dict | None = copy.deepcopy(UPSTREAM)
        self.models = self.root / "api.json"
        write_python_stub(fake_bin, self.models)
        self.env = {**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}

    def release(self, *extra: str) -> subprocess.CompletedProcess[str]:
        if self.data is not None:
            write_upstream(self.models, self.data)
        return subprocess.run(
            [sys.executable, str(RELEASE_SCRIPT), "--repo-root", str(self.root), "--cargo-toml", str(self.cargo),
             "--crate-manifest", str(CRATE_CARGO), "--stage", "bump", "--bump", "patch", *extra],
            cwd=ROOT, env=self.env, capture_output=True, text=True, check=False,
        )

    def calls(self, log: Path) -> list[list[str]]:
        if not log.exists():
            return []
        return [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()]

    def pr_body(self) -> str:
        create = next(c for c in self.calls(self.gh_log) if c[:2] == ["pr", "create"])
        return create[create.index("--body") + 1]

    def test_finding_stops_the_release_before_any_change(self) -> None:
        self.data["opencode"]["models"]["paid-a"]["status"] = "deprecated"
        proc = self.release()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(f"- opencode/paid-a ({OC_LIB}): deprecated upstream", proc.stderr)
        self.assertIn("--accept-catalog-findings", proc.stderr)
        self.assertEqual(self.calls(self.git_log), [["status", "--porcelain"]])
        self.assertEqual(self.calls(self.gh_log), [])
        self.assertIn('version = "0.1.1"', self.cargo.read_text(encoding="utf-8"))

    def test_flag_goes_on_and_records_the_findings_in_the_pr_text(self) -> None:
        self.data["opencode"]["models"]["paid-a"]["status"] = "deprecated"
        proc = self.release("--accept-catalog-findings")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn('version = "0.1.2"', self.cargo.read_text(encoding="utf-8"))
        body = self.pr_body()
        self.assertIn("--accept-catalog-findings", body)
        self.assertIn(f"- opencode/paid-a ({OC_LIB}): deprecated upstream", body)

    def test_accepted_findings_sit_in_a_code_block(self) -> None:
        # GitHub would read `@octocat` in plain Markdown as a mention.
        self.data["opencode"]["models"]["paid-a"]["provider"] = {"npm": "@octocat"}
        proc = self.release("--accept-catalog-findings")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        before, block, after = self.pr_body().split("```")
        self.assertNotIn("octocat", before + after)
        self.assertEqual(
            block, f"text\n- opencode/paid-a ({OC_LIB}): upstream wire format is @octocat, ours is openai-chat\n"
        )

    def test_unreachable_models_dev_stops_or_goes_on_with_the_flag(self) -> None:
        self.data = None
        write_repo(self.root, light="opencode/gone#max")
        with socket.socket() as closed:
            closed.bind(("127.0.0.1", 0))  # It never listens, so the real fetch gets no connection.
            for name in ("https_proxy", "HTTPS_PROXY"):
                self.env[name] = f"http://127.0.0.1:{closed.getsockname()[1]}"
            for name in ("no_proxy", "NO_PROXY"):
                self.env[name] = ""
            stopped = self.release()
            accepted = self.release("--accept-catalog-findings")
        self.assertEqual(stopped.returncode, 1, stopped.stdout + stopped.stderr)
        self.assertEqual(accepted.returncode, 0, accepted.stdout + accepted.stderr)
        for text in (stopped.stderr, self.pr_body()):
            self.assertIn("cannot fetch https://models.dev/api.json", text)
            self.assertIn("- opencode/gone (bytemark/harness.py, light-model): not in a built-in catalog", text)
        self.assertIn("--accept-catalog-findings", stopped.stderr)
        self.assertEqual(self.calls(self.git_log)[0], ["status", "--porcelain"])
        self.assertEqual(self.calls(self.git_log)[1], ["status", "--porcelain"], "the stopped release ran git")

    def test_check_that_could_not_compare_stops_the_release_with_or_without_the_flag(self) -> None:
        def unreadable_row() -> None:
            write_repo(self.root, oc_calls=['CatalogRow::new("opencode/x", WireFormat::OpenAiChat, ORIGIN),'])

        def malformed_entry() -> None:
            write_repo(self.root)
            self.data["opencode-go"]["models"]["go-a"]["status"] = "deprecated"
            self.data["opencode"]["npm"] = ["x"]

        for change, wanted in (
            (unreadable_row, ["cannot read the row"]),
            (malformed_entry, ["opencode/paid-a is malformed", f"- opencode-go/go-a ({GO_LIB}): deprecated upstream"]),
        ):
            change()
            for flags in ((), ("--accept-catalog-findings",)):
                with self.subTest(change=change.__name__, flags=flags):
                    proc = self.release(*flags)
                    self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                    for text in wanted:
                        self.assertIn(text, proc.stderr)
                    self.assertNotIn("--accept-catalog-findings", proc.stderr)
        self.assertEqual({tuple(call) for call in self.calls(self.git_log)}, {("status", "--porcelain")})
        self.assertEqual(self.calls(self.gh_log), [])

    def test_clean_check_keeps_the_pr_text_and_the_dry_run_lists_the_check(self) -> None:
        dry = self.release("--dry-run", "--json")
        self.assertEqual(dry.returncode, 0, dry.stderr)
        commands = next(s for s in json.loads(dry.stdout)["steps"] if s["stage"] == "bump")["commands"]
        check_at = next(i for i, c in enumerate(commands) if "check_model_catalog.py" in c)
        self.assertLess(check_at, next(i for i, c in enumerate(commands) if c.startswith("git checkout -b")))
        proc = self.release()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertNotIn("catalog", self.pr_body())


if __name__ == "__main__":
    unittest.main()
