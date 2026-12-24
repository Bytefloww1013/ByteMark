"""Format and publish the PR review, inline diff comments, commit status, and step summary."""

from __future__ import annotations

import io
import json
import math
import os
import re
import subprocess
import sys
import tempfile
from collections.abc import Iterable, Iterator, Mapping, Sequence
from pathlib import Path
from typing import Any, TextIO

from bytemark import collect_logs, common, harness, route as routing, scans

MAX_REVIEW_BODY_CHARS = 65536
TRUNCATION_NOTICE = "\n\n*(Review body truncated to fit GitHub's 65,536-character limit.)*"
FIELD_TRUNCATION_MARKER = "... [truncated]"
HUNK_RANGES_RE = re.compile(r"@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
GIT_QUOTED_CHAR_RE = re.compile(rb"\\([0-7]{3}|.)")
GIT_QUOTED_CHARS = {b"a": b"\a", b"b": b"\b", b"t": b"\t", b"n": b"\n", b"v": b"\v", b"f": b"\f", b"r": b"\r"}
# Files that prepare saves beside OpenCode's diff: the diff that ends at the PR head, and head-to-checkout hunks.
HEAD_DIFF_SUFFIX = ".head"
LINE_MAP_SUFFIX = ".lines"
SINGLE_LINE_RE = re.compile(r"[\r\n]+")

# Per-field bounds for model-supplied values placed into fixed review sections.
MAX_SHORT_FIELD_CHARS = 64
MAX_VERDICT_CHARS = 64
MAX_SCORE_VALUE_CHARS = 24
MAX_REACH_CHARS = 64
MAX_PROOF_STEP_CHARS = 24
MAX_SAFETY_FACT_CHARS = 500
MAX_GUARDRAIL_NOTES = 10
MAX_GUARDRAIL_NOTE_CHARS = 300

# Per-field bounds for harness- and route-supplied values placed into fixed review sections.
MAX_BOT_NAME_CHARS = 128
MAX_AVATAR_URL_CHARS = 1024
MAX_WORKFLOW_NAME_CHARS = 128
MAX_MODEL_NAME_CHARS = 256
MAX_SHA_CHARS = 128
MAX_MATCHED_WORKFLOWS_DISPLAY = 20
MAX_MATCHED_WORKFLOWS_DISPLAY_CHARS = 512

# Bounds for hidden bytemark-state JSON block (route metadata budget is independent of findings budget).
MAX_STATE_JSON_CHARS = 8192
MAX_STATE_MATCHED_WORKFLOWS = 20
MAX_STATE_MATCHED_WORKFLOWS_CHARS = 1024
MAX_STATE_OPEN_FINDINGS = 50
MAX_FINDING_ID_CHARS = 64
MAX_FINDING_FILE_CHARS = 256
MAX_FINDING_TITLE_CHARS = 200

RISK_LABELS: dict[int, str] = {
    1: "1/5 (Trivial)",
    2: "2/5 (Low)",
    3: "3/5 (Moderate)",
    4: "4/5 (High)",
    5: "5/5 (Critical)",
}

# The review state that GitHub records for each event that stays in force until it is replaced or dismissed.
DECISION_STATES: dict[str, str] = {"REQUEST_CHANGES": "CHANGES_REQUESTED", "APPROVE": "APPROVED"}
# The keys that build_state_json, and every earlier release, always writes.
REVIEW_STATE_KEYS = frozenset(
    {
        "version",
        "reviewed_sha",
        "workflow",
        "matched_workflows",
        "door",
        "review_mode",
        "model",
        "merge_risk",
        "max_severity",
        "verdict",
        "blast_radius_proven",
        "open_findings",
    }
)


def _bound_field(
    value: Any,
    max_chars: int,
    *,
    marker: str = FIELD_TRUNCATION_MARKER,
    single_line: bool = True,
) -> str:
    """Convert a model-supplied value to text and cap its length with a visible marker."""
    text = "" if value is None else str(value)
    if single_line and ("\n" in text or "\r" in text):
        text = SINGLE_LINE_RE.sub(" ", text)
    if len(text) <= max_chars:
        return text
    if max_chars <= 0:
        return ""
    if max_chars <= len(marker):
        return marker[:max_chars]
    keep = max_chars - len(marker)
    return f"{text[:keep]}{marker}"


def _normalize_finding_line(value: Any) -> int:
    """Return a bounded integer line number for hidden review state, or 0 for non-integer values."""
    if isinstance(value, bool) or value is None:
        return 0
    if isinstance(value, int):
        return value if -1_000_000_000 <= value <= 1_000_000_000 else 0
    if isinstance(value, float) and math.isfinite(value) and int(value) == value:
        as_int = int(value)
        return as_int if -1_000_000_000 <= as_int <= 1_000_000_000 else 0
    return 0


def _format_bounded_list(
    items: Any,
    *,
    max_items: int,
    max_item_chars: int,
    max_total_chars: int,
) -> str:
    """Join bounded single-line items within max_items and max_total_chars, appending '+N more' when cut."""
    if not isinstance(items, Sequence) or isinstance(items, (str, bytes)):
        return ""
    total = len(items)
    if total == 0:
        return ""

    kept: list[str] = []
    used = 0
    for idx, raw_item in enumerate(items):
        if len(kept) >= max_items:
            break
        bounded = _bound_field(raw_item, max_item_chars)
        remaining_after = total - (idx + 1)
        sep_len = 2 if kept else 0
        suffix_len = len(f", +{remaining_after} more") if remaining_after > 0 else 0
        if used + sep_len + len(bounded) + suffix_len > max_total_chars:
            if not kept:
                avail = max_total_chars - suffix_len
                if avail > 0:
                    kept.append(_bound_field(raw_item, min(max_item_chars, avail)))
            break
        kept.append(bounded)
        used += sep_len + len(bounded)

    omitted = total - len(kept)
    if omitted > 0:
        return f"{', '.join(kept)}, +{omitted} more" if kept else f"+{omitted} more"
    return ", ".join(kept)


def _serialize_state(obj: Any) -> str:
    """Serialize compact JSON and escape HTML comment terminators and Unicode line separators."""
    raw = json.dumps(obj, separators=(",", ":"), ensure_ascii=False)
    return (
        common.sanitize_utf8(raw)
        .replace("-->", r"--\u003e")
        .replace("\u0085", r"\u0085")
        .replace("\u2028", r"\u2028")
        .replace("\u2029", r"\u2029")
    )


def risk_label(risk: int | str) -> str:
    """Return the human-readable Merge Risk label for score 1..5."""
    try:
        num = int(risk)
    except (TypeError, ValueError, OverflowError):  # quiet-ok: non-numeric risk formats literally as "<risk>/5"
        return _bound_field(f"{risk}/5", MAX_SHORT_FIELD_CHARS)
    if num in RISK_LABELS:
        return RISK_LABELS[num]
    return _bound_field(f"{num}/5", MAX_SHORT_FIELD_CHARS)


def build_state_json(
    route: Mapping[str, Any],
    result: Mapping[str, Any],
    model_used: str = "unknown",
    *,
    max_chars: int = MAX_STATE_JSON_CHARS,
) -> str:
    """Build the compact hidden state JSON stored inside the PR review body."""
    raw_br = result.get("blast_radius")
    br: Mapping[str, Any] = raw_br if isinstance(raw_br, Mapping) else {}

    raw_risk = result.get("merge_risk")
    if raw_risk is None:
        state_risk: Any = None
    elif isinstance(raw_risk, int) and not isinstance(raw_risk, bool) and -1_000_000_000 <= raw_risk <= 1_000_000_000:
        state_risk = raw_risk
    else:
        state_risk = _bound_field(raw_risk, MAX_SHORT_FIELD_CHARS)

    raw_max_sev = result.get("max_severity")
    state_max_sev = None if raw_max_sev is None else _bound_field(raw_max_sev, MAX_SHORT_FIELD_CHARS)

    raw_verdict = result.get("verdict")
    state_verdict = None if raw_verdict is None else _bound_field(raw_verdict, MAX_VERDICT_CHARS)

    raw_findings = result.get("findings")
    finding_dicts = (
        [f for f in raw_findings if isinstance(f, Mapping)]
        if isinstance(raw_findings, Sequence) and not isinstance(raw_findings, (str, bytes))
        else []
    )
    total_findings = len(finding_dicts)
    candidate_findings = [
        {
            "id": _bound_field(f.get("id") or "", MAX_FINDING_ID_CHARS, single_line=False),
            "severity": _bound_field(f.get("severity") or "low", MAX_SHORT_FIELD_CHARS, single_line=False),
            "file": _bound_field(f.get("file") or "", MAX_FINDING_FILE_CHARS, single_line=False),
            "line": _normalize_finding_line(f.get("line")),
            "title": _bound_field(f.get("title") or "", MAX_FINDING_TITLE_CHARS, single_line=False),
        }
        for f in finding_dicts[:MAX_STATE_OPEN_FINDINGS]
    ]

    raw_matched = route.get("matched_workflows")
    matched_seq = (
        raw_matched if isinstance(raw_matched, Sequence) and not isinstance(raw_matched, (str, bytes)) else []
    )
    total_workflows = len(matched_seq)

    state: dict[str, Any] = {
        "version": 1,
        "reviewed_sha": _bound_field(route.get("head_sha") or "", MAX_SHA_CHARS),
        "workflow": _bound_field(route.get("primary_workflow") or "", MAX_WORKFLOW_NAME_CHARS),
        "matched_workflows": [],
        "door": _bound_field(route.get("door") or "unspecified", MAX_SHORT_FIELD_CHARS),
        "review_mode": _bound_field(route.get("review_mode") or "initial", MAX_SHORT_FIELD_CHARS),
        "model": _bound_field(model_used, MAX_MODEL_NAME_CHARS),
        "merge_risk": state_risk,
        "max_severity": state_max_sev,
        "verdict": state_verdict,
        "blast_radius_proven": br.get("proven") is True,
        "open_findings": [],
    }
    base_len = len(_serialize_state(state))

    # Bound matched_workflows within its own budget independently of the findings budget.
    wf_budget = min(MAX_STATE_MATCHED_WORKFLOWS_CHARS, max(0, max_chars - base_len))
    kept_workflows: list[str] = []
    wf_used = 0
    for idx, raw_wf in enumerate(matched_seq[:MAX_STATE_MATCHED_WORKFLOWS]):
        wf_name = _bound_field(raw_wf, MAX_WORKFLOW_NAME_CHARS)
        item_len = len(_serialize_state(wf_name)) + (1 if kept_workflows else 0)
        remaining_after = total_workflows - (idx + 1)
        trunc_overhead = len(f',"matched_workflows_truncated":{remaining_after}') if remaining_after > 0 else 0
        if wf_used + item_len + trunc_overhead > wf_budget:
            break
        kept_workflows.append(wf_name)
        wf_used += item_len

    omitted_workflows = total_workflows - len(kept_workflows)
    state["matched_workflows"] = kept_workflows
    if omitted_workflows > 0:
        trunc_overhead = len(f',"matched_workflows_truncated":{omitted_workflows}')
        if base_len + wf_used + trunc_overhead <= max_chars:
            state["matched_workflows_truncated"] = omitted_workflows

    current_len = len(_serialize_state(state))
    kept_findings: list[dict[str, Any]] = []

    for idx, item in enumerate(candidate_findings):
        item_len = len(_serialize_state(item)) + (1 if kept_findings else 0)
        remaining_after = total_findings - (idx + 1)
        trunc_overhead = len(f',"open_findings_truncated":{remaining_after}') if remaining_after > 0 else 0
        if current_len + item_len + trunc_overhead > max_chars:
            break
        kept_findings.append(item)
        current_len += item_len

    omitted = total_findings - len(kept_findings)
    state["open_findings"] = kept_findings
    if omitted > 0:
        trunc_overhead = len(f',"open_findings_truncated":{omitted}')
        if current_len + trunc_overhead <= max_chars:
            state["open_findings_truncated"] = omitted
    return _serialize_state(state)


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
    if fixed_len > max_chars:
        raise ValueError(f"Fixed review sections ({fixed_len} chars) exceed max_chars ({max_chars}).")
    if fixed_len == max_chars:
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
    verdict = _bound_field(result.get("verdict") or "", MAX_VERDICT_CHARS)
    max_sev = _bound_field(result.get("max_severity") or "", MAX_SHORT_FIELD_CHARS)
    workflow = _bound_field(route.get("primary_workflow") or "", MAX_WORKFLOW_NAME_CHARS)
    matched = _format_bounded_list(
        route.get("matched_workflows"),
        max_items=MAX_MATCHED_WORKFLOWS_DISPLAY,
        max_item_chars=MAX_WORKFLOW_NAME_CHARS,
        max_total_chars=MAX_MATCHED_WORKFLOWS_DISPLAY_CHARS,
    )
    # Repo config can set these names.
    workflow_cell = common.code_span(workflow, table_cell=True)
    matched_cell = common.code_span(matched, table_cell=True)
    door = _bound_field(route.get("door") or "", MAX_SHORT_FIELD_CHARS)
    mode = _bound_field(route.get("review_mode") or "", MAX_SHORT_FIELD_CHARS)
    bounded_model = _bound_field(model_used, MAX_MODEL_NAME_CHARS)

    raw_br = result.get("blast_radius")
    br: Mapping[str, Any] = raw_br if isinstance(raw_br, Mapping) else {}
    br_reach = _bound_field(br.get("reach") or "unknown", MAX_REACH_CHARS)
    br_step_val = br.get("proof_step") if br.get("proof_step") is not None else 1
    br_step = _bound_field(br_step_val, MAX_PROOF_STEP_CHARS)
    br_proven = "proven" if br.get("proven") is True else "unproven"
    br_fact = _bound_field(br.get("safety_fact") or "unproven", MAX_SAFETY_FACT_CHARS)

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
                score_val = _bound_field(rb[field], MAX_SCORE_VALUE_CHARS)
                score_parts.append(f"{label} {score_val}/5")
    scores_row = f"| **Scores** | {', '.join(score_parts)} |\n" if score_parts else ""

    raw_notes = result.get("guardrail_notes")
    guardrail_notes = (
        raw_notes if isinstance(raw_notes, Sequence) and not isinstance(raw_notes, (str, bytes)) else []
    )
    guardrail_block = ""
    if guardrail_notes:
        bounded_notes = [
            f"- {_bound_field(note, MAX_GUARDRAIL_NOTE_CHARS)}"
            for note in guardrail_notes[:MAX_GUARDRAIL_NOTES]
        ]
        omitted_notes = len(guardrail_notes) - MAX_GUARDRAIL_NOTES
        if omitted_notes > 0:
            bounded_notes.append(f"- {FIELD_TRUNCATION_MARKER} ({omitted_notes} more guardrail notes omitted)")
        bullet_lines = "\n".join(bounded_notes)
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

    bot_name = _bound_field(common.env_str(source, "BOT_NAME", "ByteMark bot"), MAX_BOT_NAME_CHARS)
    avatar_ref = _bound_field(common.env_str(source, "ACTION_REF", "main"), MAX_SHORT_FIELD_CHARS)
    default_avatar = f"https://raw.githubusercontent.com/Bytefloww1013/ByteMark/{avatar_ref}/assets/bytemark-avatar.jpg"
    avatar_url = SINGLE_LINE_RE.sub("", common.env_str(source, "BOT_AVATAR_URL", default_avatar))
    if avatar_url and avatar_url != "none" and len(avatar_url) <= MAX_AVATAR_URL_CHARS:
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
        f"| **Workflow** | {workflow_cell} (matched: {matched_cell}) |\n"
        f"| **Door** | `{door}` |\n"
        f"| **Review mode** | `{mode}` |\n"
        f"| **Blast Radius** | reach: `{br_reach}`, safety fact: {br_proven} (step {br_step}/5) |\n"
        f"| **Model** | `{bounded_model}` |\n"
        f"{scans_row}\n"
        f"**Safety fact:** {br_fact}\n"
        f"{guardrail_block}"
        f"{scans_block}\n"
        "---\n\n"
    )
    footer_wrapper_len = len("\n\n<!-- bytemark-state:  -->\n")
    state_max_chars = min(MAX_STATE_JSON_CHARS, max(0, max_chars - len(header_section) - footer_wrapper_len))
    state_json = build_state_json(route, result, model_used, max_chars=state_max_chars)
    footer_section = f"\n\n<!-- bytemark-state: {state_json} -->\n"

    return fit_review_body(header_section, model_body, footer_section, max_chars=max_chars)


