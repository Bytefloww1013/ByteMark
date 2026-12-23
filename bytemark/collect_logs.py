"""Collect and redact OpenCode run logs for GitHub Actions artifact upload."""

from __future__ import annotations

import base64
import fnmatch
import json
import os
import re
import secrets
import stat
import tempfile
import urllib.parse
from collections.abc import Callable, Mapping
from pathlib import Path

from bytemark import common, token_shapes

LOG_FILENAME_PATTERNS: tuple[str, ...] = (
    "attempt-*.raw",
    "attempt-*.err",
    "attempts.jsonl",
    "validate-*.err",
    "result.json",
    "attempt-summary.md",
    "harness.err",
    "harness.out",
)
# While the harness runs, it writes each of its logs to `<name>.raw`, unredacted. A finished run replaces that
# file with the redacted `<name>`, so a raw file is what a cancelled or killed run left.
RAW_LOG_SUFFIX = ".raw"
RAW_HARNESS_LOGS: dict[str, str] = {name + RAW_LOG_SUFFIX: name for name in ("harness.err", "harness.out")}
OUTPUT_LOG_FILENAMES: tuple[str, ...] = (
    "review-body.md",
    "telemetry.jsonl",
)
ARTIFACT_UNSAFE_RE = re.compile(r"[^A-Za-z0-9._-]+")
MIN_SECRET_VALUE_LEN = 8
MAX_LOG_FILE_BYTES = 20 * 1024 * 1024
MAX_ARTIFACT_NAME_LEN = 120
MAX_JOB_SEGMENT_LEN = 40
UNSETTLED_END_MARKER = "[bytemark: incomplete end of log removed]\n"
# What ends the scan for key text in `token_shapes`, and the runs that can extend it. Both may keep a key open
# for longer than that scan does, never for less.
_KEY_STOP_RE = re.compile(r"-----BEGIN |-----END |(?<![A-Za-z0-9+/=\\])bytemark-review:")
_KEY_RUN_RE = re.compile(rf"[A-Za-z0-9+/=\\]{{{token_shapes._SHORT},}}")
TELEMETRY_TRUNCATION_MARKER = '{"bytemark_log_truncated": true}\n'


def is_allowed_log_filename(name: str) -> bool:
    """Return True when name matches one of the allowlisted OpenCode log files."""
    if not name or "/" in name or "\\" in name or name in (".", ".."):
        return False
    return any(fnmatch.fnmatchcase(name, pattern) for pattern in LOG_FILENAME_PATTERNS)


def sanitize_artifact_segment(raw: str, *, max_len: int = MAX_ARTIFACT_NAME_LEN) -> str:
    """Replace characters unsafe for artifact names with hyphens and bound length."""
    cleaned = ARTIFACT_UNSAFE_RE.sub("-", raw).strip("-._")
    if len(cleaned) > max_len:
        cleaned = cleaned[:max_len].rstrip("-._")
    return cleaned


def _resolve_pr_number(env: Mapping[str, str]) -> str:
    raw_pr = common.env_str(env, "PR_NUMBER", "")
    if raw_pr:
        seg = sanitize_artifact_segment(raw_pr, max_len=16)
        if seg:
            return seg
    route_file = common.env_str(env, "ROUTE_FILE", "")
    if route_file and os.path.isfile(route_file):
        try:
            data = common.read_json_file(route_file)
        except (OSError, json.JSONDecodeError) as exc:
            common.warn(f"Could not read route file '{route_file}' for log artifact name: {exc}")
            return "0"
        if isinstance(data, dict) and data.get("pr_number") is not None:
            seg = sanitize_artifact_segment(str(data["pr_number"]), max_len=16)
            if seg:
                return seg
    return "0"


def build_artifact_name(env: Mapping[str, str] | None = None, *, suffix_hex: str | None = None) -> str:
    """Compute a sanitized GitHub Actions artifact name for collected OpenCode logs."""
    source = os.environ if env is None else env
    custom_name = common.env_str(source, "LOG_ARTIFACT_NAME", "")
    if custom_name:
        sanitized = sanitize_artifact_segment(custom_name, max_len=MAX_ARTIFACT_NAME_LEN)
        if sanitized:
            return sanitized

    pr_num = _resolve_pr_number(source)
    job_seg = sanitize_artifact_segment(common.env_str(source, "GITHUB_JOB", "job"), max_len=MAX_JOB_SEGMENT_LEN)
    if not job_seg:
        job_seg = "job"
    attempt_seg = sanitize_artifact_segment(common.env_str(source, "GITHUB_RUN_ATTEMPT", "1"), max_len=12)
    if not attempt_seg:
        attempt_seg = "1"
    rand_hex = suffix_hex if suffix_hex is not None else secrets.token_hex(3)
    rand_seg = sanitize_artifact_segment(rand_hex, max_len=12) or secrets.token_hex(3)
    return f"bytemark-logs-pr{pr_num}-{job_seg}-a{attempt_seg}-{rand_seg}"


