"""Harness engine support: pin verification, input warnings, config writer, runner, and normalizer."""

from __future__ import annotations

import codecs
import hashlib
import hmac
import io
import json
import os
import platform
import posixpath
import re
import secrets
import stat
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from collections import deque
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any, NamedTuple, TextIO

from bytemark import collect_logs, common, run_opencode, sandbox, scans

VALID_ENGINES: tuple[str, ...] = ("opencode", "harness")
# The Action always passes `ENGINE` from its `engine` input. This fallback serves direct callers only.
DEFAULT_ENGINE = "opencode"

PIN_RELATIVE_PATH: tuple[str, ...] = ("bytemark", "harness-pin.json")
RELEASE_BASE_URL = "https://github.com/Bytefloww1013/ByteMark/releases/download"
TEST_RELEASE_BASE_URL_ENV = "BYTEMARK_HARNESS_RELEASE_BASE_URL"
HARNESS_LOG_READ_BYTES = 1 << 20
HARNESS_LOG_POLL_SECONDS = 0.5
SUPPORTED_SCHEMA_VERSION = 1
KERNEL_WARNING_PREFIX = "bytemark-review: warning:"
# The harness prints this only when it recorded a model attempt.
SUMMARY_NOT_WRITTEN_WARNING = f"{KERNEL_WARNING_PREFIX} could not write attempt summary"
# Two harness start failures that a workflow setting fixes. The harness exits with this status and names
# the failure in a file in its output directory. The constants below are the file's name, limit and values.
HARNESS_EXIT_INVALID_INPUT = 2
STARTUP_ERROR_FILE = "startup-error.json"
STARTUP_ERROR_VERSION = 1
MAX_STARTUP_ERROR_BYTES = 512
MISSING_BASE_COMMIT = "missing-base-commit"
UNKNOWN_MODEL = "unknown-model"
ACTION_INPUTS_SOURCE = "action-inputs"
OPERATOR_FILE_SOURCE = "operator-file"
DOWNLOAD_CHUNK_BYTES = 1 << 16
DOWNLOAD_TIMEOUT_SECONDS = 120
MAX_DOWNLOAD_REDIRECTS = 5
MAX_HARNESS_BINARY_BYTES = 128 * 1024 * 1024
MAX_OPERATOR_CONFIG_BYTES = 16 * 1024
MAX_DECLARATIVE_BYTES = 128 * 1024
MAX_OPERATOR_COMPANIONS = 32
MAX_EXTERNAL_COMPANION_UP_DEPTH = 8
MAX_SYMLINK_HOPS = 40
SCAN_METADATA_FILENAME = "scan-metadata.json"
SCAN_METADATA_VERSION = 1
MAX_SCAN_METADATA_BYTES = 256 * 1024
MAX_SCAN_STATUSES = 64
MAX_SCAN_REASON_CHARS = 200
YAML_MAX_DEPTH = 16
YAML_MAX_NODES = 1500
OPERATOR_LOAD_KINDS: frozenset[str] = frozenset({"catalog", "rules", "profile", "skill"})
LOOPBACK_HOSTS: frozenset[str] = frozenset({"127.0.0.1", "localhost", "::1"})
TRUSTED_RELEASE_HOSTS: frozenset[str] = frozenset(
    {
        "github.com",
        "objects.githubusercontent.com",
        "release-assets.githubusercontent.com",
        "github-releases.githubusercontent.com",
    }
)
VALID_DOORS: frozenset[str] = frozenset({"one-way-door", "two-way-door", "unspecified"})