def _diff_header_path(raw_line: str) -> str | None:
    """Return the new path of a `+++` diff header, "" for a deleted file, or None when the line is not such a header."""
    if raw_line.startswith("+++ /dev/null"):
        return ""
    if not raw_line.startswith(("+++ b/", '+++ "b/')):
        return None
    # Git ends the header with a tab when the path has a space.
    name = raw_line[4:].rstrip("\r\n").removesuffix("\t")
    if name.startswith('"'):

        def unquote(match: re.Match[bytes]) -> bytes:
            char = match.group(1)
            return bytes([int(char, 8) & 0xFF]) if len(char) == 3 else GIT_QUOTED_CHARS.get(char, char)

        quoted = name[1:].removesuffix('"').encode("utf-8", errors="replace")
        name = GIT_QUOTED_CHAR_RE.sub(unquote, quoted).decode("utf-8", errors="replace")
    return name[2:]


def _diff_hunks(lines: Iterable[str]) -> Iterator[tuple[str, tuple[int, int, int, int]]]:
    """Yield (new path, (old start, old count, new start, new count)) for each hunk of a unified diff.

    The counts say where a hunk ends, so an added source line such as `++ b/x.py` is not read as a file header.
    """
    current_file = ""
    old_left = new_left = 0
    for raw_line in lines:
        if old_left > 0 or new_left > 0:
            old_left -= raw_line.startswith(("-", " "))
            new_left -= raw_line.startswith(("+", " "))
        elif (header_path := _diff_header_path(raw_line)) is not None:
            current_file = header_path
        elif match := HUNK_RANGES_RE.match(raw_line):
            old_start, old_left, new_start, new_left = (int(group or 1) for group in match.groups())
            yield current_file, (old_start, old_left, new_start, new_left)


