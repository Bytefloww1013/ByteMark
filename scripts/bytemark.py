#!/usr/bin/env python3
"""Isolated launcher for ByteMark v2 Python commands.

Run as: python3 -I <ACTION_PATH>/scripts/bytemark.py <command> [args]
Under -I, Python omits cwd and PYTHON* env vars from sys.path; this launcher
inserts the action root directory so only ByteMark's own package is importable.
"""

from __future__ import annotations

import os
import sys

ACTION_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
if ACTION_ROOT not in sys.path:
    sys.path.insert(0, ACTION_ROOT)

from bytemark import (  # noqa: E402
    collect_logs,
    common,
    finalize,
    harness,
    install,
    opencode_version,
    post_review,
    prepare_config,
    route,
    run_opencode,
    sandbox,
    scans,
)

COMMANDS = {
    "route": route.main,
    "version": opencode_version.main,
    "install": install.main,
    "prepare": prepare_config.main,
    "scans": scans.main,
    "run": run_opencode.main,
    "harness-warnings": harness.main_warnings,
    "ensure-rg": sandbox.main_ensure_rg,
    "harness-run": harness.main_run,
    "harness-normalize": harness.main_normalize,
    "post": post_review.main,
    "skip-status": post_review.main_skip_status,
    "finalize": finalize.main,
    "pending": finalize.set_pending_status,
    "collect-logs": collect_logs.main,
}


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if not args or args[0] in ("-h", "--help"):
        names = "|".join(COMMANDS)
        sys.stderr.write(f"Usage: python3 -I scripts/bytemark.py <{names}>\n")
        return 0 if args else 2

    cmd = args[0]
    handler = COMMANDS.get(cmd)
    if handler is None:
        common.error(f"Unknown ByteMark command '{cmd}'. Expected one of: {', '.join(COMMANDS)}.")
        return 2
    return int(handler())


if __name__ == "__main__":
    raise SystemExit(main())
