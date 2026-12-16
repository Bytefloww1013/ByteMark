"""Bundled skill scan runner, NDJSON page bounder, status summaries, and prompt/review renderers."""

from __future__ import annotations

import json
import math
import os
import re
import selectors
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

from bytemark import common

DEFAULT_TIMEOUT_SECONDS = 120
RAW_CAP_BYTES = 64 * 1024 * 1024  # 64 MiB
PAGE_MAX_LINES = 2000
PAGE_MAX_BYTES = 51200  # 50 KiB
LINE_MAX_CHARS = 2000
HEADER_RESERVE_BYTES = 2000
REASON_MAX_LEN = 200
KILL_GRACE_SECONDS = 2.0
MAX_SCAN_LABEL_CHARS = 64
MAX_SCAN_STATUS_LINE_CHARS = 512
MAX_SCAN_STATUS_LINES = 20
MAX_SCAN_STATUS_BLOCK_CHARS = 4096
SCAN_TRUNCATION_MARKER = "... [truncated]"
SINGLE_LINE_RE = re.compile(r"[\r\n]+")

VALID_SEGMENT_RE = common.VALID_SEGMENT_RE
VALID_KIND_RE = re.compile(r"^[a-z][a-z0-9_-]*$")

_EMPTY_RECORDS: dict[str, int] = {
    "emitted": 0,
    "kept": 0,
    "shortened": 0,
    "over_budget": 0,
    "oversize": 0,
    "invalid": 0,
}

is_valid_segment = common.is_valid_segment


def _count_line(kind: str, emitted: int, kept: int) -> str:
    return json.dumps(
        {"kind": "scan-left-out", "of": kind, "emitted": emitted, "kept": kept},
        separators=(",", ":"),
        ensure_ascii=False,
    )


def is_valid_kind(kind: Any, *, line_max: int = LINE_MAX_CHARS) -> bool:
    """Return True when kind is a non-reserved lowercase name whose count line fits one line."""
    if not isinstance(kind, str) or not VALID_KIND_RE.match(kind):
        return False
    if kind.startswith("scan-"):
        return False
    return len(_count_line(kind, 9007199254740991, 9007199254740991)) <= line_max


def sanitize_reason(raw: str, max_len: int = REASON_MAX_LEN) -> str:
    """Reduce stderr or refusal text to one safe line without control chars or angle brackets.

    Splits on the same line breaks as str.splitlines(): U+000A, U+000B, U+000C, U+000D,
    U+001C, U+001D, U+001E, U+0085, U+2028 and U+2029. Strips lines with str.strip(),
    which also strips U+001C..U+001F.
    """
    if not raw:
        return ""
    raw = common.sanitize_utf8(raw)
    first_line = ""
    for line in raw.splitlines():
        stripped = line.strip()
        if stripped:
            first_line = stripped
            break
    if not first_line:
        return ""
    cleaned_chars: list[str] = []
    for ch in first_line:
        code = ord(ch)
        if ch in ("<", ">"):
            continue
        if code < 32 or code == 127:
            cleaned_chars.append(" ")
        else:
            cleaned_chars.append(ch)
    collapsed = " ".join("".join(cleaned_chars).split())
    if len(collapsed) > max_len:
        return collapsed[:max_len]
    return collapsed


def _fair_cap(lengths: Sequence[int], budget: int) -> int | None:
    """Water-filling per-string cap so all strings together fit within budget."""
    sorted_lens = sorted(lengths)
    left = budget
    total = len(sorted_lens)
    for idx, length in enumerate(sorted_lens):
        fair = left // (total - idx)
        if length <= fair:
            left -= length
        else:
            return fair
    return None


def _collect_string_lengths(obj: Any, *, skip_top_kind: bool = True) -> list[int]:
    """Collect lengths of all clippable string values inside a JSON object."""
    lengths: list[int] = []

    def _walk(value: Any, depth: int) -> None:
        if isinstance(value, dict):
            for k, v in value.items():
                if depth == 0 and skip_top_kind and k == "kind":
                    continue
                _walk(v, depth + 1)
        elif isinstance(value, list):
            for item in value:
                _walk(item, depth + 1)
        elif isinstance(value, str):
            lengths.append(len(value))

    _walk(obj, 0)
    return lengths


def _transform_strings(obj: Any, fn: Any, *, skip_top_kind: bool = True) -> Any:
    """Return a copy of obj with every clippable string leaf transformed by fn."""

    def _walk(value: Any, depth: int) -> Any:
        if isinstance(value, dict):
            out: dict[str, Any] = {}
            for k, v in value.items():
                if depth == 0 and skip_top_kind and k == "kind":
                    out[k] = v
                else:
                    out[k] = _walk(v, depth + 1)
            return out
        if isinstance(value, list):
            return [_walk(item, depth + 1) for item in value]
        if isinstance(value, str):
            return fn(value)
        return value

    return _walk(obj, 0)