def _secret_values_for_redaction(env: Mapping[str, str]) -> list[str]:
    """Return unique secret values (len >= 8) sorted longest-first for safe replacement."""
    values: set[str] = set()
    for name in common.secret_env_var_names(env):
        val = env.get(name, "")
        if isinstance(val, str) and len(val) >= MIN_SECRET_VALUE_LEN:
            values.add(val)
    return sorted(values, key=len, reverse=True)


def _newlines(text: str) -> str:
    """Turn each line end into `\\n`, as Python's text mode does."""
    return text.replace("\r\n", "\n").replace("\r", "\n")


def _encoded_forms(value: str) -> set[str]:
    """Return the forms a secret value can take in a log: raw, JSON-escaped, URL-encoded and base64."""
    # A log is read with `\n` line ends, so a value with other line ends must match in that form too.
    stripped = _newlines(value).strip()
    forms = {value}
    json_form = json.dumps(value)[1:-1]
    forms.add(json_form)
    forms.add(json_form.replace("/", "\\/"))
    forms.add(urllib.parse.quote(value, safe=""))
    forms.add(urllib.parse.quote_plus(value))
    raw = value.encode("utf-8")
    for offset in range(3):
        # The value can start at any byte offset in a base64 stream. Keep only the characters whose
        # 6 bits come wholly from the value: index ceil(8*offset/6) up to floor(8*(offset+len)/6).
        encoded = base64.b64encode(b"\0" * offset + raw).decode("ascii")
        start = -(-8 * offset // 6)
        end = (8 * (offset + len(raw))) // 6
        forms.add(encoded[start:end])
    for line in value.splitlines():
        if len(line.strip()) >= MIN_SECRET_VALUE_LEN:
            forms.add(line.strip())
    forms = {form for form in forms if len(form) >= MIN_SECRET_VALUE_LEN}
    # Kept at any length: the blank lines around a value can reach the log before the rest of it.
    return forms | {stripped} if stripped else forms


def _all_forms(env: Mapping[str, str]) -> list[str]:
    """Return every form of every secret value in `env`, longest first."""
    forms = {form for value in _secret_values_for_redaction(env) for form in _encoded_forms(value)}
    return sorted(forms, key=len, reverse=True)


def _redact_forms(text: str, forms: list[str]) -> str:
    for form in forms:
        if form in text:
            text = text.replace(form, "***")
    return text


def redact_text(text: str, env: Mapping[str, str] | None = None) -> str:
    """Replace secret env var values (raw and encoded forms), then secrets in a known token shape, with `***`."""
    source = os.environ if env is None else env
    return token_shapes.redact(_redact_forms(text, _all_forms(source)), "***", log=True)


def _scan_key(text: str, start: int, limit: int) -> tuple[int | None, int]:
    """Look from `start` for the end of a private key whose text must start before `limit`.

    Returns where the key is over, or None when more text can still belong to it, and the new limit.
    """
    stop = _KEY_STOP_RE.search(text, start)
    end = stop.start() if stop else len(text)
    for run in _KEY_RUN_RE.finditer(text, start, end):
        if run.start() >= limit:
            return limit, limit
        limit = run.end() + token_shapes._REACH
    if limit <= end:
        return limit, limit
    if stop is None:
        return None, limit
    # The key needs its END label. Any other stop is not part of it.
    return (stop.end() if stop[0] == "-----END " else stop.start()), limit


class LogRedactor:
    """Redact a log that arrives in pieces as `redact_text` redacts the whole text.

    `feed` returns only text that no later text can change. It holds back an unfinished line, the first lines
    of a secret value that holds a line break, and a private key that can go on. Blank first lines of a value
    are not held back, so the result can differ from the whole text in white space around a `***`.
    """

    def __init__(self, env: Mapping[str, str]) -> None:
        self._forms = _all_forms(env)
        self._multiline = [form for form in self._forms if "\n" in form]
        # Longest first. The rest of a value after blank lines alone is redacted by its stripped form.
        self._first_lines = sorted(
            {
                form[: end.end()]
                for form in self._multiline
                for end in re.finditer("\n", form)
                if end.end() < len(form) and form[: end.end()].strip()
            },
            key=len,
            reverse=True,
        )
        self._line: list[str] = []  # pieces of the unfinished line
        self._lines = ""  # whole lines that can be the start of a value
        self._key: list[str] = []  # text from an open private key on, with the values redacted
        self._key_room = 0  # how many more characters can pass before the open key is over

    def feed(self, text: str) -> str:
        """Take the next piece of the log and return the redacted text that is now final."""
        end = text.rfind("\n") + 1
        if not end:
            self._line.append(text)
            return ""
        lines = "".join([self._lines, *self._line, text[:end]])
        self._line = [text[end:]]
        cut = self._value_cut(lines)
        self._lines = lines[cut:]
        return self._feed_shapes(_redact_forms(lines[:cut], self._forms))

    def finish(self) -> str:
        """Return the marker when the log ends in text that may hold part of a secret, and drop that text."""
        dropped = self._lines or self._key or any(self._line)
        self._line, self._lines, self._key = [], "", []
        return UNSETTLED_END_MARKER if dropped else ""

    def _value_cut(self, text: str) -> int:
        """The last line start in `text` that no secret value crosses or can still cross."""
        cut = len(text)
        for first_lines in self._first_lines:
            if text.endswith(first_lines):
                cut = text.rfind("\n", 0, cut - len(first_lines)) + 1
                break
        moved = cut < len(text)
        while moved and cut:
            moved = False
            for form in self._multiline:
                start = text.find(form, max(0, cut - len(form) + 1), cut + len(form) - 1)
                if 0 <= start < cut:
                    cut = text.rfind("\n", 0, start) + 1
                    moved = True
        return cut

    def _feed_shapes(self, text: str) -> str:
        if self._key:
            over, limit = _scan_key(text, 0, self._key_room)
            self._key.append(text)
            if over is None:
                self._key_room = limit - len(text)
                return ""
            text = "".join(self._key)
            self._key = []
        cut = len(text)
        keys: list[tuple[int, int]] = []  # the BEGIN label and the end of each private key that is over
        begin = text.find("-----BEGIN ")
        while begin >= 0:
            label_end = token_shapes._private_label_end(text, begin + 11, True)
            if label_end is not None:
                over, limit = _scan_key(text, label_end, label_end + token_shapes._REACH)
                if over is None:
                    cut = text.rfind("\n", 0, begin) + 1
                    self._key_room = limit - len(text)
                    break
                keys.append((begin, over))
            begin = text.find("-----BEGIN ", begin + 1)
        if cut < len(text):
            # The line of the open key can also hold the end of an earlier one.
            for begin, over in reversed(keys):
                if begin < cut < over:
                    cut = text.rfind("\n", 0, begin) + 1
            self._key = [text[cut:]]
        return token_shapes.redact(text[:cut], "***", log=True)


def _read_regular_fd(
    fd: int, label: str, *, keep_tail_jsonl: bool = False, convert: Callable[[str], str] | None = None
) -> str:
    """Read a bounded regular-file descriptor, refusing non-regular or hard-linked files.

    `convert` changes the text before the truncation marker is added.
    """
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise OSError(f"not a single-link regular file: {label}")
        keep_tail = keep_tail_jsonl and info.st_size > MAX_LOG_FILE_BYTES
        if keep_tail:
            # Start one byte early so the first byte tells whether the tail begins on a line.
            os.lseek(fd, info.st_size - MAX_LOG_FILE_BYTES - 1, os.SEEK_SET)
        chunks: list[bytes] = []
        remaining = MAX_LOG_FILE_BYTES + 1
        while remaining > 0:
            chunk = os.read(fd, min(remaining, 1 << 20))
            if not chunk:
                break
            chunks.append(chunk)
            remaining -= len(chunk)
        data = b"".join(chunks)
    finally:
        os.close(fd)
    if keep_tail:
        if data.startswith(b"\n"):
            data = data[1:]
        else:
            newline = data.find(b"\n")
            data = data[newline + 1 :] if newline != -1 else b""
        return TELEMETRY_TRUNCATION_MARKER + data.decode("utf-8", errors="replace")
    text = data[:MAX_LOG_FILE_BYTES].decode("utf-8", errors="replace")
    if convert is not None:
        text = convert(text)
    if len(data) > MAX_LOG_FILE_BYTES:
        text += "\n[bytemark: log truncated]\n"
    return text


def _read_regular_file(path: Path) -> str:
    """Read a log file without following symlinks, refusing non-regular or hard-linked files, up to MAX_LOG_FILE_BYTES."""
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    return _read_regular_fd(fd, path.name)


def _read_raw_harness_log(path: Path, env: Mapping[str, str]) -> str:
    """Read and redact a log that the harness did not finish, without an end that may hold part of a secret."""

    def redact(raw: str) -> str:
        redactor = LogRedactor(env)
        return redactor.feed(_newlines(raw)) + redactor.finish()

    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    return _read_regular_fd(fd, path.name, convert=redact)


def _read_output_log_file(out_dir: Path, name: str) -> str:
    """Read `name` inside `out_dir` without following symlinks or hard links."""
    dir_fd = os.open(
        out_dir,
        os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0),
    )
    try:
        if not stat.S_ISDIR(os.fstat(dir_fd).st_mode):
            raise OSError(f"not a directory: {out_dir.name}")
        fd = os.open(
            name,
            os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0),
            dir_fd=dir_fd,
        )
        return _read_regular_fd(fd, name, keep_tail_jsonl=name == "telemetry.jsonl")
    finally:
        os.close(dir_fd)


