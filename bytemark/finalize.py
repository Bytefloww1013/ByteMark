"""Commit status helpers: pending status and finalizer guarantee (I8)."""

from __future__ import annotations

import os
from collections.abc import Mapping

from bytemark import common


def set_pending_status(*, env: Mapping[str, str] | None = None) -> int:
    """Set the initial pending commit status before running scans and OpenCode."""
    source = os.environ if env is None else env
    workflow = common.env_str(source, "WORKFLOW_NAME", "default")
    mode = common.env_str(source, "REVIEW_MODE", "initial")
    context = common.env_str(source, "STATUS_CONTEXT", "bytemark/review")
    description = f"Running {workflow} review ({mode})..."
    common.set_commit_status("pending", description, context, env=source)
    return 0


def finalize_status(
    *,
    route_skip: bool,
    post_status_set: bool,
    run_outcome: str = "",
    engine: str = "",
    review_started: str = "",
    post_outcome: str = "",
    job_status: str = "",
    status_context: str = "bytemark/review",
    head_sha: str | None = None,
    repo: str | None = None,
    env: Mapping[str, str] | None = None,
) -> bool:
    """Ensure a started review never leaves its commit status pending or unreported (I8)."""
    if route_skip or post_status_set:
        return True

    # Only the harness step reports `review-started`, so other engines keep the "all model tiers" text.
    if run_outcome == "failure" and engine == "harness" and review_started == "unknown":
        description = "ByteMark review engine stopped before it recorded a model attempt. See the job log."
    elif run_outcome == "failure" and engine == "harness" and review_started != "true":
        description = "ByteMark review engine could not start. See the job log."
    elif run_outcome == "failure":
        description = "ByteMark review failed across all model tiers."
    elif post_outcome == "failure":
        description = "ByteMark review finished but failed while posting the review."
    elif post_outcome == "success":
        description = "ByteMark review finished, but setting the final commit status failed."
    elif job_status == "cancelled" or run_outcome == "cancelled" or post_outcome == "cancelled":
        description = "ByteMark review was cancelled before completion."
    else:
        description = "ByteMark review failed before posting a result."

    return common.set_commit_status(
        "error",
        description,
        status_context,
        "",
        head_sha,
        repo,
        env=env,
    )


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for the finalize command (always exits 0)."""
    source = os.environ if env is None else env
    finalize_status(
        route_skip=common.env_bool(source, "ROUTE_SKIP", False),
        post_status_set=common.env_bool(source, "POST_STATUS_SET", False),
        run_outcome=common.env_str(source, "RUN_OUTCOME", ""),
        engine=common.env_str(source, "ENGINE", ""),
        review_started=common.env_str(source, "REVIEW_STARTED", ""),
        post_outcome=common.env_str(source, "POST_OUTCOME", ""),
        job_status=common.env_str(source, "JOB_STATUS", ""),
        status_context=common.env_str(source, "STATUS_CONTEXT", "bytemark/review"),
        env=source,
    )
    return 0