SEMVER_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
TAG_RE = re.compile(r"^harness-v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
SHA256_HEX_RE = re.compile(r"^[0-9a-f]{64}$")
MODEL_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._:/#-]*$")
ACCEPTED_MODEL_KEY = "accepted_model"
ATTEMPT_SUMMARY_OK_ROW_RE = re.compile(r"^\|\s*\d+\s*\|\s*`([^`]+)`\s*\|\s*\d+\s*\|\s*ok\s*\|")

TARGET_MAP: dict[tuple[str, str], str] = {
    ("linux", "x86_64"): "linux-x64",
    ("linux", "amd64"): "linux-x64",
    ("linux", "aarch64"): "linux-arm64",
    ("linux", "arm64"): "linux-arm64",
}

# Built-in Action model defaults (kept in step with action.yml).
DEFAULT_MODEL_VALUE = "anthropic/claude-sonnet-5-5#high"
CRITICAL_MODEL_VALUE = "anthropic/claude-opus-5-5#high"
LIGHT_MODEL_VALUE = "opencode-go/deepseek-v4.1-flash#max"
DEFAULT_FALLBACK_MODEL_VALUE = "opencode-go/deepseek-v4.1-flash#max"
CRITICAL_FALLBACK_MODEL_VALUE = "opencode-go/deepseek-v4.1-flash#max"
# Only `route.py` uses this one, for the OpenCode engine: OpenCode refuses its free models to the harness (#246).
OPENCODE_LAST_FALLBACK_MODEL_VALUE = "opencode/deepseek-v4.1-flash-free#max"
# (Action input, environment variable, value in the harness when the input is empty), in write_action_inputs order.
MODEL_INPUTS: tuple[tuple[str, str, str], ...] = (
    ("model", "MODEL_OVERRIDE", ""),
    ("default-model", "DEFAULT_MODEL", DEFAULT_MODEL_VALUE),
    ("critical-model", "CRITICAL_MODEL", CRITICAL_MODEL_VALUE),
    ("light-model", "LIGHT_MODEL", LIGHT_MODEL_VALUE),
    ("default-fallback-model", "DEFAULT_FALLBACK_MODEL", DEFAULT_FALLBACK_MODEL_VALUE),
    ("critical-fallback-model", "CRITICAL_FALLBACK_MODEL", CRITICAL_FALLBACK_MODEL_VALUE),
    ("last-fallback-model", "LAST_FALLBACK_MODEL", ""),
)

# Inputs shared by both engines (class a).
SHARED_INPUTS: frozenset[str] = frozenset(
    {
        "engine",
        "model",
        "default-model",
        "critical-model",
        "light-model",
        "default-fallback-model",
        "critical-fallback-model",
        "last-fallback-model",
        "workflow",
        "repo-config-path",
        "allow-repo-config",
        "repo-config-source",
        "scan-timeout-seconds",
        "fail-on-risk",
        "fail-job-on-risk",
        "status-context",
        "bot-name",
        "bot-avatar-url",
        "review-event-mode",
        "post-pr-review",
        "post-inline-comments",
        "skip-clean-rereview",
        "force-rereview",
        "large-diff-lines",
        "large-diff-files",
        "review-drafts",
        "allow-untrusted",
        "allow-bots",
        "allow-bash",
        "upload-logs",
        "log-retention-days",
        "log-artifact-name",
        "timeout-minutes",
        "github-token",
        "github-app-id",
        "github-app-private-key",
    }
)

# OpenCode-only inputs (class b): input name -> (env var name, action.yml default).
OPENCODE_ONLY_INPUTS: dict[str, tuple[str, str]] = {
    "opencode-version": ("INPUT_OPENCODE_VERSION", "2.4.5"),
    "minimum-release-age": ("INPUT_MINIMUM_RELEASE_AGE", "24h"),
    "install-method": ("INPUT_INSTALL_METHOD", "npm"),
    "agent": ("INPUT_AGENT", ""),
    "extra-skills": ("INPUT_EXTRA_SKILLS", ""),
    "extra-skills-dir": ("INPUT_EXTRA_SKILLS_DIR", ""),
    "extra-agents-dir": ("INPUT_EXTRA_AGENTS_DIR", ""),
    "opencode-config-file": ("INPUT_OPENCODE_CONFIG_FILE", ""),
    "custom-prompt": ("INPUT_CUSTOM_PROMPT", ""),
    "custom-prompt-file": ("INPUT_CUSTOM_PROMPT_FILE", ""),
    "allow-unsandboxed-bash": ("INPUT_ALLOW_UNSANDBOXED_BASH", "false"),
    "allow-web-tools": ("INPUT_ALLOW_WEB_TOOLS", "false"),
    "trust-pr-opencode-config": ("INPUT_TRUST_PR_OPENCODE_CONFIG", "false"),
}

# Harness-only inputs (class c): input name -> (env var name, action.yml default).
HARNESS_ONLY_INPUTS: dict[str, tuple[str, str]] = {
    "operator-config-file": ("INPUT_OPERATOR_CONFIG_FILE", ""),
}

# Provider origins for action-inputs model chains.
# The opencode and opencode-go entries omit credential-env, so each row of the harness catalog keeps its own.
# CREDENTIAL_ENV in harness/crates/plugins/opencode and harness/crates/plugins/opencode-go names that variable.
PROVIDER_SPECS: dict[str, dict[str, str]] = {
    "anthropic": {
        "id": "anthropic",
        "origin": "https://api.anthropic.com",
        "credential-env": "ANTHROPIC_API_KEY",
        "wire-format": "anthropic-messages",
    },
    "openai": {
        "id": "openai",
        "origin": "https://api.openai.com",
        "credential-env": "OPENAI_API_KEY",
        "wire-format": "openai-responses",
    },
    "opencode": {
        "id": "opencode",
        "origin": "https://opencode.ai/inference",
    },
    "opencode-go": {
        "id": "opencode-go",
        "origin": "https://opencode.ai/inference/go",
    },
}

# Environment keys stripped from the harness subprocess for defense in depth.
STRIPPED_HARNESS_ENV_VARS: tuple[str, ...] = (
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
)


class HarnessError(Exception):
    """Raised when the harness pin, download, launch, or output fails validation."""


def validate_engine(raw: str | None) -> str:
    """Validate the `engine` input strictly and return 'opencode' or 'harness'."""
    if raw is None:
        return DEFAULT_ENGINE
    if not isinstance(raw, str) or raw not in VALID_ENGINES:
        raise ValueError(f"Invalid engine {raw!r}. Expected one of: {', '.join(VALID_ENGINES)}.")
    return raw


def engine_from_env(env: Mapping[str, str] | None = None) -> str:
    """Read and strictly validate `ENGINE` from `env` (unset defaults to 'opencode'; explicit empty/padded fails)."""
    source = os.environ if env is None else env
    if "ENGINE" not in source:
        return DEFAULT_ENGINE
    return validate_engine(source["ENGINE"])


def check_engine_input_warnings(
    engine: str,
    env: Mapping[str, str] | None = None,
    *,
    opencode_only: Mapping[str, tuple[str, str]] = OPENCODE_ONLY_INPUTS,
    harness_only: Mapping[str, tuple[str, str]] = HARNESS_ONLY_INPUTS,
) -> list[str]:
    """Emit ::warning:: annotations and a step summary section for non-default inputs ignored by `engine`."""
    selected = validate_engine(engine)
    source = os.environ if env is None else env
    warnings: list[str] = []

    if selected == "harness":
        target_inputs = opencode_only
        other_engine = "opencode"
    else:
        target_inputs = harness_only
        other_engine = "harness"

    for input_name, (env_var, default_val) in target_inputs.items():
        if env_var not in source:
            continue
        actual = source[env_var]
        if actual != default_val:
            warnings.append(
                f"Input '{input_name}' only applies to engine '{other_engine}' "
                f"and is ignored when engine is '{selected}'."
            )

    report_engine_warnings(selected, warnings, env=source)
    return warnings


def report_engine_warnings(selected: str, warnings: list[str], env: Mapping[str, str] | None = None) -> None:
    """Emit one ::warning:: per input that `selected` ignores, and list them in one step summary section."""
    for warning in warnings:
        common.warn(warning)
    if not warnings:
        return
    lines = [f"### ByteMark engine warnings (`engine: {selected}`)", ""]
    for warning in warnings:
        lines.append(f"- {warning}")
    lines.append("")
    lines.append("")
    common.append_step_summary("\n".join(lines), env=env)


def platform_target(system: str | None = None, machine: str | None = None) -> str:
    """Map runner OS/architecture to a harness release target key or fail with a clear error."""
    sys_name = platform.system() if system is None else system
    mach_name = platform.machine() if machine is None else machine
    key = TARGET_MAP.get((sys_name.lower(), mach_name.lower()))
    if key is None:
        raise HarnessError(
            f"Unsupported runner platform '{sys_name}/{mach_name}' for engine 'harness': "
            "no pinned harness binary is published for this OS/architecture. "
            "Use `engine: opencode` or run on a supported Linux x64 or arm64 runner."
        )
    return key


def read_pin(action_path: str | Path) -> dict[str, Any]:
    """Read and validate `bytemark/harness-pin.json` from the Action's own directory."""
    action_root = Path(action_path).resolve()
    pin_path = Path(action_path).joinpath(*PIN_RELATIVE_PATH)
    if pin_path.is_symlink() or not pin_path.is_file():
        raise HarnessError(f"Harness pin file '{pin_path}' is missing or not a regular file.")
    resolved_pin = pin_path.resolve()
    if resolved_pin != action_root and action_root not in resolved_pin.parents:
        raise HarnessError(f"Harness pin file '{pin_path}' resolves outside ACTION_PATH.")
    try:
        data = common.read_json_file(pin_path)
    except (OSError, json.JSONDecodeError) as exc:
        raise HarnessError(f"Failed to read harness pin file '{pin_path}': {exc}") from exc

    if not isinstance(data, dict):
        raise HarnessError(f"Harness pin file '{pin_path}' must contain a JSON object.")
    version = data.get("version")
    tag = data.get("tag")
    targets = data.get("targets")
    if not isinstance(version, str) or not SEMVER_RE.match(version):
        raise HarnessError(f"Harness pin file '{pin_path}' has invalid version {version!r}.")
    expected_tag = f"harness-v{version}"
    if not isinstance(tag, str) or tag != expected_tag:
        raise HarnessError(f"Harness pin file '{pin_path}' has tag {tag!r}, expected {expected_tag!r}.")
    if not isinstance(targets, dict) or not targets:
        raise HarnessError(f"Harness pin file '{pin_path}' must define a non-empty 'targets' map.")
    return data


def platform_asset(
    pin: Mapping[str, Any],
    *,
    system: str | None = None,
    machine: str | None = None,
) -> tuple[str, str, str]:
    """Return `(tag, asset_name, sha256_hex)` for the runner's platform from `pin`."""
    sys_name = platform.system() if system is None else system
    mach_name = platform.machine() if machine is None else machine
    target_key = platform_target(sys_name, mach_name)
    targets = pin.get("targets")
    if not isinstance(targets, Mapping) or target_key not in targets:
        raise HarnessError(
            f"Unsupported runner platform '{sys_name}/{mach_name}' (target '{target_key}'): "
            "not listed in bytemark/harness-pin.json. Use `engine: opencode` instead."
        )
    entry = targets[target_key]
    if not isinstance(entry, Mapping):
        raise HarnessError(f"Harness pin entry for target '{target_key}' must be a JSON object.")
    asset = entry.get("asset")
    sha256 = entry.get("sha256")
    if not isinstance(asset, str) or not common.is_valid_segment(asset):
        raise HarnessError(f"Harness pin entry for target '{target_key}' has invalid asset name {asset!r}.")
    if not isinstance(sha256, str) or not SHA256_HEX_RE.match(sha256):
        raise HarnessError(
            f"Harness pin target '{target_key}' has an empty or invalid SHA-256 digest; "
            "refusing to download or run an unpinned harness binary (no fallback to OpenCode)."
        )
    tag = pin.get("tag")
    if not isinstance(tag, str) or not TAG_RE.match(tag):
        raise HarnessError(f"Harness pin has invalid release tag {tag!r}.")
    return tag, asset, sha256


def _resolve_release_base_url(base_url: str | None, env: Mapping[str, str] | None = None) -> str:
    """Return the exact release base URL, allowing a loopback-only test override."""
    if base_url is not None:
        return base_url.rstrip("/")
    override = common.env_str(env, TEST_RELEASE_BASE_URL_ENV, "")
    if override:
        parsed = urllib.parse.urlparse(override)
        if (
            parsed.scheme != "http"
            or parsed.hostname not in LOOPBACK_HOSTS
            or parsed.username is not None
            or parsed.password is not None
        ):
            raise HarnessError(
                f"{TEST_RELEASE_BASE_URL_ENV} is only permitted for local loopback test servers, got {override!r}."
            )
        return override.rstrip("/")
    return RELEASE_BASE_URL


def _validate_download_url(
    url: str,
    *,
    loopback_origin: tuple[str, str, int | None] | None,
) -> urllib.parse.ParseResult:
    """Validate an initial or redirected harness download URL before issuing a request."""
    parsed = urllib.parse.urlparse(url)
    if parsed.username is not None or parsed.password is not None:
        raise HarnessError(f"Refusing harness download URL with embedded credentials: {url!r}.")
    if loopback_origin is not None:
        if (parsed.scheme, parsed.hostname, parsed.port) != loopback_origin:
            raise HarnessError(
                f"Refusing harness download redirect to {url!r}: loopback test overrides may only "
                f"follow redirects on the original origin {loopback_origin!r}."
            )
        return parsed
    if parsed.scheme != "https":
        raise HarnessError(f"Refusing non-HTTPS harness download URL {url!r}.")
    host = (parsed.hostname or "").lower()
    if host not in TRUSTED_RELEASE_HOSTS:
        raise HarnessError(f"Refusing harness download URL on untrusted host {host!r}: {url!r}.")
    return parsed


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Redirect handler that validates every hop before sending the redirected request."""

    def __init__(
        self,
        *,
        loopback_origin: tuple[str, str, int | None] | None,
        max_redirects: int = MAX_DOWNLOAD_REDIRECTS,
    ) -> None:
        super().__init__()
        self._loopback_origin = loopback_origin
        self._max_redirects = max_redirects
        self._redirects = 0
        self.max_redirections = max_redirects

    def redirect_request(  # type: ignore[override]
        self,
        req: urllib.request.Request,
        fp: Any,
        code: int,
        msg: str,
        headers: Any,
        newurl: str,
    ) -> urllib.request.Request | None:
        self._redirects += 1
        if self._redirects > self._max_redirects:
            raise HarnessError(
                f"Refusing harness download from {req.full_url!r}: exceeded {self._max_redirects} redirects."
            )
        _validate_download_url(newurl, loopback_origin=self._loopback_origin)
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def release_asset_url(
    tag: str,
    asset: str,
    *,
    base_url: str | None = None,
    env: Mapping[str, str] | None = None,
) -> str:
    """Build the immutable GitHub Release asset download URL for `<tag>/<asset>`."""
    if not TAG_RE.match(tag):
        raise HarnessError(f"Invalid harness release tag {tag!r}.")
    if not common.is_valid_segment(asset):
        raise HarnessError(f"Invalid harness asset filename {asset!r}.")
    root = _resolve_release_base_url(base_url, env=env)
    return f"{root}/{tag}/{asset}"


def _download_file(
    url: str,
    dest: Path,
    *,
    max_bytes: int = MAX_HARNESS_BINARY_BYTES,
    max_redirects: int = MAX_DOWNLOAD_REDIRECTS,
) -> None:
    """Download `url` to `dest` with per-hop redirect validation and a strict byte limit."""
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme == "http" and parsed.hostname in LOOPBACK_HOSTS:
        loopback_origin: tuple[str, str, int | None] | None = (parsed.scheme, parsed.hostname, parsed.port)
    else:
        loopback_origin = None
    _validate_download_url(url, loopback_origin=loopback_origin)

    opener = urllib.request.build_opener(
        _SafeRedirectHandler(loopback_origin=loopback_origin, max_redirects=max_redirects)
    )
    req = urllib.request.Request(url, headers={"User-Agent": "ByteMark-Action"})
    try:
        with opener.open(req, timeout=DOWNLOAD_TIMEOUT_SECONDS) as resp:
            status = getattr(resp, "status", 200)
            if status != 200:
                raise HarnessError(f"Failed to download harness binary from {url}: HTTP {status}.")
            raw_len = resp.headers.get("Content-Length") if getattr(resp, "headers", None) is not None else None
            if raw_len is not None:
                try:
                    declared = int(raw_len.strip())
                except ValueError:  # quiet-ok: malformed Content-Length falls through to streaming byte cap
                    declared = -1
                if declared > max_bytes:
                    raise HarnessError(
                        f"Refusing harness download from {url}: Content-Length {declared} exceeds limit of {max_bytes} bytes."
                    )
            total = 0
            flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_NOFOLLOW", 0)
            fd = os.open(str(dest), flags, 0o600)
            try:
                with os.fdopen(fd, "wb") as fh:
                    fd = -1
                    while True:
                        chunk = resp.read(DOWNLOAD_CHUNK_BYTES)
                        if not chunk:
                            break
                        total += len(chunk)
                        if total > max_bytes:
                            raise HarnessError(
                                f"Aborted harness download from {url}: response exceeded limit of {max_bytes} bytes."
                            )
                        fh.write(chunk)
            finally:
                if fd >= 0:
                    os.close(fd)
    except HarnessError:
        dest.unlink(missing_ok=True)
        raise
    except urllib.error.HTTPError as exc:
        dest.unlink(missing_ok=True)
        raise HarnessError(
            f"Failed to download pinned harness binary from {url}: HTTP {exc.code} {exc.reason} "
            "(missing release or asset; no fallback to OpenCode)."
        ) from exc
    except (urllib.error.URLError, OSError) as exc:
        dest.unlink(missing_ok=True)
        raise HarnessError(
            f"Failed to download pinned harness binary from {url}: {exc} (no fallback to OpenCode)."
        ) from exc


def _sha256_file(path: Path) -> str:
    """Compute the lowercase hex SHA-256 digest of a file."""
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        while True:
            chunk = fh.read(DOWNLOAD_CHUNK_BYTES)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def fetch_verified(
    action_path: str | Path,
    dest_dir: str | Path,
    *,
    system: str | None = None,
    machine: str | None = None,
    base_url: str | None = None,
    downloader: Callable[[str, Path], None] | None = None,
    env: Mapping[str, str] | None = None,
    max_bytes: int = MAX_HARNESS_BINARY_BYTES,
) -> Path:
    """Download the pinned harness binary, verify its SHA-256 before chmod +x, and return its path."""
    pin = read_pin(action_path)
    tag, asset, expected_sha256 = platform_asset(pin, system=system, machine=machine)
    url = release_asset_url(tag, asset, base_url=base_url, env=env)

    target_dir = Path(dest_dir)
    target_dir.mkdir(parents=True, exist_ok=True)
    tmp_path = target_dir / f".{asset}.download"
    final_path = target_dir / asset

    for stale in (tmp_path, final_path):
        if stale.exists() or stale.is_symlink():
            stale.unlink()

    try:
        if downloader is None:
            _download_file(url, tmp_path, max_bytes=max_bytes)
        else:
            downloader(url, tmp_path)
    except Exception:
        if tmp_path.exists() or tmp_path.is_symlink():
            tmp_path.unlink(missing_ok=True)
        raise

    if not tmp_path.is_file() or tmp_path.is_symlink():
        tmp_path.unlink(missing_ok=True)
        raise HarnessError(f"Downloaded harness asset '{asset}' is missing or not a regular file.")

    actual_sha256 = _sha256_file(tmp_path)
    if not hmac.compare_digest(actual_sha256, expected_sha256):
        tmp_path.unlink(missing_ok=True)
        raise HarnessError(
            f"SHA-256 mismatch for harness asset '{asset}' from '{tag}': "
            f"expected {expected_sha256}, got {actual_sha256}. "
            "Refusing to execute; no fallback to OpenCode."
        )

    os.replace(tmp_path, final_path)
    os.chmod(final_path, stat.S_IRWXU)
    return final_path


# The help-pin contract: `bytemark-review --help` has an option line for each
# scan flag: two spaces, then the flag. The Rust test
# `scan_flag_options_are_listed_in_help` in
# `harness/crates/bytemark-review/src/main.rs` pins the contract.
SKILLS_ROOT_FLAG = "--skills-root"
SCAN_METADATA_FLAG = "--scan-metadata"
CAPABILITY_PROBE_TIMEOUT_SECONDS = 10
SCAN_FLAGS_SUPPORTED = "supported"
SCAN_FLAGS_UNSUPPORTED = "unsupported"
SCAN_FLAGS_PROBE_FAILED = "probe-failed"
_SCAN_FLAG_SUPPORT_CACHE: dict[tuple[str, int, int], tuple[str, str]] = {}


def _help_lists_option(help_text: str, flag: str) -> bool:
    """Return whether `--help` has an option line: two spaces, then `flag` as the first word."""
    return re.search(rf"^ {{2}}{re.escape(flag)}(?=[ \t]|$)", help_text, re.MULTILINE) is not None


def _probe_scan_flags(
    binary_path: str | Path,
    *,
    env: Mapping[str, str] | None = None,
) -> tuple[str, str]:
    """Return `(state, detail)` from the binary's `--help` capability probe.

    `state` is `supported` when `--help` has an option line (two spaces, then the
    flag) for both scan flags, `unsupported` when `--help` succeeds without them,
    and `probe-failed` when the probe cannot complete, with a short reason in
    `detail`.
    """
    path = Path(binary_path)
    try:
        st = path.stat()
    except OSError as exc:  # quiet-ok: the failure is returned as probe-failed with exc as detail
        return (SCAN_FLAGS_PROBE_FAILED, f"could not inspect binary: {exc}")
    key = (str(path.resolve()), st.st_mtime_ns, st.st_size)
    cached = _SCAN_FLAG_SUPPORT_CACHE.get(key)
    if cached is not None:
        return cached
    try:
        proc = subprocess.run(
            [str(path), "--help"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            env=_harness_subprocess_env(os.environ if env is None else env, pass_github_token=False),
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=CAPABILITY_PROBE_TIMEOUT_SECONDS,
            check=False,
        )
    except subprocess.TimeoutExpired:  # quiet-ok: returned as probe-failed with timeout detail
        result = (
            SCAN_FLAGS_PROBE_FAILED,
            f"--help timed out after {CAPABILITY_PROBE_TIMEOUT_SECONDS}s",
        )
    except (OSError, subprocess.SubprocessError) as exc:  # quiet-ok: returned as probe-failed with exc detail
        result = (SCAN_FLAGS_PROBE_FAILED, f"--help could not run: {exc}")
    else:
        if proc.returncode != 0:
            result = (
                SCAN_FLAGS_PROBE_FAILED,
                f"--help exited with status {proc.returncode}",
            )
        elif _help_lists_option(proc.stdout, SKILLS_ROOT_FLAG) and _help_lists_option(
            proc.stdout, SCAN_METADATA_FLAG
        ):
            result = (SCAN_FLAGS_SUPPORTED, "")
        else:
            result = (SCAN_FLAGS_UNSUPPORTED, "")
    _SCAN_FLAG_SUPPORT_CACHE[key] = result
    return result


def _binary_supports_scan_flags(
    binary_path: str | Path,
    *,
    env: Mapping[str, str] | None = None,
) -> bool:
    """Return whether the resolved harness binary's --help has an option line (two spaces, then the flag) for both scan flags."""
    return _probe_scan_flags(binary_path, env=env)[0] == SCAN_FLAGS_SUPPORTED


def _dedup_chain(items: list[str]) -> list[str]:
    seen: set[str] = set()
    out: list[str] = []
    for item in items:
        cleaned = item.strip()
        if not cleaned or cleaned in seen:
            continue
        if not MODEL_ID_RE.match(cleaned):
            raise HarnessError(f"Invalid model identifier '{cleaned}' in Action inputs.")
        seen.add(cleaned)
        out.append(cleaned)
    return out


def _yaml_str(value: str) -> str:
    """Format a scalar string as a valid YAML 1.2 double-quoted string."""
    return json.dumps(value, ensure_ascii=False)


def _strip_effort(model_id: str) -> str:
    return model_id.split("#", 1)[0]


def _write_text_nofollow(path: Path, text: str, *, mode: int = 0o600) -> None:
    """Write UTF-8 `text` to `path` safely, refusing symlinks, FIFOs/non-regular files, and hard links."""
    try:
        st = os.lstat(str(path))
    except FileNotFoundError:  # quiet-ok: absent target file is safe to create freshly
        st = None
    except OSError as exc:
        raise HarnessError(f"Refusing to write '{path}': {exc}") from exc
    if st is not None:
        if stat.S_ISLNK(st.st_mode):
            raise HarnessError(f"Refusing to write symlink '{path}'.")
        if not stat.S_ISREG(st.st_mode):
            raise HarnessError(f"Refusing to write non-regular file '{path}'.")
        if st.st_nlink > 1:
            raise HarnessError(f"Refusing to write multiply linked file '{path}'.")

    tmp_path = path.parent / f".{path.name}.{secrets.token_hex(8)}.tmp"
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = -1
    created_tmp = False
    try:
        fd = os.open(str(tmp_path), flags, mode)
        created_tmp = True
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fd = -1
            fh.write(text)
        os.replace(str(tmp_path), str(path))
        created_tmp = False
    except OSError as exc:
        raise HarnessError(f"Refusing to write '{path}': {exc}") from exc
    finally:
        if fd >= 0:
            os.close(fd)
        if created_tmp:
            try:
                os.unlink(str(tmp_path))
            except FileNotFoundError:  # quiet-ok: temp file was already removed
                pass


# The model inputs that fill each tier's chain in `action-inputs.yaml`, in order, after the `model` input.
ACTION_CHAIN_INPUTS: dict[str, tuple[str, ...]] = {
    "critical": ("critical-model", "critical-fallback-model", "default-fallback-model", "last-fallback-model"),
    "default": ("default-model", "default-fallback-model", "last-fallback-model"),
    "light": ("light-model", "default-fallback-model", "default-model", "last-fallback-model"),
}


def action_model_chains(model_inputs: Mapping[str, str]) -> dict[str, list[str]]:
    """Return the `models.chains` that `action-inputs.yaml` holds, by tier, from the model inputs by name."""
    chains = {
        tier: _dedup_chain([model_inputs["model"], *(model_inputs[name] for name in names)])
        for tier, names in ACTION_CHAIN_INPUTS.items()
    }
    return {tier: entries for tier, entries in chains.items() if entries}


def write_action_inputs(
    dest_dir: str | Path,
    *,
    allow_bash: bool = True,
    timeout_minutes: str | int = "30",
    primary_override: str = "",
    default_model: str = DEFAULT_MODEL_VALUE,
    critical_model: str = CRITICAL_MODEL_VALUE,
    light_model: str = LIGHT_MODEL_VALUE,
    default_fallback: str = DEFAULT_FALLBACK_MODEL_VALUE,
    critical_fallback: str = CRITICAL_FALLBACK_MODEL_VALUE,
    last_fallback: str = "",
) -> tuple[Path, Path | None]:
    """Write `action-inputs.yaml` (and companion custom catalog YAML if needed) under `dest_dir`.

    Returns `(action_inputs_path, catalog_path_or_none)`.
    """
    out_dir = Path(dest_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    chains = action_model_chains({
        "model": primary_override,
        "default-model": default_model,
        "critical-model": critical_model,
        "light-model": light_model,
        "default-fallback-model": default_fallback,
        "critical-fallback-model": critical_fallback,
        "last-fallback-model": last_fallback,
    })

    # Collect origins and custom catalog rows needed for any anthropic/... or openai/... entries.
    needed_providers: list[str] = []
    seen_providers: set[str] = set()
    custom_catalog_rows: list[dict[str, str]] = []
    seen_catalog_models: set[str] = set()

    for entries in chains.values():
        for model_id in entries:
            provider_prefix = model_id.split("/", 1)[0] if "/" in model_id else ""
            spec = PROVIDER_SPECS.get(provider_prefix)
            if spec is not None and provider_prefix not in seen_providers:
                seen_providers.add(provider_prefix)
                needed_providers.append(provider_prefix)
            base_model = _strip_effort(model_id)
            if base_model in seen_catalog_models:
                continue
            if provider_prefix in ("anthropic", "openai") and spec is not None:
                seen_catalog_models.add(base_model)
                custom_catalog_rows.append(
                    {
                        "model": base_model,
                        "wire-format": spec["wire-format"],
                        "origin": spec["origin"],
                        "credential-env": spec["credential-env"],
                    }
                )
    # An operator config file can name an `opencode/` model without a `providers` entry of its own.
    if "opencode" not in seen_providers:
        needed_providers.append("opencode")

    catalog_path: Path | None = None
    catalog_filename = "action-inputs-catalog.yaml"
    if custom_catalog_rows:
        catalog_path = out_dir / catalog_filename
        cat_lines = ["models:"]
        for row in custom_catalog_rows:
            cat_lines.append(f"  - model: {_yaml_str(row['model'])}")
            cat_lines.append(f"    wire-format: {_yaml_str(row['wire-format'])}")
            cat_lines.append(f"    origin: {_yaml_str(row['origin'])}")
            cat_lines.append(f"    credential-env: {_yaml_str(row['credential-env'])}")
        cat_lines.append("")
        _write_text_nofollow(catalog_path, "\n".join(cat_lines))

    lines: list[str] = ["version: 1"]

    has_plugins = bool(catalog_path) or (not allow_bash)
    if has_plugins:
        lines.append("plugins:")
        if catalog_path is not None:
            lines.append("  load:")
            lines.append(f"    - catalog: {_yaml_str(catalog_filename)}")
        if not allow_bash:
            lines.append("  tools:")
            lines.append("    disable:")
            lines.append("      - shell")

    raw_timeout = str(timeout_minutes).strip()
    if raw_timeout:
        try:
            parsed_timeout = int(raw_timeout)
        except ValueError:
            common.warn(f"Ignoring invalid timeout-minutes value {raw_timeout!r}; using harness default.")
            parsed_timeout = 0
        if parsed_timeout > 0:
            lines.append("settings:")
            lines.append("  budget:")
            lines.append(f"    run-time: {_yaml_str(f'{parsed_timeout}m')}")

    if needed_providers:
        lines.append("providers:")
        for provider_key in needed_providers:
            spec = PROVIDER_SPECS[provider_key]
            lines.append(f"  - id: {spec['id']}")
            lines.append(f"    origin: {_yaml_str(spec['origin'])}")
            if "credential-env" in spec:
                lines.append(f"    credential-env: {_yaml_str(spec['credential-env'])}")

    if chains:
        lines.append("models:")
        lines.append("  chains:")
        for tier, entries in chains.items():
            lines.append(f"    {tier}:")
            for entry in entries:
                lines.append(f"      - {_yaml_str(entry)}")

    lines.append("")
    inputs_path = out_dir / "action-inputs.yaml"
    _write_text_nofollow(inputs_path, "\n".join(lines))
    return inputs_path, catalog_path


def forward_kernel_warnings(stderr_text: str, *, env: Mapping[str, str] | None = None) -> list[str]:
    """Forward every `bytemark-review: warning:` line to ::warning:: and GITHUB_STEP_SUMMARY (68.S1)."""
    warnings: list[str] = []
    for raw_line in stderr_text.splitlines():
        if raw_line.startswith(KERNEL_WARNING_PREFIX):
            body = raw_line[len(KERNEL_WARNING_PREFIX) :].strip()
            if body:
                safe_body = collect_logs.redact_text(body, env=env)
                common.warn(safe_body)
                warnings.append(safe_body)

    if warnings:
        lines = ["### ByteMark harness warnings", ""]
        for warning in warnings:
            lines.append(f"- {warning}")
        lines.append("")
        lines.append("")
        common.append_step_summary("\n".join(lines), env=env)
    return warnings


def model_inputs_from_env(env: Mapping[str, str]) -> dict[str, str]:
    """Return each model Action input's effective value, keyed by input name."""
    return {name: common.env_str(env, var, default) for name, var, default in MODEL_INPUTS}


class StartupError(NamedTuple):
    """A known harness start failure. `source`, `tier` and `index` say which `models.chains` entry is unknown."""

    name: str
    source: str = ""
    tier: str = ""
    index: int = 0


def _read_startup_error(path: str | Path) -> StartupError | None:
    """Return the failure that the harness wrote to `path`, or None unless each field is exactly as expected."""
    try:
        fd = os.open(path, os.O_RDONLY | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_NOFOLLOW", 0))
        try:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                return None
            data = os.read(fd, MAX_STARTUP_ERROR_BYTES + 1)
        finally:
            os.close(fd)
        if len(data) > MAX_STARTUP_ERROR_BYTES:
            return None
        raw = json.loads(data.decode("utf-8"))
    except (OSError, ValueError):  # quiet-ok: with no usable file, the job shows the harness error without advice
        return None
    if not isinstance(raw, dict) or type(raw.get("version")) is not int or raw["version"] != STARTUP_ERROR_VERSION:
        return None
    name = raw.get("name")
    if name == MISSING_BASE_COMMIT and raw.keys() == {"version", "name"}:
        return StartupError(MISSING_BASE_COMMIT)
    if name != UNKNOWN_MODEL or raw.keys() != {"version", "name", "source", "tier", "index"}:
        return None
    source, tier, index = raw["source"], raw["tier"], raw["index"]
    if (
        source not in (ACTION_INPUTS_SOURCE, OPERATOR_FILE_SOURCE)
        or not isinstance(tier, str)
        or not re.fullmatch(r"[a-z][a-z0-9-]*", tier)
        or type(index) is not int
        or index < 0
    ):
        return None
    return StartupError(UNKNOWN_MODEL, source, tier, index)


def harness_start_guidance(returncode: int, startup_error_file: str | Path | None, model_inputs: Mapping[str, str]) -> str:
    """Return the workflow setting to change for a known harness start failure, or "".

    Only exit status 2 counts, and only `startup_error_file` names the failure. Its `models.chains` slot
    picks the inputs to name. The advice holds no text from the file.
    """
    if returncode != HARNESS_EXIT_INVALID_INPUT or startup_error_file is None:
        return ""
    error = _read_startup_error(startup_error_file)
    if error is None:
        return ""
    if error.name == MISSING_BASE_COMMIT:
        return (
            "The checkout does not contain the pull request's base commit. "
            "Set `fetch-depth: 0` on the `actions/checkout` step."
        )
    if error.source == OPERATOR_FILE_SOURCE:
        return (
            "The harness has no model catalog that lists a model in the operator config file. Change it there "
            "to a model that the harness supports, or set `engine: opencode`, which does not read that file."
        )
    chain = action_model_chains(model_inputs).get(error.tier, [])
    if error.index >= len(chain):
        return ""
    holders = [f"`{name}`" for name, value in model_inputs.items() if value.strip() == chain[error.index]]
    if len(holders) == 1:
        names, noun, pronoun = holders[0], "input", "it"
    else:
        names, noun, pronoun = ", ".join(holders[:-1]) + f" and {holders[-1]}", "inputs", "them"
    return (
        f"The harness has no model catalog that lists the model in the {names} {noun}. Change {pronoun} to a "
        "model that the harness supports, or set `engine: opencode` to run it with OpenCode."
    )


def shell_state_from_result(raw_shell: Any) -> sandbox.ShellState:
    """Validate and parse the `shell` object recorded by the harness `json-file` sink."""
    if not isinstance(raw_shell, Mapping):
        raise ValueError(f"Harness result 'shell' must be a JSON object, got {type(raw_shell).__name__}.")
    state = raw_shell.get("state")
    if state == "on":
        extra = set(raw_shell.keys()) - {"state"}
        if extra:
            raise ValueError(f"Harness result 'shell' with state 'on' has unexpected keys: {sorted(extra)}.")
        return sandbox.SHELL_ON
    if state == "denied":
        extra = set(raw_shell.keys()) - {"state", "reason"}
        if extra:
            raise ValueError(f"Harness result 'shell' with state 'denied' has unexpected keys: {sorted(extra)}.")
        reason = raw_shell.get("reason")
        if not isinstance(reason, str) or not reason:
            raise ValueError("Harness result 'shell' with state 'denied' requires a non-empty 'reason'.")
        try:
            denial = sandbox.ShellDenial(reason)
        except ValueError as exc:
            raise ValueError(f"Unknown harness shell denial reason {reason!r}.") from exc
        return sandbox.ShellState(denial)
    raise ValueError(f"Invalid harness result shell state {state!r}; expected 'on' or 'denied'.")


def normalize_harness_result(
    raw_result: Mapping[str, Any],
    *,
    door: str = "unspecified",
) -> dict[str, Any]:
    """Validate `schema_version` and `shell`, strip the kernel's keys, and normalize via `validate_and_normalize_result`."""
    if not isinstance(raw_result, Mapping):
        raise ValueError("Harness result must be a JSON object.")
    schema_version = raw_result.get("schema_version")
    if type(schema_version) is not int or schema_version != SUPPORTED_SCHEMA_VERSION:
        raise ValueError(
            f"Unsupported or missing harness result schema_version {schema_version!r} "
            f"(expected integer {SUPPORTED_SCHEMA_VERSION})."
        )
    if "shell" not in raw_result:
        raise ValueError("Harness result is missing required 'shell' state object.")
    shell_state = shell_state_from_result(raw_result["shell"])

    block = {k: v for k, v in raw_result.items() if k not in ("schema_version", "shell", ACCEPTED_MODEL_KEY)}
    return run_opencode.validate_and_normalize_result(block, door=door, shell_state=shell_state)


def _attempt_summary_size(path: Path) -> int:
    """Return the size of the attempt summary at `path`, or 0 when it is not a regular file."""
    try:
        st = os.lstat(path)
    except OSError:  # quiet-ok: the harness creates the file only when it records a model attempt
        return 0
    return st.st_size if stat.S_ISREG(st.st_mode) else 0


def parse_accepted_model(summary_text: str) -> str | None:
    """Extract the last accepted (`ok`) model ID from the kernel-written attempt summary Markdown table."""
    accepted: str | None = None
    for raw_line in summary_text.splitlines():
        match = ATTEMPT_SUMMARY_OK_ROW_RE.match(raw_line.strip())
        if match:
            candidate = match.group(1).strip()
            if MODEL_ID_RE.match(candidate):
                accepted = candidate
    return accepted


def _accepted_model(raw_result: Mapping[str, Any], run_output_dir: str, env: Mapping[str, str]) -> str:
    """Return the model that wrote the accepted review, or 'harness' when the harness does not name a valid one.

    A harness release that writes no `accepted_model` key is read through its attempt summary table instead.
    """
    if ACCEPTED_MODEL_KEY not in raw_result:
        return _read_model_from_attempt_summary(run_output_dir, env)
    model = raw_result[ACCEPTED_MODEL_KEY]
    if isinstance(model, str) and MODEL_ID_RE.fullmatch(model):
        return model
    common.warn(f"The harness result has an invalid '{ACCEPTED_MODEL_KEY}' value, so `model-used` is 'harness'.")
    return "harness"


def _read_model_from_attempt_summary(run_output_dir: str, env: Mapping[str, str]) -> str:
    """Read the last `ok` model from the kernel's attempt summary table, falling back to 'harness'."""
    explicit = common.env_str(env, "ATTEMPT_SUMMARY_FILE")
    summary_path: Path | None = None
    if explicit:
        summary_path = Path(explicit)
    elif run_output_dir:
        summary_path = Path(run_output_dir) / "attempt-summary.md"
    if summary_path is not None and not summary_path.is_symlink() and summary_path.is_file():
        try:
            text = summary_path.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            common.warn(f"Could not read harness attempt summary '{summary_path}': {exc}")
            return "harness"
        model = parse_accepted_model(text)
        if model:
            return model
    return "harness"


def _harness_subprocess_env(source: Mapping[str, str], *, pass_github_token: bool) -> dict[str, str]:
    """Build the environment passed to `bytemark-review`, withholding GitHub tokens unless `--pr` is set."""
    sub_env = dict(source)
    for var in STRIPPED_HARNESS_ENV_VARS:
        sub_env.pop(var, None)
    if pass_github_token:
        token = common.github_token(source)
        if token:
            sub_env["GH_TOKEN"] = token
    else:
        sub_env.pop("GH_TOKEN", None)
        sub_env.pop("GITHUB_TOKEN", None)
    return sub_env


def _path_within(candidate: str, root: str) -> str | None:
    """If `candidate` is equal to or inside `root`, return the relative path, else None."""
    if candidate == root:
        return "."
    prefix = root if root.endswith(os.sep) else root + os.sep
    if candidate.startswith(prefix):
        return candidate[len(prefix) :]
    return None


def _resolve_outside_repo(
    candidate: str | Path,
    *,
    repo_root: str | Path,
    raw_path: str,
    label: str = "staging directory",
    allow_final_symlink: bool = False,
    subject: str | None = None,
) -> Path:
    """Walk `candidate` in POSIX component order, resolving symlinks before `..`, and reject any step inside `repo_root`."""
    candidate_str = str(candidate)
    owner = f"operator-config-file '{raw_path}'" if subject is None else subject
    if not candidate_str or "\x00" in candidate_str:
        raise HarnessError(
            f"Unsafe {label} for {owner}: path {candidate_str!r} is empty or contains NUL."
        )

    repo_abs = os.path.abspath(str(repo_root))
    repo_real = os.path.realpath(repo_abs)

    def _reject_if_in_repo(path_str: str) -> None:
        if _path_within(path_str, repo_real) is not None or _path_within(path_str, repo_abs) is not None:
            raise HarnessError(
                f"Unsafe {label} for {owner}: "
                f"'{candidate}' resolves inside repository workspace '{repo_root}'."
            )

    if os.path.isabs(candidate_str):
        cur = os.sep
        queue: deque[str] = deque(part for part in candidate_str.split(os.sep) if part)
    else:
        cur = os.path.realpath(os.getcwd())
        _reject_if_in_repo(cur)
        queue = deque(part for part in candidate_str.split(os.sep) if part)

    _reject_if_in_repo(cur)
    missing_started = False
    hops = 0

    while queue:
        part = queue.popleft()
        if part == ".":
            if not missing_started and queue:
                try:
                    st = os.lstat(cur)
                except OSError as exc:
                    raise HarnessError(
                        f"Unsafe {label} for {owner}: could not inspect '{cur}': {exc}"
                    ) from exc
                if not stat.S_ISDIR(st.st_mode):
                    raise HarnessError(
                        f"Unsafe {label} for {owner}: '{cur}' is not a directory."
                    )
            continue

        if part == "..":
            if missing_started:
                raise HarnessError(
                    f"Unsafe {label} for {owner}: "
                    f"'{candidate}' traverses '..' through non-existent path '{cur}'."
                )
            try:
                st = os.lstat(cur)
            except OSError as exc:
                raise HarnessError(
                    f"Unsafe {label} for {owner}: could not inspect '{cur}': {exc}"
                ) from exc
            if not stat.S_ISDIR(st.st_mode):
                raise HarnessError(
                    f"Unsafe {label} for {owner}: "
                    f"'{candidate}' traverses '..' through non-directory '{cur}'."
                )
            cur = os.path.dirname(cur) or os.sep
            _reject_if_in_repo(cur)
            continue

        if missing_started:
            cur = os.path.join(cur, part)
            _reject_if_in_repo(cur)
            continue

        try:
            parent_st = os.lstat(cur)
        except OSError as exc:
            raise HarnessError(
                f"Unsafe {label} for {owner}: could not inspect '{cur}': {exc}"
            ) from exc
        if not stat.S_ISDIR(parent_st.st_mode):
            raise HarnessError(
                f"Unsafe {label} for {owner}: "
                f"intermediate component '{cur}' is not a directory."
            )

        next_path = os.path.join(cur, part)
        try:
            st = os.lstat(next_path)
        except FileNotFoundError:  # quiet-ok: leaf components of a not-yet-created path are expected to be absent
            missing_started = True
            cur = next_path
            _reject_if_in_repo(cur)
            continue
        except OSError as exc:
            raise HarnessError(
                f"Unsafe {label} for {owner}: could not inspect '{next_path}': {exc}"
            ) from exc

        if stat.S_ISLNK(st.st_mode):
            if not queue and not allow_final_symlink:
                raise HarnessError(
                    f"Unsafe {label} for {owner}: '{candidate}' must not be a symlink."
                )
            hops += 1
            if hops > MAX_SYMLINK_HOPS:
                raise HarnessError(
                    f"Unsafe {label} for {owner}: "
                    f"'{candidate}' exceeded maximum symlink depth ({MAX_SYMLINK_HOPS})."
                )
            try:
                target = os.readlink(next_path)
            except OSError as exc:
                raise HarnessError(
                    f"Unsafe {label} for {owner}: could not read symlink '{next_path}': {exc}"
                ) from exc
            target_parts = [seg for seg in target.split(os.sep) if seg]
            if os.path.isabs(target):
                cur = os.sep
            for seg in reversed(target_parts):
                queue.appendleft(seg)
            _reject_if_in_repo(cur)
            continue

        cur = next_path
        _reject_if_in_repo(cur)
        if queue and not stat.S_ISDIR(st.st_mode):
            raise HarnessError(
                f"Unsafe {label} for {owner}: "
                f"intermediate component '{cur}' is not a directory."
            )

    _reject_if_in_repo(cur)
    return Path(cur)


def _validate_stage_parent_outside_repo(
    candidate: str | Path,
    *,
    repo_root: str | Path,
    raw_path: str,
    subject: str | None = None,
) -> Path:
    """Ensure `candidate` and every prefix/symlink along it resolve strictly outside `repo_root`."""
    return _resolve_outside_repo(
        candidate,
        repo_root=repo_root,
        raw_path=raw_path,
        label="staging directory",
        allow_final_symlink=False,
        subject=subject,
    )


def _validate_trusted_skills_dir(isolated_home: str, *, repo_root: str | Path) -> Path:
    """Validate the isolated home's skills root as the trusted read-only directory."""
    if not isolated_home:
        raise HarnessError("ISOLATED_HOME is required to forward scan results.")
    normalized = os.path.normpath(os.path.abspath(isolated_home))
    parent = os.path.dirname(normalized) or os.sep
    home_name = os.path.basename(normalized)
    if not home_name or home_name in (".", ".."):
        raise HarnessError(f"Invalid trusted skills directory '{isolated_home}'.")
    # Resolve symlinks in every parent component first so a relocated RUNNER_TEMP works.
    resolved_parent = _resolve_outside_repo(
        os.path.realpath(parent),
        repo_root=repo_root,
        raw_path=isolated_home,
        label="trusted skills directory",
        subject="trusted skills",
    )
    current = resolved_parent
    st = None
    for part in (home_name, ".config", "opencode", "skills"):
        current = os.path.join(current, part)
        try:
            st = os.lstat(current)
        except OSError as exc:
            raise HarnessError(
                f"Invalid trusted skills directory '{isolated_home}': '{current}': {exc}"
            ) from exc
        if stat.S_ISLNK(st.st_mode):
            raise HarnessError(
                f"Unsafe trusted skills directory '{isolated_home}': '{current}' must not be a symlink."
            )
        if part != "skills" and not stat.S_ISDIR(st.st_mode):
            raise HarnessError(
                f"Invalid trusted skills directory '{isolated_home}': '{current}' is not a directory."
            )
    if st is None or not stat.S_ISDIR(st.st_mode):
        raise HarnessError(f"Invalid trusted skills directory '{isolated_home}': not a directory.")
    resolved = Path(current)
    # Re-check the resolved skills path against the checkout: the isolated home could be the repo.
    checked = _resolve_outside_repo(
        str(resolved),
        repo_root=repo_root,
        raw_path=isolated_home,
        label="trusted skills directory",
        subject="trusted skills",
    )
    if str(checked) != str(resolved):
        raise HarnessError(
            f"Unsafe trusted skills directory '{isolated_home}': path must not traverse a symlink."
        )
    for dirpath, dirnames, filenames in os.walk(str(resolved), followlinks=False):
        for name in dirnames + filenames:
            entry_path = os.path.join(dirpath, name)
            if os.path.islink(entry_path):
                raise HarnessError(
                    f"Unsafe trusted skills directory '{isolated_home}': '{entry_path}' is a symlink."
                )
    return resolved


def _normalize_scan_metadata(raw_statuses: str, raw_phase: str | None) -> dict[str, Any]:
    """Validate SCAN_STATUSES and SCAN_PHASE into fixed-shape bounded metadata."""
    if not raw_statuses.strip():
        parsed: Any = []
    else:
        try:
            parsed = json.loads(raw_statuses)
        except json.JSONDecodeError as exc:
            raise HarnessError(f"Invalid SCAN_STATUSES JSON: {exc}") from exc
        if not isinstance(parsed, list):
            raise HarnessError("Invalid SCAN_STATUSES: expected a JSON array.")
    if len(parsed) > MAX_SCAN_STATUSES:
        raise HarnessError(
            f"Invalid SCAN_STATUSES: {len(parsed)} entries exceed the maximum of {MAX_SCAN_STATUSES}."
        )
    statuses: list[dict[str, Any]] = []
    for idx, item in enumerate(parsed):
        if not isinstance(item, dict):
            raise HarnessError(f"Invalid SCAN_STATUSES entry {idx}: expected an object.")
        skill = item.get("skill")
        scan_id = item.get("scan")
        if not isinstance(skill, str) or not common.is_valid_segment(skill):
            raise HarnessError(f"Invalid SCAN_STATUSES entry {idx}: invalid `skill`.")
        if not isinstance(scan_id, str) or not common.is_valid_segment(scan_id):
            raise HarnessError(f"Invalid SCAN_STATUSES entry {idx}: invalid `scan`.")
        outcome = item.get("outcome")
        if not isinstance(outcome, str) or not outcome:
            outcome = "failed"
        if not re.fullmatch(r"[a-z0-9-]{1,32}", outcome):
            raise HarnessError(f"Invalid SCAN_STATUSES entry {idx}: invalid `outcome`.")

        def _int_field(value: Any, name: str, *, allow_negative: bool = False) -> int:
            if isinstance(value, bool) or not isinstance(value, int):
                raise HarnessError(
                    f"Invalid SCAN_STATUSES entry {idx}: `{name}` must be an integer."
                )
            if not allow_negative and value < 0:
                raise HarnessError(
                    f"Invalid SCAN_STATUSES entry {idx}: `{name}` must not be negative."
                )
            return int(value)

        exit_code = _int_field(item.get("exit_code", 0), "exit_code", allow_negative=True)
        seconds = _int_field(item.get("seconds", 0), "seconds")
        raw_reason = item.get("reason", "")
        reason = scans.sanitize_reason(raw_reason if isinstance(raw_reason, str) else "")
        reason = reason[:MAX_SCAN_REASON_CHARS]
        raw_records = item.get("records")
        if raw_records is None:
            raw_records = {}
        if not isinstance(raw_records, dict):
            raise HarnessError(f"Invalid SCAN_STATUSES entry {idx}: `records` must be an object.")
        records = {
            key: _int_field(raw_records.get(key, 0), f"records.{key}")
            for key in ("emitted", "kept", "shortened", "over_budget", "oversize", "invalid")
        }
        statuses.append(
            {
                "skill": skill,
                "scan": scan_id,
                "outcome": outcome,
                "exit_code": exit_code,
                "seconds": seconds,
                "reason": reason,
                "records": records,
            }
        )
    if raw_phase is None:
        phase = "done"
    else:
        phase = "done" if raw_phase.strip() == "done" else "failed"
    return {"version": SCAN_METADATA_VERSION, "phase": phase, "statuses": statuses}


def write_scan_metadata(
    stage_dir: str | Path,
    metadata: Mapping[str, Any],
    *,
    repo_root: str | Path,
) -> Path:
    """Write fixed-shape scan metadata JSON into a validated staging directory outside the repository."""
    text = json.dumps(metadata, separators=(",", ":"), ensure_ascii=False)
    if len(text.encode("utf-8")) > MAX_SCAN_METADATA_BYTES:
        raise HarnessError(
            f"Scan metadata exceeds the {MAX_SCAN_METADATA_BYTES}-byte cap."
        )
    validated_stage = _validate_stage_parent_outside_repo(
        stage_dir,
        repo_root=repo_root,
        raw_path=str(stage_dir),
        subject="scan metadata staging directory",
    )
    os.makedirs(validated_stage, exist_ok=True)
    validated_stage = _validate_stage_parent_outside_repo(
        validated_stage,
        repo_root=repo_root,
        raw_path=str(stage_dir),
        subject="scan metadata staging directory",
    )
    metadata_path = validated_stage / SCAN_METADATA_FILENAME
    _write_text_nofollow(metadata_path, text)
    return metadata_path


def _validate_run_output_tree(
    candidate: str | Path,
    *,
    repo_root: str | Path,
    raw_path: str,
) -> tuple[Path, Path]:
    """Validate `candidate` and every writable directory/file descendant under it outside `repo_root`."""
    validated_root = _validate_stage_parent_outside_repo(candidate, repo_root=repo_root, raw_path=raw_path)
    dir_specs = (
        (validated_root, "output directory"),
        (validated_root / "bin", "binary output directory"),
        (validated_root / "config", "staging directory"),
        (validated_root / "out", "harness output directory"),
    )
    validated_stage = validated_root / "config"
    for dir_path, label in dir_specs:
        resolved = _resolve_outside_repo(
            dir_path,
            repo_root=repo_root,
            raw_path=raw_path,
            label=label,
            allow_final_symlink=False,
        )
        if resolved.exists() and not resolved.is_dir():
            raise HarnessError(
                f"Unsafe {label} for operator-config-file '{raw_path}': '{dir_path}' is not a directory."
            )
        if label == "staging directory":
            validated_stage = resolved

    file_specs = (
        (validated_stage / "action-inputs.yaml", "generated action-inputs file"),
        (validated_stage / "action-inputs-catalog.yaml", "generated action-inputs catalog file"),
        (validated_root / "attempt-summary.md", "attempt summary file"),
        (validated_root / "harness.err", "harness stderr log file"),
        (validated_root / "harness.out", "harness stdout log file"),
        (validated_root / "harness.err.raw", "unredacted harness stderr log file"),
        (validated_root / "harness.out.raw", "unredacted harness stdout log file"),
        (validated_root / "out" / "result.json", "harness result file"),
        (validated_root / "out" / "review-body.md", "harness review body file"),
    )
    for file_path, label in file_specs:
        resolved_file = _resolve_outside_repo(
            file_path,
            repo_root=repo_root,
            raw_path=raw_path,
            label=label,
            allow_final_symlink=False,
        )
        try:
            st = os.lstat(str(resolved_file))
        except FileNotFoundError:  # quiet-ok: absent output destination is safe
            continue
        except OSError as exc:
            raise HarnessError(
                f"Unsafe {label} for operator-config-file '{raw_path}': cannot inspect '{file_path}': {exc}"
            ) from exc
        if not stat.S_ISREG(st.st_mode):
            raise HarnessError(
                f"Unsafe {label} for operator-config-file '{raw_path}': '{file_path}' is not a regular file."
            )
        if st.st_nlink > 1:
            raise HarnessError(
                f"Unsafe {label} for operator-config-file '{raw_path}': '{file_path}' is multiply linked."
            )
    return validated_root, validated_stage


def _create_private_stage_dir(
    stage_dir: str | Path,
    *,
    repo_root: str | Path,
    raw_path: str,
) -> Path:
    """Validate `stage_dir` is outside `repo_root` and create a fresh `0o700` staging directory inside it."""
    validated_stage = _validate_stage_parent_outside_repo(stage_dir, repo_root=repo_root, raw_path=raw_path)
    os.makedirs(validated_stage, exist_ok=True)
    validated_stage = _validate_stage_parent_outside_repo(validated_stage, repo_root=repo_root, raw_path=raw_path)
    private_dir = Path(tempfile.mkdtemp(prefix="bytemark-opcfg-", dir=str(validated_stage)))
    os.chmod(private_dir, 0o700)
    return _validate_stage_parent_outside_repo(private_dir, repo_root=repo_root, raw_path=raw_path)


def _write_staged_file_exclusive(private_dir: Path, rel_posix: str, data: bytes) -> Path:
    """Create intermediate directories and write `data` exclusively at `0o600` inside `private_dir`."""
    segments = [seg for seg in rel_posix.split("/") if seg != "."]
    if not segments or any(seg in ("", "..") for seg in segments):
        raise HarnessError(f"Invalid staged relative path '{rel_posix}'.")

    cur = private_dir
    for seg in segments[:-1]:
        cur = cur / seg
        if cur.is_symlink():
            raise HarnessError(f"Unsafe symlink encountered in private staging directory: '{cur}'.")
        if not cur.exists():
            os.mkdir(cur, 0o700)
            os.chmod(cur, 0o700)
        elif not cur.is_dir():
            raise HarnessError(f"Non-directory encountered in private staging directory: '{cur}'.")

    target = cur / segments[-1]
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(str(target), flags, 0o600)
    try:
        if hasattr(os, "fchmod"):
            os.fchmod(fd, 0o600)
        with os.fdopen(fd, "wb") as fh:
            fd = -1
            fh.write(data)
    finally:
        if fd >= 0:
            os.close(fd)
    return target


class _YamlSubsetError(ValueError):
    """Raised when operator YAML or Markdown front matter uses malformed or unsupported syntax."""


_BLOCK_SCALAR_HEADER_RE = re.compile(r"^([|>])(?:([+-])([1-9])?|([1-9])([+-])?)?(?:[ \t]+(?:#.*)?|[ \t]*)$")
_YAML_ESCAPES: dict[str, str] = {
    "0": "\x00",
    "a": "\x07",
    "b": "\x08",
    "t": "\t",
    "\t": "\t",
    "n": "\n",
    "v": "\x0b",
    "f": "\x0c",
    "r": "\r",
    "e": "\x1b",
    " ": " ",
    '"': '"',
    "/": "/",
    "\\": "\\",
}


class _YamlSubsetParser:
    """Fail-closed bounded YAML 1.2 subset parser (stdlib-only) matching the harness loader's trust boundary.

    Supports block mappings/sequences, flow mappings/sequences, single/double-quoted scalars, plain scalars,
    literal/folded block scalars (`|`, `|-`, `|+`, `>`, `>-`, `>+`), comments, and optional single-document
    `---`/`...` markers. Fails closed on anchors, aliases, merge keys, tags, complex keys, directives,
    duplicate keys, multi-document streams, tabs in indentation, unclosed delimiters, or budget overflow.
    """

    def __init__(self, text: str) -> None:
        normalized = text.replace("\r\n", "\n").replace("\r", "\n")
        self._lines = normalized.split("\n")
        self._idx = 0
        self._nodes = 0

    def _bump_node(self) -> None:
        self._nodes += 1
        if self._nodes > YAML_MAX_NODES:
            raise _YamlSubsetError(f"YAML parse budget exceeded (more than {YAML_MAX_NODES} nodes).")

    @staticmethod
    def _line_indent(line: str, line_no: int) -> int:
        indent = 0
        for ch in line:
            if ch == " ":
                indent += 1
            elif ch == "\t":
                raise _YamlSubsetError(f"Tab indentation is not allowed in YAML (line {line_no}).")
            else:
                break
        return indent

    @staticmethod
    def _is_doc_marker(stripped: str, marker: str) -> bool:
        if stripped == marker:
            return True
        if stripped.startswith(marker) and len(stripped) > len(marker) and stripped[len(marker)] in (" ", "\t"):
            rest = stripped[len(marker) :].lstrip(" \t")
            return not rest or rest.startswith("#")
        return False

    @staticmethod
    def _check_forbidden_prefix(content: str, line_no: int) -> None:
        if not content:
            return
        first = content[0]
        if first in ("&", "*", "!", "%", "@", "`"):
            raise _YamlSubsetError(f"Unsupported YAML syntax '{first}' at line {line_no}.")
        if first == "?" and (len(content) == 1 or content[1] in (" ", "\t")):
            raise _YamlSubsetError(f"Unsupported complex YAML mapping key '?' at line {line_no}.")

    @staticmethod
    def _strip_comment(text: str) -> str:
        """Strip a YAML `# ...` comment from a plain (unquoted) scalar."""
        for idx, ch in enumerate(text):
            if ch == "#" and (idx == 0 or text[idx - 1] in (" ", "\t")):
                return text[:idx].rstrip(" \t")
        return text.rstrip(" \t")

    @staticmethod
    def _find_block_colon(content: str) -> int | None:
        if not content or content[0] in ("{", "["):
            return None
        in_single = False
        in_double = False
        escaped = False
        idx = 0
        n = len(content)
        while idx < n:
            ch = content[idx]
            if in_double:
                if escaped:
                    escaped = False
                elif ch == "\\":
                    escaped = True
                elif ch == '"':
                    in_double = False
            elif in_single:
                if ch == "'":
                    if idx + 1 < n and content[idx + 1] == "'":
                        idx += 2
                        continue
                    in_single = False
            else:
                if ch == '"':
                    in_double = True
                elif ch == "'":
                    in_single = True
                elif ch == "#" and (idx == 0 or content[idx - 1] in (" ", "\t")):
                    return None
                elif ch == ":" and (idx + 1 == n or content[idx + 1] in (" ", "\t")):
                    return idx
            idx += 1
        return None

    def _skip_blanks_and_comments(self) -> None:
        while self._idx < len(self._lines):
            line = self._lines[self._idx]
            stripped = line.lstrip(" \t")
            if not stripped:
                self._idx += 1
                continue
            if stripped.startswith("#"):
                self._idx += 1
                continue
            break

    @staticmethod
    def _decode_double_quoted_at(text: str, pos: int, line_no: int) -> tuple[str, int]:
        assert text[pos] == '"'
        pos += 1
        out: list[str] = []
        n = len(text)
        while pos < n:
            ch = text[pos]
            if ch == '"':
                return "".join(out), pos + 1
            if ch == "\\":
                pos += 1
                if pos >= n:
                    raise _YamlSubsetError(f"Unterminated escape in double-quoted string at line {line_no}.")
                esc = text[pos]
                if esc in ("\n", "\r"):
                    raise _YamlSubsetError(f"Multiline double-quoted scalars are not supported at line {line_no}.")
                if esc in _YAML_ESCAPES:
                    out.append(_YAML_ESCAPES[esc])
                    pos += 1
                elif esc in ("x", "u", "U"):
                    width = {"x": 2, "u": 4, "U": 8}[esc]
                    hex_part = text[pos + 1 : pos + 1 + width]
                    if len(hex_part) != width or not all(c in "0123456789abcdefABCDEF" for c in hex_part):
                        raise _YamlSubsetError(f"Invalid \\{esc} escape in double-quoted string at line {line_no}.")
                    code_point = int(hex_part, 16)
                    if 0xD800 <= code_point <= 0xDFFF or code_point > 0x10FFFF:
                        raise _YamlSubsetError(f"Invalid Unicode scalar in escape at line {line_no}.")
                    out.append(chr(code_point))
                    pos += 1 + width
                else:
                    raise _YamlSubsetError(f"Unsupported escape '\\{esc}' in double-quoted string at line {line_no}.")
                continue
            if ch in ("\n", "\r"):
                raise _YamlSubsetError(f"Multiline double-quoted scalars are not supported at line {line_no}.")
            out.append(ch)
            pos += 1
        raise _YamlSubsetError(f"Unterminated double-quoted string at line {line_no}.")

    @staticmethod
    def _decode_single_quoted_at(text: str, pos: int, line_no: int) -> tuple[str, int]:
        assert text[pos] == "'"
        pos += 1
        out: list[str] = []
        n = len(text)
        while pos < n:
            ch = text[pos]
            if ch == "'":
                if pos + 1 < n and text[pos + 1] == "'":
                    out.append("'")
                    pos += 2
                    continue
                return "".join(out), pos + 1
            if ch in ("\n", "\r"):
                raise _YamlSubsetError(f"Multiline single-quoted scalars are not supported at line {line_no}.")
            out.append(ch)
            pos += 1
        raise _YamlSubsetError(f"Unterminated single-quoted string at line {line_no}.")

    def _parse_scalar_token(
        self, raw: str, line_no: int, *, is_key: bool = False, in_flow: bool = False
    ) -> Any:
        self._bump_node()
        text = raw.strip(" \t")
        if not text:
            return None
        self._check_forbidden_prefix(text, line_no)
        if text[0] == '"':
            val, end = self._decode_double_quoted_at(text, 0, line_no)
            tail = text[end:].lstrip(" \t")
            if tail and not tail.startswith("#"):
                raise _YamlSubsetError(f"Unexpected trailing characters after double-quoted scalar at line {line_no}.")
            return val
        if text[0] == "'":
            val, end = self._decode_single_quoted_at(text, 0, line_no)
            tail = text[end:].lstrip(" \t")
            if tail and not tail.startswith("#"):
                raise _YamlSubsetError(f"Unexpected trailing characters after single-quoted scalar at line {line_no}.")
            return val
        plain = self._strip_comment(text)
        if not plain:
            return None
        self._check_forbidden_prefix(plain, line_no)
        if plain[0] in (",", "]", "}", "|", ">"):
            raise _YamlSubsetError(f"Unexpected YAML indicator '{plain[0]}' in plain scalar at line {line_no}.")
        if plain == "-" or plain.startswith(("- ", "-\t")):
            raise _YamlSubsetError(f"Invalid plain scalar starting with '-' at line {line_no}.")
        if ": " in plain or ":\t" in plain or plain.endswith(":"):
            raise _YamlSubsetError(f"Invalid mapping indicator ':' in plain scalar at line {line_no}.")
        if " #" in plain or "\t#" in plain:
            raise _YamlSubsetError(f"Invalid comment marker '#' in plain scalar at line {line_no}.")
        if in_flow and any(ch in plain for ch in (",", "[", "]", "{", "}")):
            raise _YamlSubsetError(f"Unexpected flow indicator in plain scalar at line {line_no}.")
        if any(ch in plain for ch in ("\x00",)):
            raise _YamlSubsetError(f"NUL byte is not allowed in YAML scalar at line {line_no}.")
        if not is_key:
            if plain in ("null", "~"):
                return None
            if plain == "true":
                return True
            if plain == "false":
                return False
        return plain

    def _parse_block_scalar(self, parent_indent: int, header: str, line_no: int) -> str:
        self._bump_node()
        match = _BLOCK_SCALAR_HEADER_RE.match(header)
        if match is None:
            raise _YamlSubsetError(f"Invalid block scalar header {header!r} at line {line_no}.")
        style = match.group(1)
        chomp = match.group(2) or match.group(5) or "clip"
        indent_digit = match.group(3) or match.group(4)
        explicit_indent = int(indent_digit) if indent_digit else None

        content_indent: int | None = (parent_indent + explicit_indent) if explicit_indent is not None else None
        raw_lines: list[tuple[bool, str]] = []  # (is_blank, text_after_indent_or_spaces)
        pending_blanks: list[str] = []

        while self._idx < len(self._lines):
            line = self._lines[self._idx]
            if not line or line.strip(" ") == "":
                pending_blanks.append(line)
                self._idx += 1
                continue
            indent = len(line) - len(line.lstrip(" "))
            if content_indent is None:
                if indent <= parent_indent:
                    break
                content_indent = indent
            if indent < content_indent:
                break
            for blank in pending_blanks:
                if len(blank) > content_indent:
                    raw_lines.append((False, blank[content_indent:]))
                else:
                    raw_lines.append((True, ""))
            pending_blanks.clear()
            raw_lines.append((False, line[content_indent:]))
            self._idx += 1

        if style == "|":
            body = "\n".join(text for _is_blank, text in raw_lines)
        else:
            # YAML 1.2 folded scalar (`>`): fold single newlines between non-blank, non-more-indented lines into spaces.
            parts: list[str] = []
            prev_indented = False
            pending_empty_count = 0
            for idx_item, (is_blank, text) in enumerate(raw_lines):
                if is_blank:
                    pending_empty_count += 1
                    continue
                is_more_indented = text.startswith((" ", "\t"))
                if not parts:
                    if pending_empty_count:
                        parts.append("\n" * pending_empty_count)
                elif pending_empty_count > 0:
                    if prev_indented or is_more_indented:
                        parts.append("\n" * (pending_empty_count + 1))
                    else:
                        parts.append("\n" * pending_empty_count)
                else:
                    if prev_indented or is_more_indented:
                        parts.append("\n")
                    else:
                        parts.append(" ")
                parts.append(text)
                prev_indented = is_more_indented
                pending_empty_count = 0
                _ = idx_item
            body = "".join(parts)

        if not raw_lines:
            if chomp == "+":
                return "\n" * len(pending_blanks)
            return ""
        if chomp == "-":
            return body
        if chomp == "+":
            return body + "\n" + ("\n" * len(pending_blanks))
        return body + "\n"

    def _parse_flow_from_current(self, start_col: int, depth: int) -> Any:
        """Parse a flow mapping/sequence starting at `(self._idx, start_col)` across one or more lines."""
        start_line = self._idx
        tail_lines = [self._lines[start_line][start_col:], *self._lines[start_line + 1 :]]
        buf = "\n".join(tail_lines)
        n = len(buf)
        pos = 0

        def _line_no_at(offset: int) -> int:
            return start_line + 1 + buf.count("\n", 0, offset)

        def _skip_ws_and_comments(offset: int) -> int:
            while offset < n:
                ch = buf[offset]
                if ch in (" ", "\t", "\n"):
                    offset += 1
                    continue
                if ch == "#":
                    nl = buf.find("\n", offset)
                    offset = n if nl == -1 else nl + 1
                    continue
                break
            return offset

        def _parse_flow_value(offset: int, cur_depth: int, *, is_key: bool = False) -> tuple[Any, int]:
            if cur_depth > YAML_MAX_DEPTH:
                raise _YamlSubsetError(f"YAML parse budget exceeded (depth > {YAML_MAX_DEPTH}).")
            offset = _skip_ws_and_comments(offset)
            line_no = _line_no_at(offset)
            if offset >= n:
                raise _YamlSubsetError(f"Unexpected end of input in YAML flow collection at line {line_no}.")
            ch = buf[offset]
            if ch == "{":
                return _parse_flow_map(offset, cur_depth + 1)
            if ch == "[":
                return _parse_flow_seq(offset, cur_depth + 1)
            if ch == '"':
                self._bump_node()
                val, end = self._decode_double_quoted_at(buf, offset, line_no)
                return val, end
            if ch == "'":
                self._bump_node()
                val, end = self._decode_single_quoted_at(buf, offset, line_no)
                return val, end
            if ch in ("&", "*", "!", "%", "@", "`", "|", ">"):
                raise _YamlSubsetError(f"Unsupported YAML syntax '{ch}' in flow collection at line {line_no}.")
            if ch == "?" and (offset + 1 == n or buf[offset + 1] in (" ", "\t", "\n", ",", "}", "]")):
                raise _YamlSubsetError(f"Unsupported complex YAML key '?' in flow collection at line {line_no}.")

            start = offset
            while offset < n:
                c = buf[offset]
                if c in (",", "]", "}", "{", "["):
                    break
                if c == "\n":
                    break
                if c == "#" and offset > start and buf[offset - 1] in (" ", "\t"):
                    break
                if c == ":" and (offset + 1 == n or buf[offset + 1] in (" ", "\t", "\n", ",", "]", "}")):
                    break
                offset += 1
            raw = buf[start:offset].strip(" \t")
            if not raw:
                raise _YamlSubsetError(f"Expected value in YAML flow collection at line {line_no}.")
            return self._parse_scalar_token(raw, line_no, is_key=is_key, in_flow=True), offset

        def _parse_flow_seq(offset: int, cur_depth: int) -> tuple[list[Any], int]:
            self._bump_node()
            assert buf[offset] == "["
            offset += 1
            items: list[Any] = []
            while True:
                offset = _skip_ws_and_comments(offset)
                if offset >= n:
                    raise _YamlSubsetError(f"Unterminated YAML flow sequence starting at line {start_line + 1}.")
                if buf[offset] == "]":
                    return items, offset + 1
                val, offset = _parse_flow_value(offset, cur_depth)
                items.append(val)
                offset = _skip_ws_and_comments(offset)
                if offset >= n:
                    raise _YamlSubsetError(f"Unterminated YAML flow sequence starting at line {start_line + 1}.")
                if buf[offset] == ",":
                    offset += 1
                    continue
                if buf[offset] == "]":
                    return items, offset + 1
                raise _YamlSubsetError(
                    f"Expected ',' or ']' in YAML flow sequence at line {_line_no_at(offset)}."
                )

        def _parse_flow_map(offset: int, cur_depth: int) -> tuple[dict[Any, Any], int]:
            self._bump_node()
            assert buf[offset] == "{"
            offset += 1
            mapping: dict[Any, Any] = {}
            while True:
                offset = _skip_ws_and_comments(offset)
                if offset >= n:
                    raise _YamlSubsetError(f"Unterminated YAML flow mapping starting at line {start_line + 1}.")
                if buf[offset] == "}":
                    return mapping, offset + 1
                key, offset = _parse_flow_value(offset, cur_depth, is_key=True)
                if key == "<<":
                    raise _YamlSubsetError(f"Unsupported YAML merge key '<<' at line {_line_no_at(offset)}.")
                if not isinstance(key, str) or not key:
                    raise _YamlSubsetError(f"YAML mapping key must be a non-empty string at line {_line_no_at(offset)}.")
                offset = _skip_ws_and_comments(offset)
                if offset >= n or buf[offset] != ":":
                    raise _YamlSubsetError(f"Expected ':' after flow mapping key at line {_line_no_at(offset)}.")
                offset += 1
                offset = _skip_ws_and_comments(offset)
                if offset < n and buf[offset] in (",", "}"):
                    val: Any = None
                else:
                    val, offset = _parse_flow_value(offset, cur_depth)
                if key in mapping:
                    raise _YamlSubsetError(f"Duplicate YAML mapping key {key!r} at line {_line_no_at(offset)}.")
                mapping[key] = val
                offset = _skip_ws_and_comments(offset)
                if offset >= n:
                    raise _YamlSubsetError(f"Unterminated YAML flow mapping starting at line {start_line + 1}.")
                if buf[offset] == ",":
                    offset += 1
                    continue
                if buf[offset] == "}":
                    return mapping, offset + 1
                raise _YamlSubsetError(
                    f"Expected ',' or '}}' in YAML flow mapping at line {_line_no_at(offset)}."
                )

        val, end_pos = _parse_flow_value(pos, depth)
        consumed_newlines = buf.count("\n", 0, end_pos)
        nl_after = buf.find("\n", end_pos)
        trailing = buf[end_pos : n if nl_after == -1 else nl_after].strip(" \t")
        if trailing and not trailing.startswith("#"):
            raise _YamlSubsetError(
                f"Unexpected trailing content after YAML flow collection at line {start_line + 1 + consumed_newlines}."
            )
        self._idx = start_line + consumed_newlines + 1
        return val

    def _parse_value_after_colon(
        self,
        rest: str,
        *,
        val_col: int,
        parent_indent: int,
        depth: int,
        allow_same_indent_seq: bool,
    ) -> Any:
        if depth > YAML_MAX_DEPTH:
            raise _YamlSubsetError(f"YAML parse budget exceeded (depth > {YAML_MAX_DEPTH}).")
        line_no = self._idx + 1
        trimmed = rest.lstrip(" \t")
        if not trimmed or trimmed.startswith("#"):
            self._idx += 1
            self._skip_blanks_and_comments()
            if self._idx >= len(self._lines):
                return None
            next_line = self._lines[self._idx]
            next_stripped = next_line.lstrip(" \t")
            if self._is_doc_marker(next_stripped, "---") or self._is_doc_marker(next_stripped, "..."):
                return None
            next_indent = self._line_indent(next_line, self._idx + 1)
            next_content = next_line[next_indent:]
            if next_indent > parent_indent:
                return self._parse_block(next_indent, depth)
            if (
                allow_same_indent_seq
                and next_indent == parent_indent
                and (next_content == "-" or next_content.startswith(("- ", "-\t")))
            ):
                return self._parse_block_sequence(next_indent, depth)
            return None

        self._check_forbidden_prefix(trimmed, line_no)
        if trimmed[0] in ("{", "["):
            return self._parse_flow_from_current(val_col, depth)
        if trimmed[0] in ("|", ">"):
            self._idx += 1
            return self._parse_block_scalar(parent_indent, trimmed, line_no)
        val = self._parse_scalar_token(trimmed, line_no)
        self._idx += 1
        return val

    def _parse_block_mapping(self, map_indent: int, depth: int) -> dict[str, Any]:
        if depth > YAML_MAX_DEPTH:
            raise _YamlSubsetError(f"YAML parse budget exceeded (depth > {YAML_MAX_DEPTH}).")
        self._bump_node()
        mapping: dict[str, Any] = {}
        while True:
            self._skip_blanks_and_comments()
            if self._idx >= len(self._lines):
                break
            line = self._lines[self._idx]
            stripped = line.lstrip(" \t")
            if self._is_doc_marker(stripped, "---") or self._is_doc_marker(stripped, "..."):
                break
            indent = self._line_indent(line, self._idx + 1)
            if indent < map_indent:
                break
            if indent > map_indent:
                raise _YamlSubsetError(f"Unexpected indentation at line {self._idx + 1}.")
            content = line[indent:]
            self._check_forbidden_prefix(content, self._idx + 1)
            colon_idx = self._find_block_colon(content)
            if colon_idx is None:
                raise _YamlSubsetError(f"Expected YAML mapping entry 'key: value' at line {self._idx + 1}.")
            key = self._parse_scalar_token(content[:colon_idx], self._idx + 1, is_key=True)
            if key == "<<":
                raise _YamlSubsetError(f"Unsupported YAML merge key '<<' at line {self._idx + 1}.")
            if not isinstance(key, str) or not key:
                raise _YamlSubsetError(f"YAML mapping key must be a non-empty string at line {self._idx + 1}.")
            if key in mapping:
                raise _YamlSubsetError(f"Duplicate YAML mapping key {key!r} at line {self._idx + 1}.")
            after_colon = content[colon_idx + 1 :]
            ws_len = len(after_colon) - len(after_colon.lstrip(" \t"))
            val_col = indent + colon_idx + 1 + ws_len
            mapping[key] = self._parse_value_after_colon(
                after_colon,
                val_col=val_col,
                parent_indent=map_indent,
                depth=depth + 1,
                allow_same_indent_seq=True,
            )
        return mapping

    def _parse_block_sequence(self, seq_indent: int, depth: int) -> list[Any]:
        if depth > YAML_MAX_DEPTH:
            raise _YamlSubsetError(f"YAML parse budget exceeded (depth > {YAML_MAX_DEPTH}).")
        self._bump_node()
        items: list[Any] = []
        while True:
            self._skip_blanks_and_comments()
            if self._idx >= len(self._lines):
                break
            line = self._lines[self._idx]
            stripped = line.lstrip(" \t")
            if self._is_doc_marker(stripped, "---") or self._is_doc_marker(stripped, "..."):
                break
            indent = self._line_indent(line, self._idx + 1)
            if indent < seq_indent:
                break
            if indent > seq_indent:
                raise _YamlSubsetError(f"Unexpected indentation in YAML sequence at line {self._idx + 1}.")
            content = line[indent:]
            if not (content == "-" or content.startswith(("- ", "-\t"))):
                break
            after_dash = content[1:]
            trimmed = after_dash.lstrip(" \t")
            if not trimmed or trimmed.startswith("#"):
                self._idx += 1
                self._skip_blanks_and_comments()
                if self._idx >= len(self._lines):
                    items.append(None)
                    break
                next_line = self._lines[self._idx]
                next_indent = self._line_indent(next_line, self._idx + 1)
                if next_indent <= seq_indent:
                    items.append(None)
                else:
                    items.append(self._parse_block(next_indent, depth + 1))
                continue

            if after_dash.startswith("\t"):
                raise _YamlSubsetError(f"Tab indentation is not allowed after '-' at line {self._idx + 1}.")
            pad = len(after_dash) - len(after_dash.lstrip(" "))
            item_col = seq_indent + 1 + pad
            item_text = after_dash[pad:]
            self._check_forbidden_prefix(item_text, self._idx + 1)

            if item_text[0] in ("{", "["):
                items.append(self._parse_flow_from_current(item_col, depth + 1))
            elif item_text[0] in ("|", ">"):
                line_no = self._idx + 1
                self._idx += 1
                items.append(self._parse_block_scalar(seq_indent, item_text, line_no))
            elif item_text == "-" or item_text.startswith(("- ", "-\t")):
                # Compact nested sequence: replace leading "- " with spaces and parse at item_col.
                saved_idx = self._idx
                saved_line = self._lines[saved_idx]
                self._lines[saved_idx] = (" " * item_col) + item_text
                try:
                    items.append(self._parse_block_sequence(item_col, depth + 1))
                finally:
                    self._lines[saved_idx] = saved_line
            elif self._find_block_colon(item_text) is not None:
                # Compact nested mapping starting on the `- ` line.
                saved_idx = self._idx
                saved_line = self._lines[saved_idx]
                self._lines[saved_idx] = (" " * item_col) + item_text
                try:
                    items.append(self._parse_block_mapping(item_col, depth + 1))
                finally:
                    self._lines[saved_idx] = saved_line
            else:
                items.append(self._parse_scalar_token(item_text, self._idx + 1))
                self._idx += 1
        return items

    def _parse_block(self, min_indent: int, depth: int) -> Any:
        if depth > YAML_MAX_DEPTH:
            raise _YamlSubsetError(f"YAML parse budget exceeded (depth > {YAML_MAX_DEPTH}).")
        self._skip_blanks_and_comments()
        if self._idx >= len(self._lines):
            return None
        line = self._lines[self._idx]
        stripped = line.lstrip(" \t")
        if self._is_doc_marker(stripped, "---") or self._is_doc_marker(stripped, "..."):
            return None
        indent = self._line_indent(line, self._idx + 1)
        if indent < min_indent:
            return None
        content = line[indent:]
        self._check_forbidden_prefix(content, self._idx + 1)
        if content[0] in ("{", "["):
            return self._parse_flow_from_current(indent, depth)
        if content == "-" or content.startswith(("- ", "-\t")):
            return self._parse_block_sequence(indent, depth)
        if self._find_block_colon(content) is not None:
            return self._parse_block_mapping(indent, depth)
        if content[0] in ("|", ">"):
            line_no = self._idx + 1
            self._idx += 1
            return self._parse_block_scalar(max(-1, indent - 1), content, line_no)
        val = self._parse_scalar_token(content, self._idx + 1)
        self._idx += 1
        return val

    def parse(self) -> Any:
        self._skip_blanks_and_comments()
        if self._idx >= len(self._lines):
            return None
        first_line = self._lines[self._idx]
        first_stripped = first_line.lstrip(" \t")
        if first_stripped.startswith("%"):
            raise _YamlSubsetError(f"YAML directives are not supported (line {self._idx + 1}).")
        if self._is_doc_marker(first_stripped, "---"):
            self._idx += 1
        elif first_stripped.startswith("---") and len(first_stripped) > 3 and first_stripped[3] in (" ", "\t"):
            # Inline root value after `--- `, e.g. `--- {version: 1}`
            indent = self._line_indent(first_line, self._idx + 1)
            after_marker = first_line[indent + 3 :]
            ws_len = len(after_marker) - len(after_marker.lstrip(" "))
            saved_idx = self._idx
            saved_line = self._lines[saved_idx]
            self._lines[saved_idx] = (" " * (indent + 3 + ws_len)) + after_marker[ws_len:]
            try:
                value = self._parse_block(0, 0)
            finally:
                self._lines[saved_idx] = saved_line
            self._finish_trailing_document()
            return value

        value = self._parse_block(0, 0)
        self._finish_trailing_document()
        return value

    def _finish_trailing_document(self) -> None:
        self._skip_blanks_and_comments()
        if self._idx < len(self._lines):
            stripped = self._lines[self._idx].lstrip(" \t")
            if self._is_doc_marker(stripped, "..."):
                self._idx += 1
                self._skip_blanks_and_comments()
        if self._idx < len(self._lines):
            raise _YamlSubsetError(
                f"Unexpected trailing content or multiple YAML documents at line {self._idx + 1}."
            )


def _parse_yaml_subset(yaml_bytes: bytes) -> Any:
    """Decode UTF-8 bytes and parse them with the fail-closed bounded YAML 1.2 subset parser."""
    try:
        text = yaml_bytes.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise _YamlSubsetError(f"file is not valid UTF-8: {exc}") from exc
    if text.startswith("\ufeff"):
        text = text[1:]
    for ch in text:
        code = ord(ch)
        if (code < 0x20 and ch not in ("\t", "\n", "\r")) or code == 0x7F or (0x80 <= code <= 0x9F):
            raise _YamlSubsetError(f"Disallowed control character U+{code:04X} in YAML document.")
    return _YamlSubsetParser(text).parse()


def _extract_plugins_load_paths(
    yaml_bytes: bytes,
    *,
    max_entries: int = MAX_OPERATOR_COMPANIONS,
    raw_path: str = "<operator-config>",
) -> list[tuple[str, str]]:
    """Fail-closed bounded extractor for `plugins.load` entries (`catalog`, `rules`, `profile`, `skill`).

    Raises `HarnessError` naming `operator-config-file` and `raw_path` on invalid/unsupported YAML,
    invalid `plugins.load` shapes, or when `plugins.load` exceeds `max_entries`.
    """
    try:
        doc = _parse_yaml_subset(yaml_bytes)
    except _YamlSubsetError as exc:
        raise HarnessError(f"Invalid operator-config-file '{raw_path}': {exc}") from exc

    if doc is None:
        return []
    if not isinstance(doc, dict):
        raise HarnessError(f"Invalid operator-config-file '{raw_path}': root YAML document must be a mapping.")

    plugins = doc.get("plugins")
    if plugins is None:
        return []
    if not isinstance(plugins, dict):
        raise HarnessError(f"Invalid operator-config-file '{raw_path}': 'plugins' must be a mapping.")

    load = plugins.get("load")
    if load is None:
        return []
    if not isinstance(load, list):
        raise HarnessError(f"Invalid operator-config-file '{raw_path}': 'plugins.load' must be a list.")
    if len(load) > max_entries:
        raise HarnessError(
            f"Invalid operator-config-file '{raw_path}': 'plugins.load' has {len(load)} entries, "
            f"exceeding the maximum of {max_entries}."
        )

    entries: list[tuple[str, str]] = []
    for idx, entry in enumerate(load):
        if not isinstance(entry, dict) or len(entry) != 1:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': 'plugins.load[{idx}]' must be a single-key mapping."
            )
        kind, val = next(iter(entry.items()))
        if kind not in OPERATOR_LOAD_KINDS:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': unsupported 'plugins.load[{idx}]' kind {kind!r}."
            )
        if not isinstance(val, str) or not val:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': 'plugins.load[{idx}].{kind}' must be a non-empty string."
            )
        entries.append((kind, val))
    return entries


