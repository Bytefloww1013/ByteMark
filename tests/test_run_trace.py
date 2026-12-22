"""Unit tests for bytemark.run_trace: the OpenCode converter, writer-side redaction and the scorer.

`tests/fixtures/run_trace/harness-full.jsonl` is a real `bytemark-review` trace from a fake-provider
run at the full level. `opencode-2.4.5.jsonl` is the same run, written by hand in the shape that
`opencode run --format json` 2.4.5 writes according to its source. `opencode-2.6.5-stub.jsonl` is
real `opencode run --format json` 2.6.5 output from a run against `tests/stub_provider.py` that
calls `read` once, with temporary paths replaced by `<tmp>`. In `opencode-2.6.5-stub-cache.jsonl` the
stub also reports Anthropic cache counts (input 100, cache read 40, cache write 10, output 20). To regenerate the harness fixture, build bytemark-review
with `--features test-provider` and run it with `--telemetry-log` on the two-turn fake script that
holds the token counts below (one `read` call, then the review).
"""

from __future__ import annotations

import io
import json
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from typing import Any

from bytemark import run_opencode, run_trace

FIXTURES = Path(__file__).resolve().parent / "fixtures" / "run_trace"
HARNESS_TRACE = FIXTURES / "harness-full.jsonl"
OPENCODE_STREAM = FIXTURES / "opencode-2.4.5.jsonl"
OPENCODE_REAL_STREAM = FIXTURES / "opencode-2.6.5-stub.jsonl"
OPENCODE_CACHE_STREAM = FIXTURES / "opencode-2.6.5-stub-cache.jsonl"
REDACTION_CASES = FIXTURES / "redaction-cases.json"


def load_redaction_cases() -> list[dict[str, Any]]:
    """The rows of the shared redaction case table, with each `{{name}}` replaced by its token."""
    table = json.loads(REDACTION_CASES.read_text(encoding="utf-8"))
    tokens = {
        "{{" + name + "}}": "".join(part if isinstance(part, str) else part[0] * part[1] for part in parts)
        for name, parts in table["tokens"].items()
    }

    def fill(text: str) -> str:
        for placeholder, token in tokens.items():
            text = text.replace(placeholder, token)
        if "{{" in text:
            raise AssertionError(f"unknown token in {text!r}")
        return text

    cases = []
    for case in table["cases"]:
        case = dict(case)
        case["text"] = fill(case["text"])
        if "want" in case:
            case["want"] = fill(case["want"])
        cases.append(case)
    return cases

TOKEN_AND_TOOL_FIELDS = (
    "requests",
    *run_trace.TOKEN_FIELDS,
    "tool_calls",
    "tools",
    "tool_results",
)


def opencode_events() -> list[dict[str, Any]]:
    return run_trace.parse_opencode_stream(OPENCODE_STREAM.read_text(encoding="utf-8"))


def step_finish(message: str, tokens: Any, ts: int = 2000, cost: Any = 0.5) -> dict[str, Any]:
    part: dict[str, Any] = {"messageID": message, "type": "step-finish", "reason": "stop", "cost": cost}
    if tokens is not None:
        part["tokens"] = tokens
    return {"type": "step_finish", "timestamp": ts, "sessionID": "ses_t", "part": part}


def step_start(message: str, ts: int = 1000) -> dict[str, Any]:
    return {"type": "step_start", "timestamp": ts, "sessionID": "ses_t", "part": {"messageID": message}}


def tool_use(state: dict[str, Any], **part: Any) -> dict[str, Any]:
    body = {"messageID": "m1", "type": "tool", "tool": "read", "id": "call_9", "state": state, **part}
    return {"type": "tool_use", "timestamp": 1500, "sessionID": "ses_t", "part": body}


def events_named(trace: list[dict[str, Any]], name: str) -> list[dict[str, Any]]:
    return [ev for ev in trace if ev["event"] == name]


