"""The harness log reaches a file and the job log while the harness runs, and no secret leaves with it."""

from __future__ import annotations

import base64
import hashlib
import io
import json
import os
import random
import signal
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.parse
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import NamedTuple
from unittest import mock

import yaml

from bytemark import collect_logs, harness
from tests.harness_stubs import make_recording_release_server, stub_harness_bytes
from tests.test_harness_engine import ACTION_YML, SAMPLE_ROUTE, _copy_action_tree

API_KEY = "canary-value-0123456789"
# The first line is too short to be hidden alone.
TWO_LINE_KEY = "abc12\nsecond-line-of-the-canary"
KEY_BODY = "MIIEowIBAAKCAQEA7bq1Zk3Vx9Yt5Rw8"
KEY_TAIL = "Zk3Vx9Yt5"
PRIVATE_KEY = "-----BEGIN RSA " + f"PRIVATE KEY-----\n{KEY_BODY}\n{KEY_TAIL}\n" + "-----END RSA " + "PRIVATE KEY-----\n"
SECRETS = {"OPENCODE_API_KEY": API_KEY, "DEPLOY_SECRET": TWO_LINE_KEY}
# Parts that must not appear in the job log or the uploaded logs.
SECRET_PARTS = (API_KEY, API_KEY[:12], "abc12", "second-line-of-the-canary", KEY_BODY, KEY_TAIL)
DONE = "\nbytemark-review: done\n"
# Values with line breaks, blank first lines and overlaps, for the tests that split a log at every byte.
SPLIT_SECRETS = {
    "PLAIN_KEY": API_KEY,
    "LINE_KEY": TWO_LINE_KEY,
    "CRLF_KEY": "crlf-first-line-secret\r\ncrlf-second-line-secret",
    "THREE_LINE_KEY": "first-three-line\nsecond-three-line\nthird-three-line",
    "TRAILING_NL_KEY": "trailing-newline-secret\n",
    "LEADING_NL_KEY": "\nleading-newline-secret",
    "LEADING_NL_SHORT_KEY": "\nabcdefg",
    "LEADING_SPACE_NL_SHORT_KEY": " \nhijklmn",
    "BLANK_THEN_LINES_KEY": "\n \nqrs\ntuvwx",
    "LONE_CR_KEY": "lone-cr-first-secret\rlone-cr-second-secret",
    "SPACES_KEY": "  padded-secret-value  ",
    "REPEATED_LINE_KEY": "zz9\nzz9\nyy8xx7",
    "PAIR_A_KEY": "overlap-abcdefghijklmnop",
    "PAIR_B_KEY": "abcdefghijklmnop-overlap",
}
TOKENS = [
    *(prefix + "a1B2" * 9 for prefix in ("ghp_", "gho_", "ghu_", "ghs_", "ghr_")),
    "github_pat_11ABCDEFG_" + "aB3_" * 10,
    "AKIA" + "IOSFODNN7EXAMPLE",
    "ASIA" + "IOSFODNN7EXAMPLE",
    "AIza" + "SyA1234567890abcdefghijklmnopqrstuv",
    *(f"xox{kind}-123456789012-" + "abcdefghij" for kind in "abopsr"),
    "sk-" + "proj-abcdefghijklmnopqrstuvwx",
    "Bearer " + "eyJhbGciOiJIUzI1NiJ9.payload.signature",
]
PGP_KEY = PRIVATE_KEY.replace("RSA PRIVATE KEY", "PGP PRIVATE KEY BLOCK")
ONE_LINE_KEY = PRIVATE_KEY.replace("\n", " ").strip()
CERTIFICATE = "-----BEGIN CERTIFICATE-----\n"