def _extract_profile_prompt_path(
    profile_bytes: bytes,
    *,
    profile_path: str,
    raw_path: str,
) -> str | None:
    """Extract an optional `prompt` path from a `.json` or Markdown YAML-front-matter profile (fail-closed)."""
    try:
        text = profile_bytes.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise HarnessError(
            f"Invalid operator-config-file '{raw_path}': profile '{profile_path}' is not valid UTF-8."
        ) from exc
    if text.startswith("\ufeff"):
        text = text[1:]

    if profile_path.endswith(".json"):
        try:
            obj = json.loads(text)
        except json.JSONDecodeError as exc:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': profile '{profile_path}' is not valid JSON: {exc}"
            ) from exc
        if not isinstance(obj, dict):
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': profile '{profile_path}' JSON root must be an object."
            )
        prompt_val = obj.get("prompt")
        if prompt_val is None:
            return None
        if not isinstance(prompt_val, str) or not prompt_val:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': profile '{profile_path}' 'prompt' must be a non-empty string."
            )
        return prompt_val

    normalized = text.replace("\r\n", "\n")
    if not normalized.startswith("---\n"):
        raise HarnessError(
            f"Invalid operator-config-file '{raw_path}': profile '{profile_path}' is missing YAML front matter."
        )
    rest = normalized[4:]
    fm_lines: list[str] = []
    closed = False
    for line in rest.split("\n"):
        if line == "---":
            closed = True
            break
        fm_lines.append(line)
    if not closed:
        raise HarnessError(
            f"Invalid operator-config-file '{raw_path}': profile '{profile_path}' has unterminated YAML front matter."
        )
    try:
        fm = _parse_yaml_subset("\n".join(fm_lines).encode("utf-8"))
    except _YamlSubsetError as exc:
        raise HarnessError(
            f"Invalid operator-config-file '{raw_path}': profile '{profile_path}' front matter error: {exc}"
        ) from exc
    if fm is None:
        return None
    if not isinstance(fm, dict):
        raise HarnessError(
            f"Invalid operator-config-file '{raw_path}': profile '{profile_path}' front matter must be a mapping."
        )
    prompt_val = fm.get("prompt")
    if prompt_val is None:
        return None
    if not isinstance(prompt_val, str) or not prompt_val:
        raise HarnessError(
            f"Invalid operator-config-file '{raw_path}': profile '{profile_path}' front-matter 'prompt' must be a non-empty string."
        )
    return prompt_val