class TestOneScorerForBothRuns(unittest.TestCase):
    def test_the_harness_fixture_is_a_real_harness_trace(self) -> None:
        trace = run_trace.read_trace(HARNESS_TRACE.read_text(encoding="utf-8"))
        self.assertEqual([ev["seq"] for ev in trace], list(range(1, len(trace) + 1)))
        self.assertEqual(trace[0]["event"], "run_started")
        self.assertEqual(trace[-1]["event"], "run_finished")
        self.assertTrue(events_named(trace, "plugin_loaded"))
        self.assertEqual({ev["provider"] for ev in events_named(trace, "request_sent")}, {"fake"})

    def test_the_scorer_reports_the_same_token_and_tool_fields_for_each_run(self) -> None:
        harness = run_trace.score(run_trace.read_trace(HARNESS_TRACE.read_text(encoding="utf-8")))
        for level in run_trace.LEVELS:
            with self.subTest(level=level):
                converted = run_trace.score(run_trace.convert_opencode(opencode_events(), level=level))
                self.assertEqual(harness.keys(), converted.keys())
                for field in TOKEN_AND_TOOL_FIELDS:
                    self.assertEqual(harness[field], converted[field], field)
                self.assertEqual(harness["requests"], 2)
                self.assertEqual(harness["input_tokens"], 450)
                self.assertEqual(harness["tools"], {"read": 1})

    def test_a_converted_trace_reads_back_as_a_trace(self) -> None:
        trace = run_trace.convert_opencode(opencode_events(), level="full")
        text = "".join(json.dumps(ev) + "\n" for ev in trace)
        self.assertEqual(run_trace.read_trace(text), trace)
        self.assertEqual([ev["seq"] for ev in trace], list(range(1, len(trace) + 1)))
        self.assertEqual(
            [ev["event"] for ev in trace],
            [
                "run_started",
                "request_sent",
                "tool_called",
                "tool_result",
                "response_received",
                "request_sent",
                "response_received",
                "run_finished",
            ],
        )
        self.assertEqual({ev["run_id"] for ev in trace}, {"ses_fixture01"})
        self.assertEqual(trace[0]["time"], "2025-12-20T15:58:55.000Z")


class TestRealOpencodeStream(unittest.TestCase):
    def test_a_real_opencode_stream_converts_to_the_same_fields(self) -> None:
        events = run_trace.parse_opencode_stream(OPENCODE_REAL_STREAM.read_text(encoding="utf-8"))
        trace = run_trace.convert_opencode(events, level="full")
        self.assertEqual(
            [ev["event"] for ev in trace],
            [
                "run_started",
                "request_sent",
                "tool_called",
                "tool_result",
                "response_received",
                "request_sent",
                "response_received",
                "run_finished",
            ],
        )
        (called,) = events_named(trace, "tool_called")
        (result,) = events_named(trace, "tool_result")
        self.assertEqual(called["call"], result["call"])
        self.assertEqual(called["call"], "toolu_bytemark_stub_0")
        self.assertEqual(called["arguments"], '{"path":"src/lib.rs"}')
        self.assertEqual(result["status"], "ok")
        self.assertIn("fn b() {}", result["result"])
        for received in events_named(trace, "response_received"):
            self.assertEqual(received["input_tokens"], 1)
            self.assertEqual(received["output_tokens"], 1)
        self.assertEqual(trace[0]["run_id"], events[0]["sessionID"])
        harness = run_trace.score(run_trace.read_trace(HARNESS_TRACE.read_text(encoding="utf-8")))
        score = run_trace.score(trace)
        self.assertEqual(score.keys(), harness.keys())
        self.assertEqual((score["requests"], score["tool_calls"], score["tools"]), (2, 1, {"read": 1}))


    def test_real_opencode_input_leaves_out_the_cache_counts_that_the_converter_adds(self) -> None:
        events = run_trace.parse_opencode_stream(OPENCODE_CACHE_STREAM.read_text(encoding="utf-8"))
        raw = [ev["part"]["tokens"] for ev in events if ev["type"] == "step_finish"]
        self.assertEqual(raw[0], {"input": 100, "output": 20, "reasoning": 0, "cache": {"read": 40, "write": 10}})
        received = events_named(run_trace.convert_opencode(events), "response_received")
        self.assertEqual(len(received), 2)
        for ev in received:
            self.assertEqual(ev["input_tokens"], 150)
            self.assertEqual(ev["cached_input_tokens"], 40)
            self.assertEqual(ev["cache_creation_input_tokens"], 10)
            self.assertEqual(ev["output_tokens"], 20)


