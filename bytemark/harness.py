"""Harness engine support: pin verification, input warnings, config writer, runner, and normalizer."""

from __future__ import annotations

import hashlib
import hmac
import json
import os
import platform
import posixpath
import re
import stat
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any

from bytemark import collect_logs, common, run_opencode, sandbox

VALID_ENGINES: tuple[str, ...] = ("opencode", "harness")
DEFAULT_ENGINE = "opencode"

PIN_RELATIVE_PATH: tuple[str, ...] = ("bytemark", "harness-pin.json")
RELEASE_BASE_URL = "https://github.com/Bytefloww1013/ByteMark/releases/download"
TEST_RELEASE_BASE_URL_ENV = "BYTEMARK_HARNESS_RELEASE_BASE_URL"
SUPPORTED_SCHEMA_VERSION = 1
KERNEL_WARNING_PREFIX = "bytemark-review: warning:"
DOWNLOAD_CHUNK_BYTES = 1 << 16
DOWNLOAD_TIMEOUT_SECONDS = 120
MAX_DOWNLOAD_REDIRECTS = 5
MAX_HARNESS_BINARY_BYTES = 128 * 1024 * 1024
MAX_OPERATOR_CONFIG_BYTES = 16 * 1024
MAX_OPERATOR_COMPANIONS = 32
MAX_EXTERNAL_COMPANION_UP_DEPTH = 8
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
LIGHT_MODEL_VALUE = "opencode-go/muse-ember-1.1-free#max"
DEFAULT_FALLBACK_MODEL_VALUE = "opencode-go/muse-spark-1.3-contributor#xhigh"
CRITICAL_FALLBACK_MODEL_VALUE = "opencode-go/glm-5.3#max"
LAST_FALLBACK_MODEL_VALUE = "opencode/deepseek-v4.1-flash-free#max"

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
# Built-in opencode/opencode-go entries omit credential-env so free opencode rows stay keyless
# while paid rows keep their catalog default (OPENCODE_API_KEY).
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
            msg = (
                f"Input '{input_name}' only applies to engine '{other_engine}' "
                f"and is ignored when engine is '{selected}'."
            )
            common.warn(msg)
            warnings.append(msg)

    if warnings:
        lines = [f"### ByteMark engine warnings (`engine: {selected}`)", ""]
        for warning in warnings:
            lines.append(f"- {warning}")
        lines.append("")
        lines.append("")
        common.append_step_summary("\n".join(lines), env=source)

    return warnings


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
            with open(dest, "wb") as fh:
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
    last_fallback: str = LAST_FALLBACK_MODEL_VALUE,
) -> tuple[Path, Path | None]:
    """Write `action-inputs.yaml` (and companion custom catalog YAML if needed) under `dest_dir`.

    Returns `(action_inputs_path, catalog_path_or_none)`.
    """
    out_dir = Path(dest_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    prefix = [primary_override] if primary_override else []
    chains: dict[str, list[str]] = {
        "critical": _dedup_chain(prefix + [critical_model, critical_fallback, default_fallback, last_fallback]),
        "default": _dedup_chain(prefix + [default_model, default_fallback, last_fallback]),
        "light": _dedup_chain(prefix + [light_model, default_fallback, default_model, last_fallback]),
    }
    chains = {tier: entries for tier, entries in chains.items() if entries}

    # Collect origins and custom catalog rows needed for any anthropic/... or openai/... entries.
    needed_providers: list[str] = []
    seen_providers: set[str] = set()
    custom_catalog_rows: list[tuple[str, str, str, str]] = []
    seen_catalog_models: set[str] = set()

    for entries in chains.values():
        for model_id in entries:
            provider_prefix = model_id.split("/", 1)[0] if "/" in model_id else ""
            spec = PROVIDER_SPECS.get(provider_prefix)
            if spec is not None and provider_prefix not in seen_providers:
                seen_providers.add(provider_prefix)
                needed_providers.append(provider_prefix)
            if provider_prefix in ("anthropic", "openai") and spec is not None:
                base_model = _strip_effort(model_id)
                if base_model not in seen_catalog_models:
                    seen_catalog_models.add(base_model)
                    custom_catalog_rows.append(
                        (base_model, spec["wire-format"], spec["origin"], spec["credential-env"])
                    )

    catalog_path: Path | None = None
    catalog_filename = "action-inputs-catalog.yaml"
    if custom_catalog_rows:
        catalog_path = out_dir / catalog_filename
        cat_lines = ["models:"]
        for model_name, wire_format, origin, cred_env in custom_catalog_rows:
            cat_lines.append(f"  - model: {_yaml_str(model_name)}")
            cat_lines.append(f"    wire-format: {_yaml_str(wire_format)}")
            cat_lines.append(f"    origin: {_yaml_str(origin)}")
            cat_lines.append(f"    credential-env: {_yaml_str(cred_env)}")
        cat_lines.append("")
        catalog_path.write_text("\n".join(cat_lines), encoding="utf-8")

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
    inputs_path.write_text("\n".join(lines), encoding="utf-8")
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
    """Validate `schema_version` and `shell`, strip them, and normalize via `validate_and_normalize_result`."""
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

    block = {k: v for k, v in raw_result.items() if k not in ("schema_version", "shell")}
    return run_opencode.validate_and_normalize_result(block, door=door, shell_state=shell_state)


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


def _read_accepted_model(run_output_dir: str, env: Mapping[str, str]) -> str:
    """Read the accepted model from trusted kernel metadata, falling back to 'harness'."""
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


def _validate_stage_parent_outside_repo(
    candidate: str | Path,
    *,
    repo_root: str | Path,
    raw_path: str,
) -> str:
    """Ensure `candidate` and every prefix/symlink along it resolve strictly outside `repo_root`."""
    repo_abs = os.path.abspath(str(repo_root))
    repo_real = os.path.realpath(repo_abs)
    stage_abs = os.path.abspath(str(candidate))

    if _path_within(stage_abs, repo_abs) is not None or _path_within(stage_abs, repo_real) is not None:
        raise HarnessError(
            f"Unsafe staging directory for operator-config-file '{raw_path}': "
            f"'{candidate}' is inside repository workspace '{repo_root}'."
        )

    # Walk every prefix from root down to stage_abs so symlinked parents entering repo_real are caught
    # even when leaf directories do not exist yet.
    parts = Path(stage_abs).parts
    cur = Path(parts[0]) if parts else Path(stage_abs)
    for idx, part in enumerate(parts):
        if idx > 0:
            cur = cur / part
        cur_str = str(cur)
        try:
            cur_real = os.path.realpath(cur_str)
        except OSError as exc:
            raise HarnessError(
                f"Unsafe staging directory for operator-config-file '{raw_path}': "
                f"could not resolve '{cur_str}': {exc}"
            ) from exc
        if _path_within(cur_real, repo_real) is not None:
            raise HarnessError(
                f"Unsafe staging directory for operator-config-file '{raw_path}': "
                f"'{candidate}' resolves inside repository workspace '{repo_root}'."
            )

    if os.path.islink(stage_abs):
        raise HarnessError(
            f"Unsafe staging directory for operator-config-file '{raw_path}': "
            f"'{candidate}' must not be a symlink."
        )

    stage_real = os.path.realpath(stage_abs)
    if _path_within(stage_real, repo_real) is not None:
        raise HarnessError(
            f"Unsafe staging directory for operator-config-file '{raw_path}': "
            f"'{candidate}' resolves inside repository workspace '{repo_root}'."
        )
    return stage_abs


def _create_private_stage_dir(
    stage_dir: str | Path,
    *,
    repo_root: str | Path,
    raw_path: str,
) -> Path:
    """Validate `stage_dir` is outside `repo_root` and create a fresh `0o700` staging directory inside it."""
    stage_abs = _validate_stage_parent_outside_repo(stage_dir, repo_root=repo_root, raw_path=raw_path)
    os.makedirs(stage_abs, exist_ok=True)
    _validate_stage_parent_outside_repo(stage_abs, repo_root=repo_root, raw_path=raw_path)
    stage_real = os.path.realpath(stage_abs)
    private_dir = Path(tempfile.mkdtemp(prefix="bytemark-opcfg-", dir=stage_real))
    os.chmod(private_dir, 0o700)
    repo_real = os.path.realpath(os.path.abspath(str(repo_root)))
    if _path_within(os.path.realpath(str(private_dir)), repo_real) is not None:
        raise HarnessError(
            f"Unsafe staging directory for operator-config-file '{raw_path}': "
            f"created directory '{private_dir}' resolves inside repository workspace '{repo_root}'."
        )
    return private_dir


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


def _strip_yaml_comment(text: str) -> str:
    """Strip an unquoted YAML `# ...` comment from a line."""
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(text):
        if in_double:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                in_single = False
        else:
            if ch == '"':
                in_double = True
            elif ch == "'":
                in_single = True
            elif ch == "#" and (idx == 0 or text[idx - 1].isspace()):
                return text[:idx]
    return text


def _unquote_yaml_scalar(raw: str) -> str | None:
    """Decode a single-quoted, double-quoted, or plain YAML scalar; return None if empty."""
    val = raw.strip()
    if not val:
        return None
    if len(val) >= 2 and val[0] == '"' and val[-1] == '"':
        try:
            decoded = json.loads(val)
            if isinstance(decoded, str):
                return decoded
        except json.JSONDecodeError:
            pass  # quiet-ok: fall back to basic YAML double-quoted unescaping
        return val[1:-1].replace('\\"', '"').replace("\\\\", "\\")
    if len(val) >= 2 and val[0] == "'" and val[-1] == "'":
        return val[1:-1].replace("''", "'")
    return val


def _split_yaml_kv(text: str) -> tuple[str, str] | None:
    """Split a single `key: value` pair outside quotes, returning `(unquoted_key, raw_value)`."""
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(text):
        if in_double:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                in_single = False
        else:
            if ch == '"':
                in_double = True
            elif ch == "'":
                in_single = True
            elif ch == ":" and (idx + 1 == len(text) or text[idx + 1].isspace() or text[idx + 1] in ("{", "[", '"', "'")):
                key = _unquote_yaml_scalar(text[:idx])
                if not key:
                    return None
                return key, text[idx + 1 :].strip()
    return None


def _split_flow_items(inner: str) -> list[str]:
    """Split a YAML flow collection body on top-level commas outside quotes and nested brackets/braces."""
    items: list[str] = []
    start = 0
    depth = 0
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(inner):
        if in_double:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                in_single = False
        else:
            if ch == '"':
                in_double = True
            elif ch == "'":
                in_single = True
            elif ch in ("{", "["):
                depth += 1
            elif ch in ("}", "]"):
                depth = max(0, depth - 1)
            elif ch == "," and depth == 0:
                piece = inner[start:idx].strip()
                if piece:
                    items.append(piece)
                start = idx + 1
    tail = inner[start:].strip()
    if tail:
        items.append(tail)
    return items


def _extract_balanced_flow(text: str, open_ch: str, close_ch: str) -> str | None:
    """Return the first balanced `{...}` or `[...]` substring starting at index 0, or None."""
    if not text.startswith(open_ch):
        return None
    depth = 0
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(text):
        if in_double:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                in_single = False
        else:
            if ch == '"':
                in_double = True
            elif ch == "'":
                in_single = True
            elif ch == open_ch:
                depth += 1
            elif ch == close_ch:
                depth -= 1
                if depth == 0:
                    return text[: idx + 1]
    return None


def _parse_flow_load_item(item: str) -> tuple[str, str] | None:
    """Parse one `{ kind: path }` flow mapping item from `plugins.load`."""
    stripped = item.strip()
    if stripped.startswith("{") and stripped.endswith("}"):
        stripped = stripped[1:-1].strip()
    kv = _split_yaml_kv(stripped)
    if kv is None:
        return None
    kind, raw_val = kv
    if kind not in OPERATOR_LOAD_KINDS:
        return None
    val = _unquote_yaml_scalar(raw_val)
    if not val:
        return None
    return kind, val


def _extract_flow_load_sequence(flow_seq: str, max_entries: int) -> list[tuple[str, str]]:
    """Extract `(kind, path)` entries from a `[...]` YAML flow sequence."""
    balanced = _extract_balanced_flow(flow_seq.strip(), "[", "]")
    if not balanced:
        return []
    inner = balanced[1:-1]
    out: list[tuple[str, str]] = []
    for item in _split_flow_items(inner):
        parsed = _parse_flow_load_item(item)
        if parsed is not None:
            out.append(parsed)
            if len(out) >= max_entries:
                break
    return out


def _extract_plugins_load_paths(
    yaml_bytes: bytes,
    *,
    max_entries: int = MAX_OPERATOR_COMPANIONS,
) -> list[tuple[str, str]]:
    """Best-effort stdlib extractor for `plugins.load` entries (`catalog`, `rules`, `profile`, `skill`).

    Never raises on malformed YAML; strict schema and YAML syntax validation remain in Rust.
    """
    text = yaml_bytes.decode("utf-8", errors="replace").lstrip("\ufeff")
    stripped_doc = text.lstrip()
    if stripped_doc.startswith("{"):
        try:
            parsed = json.loads(stripped_doc)
        except json.JSONDecodeError:
            parsed = None  # quiet-ok: non-JSON flow YAML falls through to line-based extractor
        if isinstance(parsed, dict):
            plugins = parsed.get("plugins")
            load = plugins.get("load") if isinstance(plugins, dict) else None
            if isinstance(load, list):
                out: list[tuple[str, str]] = []
                for entry in load:
                    if isinstance(entry, dict) and len(entry) == 1:
                        kind, val = next(iter(entry.items()))
                        if kind in OPERATOR_LOAD_KINDS and isinstance(val, str) and val:
                            out.append((kind, val))
                            if len(out) >= max_entries:
                                break
                return out

    lines = [_strip_yaml_comment(raw_line).rstrip() for raw_line in text.splitlines()]
    entries: list[tuple[str, str]] = []
    in_plugins = False
    plugins_indent = 0
    plugins_child_indent: int | None = None
    in_load = False
    load_indent = 0
    expect_item_key_indent: int | None = None

    idx = 0
    while idx < len(lines) and len(entries) < max_entries:
        line = lines[idx]
        if not line.strip() or line.strip() in ("---", "..."):
            idx += 1
            continue
        indent = len(line) - len(line.lstrip(" "))
        content = line[indent:]

        if in_load:
            if indent < load_indent or (indent == load_indent and not content.startswith("-")):
                in_load = False
                expect_item_key_indent = None
            else:
                if expect_item_key_indent is not None and indent > expect_item_key_indent and not content.startswith("-"):
                    kv = _split_yaml_kv(content)
                    if kv is not None and kv[0] in OPERATOR_LOAD_KINDS:
                        val = _unquote_yaml_scalar(kv[1])
                        if val:
                            entries.append((kv[0], val))
                    expect_item_key_indent = None
                    idx += 1
                    continue
                if content.startswith("-") and (len(content) == 1 or content[1].isspace()):
                    expect_item_key_indent = None
                    rest = content[1:].strip()
                    if not rest:
                        expect_item_key_indent = indent
                    elif rest.startswith("{"):
                        buf = rest
                        while _extract_balanced_flow(buf, "{", "}") is None and idx + 1 < len(lines):
                            idx += 1
                            buf += " " + lines[idx].strip()
                        balanced = _extract_balanced_flow(buf, "{", "}")
                        if balanced:
                            parsed_item = _parse_flow_load_item(balanced)
                            if parsed_item is not None:
                                entries.append(parsed_item)
                    else:
                        kv = _split_yaml_kv(rest)
                        if kv is not None and kv[0] in OPERATOR_LOAD_KINDS:
                            val = _unquote_yaml_scalar(kv[1])
                            if val:
                                entries.append((kv[0], val))
                idx += 1
                continue

        if in_plugins:
            if indent <= plugins_indent:
                in_plugins = False
                plugins_child_indent = None
            else:
                if plugins_child_indent is None:
                    plugins_child_indent = indent
                if indent == plugins_child_indent:
                    kv = _split_yaml_kv(content)
                    if kv is not None and kv[0] == "load":
                        val = kv[1]
                        if not val:
                            in_load = True
                            load_indent = indent
                        elif val.startswith("["):
                            buf = val
                            while _extract_balanced_flow(buf, "[", "]") is None and idx + 1 < len(lines):
                                idx += 1
                                buf += " " + lines[idx].strip()
                            entries.extend(_extract_flow_load_sequence(buf, max_entries - len(entries)))
                idx += 1
                continue

        if indent == 0:
            kv = _split_yaml_kv(content)
            if kv is not None and kv[0] == "plugins":
                val = kv[1]
                if not val:
                    in_plugins = True
                    plugins_indent = indent
                    plugins_child_indent = None
                elif val.startswith("{"):
                    buf = val
                    while _extract_balanced_flow(buf, "{", "}") is None and idx + 1 < len(lines):
                        idx += 1
                        buf += " " + lines[idx].strip()
                    balanced = _extract_balanced_flow(buf, "{", "}")
                    if balanced:
                        for pair in _split_flow_items(balanced[1:-1]):
                            sub_kv = _split_yaml_kv(pair)
                            if sub_kv is not None and sub_kv[0] == "load" and sub_kv[1].startswith("["):
                                entries.extend(_extract_flow_load_sequence(sub_kv[1], max_entries - len(entries)))
        idx += 1

    return entries[:max_entries]


def _read_bounded_regular_file(
    file_path: str | Path,
    *,
    raw_path: str,
    label: str,
    repo_root: str | Path,
    allow_missing: bool = False,
) -> bytes | None:
    """Validate and read a non-symlink regular file outside `repo_root` directly from its checked fd."""
    path_str = str(file_path)
    repo_real = os.path.realpath(os.path.abspath(str(repo_root)))
    resolved_real = os.path.realpath(path_str)
    if _path_within(resolved_real, repo_real) is not None:
        raise HarnessError(
            f"Invalid operator-config-file '{raw_path}': {label} resolves inside repository workspace '{repo_root}'. "
            "Pass a repo-relative path to read from the pinned base commit, or a regular file outside the workspace."
        )

    flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path_str, flags)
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
        if st.st_size > MAX_OPERATOR_CONFIG_BYTES:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': {label} exceeds {MAX_OPERATOR_CONFIG_BYTES} bytes."
            )
        chunks: list[bytes] = []
        total = 0
        limit = MAX_OPERATOR_CONFIG_BYTES + 1
        while total < limit:
            chunk = os.read(fd, limit - total)
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
        if total > MAX_OPERATOR_CONFIG_BYTES:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': {label} exceeds {MAX_OPERATOR_CONFIG_BYTES} bytes."
            )
        return b"".join(chunks)
    finally:
        os.close(fd)