def _read_bounded_regular_file(
    file_path: str | Path,
    *,
    raw_path: str,
    label: str,
    repo_root: str | Path,
    max_bytes: int = MAX_OPERATOR_CONFIG_BYTES,
    allow_missing: bool = False,
) -> bytes | None:
    """Validate and read a non-symlink regular file outside `repo_root` directly from its checked fd."""
    resolved_path = _resolve_outside_repo(
        file_path,
        repo_root=repo_root,
        raw_path=raw_path,
        label=label,
        allow_final_symlink=False,
    )

    flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(str(resolved_path), flags)
    except FileNotFoundError as exc:
        if allow_missing:
            return None
        raise HarnessError(f"Missing operator-config-file '{raw_path}': {label} does not exist.") from exc
    except PermissionError as exc:
        raise HarnessError(f"Unreadable operator-config-file '{raw_path}': {label}: {exc}") from exc
    except OSError as exc:
        raise HarnessError(f"Invalid or unreadable operator-config-file '{raw_path}': {label}: {exc}") from exc

    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise HarnessError(f"Invalid operator-config-file '{raw_path}': {label} must be a regular file.")
        if hasattr(os, "geteuid") and os.geteuid() == 0 and (st.st_mode & 0o444) == 0:
            raise HarnessError(f"Unreadable operator-config-file '{raw_path}': {label} has no read permissions.")
        if st.st_size > max_bytes:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': {label} exceeds {max_bytes} bytes."
            )
        chunks: list[bytes] = []
        total = 0
        limit = max_bytes + 1
        while total < limit:
            chunk = os.read(fd, limit - total)
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
        if total > max_bytes:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': {label} exceeds {max_bytes} bytes."
            )
        return b"".join(chunks)
    finally:
        os.close(fd)