def _clip_string(value: str, cap: int) -> str:
    if len(value) <= cap:
        return value
    keep = cap
    for _ in range(3):
        cut = len(value) - keep
        note = f" [+{cut} chars cut]"
        new_keep = max(cap - len(note), 0)
        if new_keep == keep:
            break
        keep = new_keep
    cut = len(value) - keep
    return f"{value[:keep]} [+{cut} chars cut]"


def fit_record(raw_line: str, *, line_max: int = LINE_MAX_CHARS) -> tuple[str, str, str]:
    """Validate and fit one raw NDJSON line to at most line_max characters.

    Returns (state, kind, compact_json) where state is kept, clipped, oversize, or invalid.
    """
    try:
        parsed = json.loads(raw_line)
    except json.JSONDecodeError:
        return ("invalid", "", "")  # quiet-ok: invalid scan lines are counted in status.records.invalid

    if not isinstance(parsed, dict):
        return ("invalid", "", "")
    kind = parsed.get("kind")
    if not is_valid_kind(kind, line_max=line_max):
        return ("invalid", "", "")
    assert isinstance(kind, str)

    compact = common.sanitize_utf8(json.dumps(parsed, separators=(",", ":"), ensure_ascii=False))
    if len(compact) <= line_max:
        return ("kept", kind, compact)

    lengths = _collect_string_lengths(parsed, skip_top_kind=True)
    if not lengths:
        return ("oversize", kind, "")

    empty_copy = _transform_strings(parsed, lambda _s: "", skip_top_kind=True)
    overhead = len(common.sanitize_utf8(json.dumps(empty_copy, separators=(",", ":"), ensure_ascii=False)))
    if overhead >= line_max:
        return ("oversize", kind, "")

    cap = _fair_cap(lengths, line_max - overhead)
    if cap is None:
        cap = line_max

    while cap >= 1:
        candidate = _transform_strings(parsed, lambda s, c=cap: _clip_string(s, c), skip_top_kind=True)
        rendered = common.sanitize_utf8(json.dumps(candidate, separators=(",", ":"), ensure_ascii=False))
        if len(rendered) <= line_max:
            return ("clipped", kind, rendered)
        cap //= 2

    return ("oversize", kind, "")


def bound_records(
    raw_file: str | Path,
    *,
    max_lines: int = PAGE_MAX_LINES - 1,
    max_bytes: int = PAGE_MAX_BYTES - HEADER_RESERVE_BYTES,
    line_max: int = LINE_MAX_CHARS,
) -> tuple[list[str], dict[str, int], list[dict[str, Any]]]:
    """Stream raw_file and select a fair, page-bounded set of records across kinds.

    Returns (body_lines, records_counts, kinds_counts).
    """
    order: list[str] = []
    seen: set[str] = set()
    emitted: dict[str, int] = {}
    oversize: dict[str, int] = {}
    buffered: dict[str, list[tuple[str, bool, int]]] = {}
    bytes_buf: dict[str, int] = {}
    invalid = 0

    with open(raw_file, "r", encoding="utf-8", errors="replace") as fh:
        for raw_line in fh:
            line_text = raw_line.rstrip("\r\n")
            state, kind, compact = fit_record(line_text, line_max=line_max)
            if state == "invalid":
                invalid += 1
                continue
            if kind not in seen:
                seen.add(kind)
                order.append(kind)
                emitted[kind] = 0
                oversize[kind] = 0
                buffered[kind] = []
                bytes_buf[kind] = 0
            emitted[kind] += 1
            if state == "oversize":
                oversize[kind] += 1
                continue
            line_bytes = len(compact.encode("utf-8", errors="replace")) + 1
            if len(buffered[kind]) < max_lines and bytes_buf[kind] <= max_bytes:
                buffered[kind].append((compact, state == "clipped", line_bytes))
                bytes_buf[kind] += line_bytes

    rest_cost = len(_count_line("*", 99999999999, 0).encode("utf-8", errors="replace")) + 1
    used_lines = 1
    used_bytes = rest_cost
    take: dict[str, int] = {k: 0 for k in order}
    is_open: dict[str, bool] = {k: True for k in order}
    active = len(order)

    while active > 0:
        for k in order:
            if not is_open[k]:
                continue
            idx = take[k]
            if idx >= len(buffered[k]):
                is_open[k] = False
                active -= 1
                continue
            _compact, _was_cut, cost = buffered[k][idx]
            extra_lines = 1
            if idx == 0:
                cost += len(_count_line(k, emitted[k], emitted[k]).encode("utf-8", errors="replace")) + 1
                extra_lines = 2
            if used_lines + extra_lines > max_lines or used_bytes + cost > max_bytes:
                is_open[k] = False
                active -= 1
                continue
            take[k] = idx + 1
            used_lines += extra_lines
            used_bytes += cost

    body_lines: list[str] = []
    kinds_summary: list[dict[str, Any]] = []
    total_emitted = 0
    total_kept = 0
    total_shortened = 0
    total_oversize = 0
    rest_kinds = 0
    rest_emitted = 0

    for k in order:
        k_emitted = emitted[k]
        k_kept = take[k]
        k_oversize = oversize[k]
        k_shortened = 0
        for compact, was_cut, _cost in buffered[k][:k_kept]:
            body_lines.append(compact)
            if was_cut:
                k_shortened += 1
        if 0 < k_kept < k_emitted:
            body_lines.append(_count_line(k, k_emitted, k_kept))
        if k_kept == 0 and k_emitted > 0:
            rest_kinds += 1
            rest_emitted += k_emitted

        total_emitted += k_emitted
        total_kept += k_kept
        total_shortened += k_shortened
        total_oversize += k_oversize
        kinds_summary.append({"kind": k, "emitted": k_emitted, "kept": k_kept})

    if rest_kinds > 0:
        body_lines.append(_count_line("*", rest_emitted, 0))

    total_over_budget = total_emitted - total_kept - total_oversize
    records_counts = {
        "emitted": total_emitted,
        "kept": total_kept,
        "shortened": total_shortened,
        "over_budget": total_over_budget,
        "oversize": total_oversize,
        "invalid": invalid,
    }
    return body_lines, records_counts, kinds_summary