def _match_diff_stream(
    lines: Iterable[str],
    wanted_by_file: Mapping[str, set[int]],
) -> set[tuple[str, int]]:
    """Stream unified diff lines and return the subset of wanted (file, line) pairs on added/modified lines."""
    matched: set[tuple[str, int]] = set()
    for path, (_, _, start, count) in _diff_hunks(lines):
        for line_no in wanted_by_file.get(path, ()):
            if start <= line_no < start + count:
                matched.add((path, line_no))
    return matched


def _head_line(line_no: int, hunks: Iterable[tuple[int, int, int, int]]) -> int | None:
    """Map a line of the checked-out file to its line at the PR head, or None when the head has no such line."""
    offset = 0
    for old_start, old_count, new_start, new_count in hunks:
        # With a count of 0, git gives the line before the gap, so the next line starts one later.
        new_next = new_start + (new_count or 1)
        if line_no < (new_start if new_count else new_next):
            break
        if line_no < new_next:
            return None
        offset = old_start + (old_count or 1) - new_next
    return line_no + offset


def _lines_at_head(lines: Iterable[str], wanted_by_file: Mapping[str, set[int]]) -> dict[tuple[str, int], int]:
    """Map each wanted (file, line) of the checkout to its PR head line, from a zero-context head-to-checkout diff."""
    hunks_by_file: dict[str, list[tuple[int, int, int, int]]] = {}
    for path, hunk in _diff_hunks(lines):
        if path in wanted_by_file:
            hunks_by_file.setdefault(path, []).append(hunk)
    mapped: dict[tuple[str, int], int] = {}
    for path, wanted in wanted_by_file.items():
        for line_no in wanted:
            head_line = _head_line(line_no, hunks_by_file.get(path, []))
            if head_line is not None:
                mapped[(path, line_no)] = head_line
    return mapped


