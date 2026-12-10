"""Format and publish the PR review, inline diff comments, commit status, and step summary."""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
from collections.abc import Iterable, Mapping, Sequence
from pathlib import Path
from typing import Any

from bytemark import common, scans

MAX_REVIEW_BODY_CHARS = 65536
TRUNCATION_NOTICE = "\n\n*(Review body truncated to fit GitHub's 65,536-character limit.)*"
HUNK_NEW_RANGE_RE = re.compile(r"\+(\d+)(?:,(\d+))?")

RISK_LABELS: dict[int, str] = {
    1: "1/5 (Trivial)",
    2: "2/5 (Low)",
    3: "3/5 (Moderate)",
    4: "4/5 (High)",
    5: "5/5 (Critical)",
}


def risk_label(risk: int | str) -> str:
    """Return the human-readable Merge Risk label for score 1..5."""
    try:
        num = int(risk)
    except (TypeError, ValueError):  # quiet-ok: non-numeric risk formats literally as "<risk>/5"
        return f"{risk}/5"
    return RISK_LABELS.get(num, f"{num}/5")


def build_state_json(
    route: Mapping[str, Any],
    result: Mapping[str, Any],
    model_used: str = "unknown",
) -> str:
    """Build the compact hidden state JSON stored inside the PR review body."""
    br = result.get("blast_radius") or {}
    open_findings = [
        {
            "id": str(f.get("id") or ""),
            "severity": str(f.get("severity") or "low"),
            "file": str(f.get("file") or ""),
            "line": f.get("line") if f.get("line") is not None else 0,
            "title": str(f.get("title") or ""),
        }
        for f in (result.get("findings") or [])
        if isinstance(f, dict)
    ]
    state = {
        "version": 1,
        "reviewed_sha": route.get("head_sha") or "",
        "workflow": route.get("primary_workflow") or "",
        "matched_workflows": route.get("matched_workflows") or [],
        "door": route.get("door") or "unspecified",
        "review_mode": route.get("review_mode") or "initial",
        "model": model_used,
        "merge_risk": result.get("merge_risk"),
        "max_severity": result.get("max_severity"),
        "verdict": result.get("verdict"),
        "blast_radius_proven": br.get("proven") is True,
        "open_findings": open_findings,
    }
    return json.dumps(state, separators=(",", ":"), ensure_ascii=False)


def fit_review_body(
    header_section: str,
    model_body: str,
    footer_section: str,
    *,
    max_chars: int = MAX_REVIEW_BODY_CHARS,
) -> str:
    """Fit rendered review within max_chars by cutting only model_body, never header or footer."""
    full = f"{header_section}{model_body}{footer_section}"
    if len(full) <= max_chars:
        return full

    fixed_len = len(header_section) + len(footer_section)
    if fixed_len >= max_chars:
        return f"{header_section}{footer_section}"

    budget = max_chars - fixed_len - len(TRUNCATION_NOTICE)
    if budget <= 0:
        avail = max_chars - fixed_len
        return f"{header_section}{model_body[:avail]}{footer_section}"

    trimmed = model_body[:budget]
    last_nl = trimmed.rfind("\n")
    if last_nl >= int(budget * 0.8):
        trimmed = trimmed[:last_nl]
    return f"{header_section}{trimmed}{TRUNCATION_NOTICE}{footer_section}"