def _extract_fallback_reason(body_lines: Sequence[str]) -> str:
    """Extract a sanitized fallback reason when a scan emitted a base_fallback record."""
    for line in body_lines:
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue  # quiet-ok: body_lines are already validated JSON; guard direct callers
        if isinstance(obj, dict) and obj.get("kind") == "base_fallback":
            raw_reason = str(obj.get("reason") or "")
            if raw_reason:
                return sanitize_reason(raw_reason)
            scanned_range = str(obj.get("range") or "HEAD~1..HEAD")
            return sanitize_reason(f"Base ref did not resolve; scanned {scanned_range} instead.")
    return ""


def derive_grade(status: Mapping[str, Any]) -> str:
    """Derive complete, partial, or failed from outcome, reason, and records (never stored in status.json)."""
    outcome = str(status.get("outcome") or "failed")
    reason = sanitize_reason(str(status.get("reason") or ""))
    rec = status.get("records") or {}
    kept = int(rec.get("kept") or 0)
    shortened = int(rec.get("shortened") or 0)
    over_budget = int(rec.get("over_budget") or 0)
    oversize = int(rec.get("oversize") or 0)
    invalid = int(rec.get("invalid") or 0)

    if (
        outcome == "ok"
        and not reason
        and shortened == 0
        and over_budget == 0
        and oversize == 0
        and invalid == 0
    ):
        return "complete"
    if outcome != "ok" and kept == 0:
        return "failed"
    return "partial"


def summarize_status(status: Mapping[str, Any]) -> dict[str, Any]:
    """Return the fixed-shape status summary without kinds for step outputs (review-final F1)."""
    rec = status.get("records") or {}
    return {
        "skill": str(status.get("skill") or ""),
        "scan": str(status.get("scan") or ""),
        "outcome": str(status.get("outcome") or "failed"),
        "exit_code": int(status.get("exit_code") or 0),
        "seconds": int(status.get("seconds") or 0),
        "reason": str(status.get("reason") or ""),
        "records": {
            "emitted": int(rec.get("emitted") or 0),
            "kept": int(rec.get("kept") or 0),
            "shortened": int(rec.get("shortened") or 0),
            "over_budget": int(rec.get("over_budget") or 0),
            "oversize": int(rec.get("oversize") or 0),
            "invalid": int(rec.get("invalid") or 0),
        },
    }


def minimal_scan_env(source: Mapping[str, str] | None = None) -> dict[str, str]:
    """Build a token-free minimal environment for running bundled scans (I6)."""
    env_src = os.environ if source is None else source
    out: dict[str, str] = {
        "PATH": env_src.get("PATH") or os.defpath,
        "LC_ALL": "C.UTF-8",
    }
    home = env_src.get("HOME")
    if home:
        out["HOME"] = home
    tmpdir = env_src.get("TMPDIR") or env_src.get("RUNNER_TEMP")
    if tmpdir:
        out["TMPDIR"] = tmpdir
    return out


def _default_timeout_seconds() -> float:
    return float(DEFAULT_TIMEOUT_SECONDS)


def normalize_timeout_seconds(value: Any, *, raw_label: str | None = None) -> float:
    """Return a finite positive timeout in seconds, or warn and fall back to DEFAULT_TIMEOUT_SECONDS."""
    default = _default_timeout_seconds()
    label = f"'{raw_label}'" if raw_label is not None else repr(value)
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        common.warn(
            f"Invalid SCAN_TIMEOUT_SECONDS {label}. Expected a finite positive number. Using default {default:g}s."
        )
        return default
    val = float(value)
    if not math.isfinite(val) or val <= 0:
        common.warn(
            f"Invalid SCAN_TIMEOUT_SECONDS {label}. Expected a finite positive number. Using default {default:g}s."
        )
        return default
    return val


