"""Decide whether the harness CI checks run (the FF-0002-6 selector).

On a push the checks always run. On a pull request they skip only when the checkout is the
pull request's current merge commit, its first parent is the pull request's base, and a nonempty
diff between them names no shared path. Any missing value, mismatch, Git error or empty diff runs
the checks. The decision goes to GITHUB_OUTPUT as run=true or run=false. A crash fails the job.

Environment: GITHUB_EVENT_NAME, GITHUB_SHA, GITHUB_OUTPUT, and PR_BASE_SHA, the pull request's
base.sha from the event payload.
"""

from __future__ import annotations

import os
import subprocess
import sys
from typing import Mapping

# ADR-0002 invariant 6, plus the Action normalizer and the shared result-block schema (#57).
SHARED_PREFIXES = (b"harness/", b"agents/", b"skills/", b"workflows/")
SHARED_FILES = (
    # Changes to the harness job and the checks it runs must exercise them, too.
    b".github/workflows/ci.yml",
    b".github/scripts/harness_select.py",
    b"tests/test_harness_crate_graph.py",
    b"tests/test_harness_engine.py",
    # TestRealBinaryCompatibility reads FIXTURE_DIR from this module (#161).
    b"tests/harness_stubs.py",
    b"action.yml",
    b"bytemark/post_review.py",
    # post_review.py reads and calls gh through this module (#268).
    b"bytemark/own_reviews.py",
    b"bytemark/run_opencode.py",
    # The telemetry end-to-end test scores a fresh trace with this module (#203).
    b"bytemark/run_trace.py",
    # run_trace.py imports its redaction rules from this module (#233).
    b"bytemark/token_shapes.py",
    b"bytemark/harness.py",
    # The config loader's secret-name rule must match SECRET_ENV_VAR_PATTERN here (#59).
    b"bytemark/common.py",
    # Harness CI provisions bwrap via bytemark.sandbox.provision (FF-0003-10, #64).
    b"bytemark/sandbox.py",
    # The probe-rg job and the Action dispatch entry use these (#133).
    b".github/scripts/probe_rg.py",
    b"scripts/bytemark.py",
    b"schemas/review-result.schema.json",
    # The kernel verdict parity test reads this shared table (#128).
    b"tests/fixtures/verdict-parity.json",
    # The scan grade parity tests read this shared table (#142).
    b"tests/fixtures/scan-grade-parity.json",
    # The telemetry-log redaction tests read this shared table (#203).
    b"tests/fixtures/run_trace/redaction-cases.json",
)


def is_shared(path: bytes) -> bool:
    return path in SHARED_FILES or path.startswith(SHARED_PREFIXES)


def _git(*args: str) -> bytes | None:
    proc = subprocess.run(["git", *args], capture_output=True, check=False)
    return proc.stdout if proc.returncode == 0 else None


def _rev(spec: str) -> str | None:
    out = _git("rev-parse", "--verify", "--quiet", spec)
    return out.decode("ascii", "replace").strip() if out is not None else None


def decide(env: Mapping[str, str]) -> tuple[bool, str]:
    event = env.get("GITHUB_EVENT_NAME", "")
    if event != "pull_request":
        return True, f"event `{event or 'missing'}` runs every check"
    merge_sha = env.get("GITHUB_SHA", "")
    base_sha = env.get("PR_BASE_SHA", "")
    if not merge_sha or not base_sha:
        return True, "GITHUB_SHA or PR_BASE_SHA is missing"
    head = _rev("HEAD")
    if head != merge_sha:
        return True, f"HEAD {head or 'is unreadable'} is not the merge commit {merge_sha}"
    parent = _rev("HEAD^1")
    if parent != base_sha:
        return True, f"the first parent {parent or 'is unreadable'} is not the pull request base {base_sha}"
    out = _git("diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD")
    if out is None:
        return True, "git diff failed"
    paths = [p for p in out.split(b"\0") if p]
    if not paths:
        return True, "the diff against the base is empty"
    shared = [p for p in paths if is_shared(p)]
    if shared:
        first = shared[0].decode("utf-8", "replace")
        return True, f"{len(shared)} of {len(paths)} changed paths are shared, first `{first}`"
    return False, f"none of the {len(paths)} changed paths is shared"


def main() -> int:
    run, reason = decide(os.environ)
    print(f"harness checks: {'run' if run else 'skip'}: {reason}")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as fh:
        fh.write(f"run={'true' if run else 'false'}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