def render_review_markdown(
    route_file: str | Path,
    result_file: str | Path,
    body_file: str | Path,
    model_used: str = "unknown",
    *,
    scan_statuses: Sequence[Mapping[str, Any]] | None = None,
    scan_phase: str | None = None,
    env: Mapping[str, str] | None = None,
    max_chars: int = MAX_REVIEW_BODY_CHARS,
) -> str:
    """Render the final PR review Markdown document fitted to GitHub's character limit."""
    source = os.environ if env is None else env
    route = common.read_json_file(route_file)
    result = common.read_json_file(result_file)
    with open(body_file, "r", encoding="utf-8", errors="replace") as fh:
        model_body = fh.read()
    if model_body.endswith("\n"):
        model_body = model_body[:-1]

    risk = result.get("merge_risk")
    r_label = risk_label(risk)
    verdict = str(result.get("verdict") or "")
    max_sev = str(result.get("max_severity") or "")
    workflow = str(route.get("primary_workflow") or "")
    matched = ", ".join(str(w) for w in (route.get("matched_workflows") or []))
    door = str(route.get("door") or "")
    mode = str(route.get("review_mode") or "")

    br = result.get("blast_radius") or {}
    br_reach = str(br.get("reach") or "unknown")
    br_step = br.get("proof_step") if br.get("proof_step") is not None else 1
    br_proven = "proven" if br.get("proven") is True else "unproven"
    br_fact = str(br.get("safety_fact") or "unproven")

    rb = result.get("risk_breakdown") or {}
    score_parts: list[str] = []
    if isinstance(rb, Mapping):
        for field, label in (
            ("blast_radius", "blast"),
            ("finding_severity", "severity"),
            ("reversibility", "reversibility"),
            ("verification", "verification"),
            ("scope_alignment", "scope"),
        ):
            if rb.get(field) is not None:
                score_parts.append(f"{label} {rb[field]}/5")
    scores_row = f"| **Scores** | {', '.join(score_parts)} |\n" if score_parts else ""

    guardrail_notes = result.get("guardrail_notes") or []
    guardrail_block = ""
    if guardrail_notes:
        bullet_lines = "\n".join(f"- {note}" for note in guardrail_notes)
        guardrail_block = f"\n**Risk guardrails applied:**\n{bullet_lines}\n"

    # Scan status comes strictly from step outputs (SCAN_STATUSES / SCAN_PHASE), never disk or model text (I4).
    if scan_statuses is None and scan_phase is None:
        if "SCAN_STATUSES" in source or "SCAN_PHASE" in source:
            effective_statuses = scans.parse_statuses_json(source.get("SCAN_STATUSES", ""))
            effective_phase = source.get("SCAN_PHASE") if "SCAN_PHASE" in source else "done"
        else:
            effective_statuses = []
            effective_phase = None
    else:
        effective_statuses = list(scan_statuses or [])
        effective_phase = scan_phase
    scans_row, scans_block = scans.render_scan_status(effective_statuses, effective_phase)

    state_json = build_state_json(route, result, model_used)

    bot_name = common.env_str(source, "BOT_NAME", "ByteMark bot")
    avatar_ref = common.env_str(source, "ACTION_REF", "main")
    default_avatar = f"https://raw.githubusercontent.com/Bytefloww1013/ByteMark/{avatar_ref}/assets/bytemark-avatar.jpg"
    avatar_url = common.env_str(source, "BOT_AVATAR_URL", default_avatar)
    if avatar_url and avatar_url != "none":
        heading = (
            f'## <img src="{avatar_url}" width="24" height="24" align="absmiddle" alt="{bot_name}"> '
            f"{bot_name}: Merge Risk {r_label}"
        )
    else:
        heading = f"## {bot_name}: Merge Risk {r_label}"

    header_section = (
        f"{heading}\n\n"
        "| Field | Value |\n"
        "| --- | --- |\n"
        f"| **Merge Risk** | **{r_label}** |\n"
        f"| **Verdict** | `{verdict}` (max severity: `{max_sev}`) |\n"
        f"{scores_row}"
        f"| **Workflow** | `{workflow}` (matched: `{matched}`) |\n"
        f"| **Door** | `{door}` |\n"
        f"| **Review mode** | `{mode}` |\n"
        f"| **Blast Radius** | reach: `{br_reach}`, safety fact: {br_proven} (step {br_step}/5) |\n"
        f"| **Model** | `{model_used}` |\n"
        f"{scans_row}\n"
        f"**Safety fact:** {br_fact}\n"
        f"{guardrail_block}"
        f"{scans_block}\n"
        "---\n\n"
    )
    footer_section = f"\n\n<!-- bytemark-state: {state_json} -->\n"

    return fit_review_body(header_section, model_body, footer_section, max_chars=max_chars)