def parse_timeout_seconds(env: Mapping[str, str] | None = None) -> float:
    """Parse SCAN_TIMEOUT_SECONDS at the boundary; warn and use DEFAULT_TIMEOUT_SECONDS when invalid."""
    default = _default_timeout_seconds()
    raw = common.env_str(env, "SCAN_TIMEOUT_SECONDS", "")
    if not raw:
        return default
    try:
        parsed = float(raw)
    except ValueError:
        common.warn(
            f"Invalid SCAN_TIMEOUT_SECONDS '{raw}'. Expected a finite positive number. Using default {default:g}s."
        )
        return default
    return normalize_timeout_seconds(parsed, raw_label=raw)


def _kill_process_group(proc: subprocess.Popen[bytes], grace: float = KILL_GRACE_SECONDS) -> None:
    """Terminate a scan's entire process group, escalating to SIGKILL if needed."""
    common.terminate_process_group(proc, grace=grace, label="Scan")


def _execute_scan_process(
    cmd: list[str],
    repo_root: str,
    scan_env: Mapping[str, str],
    raw_path: Path,
    stderr_path: Path,
    timeout_seconds: float,
    raw_cap_bytes: int,
) -> tuple[str, int, int]:
    """Execute one scan command with timeout and raw byte cap, returning (outcome, exit_code, seconds)."""
    start = time.monotonic()
    timed_out = False
    overflowed = False

    with open(raw_path, "wb") as raw_fh, open(stderr_path, "wb") as err_fh:
        try:
            proc = subprocess.Popen(
                cmd,
                cwd=repo_root,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=err_fh,
                env=dict(scan_env),
                start_new_session=True,
            )
        except OSError as exc:
            err_fh.write(f"{exc}\n".encode("utf-8", errors="replace"))
            elapsed = max(0, int(time.monotonic() - start))
            return ("not-run", 127, elapsed)

        assert proc.stdout is not None
        stdout_fd = proc.stdout.fileno()
        effective_timeout = normalize_timeout_seconds(timeout_seconds)
        deadline = start + effective_timeout
        bytes_written = 0

        sel = selectors.DefaultSelector()
        sel.register(stdout_fd, selectors.EVENT_READ)
        try:
            while True:
                wait_for = deadline - time.monotonic()
                if wait_for <= 0:
                    timed_out = True
                    _kill_process_group(proc)
                    break

                events = sel.select(timeout=wait_for)
                if not events:
                    timed_out = True
                    _kill_process_group(proc)
                    break

                chunk = os.read(stdout_fd, 65536)
                if not chunk:
                    break
                if bytes_written + len(chunk) > raw_cap_bytes:
                    allowed = raw_cap_bytes - bytes_written
                    if allowed > 0:
                        raw_fh.write(chunk[:allowed])
                    overflowed = True
                    _kill_process_group(proc)
                    break
                raw_fh.write(chunk)
                bytes_written += len(chunk)
        finally:
            sel.close()
            try:
                proc.stdout.close()
            except OSError:
                pass  # quiet-ok: stdout pipe already closed after child exit

        if not timed_out and not overflowed:
            remaining = max(0.0, deadline - time.monotonic())
            try:
                proc.wait(timeout=remaining)
            except subprocess.TimeoutExpired:  # quiet-ok: recorded as timeout outcome in status.json
                timed_out = True
                _kill_process_group(proc)

    elapsed = max(0, int(time.monotonic() - start))
    if timed_out:
        return ("timeout", 124, elapsed)
    if overflowed:
        return ("overflow", 153, elapsed)

    rc = proc.returncode if proc.returncode is not None else 1
    if rc < 0:
        rc = 128 + (-rc)
    if rc == 0:
        return ("ok", 0, elapsed)
    if rc in (124, 137):
        return ("timeout", rc, elapsed)
    if rc == 153:
        return ("overflow", rc, elapsed)
    return ("failed", rc, elapsed)


def _publish_temp_dir(tmp_dir: Path, target_dir: Path) -> None:
    """Publish a finished temp directory into target_dir via atomic rename."""
    if not target_dir.exists():
        os.rename(tmp_dir, target_dir)
        return
    old_dir = target_dir.parent / f".{target_dir.name}.old-{os.getpid()}-{time.time_ns()}"
    os.rename(target_dir, old_dir)
    try:
        os.rename(tmp_dir, target_dir)
    finally:
        shutil.rmtree(old_dir, ignore_errors=True)


