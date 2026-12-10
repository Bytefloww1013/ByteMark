"""Install a pinned OpenCode CLI binary into an isolated directory."""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from collections.abc import Mapping

from bytemark import common

DEFAULT_INSTALLER_URL = "https://opencode.ai/v2/install"


def _is_executable(path: str) -> bool:
    return os.path.isfile(path) and os.access(path, os.X_OK)


def install_opencode(
    version: str,
    install_dir: str,
    method: str = "npm",
    *,
    env: Mapping[str, str] | None = None,
) -> str:
    """Install OpenCode CLI via npm or the official installer and return the binary path."""
    if not version:
        raise ValueError("version is required")
    if not install_dir:
        raise ValueError("install_dir is required")

    source = os.environ if env is None else env
    os.makedirs(install_dir, exist_ok=True)

    if method == "npm":
        common.require_cmd("npm", env=source)
        bin_path = os.path.join(install_dir, "node_modules", ".bin", "opencode")
        if not _is_executable(bin_path):
            proc = subprocess.run(
                [
                    "npm",
                    "install",
                    "--no-audit",
                    "--no-fund",
                    "--prefix",
                    install_dir,
                    f"@opencode/cli@{version}",
                ],
                stdout=sys.stderr,
                env=dict(source),
                check=False,
            )
            if proc.returncode != 0:
                msg = f"npm install @opencode/cli@{version} failed with exit code {proc.returncode}."
                common.error(msg)
                raise RuntimeError(msg)
        if not _is_executable(bin_path):
            msg = f"npm installed @opencode/cli@{version}, but '{bin_path}' was not found."
            common.error(msg)
            raise RuntimeError(msg)
        return bin_path

    if method == "installer":
        common.require_cmd("bash", env=source)
        bin_path = os.path.join(install_dir, ".opencode", "bin", "opencode")
        if not _is_executable(bin_path):
            installer_url = common.env_str(source, "OPENCODE_INSTALLER_URL", DEFAULT_INSTALLER_URL)
            base_tmp = common.env_str(source, "RUNNER_TEMP") or common.env_str(source, "TMPDIR") or tempfile.gettempdir()
            with tempfile.TemporaryDirectory(prefix="opencode-installer.", dir=base_tmp) as shim_dir:
                shim_bin = os.path.join(shim_dir, "opencode")
                with open(shim_bin, "w", encoding="utf-8") as fh:
                    fh.write('#!/usr/bin/env bash\nprintf "0.0.0\\n"\n')
                os.chmod(shim_bin, 0o700)

                script_path = os.path.join(shim_dir, "install.sh")
                try:
                    with urllib.request.urlopen(installer_url, timeout=30) as resp:
                        script_bytes = resp.read()
                except (urllib.error.URLError, TimeoutError, OSError) as exc:
                    msg = f"Failed to download OpenCode installer from {installer_url}: {exc}"
                    common.error(msg)
                    raise RuntimeError(msg) from exc

                with open(script_path, "wb") as fh:
                    fh.write(script_bytes)

                sub_env = dict(source)
                sub_env["HOME"] = install_dir
                sub_env["TMPDIR"] = shim_dir
                sub_env["PATH"] = f"{shim_dir}:{source.get('PATH', '')}"
                sub_env["GITHUB_PATH"] = "/dev/null"
                proc = subprocess.run(
                    ["bash", script_path, "--version", version, "--no-modify-path"],
                    stdout=sys.stderr,
                    env=sub_env,
                    check=False,
                )
                if proc.returncode != 0:
                    msg = f"OpenCode installer failed with exit code {proc.returncode}."
                    common.error(msg)
                    raise RuntimeError(msg)

        if not _is_executable(bin_path):
            msg = f"OpenCode installer completed, but '{bin_path}' was not found."
            common.error(msg)
            raise RuntimeError(msg)
        return bin_path

    msg = f"Unsupported install-method '{method}'. Use 'npm' or 'installer'."
    common.error(msg)
    raise ValueError(msg)


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for the install command."""
    source = os.environ if env is None else env
    version = common.env_str(source, "OPENCODE_VERSION")
    install_dir = common.env_str(source, "OPENCODE_INSTALL_DIR")
    method = common.env_str(source, "INSTALL_METHOD", "npm")
    if not version:
        common.error("OPENCODE_VERSION is required.")
        return 1
    if not install_dir:
        common.error("OPENCODE_INSTALL_DIR is required.")
        return 1
    try:
        bin_path = install_opencode(version, install_dir, method, env=source)
    except (ValueError, RuntimeError, FileNotFoundError):  # quiet-ok: install_opencode already emitted ::error::
        return 1

    proc = subprocess.run([bin_path, "--version"], stdout=sys.stderr, env=dict(source), check=False)
    if proc.returncode != 0:
        common.error(f"Installed OpenCode binary '{bin_path}' failed '--version' check (exit {proc.returncode}).")
        return 1
    common.set_output("opencode-bin", bin_path, env=source)
    return 0