def trusted_diff_command(repo_root: str, *revisions: str) -> list[str]:
    """Return the zero-context diff command for revisions with hooks, external diff and textconv off."""
    return [
        "git",
        "-C",
        repo_root,
        *common.GIT_SAFE_FLAGS,
        "diff",
        "-U0",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        *revisions,
        "--",
    ]


def _has_commit(repo_root: str, sha: str, env: Mapping[str, str]) -> bool:
    """Return True when the checkout holds the commit, or warn that the review gets no inline comments."""
    command = ["git", "-C", repo_root, *common.GIT_SAFE_FLAGS, "rev-parse", "--verify", "--quiet"]
    try:
        proc = subprocess.run(
            [*command, "--end-of-options", f"{sha}^{{commit}}"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=common.trusted_git_env(env),
            check=False,
        )
    except OSError as exc:
        common.warn(f"Could not look up the head commit ({exc}), so the review will have no inline comments.")
        return False
    if proc.returncode != 0:
        common.warn(
            f"The checkout does not contain the pull request's head commit {sha[:12]}, so the review will have no "
            "inline comments. Set `fetch-depth: 0` on the `actions/checkout` step."
        )
    return proc.returncode == 0


def precompute_diff(
    repo_root: str,
    base_ref: str,
    out_path: str,
    env: Mapping[str, str] | None = None,
    *,
    head_sha: str = "",
    engine: str = "opencode",
) -> bool:
    """Save the inline-comment diff before OpenCode starts, so the post step never runs git after the model shell.

    The harness reads files at the PR head, so its diff ends at head_sha. OpenCode reads the checked-out
    files, which are the merge commit in the quick start. Its out_path keeps the diff of those files, because a
    review without bash reads it as the PR patch. Two files beside it hold the diff that ends at the head SHA and the
    diff that maps checkout lines to head lines.

    When the checkout lacks the head commit, this function warns and saves an empty filter diff. That diff matches no
    finding, so the post step adds no second warning.
    """
    source = os.environ if env is None else env
    if not os.path.exists(os.path.join(repo_root, ".git")):
        common.warn(f"'{repo_root}' is not a git checkout, so the review will have no inline comments.")
        return False
    if not head_sha:
        return _save_diff(repo_root, [f"origin/{base_ref}...HEAD"], out_path, source)
    head_range = f"origin/{base_ref}...{head_sha}"
    if engine == "harness":
        if _has_commit(repo_root, head_sha, source):
            return _save_diff(repo_root, [head_range], out_path, source)
        Path(out_path).write_bytes(b"")
        return True
    head_diff = out_path + HEAD_DIFF_SUFFIX
    checkout_range = f"origin/{base_ref}...HEAD"
    if not _has_commit(repo_root, head_sha, source):
        # A review without bash still reads out_path as its patch. _has_commit already gave the one warning.
        if not _save_diff(repo_root, [checkout_range], out_path, source, quiet=True):
            Path(out_path).write_bytes(b"")
        Path(head_diff).write_bytes(b"")
        return True
    if not _save_diff(repo_root, [checkout_range], out_path, source):
        return False
    if not (
        _save_diff(repo_root, ["--no-renames", head_sha, "HEAD"], out_path + LINE_MAP_SUFFIX, source)
        and _save_diff(repo_root, [head_range], head_diff, source)
    ):
        # OpenCode still gets its patch from out_path.
        Path(head_diff).write_bytes(b"")
    return True


def _save_diff(
    repo_root: str, revisions: Sequence[str], out_path: str, source: Mapping[str, str], *, quiet: bool = False
) -> bool:
    """Write one trusted diff to out_path, or return False after a warning, which quiet leaves out."""
    tmp_path = f"{out_path}.partial"
    try:
        with open(tmp_path, "wb") as out_fh:
            proc = subprocess.run(
                trusted_diff_command(repo_root, *revisions),
                stdout=out_fh,
                stderr=subprocess.PIPE,
                env=common.trusted_git_env(source),
                check=False,
            )
    except OSError as exc:
        if not quiet:
            common.warn(
                f"Could not save the diff for inline comments ({exc}), so the review will have no inline comments."
            )
        return False
    if proc.returncode != 0:
        if not quiet:
            detail = common.format_stderr_detail(proc.stderr)
            common.warn(
                f"git diff failed while saving the diff for inline comments (exit {proc.returncode}{detail}), "
                "so the review will have no inline comments."
            )
        os.unlink(tmp_path)
        return False
    os.replace(tmp_path, out_path)
    return True


def _reports_checkout_lines(source: Mapping[str, str]) -> bool:
    """Return True when findings carry line numbers of the checked-out files, as OpenCode's do.

    The engine decides, not the saved files, because the model's shell could delete those. The action always passes
    ENGINE. A direct caller that passes neither ENGINE nor OA_DIFF_REQUIRED reports lines of its own diff.
    """
    if "ENGINE" not in source and not common.env_bool(source, "OA_DIFF_REQUIRED", False):
        return False
    return harness.engine_from_env(source) == "opencode"


def _open_saved_diff(path: str) -> TextIO:
    """Open a diff that prepare saved, or raise OSError when it is missing or not a regular file."""
    if not os.path.isfile(path):
        raise FileNotFoundError(f"{os.path.basename(path)} is missing or is not a file")
    # Only "\n" ends a diff line. A source line can hold a lone "\r".
    return open(path, "r", encoding="utf-8", errors="replace", newline="\n")


def build_inline_comments(
    result_file: str | Path,
    base_ref: str = "main",
    repo_root: str = ".",
    *,
    head_sha: str = "HEAD",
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
    if diff_file and _reports_checkout_lines(source):
        # Move the checkout lines to the PR head, the review's commit_id. Never post a line that was not moved.
        try:
            with _open_saved_diff(diff_file + HEAD_DIFF_SUFFIX) as head_fh:
                if not os.fstat(head_fh.fileno()).st_size:
                    return []
                with _open_saved_diff(diff_file + LINE_MAP_SUFFIX) as map_fh:
                    head_lines = _lines_at_head(map_fh, wanted_by_file)
                candidates = [
                    (path, head_lines[(path, line_no)], finding)
                    for path, line_no, finding in candidates
                    if (path, line_no) in head_lines
                ]
                wanted_by_file = {}
                for path, line_no, _ in candidates:
                    wanted_by_file.setdefault(path, set()).add(line_no)
                valid_pairs = _match_diff_stream(head_fh, wanted_by_file)
        except OSError as exc:
            common.warn(f"Could not read a saved diff ({exc}). Posting the review without inline comments.")
            return []
    elif diff_file and os.path.isfile(diff_file):
        with _open_saved_diff(diff_file) as fh:
            valid_pairs = _match_diff_stream(fh, wanted_by_file)
    elif common.env_bool(source, "OA_DIFF_REQUIRED", False):
        # The action path: the model shell may have changed the checkout, so never run git in it here.
        common.warn("The diff that prepare saved before OpenCode ran is missing. Posting the review without inline comments.")
        return []
    elif os.path.exists(os.path.join(repo_root, ".git")):
        # Only for callers outside the action, which pass neither OA_DIFF_FILE nor OA_DIFF_REQUIRED.
        if head_sha != "HEAD" and not _has_commit(repo_root, head_sha, source):
            return []
        with subprocess.Popen(
            trusted_diff_command(repo_root, f"origin/{base_ref}...{head_sha}"),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=common.trusted_git_env(source),
        ) as proc:
            assert proc.stdout is not None
            assert proc.stderr is not None
            # As in `_open_saved_diff`, only "\n" ends a diff line.
            with io.TextIOWrapper(proc.stdout, encoding="utf-8", errors="replace", newline="\n") as diff_lines:
                valid_pairs = _match_diff_stream(diff_lines, wanted_by_file)
            err_output = proc.stderr.read().decode("utf-8", errors="replace")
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
    """Choose the GitHub PR review event (COMMENT, REQUEST_CHANGES, or APPROVE).

    The route step checks `review-event-mode`. It warns about an unknown value and passes `comment` instead.
    """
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


def risk_outcome(merge_risk: int, fail_on_risk: int, fail_job_on_risk: bool) -> tuple[str, bool]:
    """Return the commit status state for a Merge Risk, and True when the job must fail.

    A review and a skip that reports a stored verdict both use this rule, so they cannot disagree.
    """
    reached = merge_risk >= fail_on_risk
    return ("failure" if reached else "success"), reached and fail_job_on_risk


def _gh_error_detail(stderr: bytes, env: Mapping[str, str]) -> str:
    """Return the first line of gh's stderr with secrets removed. Redact first, so the cut cannot split a secret."""
    text = stderr.decode("utf-8", errors="replace")
    return common.format_stderr_detail(collect_logs.redact_text(text, env=env))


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
    payload_bytes = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8", errors="replace")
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
        detail = _gh_error_detail(proc.stderr, env)
        common.warn(f"gh api POST repos/{repo}/pulls/{pr_number}/reviews failed (exit {proc.returncode}{detail}).")
        return False, ""
    return True, proc.stdout.decode("utf-8", errors="replace")


def _gh_api_json(
    args: Sequence[str],
    env: Mapping[str, str],
    payload: Mapping[str, Any] | None = None,
) -> list[Any]:
    """Run gh api and return each JSON value it prints. Raise ValueError when the call or the parse fails."""
    sub_env = dict(env)
    token = common.github_token(env)
    if token:
        sub_env["GH_TOKEN"] = token
    command = ["gh", "api", *args]
    if payload is not None:
        command += ["--input", "-"]
    try:
        proc = subprocess.run(
            command,
            input=b"" if payload is None else json.dumps(payload).encode("utf-8"),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=sub_env,
            check=False,
        )
    except OSError as exc:
        raise ValueError(f"could not run gh: {exc}") from exc
    if proc.returncode != 0:
        raise ValueError(f"gh exited with code {proc.returncode}{_gh_error_detail(proc.stderr, env)}")
    return common.decode_json_stream(proc.stdout.decode("utf-8", errors="replace"))


def _review_login(review: Mapping[str, Any]) -> str:
    """Return the login of the review's author, or an empty string when GitHub gives none."""
    user = review.get("user")
    return str(user.get("login") or "") if isinstance(user, Mapping) else ""


def _ends_with_review_state(body: Any) -> bool:
    """Return True when the last line is a complete ByteMark review state."""
    lines = str(body or "").rstrip().splitlines()
    match = routing.STATE_COMMENT_RE.fullmatch(lines[-1].strip()) if lines else None
    if match is None:
        return False
    try:
        state = json.loads(match.group(1))
    except (ValueError, RecursionError):  # quiet-ok: another action's review can end with a broken copy
        return False
    return isinstance(state, dict) and REVIEW_STATE_KEYS <= state.keys()


def _list_own_reviews(pull: str, login: str, env: Mapping[str, str]) -> list[dict[str, Any]]:
    """Return the pull request's reviews by login that end with a review state. Raise ValueError on a bad read."""
    pages = _gh_api_json(["--paginate", f"{pull}/reviews?per_page=100"], env)
    if not pages or not all(isinstance(page, list) and all(isinstance(r, dict) for r in page) for page in pages):
        raise ValueError("GitHub's response is not a list of reviews")
    return [
        review
        for page in pages
        for review in page
        if isinstance(review.get("id"), int)
        and isinstance(review.get("state"), str)
        and _review_login(review) == login
        and _ends_with_review_state(review.get("body"))
    ]


def _read_field(
    args: Sequence[str],
    env: Mapping[str, str],
    *keys: str,
    payload: Mapping[str, Any] | None = None,
) -> str:
    """Return one text field of a gh api response. Raise ValueError when the call fails or the field is missing."""
    value: Any = next(iter(_gh_api_json(args, env, payload)), None)
    for key in keys:
        value = value.get(key) if isinstance(value, Mapping) else None
    if not isinstance(value, str) or not value:
        raise ValueError(f"GitHub's response has no {'.'.join(keys)}")
    return value


def choose_event_for_head(
    repo: str,
    pr_number: int,
    head_sha: str,
    review_event: str,
    env: Mapping[str, str],
) -> tuple[str, bool]:
    """Return the event to post, and True when the pull request has a newer push than head_sha.

    GitHub counts only an author's latest decision, and dismissing it does not bring an older one back. So a late
    run must not post a decision that hides the one on the newer push. An approval needs proof that head_sha is
    still the head. A change request stays unless ByteMark reviewed the newer push and does not block it.
    """
    if review_event not in DECISION_STATES:
        return review_event, False
    pull = f"repos/{repo}/pulls/{pr_number}"
    approving = review_event == "APPROVE"
    try:
        current_head = _read_field([pull], env, "head", "sha")
    except ValueError as exc:
        action = "a comment, not an approval" if approving else "a change request"
        common.warn(f"Could not read the head of {repo}#{pr_number} ({exc}). Posting the review as {action}.")
        return ("COMMENT" if approving else review_event), False
    if current_head == head_sha:
        return review_event, False

    newer_push = f"The pull request has a newer push than {head_sha[:12]}"
    if approving:
        common.notice(f"{newer_push}. Posting the review as a comment, not an approval.")
        return "COMMENT", True
    try:
        # GET /user refuses a workflow token, so ask GraphQL who the token posts as.
        login = _read_field(
            ["graphql"], env, "data", "viewer", "login", payload={"query": "query { viewer { login } }"}
        )
        own = _list_own_reviews(pull, login, env)
    except ValueError as exc:
        common.warn(
            f"{newer_push}, and ByteMark could not check for its own review of that push ({exc}). Posting the "
            "review as a change request."
        )
        return review_event, True
    newer = max(
        (review for review in own if review.get("commit_id") == current_head),
        key=lambda review: review["id"],
        default=None,
    )
    if newer is None or newer.get("state") == DECISION_STATES[review_event]:
        common.notice(f"{newer_push}. No ByteMark review clears that push, so this review requests changes.")
        return review_event, True
    common.notice(
        f"{newer_push}, and ByteMark's review of that push does not request changes. Posting this review as a comment."
    )
    return "COMMENT", True


def _dismiss_review(pull: str, review: Mapping[str, Any], message: str, env: Mapping[str, str]) -> str:
    """Dismiss the review. Return an empty string, or the reason when it may still be in force."""
    path = f"{pull}/reviews/{review['id']}"
    try:
        _gh_api_json(
            ["--method", "PUT", f"{path}/dismissals"],
            env,
            {"message": message, "event": "DISMISS"},
        )
        return ""
    except ValueError as exc:  # quiet-ok: the caller warns with the returned reason
        reason = str(exc)
    try:
        # A concurrent run may have dismissed it first, and GitHub rejects a second dismissal.
        if _read_field([path], env, "state") == "DISMISSED":
            return ""
    except ValueError:  # quiet-ok: the caller warns with the first failure
        pass
    return reason


def dismiss_replaced_decisions(
    repo: str,
    pr_number: int,
    head_sha: str,
    posted: Mapping[str, Any],
    review_event: str,
    env: Mapping[str, str],
) -> None:
    """Dismiss ByteMark's own decisions that the posted review replaces. A failure only warns.

    GitHub keeps an approval or a change request in force after a later COMMENT review. This leaves every review
    alone when the pull request has a newer push than head_sha. review_event is the event that the Merge Risk calls
    for, even when the review was posted as a COMMENT.
    """
    login = _review_login(posted)
    if not login or not isinstance(posted.get("id"), int):
        common.warn(
            "GitHub's response did not name the author and id of the new review, so ByteMark did not look for "
            "its earlier approvals or change requests. Dismiss any that no longer apply by hand."
        )
        return
    pull = f"repos/{repo}/pulls/{pr_number}"
    stale_states = set(DECISION_STATES.values()) - {DECISION_STATES.get(review_event)}
    try:
        stale = [
            review
            for review in _list_own_reviews(pull, login, env)
            if review["id"] < posted["id"] and review.get("state") in stale_states
        ]
        if not stale:
            return
        # Read the head after the list: if it is still head_sha, no listed decision is about a newer push.
        current_head = _read_field([pull], env, "head", "sha")
    except ValueError as exc:
        common.warn(
            f"Could not check for replaced ByteMark decisions on {repo}#{pr_number} ({exc}). An approval or change "
            "request that no longer applies may still be in force. Dismiss it by hand."
        )
        return

    if current_head != head_sha:
        common.notice(
            f"The pull request has a newer push than {head_sha[:12]}, so this run left earlier ByteMark decisions "
            "in place."
        )
        return

    message = f"The ByteMark review of {head_sha[:12]} replaces this decision: {posted.get('html_url') or ''}"
    failures: list[str] = []
    for review in stale:
        reason = _dismiss_review(pull, review, message, env)
        if reason:
            failures.append(f"{review.get('html_url') or review['id']} ({reason})")
    if failures:
        common.warn(
            f"Could not dismiss {len(failures)} replaced ByteMark decision(s), which may still be in force: "
            f"{', '.join(failures)}. Check that the token has `pull-requests: write` and that branch protection "
            "lets it dismiss reviews, or dismiss them by hand."
        )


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
    max_sev = _bound_field(result["max_severity"], MAX_SHORT_FIELD_CHARS)
    verdict = _bound_field(result["verdict"], MAX_VERDICT_CHARS)

    base_tmp = common.env_str(source, "RUNNER_TEMP") or tempfile.gettempdir()
    rendered_file = os.path.join(base_tmp, "opencode-review-final.md")
    try:
        rendered_body = render_review_markdown(route_file, result_file, body_file, model_used, env=source)
    except ValueError as exc:
        common.error(str(exc))
        return False
    if len(rendered_body) > MAX_REVIEW_BODY_CHARS:
        common.error(
            f"Rendered review body ({len(rendered_body)} chars) exceeds GitHub's "
            f"{MAX_REVIEW_BODY_CHARS}-character limit."
        )
        return False
    with open(rendered_file, "w", encoding="utf-8", errors="replace") as fh:
        fh.write(rendered_body)

    # Inline comments are optional work (I10): never block posting the review.
    inline_comments: list[dict[str, Any]] = []
    if post_inline_comments:
        repo_root = common.env_str(source, "REPO_ROOT", ".")
        try:
            inline_comments = build_inline_comments(
                result_file, base_ref, repo_root, head_sha=head_sha, env=source
            )
        except Exception as exc:
            common.warn(f"Could not build inline comments ({exc}); posting review without inline comments.")
            inline_comments = []

    scored_event = determine_review_event(merge_risk, fail_on_risk, review_event_mode)
    review_event = scored_event
    review_url = ""
    posted: dict[str, Any] | None = None
    head_moved = False

    if post_pr_review:
        if common.env_bool(source, "OA_DRY_RUN", False):
            sys.stderr.write(
                common.sanitize_utf8(
                    f"[dry-run] post PR review ({review_event}, {len(inline_comments)} inline comments) "
                    f"to {repo}#{pr_number}\n"
                )
            )
            sys.stderr.flush()
            review_url = f"https://github.com/{repo}/pull/{pr_number}#dry-run"
        else:
            review_event, head_moved = choose_event_for_head(repo, pr_number, head_sha, scored_event, source)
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
                        review_event = "COMMENT"
                    if not ok:
                        common.error(f"Failed to publish PR review to {repo}#{pr_number}.")
                        return False

            posted = {}
            if response_text.strip():
                try:
                    resp_obj = json.loads(response_text)
                    if isinstance(resp_obj, dict):
                        posted = resp_obj
                        review_url = str(resp_obj.get("html_url") or "")
                except json.JSONDecodeError as exc:
                    common.warn(f"Could not parse review response JSON for html_url: {exc}")

    r_label = risk_label(merge_risk)
    status_state, job_fails = risk_outcome(merge_risk, fail_on_risk, fail_job_on_risk)
    status_desc = f"Merge Risk {r_label} ({verdict}, max severity: {max_sev})"
    status_ok = common.set_commit_status(
        status_state, status_desc, status_context, review_url, head_sha, repo, env=source
    )
    if posted is not None and not head_moved:
        dismiss_replaced_decisions(repo, pr_number, head_sha, posted, scored_event, source)

    common.set_output("merge-risk", str(merge_risk), env=source)
    common.set_output("max-severity", max_sev, env=source)
    common.set_output("verdict", verdict, env=source)
    common.set_output("review-event", review_event, env=source)
    common.set_output("review-url", review_url, env=source)
    common.set_output("rendered-review-file", rendered_file, env=source)
    common.set_output("status-set", "true" if status_ok else "false", env=source)

    bot_name = _bound_field(common.env_str(source, "BOT_NAME", "ByteMark bot"), MAX_BOT_NAME_CHARS)
    bounded_model = _bound_field(model_used, MAX_MODEL_NAME_CHARS)
    summary_lines = [
        f"### {bot_name} review result",
        "",
        f"- **Merge Risk:** {r_label}",
        f"- **Verdict:** `{verdict}` (max severity: `{max_sev}`)",
        f"- **Model used:** `{bounded_model}`",
        f"- **Status ({status_context}):** `{status_state}`",
    ]
    if review_url:
        summary_lines.append(f"- **Review:** {review_url}")
    summary_lines.append("")
    summary_lines.append("")
    common.append_step_summary("\n".join(summary_lines), env=source)

    if job_fails:
        common.error(f"Merge Risk {merge_risk}/5 meets or exceeds fail-on-risk threshold ({fail_on_risk}).")
        return False
    return True


def publish_stored_verdict(route: Mapping[str, Any], *, env: Mapping[str, str]) -> bool:
    """Set the commit status of a skipped review from the stored verdict. Return False when the job must fail.

    Like a review, it reports on the head commit that the route step saw, even after a newer push, and a status
    that GitHub refuses gives a warning and does not change the job result.
    """
    stored = route["stored_verdict"]
    merge_risk = int(stored["merge_risk"])
    max_sev = str(stored["max_severity"])
    verdict = _bound_field(stored["verdict"], MAX_VERDICT_CHARS)
    reviewed_sha = str(stored["reviewed_sha"])
    status_context = common.env_str(env, "STATUS_CONTEXT", "bytemark/review")
    repo, head_sha, pr_url = str(route["repository"]), str(route["head_sha"]), str(route["pr_url"])

    try:
        fail_on_risk = common.env_int(env, "FAIL_ON_RISK", 4)
    except ValueError:
        problem = "ByteMark cannot read fail-on-risk as a whole number, so it cannot report the earlier verdict."
        common.set_commit_status("error", problem, status_context, pr_url, head_sha, repo, env=env)
        common.error(problem)
        return False

    r_label = risk_label(merge_risk)
    if route["skip_code"] == "same-sha":
        origin = "From the earlier review of this commit"
    else:
        origin = f"Carried over from {reviewed_sha[:7] or 'an earlier commit'}"
    status_state, job_fails = risk_outcome(
        merge_risk, fail_on_risk, common.env_bool(env, "FAIL_JOB_ON_RISK", True)
    )
    shown_verdict = "".join(char if char.isprintable() else "?" for char in verdict)
    common.set_commit_status(
        status_state,
        f"{origin}: Merge Risk {r_label} ({shown_verdict}, max severity: {max_sev})",
        status_context,
        pr_url,
        head_sha,
        repo,
        env=env,
    )
    common.append_step_summary(
        "\n".join(
            [
                "### Verdict of an earlier review",
                "",
                f"{origin}. ByteMark did not review the pull request in this run.",
                "",
                f"- **Merge Risk:** {r_label}",
                f"- **Verdict:** {common.code_span(verdict)} (max severity: `{max_sev}`)",
                f"- **Status ({status_context}):** `{status_state}`",
                "",
                "",
            ]
        ),
        env=env,
    )
    if job_fails:
        common.error(
            f"{origin}: Merge Risk {merge_risk}/5 meets or exceeds fail-on-risk threshold ({fail_on_risk}). "
            "To review this commit again, set force-rereview to true."
        )
    return not job_fails


def main_skip_status(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for the skip-status command."""
    source = os.environ if env is None else env
    route_file = common.env_str(source, "ROUTE_FILE")
    if not route_file:
        common.error("ROUTE_FILE is required.")
        return 1
    return 0 if publish_stored_verdict(common.read_json_file(route_file), env=source) else 1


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