def _read_cached_status(target_dir: Path, head_sha: str, base_ref: str = "") -> dict[str, Any] | None:
    if not head_sha:
        return None
    status_path = target_dir / "status.json"
    result_path = target_dir / "result.ndjson"
    if not (status_path.is_file() and result_path.is_file()):
        return None
    try:
        cached = common.read_json_file(status_path)
    except (OSError, json.JSONDecodeError) as exc:
        common.warn(f"Ignoring unreadable cached scan status '{status_path}': {exc}")
        return None
    if (
        isinstance(cached, dict)
        and cached.get("head_sha") == head_sha
        and (not base_ref or cached.get("base") == base_ref)
    ):
        return cached
    return None


def _write_result_file(
    result_path: Path,
    status: Mapping[str, Any],
    body_lines: Sequence[str],
) -> None:
    grade = derive_grade(status)
    header = {
        "kind": "scan-result",
        "skill": status["skill"],
        "scan": status["scan"],
        "grade": grade,
        "outcome": status["outcome"],
        "records": status["records"],
    }
    header_line = common.sanitize_utf8(json.dumps(header, separators=(",", ":"), ensure_ascii=False))
    with open(result_path, "w", encoding="utf-8", errors="replace") as fh:
        fh.write(header_line)
        fh.write("\n")
        for line in body_lines:
            fh.write(line)
            fh.write("\n")