def _companion_max_bytes(kind: str) -> int:
    """Return the byte cap for a `plugins.load` companion kind (16 KiB config/catalog/rules; 128 KiB declarative)."""
    return MAX_DECLARATIVE_BYTES if kind in ("profile", "skill") else MAX_OPERATOR_CONFIG_BYTES


def _validate_external_absolute_companion(
    kind: str,
    comp_raw: str,
    *,
    raw_path: str,
    repo_root: str | Path,
) -> None:
    """Validate an absolute `plugins.load` path: reject any workspace/symlink path and check size & profile prompt."""
    label = f"plugins.load {kind} '{comp_raw}'"
    resolved = _resolve_outside_repo(
        comp_raw,
        repo_root=repo_root,
        raw_path=raw_path,
        label=label,
        allow_final_symlink=False,
    )
    max_bytes = _companion_max_bytes(kind)
    if kind == "skill":
        try:
            st = os.lstat(resolved)
        except FileNotFoundError:  # quiet-ok: missing companion is deferred to bytemark-review without PR-head fallback
            return
        except OSError as exc:
            raise HarnessError(f"Invalid or unreadable operator-config-file '{raw_path}': {label}: {exc}") from exc
        if stat.S_ISDIR(st.st_mode):
            _read_bounded_regular_file(
                resolved / "SKILL.md",
                raw_path=raw_path,
                label=f"{label}/SKILL.md",
                repo_root=repo_root,
                max_bytes=max_bytes,
                allow_missing=True,
            )
            return
    data = _read_bounded_regular_file(
        resolved,
        raw_path=raw_path,
        label=label,
        repo_root=repo_root,
        max_bytes=max_bytes,
        allow_missing=True,
    )
    if kind == "profile" and data is not None:
        prompt_raw = _extract_profile_prompt_path(data, profile_path=comp_raw, raw_path=raw_path)
        if prompt_raw:
            if "\x00" in prompt_raw:
                raise HarnessError(
                    f"Invalid operator-config-file '{raw_path}': profile '{comp_raw}' prompt path contains NUL byte."
                )
            prompt_target = Path(prompt_raw) if os.path.isabs(prompt_raw) else (resolved.parent / prompt_raw)
            _read_bounded_regular_file(
                prompt_target,
                raw_path=raw_path,
                label=f"profile '{comp_raw}' prompt '{prompt_raw}'",
                repo_root=repo_root,
                max_bytes=MAX_DECLARATIVE_BYTES,
                allow_missing=True,
            )