class TestConvertOpencode(unittest.TestCase):
    def test_tokens_follow_the_harness_meaning(self) -> None:
        tokens = {"input": 100, "output": 20, "reasoning": 5, "cache": {"read": 40, "write": 10}}
        trace = run_trace.convert_opencode([step_start("m1"), step_finish("m1", tokens)])
        (received,) = events_named(trace, "response_received")
        self.assertEqual(received["input_tokens"], 150)
        self.assertEqual(received["output_tokens"], 25)
        self.assertEqual(received["cached_input_tokens"], 40)
        self.assertEqual(received["cache_creation_input_tokens"], 10)
        self.assertEqual(received["reasoning_tokens"], 5)
        self.assertEqual(received["duration_ms"], 1000)
        self.assertEqual(received["cost"], 0.5)

    def test_a_count_opencode_left_out_stays_absent(self) -> None:
        tokens = {"input": 7, "output": None, "cache": {"read": 2}}
        trace = run_trace.convert_opencode([step_start("m1"), step_finish("m1", tokens)])
        (received,) = events_named(trace, "response_received")
        (finished,) = events_named(trace, "run_finished")
        self.assertEqual(received["input_tokens"], 9)
        self.assertEqual(received["cached_input_tokens"], 2)
        for field in ("output_tokens", "reasoning_tokens", "cache_creation_input_tokens"):
            self.assertNotIn(field, received)
            self.assertNotIn(field, finished)
        self.assertEqual(finished["input_tokens"], 9)
        self.assertIsNone(run_trace.score(trace)["output_tokens"])

    def test_fields_opencode_does_not_report_stay_absent(self) -> None:
        trace = run_trace.convert_opencode([step_start("m1"), step_finish("m1", None, cost=None)])
        (sent,) = events_named(trace, "request_sent")
        (received,) = events_named(trace, "response_received")
        (finished,) = events_named(trace, "run_finished")
        self.assertNotIn("model", sent)
        self.assertNotIn("wire_format", sent)
        for field in (*run_trace.TOKEN_FIELDS, "cost", "attempt", "model"):
            self.assertNotIn(field, received)
        for field in (*run_trace.TOKEN_FIELDS, "cost", "findings_kept", "skills_applied"):
            self.assertNotIn(field, finished)
        score = run_trace.score(trace)
        self.assertEqual(score["requests"], 1)
        self.assertIsNone(score["input_tokens"])
        self.assertIsNone(score["cost"])

    def test_model_is_written_on_requests_and_responses_when_given(self) -> None:
        trace = run_trace.convert_opencode([step_start("m1"), step_finish("m1", {})], model="opencode/m1")
        self.assertEqual(events_named(trace, "request_sent")[0]["model"], "opencode/m1")
        self.assertEqual(events_named(trace, "response_received")[0]["model"], "opencode/m1")

    def test_the_summary_level_holds_no_tool_text(self) -> None:
        summary = run_trace.convert_opencode(opencode_events())
        full = run_trace.convert_opencode(opencode_events(), level="full")
        self.assertNotIn("arguments", events_named(summary, "tool_called")[0])
        self.assertNotIn("result", events_named(summary, "tool_result")[0])
        self.assertEqual(events_named(full, "tool_called")[0]["arguments"], '{"filePath":"src/lib.rs"}')
        self.assertIn("fn b() {}", events_named(full, "tool_result")[0]["result"])
        self.assertEqual(events_named(summary, "tool_result")[0]["bytes"], 48)
        self.assertNotIn("src/lib.rs", json.dumps(summary))

    def test_an_unknown_level_is_refused(self) -> None:
        with self.assertRaises(run_trace.TraceError):
            run_trace.convert_opencode([], level="verbose")

    def test_a_failed_tool_is_an_error_result(self) -> None:
        state = {"status": "error", "input": {}, "error": "no such file", "time": {"start": 10, "end": 30}}
        trace = run_trace.convert_opencode([tool_use(state)], level="full")
        (called,) = events_named(trace, "tool_called")
        (result,) = events_named(trace, "tool_result")
        self.assertEqual(called["call"], "call_9")
        self.assertEqual(result["status"], "error")
        self.assertEqual(result["result"], "no such file")
        self.assertEqual(result["duration_ms"], 20)
        self.assertEqual(result["bytes"], len("no such file"))
        self.assertNotIn("bytes_cut", result)
        self.assertNotIn("refused_by", result)

    def test_the_call_id_comes_from_call_id_in_opencode_1(self) -> None:
        state = {"status": "completed", "input": {}, "output": "ok"}
        trace = run_trace.convert_opencode([tool_use(state, id="prt_7", callID="call_1x")])
        self.assertEqual(events_named(trace, "tool_called")[0]["call"], "call_1x")

    def test_an_unfinished_tool_is_skipped(self) -> None:
        trace = run_trace.convert_opencode([tool_use({"status": "running", "input": {}})])
        self.assertEqual(events_named(trace, "tool_called"), [])

    def test_an_error_event_fails_the_run(self) -> None:
        error = {"type": "error", "timestamp": 3000, "sessionID": "ses_t", "error": {"type": "x", "message": "boom"}}
        (finished,) = events_named(run_trace.convert_opencode([step_start("m1"), error]), "run_finished")
        self.assertEqual(finished["status"], "failed")
        self.assertEqual(finished["error"], "boom")
        clean = events_named(run_trace.convert_opencode([step_start("m1")]), "run_finished")[0]
        self.assertEqual(clean["status"], "ok")
        self.assertNotIn("error", clean)

    def test_an_error_reads_as_run_opencode_reports_it(self) -> None:
        cases = [
            [{"type": "error", "error": {"message": "boom"}}],
            [{"type": "error", "error": {"data": {"message": "inner"}}}],
            [{"type": "error", "message": "top"}],
            [{"type": "error", "error": {"message": "one"}}, {"type": "error", "error": {"message": "two"}}],
            [{"type": "error", "error": {"message": "bad \ud800"}}],
        ]
        for events in cases:
            with self.subTest(events=events):
                stream = "\n".join(json.dumps(ev) for ev in events) + "\n"
                with tempfile.TemporaryDirectory() as tmp:
                    raw = Path(tmp) / "raw.ndjson"
                    raw.write_text(stream, encoding="utf-8")
                    want = run_opencode.stream_error(raw)
                    with self.assertRaises(run_opencode.StreamError) as raised:
                        run_opencode.extract_assistant_text(raw)
                self.assertEqual(str(raised.exception), want)
                trace = run_trace.convert_opencode(run_trace.parse_opencode_stream(stream))
                (finished,) = events_named(trace, "run_finished")
                self.assertEqual(finished["error"], want)
        # The message today's `run_opencode` prints for each shape.
        self.assertEqual(run_opencode.error_event_message(cases[1][0]), "opencode error")
        self.assertEqual(run_opencode.error_event_message(cases[4][0]), "bad ?")

    def test_text_over_the_bound_is_cut_at_a_utf8_boundary_and_counted(self) -> None:
        output = "é" * 3000  # 6000 bytes
        trace = run_trace.convert_opencode([tool_use({"status": "completed", "input": {}, "output": output})], level="full")
        (result,) = events_named(trace, "tool_result")
        kept = result["result"].encode("utf-8")
        self.assertEqual(len(kept), run_trace.TEXT_LIMIT_BYTES)
        self.assertEqual(result["text_cut"], {"result": 6000 - run_trace.TEXT_LIMIT_BYTES})
        self.assertEqual(result["bytes"], 6000)
        (finished,) = events_named(trace, "run_finished")
        self.assertEqual(finished["text_fields_cut"], 1)
        self.assertEqual(finished["text_bytes_cut"], 6000 - run_trace.TEXT_LIMIT_BYTES)

    def test_bound_never_splits_a_marker_or_a_character(self) -> None:
        r = run_trace.REDACTED
        shorten = run_trace._shorten
        cases = [
            ("abc", 3, "abc"),
            ("abcdef", 4, "abcd"),
            (f"abcdefgh{r}", 15, f"abcde{r}"),
            (f"abcde{r}xyz", 15, f"abcde{r}"),
            (f"abcdefg{r}{r}", 24, f"abcd{r}{r}"),
            (f"a\u00e9{r}", 12, f"a{r}"),
            ("ab\u00e9", 3, "ab"),
            (f"ab{r}", 5, "ab"),
        ]
        for text, limit, want in cases:
            with self.subTest(text=text, limit=limit):
                self.assertEqual(shorten(text.encode(), limit).decode(), want)
        text = f"x\u00e9{r}y{r}\u00e9{r}"
        for limit in range(40):
            with self.subTest(limit=limit):
                got = shorten(text.encode(), limit).decode()
                self.assertLessEqual(len(got.encode()), limit)
                self.assertEqual(got.count(r), got.count("["))

    def test_tool_text_is_redacted(self) -> None:
        token = "ghp_" + "A1b2" * 9
        state = {"status": "completed", "input": {"key": token}, "output": f"token={token}"}
        trace = run_trace.convert_opencode([tool_use(state)], level="full")
        self.assertNotIn(token, json.dumps(trace))
        self.assertEqual(events_named(trace, "tool_result")[0]["result"], "token=[REDACTED]")

    def test_a_token_across_the_text_bound_is_redacted_before_the_cut(self) -> None:
        # Built at run time, so the source holds no token-shaped literal.
        # Each token, what redaction leaves of it, and a piece of its body.
        tokens = [("ghp_" + "Zq7" * 9, "[REDACTED]", "Zq7"), ("Bearer " + "t0k." * 8 + "Z9", "Bearer [REDACTED]", "t0k")]
        limit = run_trace.TEXT_LIMIT_BYTES
        for token, redacted, body in tokens:
            # The bound falls after `k` characters of the token.
            for k in range(1, len(token) + 1):
                with self.subTest(token=token[:4], k=k):
                    pad = "a" * (limit - k - 1) + " "
                    state = {"status": "completed", "input": {}, "output": pad + token + " tail"}
                    trace = run_trace.convert_opencode([tool_use(state)], level="full")
                    (result,) = events_named(trace, "tool_result")
                    full = pad + redacted + " tail"
                    marker = run_trace.REDACTED
                    at = len(pad) + len(redacted) - len(marker)
                    if at < limit < at + len(marker):
                        # The marker moves left over the text before it and stays whole.
                        want = full[: limit - len(marker)] + marker
                    else:
                        want = full[:limit]
                    self.assertEqual(result["result"], want)
                    # Redaction runs first, so a short `[REDACTED]` can leave nothing to cut.
                    cut = len(redacted) + len(" tail") - k
                    self.assertEqual(result.get("text_cut"), {"result": cut} if cut > 0 else None)
                    self.assertNotIn(body, json.dumps(trace))

    def test_a_stream_that_is_not_opencode_events_is_refused(self) -> None:
        for text in ("not json", '{"type": "step_start"} [1]', '{"no_type": 1}'):
            with self.subTest(text=text), self.assertRaises(run_trace.TraceError):
                run_trace.parse_opencode_stream(text)