def _git_blob_error_to_harness_error(exc: common.GitBlobError, *, raw_path: str, label: str) -> HarnessError:
    """Convert a shared `GitBlobError` into a fatal `HarnessError` naming `operator-config-file` and `raw_path`."""
    if exc.kind == "not_found":
        return HarnessError(f"Missing operator-config-file '{raw_path}': {label}: {exc}")
    if exc.kind in ("invalid_path", "invalid_commit_oid", "non_regular", "too_large"):
        return HarnessError(f"Invalid operator-config-file '{raw_path}': {label}: {exc}")
    return HarnessError(f"Failed to read operator-config-file '{raw_path}': {label}: {exc}")


def _stage_operator_config_from_base(
    raw_path: str,
    rel_path: str,
    *,
    repo_root: str | Path,
    base_sha: str,
    stage_dir: str | Path,
    env: Mapping[str, str] | None = None,
) -> Path:
    """Read `rel_path` and its relative `plugins.load` companions strictly from immutable `base_sha`."""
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

    for _kind, comp_raw in _extract_plugins_load_paths(main_blob.data):
        if not comp_raw or comp_raw.startswith("/") or os.path.isabs(comp_raw):
            continue
        if "\x00" in comp_raw:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': companion path {comp_raw!r} contains NUL byte."
            )
        comp_posix = comp_raw.replace("\\", "/")
        joined = posixpath.join(base_dir, comp_posix) if base_dir else comp_posix
        normed = posixpath.normpath(joined)
        if normed in (".", "..") or normed.startswith("../") or normed.startswith("/"):
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': relative plugins.load companion '{comp_raw}' "
                "escapes the repository root."
            )
        if normed in seen_paths:
            continue
        seen_paths.add(normed)
        try:
            comp_blob = common.read_git_regular_blob(
                repo_root,
                main_blob.commit_oid,
                normed,
                max_bytes=MAX_OPERATOR_CONFIG_BYTES,
                require_commit_oid=True,
                env=env,
            )
        except common.GitBlobError as exc:
            if exc.kind == "not_found":
                # Never fall back to the PR head checkout; let bytemark-review report the missing companion.
                continue
            raise _git_blob_error_to_harness_error(
                exc, raw_path=raw_path, label=f"plugins.load companion '{comp_raw}'"
            ) from exc
        companions.append((comp_blob.path, comp_blob.data))

    private_dir = _create_private_stage_dir(stage_dir, repo_root=repo_root, raw_path=raw_path)
    staged_main = _write_staged_file_exclusive(private_dir, main_blob.path, main_blob.data)
    for comp_rel, comp_bytes in companions:
        _write_staged_file_exclusive(private_dir, comp_rel, comp_bytes)
    return staged_main