def _match_diff_stream(
    lines: Iterable[str],
    wanted_by_file: Mapping[str, set[int]],
) -> set[tuple[str, int]]:
    """Stream unified diff lines and return the subset of wanted (file, line) pairs on added/modified lines."""
    matched: set[tuple[str, int]] = set()
    current_file = ""
    wanted_lines: set[int] | None = None

    for raw_line in lines:
        if raw_line.startswith("+++ b/"):
            current_file = raw_line[6:].rstrip("\r\n")
            wanted_lines = wanted_by_file.get(current_file)
            continue
        if raw_line.startswith("+++ /dev/null"):
            current_file = ""
            wanted_lines = None
            continue
        if wanted_lines and raw_line.startswith("@@ "):
            match = HUNK_NEW_RANGE_RE.search(raw_line)
            if not match:
                continue
            start = int(match.group(1))
            count = int(match.group(2)) if match.group(2) is not None else 1
            if count <= 0:
                continue
            end = start + count
            for line_no in wanted_lines:
                if start <= line_no < end:
                    matched.add((current_file, line_no))
    return matched


def build_inline_comments(
    result_file: str | Path,
    base_ref: str = "main",
    repo_root: str = ".",
    *,
    env: Mapping[str, str] | None = None,
) -> list[dict[str, Any]]:
    """Build inline PR comments by streaming the diff against wanted finding lines (D5)."""
    source = os.environ if env is None else env
    result = common.read_json_file(result_file)
    findings = result.get("findings") or []

    candidates: list[tuple[str, int, dict[str, Any]]] = []
    wanted_by_file: dict[str, set[int]] = {}
    for finding in findings:
        if not isinstance(finding, dict):
            continue
        raw_path = finding.get("file")
        raw_line = finding.get("line")
        if not isinstance(raw_path, str) or not raw_path:
            continue
        if (
            isinstance(raw_line, bool)
            or not isinstance(raw_line, (int, float))
            or raw_line <= 0
            or int(raw_line) != raw_line
        ):
            continue
        norm_path = raw_path[2:] if raw_path.startswith("./") else raw_path
        line_no = int(raw_line)
        candidates.append((norm_path, line_no, finding))
        wanted_by_file.setdefault(norm_path, set()).add(line_no)

    if not candidates:
        return []

    diff_file = common.env_str(source, "OA_DIFF_FILE", "")
    if diff_file and os.path.isfile(diff_file):
        with open(diff_file, "r", encoding="utf-8", errors="replace") as fh:
            valid_pairs = _match_diff_stream(fh, wanted_by_file)
    elif os.path.exists(os.path.join(repo_root, ".git")):
        with subprocess.Popen(
            ["git", "-C", repo_root, "diff", "-U0", "--no-color", f"origin/{base_ref}...HEAD"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
        ) as proc:
            assert proc.stdout is not None
            assert proc.stderr is not None
            valid_pairs = _match_diff_stream(proc.stdout, wanted_by_file)
            err_output = proc.stderr.read()
            rc = proc.wait()
        if rc != 0:
            err_line = (err_output.strip().splitlines() or [""])[0][:160]
            detail = f": {err_line}" if err_line else ""
            common.warn(f"git diff failed while building inline comments (exit {rc}{detail}); skipping inline comments.")
            return []
    else:
        return []

    comments: list[dict[str, Any]] = []
    for norm_path, line_no, finding in candidates:
        if (norm_path, line_no) not in valid_pairs:
            continue
        sev = str(finding.get("severity") or "low").lower()
        title = str(finding.get("title") or "Finding")
        summary = str(finding.get("summary") or "")
        body = f"**[{sev}] {title}**" + (f"\n\n{summary}" if summary else "")
        comments.append(
            {
                "path": norm_path,
                "line": line_no,
                "side": "RIGHT",
                "body": body,
            }
        )
    return comments


def determine_review_event(merge_risk: int, fail_on_risk: int = 4, event_mode: str = "auto") -> str:
    """Choose the GitHub PR review event (COMMENT, REQUEST_CHANGES, or APPROVE)."""
    if event_mode == "comment":
        return "COMMENT"
    if event_mode == "auto":
        return "REQUEST_CHANGES" if merge_risk >= fail_on_risk else "COMMENT"
    if event_mode == "approve-clean":
        if merge_risk >= fail_on_risk:
            return "REQUEST_CHANGES"
        if merge_risk <= 2:
            return "APPROVE"
        return "COMMENT"
    return "COMMENT"


def _post_gh_review(
    repo: str,
    pr_number: int,
    payload: Mapping[str, Any],
    env: Mapping[str, str],
) -> tuple[bool, str]:
    """Post a PR review payload to GitHub via gh api --input -."""
    sub_env = dict(env)
    token = common.github_token(env)
    if token:
        sub_env["GH_TOKEN"] = token
    payload_bytes = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    try:
        proc = subprocess.run(
            ["gh", "api", "--method", "POST", f"repos/{repo}/pulls/{pr_number}/reviews", "--input", "-"],
            input=payload_bytes,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=sub_env,
            check=False,
        )
    except OSError as exc:
        common.warn(f"Failed to invoke gh api for PR review: {exc}")
        return False, ""
    if proc.returncode != 0:
        detail = common.format_stderr_detail(proc.stderr)
        common.warn(f"gh api POST repos/{repo}/pulls/{pr_number}/reviews failed (exit {proc.returncode}{detail}).")
        return False, ""
    return True, proc.stdout.decode("utf-8", errors="replace")


def post_review(
    route_file: str,
    result_file: str,
    body_file: str,
    model_used: str = "unknown",
    fail_on_risk: int = 4,
    status_context: str = "bytemark/review",
    review_event_mode: str = "auto",
    post_pr_review: bool = True,
    fail_job_on_risk: bool = True,
    post_inline_comments: bool = True,
    *,
    env: Mapping[str, str] | None = None,
) -> bool:
    """Render and publish the PR review, set commit status, write outputs, and enforce risk gate."""
    source = os.environ if env is None else env
    route = common.read_json_file(route_file)
    result = common.read_json_file(result_file)

    repo = str(route["repository"])
    pr_number = int(route["pr_number"])
    head_sha = str(route["head_sha"])
    base_ref = str(route.get("base_ref") or "main")
    merge_risk = int(result["merge_risk"])
    max_sev = str(result["max_severity"])
    verdict = str(result["verdict"])

    base_tmp = common.env_str(source, "RUNNER_TEMP") or tempfile.gettempdir()
    rendered_file = os.path.join(base_tmp, "opencode-review-final.md")
    rendered_body = render_review_markdown(route_file, result_file, body_file, model_used, env=source)
    with open(rendered_file, "w", encoding="utf-8") as fh:
        fh.write(rendered_body)

    # Inline comments are optional work (I10): never block posting the review.
    inline_comments: list[dict[str, Any]] = []
    if post_inline_comments:
        repo_root = common.env_str(source, "REPO_ROOT", ".")
        try:
            inline_comments = build_inline_comments(result_file, base_ref, repo_root, env=source)
        except Exception as exc:
            common.warn(f"Could not build inline comments ({exc}); posting review without inline comments.")
            inline_comments = []

    review_event = determine_review_event(merge_risk, fail_on_risk, review_event_mode)
    review_url = ""

    if post_pr_review:
        if common.env_bool(source, "OA_DRY_RUN", False):
            sys.stderr.write(
                f"[dry-run] post PR review ({review_event}, {len(inline_comments)} inline comments) "
                f"to {repo}#{pr_number}\n"
            )
            sys.stderr.flush()
            review_url = f"https://github.com/{repo}/pull/{pr_number}#dry-run"
        else:
            payload: dict[str, Any] = {
                "commit_id": head_sha,
                "event": review_event,
                "body": rendered_body,
            }
            if inline_comments:
                payload["comments"] = inline_comments

            ok, response_text = _post_gh_review(repo, pr_number, payload, source)
            if not ok:
                if inline_comments:
                    common.warn(
                        f"GitHub rejected PR review with {len(inline_comments)} inline comment(s); retrying body-only."
                    )
                    body_only = {"commit_id": head_sha, "event": review_event, "body": rendered_body}
                    ok, response_text = _post_gh_review(repo, pr_number, body_only, source)
                if not ok:
                    if review_event != "COMMENT":
                        common.warn(f"GitHub rejected review event '{review_event}'; retrying as COMMENT.")
                        comment_payload = {"commit_id": head_sha, "event": "COMMENT", "body": rendered_body}
                        ok, response_text = _post_gh_review(repo, pr_number, comment_payload, source)
                    if not ok:
                        common.error(f"Failed to publish PR review to {repo}#{pr_number}.")
                        return False

            if response_text.strip():
                try:
                    resp_obj = json.loads(response_text)
                    if isinstance(resp_obj, dict):
                        review_url = str(resp_obj.get("html_url") or "")
                except json.JSONDecodeError as exc:
                    common.warn(f"Could not parse review response JSON for html_url: {exc}")

    r_label = risk_label(merge_risk)
    status_state = "failure" if merge_risk >= fail_on_risk else "success"
    status_desc = f"Merge Risk {r_label} ({verdict}, max severity: {max_sev})"
    status_ok = common.set_commit_status(
        status_state, status_desc, status_context, review_url, head_sha, repo, env=source
    )

    common.set_output("merge-risk", str(merge_risk), env=source)
    common.set_output("max-severity", max_sev, env=source)
    common.set_output("verdict", verdict, env=source)
    common.set_output("review-event", review_event, env=source)
    common.set_output("review-url", review_url, env=source)
    common.set_output("rendered-review-file", rendered_file, env=source)
    common.set_output("status-set", "true" if status_ok else "false", env=source)

    bot_name = common.env_str(source, "BOT_NAME", "ByteMark bot")
    summary_lines = [
        f"### {bot_name} review result",
        "",
        f"- **Merge Risk:** {r_label}",
        f"- **Verdict:** `{verdict}` (max severity: `{max_sev}`)",
        f"- **Model used:** `{model_used}`",
        f"- **Status ({status_context}):** `{status_state}`",
    ]
    if review_url:
        summary_lines.append(f"- **Review:** {review_url}")
    summary_lines.append("")
    summary_lines.append("")
    common.append_step_summary("\n".join(summary_lines), env=source)

    if fail_job_on_risk and merge_risk >= fail_on_risk:
        common.error(f"Merge Risk {merge_risk}/5 meets or exceeds fail-on-risk threshold ({fail_on_risk}).")
        return False
    return True


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for the post command."""
    source = os.environ if env is None else env
    route_file = common.env_str(source, "ROUTE_FILE")
    result_file = common.env_str(source, "RESULT_FILE")
    body_file = common.env_str(source, "REVIEW_BODY_FILE")
    if not route_file:
        common.error("ROUTE_FILE is required.")
        return 1
    if not result_file:
        common.error("RESULT_FILE is required.")
        return 1
    if not body_file:
        common.error("REVIEW_BODY_FILE is required.")
        return 1

    ok = post_review(
        route_file,
        result_file,
        body_file,
        model_used=common.env_str(source, "MODEL_USED", "unknown"),
        fail_on_risk=common.env_int(source, "FAIL_ON_RISK", 4),
        status_context=common.env_str(source, "STATUS_CONTEXT", "bytemark/review"),
        review_event_mode=common.env_str(source, "REVIEW_EVENT_MODE", "auto"),
        post_pr_review=common.env_bool(source, "POST_PR_REVIEW", True),
        fail_job_on_risk=common.env_bool(source, "FAIL_JOB_ON_RISK", True),
        post_inline_comments=common.env_bool(source, "POST_INLINE_COMMENTS", True),
        env=source,
    )
    return 0 if ok else 1