def run_scan(
    scan_file: str | Path,
    repo_root: str | Path,
    base_ref: str,
    head_sha: str,
    scans_dir: str | Path,
    *,
    skill: str | None = None,
    scan_id: str | None = None,
    timeout_seconds: float = DEFAULT_TIMEOUT_SECONDS,
    raw_cap_bytes: int = RAW_CAP_BYTES,
    env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Run one scan with isolation, timeout, cap, bounding, and atomic publication.

    Idempotent when status.json already exists for the same head_sha. Never raises on scan failure.
    """
    scan_path = Path(scan_file)
    resolved_scan_id = scan_id if scan_id is not None else scan_path.stem
    resolved_skill = skill if skill is not None else scan_path.parent.parent.name

    if not is_valid_segment(resolved_skill) or not is_valid_segment(resolved_scan_id):
        raise ValueError(f"Invalid scan identifier '{resolved_skill}/{resolved_scan_id}'.")

    skill_out_dir = Path(scans_dir) / resolved_skill
    skill_out_dir.mkdir(parents=True, exist_ok=True)
    target_dir = skill_out_dir / resolved_scan_id

    cached = _read_cached_status(target_dir, head_sha, base_ref)
    if cached is not None:
        return cached

    tmp_dir = Path(tempfile.mkdtemp(prefix=f".{resolved_scan_id}.tmp-", dir=str(skill_out_dir)))
    try:
        raw_path = tmp_dir / "raw.ndjson"
        stderr_path = tmp_dir / "stderr.log"
        result_path = tmp_dir / "result.ndjson"
        status_path = tmp_dir / "status.json"

        if not scan_path.is_file() or scan_path.is_symlink():
            reason = sanitize_reason(f"Scan file '{scan_path.name}' is missing or a symlink.")
            stderr_path.write_text(f"{reason}\n", encoding="utf-8", errors="replace")
            status = {
                "version": 1,
                "skill": resolved_skill,
                "scan": resolved_scan_id,
                "head_sha": head_sha,
                "base": base_ref,
                "outcome": "not-run",
                "exit_code": 0,
                "seconds": 0,
                "reason": reason,
                "records": dict(_EMPTY_RECORDS),
                "kinds": [],
            }
            _write_result_file(result_path, status, [])
            common.write_json_file(status_path, status, compact=True)
            _publish_temp_dir(tmp_dir, target_dir)
            return status

        scan_abs = os.path.abspath(str(scan_path))
        if scan_abs.endswith(".py"):
            cmd = [sys.executable, "-I", scan_abs, "--repo", ".", "--base", base_ref]
        else:
            cmd = [scan_abs, "--repo", ".", "--base", base_ref]

        scan_env = minimal_scan_env(env)
        outcome, exit_code, elapsed = _execute_scan_process(
            cmd,
            str(repo_root),
            scan_env,
            raw_path,
            stderr_path,
            timeout_seconds=timeout_seconds,
            raw_cap_bytes=raw_cap_bytes,
        )

        body_lines, records_counts, kinds_summary = bound_records(raw_path)
        try:
            raw_path.unlink(missing_ok=True)
        except OSError as exc:
            common.warn(f"Could not remove temporary raw scan file '{raw_path}': {exc}")

        fallback_reason = _extract_fallback_reason(body_lines)
        reason = ""
        if outcome != "ok":
            stderr_text = stderr_path.read_text(encoding="utf-8", errors="replace") if stderr_path.is_file() else ""
            reason = sanitize_reason(stderr_text) or fallback_reason
        else:
            reason = fallback_reason

        status = {
            "version": 1,
            "skill": resolved_skill,
            "scan": resolved_scan_id,
            "head_sha": head_sha,
            "base": base_ref,
            "outcome": outcome,
            "exit_code": exit_code,
            "seconds": elapsed,
            "reason": reason,
            "records": records_counts,
            "kinds": kinds_summary,
        }
        _write_result_file(result_path, status, body_lines)
        common.write_json_file(status_path, status, compact=True)
        _publish_temp_dir(tmp_dir, target_dir)
        return status
    except Exception:
        shutil.rmtree(tmp_dir, ignore_errors=True)
        raise


def publish_scans(
    statuses: Sequence[Mapping[str, Any]],
    scans_dir: str | Path,
    skills_root: str | Path,
) -> list[str]:
    """Copy each scan's result.ndjson into <skills_root>/<skill>/scan-results/<scan>.ndjson."""
    published: list[str] = []
    for st in statuses:
        skill = str(st.get("skill") or "")
        scan_id = str(st.get("scan") or "")
        if not is_valid_segment(skill) or not is_valid_segment(scan_id):
            continue
        src = Path(scans_dir) / skill / scan_id / "result.ndjson"
        if not src.is_file():
            common.warn(f"Scan result file missing for '{skill}/{scan_id}'; cannot publish.")
            continue
        dest_dir = Path(skills_root) / skill / "scan-results"
        dest_dir.mkdir(parents=True, exist_ok=True)
        dest = dest_dir / f"{scan_id}.ndjson"
        shutil.copyfile(src, dest)
        published.append(str(dest))
    return published


def _notice_ignored_caller_scans(
    action_path: str | Path,
    extra_skills_dir: str = "",
    skills_root: str = "",
) -> list[str]:
    """Find caller-owned skills containing a scans/ directory, never execute them, and emit one notice (I7)."""
    ignored: set[str] = set()
    bundled_skills_dir = Path(action_path) / "skills"

    if extra_skills_dir and os.path.isdir(extra_skills_dir):
        for entry in sorted(os.listdir(extra_skills_dir)):
            entry_path = Path(extra_skills_dir) / entry
            if entry_path.is_dir() and (entry_path / "scans").is_dir():
                ignored.add(entry)

    if skills_root and os.path.isdir(skills_root):
        for entry in sorted(os.listdir(skills_root)):
            entry_path = Path(skills_root) / entry
            if not entry_path.is_dir():
                continue
            if (entry_path / "scans").is_dir() and not (bundled_skills_dir / entry).is_dir():
                ignored.add(entry)

    names = sorted(ignored)
    if names:
        joined = ", ".join(names)
        common.notice(f"Ignored caller-owned scans/ directories (bundled scans only): {joined}.")
    return names


def discover_bundled_scans(action_path: str | Path, skills: Sequence[str]) -> list[tuple[str, str, Path]]:
    """Return sorted (skill, scan_id, path) tuples for routed bundled skills only (I7)."""
    found: list[tuple[str, str, Path]] = []
    seen_skills: set[str] = set()
    for skill in skills:
        if not skill or skill in seen_skills or not is_valid_segment(skill):
            continue
        seen_skills.add(skill)
        scans_folder = Path(action_path) / "skills" / skill / "scans"
        if not scans_folder.is_dir():
            continue
        for py_file in sorted(scans_folder.glob("*.py")):
            if py_file.name.startswith("_"):
                continue
            scan_id = py_file.stem
            if is_valid_segment(scan_id):
                found.append((skill, scan_id, py_file))
    return found


def run_scans(
    route_file: str | Path,
    action_path: str | Path,
    repo_root: str | Path,
    skills_root: str | Path,
    *,
    extra_skills_dir: str = "",
    timeout_seconds: float = DEFAULT_TIMEOUT_SECONDS,
    raw_cap_bytes: int = RAW_CAP_BYTES,
    env: Mapping[str, str] | None = None,
) -> list[dict[str, Any]]:
    """Run all bundled scans for routed skills, publish results, and return fixed-shape summaries."""
    route = common.read_json_file(route_file)
    skills = [str(s) for s in (route.get("skills") or []) if s]
    base_ref = str(route.get("base_ref") or "main")
    head_sha = str(route.get("head_sha") or "")
    scans_dir = str(route.get("scans_dir") or "")
    if not scans_dir:
        source = os.environ if env is None else env
        base_tmp = common.env_str(source, "RUNNER_TEMP") or tempfile.gettempdir()
        os.makedirs(base_tmp, exist_ok=True)
        scans_dir = tempfile.mkdtemp(prefix="bytemark-scans.", dir=base_tmp)

    _notice_ignored_caller_scans(action_path, extra_skills_dir=extra_skills_dir, skills_root=str(skills_root))

    effective_base = base_ref if base_ref.startswith("origin/") else f"origin/{base_ref}"
    full_statuses: list[dict[str, Any]] = []
    for skill, scan_id, scan_path in discover_bundled_scans(action_path, skills):
        st = run_scan(
            scan_path,
            repo_root,
            effective_base,
            head_sha,
            scans_dir,
            skill=skill,
            scan_id=scan_id,
            timeout_seconds=timeout_seconds,
            raw_cap_bytes=raw_cap_bytes,
            env=env,
        )
        full_statuses.append(st)

    if full_statuses and skills_root:
        publish_scans(full_statuses, scans_dir, skills_root)

    return [summarize_status(st) for st in full_statuses]


def parse_statuses_json(raw: str) -> list[dict[str, Any]]:
    """Parse SCAN_STATUSES JSON string safely into a list of status summary dicts."""
    if not raw or not raw.strip():
        return []
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as exc:
        common.warn(f"Could not parse SCAN_STATUSES JSON: {exc}")
        return []
    if not isinstance(parsed, list):
        common.warn("SCAN_STATUSES JSON was not a list; ignoring.")
        return []
    return [item for item in parsed if isinstance(item, dict)]


def format_status_detail(status: Mapping[str, Any]) -> str:
    """Format one human-readable status sentence from a status summary (no model text)."""
    grade = derive_grade(status)
    outcome = str(status.get("outcome") or "failed")
    exit_code = int(status.get("exit_code") or 0)
    seconds = int(status.get("seconds") or 0)
    reason = sanitize_reason(str(status.get("reason") or ""))
    rec = status.get("records") or {}
    emitted = int(rec.get("emitted") or 0)
    kept = int(rec.get("kept") or 0)
    shortened = int(rec.get("shortened") or 0)
    over_budget = int(rec.get("over_budget") or 0)
    oversize = int(rec.get("oversize") or 0)
    invalid = int(rec.get("invalid") or 0)

    if grade == "complete":
        return "complete."

    parts: list[str] = [f"{grade}."]
    if outcome == "timeout":
        parts.append(f"Timed out after {seconds}s.")
    elif outcome == "overflow":
        parts.append("Raw output exceeded 64 MiB cap.")
    elif outcome == "not-run":
        parts.append("Not run.")
    elif outcome != "ok":
        parts.append(f"Exit code {exit_code}.")

    if grade == "partial":
        if emitted > 0 and (
            kept < emitted or shortened > 0 or over_budget > 0 or oversize > 0 or invalid > 0 or outcome != "ok"
        ):
            parts.append(f"Kept {kept:,} of {emitted:,} records.")
        if over_budget > 0:
            parts.append(f"{over_budget:,} did not fit one page.")
        if oversize > 0:
            parts.append(f"Oversize records dropped: {oversize:,}.")
        if invalid > 0:
            parts.append(f"Invalid lines dropped: {invalid:,}.")
        if shortened > 0:
            parts.append(f"Shortened values: {shortened:,}.")

    if reason:
        parts.append(f"`{reason}`")

    return " ".join(parts)


def render_scan_prompt(
    statuses: Sequence[Mapping[str, Any]],
    skills_dir: str,
    phase: str | None = "done",
) -> str:
    """Render the prompt's precomputed scan section from step outputs only (I4)."""
    phase_incomplete = phase is not None and phase != "done"
    if not statuses and not phase_incomplete:
        return ""

    lines: list[str] = ["## Scan results (ByteMark ran these before you started)"]
    for st in statuses:
        skill = str(st.get("skill") or "")
        scan_id = str(st.get("scan") or "")
        detail = format_status_detail(st)
        result_path = f"{skills_dir}/{skill}/scan-results/{scan_id}.ndjson"
        lines.append(f"- {skill}/{scan_id}: {detail} Read {result_path}")
    if phase_incomplete:
        lines.append("- The scan phase did not finish.")
    lines.append("Each file holds one JSON object per line and fits one read call. Line 1 is the ByteMark header.")
    lines.append("The scans are not in your skill directories. Do not look for scan scripts.")
    return "\n".join(lines) + "\n"


def _bound_scan_text(value: Any, max_chars: int) -> str:
    """Reduce a scan label or rendered status line to bounded single-line valid UTF-8 text."""
    text = common.sanitize_utf8("" if value is None else str(value))
    if "\n" in text or "\r" in text:
        text = SINGLE_LINE_RE.sub(" ", text)
    if len(text) <= max_chars:
        return text
    if max_chars <= 0:
        return ""
    if max_chars <= len(SCAN_TRUNCATION_MARKER):
        return SCAN_TRUNCATION_MARKER[:max_chars]
    return f"{text[: max_chars - len(SCAN_TRUNCATION_MARKER)]}{SCAN_TRUNCATION_MARKER}"


def render_scan_status(
    statuses: Sequence[Mapping[str, Any]],
    phase: str | None = "done",
) -> tuple[str, str]:
    """Render the review's Scans table row and status block from step outputs only (I4).

    Returns (table_row, status_block). Either or both may be empty when no scans ran cleanly.
    """
    phase_incomplete = phase is not None and phase != "done"
    if not statuses and not phase_incomplete:
        return ("", "")

    complete = 0
    partial = 0
    failed = 0
    non_complete_lines: list[str] = []

    for st in statuses:
        grade = derive_grade(st)
        if grade == "complete":
            complete += 1
        elif grade == "partial":
            partial += 1
            skill_lbl = _bound_scan_text(st.get("skill", ""), MAX_SCAN_LABEL_CHARS)
            scan_lbl = _bound_scan_text(st.get("scan", ""), MAX_SCAN_LABEL_CHARS)
            line = _bound_scan_text(
                f"- `{skill_lbl}/{scan_lbl}`: {format_status_detail(st)}",
                MAX_SCAN_STATUS_LINE_CHARS,
            )
            non_complete_lines.append(line)
        else:
            failed += 1
            skill_lbl = _bound_scan_text(st.get("skill", ""), MAX_SCAN_LABEL_CHARS)
            scan_lbl = _bound_scan_text(st.get("scan", ""), MAX_SCAN_LABEL_CHARS)
            line = _bound_scan_text(
                f"- `{skill_lbl}/{scan_lbl}`: {format_status_detail(st)}",
                MAX_SCAN_STATUS_LINE_CHARS,
            )
            non_complete_lines.append(line)

    counts: list[str] = []
    if complete:
        counts.append(f"{complete} complete")
    if partial:
        counts.append(f"{partial} partial")
    if failed:
        counts.append(f"{failed} failed")

    if counts and phase_incomplete:
        row_value = f"{', '.join(counts)}; scan phase did not finish"
    elif counts:
        row_value = ", ".join(counts)
    else:
        row_value = "scan phase did not finish"

    table_row = f"| **Scans** | {row_value} |\n"

    status_block = ""
    if non_complete_lines or phase_incomplete:
        header = "\n**Scan status** (recorded by ByteMark before the model ran):\n"
        phase_line = "- The scan phase did not finish."
        used_chars = len(header) + 1  # trailing newline
        if phase_incomplete:
            used_chars += len(phase_line) + 1

        kept_lines: list[str] = []
        total_entries = len(non_complete_lines)
        for idx, line in enumerate(non_complete_lines):
            if len(kept_lines) >= MAX_SCAN_STATUS_LINES:
                break
            remaining_after = total_entries - (idx + 1)
            omitted_reserve = (
                len(f"- +{remaining_after} more scan status entries.") + 1 if remaining_after > 0 else 0
            )
            line_cost = len(line) + (1 if kept_lines else 0)
            if used_chars + line_cost + omitted_reserve > MAX_SCAN_STATUS_BLOCK_CHARS:
                break
            kept_lines.append(line)
            used_chars += line_cost

        omitted = total_entries - len(kept_lines)
        if omitted > 0:
            kept_lines.append(f"- +{omitted} more scan status entries.")
        if phase_incomplete:
            kept_lines.append(phase_line)

        status_block = header + "\n".join(kept_lines) + "\n"

    return (table_row, status_block)


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for the scans step. Always exits 0 (I5)."""
    source = os.environ if env is None else env
    route_file = common.env_str(source, "ROUTE_FILE")
    action_path = common.env_str(source, "ACTION_PATH")
    repo_root = common.env_str(source, "REPO_ROOT", ".")
    isolated_home = common.env_str(source, "ISOLATED_HOME")
    extra_skills_dir = common.env_str(source, "EXTRA_SKILLS_DIR")

    if not route_file:
        common.warn("ROUTE_FILE is required for the scans step.")
        common.set_output("statuses", "[]", env=source)
        common.set_output("phase", "failed", env=source)
        return 0
    if not action_path:
        common.warn("ACTION_PATH is required for the scans step.")
        common.set_output("statuses", "[]", env=source)
        common.set_output("phase", "failed", env=source)
        return 0
    if not os.path.isdir(action_path):
        common.warn(f"ACTION_PATH '{action_path}' does not exist for the scans step.")
        common.set_output("statuses", "[]", env=source)
        common.set_output("phase", "failed", env=source)
        return 0

    timeout_seconds = parse_timeout_seconds(source)

    skills_root = os.path.join(isolated_home, ".config", "opencode", "skills") if isolated_home else ""

    try:
        summaries = run_scans(
            route_file,
            action_path,
            repo_root,
            skills_root,
            extra_skills_dir=extra_skills_dir,
            timeout_seconds=timeout_seconds,
            env=source,
        )
        statuses_json = json.dumps(summaries, separators=(",", ":"), ensure_ascii=False)
        common.set_output("statuses", statuses_json, env=source)
        common.set_output("phase", "done", env=source)
    except Exception as exc:
        common.warn(f"Scan step did not finish cleanly: {exc}")
        common.set_output("statuses", "[]", env=source)
        common.set_output("phase", "failed", env=source)

    return 0