def _git_blob_error_to_harness_error(exc: common.GitBlobError, *, raw_path: str, label: str) -> HarnessError:
    """Convert a shared `GitBlobError` into a fatal `HarnessError` naming `operator-config-file` and `raw_path`."""
    if exc.kind == "not_found":
        return HarnessError(f"Missing operator-config-file '{raw_path}': {label}: {exc}")
    if exc.kind in ("invalid_path", "invalid_commit_oid", "non_regular", "too_large"):
        return HarnessError(f"Invalid operator-config-file '{raw_path}': {label}: {exc}")
    return HarnessError(f"Failed to read operator-config-file '{raw_path}': {label}: {exc}")


def _read_base_companion_blob(
    repo_root: str | Path,
    commit_oid: str,
    rel_posix: str,
    *,
    kind: str,
    raw_path: str,
    label: str,
    env: Mapping[str, str] | None = None,
) -> common.GitBlobResult | None:
    """Read a companion blob (or `skill` tree's `SKILL.md`) strictly from immutable `commit_oid`."""
    max_bytes = _companion_max_bytes(kind)
    try:
        return common.read_git_regular_blob(
            repo_root,
            commit_oid,
            rel_posix,
            max_bytes=max_bytes,
            require_commit_oid=True,
            env=env,
        )
    except common.GitBlobError as exc:
        if exc.kind == "not_found":
            return None
        if kind == "skill" and exc.kind == "non_regular" and exc.mode == "040000":
            skill_md_rel = posixpath.join(rel_posix, "SKILL.md")
            try:
                return common.read_git_regular_blob(
                    repo_root,
                    commit_oid,
                    skill_md_rel,
                    max_bytes=MAX_DECLARATIVE_BYTES,
                    require_commit_oid=True,
                    env=env,
                )
            except common.GitBlobError as skill_exc:
                if skill_exc.kind == "not_found":
                    return None
                raise _git_blob_error_to_harness_error(
                    skill_exc, raw_path=raw_path, label=f"{label}/SKILL.md"
                ) from skill_exc
        raise _git_blob_error_to_harness_error(exc, raw_path=raw_path, label=label) from exc