class TestSharedRedactionCases(unittest.TestCase):
    """`redaction-cases.json` is the one case table for this module and the telemetry-log writer."""

    def test_every_row_of_the_shared_table_gives_its_result(self) -> None:
        cases = load_redaction_cases()
        self.assertGreaterEqual(len(cases), 100)
        for case in cases:
            with self.subTest(case=case["id"]):
                text = case["text"]
                if case.get("escape"):
                    self.assertIn("\\", text)
                if case["kind"] == "redact":
                    want = case["want"]
                else:
                    self.assertEqual(case["kind"], "keep")
                    self.assertNotIn("want", case)
                    want = text
                self.assertEqual(run_trace.redact(text), want)


class TestReadTraceAndScore(unittest.TestCase):
    def test_a_line_that_is_not_a_run_event_is_refused(self) -> None:
        for text in ("{", '{"seq": 1}', "[1]", '{"event": "run_started", "schema_version": 2}'):
            with self.subTest(text=text), self.assertRaises(run_trace.TraceError):
                run_trace.read_trace(text)

    def test_a_trace_collect_logs_cut_and_a_capped_trace_are_reported(self) -> None:
        lines = [
            '{"bytemark_log_truncated": true}',
            '{"schema_version":1,"run_id":"r","seq":9,"time":"t","event":"tool_called","call":"c","tool":"grep"}',
            '{"schema_version":1,"run_id":"r","seq":10,"time":"t","event":"some_future_event","x":1}',
            '{"schema_version":1,"run_id":"r","seq":11,"time":"t","event":"run_finished","status":"ok",'
            '"findings_kept":0,"findings_dropped":{},"text_fields_cut":0,"text_bytes_cut":0}',
            '{"schema_version":1,"run_id":"r","seq":12,"time":"t","event":"trace_capped",'
            '"max_file_bytes":65536,"events_text_dropped":3,"events_dropped":1}',
        ]
        score = run_trace.score(run_trace.read_trace("\n".join(lines) + "\n"))
        self.assertTrue(score["truncated"])
        self.assertEqual(score["trace_capped"], {"events_text_dropped": 3, "events_dropped": 1})
        self.assertEqual(score["tools"], {"grep": 1})
        self.assertEqual(score["status"], "ok")

    def test_a_capped_trace_takes_its_token_totals_from_run_finished(self) -> None:
        def line(seq: int, event: str, **fields: Any) -> str:
            return json.dumps({"schema_version": 1, "run_id": "r", "seq": seq, "time": "t", "event": event, **fields})

        # The cap dropped the first response; `run_finished` still carries the run's totals.
        kept = line(5, "response_received", request=2, input_tokens=40, output_tokens=4, cost=0.25)
        finished = {"status": "ok", "findings_kept": 0, "findings_dropped": {}, "text_fields_cut": 0}
        totals = {"input_tokens": 140, "output_tokens": 14, "cost": 0.75}
        capped = line(9, "trace_capped", max_file_bytes=65536, events_text_dropped=0, events_dropped=1)
        with_totals = [kept, line(8, "run_finished", **finished, **totals), capped]
        score = run_trace.score(run_trace.read_trace("\n".join(with_totals) + "\n"))
        self.assertEqual((score["input_tokens"], score["output_tokens"], score["cost"]), (140, 14, 0.75))
        self.assertIsNone(score["cached_input_tokens"])
        # Without totals in `run_finished`, a capped trace reports none rather than a low sum.
        without = [kept, line(8, "run_finished", **finished), capped]
        score = run_trace.score(run_trace.read_trace("\n".join(without) + "\n"))
        self.assertEqual((score["input_tokens"], score["output_tokens"], score["cost"]), (None, None, None))
        # An uncapped trace sums its responses, as before.
        uncapped = [kept, line(8, "run_finished", **finished, **totals)]
        score = run_trace.score(run_trace.read_trace("\n".join(uncapped) + "\n"))
        self.assertEqual((score["input_tokens"], score["output_tokens"], score["cost"]), (40, 4, 0.25))

    def test_the_marker_counts_only_on_the_first_line(self) -> None:
        with self.assertRaises(run_trace.TraceError):
            run_trace.read_trace(HARNESS_TRACE.read_text(encoding="utf-8") + '{"bytemark_log_truncated": true}\n')


