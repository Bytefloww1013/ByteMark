"""Shared helpers for ByteMark: annotations, outputs, path safety, JSON, and subprocesses."""

from __future__ import annotations

import json
import os
import re
import secrets
import shutil
import signal
import subprocess
import sys
import time
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

DURATION_RE = re.compile(r"^(0|[1-9][0-9]*)([smhdw])$")
TITLE_TYPE_RE = re.compile(r"^([a-zA-Z]+)(?:\([^)]*\))?!?:[ \t\r\n\v\f]")
VALID_SEGMENT_RE = re.compile(r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$")
GIT_OID_HEX_RE = re.compile(r"^(?:[0-9a-fA-F]{40}|[0-9a-fA-F]{64})$")
REGULAR_GIT_BLOB_MODES: frozenset[str] = frozenset({"100644", "100755"})


def is_valid_segment(name: str) -> bool:
    """Return True when name is a short, safe single path segment."""
    return isinstance(name, str) and bool(name) and name not in (".", "..") and bool(VALID_SEGMENT_RE.match(name))

DURATION_MULTIPLIERS: dict[str, int] = {
    "s": 1,
    "m": 60,
    "h": 3600,
    "d": 86400,
    "w": 604800,
}

PROVIDER_KEY_VARS: dict[str, str] = {
    "anthropic": "ANTHROPIC_API_KEY",
    "openai": "OPENAI_API_KEY",
    "google": "GEMINI_API_KEY",
    "gemini": "GEMINI_API_KEY",
    "opencode": "OPENCODE_API_KEY",
    "opencode-go": "OPENCODE_API_KEY",
    "openrouter": "OPENROUTER_API_KEY",
    "groq": "GROQ_API_KEY",
    "xai": "XAI_API_KEY",
    "deepseek": "DEEPSEEK_API_KEY",
    "mistral": "MISTRAL_API_KEY",
}

# Keep in step with SECRET_NAME_RE in opencode-plugins/bytemark-scrub-env.js (tests/test_hardening.py checks it).
SECRET_ENV_VAR_PATTERN = r"(?:^|_)(?:TOKEN|SECRET|PASSWORD|PASSWD|PAT|CREDENTIALS?|AUTH)(?:_|$)|_KEY(?:_ID)?$"
SECRET_ENV_VAR_RE = re.compile(SECRET_ENV_VAR_PATTERN, re.IGNORECASE)
KNOWN_SECRET_ENV_VARS: frozenset[str] = frozenset(PROVIDER_KEY_VARS.values()) | {"GOOGLE_GENERATIVE_AI_API_KEY"}


def is_secret_env_var(name: str) -> bool:
    """Return True when an environment variable name holds a provider key or secret."""
    return name in KNOWN_SECRET_ENV_VARS or bool(SECRET_ENV_VAR_RE.search(name))


def secret_env_var_names(env: Mapping[str, str]) -> list[str]:
    """Return sorted environment variable names in env that belong to the secret scrub set."""
    return sorted(name for name in env if is_secret_env_var(name))


TRUSTED_GIT_ENV_VARS: tuple[str, ...] = ("PATH", "HOME", "LANG", "LC_ALL", "TMPDIR")
GIT_SAFE_FLAGS: tuple[str, ...] = ("-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false")


def trusted_git_env(source: Mapping[str, str]) -> dict[str, str]:
    """Return an allowlisted env for git run by ByteMark: no tokens or provider keys, and no system config."""
    env = {key: source[key] for key in TRUSTED_GIT_ENV_VARS if source.get(key)}
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_TERMINAL_PROMPT"] = "0"
    return env


@dataclass(frozen=True)
class GitBlobResult:
    """Verified regular blob read from an immutable git commit."""

    commit_oid: str
    blob_oid: str
    mode: str
    path: str
    data: bytes


class GitBlobError(Exception):
    """Structured error from `read_git_regular_blob` so callers can apply warn-vs-fail policy."""

    def __init__(self, kind: str, message: str, *, mode: str = "", size: int | None = None) -> None:
        super().__init__(message)
        self.kind = kind
        self.mode = mode
        self.size = size


def sanitize_git_rel_path(rel_path: str) -> str | None:
    """Validate a repo-relative path for git tree/blob reads; return normalized POSIX path or None."""
    if not rel_path or "\x00" in rel_path or rel_path.startswith(("/", "-", ":")):
        return None
    if os.path.isabs(rel_path):
        return None
    posix = rel_path.replace("\\", "/")
    parts = [seg for seg in posix.split("/") if seg != "."]
    if not parts or any(seg in ("", "..") for seg in parts):
        return None
    return "/".join(parts)


def read_git_regular_blob(
    repo_root: str | Path,
    rev: str,
    rel_path: str,
    *,
    max_bytes: int | None = None,
    require_commit_oid: bool = False,
    env: Mapping[str, str] | None = None,
) -> GitBlobResult:
    """Read a regular blob from `rev` using literal pathspecs, verified OIDs, and pre-read size checks."""
    posix_path = sanitize_git_rel_path(rel_path)
    if not posix_path:
        raise GitBlobError(
            "invalid_path",
            f"path '{rel_path}' must be a relative file inside the repository without '..', leading '-', or leading ':'.",
        )
    repo_str = str(repo_root)
    if not rev or rev.startswith("-") or not os.path.exists(os.path.join(repo_str, ".git")):
        raise GitBlobError("unavailable", "base commit SHA or git repository is unavailable.")
    if require_commit_oid and not GIT_OID_HEX_RE.match(rev):
        raise GitBlobError(
            "invalid_commit_oid",
            f"base commit '{rev}' must be a full 40- or 64-character hex commit SHA, not a mutable ref.",
        )

    source = os.environ if env is None else env
    git_env = trusted_git_env(source)
    git_base = [
        "git",
        "-C",
        repo_str,
        "--literal-pathspecs",
        *GIT_SAFE_FLAGS,
    ]

    try:
        verify = subprocess.run(
            [*git_base, "rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=git_env,
            text=True,
            check=False,
        )
    except OSError as exc:
        raise GitBlobError("git_error", f"could not verify base commit '{rev}': {exc}") from exc
    commit_oid = verify.stdout.strip() if verify.returncode == 0 else ""
    if not commit_oid or not GIT_OID_HEX_RE.match(commit_oid):
        raise GitBlobError("unverified_commit", f"base commit '{rev}' is not available in git.")
    if require_commit_oid and commit_oid.lower() != rev.lower():
        raise GitBlobError(
            "invalid_commit_oid",
            f"base commit '{rev}' resolved to commit '{commit_oid}' rather than matching the exact commit OID.",
        )

    try:
        ls_proc = subprocess.run(
            [*git_base, "ls-tree", "-z", commit_oid, "--", posix_path],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=git_env,
            check=False,
        )
    except OSError as exc:
        raise GitBlobError("git_error", f"could not inspect '{posix_path}' at base commit '{commit_oid}': {exc}") from exc
    if ls_proc.returncode != 0:
        detail = format_stderr_detail(ls_proc.stderr)
        raise GitBlobError(
            "git_error", f"could not inspect '{posix_path}' at base commit '{commit_oid}'{detail}."
        )

    expected_path_bytes = posix_path.encode("utf-8")
    matched_meta: tuple[str, str, str] | None = None
    for entry in ls_proc.stdout.split(b"\x00"):
        if not entry:
            continue
        meta_bytes, sep, path_bytes = entry.partition(b"\t")
        if not sep or path_bytes != expected_path_bytes:
            continue
        meta_parts = meta_bytes.decode("ascii", errors="replace").split(" ")
        if len(meta_parts) == 3:
            matched_meta = (meta_parts[0], meta_parts[1], meta_parts[2])
            break

    if matched_meta is None:
        raise GitBlobError("not_found", f"file not found at base commit '{commit_oid}'.")

    mode, obj_type, blob_oid = matched_meta
    if obj_type != "blob" or mode not in REGULAR_GIT_BLOB_MODES:
        raise GitBlobError(
            "non_regular",
            f"expected a regular file at base commit '{commit_oid}', found git mode {mode}.",
            mode=mode,
        )
    if not GIT_OID_HEX_RE.match(blob_oid):
        raise GitBlobError("git_error", f"unexpected blob OID '{blob_oid}' for '{posix_path}'.")

    try:
        size_proc = subprocess.run(
            [*git_base, "cat-file", "-s", blob_oid],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=git_env,
            text=True,
            check=False,
        )
    except OSError as exc:
        raise GitBlobError(
            "git_error", f"could not check size of '{posix_path}' at base commit '{commit_oid}': {exc}"
        ) from exc
    if size_proc.returncode != 0:
        detail = format_stderr_detail(size_proc.stderr)
        raise GitBlobError(
            "git_error", f"could not check size of '{posix_path}' at base commit '{commit_oid}'{detail}."
        )
    try:
        blob_size = int(size_proc.stdout.strip())
    except ValueError as exc:
        raise GitBlobError(
            "git_error", f"unexpected size output for '{posix_path}' at base commit '{commit_oid}'."
        ) from exc
    if max_bytes is not None and blob_size > max_bytes:
        raise GitBlobError(
            "too_large",
            f"file exceeds {max_bytes} bytes ({blob_size} bytes).",
            size=blob_size,
        )

    try:
        blob_proc = subprocess.run(
            [*git_base, "cat-file", "blob", blob_oid],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=git_env,
            check=False,
        )
    except OSError as exc:
        raise GitBlobError("git_error", f"could not read '{posix_path}' at base commit '{commit_oid}': {exc}") from exc
    if blob_proc.returncode != 0:
        detail = format_stderr_detail(blob_proc.stderr)
        raise GitBlobError(
            "git_error", f"could not read '{posix_path}' at base commit '{commit_oid}'{detail}."
        )
    if max_bytes is not None and len(blob_proc.stdout) > max_bytes:
        raise GitBlobError(
            "too_large",
            f"file exceeds {max_bytes} bytes ({len(blob_proc.stdout)} bytes).",
            size=len(blob_proc.stdout),
        )

    return GitBlobResult(
        commit_oid=commit_oid,
        blob_oid=blob_oid,
        mode=mode,
        path=posix_path,
        data=blob_proc.stdout,
    )


def env_str(env: Mapping[str, str] | None, key: str, default: str = "") -> str:
    """Return environment value when non-empty, matching default-on-empty semantics."""
    source = os.environ if env is None else env
    val = source.get(key)
    return val if val else default


def env_bool(env: Mapping[str, str] | None, key: str, default: bool = False) -> bool:
    """Return True only when the effective environment string is 'true'."""
    default_str = "true" if default else "false"
    return env_str(env, key, default_str) == "true"


def env_int(env: Mapping[str, str] | None, key: str, default: int) -> int:
    """Parse an integer environment variable, falling back to default when unset or empty."""
    raw = env_str(env, key, "")
    if not raw:
        return default
    return int(raw)


def sanitize_utf8(text: str) -> str:
    """Replace any unencodable Unicode surrogates so UTF-8 encoding cannot fail."""
    return text.encode("utf-8", errors="replace").decode("utf-8")


def escape_annotation(msg: str) -> str:
    """Escape percent signs and line breaks for GitHub Actions workflow commands."""
    return sanitize_utf8(msg).replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def code_span(value: str, *, max_chars: int | None = None, table_cell: bool = False) -> str:
    """Show an untrusted value as one inert Markdown code span with a fence that the value cannot close.

    Each unprintable character becomes `?`, and `max_chars` cuts a longer value. `table_cell` escapes `|`, which
    GitHub reads as a cell border even inside a code span. An empty value gives a span that holds one space.
    """
    shown = "".join(char if char.isprintable() else "?" for char in value[:max_chars])
    if max_chars is not None and len(value) > max_chars:
        shown += "..."
    if not shown:
        # Two backticks with nothing between them are not a span: they would close the span of a later value.
        return "` `"
    fence = "`" * (max((len(run) for run in re.findall(r"`+", shown)), default=0) + 1)
    # Markdown removes one space from each end of a span that has a space at both ends and is not all spaces.
    loses_spaces = shown.startswith(" ") and shown.endswith(" ") and shown.strip(" ") != ""
    pad = " " if len(fence) > 1 or loses_spaces else ""
    span = f"{fence}{pad}{shown}{pad}{fence}"
    return span.replace("|", "\\|") if table_cell else span


def error(msg: str) -> None:
    """Emit a GitHub Actions error annotation to stderr."""
    sys.stderr.write(f"::error::{escape_annotation(msg)}\n")
    sys.stderr.flush()


def warn(msg: str) -> None:
    """Emit a GitHub Actions warning annotation to stderr."""
    sys.stderr.write(f"::warning::{escape_annotation(msg)}\n")
    sys.stderr.flush()


def notice(msg: str) -> None:
    """Emit a GitHub Actions notice annotation to stdout."""
    sys.stdout.write(f"::notice::{escape_annotation(msg)}\n")
    sys.stdout.flush()


def require_cmd(*cmds: str, env: Mapping[str, str] | None = None) -> None:
    """Ensure every named executable exists on PATH, or log an error and raise FileNotFoundError."""
    path_val = None if env is None else env.get("PATH")
    for cmd in cmds:
        if shutil.which(cmd, path=path_val) is None:
            msg = f"Required command '{cmd}' was not found on PATH."
            error(msg)
            raise FileNotFoundError(msg)


def set_output(key: str, value: str, env: Mapping[str, str] | None = None) -> None:
    """Append a step output to GITHUB_OUTPUT, using a heredoc delimiter for multiline values."""
    if not key:
        raise ValueError("output key is required")
    out_path = env_str(env, "GITHUB_OUTPUT", "")
    if not out_path:
        return
    if "\n" in value or "\r" in value:
        delim = f"__OA_EOF_{secrets.token_hex(8)}__"
        while delim in value:
            delim = f"__OA_EOF_{secrets.token_hex(8)}__"
        line = f"{key}<<{delim}\n{value}\n{delim}\n"
    else:
        line = f"{key}={value}\n"
    with open(out_path, "a", encoding="utf-8", errors="replace") as fh:
        fh.write(line)


def append_step_summary(markdown: str, env: Mapping[str, str] | None = None) -> None:
    """Append Markdown text to GITHUB_STEP_SUMMARY when configured."""
    summary_path = env_str(env, "GITHUB_STEP_SUMMARY", "")
    if not summary_path:
        return
    with open(summary_path, "a", encoding="utf-8", errors="replace") as fh:
        fh.write(markdown)


def duration_to_seconds(raw: str = "24h") -> int:
    """Convert a duration string such as 0s, 30m, 24h, 7d, or 2w into integer seconds."""
    match = DURATION_RE.match(raw)
    if not match:
        msg = (
            f"Invalid duration '{raw}'. Use an integer followed by s, m, h, d, or w "
            "(for example 24h or 7d)."
        )
        error(msg)
        raise ValueError(msg)
    amount = int(match.group(1))
    unit = match.group(2)
    return amount * DURATION_MULTIPLIERS[unit]


def resolve_in_repo(repo_root: str | Path, rel_path: str) -> str | None:
    """Resolve an existing repo-relative path inside repo_root, rejecting traversal and escaping symlinks."""
    if not rel_path or rel_path.startswith("/") or os.path.isabs(rel_path):
        return None
    try:
        root_real = os.path.realpath(str(repo_root))
    except OSError as exc:
        warn(f"Could not resolve repository root '{repo_root}': {exc}")
        return None
    if not os.path.isdir(root_real):
        return None
    candidate = os.path.join(root_real, rel_path)
    if not os.path.exists(candidate):
        return None
    try:
        target_real = os.path.realpath(candidate)
    except OSError as exc:
        warn(f"Could not resolve path '{rel_path}' inside '{repo_root}': {exc}")
        return None
    if target_real == root_real or target_real.startswith(root_real + os.sep):
        return target_real
    return None


def title_commit_type(title: str) -> str:
    """Extract the lowercase Conventional Commit type from a PR title, or empty string."""
    stripped = title.lstrip()
    match = TITLE_TYPE_RE.match(stripped)
    return match.group(1).lower() if match else ""


def provider_key_var(model: str) -> str:
    """Infer the expected API key environment variable for a provider/model string."""
    if not model:
        return ""
    provider = model.split("/", 1)[0]
    return PROVIDER_KEY_VARS.get(provider, "")


def model_has_credentials(model: str, env: Mapping[str, str] | None = None) -> bool:
    """Return True if the model's provider API key is present (unknown providers pass through)."""
    if not model:
        return False
    source = os.environ if env is None else env
    key_var = provider_key_var(model)
    if not key_var:
        return True
    if key_var == "GEMINI_API_KEY":
        return bool(source.get("GEMINI_API_KEY") or source.get("GOOGLE_GENERATIVE_AI_API_KEY"))
    return bool(source.get(key_var))


def deep_merge(base: Any, override: Any) -> Any:
    """Recursively merge dictionaries so override keys win over base keys."""
    if isinstance(base, dict) and isinstance(override, dict):
        merged = dict(base)
        for key, value in override.items():
            if key in merged and isinstance(merged[key], dict) and isinstance(value, dict):
                merged[key] = deep_merge(merged[key], value)
            else:
                merged[key] = value
        return merged
    return override


def read_json_file(path: str | Path) -> Any:
    """Read and parse a UTF-8 JSON file."""
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        return json.load(fh)


def write_json_file(path: str | Path, data: Any, *, compact: bool = True) -> None:
    """Write data as UTF-8 JSON with a trailing newline."""
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    with open(target, "w", encoding="utf-8", errors="replace") as fh:
        if compact:
            json.dump(data, fh, separators=(",", ":"), ensure_ascii=False)
        else:
            json.dump(data, fh, indent=2, ensure_ascii=False)
        fh.write("\n")


def append_ndjson_line(path: str | Path, record: Any) -> None:
    """Append one compact JSON record line to an NDJSON file."""
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    with open(target, "a", encoding="utf-8", errors="replace") as fh:
        fh.write(json.dumps(record, separators=(",", ":"), ensure_ascii=False))
        fh.write("\n")


def decode_json_stream(text: str) -> list[Any]:
    """Decode one or more concatenated JSON values (for example gh --paginate or NDJSON)."""
    decoder = json.JSONDecoder()
    values: list[Any] = []
    idx = 0
    length = len(text)
    while idx < length:
        while idx < length and text[idx].isspace():
            idx += 1
        if idx >= length:
            break
        obj, end = decoder.raw_decode(text, idx)
        values.append(obj)
        idx = end
    return values


def format_stderr_detail(stderr: bytes | str | None, max_len: int = 160) -> str:
    """Return ': <first non-empty stderr line>' truncated to max_len, or empty string."""
    if not stderr:
        return ""
    text = stderr.decode("utf-8", errors="replace") if isinstance(stderr, bytes) else sanitize_utf8(stderr)
    for line in text.splitlines():
        stripped = line.strip()
        if stripped:
            return f": {stripped[:max_len]}"
    return ""


def github_token(env: Mapping[str, str] | None = None) -> str:
    """Return GH_TOKEN or GITHUB_TOKEN from the environment."""
    return env_str(env, "GH_TOKEN") or env_str(env, "GITHUB_TOKEN")


def set_commit_status(
    state: str,
    description: str,
    context: str = "opencode/review",
    target_url: str = "",
    sha: str | None = None,
    repo: str | None = None,
    env: Mapping[str, str] | None = None,
) -> bool:
    """Post a GitHub commit status via gh api --input -. Returns True when recorded or dry-run."""
    source = os.environ if env is None else env
    effective_sha = sha if sha is not None else env_str(source, "PR_HEAD_SHA", "")
    effective_repo = repo if repo is not None else env_str(source, "GITHUB_REPOSITORY", "")

    if env_bool(source, "OA_DRY_RUN", False):
        sys.stderr.write(
            sanitize_utf8(
                f"[dry-run] status {state} ({context}) on {effective_repo}@{effective_sha}: {description}\n"
            )
        )
        sys.stderr.flush()
        return True

    token = github_token(source)
    if not effective_repo or not effective_sha or not token:
        return False

    payload: dict[str, str] = {
        "state": state,
        "description": description[:140],
        "context": context,
    }
    if target_url:
        payload["target_url"] = target_url

    sub_env = dict(source)
    sub_env["GH_TOKEN"] = token
    payload_bytes = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8", errors="replace")

    try:
        proc = subprocess.run(
            ["gh", "api", "--method", "POST", f"repos/{effective_repo}/statuses/{effective_sha}", "--input", "-"],
            input=payload_bytes,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            env=sub_env,
            check=False,
        )
    except OSError as exc:
        warn(
            f"Could not update commit status '{context}' on {effective_repo}@{effective_sha}: {exc}. "
            "Ensure the workflow has 'statuses: write' permission."
        )
        return False

    if proc.returncode != 0:
        detail = format_stderr_detail(proc.stderr)
        warn(
            f"Could not update commit status '{context}' on {effective_repo}@{effective_sha} "
            f"(exit {proc.returncode}{detail}). Ensure the workflow has 'statuses: write' permission."
        )
        return False
    return True


def _process_group_exists(pgid: int) -> bool:
    """Return True when at least one process still belongs to process group pgid."""
    try:
        os.killpg(pgid, 0)
        return True
    except ProcessLookupError:
        return False  # quiet-ok: process group no longer exists
    except PermissionError:
        return True  # quiet-ok: process group exists under another credential


def _wait_for_process_group_exit(proc: subprocess.Popen[Any], pgid: int, timeout: float) -> bool:
    """Reap proc and wait until process group pgid is empty, or timeout expires."""
    deadline = time.monotonic() + max(0.0, timeout)
    while True:
        if proc.poll() is None:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return False
            try:
                proc.wait(timeout=min(remaining, 0.05))
            except subprocess.TimeoutExpired:
                pass  # quiet-ok: polling until grace deadline expires
            if proc.poll() is None:
                continue
        if not _process_group_exists(pgid):
            return True
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        time.sleep(min(remaining, 0.02))


def terminate_process_group(
    proc: subprocess.Popen[Any],
    grace: float = 2.0,
    *,
    label: str = "Child",
) -> None:
    """Terminate a child process group with SIGTERM, escalating to SIGKILL after grace."""
    if not hasattr(os, "killpg"):
        proc.terminate()
        try:
            proc.wait(timeout=grace)
            return
        except subprocess.TimeoutExpired:
            pass  # quiet-ok: escalate from terminate to kill
        proc.kill()
        try:
            proc.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            warn(f"{label} process {proc.pid} did not exit cleanly after kill.")
        return

    try:
        pgid = os.getpgid(proc.pid)
    except OSError:
        pgid = proc.pid  # quiet-ok: leader exited; signal its original process group by pid

    if pgid == os.getpgrp():
        proc.terminate()
        try:
            proc.wait(timeout=grace)
            return
        except subprocess.TimeoutExpired:
            pass  # quiet-ok: escalate from terminate to kill
        proc.kill()
        try:
            proc.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            warn(f"{label} process {proc.pid} did not exit cleanly after kill.")
        return

    try:
        os.killpg(pgid, signal.SIGTERM)
    except ProcessLookupError:
        pass  # quiet-ok: process group already exited before SIGTERM
    except OSError as exc:
        warn(f"Could not send SIGTERM to {label} process group {pgid}: {exc}")

    if _wait_for_process_group_exit(proc, pgid, grace):
        return

    try:
        os.killpg(pgid, signal.SIGKILL)
    except ProcessLookupError:
        pass  # quiet-ok: process group exited before SIGKILL
    except OSError as exc:
        warn(f"Could not send SIGKILL to {label} process group {pgid}: {exc}")

    if not _wait_for_process_group_exit(proc, pgid, grace):
        warn(f"{label} process group {pgid} did not exit cleanly after SIGKILL.")