def _stage_external_operator_config(
    raw_path: str,
    *,
    repo_root: str | Path,
    stage_dir: str | Path,
) -> Path:
    """Validate, read, and snapshot an outside-workspace operator file and its relative companions."""
    _validate_stage_parent_outside_repo(stage_dir, repo_root=repo_root, raw_path=raw_path)
    main_bytes = _read_bounded_regular_file(
        raw_path,
        raw_path=raw_path,
        label="file",
        repo_root=repo_root,
        allow_missing=False,
    )
    assert main_bytes is not None

    ext_parent = os.path.dirname(os.path.realpath(raw_path))
    raw_name = os.path.basename(os.path.normpath(raw_path))
    main_name = raw_name if common.is_valid_segment(raw_name) else "operator-review.yaml"

    rel_companions: list[tuple[str, str]] = []
    max_up = 0
    for _kind, comp_raw in _extract_plugins_load_paths(main_bytes):
        if not comp_raw or comp_raw.startswith("/") or os.path.isabs(comp_raw):
            continue
        if "\x00" in comp_raw:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': companion path {comp_raw!r} contains NUL byte."
            )
        comp_posix = posixpath.normpath(comp_raw.replace("\\", "/"))
        if comp_posix in (".", "") or comp_posix.startswith("/"):
            continue
        parts = comp_posix.split("/")
        up_count = 0
        for part in parts:
            if part == "..":
                up_count += 1
            else:
                break
        if up_count > MAX_EXTERNAL_COMPANION_UP_DEPTH:
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': relative plugins.load companion '{comp_raw}' "
                f"traverses more than {MAX_EXTERNAL_COMPANION_UP_DEPTH} parent directories."
            )
        max_up = max(max_up, up_count)
        rel_companions.append((comp_raw, comp_posix))

    prefix_parts = ["d"] * max_up
    main_rel = "/".join([*prefix_parts, main_name])
    seen_staged: set[str] = {main_rel}
    staged_companions: list[tuple[str, bytes]] = []

    for comp_raw, comp_posix in rel_companions:
        joined = posixpath.join(*prefix_parts, comp_posix) if prefix_parts else comp_posix
        staged_rel = posixpath.normpath(joined)
        if staged_rel in (".", "..") or staged_rel.startswith("../") or staged_rel.startswith("/"):
            raise HarnessError(
                f"Invalid operator-config-file '{raw_path}': relative plugins.load companion '{comp_raw}' "
                "escapes the staging root."
            )
        if staged_rel in seen_staged:
            continue
        seen_staged.add(staged_rel)
        comp_src = os.path.normpath(os.path.join(ext_parent, comp_posix))
        comp_bytes = _read_bounded_regular_file(
            comp_src,
            raw_path=raw_path,
            label=f"plugins.load companion '{comp_raw}'",
            repo_root=repo_root,
            allow_missing=True,
        )
        if comp_bytes is not None:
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
    base_tmp = common.env_str(source, "RUNNER_TEMP") or tempfile.gettempdir()
    explicit_run_output_dir = common.env_str(source, "RUN_OUTPUT_DIR")
    if raw_operator_config:
        try:
            _validate_stage_parent_outside_repo(
                Path(explicit_run_output_dir) / "config" if explicit_run_output_dir else base_tmp,
                repo_root=repo_root,
                raw_path=raw_operator_config,
            )
        except HarnessError as exc:
            common.error(str(exc))
            return 1

    os.makedirs(base_tmp, exist_ok=True)
    run_output_dir = explicit_run_output_dir or tempfile.mkdtemp(prefix="harness-run-", dir=base_tmp)
    os.makedirs(run_output_dir, exist_ok=True)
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

    try:
        operator_config_path = resolve_operator_config(
            raw_operator_config,
            repo_root=repo_root,
            base_sha=str(route_data.get("base_sha") or "").strip(),
            stage_dir=Path(run_output_dir) / "config",
            env=source,
        )
    except HarnessError as exc:
        common.error(str(exc))
        return 1

    try:
        binary_path = fetch_verified(action_path, Path(run_output_dir) / "bin", env=source)
    except HarnessError as exc:
        common.error(str(exc))
        return 1

    try:
        action_inputs_path, _ = write_action_inputs(
            Path(run_output_dir) / "config",
            allow_bash=common.env_bool(source, "ALLOW_BASH", True),
            timeout_minutes=common.env_str(source, "TIMEOUT_MINUTES", "30"),
            primary_override=common.env_str(source, "MODEL_OVERRIDE", ""),
            default_model=common.env_str(source, "DEFAULT_MODEL", DEFAULT_MODEL_VALUE),
            critical_model=common.env_str(source, "CRITICAL_MODEL", CRITICAL_MODEL_VALUE),
            light_model=common.env_str(source, "LIGHT_MODEL", LIGHT_MODEL_VALUE),
            default_fallback=common.env_str(source, "DEFAULT_FALLBACK_MODEL", DEFAULT_FALLBACK_MODEL_VALUE),
            critical_fallback=common.env_str(source, "CRITICAL_FALLBACK_MODEL", CRITICAL_FALLBACK_MODEL_VALUE),
            last_fallback=common.env_str(source, "LAST_FALLBACK_MODEL", LAST_FALLBACK_MODEL_VALUE),
        )
    except (HarnessError, OSError) as exc:
        common.error(f"Failed to write harness Action inputs config: {exc}")
        return 1

    out_dir = Path(run_output_dir) / "out"
    attempt_summary_path = Path(run_output_dir) / "attempt-summary.md"
    stderr_log_path = Path(run_output_dir) / "harness.err"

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
    )
    sub_env = _harness_subprocess_env(source, pass_github_token=pass_github_token)

    try:
        proc = subprocess.run(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=sub_env,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError as exc:
        common.error(f"Failed to launch pinned harness binary '{binary_path}': {exc}")
        return 1

    if proc.stdout:
        safe_stdout = collect_logs.redact_text(common.sanitize_utf8(proc.stdout), env=source)
        sys.stdout.write(safe_stdout)
        sys.stdout.flush()
    if proc.stderr:
        safe_stderr = collect_logs.redact_text(common.sanitize_utf8(proc.stderr), env=source)
        stderr_log_path.write_text(safe_stderr, encoding="utf-8")
        sys.stderr.write(safe_stderr)
        sys.stderr.flush()
        forward_kernel_warnings(safe_stderr, env=source)

    if attempt_summary_path.is_file() and not attempt_summary_path.is_symlink():
        summary_md = collect_logs.redact_text(
            attempt_summary_path.read_text(encoding="utf-8", errors="replace"),
            env=source,
        )
        if summary_md.strip():
            common.append_step_summary(summary_md if summary_md.endswith("\n") else summary_md + "\n", env=source)

    if proc.returncode != 0:
        common.error(f"Harness binary exited with status {proc.returncode}; writing no result and posting no review.")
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

    model_used = _read_accepted_model(run_output_dir, source)
    common.write_json_file(normalized_path, normalized, compact=True)
    common.set_output("result-file", str(normalized_path), env=source)
    common.set_output("review-body-file", str(body_path), env=source)
    common.set_output("model-used", model_used, env=source)
    return 0