def _stage_operator_config_from_base(
    raw_path: str,
    rel_path: str,
    *,
    repo_root: str | Path,
    base_sha: str,
    stage_dir: str | Path,
    env: Mapping[str, str] | None = None,
) -> Path:
    """Read `rel_path` and its `plugins.load` companions (including skill dirs and profile prompts) from `base_sha`."""
    _validate_stage_parent_outside_repo(stage_dir, repo_root=repo_root, raw_path=raw_path)
    try:
        main_blob = common.read_git_regular_blob(
            repo_root,
            base_sha,
            rel_path,
            max_bytes=MAX_OPERATOR_CONFIG_BYTES,
            require_commit_oid=True,
            env=env,
        )
    except common.GitBlobError as exc:
        raise _git_blob_error_to_harness_error(exc, raw_path=raw_path, label=rel_path) from exc

    companions: list[tuple[str, bytes]] = []
    seen_paths: set[str] = {main_blob.path}
    base_dir = posixpath.dirname(main_blob.path)

    for kind, comp_raw in _extract_plugins_load_paths(main_blob.data, raw_path=raw_path):
        if "\x00" in comp_raw:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': companion path {comp_raw!r} contains NUL byte."
            )
        if comp_raw.startswith("/") or os.path.isabs(comp_raw):
            _validate_external_absolute_companion(kind, comp_raw, raw_path=raw_path, repo_root=repo_root)
            continue
        comp_posix = comp_raw.replace("\\", "/")
        joined = posixpath.join(base_dir, comp_posix) if base_dir else comp_posix
        normed = posixpath.normpath(joined)
        if kind == "skill" and normed == ".":
            normed = "SKILL.md"
        if normed in (".", "..") or normed.startswith("../") or normed.startswith("/"):
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': relative plugins.load companion '{comp_raw}' "
                "escapes the repository root."
            )
        comp_blob = _read_base_companion_blob(
            repo_root,
            main_blob.commit_oid,
            normed,
            kind=kind,
            raw_path=raw_path,
            label=f"plugins.load {kind} '{comp_raw}'",
            env=env,
        )
        if comp_blob is None:
            # Never fall back to the PR head checkout; let bytemark-review report the missing companion.
            continue
        if comp_blob.path not in seen_paths:
            seen_paths.add(comp_blob.path)
            companions.append((comp_blob.path, comp_blob.data))

        if kind == "profile":
            prompt_raw = _extract_profile_prompt_path(
                comp_blob.data,
                profile_path=comp_blob.path,
                raw_path=raw_path,
            )
            if prompt_raw:
                if "\x00" in prompt_raw:
                    raise HarnessError(
                        f"Invalid operator-config-file '{raw_path}': profile '{comp_raw}' prompt path contains NUL byte."
                    )
                if prompt_raw.startswith("/") or os.path.isabs(prompt_raw):
                    _read_bounded_regular_file(
                        prompt_raw,
                        raw_path=raw_path,
                        label=f"profile '{comp_raw}' prompt '{prompt_raw}'",
                        repo_root=repo_root,
                        max_bytes=MAX_DECLARATIVE_BYTES,
                        allow_missing=True,
                    )
                else:
                    profile_dir = posixpath.dirname(comp_blob.path)
                    prompt_posix = prompt_raw.replace("\\", "/")
                    prompt_joined = posixpath.join(profile_dir, prompt_posix) if profile_dir else prompt_posix
                    prompt_normed = posixpath.normpath(prompt_joined)
                    if prompt_normed in (".", "..") or prompt_normed.startswith("../") or prompt_normed.startswith("/"):
                        raise HarnessError(
                            f"Invalid operator-config-file '{raw_path}': profile '{comp_raw}' prompt '{prompt_raw}' "
                            "escapes the repository root."
                        )
                    if prompt_normed not in seen_paths:
                        try:
                            prompt_blob = common.read_git_regular_blob(
                                repo_root,
                                main_blob.commit_oid,
                                prompt_normed,
                                max_bytes=MAX_DECLARATIVE_BYTES,
                                require_commit_oid=True,
                                env=env,
                            )
                        except common.GitBlobError as exc:
                            if exc.kind != "not_found":
                                raise _git_blob_error_to_harness_error(
                                    exc,
                                    raw_path=raw_path,
                                    label=f"profile '{comp_raw}' prompt '{prompt_raw}'",
                                ) from exc
                        else:
                            seen_paths.add(prompt_blob.path)
                            companions.append((prompt_blob.path, prompt_blob.data))

    private_dir = _create_private_stage_dir(stage_dir, repo_root=repo_root, raw_path=raw_path)
    staged_main = _write_staged_file_exclusive(private_dir, main_blob.path, main_blob.data)
    for comp_rel, comp_bytes in companions:
        _write_staged_file_exclusive(private_dir, comp_rel, comp_bytes)
    return staged_main


def _count_leading_parents(rel_posix: str) -> int:
    """Count leading `..` segments in a normalized relative POSIX path."""
    count = 0
    for part in rel_posix.split("/"):
        if part == "..":
            count += 1
        else:
            break
    return count


def _stage_external_operator_config(
    raw_path: str,
    *,
    repo_root: str | Path,
    stage_dir: str | Path,
) -> Path:
    """Validate, read, and snapshot an outside-workspace operator file and its companions."""
    _validate_stage_parent_outside_repo(stage_dir, repo_root=repo_root, raw_path=raw_path)
    resolved_main = _resolve_outside_repo(
        raw_path,
        repo_root=repo_root,
        raw_path=raw_path,
        label="file",
        allow_final_symlink=False,
    )
    main_bytes = _read_bounded_regular_file(
        resolved_main,
        raw_path=raw_path,
        label="file",
        repo_root=repo_root,
        max_bytes=MAX_OPERATOR_CONFIG_BYTES,
        allow_missing=False,
    )
    assert main_bytes is not None

    ext_parent = str(resolved_main.parent)
    raw_name = resolved_main.name
    main_name = raw_name if common.is_valid_segment(raw_name) else "operator-review.yaml"

    # Collect relative files to stage as `(rel_from_ext_parent, data)` and compute required parent-depth prefix.
    pending_files: list[tuple[str, bytes]] = []
    seen_rel: set[str] = set()
    max_up = 0

    def _account_rel_depth(rel_posix: str, *, desc: str) -> None:
        nonlocal max_up
        up_count = _count_leading_parents(rel_posix)
        if up_count > MAX_EXTERNAL_COMPANION_UP_DEPTH:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': {desc} "
                f"traverses more than {MAX_EXTERNAL_COMPANION_UP_DEPTH} parent directories."
            )
        max_up = max(max_up, up_count)

    def _record_rel_file(rel_posix: str, data: bytes, *, desc: str) -> None:
        _account_rel_depth(rel_posix, desc=desc)
        if rel_posix not in seen_rel:
            seen_rel.add(rel_posix)
            pending_files.append((rel_posix, data))

    for kind, comp_raw in _extract_plugins_load_paths(main_bytes, raw_path=raw_path):
        if "\x00" in comp_raw:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': companion path {comp_raw!r} contains NUL byte."
            )
        if comp_raw.startswith("/") or os.path.isabs(comp_raw):
            _validate_external_absolute_companion(kind, comp_raw, raw_path=raw_path, repo_root=repo_root)
            continue
        comp_posix = posixpath.normpath(comp_raw.replace("\\", "/"))
        if comp_posix.startswith("/"):
            continue
        if comp_posix in (".", "") and kind != "skill":
            continue
        comp_desc = f"relative plugins.load {kind} '{comp_raw}'"
        _account_rel_depth(comp_posix, desc=comp_desc)
        comp_src_raw = os.path.join(ext_parent, comp_raw)
        comp_label = f"plugins.load {kind} '{comp_raw}'"
        comp_resolved = _resolve_outside_repo(
            comp_src_raw,
            repo_root=repo_root,
            raw_path=raw_path,
            label=comp_label,
            allow_final_symlink=False,
        )
        max_bytes = _companion_max_bytes(kind)
        staged_target_rel = comp_posix

        if kind == "skill":
            try:
                st = os.lstat(comp_resolved)
            except FileNotFoundError:  # quiet-ok: missing companion is deferred to bytemark-review without PR-head fallback
                continue
            except OSError as exc:
                raise HarnessError(
                    f"Invalid or unreadable operator-config-file '{raw_path}': {comp_label}: {exc}"
                ) from exc
            if stat.S_ISDIR(st.st_mode):
                comp_bytes = _read_bounded_regular_file(
                    comp_resolved / "SKILL.md",
                    raw_path=raw_path,
                    label=f"{comp_label}/SKILL.md",
                    repo_root=repo_root,
                    max_bytes=max_bytes,
                    allow_missing=True,
                )
                staged_target_rel = posixpath.normpath(posixpath.join(comp_posix, "SKILL.md"))
            else:
                comp_bytes = _read_bounded_regular_file(
                    comp_resolved,
                    raw_path=raw_path,
                    label=comp_label,
                    repo_root=repo_root,
                    max_bytes=max_bytes,
                    allow_missing=True,
                )
        else:
            comp_bytes = _read_bounded_regular_file(
                comp_resolved,
                raw_path=raw_path,
                label=comp_label,
                repo_root=repo_root,
                max_bytes=max_bytes,
                allow_missing=True,
            )

        if comp_bytes is None:
            continue
        _record_rel_file(staged_target_rel, comp_bytes, desc=f"relative plugins.load {kind} '{comp_raw}'")

        if kind == "profile":
            prompt_raw = _extract_profile_prompt_path(
                comp_bytes,
                profile_path=comp_raw,
                raw_path=raw_path,
            )
            if prompt_raw:
                if "\x00" in prompt_raw:
                    raise HarnessError(
                        f"Invalid operator-config-file '{raw_path}': profile '{comp_raw}' prompt path contains NUL byte."
                    )
                if prompt_raw.startswith("/") or os.path.isabs(prompt_raw):
                    _read_bounded_regular_file(
                        prompt_raw,
                        raw_path=raw_path,
                        label=f"profile '{comp_raw}' prompt '{prompt_raw}'",
                        repo_root=repo_root,
                        max_bytes=MAX_DECLARATIVE_BYTES,
                        allow_missing=True,
                    )
                else:
                    profile_dir_rel = posixpath.dirname(comp_posix)
                    prompt_posix = posixpath.normpath(
                        posixpath.join(profile_dir_rel, prompt_raw.replace("\\", "/"))
                        if profile_dir_rel
                        else prompt_raw.replace("\\", "/")
                    )
                    prompt_desc = f"profile '{comp_raw}' prompt '{prompt_raw}'"
                    _account_rel_depth(prompt_posix, desc=prompt_desc)
                    prompt_src = os.path.join(str(comp_resolved.parent), prompt_raw)
                    prompt_bytes = _read_bounded_regular_file(
                        prompt_src,
                        raw_path=raw_path,
                        label=prompt_desc,
                        repo_root=repo_root,
                        max_bytes=MAX_DECLARATIVE_BYTES,
                        allow_missing=True,
                    )
                    if prompt_bytes is not None:
                        _record_rel_file(
                            prompt_posix,
                            prompt_bytes,
                            desc=prompt_desc,
                        )

    prefix_parts = ["d"] * max_up
    main_rel = "/".join([*prefix_parts, main_name])
    seen_staged: set[str] = {main_rel}
    staged_companions: list[tuple[str, bytes]] = []

    for rel_posix, comp_bytes in pending_files:
        joined = posixpath.join(*prefix_parts, rel_posix) if prefix_parts else rel_posix
        staged_rel = posixpath.normpath(joined)
        if staged_rel in (".", "..") or staged_rel.startswith("../") or staged_rel.startswith("/"):
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': relative companion '{rel_posix}' escapes the staging root."
            )
        if staged_rel in seen_staged:
            continue
        seen_staged.add(staged_rel)
        staged_companions.append((staged_rel, comp_bytes))

    private_dir = _create_private_stage_dir(stage_dir, repo_root=repo_root, raw_path=raw_path)
    staged_main = _write_staged_file_exclusive(private_dir, main_rel, main_bytes)
    for comp_rel, comp_bytes in staged_companions:
        _write_staged_file_exclusive(private_dir, comp_rel, comp_bytes)
    return staged_main


def resolve_operator_config(
    raw_path: str,
    *,
    repo_root: str | Path,
    base_sha: str,
    stage_dir: str | Path,
    env: Mapping[str, str] | None = None,
) -> Path | None:
    """Resolve and stage `operator-config-file` under the harness trust boundary.

    Repo-relative paths (and absolute paths inside `repo_root`) are read strictly from the pinned
    immutable `base_sha` commit OID via git and staged in a fresh private directory outside
    `repo_root` along with relative `plugins.load` companions. Absolute paths strictly outside
    `repo_root` are validated via non-blocking `O_NOFOLLOW` open + `fstat`, read from the checked
    descriptor, and snapshotted into a fresh private directory outside `repo_root`. Returns `None`
    when `raw_path` is empty.
    """
    if not raw_path:
        return None
    if "\x00" in raw_path or not raw_path.strip():
        raise HarnessError(f"Invalid operator-config-file {raw_path!r}: path must be a non-empty file path.")

    repo_abs = os.path.abspath(str(repo_root))
    repo_real = os.path.realpath(repo_abs)

    if not os.path.isabs(raw_path):
        return _stage_operator_config_from_base(
            raw_path,
            raw_path,
            repo_root=repo_root,
            base_sha=base_sha,
            stage_dir=stage_dir,
            env=env,
        )

    norm_abs = os.path.normpath(raw_path)
    rel_in_repo = _path_within(norm_abs, repo_real) or _path_within(norm_abs, repo_abs)
    if rel_in_repo is not None:
        return _stage_operator_config_from_base(
            raw_path,
            rel_in_repo,
            repo_root=repo_root,
            base_sha=base_sha,
            stage_dir=stage_dir,
            env=env,
        )

    return _stage_external_operator_config(
        raw_path,
        repo_root=repo_root,
        stage_dir=stage_dir,
    )


def build_harness_command(
    binary_path: str | Path,
    *,
    route_file: str | Path,
    action_path: str | Path,
    action_inputs_file: str | Path,
    out_dir: str | Path,
    attempt_summary_file: str | Path,
    repo_root: str | Path,
    route_data: Mapping[str, Any],
    operator_config_file: str | Path | None = None,
    trusted_skills_dir: str | Path | None = None,
    scan_metadata_file: str | Path | None = None,
) -> tuple[list[str], bool]:
    """Assemble the CLI argument vector for `bytemark-review`; returns `(argv, pass_github_token)`."""
    tier = str(route_data.get("model_tier") or "default").strip()
    if not tier or tier == "none":
        tier = "default"
    base_rev = str(route_data.get("base_sha") or route_data.get("base_ref") or "main")
    head_sha = str(route_data.get("head_sha") or "HEAD")
    pr_author = str(route_data.get("pr_author") or "untrusted")
    pr_from = str(route_data.get("pr_from") or "fork")

    cmd = [
        str(binary_path),
        "--route",
        str(route_file),
        "--bundle-dir",
        str(action_path),
        "--tier",
        tier,
    ]
    if operator_config_file is not None and str(operator_config_file):
        cmd.extend(["--operator-config", str(operator_config_file)])
    if trusted_skills_dir is not None and str(trusted_skills_dir):
        cmd.extend([SKILLS_ROOT_FLAG, str(trusted_skills_dir)])
    if scan_metadata_file is not None and str(scan_metadata_file):
        cmd.extend([SCAN_METADATA_FLAG, str(scan_metadata_file)])
    cmd.extend(
        [
            "--action-inputs",
            str(action_inputs_file),
            "--out-dir",
            str(out_dir),
            "--attempt-summary",
            str(attempt_summary_file),
            "--repo",
            str(repo_root),
            "--base",
            base_rev,
            "--head",
            head_sha,
            "--pr-author",
            pr_author,
            "--pr-from",
            pr_from,
        ]
    )

    pr_number = route_data.get("pr_number")
    github_repo = str(route_data.get("repository") or "").strip()
    pass_github_token = False
    if pr_number is not None and int(pr_number) >= 1 and github_repo:
        cmd.extend(["--pr", str(int(pr_number)), "--github-repo", github_repo])
        pass_github_token = True
    return cmd, pass_github_token