def split_texts() -> Iterator[str]:
    for value in SPLIT_SECRETS.values():
        yield f"prefix {value} suffix\nnext\n"
        yield f"{value}\n"
        yield json.dumps({"key": value}) + "\n"
        yield f"x={urllib.parse.quote(value, safe='')}\ny={base64.b64encode(value.encode()).decode()}\n"
    for token in TOKENS:
        yield f"before {token} after\nnext\n"
        yield json.dumps({"key": token}) + "\n"
        yield token.replace(" ", " \r\n") + "\r\nend\r\n"
    for key in (PRIVATE_KEY, PGP_KEY):
        yield f"before\n{key}after\n"
        yield json.dumps({"key": key}) + "\n"
        yield key.split("-----END")[0]
        # The line that ends one key starts the next.
        yield key.strip() + " " + key + "after\n"
        yield key.split("-----END")[0].strip() + " " + key + "after\n"
    yield f"before\n{ONE_LINE_KEY}\nafter\n"
    yield f"before\n{ONE_LINE_KEY.replace(' M', 'M')}\nafter\n"
    yield "-----BEGIN " + "PRIVATE KEY-----BEGIN CERTIFICATE-----\n" + f"{KEY_BODY}\n{KEY_TAIL}\nafter\n"
    yield f"{CERTIFICATE}{KEY_BODY}\nafter\n"
    yield "zz9\n" * 6 + "yy8xx7\nzz9\n"
    yield "line one\rline two\u2764\rend\rcaf\u00e9 \u2028 \U0001f600\r\n\n\n"


def no_space(text: str) -> str:
    return "".join(text.split())


class Started(NamedTuple):
    process: subprocess.Popen[bytes]
    run_dir: Path
    job_log: Path
    outputs: Path
    env: dict[str, str]

    def collect(self) -> tuple[int, Path | None]:
        """Run the real collection step and return its exit status and the directory to upload, if any."""
        outputs = self.run_dir.parent / "collect-outputs"
        status = subprocess.run(
            [sys.executable, "-I", str(Path(self.env["ACTION_PATH"]) / "scripts" / "bytemark.py"), "collect-logs"],
            env={**self.env, "GITHUB_OUTPUT": str(outputs)},
            stdout=subprocess.DEVNULL,
            timeout=60,
            check=False,
        ).returncode
        dirs = [line[4:] for line in outputs.read_text(encoding="utf-8").splitlines() if line.startswith("dir=")]
        return status, Path(dirs[-1]) if dirs and dirs[-1] else None


@contextmanager
def started_review(harness_body: str) -> Iterator[Started]:
    """Start the real `harness-run` command on a stub harness that runs `harness_body` first."""
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        (tmp / "repo").mkdir()
        action = tmp / "action"
        _copy_action_tree(action)
        shebang, rest = stub_harness_bytes().split(b"\n", 1)
        # Later lines of the stub import what they need, so the body runs first for any argv but `--help`.
        body = "import sys, os, time, pathlib\nif '--help' not in sys.argv:\n" + "".join(
            f"    {line}\n" for line in harness_body.splitlines()
        )
        future = b"from __future__ import annotations\n"
        stub = shebang + b"\n" + body.encode() + rest.replace(future, b"")
        target = harness.platform_target()
        asset = f"bytemark-review-{target}"
        pin = {
            "version": "0.1.0",
            "tag": "harness-v0.1.0",
            "targets": {target: {"asset": asset, "sha256": hashlib.sha256(stub).hexdigest()}},
        }
        (action / "bytemark" / "harness-pin.json").write_text(json.dumps(pin), encoding="utf-8")
        (tmp / "route.json").write_text(json.dumps(SAMPLE_ROUTE), encoding="utf-8")
        server, _ = make_recording_release_server({f"/harness-v0.1.0/{asset}": stub})
        env = {
            "ACTION_PATH": str(action),
            "ROUTE_FILE": str(tmp / "route.json"),
            "REPO_ROOT": str(tmp / "repo"),
            "RUN_OUTPUT_DIR": str(tmp / "run"),
            "RUNNER_TEMP": str(tmp),
            "GITHUB_OUTPUT": str(tmp / "outputs"),
            "GITHUB_STEP_SUMMARY": str(tmp / "summary.md"),
            "PATH": os.environ.get("PATH", ""),
            "READY_FILE": str(tmp / "ready"),
            harness.TEST_RELEASE_BASE_URL_ENV: f"http://127.0.0.1:{server.server_address[1]}",
            **SECRETS,
        }
        job_log = tmp / "job.log"
        with open(job_log, "wb") as log:
            process = subprocess.Popen(
                [sys.executable, "-I", str(action / "scripts" / "bytemark.py"), "harness-run"],
                env=env,
                cwd=tmp,
                stdout=log,
                stderr=log,
                start_new_session=True,
                # A test runner in the background of a shell script ignores SIGINT, and a child would inherit that.
                preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL),
            )
        try:
            yield Started(process, tmp / "run", job_log, tmp / "outputs", env)
        finally:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:  # quiet-ok: the review ended by itself
                pass
            process.wait()
            server.shutdown()
            server.server_close()