def collect_logs(
    run_output_dir: str | Path,
    dest_parent: str | Path,
    *,
    env: Mapping[str, str] | None = None,
) -> tuple[str, list[str]]:
    """Copy and redact allowlisted OpenCode log files into a fresh directory under dest_parent.

    Returns (collected_dir, copied_filenames). When no allowlisted files exist, returns ("", []).
    """
    source_env = os.environ if env is None else env
    src_root = Path(run_output_dir)
    if not run_output_dir or src_root.is_symlink() or not src_root.is_dir():
        return "", []

    candidates: dict[str, Path] = {}
    try:
        entries = sorted(src_root.iterdir(), key=lambda p: p.name)
    except OSError as exc:
        common.warn(f"Could not list run output directory '{src_root}': {exc}")
        return "", []

    for entry in entries:
        dest_name = RAW_HARNESS_LOGS.get(entry.name, entry.name)
        if not is_allowed_log_filename(dest_name):
            continue
        if entry.is_symlink() or not entry.is_file():
            continue
        if entry.name in RAW_HARNESS_LOGS and entry.stat().st_size == 0:
            continue
        # `<name>.raw` sorts after `<name>`, so it replaces a log that an earlier run left.
        candidates[dest_name] = entry

    nested_out = src_root / "out"
    try:
        out_info = os.lstat(nested_out)
    except FileNotFoundError:  # quiet-ok: the output directory is optional
        out_info = None
    except OSError as exc:
        common.warn(f"Could not inspect run output directory '{nested_out}': {exc}")
        out_info = None
    if out_info is not None and stat.S_ISDIR(out_info.st_mode):
        for name in OUTPUT_LOG_FILENAMES:
            candidate = nested_out / name
            try:
                info = os.lstat(candidate)
            except FileNotFoundError:  # quiet-ok: the opt-in trace is optional
                continue
            except OSError as exc:
                common.warn(f"Could not inspect log file 'out/{name}': {exc}")
                continue
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                continue
            candidates[name] = candidate

    if not candidates:
        return "", []

    os.makedirs(str(dest_parent), exist_ok=True)
    out_dir = Path(tempfile.mkdtemp(prefix="bytemark-logs-", dir=str(dest_parent)))
    copied: list[str] = []
    for dest_name, src_file in candidates.items():
        try:
            is_raw = src_file.name in RAW_HARNESS_LOGS
            if is_raw:
                redacted_text = _read_raw_harness_log(src_file, source_env)
            elif src_file.parent == nested_out:
                redacted_text = redact_text(_read_output_log_file(nested_out, dest_name), env=source_env)
            else:
                redacted_text = redact_text(_read_regular_file(src_file), env=source_env)
            with open(out_dir / dest_name, "w", encoding="utf-8", errors="replace") as fh:
                fh.write(redacted_text)
            copied.append(dest_name)
        except OSError as exc:
            common.warn(f"Could not copy log file '{dest_name}': {exc}")
            continue
        if is_raw:
            try:
                src_file.unlink(missing_ok=True)
            except OSError as exc:
                common.warn(f"Could not remove unredacted log file '{src_file.name}': {exc}")

    if not copied:
        return "", []
    return str(out_dir), copied


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for the collect-logs command. Never fails the job."""
    source = os.environ if env is None else env
    base_tmp = common.env_str(source, "RUNNER_TEMP", "") or tempfile.gettempdir()
    # The run step sets RUN_OUTPUT_DIR first thing; a cancelled or killed run may still leave it unset.
    run_output_dir = common.env_str(source, "RUN_OUTPUT_DIR", "") or os.path.join(base_tmp, "opencode-run")
    artifact_name = build_artifact_name(source)

    collected_dir = ""
    if run_output_dir:
        try:
            collected_dir, _ = collect_logs(run_output_dir, base_tmp, env=source)
        except OSError as exc:
            common.warn(f"Could not collect OpenCode logs from '{run_output_dir}': {exc}")
            collected_dir = ""

    common.set_output("dir", collected_dir, env=source)
    common.set_output("name", artifact_name, env=source)
    return 0