def main_warnings(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for `harness-warnings`: validate `engine` and warn on cross-engine inputs."""
    source = os.environ if env is None else env
    try:
        engine = engine_from_env(source)
    except ValueError as exc:
        common.error(str(exc))
        return 1
    check_engine_input_warnings(engine, env=source)
    return 0


class _HarnessLog:
    """One output stream of the harness, on its way to a log file and to the job log.

    The harness writes straight to a private raw file, so the output survives a cancel that kills this
    process. `pump` prints the new output, redacted, and holds back an end that may be part of a secret.
    """

    def __init__(self, path: Path, job_log: TextIO, env: Mapping[str, str]) -> None:
        self.path = path
        self.raw_path = path.with_name(path.name + collect_logs.RAW_LOG_SUFFIX)
        self._received: list[str] = []
        self._printed: list[str] = []
        self._job_log = job_log
        self._redactor = collect_logs.LogRedactor(env)
        # Decodes as `subprocess` does in text mode, across the edges of the reads.
        self._decoder = io.IncrementalNewlineDecoder(codecs.getincrementaldecoder("utf-8")("replace"), translate=True)
        no_follow = getattr(os, "O_NOFOLLOW", 0)
        self.raw_path.unlink(missing_ok=True)
        self.write_fd = os.open(self.raw_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_APPEND | no_follow, 0o600)
        try:
            self._read_fd = os.open(self.raw_path, os.O_RDONLY | no_follow)
        except OSError:
            os.close(self.write_fd)
            raise

    @property
    def text(self) -> str:
        """All output so far, unredacted."""
        return "".join(self._received)

    def pump(self) -> bool:
        """Print the output that arrived since the last call. Return whether more may be waiting."""
        data = os.read(self._read_fd, HARNESS_LOG_READ_BYTES)
        if data:
            self._take(self._decoder.decode(data))
        return len(data) == HARNESS_LOG_READ_BYTES

    def finish(self) -> str:
        """Print the rest, replace the raw file with the redacted log, and return the redacted text.

        A signal or a full disk can cut the output partway through a secret, and the exit status does not always
        show it. So every log loses an end that may hold one.
        """
        self._take(self._decoder.decode(b"", final=True))
        self._print(self._redactor.finish())
        safe_text = "".join(self._printed)
        if safe_text:
            _write_text_nofollow(self.path, safe_text)
        try:
            self.raw_path.unlink(missing_ok=True)
        except OSError as exc:
            common.warn(f"Could not remove '{self.raw_path}': {exc}")
        return safe_text

    def close(self) -> None:
        os.close(self.write_fd)
        os.close(self._read_fd)

    def _take(self, text: str) -> None:
        self._received.append(text)
        self._print(self._redactor.feed(text))

    def _print(self, safe_text: str) -> None:
        if safe_text:
            self._printed.append(safe_text)
            self._job_log.write(safe_text)
            self._job_log.flush()


def _run_harness(cmd: list[str], sub_env: Mapping[str, str], stdout: _HarnessLog, stderr: _HarnessLog) -> int:
    """Run the harness, print its output as it arrives, and return its exit status."""
    try:
        started = subprocess.Popen(cmd, stdout=stdout.write_fd, stderr=stderr.write_fd, env=sub_env)
    except OSError as exc:
        raise HarnessError(f"Failed to launch pinned harness binary '{cmd[0]}': {exc}") from exc
    with started as proc:
        try:
            while True:
                # Checked before the read, so the last read sees everything the harness wrote.
                ended = proc.poll() is not None
                more = [log.pump() for log in (stdout, stderr)]
                if any(more):
                    continue
                if ended:
                    return proc.returncode
                try:
                    proc.wait(timeout=HARNESS_LOG_POLL_SECONDS)
                except subprocess.TimeoutExpired:  # quiet-ok: the harness still runs
                    pass
        except BaseException:
            proc.kill()
            raise


def main_run(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for `harness-run`: fetch verified binary, write action-inputs, and launch."""
    source = os.environ if env is None else env
    action_path = common.env_str(source, "ACTION_PATH")
    route_file = common.env_str(source, "ROUTE_FILE")
    repo_root = common.env_str(source, "REPO_ROOT", ".")
    if not action_path:
        common.error("ACTION_PATH is required.")
        return 1
    if not route_file:
        common.error("ROUTE_FILE is required.")
        return 1

    raw_operator_config = common.env_str(source, "OPERATOR_CONFIG_FILE", "")
    explicit_run_output_dir = common.env_str(source, "RUN_OUTPUT_DIR")
    if explicit_run_output_dir:
        if raw_operator_config:
            try:
                validated_run_output, validated_stage_dir = _validate_run_output_tree(
                    explicit_run_output_dir,
                    repo_root=repo_root,
                    raw_path=raw_operator_config,
                )
            except HarnessError as exc:
                common.error(str(exc))
                return 1
            os.makedirs(validated_run_output, exist_ok=True)
            run_output_path = validated_run_output
            stage_dir = validated_stage_dir
        else:
            run_output_path = Path(explicit_run_output_dir)
            os.makedirs(run_output_path, exist_ok=True)
            stage_dir = run_output_path / "config"
    else:
        base_tmp = common.env_str(source, "RUNNER_TEMP") or tempfile.gettempdir()
        if raw_operator_config:
            try:
                validated_base_tmp = _validate_stage_parent_outside_repo(
                    base_tmp,
                    repo_root=repo_root,
                    raw_path=raw_operator_config,
                )
            except HarnessError as exc:
                common.error(str(exc))
                return 1
            os.makedirs(validated_base_tmp, exist_ok=True)
            try:
                validated_base_tmp = _validate_stage_parent_outside_repo(
                    validated_base_tmp,
                    repo_root=repo_root,
                    raw_path=raw_operator_config,
                )
            except HarnessError as exc:
                common.error(str(exc))
                return 1
            run_output_path = Path(tempfile.mkdtemp(prefix="harness-run-", dir=str(validated_base_tmp)))
            try:
                run_output_path, stage_dir = _validate_run_output_tree(
                    run_output_path,
                    repo_root=repo_root,
                    raw_path=raw_operator_config,
                )
            except HarnessError as exc:
                common.error(str(exc))
                return 1
        else:
            os.makedirs(base_tmp, exist_ok=True)
            run_output_path = Path(tempfile.mkdtemp(prefix="harness-run-", dir=base_tmp))
            stage_dir = run_output_path / "config"

    run_output_dir = str(run_output_path)
    # Publish run-output-dir immediately so collect-logs can collect logs even if a later step fails.
    common.set_output("run-output-dir", run_output_dir, env=source)

    try:
        route_data = common.read_json_file(route_file)
    except (OSError, json.JSONDecodeError) as exc:
        common.error(f"Failed to read route file '{route_file}': {exc}")
        return 1
    if not isinstance(route_data, Mapping):
        common.error(f"Route file '{route_file}' must contain a JSON object.")
        return 1

    isolated_home = common.env_str(source, "ISOLATED_HOME", "")
    raw_scan_statuses = common.env_str(source, "SCAN_STATUSES", "")
    raw_scan_phase = common.env_str(source, "SCAN_PHASE", "")
    phase_present = "SCAN_PHASE" in source
    trusted_skills_dir: Path | None = None
    scan_metadata_payload: dict[str, Any] | None = None
    if isolated_home or raw_scan_statuses or raw_scan_phase:
        try:
            trusted_skills_dir = _validate_trusted_skills_dir(isolated_home, repo_root=repo_root)
            scan_metadata_payload = _normalize_scan_metadata(
                raw_scan_statuses,
                raw_scan_phase if phase_present else None,
            )
        except HarnessError as exc:
            common.error(str(exc))
            return 1

    try:
        operator_config_path = resolve_operator_config(
            raw_operator_config,
            repo_root=repo_root,
            base_sha=str(route_data.get("base_sha") or "").strip(),
            stage_dir=stage_dir,
            env=source,
        )
    except HarnessError as exc:
        common.error(str(exc))
        return 1

    try:
        binary_path = fetch_verified(action_path, run_output_path / "bin", env=source)
    except HarnessError as exc:
        common.error(str(exc))
        return 1

    scan_flags_supported = False
    if trusted_skills_dir is not None or scan_metadata_payload is not None:
        probe_state, probe_detail = _probe_scan_flags(binary_path, env=source)
        scan_flags_supported = probe_state == SCAN_FLAGS_SUPPORTED
        if not scan_flags_supported:
            try:
                pin_version = str(read_pin(action_path).get("version") or "")
            except HarnessError:  # quiet-ok: the pin was verified; the notice omits its label
                pin_version = ""
            pin_label = f" harness-v{pin_version}" if pin_version else ""
            if probe_state == SCAN_FLAGS_UNSUPPORTED:
                common.notice(
                    f"Pinned{pin_label} binary does not accept {SKILLS_ROOT_FLAG} and "
                    f"{SCAN_METADATA_FLAG}; running without forwarded scan results."
                )
            else:
                common.warn(
                    f"Capability probe for the pinned{pin_label} binary failed: "
                    f"{probe_detail}; running without forwarded scan results."
                )

    model_inputs = model_inputs_from_env(source)
    try:
        action_inputs_path, _ = write_action_inputs(
            stage_dir,
            allow_bash=common.env_bool(source, "ALLOW_BASH", True),
            timeout_minutes=common.env_str(source, "TIMEOUT_MINUTES", "30"),
            primary_override=model_inputs["model"],
            default_model=model_inputs["default-model"],
            critical_model=model_inputs["critical-model"],
            light_model=model_inputs["light-model"],
            default_fallback=model_inputs["default-fallback-model"],
            critical_fallback=model_inputs["critical-fallback-model"],
            last_fallback=model_inputs["last-fallback-model"],
        )
    except (HarnessError, OSError) as exc:
        common.error(f"Failed to write harness Action inputs config: {exc}")
        return 1

    scan_metadata_path: Path | None = None
    if scan_metadata_payload is not None and scan_flags_supported:
        try:
            scan_metadata_path = write_scan_metadata(
                stage_dir,
                scan_metadata_payload,
                repo_root=repo_root,
            )
        except (HarnessError, OSError) as exc:
            common.error(f"Failed to write scan metadata: {exc}")
            return 1

    out_dir = Path(run_output_dir) / "out"
    attempt_summary_path = Path(run_output_dir) / "attempt-summary.md"

    cmd, pass_github_token = build_harness_command(
        binary_path,
        route_file=route_file,
        action_path=action_path,
        action_inputs_file=action_inputs_path,
        out_dir=out_dir,
        attempt_summary_file=attempt_summary_path,
        repo_root=repo_root,
        route_data=route_data,
        operator_config_file=operator_config_path,
        trusted_skills_dir=trusted_skills_dir if scan_flags_supported else None,
        scan_metadata_file=scan_metadata_path,
    )
    sub_env = _harness_subprocess_env(source, pass_github_token=pass_github_token)

    startup_error_file: Path | None = out_dir / STARTUP_ERROR_FILE
    try:
        startup_error_file.unlink(missing_ok=True)
    except OSError:  # quiet-ok: a file that an earlier run left and that stays is not read
        startup_error_file = None

    summary_size_before = _attempt_summary_size(attempt_summary_path)
    try:
        stdout_log = _HarnessLog(run_output_path / "harness.out", sys.stdout, source)
    except OSError as exc:
        common.error(f"Failed to create the harness log file: {exc}")
        return 1
    try:
        stderr_log = _HarnessLog(run_output_path / "harness.err", sys.stderr, source)
    except OSError as exc:
        stdout_log.close()
        common.error(f"Failed to create the harness log file: {exc}")
        return 1
    try:
        returncode = _run_harness(cmd, sub_env, stdout_log, stderr_log)
    except HarnessError as exc:
        common.error(str(exc))
        return 1
    finally:
        stdout_log.close()
        stderr_log.close()

    # The harness appends to the attempt summary, or warns that it could not, only when it recorded a model
    # attempt, whatever its exit status. Status 2 alone proves nothing: a sink that fails after the review
    # also exits with 2.
    if (
        _attempt_summary_size(attempt_summary_path) > summary_size_before
        or SUMMARY_NOT_WRITTEN_WARNING in stderr_log.text
    ):
        common.set_output("review-started", "true", env=source)
    elif returncode != HARNESS_EXIT_INVALID_INPUT:
        # The harness ran and then failed or was killed, so a model call can be missing from the summary.
        common.set_output("review-started", "unknown", env=source)

    try:
        stdout_log.finish()
        safe_stderr = stderr_log.finish()
    except HarnessError as exc:
        common.error(str(exc))
        return 1
    forward_kernel_warnings(safe_stderr, env=source)

    if attempt_summary_path.is_file() and not attempt_summary_path.is_symlink():
        summary_md = collect_logs.redact_text(
            attempt_summary_path.read_text(encoding="utf-8", errors="replace"),
            env=source,
        )
        if summary_md.strip():
            common.append_step_summary(summary_md if summary_md.endswith("\n") else summary_md + "\n", env=source)

    if returncode != 0:
        failure = f"Harness binary exited with status {returncode}; writing no result and posting no review."
        # One annotation: the job summary shows the failure and its fix together.
        guidance = harness_start_guidance(returncode, startup_error_file, model_inputs)
        common.error(f"{failure} {guidance}" if guidance else failure)
        return 1

    result_path = out_dir / "result.json"
    body_path = out_dir / "review-body.md"
    if result_path.is_symlink() or not result_path.is_file():
        common.error(f"Harness exited 0 but did not produce '{result_path}'.")
        return 1
    if body_path.is_symlink() or not body_path.is_file():
        common.error(f"Harness exited 0 but did not produce '{body_path}'.")
        return 1

    common.set_output("out-dir", str(out_dir), env=source)
    common.set_output("review-body-file", str(body_path), env=source)
    return 0


def main_normalize(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for `harness-normalize`: validate, normalize, and write RESULT_FILE."""
    source = os.environ if env is None else env
    route_file = common.env_str(source, "ROUTE_FILE")
    harness_out_dir = common.env_str(source, "HARNESS_OUT_DIR")
    run_output_dir = common.env_str(source, "RUN_OUTPUT_DIR")
    if not route_file:
        common.error("ROUTE_FILE is required.")
        return 1
    if not harness_out_dir:
        common.error("HARNESS_OUT_DIR is required.")
        return 1

    out_dir = Path(harness_out_dir)
    raw_result_path = out_dir / "result.json"
    body_path = out_dir / "review-body.md"
    if raw_result_path.is_symlink() or not raw_result_path.is_file():
        common.error(f"Harness result file '{raw_result_path}' is missing or not a regular file.")
        return 1
    if body_path.is_symlink() or not body_path.is_file():
        common.error(f"Harness review body file '{body_path}' is missing or not a regular file.")
        return 1

    try:
        route_data = common.read_json_file(route_file)
    except (OSError, json.JSONDecodeError) as exc:
        common.error(f"Failed to read route file '{route_file}': {exc}")
        return 1
    if not isinstance(route_data, Mapping):
        common.error(f"Route file '{route_file}' must contain a JSON object.")
        return 1
    raw_door = route_data.get("door")
    if not isinstance(raw_door, str) or raw_door not in VALID_DOORS:
        common.error(f"Route file '{route_file}' is missing or has invalid 'door' value {raw_door!r}.")
        return 1
    door = raw_door

    try:
        raw_result = common.read_json_file(raw_result_path)
    except (OSError, json.JSONDecodeError) as exc:
        common.error(f"Failed to read harness result JSON '{raw_result_path}': {exc}")
        return 1

    try:
        normalized = normalize_harness_result(raw_result, door=door)
    except (ValueError, TypeError) as exc:
        common.error(f"Failed to normalize harness result: {exc}")
        return 1

    explicit_result_file = common.env_str(source, "RESULT_FILE")
    if explicit_result_file:
        normalized_path = Path(explicit_result_file)
    elif run_output_dir:
        normalized_path = Path(run_output_dir) / "result.json"
    else:
        normalized_path = out_dir / "normalized-result.json"

    model_used = _accepted_model(raw_result, run_output_dir, source)
    common.write_json_file(normalized_path, normalized, compact=True)
    common.set_output("result-file", str(normalized_path), env=source)
    common.set_output("review-body-file", str(body_path), env=source)
    common.set_output("model-used", model_used, env=source)
    return 0