def wait_until(ready: Callable[[], bool], what: str) -> None:
    deadline = time.monotonic() + 30
    while not ready():
        if time.monotonic() > deadline:
            raise AssertionError(f"timed out waiting for {what}")
        time.sleep(0.05)


class TestLogsOfACancelledReview(unittest.TestCase):
    def assert_no_secret(self, text: str) -> None:
        for part in SECRET_PARTS:
            self.assertNotIn(part, text)

    def stop_and_collect(self, last_output: str, sig: signal.Signals) -> tuple[str, dict[str, str]]:
        """Stop a review after `last_output` and return the job log and the uploaded files."""
        first, rest = f"bytemark-review: key={API_KEY[:12]}", f"{API_KEY[12:]} end\n"
        two_line = f"bytemark-review: value {TWO_LINE_KEY}\n{PRIVATE_KEY}bytemark-review: turn 2\n"
        body = (
            "err, out = sys.stderr, sys.stdout\n"
            "err.write('bytemark-review: turn 1\\n'); err.flush()\n"
            "out.write('request 1\\n'); out.flush()\n"
            f"err.write({first!r}); err.flush(); time.sleep(1.2)\n"
            f"err.write({rest!r}); err.flush()\n"
            f"err.write({two_line!r}); err.flush()\n"
            f"err.write({last_output!r}); err.flush()\n"
            "pathlib.Path(__file__).parents[2].joinpath('ready').touch()\n"
            "time.sleep(60)"
        )
        with started_review(body) as review:
            wait_until(Path(review.env["READY_FILE"]).exists, "the stub harness")
            # The job log shows progress while the harness still runs.
            wait_until(lambda: "turn 2" in review.job_log.read_text(encoding="utf-8"), "progress in the job log")
            self.assertIsNone(review.process.poll())
            raw = review.run_dir / "harness.err.raw"
            self.assertEqual(raw.stat().st_mode & 0o777, 0o600)
            review.process.send_signal(sig)
            review.process.wait(timeout=30)
            status, uploaded = review.collect()
            self.assertEqual(status, 0)
            self.assertIsNotNone(uploaded)
            files = {path.name: path.read_text(encoding="utf-8") for path in uploaded.iterdir()}
            # The harness can still hold its files open here: only SIGINT lets the wrapper stop it.
            self.assertEqual(list(review.run_dir.glob("*.raw")), [])
            return review.job_log.read_text(encoding="utf-8"), files

    def test_the_output_up_to_the_cancel_is_uploaded_without_secrets(self) -> None:
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGKILL):
            with self.subTest(sig=sig.name):
                job_log, files = self.stop_and_collect("bytemark-review: turn 3\n", sig)
                log = files["harness.err"]
                for line in ("turn 1", "key=*** end", "value ***", "turn 2", "turn 3"):
                    self.assertIn(f"bytemark-review: {line}\n", log)
                self.assertEqual(files["harness.out"], "request 1\n")
                self.assertEqual([name for name in files if name.endswith(".raw")], [])
                for text in (job_log, *files.values()):
                    self.assert_no_secret(text)

    def test_a_secret_cut_by_the_cancel_is_left_out(self) -> None:
        cuts = {
            "in a line": f"bytemark-review: key={API_KEY[:12]}",
            "after the first line of a value": "bytemark-review: value abc12\n",
            "in a private key": PRIVATE_KEY.split("-----END")[0],
        }
        for name, last_output in cuts.items():
            with self.subTest(cut=name):
                job_log, files = self.stop_and_collect(last_output, signal.SIGKILL)
                self.assertIn("turn 2\n" + collect_logs.UNSETTLED_END_MARKER, files["harness.err"])
                for text in (job_log, *files.values()):
                    self.assert_no_secret(text)

    def test_a_secret_cut_by_the_end_of_the_output_is_left_out_for_any_exit_status(self) -> None:
        cut = f"bytemark-review: turn 1\nkey={API_KEY[:12]}"
        ends = {
            "killed": ("import signal; os.kill(os.getpid(), signal.SIGKILL)", 1),
            "status 1": ("os._exit(1)", 1),
            "status 0": ("", 0),
        }
        for name, (end, status) in ends.items():
            with self.subTest(end=name):
                with started_review(f"sys.stderr.write({cut!r}); sys.stderr.flush()\n{end}") as review:
                    self.assertEqual(review.process.wait(timeout=30), status)
                    expected = "bytemark-review: turn 1\n" + collect_logs.UNSETTLED_END_MARKER
                    self.assertEqual((review.run_dir / "harness.err").read_text(encoding="utf-8"), expected)
                    job_log = review.job_log.read_text(encoding="utf-8")
                    self.assertIn(expected, job_log)
                    _, uploaded = review.collect()
                    self.assertEqual((uploaded / "harness.err").read_text(encoding="utf-8"), expected)
                    self.assert_no_secret(job_log)

    def test_the_cleanup_step_removes_only_the_raw_files(self) -> None:
        steps = yaml.safe_load(ACTION_YML.read_text(encoding="utf-8"))["runs"]["steps"]
        ids = [step.get("id") for step in steps]
        step = steps[ids.index("remove-raw-logs")]
        # It runs after collection, also when that step failed or `upload-logs` turned it off.
        self.assertGreater(ids.index("remove-raw-logs"), ids.index("collect-logs"))
        self.assertEqual(step["if"], "always() && steps.harness-run.outputs.run-output-dir != ''")
        self.assertEqual(step["env"], {"RUN_OUTPUT_DIR": "${{ steps.harness-run.outputs.run-output-dir }}"})
        with tempfile.TemporaryDirectory() as td:
            run_dir = Path(td) / "run dir"
            run_dir.mkdir()
            outside = Path(td) / "outside"
            outside.write_text("keep", encoding="utf-8")
            (run_dir / "harness.out.raw").symlink_to(outside)
            for name in ("harness.err", "harness.err.raw", "attempt-1.raw"):
                (run_dir / name).write_text(API_KEY, encoding="utf-8")
            with open(run_dir / "harness.err.raw", "a", encoding="utf-8"):  # as a harness that still runs does
                for _ in range(2):
                    subprocess.run(
                        ["bash", "-euo", "pipefail", "-c", step["run"]],
                        env={"PATH": os.environ.get("PATH", ""), "RUN_OUTPUT_DIR": str(run_dir)},
                        stdin=subprocess.DEVNULL,
                        check=True,
                    )
            self.assertEqual(sorted(path.name for path in run_dir.iterdir()), ["attempt-1.raw", "harness.err"])
            self.assertEqual(outside.read_text(encoding="utf-8"), "keep")

    def test_nothing_is_uploaded_when_redaction_fails(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            (tmp / "run").mkdir()
            (tmp / "run" / "harness.err.raw").write_text(f"{API_KEY}\n", encoding="utf-8")
            env = {"RUN_OUTPUT_DIR": str(tmp / "run"), "RUNNER_TEMP": str(tmp), "GITHUB_OUTPUT": str(tmp / "outputs")}
            with mock.patch.object(collect_logs.token_shapes, "redact", side_effect=RuntimeError("broken")):
                with self.assertRaises(RuntimeError):
                    collect_logs.main(env)
            # The upload step runs only when `dir` is set.
            self.assertFalse((tmp / "outputs").exists())


class TestLogsOfAFinishedReview(unittest.TestCase):
    def test_both_streams_can_write_more_than_a_pipe_holds(self) -> None:
        warning = f"{harness.SUMMARY_NOT_WRITTEN_WARNING} stub\n"
        body = (
            "for n in range(3000):\n"
            "    sys.stderr.write(f'err {n} ' + 'e' * 200 + '\\r\\n'); sys.stderr.flush()\n"
            "    sys.stdout.write(f'out {n} ' + 'o' * 200 + '\\n'); sys.stdout.flush()\n"
            f"sys.stderr.write({warning!r}); sys.stderr.flush()\n"
            "os._exit(1)"
        )
        with started_review(body) as review:
            self.assertEqual(review.process.wait(timeout=60), 1)
            job_log = review.job_log.read_text(encoding="utf-8")
            err = "".join(f"err {n} {'e' * 200}\n" for n in range(3000)) + warning
            out = "".join(f"out {n} {'o' * 200}\n" for n in range(3000))
            self.assertEqual((review.run_dir / "harness.err").read_text(encoding="utf-8"), err)
            self.assertEqual((review.run_dir / "harness.out").read_text(encoding="utf-8"), out)
            self.assertEqual(list(review.run_dir.glob("*.raw")), [])
            self.assertEqual(job_log.count("err "), 3000)
            self.assertEqual(job_log.count("out "), 3000)
            # Status 1 with no attempt summary: only the warning on stderr tells that a review started.
            self.assertIn("review-started=true", review.outputs.read_text(encoding="utf-8"))
            self.assertIn("::warning::", job_log)

    def test_output_in_any_pieces_is_redacted_like_the_whole_text(self) -> None:
        pieces = [
            *SECRETS.values(), PRIVATE_KEY, *PRIVATE_KEY.splitlines(keepends=True), "abc12\n", "abc12", "\n", "\r\n",
            "bytemark-review: turn\n", "plain text ", "caf\u00e9 \u2028", "Bearer ", "ghp_" + "a1B2" * 9, "x" * 600 + "\n",
            "-----END ", "-----BEGIN ", "\\",
        ]  # fmt: skip
        rng = random.Random(280)
        with tempfile.TemporaryDirectory() as td:
            for case in range(400):
                whole = "".join(rng.choices(pieces, k=rng.randint(1, 14))) + DONE
                data = whole.encode("utf-8")
                job_log = io.StringIO()
                log = harness._HarnessLog(Path(td) / "harness.err", job_log, SECRETS)
                try:
                    while data:
                        size = rng.choice((1, 3, 20, 200))
                        os.write(log.write_fd, data[:size])
                        data = data[size:]
                        log.pump()
                finally:
                    log.close()
                safe_text = log.finish()
                expected = whole.replace("\r\n", "\n").replace("\r", "\n")
                with self.subTest(case=case, whole=whole):
                    self.assertEqual(log.text, expected)
                    self.assertEqual(safe_text, collect_logs.redact_text(expected, env=SECRETS))
                    self.assertEqual(job_log.getvalue(), safe_text)

    def test_a_log_split_or_cut_at_any_byte_shows_no_more_than_the_whole_text(self) -> None:
        def printed(folder: str, *parts: bytes) -> str:
            job_log = io.StringIO()
            log = harness._HarnessLog(Path(folder) / "harness.err", job_log, SPLIT_SECRETS)
            try:
                for part in parts:
                    os.write(log.write_fd, part)
                    log.pump()
            finally:
                log.close()
            log.finish()
            return job_log.getvalue()

        with tempfile.TemporaryDirectory() as td:
            for text in split_texts():
                data = (text + DONE).encode("utf-8")
                plain = (text + DONE).replace("\r\n", "\n").replace("\r", "\n")
                whole = no_space(collect_logs.redact_text(plain, env=SPLIT_SECRETS))
                for at in range(len(data) + 1):
                    # White space around a hidden value can differ.
                    self.assertEqual(no_space(printed(td, data[:at], data[at:])), whole, (text, at))
                    cut = printed(td, data[:at]).removesuffix(collect_logs.UNSETTLED_END_MARKER)
                    self.assertTrue(whole.startswith(no_space(cut)), (text, at, cut))

    def test_only_an_open_private_key_holds_the_log(self) -> None:
        begin = "-----BEGIN " + "PRIVATE KEY-----\n"
        far = "a short line\n" * 60
        for name, text, prints in (
            ("a certificate label", CERTIFICATE, True),
            ("a whole key on one line", f"{ONE_LINE_KEY}\n", True),
            ("a label with no key near it", begin + far, True),
            ("the first line of a value many times", "abc12\n" * 50 + "next\n", True),
            ("an open key", begin + f"{KEY_BODY}\n", False),
        ):
            with self.subTest(name), tempfile.TemporaryDirectory() as td:
                job_log = io.StringIO()
                log = harness._HarnessLog(Path(td) / "harness.err", job_log, SECRETS)
                try:
                    os.write(log.write_fd, text.encode("utf-8"))
                    log.pump()
                finally:
                    log.close()
                self.assertEqual(job_log.getvalue(), collect_logs.redact_text(text, env=SECRETS) if prints else "")


if __name__ == "__main__":
    unittest.main()
