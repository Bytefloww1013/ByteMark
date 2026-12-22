"""Convert an OpenCode `run --format json` stream to harness run events, and score any run trace.

A harness run trace (`telemetry.jsonl`) holds one run event per line, in the schema that
docs/adr/0004-run-event-schema.md describes. `convert_opencode` maps an OpenCode event stream to the
same events, so `score` reports the same token and tool fields for a harness run and an OpenCode run.

Usage:
  python3 -m bytemark.run_trace convert-opencode [--level summary|full] [--model NAME] [STREAM]
  python3 -m bytemark.run_trace score TRACE [TRACE ...]

`convert-opencode` reads the stream from STREAM, or from standard input, and writes the trace to
standard output. `score` writes one JSON object per trace.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
from collections import Counter
from collections.abc import Iterable, Mapping, Sequence
from datetime import datetime, timezone
from typing import Any

from bytemark import common, run_opencode

SCHEMA_VERSION = 1
LEVELS = ("summary", "full")
TEXT_LIMIT_BYTES = 4 * 1024
REDACTED = "[REDACTED]"
TOKEN_FIELDS = (
    "input_tokens",
    "output_tokens",
    "cached_input_tokens",
    "cache_creation_input_tokens",
    "reasoning_tokens",
)
TOOL_STATUSES = ("ok", "error", "refused")
TRUNCATION_MARKER_KEY = "bytemark_log_truncated"
PROVIDER = "opencode"
# Cost sums are rounded to this many decimal places, so float sums print without noise.
COST_DIGITS = 10

# The token shapes the harness trace writer redacts (telemetry-log `redact`), in the same order.
# `tests/fixtures/run_trace/redaction-cases.json` holds the cases both must pass. The character
# sets are ASCII only, as in the writer: a letter outside ASCII never joins a token.
_DIGITS = frozenset("0123456789")
_LOWER = frozenset("abcdefghijklmnopqrstuvwxyz")
_UPPER = frozenset("ABCDEFGHIJKLMNOPQRSTUVWXYZ")
_ALNUM = _DIGITS | _LOWER | _UPPER
_KEY_CHARS = _ALNUM | frozenset("_-")
_PAT_CHARS = _ALNUM | frozenset("_")
_SLACK_CHARS = _ALNUM | frozenset("-")
_BEARER_CHARS = _ALNUM | frozenset("._~+/=-")
_AWS_CHARS = _UPPER | _DIGITS
_HEX = _DIGITS | frozenset("abcdefABCDEF")
_GITHUB_PREFIXES = ("ghp_", "gho_", "ghu_", "ghs_", "ghr_")
# Where a shape can start. The writer tries every byte; only these starts can match.
_PREFIX_RE = re.compile(r"-----BEGIN |gh[pousr]_|github_pat_|AKIA|ASIA|AIza|xox[abopsr]-|sk-|Bearer ")

# The fields of a converted event that hold free text, which the converter redacts and bounds.
_TEXT_FIELDS = ("provider", "model", "call", "tool", "arguments", "result", "error")


class TraceError(ValueError):
    """Raised when a trace or an OpenCode stream is not in the expected shape."""


def redact(text: str) -> str:
    """Replace each secret in a token shape the harness trace writer knows with `[REDACTED]`.

    A port of telemetry-log `redact`: the same shapes, word starts and exemptions. The converter
    redacts each field before it bounds it, so no shape here needs the writer's rule for a cut.
    """
    out: list[str] = []
    copied = 0
    pos = 0
    while (found := _PREFIX_RE.search(text, pos)) is not None:
        span = _secret_at(text, found.start())
        if span is None:
            pos = found.start() + 1
            continue
        start, end = span
        out += [text[copied:start], REDACTED]
        copied = pos = end
    if not copied:
        return text
    out.append(text[copied:])
    return "".join(out)


def _secret_at(text: str, i: int) -> tuple[int, int] | None:
    """The span of a secret that starts its match at `i`, as telemetry-log `secret_at` finds it."""
    if text.startswith("-----BEGIN ", i):
        # The label has at most 40 characters. Only a private key label counts: PEM ends it with
        # `PRIVATE KEY`, PGP with `PRIVATE KEY BLOCK`. The block ends after its END line, or at the
        # end of the text when a bound cut it.
        label_end = text.find("-----", i + 11)
        label = text[i + 11 : label_end]
        if label_end < 0 or len(label) > 40 or not label.endswith(("PRIVATE KEY", "PRIVATE KEY BLOCK")):
            return None
        end = len(text)
        footer = text.find("-----END ", label_end + 5)
        if footer >= 0:
            close = text.find("-----", footer + 9)
            if close >= 0:
                end = close + 5
        return i, end
    if not _starts_word(text, i):
        return None
    if text.startswith(_GITHUB_PREFIXES, i):
        n = _run(text, i + 4, _ALNUM)
        return (i, i + 4 + n) if n >= 20 else None
    if text.startswith("github_pat_", i):
        n = _run(text, i + 11, _PAT_CHARS)
        return (i, i + 11 + n) if n >= 22 else None
    if text.startswith(("AKIA", "ASIA"), i):
        n = _run(text, i + 4, _AWS_CHARS)
        after = text[i + 20 : i + 21]
        return (i, i + 20) if n == 16 and not (after and after in _KEY_CHARS) else None
    if text.startswith("AIza", i):
        n = _run(text, i + 4, _KEY_CHARS)
        return (i, i + 39) if n == 35 else None
    if text.startswith("xox", i) and text[i + 3 : i + 4] in tuple("abopsr") and text[i + 4 : i + 5] == "-":
        n = _run(text, i + 5, _SLACK_CHARS)
        return (i, i + 5 + n) if n >= 10 else None
    if text.startswith("sk-", i):
        n = _run(text, i + 3, _KEY_CHARS)
        return (i, i + 3 + n) if n >= 20 and not _plain_words(text[i + 3 : i + 3 + n]) else None
    if text.startswith("Bearer ", i):
        # A period after the token ends a sentence, so it is not part of the token.
        n = len(text[i + 7 : i + 7 + _run(text, i + 7, _BEARER_CHARS)].rstrip("."))
        return (i + 7, i + 7 + n) if n >= 20 and not _plain_words(text[i + 7 : i + 7 + n]) else None
    return None


def _starts_word(text: str, i: int) -> bool:
    """Whether a token can start at `i`, as telemetry-log `starts_word` decides.

    At the start of the text, after a character that cannot be part of a token, or right after a
    JSON escape (`\\n`, `\\t`, `\\r`, `\\b`, `\\f` or any `\\uXXXX`) after any number of backslashes.
    """
    if i == 0 or text[i - 1] not in _KEY_CHARS:
        return True
    short = i >= 2 and text[i - 1] in "ntrbf" and text[i - 2] == "\\"
    unicode = i >= 6 and text[i - 5] == "u" and all(c in _HEX for c in text[i - 4 : i]) and text[i - 6] == "\\"
    return short or unicode


def _plain_words(body: str) -> bool:
    """Whether `body` is lowercase words of at most 16 letters joined by one hyphen or two."""
    if body.startswith("-") or body.endswith("-") or "---" in body:
        return False
    return all(len(word) <= 16 and all(c in _LOWER for c in word) for word in body.split("-"))


def _run(text: str, start: int, allowed: frozenset[str]) -> int:
    """The number of characters from `start` that are in `allowed`."""
    end = start
    while end < len(text) and text[end] in allowed:
        end += 1
    return end - start


def bound(text: str) -> tuple[str, int]:
    """Cut `text` to the event text bound at a UTF-8 boundary. Return the kept text and the bytes cut.

    A `[REDACTED]` marker that the bound would split moves left over the text before it and stays
    whole, as in the harness trace writer.
    """
    data = text.encode("utf-8")
    if len(data) <= TEXT_LIMIT_BYTES:
        return text, 0
    kept = _shorten(data, TEXT_LIMIT_BYTES)
    return kept.decode("utf-8"), len(data) - len(kept)


def _shorten(data: bytes, limit: int) -> bytes:
    """Cut UTF-8 `data` to at most `limit` bytes without splitting a character or a marker."""
    if len(data) <= limit:
        return data
    marker = REDACTED.encode("utf-8")
    for start in range(max(limit - len(marker) + 1, 0), limit):
        if data.startswith(marker, start):
            if limit < len(marker):
                return data[:start]
            return _shorten(data[:start], limit - len(marker)) + marker
    end = limit
    while end > 0 and data[end] & 0xC0 == 0x80:
        end -= 1
    return data[:end]


def parse_opencode_stream(text: str) -> list[dict[str, Any]]:
    """Parse the output of `opencode run --format json` into its event objects."""
    try:
        values = common.decode_json_stream(text)
    except json.JSONDecodeError as exc:
        raise TraceError(f"the OpenCode stream is not JSON: {exc}") from exc
    events = [v for v in values if isinstance(v, dict) and isinstance(v.get("type"), str)]
    if len(events) != len(values):
        raise TraceError("every value in the OpenCode stream must be an object with a string `type`")
    return events


def convert_opencode(
    stream: Iterable[Mapping[str, Any]], *, level: str = "summary", model: str | None = None
) -> list[dict[str, Any]]:
    """Map OpenCode `run --format json` events to harness run events at `level`.

    `step_start` becomes `request_sent`, `step_finish` becomes `response_received`, and each
    finished `tool_use` becomes `tool_called` and `tool_result`. The first `error` event makes the run
    `failed`, with the message that `run_opencode` reports for it. The trace starts with `run_started` and ends with `run_finished`. Fields that OpenCode
    does not report stay absent. Only `full` keeps tool arguments and results.
    """
    if level not in LEVELS:
        raise TraceError(f"unknown trace level {level!r}; expected one of {', '.join(LEVELS)}")
    full = level == "full"
    events = list(stream)
    run_id = next((ev["sessionID"] for ev in events if isinstance(ev.get("sessionID"), str)), PROVIDER)
    last_ms = next((ev["timestamp"] for ev in events if _is_count(ev.get("timestamp"))), 0)
    trace: list[dict[str, Any]] = []
    cut = {"fields": 0, "bytes": 0}

    def emit(ms: int, name: str, fields: dict[str, Any]) -> None:
        text_cut: dict[str, int] = {}
        for key in _TEXT_FIELDS:
            value = fields.get(key)
            if isinstance(value, str):
                fields[key], cut_bytes = bound(redact(value))
                if cut_bytes:
                    text_cut[key] = cut_bytes
                    cut["fields"] += 1
                    cut["bytes"] += cut_bytes
        record: dict[str, Any] = {
            "schema_version": SCHEMA_VERSION,
            "run_id": run_id,
            "seq": len(trace) + 1,
            "time": _rfc3339(ms),
        }
        if text_cut:
            record["text_cut"] = text_cut
        record["event"] = name
        record.update(fields)
        trace.append(record)

    emit(last_ms, "run_started", {"grants": []})
    request = 0
    open_steps: dict[str, tuple[int, int]] = {}
    totals: dict[str, int] = {}
    cost_total: float | None = None
    error: str | None = None
    for ev in events:
        ms = ev["timestamp"] if _is_count(ev.get("timestamp")) else last_ms
        last_ms = ms
        part = ev.get("part") if isinstance(ev.get("part"), Mapping) else {}
        message = part.get("messageID") if isinstance(part.get("messageID"), str) else ""
        kind = ev["type"]
        if kind == "step_start":
            request += 1
            open_steps[message] = (request, ms)
            sent: dict[str, Any] = {"request": request, "provider": PROVIDER}
            if model:
                sent["model"] = model
            sent["turn"] = request
            emit(ms, "request_sent", sent)
        elif kind == "step_finish":
            if message in open_steps:
                number, start_ms = open_steps.pop(message)
            else:
                request += 1
                number, start_ms = request, ms
            received: dict[str, Any] = {"request": number}
            if model:
                received["model"] = model
            tokens = _opencode_tokens(part.get("tokens"))
            received.update(tokens)
            for key, value in tokens.items():
                totals[key] = totals.get(key, 0) + value
            cost = _number(part.get("cost"))
            if cost is not None:
                received["cost"] = cost
                cost_total = (cost_total or 0.0) + cost
            received["duration_ms"] = max(0, ms - start_ms)
            emit(ms, "response_received", received)
        elif kind == "tool_use":
            _emit_tool(emit, part, ms, full)
        elif kind == "error" and error is None:
            error = run_opencode.error_event_message(ev)

    finished: dict[str, Any] = {"status": "ok" if error is None else "failed"}
    if error is not None:
        finished["error"] = error
    finished.update({key: totals[key] for key in TOKEN_FIELDS if key in totals})
    if cost_total is not None:
        finished["cost"] = round(cost_total, COST_DIGITS)
    finished["text_fields_cut"] = cut["fields"]
    finished["text_bytes_cut"] = cut["bytes"]
    emit(last_ms, "run_finished", finished)
    return trace


def _emit_tool(emit: Any, part: Mapping[str, Any], ms: int, full: bool) -> None:
    """Emit `tool_called` and `tool_result` for one finished OpenCode `tool_use` part."""
    state = part.get("state") if isinstance(part.get("state"), Mapping) else {}
    status = state.get("status")
    if status not in ("completed", "error"):
        return
    # OpenCode 2.x puts the call id in `id`; 1.x put it in `callID` and the part id in `id`.
    call = part.get("callID") if isinstance(part.get("callID"), str) else part.get("id")
    call = call if isinstance(call, str) else ""
    tool = part.get("tool") if isinstance(part.get("tool"), str) else ""
    times = state.get("time") if isinstance(state.get("time"), Mapping) else {}
    start = times["start"] if _is_count(times.get("start")) else ms
    end = times["end"] if _is_count(times.get("end")) else ms
    called: dict[str, Any] = {"call": call, "tool": tool}
    if full and "input" in state:
        called["arguments"] = json.dumps(state["input"], ensure_ascii=False, separators=(",", ":"))
    emit(start, "tool_called", called)
    output = state.get("output") if status == "completed" else state.get("error")
    if not isinstance(output, str):
        output = "" if output is None else json.dumps(output, ensure_ascii=False)
    result: dict[str, Any] = {
        "call": call,
        "status": "ok" if status == "completed" else "error",
        "duration_ms": max(0, end - start),
        "bytes": len(output.encode("utf-8")),
    }
    if full:
        result["result"] = output
    emit(end, "tool_result", result)


def _opencode_tokens(tokens: Any) -> dict[str, int]:
    """Harness token counts from an OpenCode `step_finish` token block.

    OpenCode's `input` leaves out cache reads and writes, and its `output` leaves out reasoning. The
    harness counts both cache counts inside `input_tokens`, and reasoning inside `output_tokens`. A
    count missing from the block stays absent. OpenCode writes 0 for a count the provider did not
    report, so a 0 here can also mean "not reported".
    """
    if not isinstance(tokens, Mapping):
        return {}
    cache = tokens.get("cache") if isinstance(tokens.get("cache"), Mapping) else {}
    plain_input = _count(tokens.get("input"))
    visible_output = _count(tokens.get("output"))
    reasoning = _count(tokens.get("reasoning"))
    read = _count(cache.get("read"))
    write = _count(cache.get("write"))
    counts = {
        "input_tokens": None if plain_input is None else plain_input + (read or 0) + (write or 0),
        "output_tokens": None if visible_output is None else visible_output + (reasoning or 0),
        "cached_input_tokens": read,
        "cache_creation_input_tokens": write,
        "reasoning_tokens": reasoning,
    }
    return {key: value for key, value in counts.items() if value is not None}


def _is_count(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def _count(value: Any) -> int | None:
    """A token count, or None when it is missing or not a finite count of zero or more."""
    number = _number(value)
    return int(number) if number is not None and number >= 0 else None


def _number(value: Any) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value) if math.isfinite(value) else None


def _rfc3339(ms: int) -> str:
    stamp = datetime.fromtimestamp(ms // 1000, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%S")
    return f"{stamp}.{ms % 1000:03d}Z"


def read_trace(text: str) -> list[dict[str, Any]]:
    """Parse a run trace: one run event object per line.

    A first line that `collect-logs` wrote when it kept only the end of the file is kept as is, so
    `score` can report it. A line in a newer schema version is refused.
    """
    events: list[dict[str, Any]] = []
    for number, line in enumerate(text.splitlines(), start=1):
        if not line.strip():
            continue
        try:
            value = json.loads(line)
        except json.JSONDecodeError as exc:
            raise TraceError(f"line {number}: not JSON: {exc}") from exc
        if isinstance(value, dict) and value.get(TRUNCATION_MARKER_KEY) is True and number == 1:
            events.append(value)
            continue
        if not isinstance(value, dict) or not isinstance(value.get("event"), str):
            raise TraceError(f"line {number}: not a run event (an object with a string `event`)")
        version = value.get("schema_version")
        if version != SCHEMA_VERSION:
            raise TraceError(f"line {number}: schema_version {version!r} is not {SCHEMA_VERSION}")
        events.append(value)
    return events


def score(events: Iterable[Mapping[str, Any]]) -> dict[str, Any]:
    """Count the token and tool fields of one run trace.

    Token counts sum the `response_received` events, and stay `None` when no response reported
    the count. A capped trace (one with a `trace_capped` line) may have dropped response events, so
    its token counts and cost come from `run_finished` instead, and stay `None` when that event does
    not carry them. Unknown events and fields are ignored, as the event schema's compatibility rule
    asks.
    """
    requests = 0
    tokens: dict[str, int | None] = dict.fromkeys(TOKEN_FIELDS)
    cost: float | None = None
    tools: Counter[str] = Counter()
    results: dict[str, int] = dict.fromkeys(TOOL_STATUSES, 0)
    result_bytes = 0
    status: str | None = None
    finished: Mapping[str, Any] = {}
    capped: dict[str, int] | None = None
    truncated = False
    for ev in events:
        name = ev.get("event")
        if ev.get(TRUNCATION_MARKER_KEY) is True:
            truncated = True
        elif name == "response_received":
            requests += 1
            for key in TOKEN_FIELDS:
                if _is_count(ev.get(key)):
                    tokens[key] = (tokens[key] or 0) + ev[key]
            value = _number(ev.get("cost"))
            if value is not None:
                cost = (cost or 0.0) + value
        elif name == "tool_called":
            tools[str(ev.get("tool", ""))] += 1
        elif name == "tool_result":
            key = str(ev.get("status", ""))
            results[key] = results.get(key, 0) + 1
            if _is_count(ev.get("bytes")):
                result_bytes += ev["bytes"]
        elif name == "run_finished":
            status = ev.get("status") if isinstance(ev.get("status"), str) else None
            finished = ev
        elif name == "trace_capped":
            capped = {
                key: ev[key] if _is_count(ev.get(key)) else 0
                for key in ("events_text_dropped", "events_dropped")
            }
    if capped is not None:
        tokens = {key: finished[key] if _is_count(finished.get(key)) else None for key in TOKEN_FIELDS}
        cost = _number(finished.get("cost"))
    return {
        "requests": requests,
        **tokens,
        "cost": None if cost is None else round(cost, COST_DIGITS),
        "tool_calls": sum(tools.values()),
        "tools": dict(sorted(tools.items())),
        "tool_results": results,
        "tool_result_bytes": result_bytes,
        "status": status,
        "trace_capped": capped,
        "truncated": truncated,
    }


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="python3 -m bytemark.run_trace",
        description="Convert an OpenCode run to a harness run trace, or score run traces.",
    )
    commands = parser.add_subparsers(dest="command", required=True)
    convert = commands.add_parser(
        "convert-opencode", help="convert `opencode run --format json` output to a run trace"
    )
    convert.add_argument("stream", nargs="?", help="the OpenCode output file (default: standard input)")
    convert.add_argument("--level", choices=LEVELS, default="summary", help="trace level (default: summary)")
    convert.add_argument("--model", help="the model the run used, written on each request and response")
    scorer = commands.add_parser("score", help="report the token and tool fields of run traces")
    scorer.add_argument("traces", nargs="+", help="run trace files (JSON Lines)")
    args = parser.parse_args(argv)
    try:
        if args.command == "convert-opencode":
            text = _read(args.stream) if args.stream else sys.stdin.read()
            for record in convert_opencode(parse_opencode_stream(text), level=args.level, model=args.model):
                sys.stdout.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")
        else:
            for path in args.traces:
                report = {"trace": path, **score(read_trace(_read(path)))}
                sys.stdout.write(json.dumps(report, ensure_ascii=False) + "\n")
    except (OSError, TraceError) as exc:
        sys.stderr.write(f"run_trace: {exc}\n")
        return 1
    return 0


def _read(path: str) -> str:
    with open(path, encoding="utf-8", errors="replace") as fh:
        return fh.read()


if __name__ == "__main__":
    sys.exit(main())