class TestMain(unittest.TestCase):
    def run_main(self, *argv: str) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = run_trace.main(list(argv))
        return code, out.getvalue(), err.getvalue()

    def test_convert_then_score(self) -> None:
        code, out, _ = self.run_main("convert-opencode", "--model", "opencode/m1", str(OPENCODE_STREAM))
        self.assertEqual(code, 0)
        with tempfile.TemporaryDirectory() as tmp:
            converted = Path(tmp) / "trace.jsonl"
            converted.write_text(out, encoding="utf-8")
            code, out, _ = self.run_main("score", str(HARNESS_TRACE), str(converted))
        self.assertEqual(code, 0)
        harness, opencode = (json.loads(line) for line in out.splitlines())
        for field in TOKEN_AND_TOOL_FIELDS:
            self.assertEqual(harness[field], opencode[field], field)
        self.assertEqual(opencode["cost"], 0.00333)

    def test_a_bad_input_exits_1_with_a_message(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.jsonl"
            bad.write_text("not json\n", encoding="utf-8")
            code, _, err = self.run_main("score", str(bad))
            self.assertEqual(code, 1)
            self.assertIn("line 1", err)
            code, _, err = self.run_main("score", str(Path(tmp) / "missing.jsonl"))
            self.assertEqual(code, 1)
            self.assertIn("run_trace:", err)


if __name__ == "__main__":
    unittest.main()
