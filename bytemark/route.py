"""Route a pull request to workflows, skills, agent, model chain, and re-review mode."""

from __future__ import annotations

import json
import os
import posixpath
import re
import subprocess
import tempfile
from collections.abc import Iterable, Mapping
from pathlib import Path
from typing import Any

from bytemark import common, harness, own_reviews, scans

TRUSTED_ASSOCIATIONS = frozenset({"OWNER", "MEMBER", "COLLABORATOR"})
# Every skip code that the skip-code output can hold. The skip-code description in action.yml lists the same codes.
SKIP_CODES = frozenset({"draft", "fork", "bot", "untrusted-author", "same-sha", "clean-rereview"})
SEVERITIES = frozenset({"none", "low", "medium", "high", "critical"})
VALID_REPO_CONFIG_SOURCES: tuple[str, ...] = ("head", "base")
# An unset or empty `REPO_CONFIG_SOURCE` means this default, for callers that do not pass the input.
DEFAULT_REPO_CONFIG_SOURCE = "base"
# Bounds for the PR-controlled key names that the head repo config notice prints.
NOTICE_MAX_KEYS = 10
NOTICE_MAX_KEY_CHARS = 40
VALID_REVIEW_EVENT_MODES: tuple[str, ...] = ("auto", "comment", "approve-clean")
# The mode that ByteMark uses for an unknown `review-event-mode`: it never requests changes and never approves.
FALLBACK_REVIEW_EVENT_MODE = "comment"
# Bounds for the setting values and workflow names that a review setting warning prints.
SETTING_MAX_CHARS = 100
SETTING_MAX_NAMES = 30
_NOTICE_UNSAFE_KEY_CHAR_RE = re.compile(r"[^A-Za-z0-9_.-]")

CLOSING_ISSUES_QUERY = """query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      closingIssuesReferences(first: 20) {
        nodes {
          number
          title
          body
          labels(first: 50) { nodes { name } }
        }
      }
    }
  }
}"""


def is_trusted_review_author(review: Mapping[str, Any]) -> bool:
    """Return True when a PR review was posted by a Bot or by OWNER, MEMBER, or COLLABORATOR (D13)."""
    user = review.get("user")
    if isinstance(user, Mapping) and (user.get("type") or "") == "Bot":
        return True
    assoc = str(review.get("author_association") or "")
    return assoc in TRUSTED_ASSOCIATIONS


def extract_prior_state(bodies: Iterable[str]) -> dict[str, Any] | None:
    """Extract the last <!-- bytemark-state: {...} --> (or legacy opencode-action-state) JSON object."""
    last_token = ""
    for body in bodies:
        if not isinstance(body, str) or not body:
            continue
        for line in body.splitlines():
            for match in own_reviews.STATE_COMMENT_RE.finditer(line):
                last_token = match.group(1)

    if not last_token:
        return None
    try:
        parsed = json.loads(last_token)
    except ValueError as exc:  # json also raises it for a number with too many digits
        common.warn(f"Ignoring malformed bytemark-state JSON in prior review: {exc}")
        return None
    return parsed if isinstance(parsed, dict) else None


def read_stored_verdict(prior_state: Mapping[str, Any]) -> dict[str, Any] | None:
    """Return the verdict that a skip can report, or None when the state has no Merge Risk from 1 to 5.

    The state is text from a review body, and older releases may have left a field out. An unknown severity becomes
    "unknown", and a reviewed SHA that is not a full Git object ID becomes "".
    """
    merge_risk = prior_state.get("merge_risk")
    if type(merge_risk) is not int or not 1 <= merge_risk <= 5:
        return None
    severity = str(prior_state.get("max_severity") or "").lower()
    reviewed_sha = str(prior_state.get("reviewed_sha") or "")
    return {
        "merge_risk": merge_risk,
        "max_severity": severity if severity in SEVERITIES else "unknown",
        "verdict": str(prior_state.get("verdict") or "unknown"),
        "reviewed_sha": reviewed_sha if common.GIT_OID_HEX_RE.fullmatch(reviewed_sha) else "",
    }


def read_prior_state(
    reviews: list[dict[str, Any]], pull: str, env: Mapping[str, str]
) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
    """Return the prior state for the review prompt, and the stored verdict when ByteMark's own review proves it.

    Without such a review, the state of another trusted review still lists findings to check, but it has no
    stored verdict, so it can neither skip the review nor narrow it.
    """
    try:
        own = own_reviews.latest_own_state(reviews, env)
    except ValueError as exc:
        own = None
        common.warn(
            f"Could not confirm which earlier review of {pull} is ByteMark's own ({exc}). ByteMark does not use a "
            "stored verdict and reviews the whole pull request."
        )
    if own is not None:
        return own, read_stored_verdict(own)
    return extract_prior_state(str(r.get("body") or "") for r in reviews if is_trusted_review_author(r)), None


def _can_carry_over(stored: Mapping[str, Any], source: Mapping[str, str]) -> bool:
    """Return True when a new commit can keep the stored verdict: low or no findings, and below `fail-on-risk`."""
    if stored["max_severity"] not in ("none", "low"):
        return False
    try:
        return stored["merge_risk"] < common.env_int(source, "FAIL_ON_RISK", 4)
    except ValueError:  # quiet-ok: the skip-status step fails the job for this value, so no review has to run first
        return True


def fetch_linked_issues(
    repo: str,
    pr_number: int,
    *,
    env: Mapping[str, str] | None = None,
) -> list[dict[str, Any]]:
    """Fetch linked closing issues via GraphQL (or OA_LINKED_ISSUES_FILE in tests)."""
    source = os.environ if env is None else env
    override_file = common.env_str(source, "OA_LINKED_ISSUES_FILE", "")
    if override_file and os.path.isfile(override_file):
        data = common.read_json_file(override_file)
        return data if isinstance(data, list) else []

    if "/" not in repo:
        common.warn(f"Invalid repository name '{repo}'; continuing with PR labels only.")
        return []
    owner, name = repo.split("/", 1)
    payload = {
        "query": CLOSING_ISSUES_QUERY,
        "variables": {"owner": owner, "name": name, "number": int(pr_number)},
    }
    sub_env = dict(source)
    token = common.github_token(source)
    if token:
        sub_env["GH_TOKEN"] = token

    try:
        proc = subprocess.run(
            ["gh", "api", "graphql", "--input", "-"],
            input=json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8", errors="replace"),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=sub_env,
            check=False,
        )
    except OSError as exc:
        common.warn(
            f"Could not query closingIssuesReferences for {repo}#{pr_number} ({exc}); "
            "continuing with PR labels only."
        )
        return []

    if proc.returncode != 0:
        detail = common.format_stderr_detail(proc.stderr)
        common.warn(
            f"Could not query closingIssuesReferences for {repo}#{pr_number} "
            f"(exit {proc.returncode}{detail}); continuing with PR labels only."
        )
        return []

    try:
        parsed = json.loads(proc.stdout.decode("utf-8", errors="replace"))
    except json.JSONDecodeError as exc:
        common.warn(
            f"Could not parse closingIssuesReferences response for {repo}#{pr_number} ({exc}); "
            "continuing with PR labels only."
        )
        return []

    nodes = (
        (((parsed.get("data") or {}).get("repository") or {}).get("pullRequest") or {})
        .get("closingIssuesReferences")
        or {}
    ).get("nodes") or []

    issues: list[dict[str, Any]] = []
    for node in nodes:
        if not isinstance(node, dict):
            continue
        labels_nodes = ((node.get("labels") or {}).get("nodes")) or []
        labels = [lbl["name"] for lbl in labels_nodes if isinstance(lbl, dict) and isinstance(lbl.get("name"), str)]
        issues.append(
            {
                "number": node.get("number"),
                "title": node.get("title") or "",
                "body": str(node.get("body") or "").replace("\r", "")[:1500],
                "labels": labels,
            }
        )
    return issues


def _can_hold_prior_state(review: Any) -> bool:
    return isinstance(review, dict) and (is_trusted_review_author(review) or not own_reviews.review_login(review))


def fetch_prior_reviews(
    repo: str,
    pr_number: int,
    *,
    env: Mapping[str, str] | None = None,
) -> list[dict[str, Any]]:
    """Fetch the PR reviews that can hold prior state, streamed via a temp file (D6, D13; or OA_PRIOR_REVIEWS_FILE).

    Those are the reviews from trusted authors, and the reviews whose author GitHub does not name.
    """
    source = os.environ if env is None else env
    override_file = common.env_str(source, "OA_PRIOR_REVIEWS_FILE", "")
    if override_file and os.path.isfile(override_file):
        data = common.read_json_file(override_file)
        if not isinstance(data, list):
            return []
        return [item for item in data if _can_hold_prior_state(item)]

    sub_env = dict(source)
    token = common.github_token(source)
    if token:
        sub_env["GH_TOKEN"] = token

    base_tmp = common.env_str(source, "RUNNER_TEMP") or tempfile.gettempdir()
    with tempfile.NamedTemporaryFile(
        mode="w+b", prefix="bytemark-reviews.", suffix=".json", dir=base_tmp, delete=True
    ) as tmp_out:
        try:
            proc = subprocess.run(
                ["gh", "api", "--paginate", f"repos/{repo}/pulls/{pr_number}/reviews"],
                stdout=tmp_out,
                stderr=subprocess.PIPE,
                env=sub_env,
                check=False,
            )
        except OSError as exc:
            common.warn(
                f"Could not fetch prior PR reviews for {repo}#{pr_number} ({exc}); "
                "continuing as an initial review."
            )
            return []

        if proc.returncode != 0:
            detail = common.format_stderr_detail(proc.stderr)
            common.warn(
                f"Could not fetch prior PR reviews for {repo}#{pr_number} "
                f"(exit {proc.returncode}{detail}); continuing as an initial review."
            )
            return []

        tmp_out.seek(0)
        raw_text = tmp_out.read().decode("utf-8", errors="replace")

    if not raw_text.strip():
        return []

    try:
        pages = common.decode_json_stream(raw_text)
    except json.JSONDecodeError as exc:
        common.warn(
            f"Could not parse prior PR reviews JSON for {repo}#{pr_number} ({exc}); "
            "continuing as an initial review."
        )
        return []

    items = [item for page in pages for item in (page if isinstance(page, list) else [page])]
    return [item for item in items if _can_hold_prior_state(item)]


def _require_skip_code(skip_code: str) -> None:
    """Raise KeyError when `skip_code` is not in SKIP_CODES, so a new code cannot ship without its docs."""
    if skip_code not in SKIP_CODES:
        raise KeyError(f"skip code {skip_code!r} is not in SKIP_CODES")


def check_skip(
    event: Mapping[str, Any],
    review_drafts: bool = False,
    allow_untrusted: bool = False,
    allow_bots: bool = False,
) -> tuple[str, str]:
    """Return (skip code, skip reason) if the PR should be skipped for trust or draft reasons, else ("", "")."""
    pr = event.get("pull_request") or {}
    base_repo = (event.get("repository") or {}).get("full_name") or ""
    head_repo = ((pr.get("head") or {}).get("repo") or {}).get("full_name") or ""

    if pr.get("draft") is True and not review_drafts:
        return "draft", "draft PR"
    if not head_repo or head_repo != base_repo:
        return "fork", "PR from a fork: GitHub Actions withholds secrets and untrusted fork code is not executed"
    if ((pr.get("user") or {}).get("type") or "") == "Bot":
        # GitHub reports bots such as Dependabot as CONTRIBUTOR, so the author association can't vouch for one.
        # The fork check above already limits this to accounts that can push to the repo.
        return ("", "") if allow_bots else ("bot", "PR opened by a bot")
    assoc = str(pr.get("author_association") or "")
    if not allow_untrusted and assoc not in TRUSTED_ASSOCIATIONS:
        return "untrusted-author", f"author association {assoc or 'NONE'} is not trusted"
    return "", ""


def build_model_chain(
    tier: str,
    primary_override: str = "",
    default_model: str = "",
    critical_model: str = "",
    light_model: str = "",
    default_fallback: str = "",
    critical_fallback: str = "",
    last_fallback: str = "",
    *,
    env: Mapping[str, str] | None = None,
) -> list[str]:
    """Build the ordered, deduplicated model fallback chain filtered by available credentials."""
    candidates: list[str] = []
    if primary_override:
        candidates.append(primary_override)

    if tier == "critical":
        candidates.extend([critical_model, critical_fallback, default_fallback, last_fallback])
    elif tier == "light":
        candidates.extend([light_model, default_fallback, default_model, last_fallback])
    else:
        candidates.extend([default_model, default_fallback, last_fallback])

    filtered: list[str] = []
    seen: set[str] = set()
    for model in candidates:
        if not model or model in seen:
            continue
        if common.model_has_credentials(model, env=env):
            filtered.append(model)
            seen.add(model)
    return filtered


def _resolve_base_sha(
    repo_root: str,
    pr: Mapping[str, Any],
    base_ref: str,
    source: Mapping[str, str],
) -> str:
    """Resolve the PR base commit SHA from env, event payload, or local git refs."""
    override = common.env_str(source, "REPO_CONFIG_BASE_SHA", "")
    if override:
        return override
    event_sha = str((pr.get("base") or {}).get("sha") or "").strip()
    if event_sha:
        return event_sha
    if not os.path.exists(os.path.join(repo_root, ".git")):
        return ""
    git_env = common.trusted_git_env(source)
    candidates = [base_ref] if base_ref.startswith("origin/") else [f"origin/{base_ref}", base_ref]
    for ref in candidates:
        try:
            proc = subprocess.run(
                ["git", "-C", repo_root, "rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=git_env,
                text=True,
                check=False,
            )
        except OSError as exc:
            common.warn(f"Could not resolve base commit ref '{ref}' via git: {exc}")
            return ""
        if proc.returncode == 0 and proc.stdout.strip():
            return proc.stdout.strip()
    return ""


class _RepoConfigParseError(ValueError):
    """The repo config blob at `location` (commit:path) is not valid JSON, or nests too deeply to parse."""

    def __init__(self, location: str, cause: Exception) -> None:
        super().__init__(f"{location}: {cause}")
        self.location = location
        self.cause = cause


def _load_repo_config_at_commit(
    repo_root: str,
    commit: str,
    rel_cfg: str,
    source: Mapping[str, str],
) -> dict[str, Any] | None:
    """Read and parse repo config JSON from `commit` via git, rejecting symlinks and never reading the disk.

    Returns the object, or None when the file holds valid JSON of another type. Raises common.GitBlobError when git
    gives no regular file (kind 'not_found' when the commit has none), and _RepoConfigParseError when the blob does
    not parse, including JSON nested too deeply for the parser.
    """
    blob = common.read_git_regular_blob(
        repo_root,
        commit,
        rel_cfg,
        max_bytes=None,
        require_commit_oid=False,
        env=source,
    )
    try:
        parsed = json.loads(blob.data.decode("utf-8", errors="replace"))
    except (ValueError, RecursionError) as exc:
        raise _RepoConfigParseError(f"{blob.commit_oid}:{blob.path}", exc) from exc
    return parsed if isinstance(parsed, dict) else None


def _read_repo_config_from_commit(
    repo_root: str,
    base_sha: str,
    rel_cfg: str,
    source: Mapping[str, str],
    *,
    guide_missing_base: bool = False,
    base_announced: bool = False,
) -> dict[str, Any] | None:
    """Read repo config from `base_sha` for routing, warning about every failure except a missing file.

    With `guide_missing_base`, a checkout without the base commit (a shallow `actions/checkout`) gets a warning
    that says how to fix it. That warning is left out when the checkout has nothing at `rel_cfg` either, so a repo
    without repo config prints nothing. `base_announced` means an earlier warning already said ByteMark reads the
    base commit's copy, so the warning always prints and the log does not claim a read that never happened.
    """
    try:
        return _load_repo_config_at_commit(repo_root, base_sha, rel_cfg, source)
    except common.GitBlobError as exc:
        if exc.kind == "not_found":
            return None
        if guide_missing_base and exc.kind in ("unavailable", "unverified_commit"):
            if base_announced or _checkout_has_path(repo_root, rel_cfg):
                common.warn(_missing_base_warning(exc.kind, base_sha, rel_cfg))
            return None
        if exc.kind == "invalid_path":
            common.warn(f"Ignoring invalid repo-config-path '{rel_cfg}'.")
        elif exc.kind == "unavailable":
            common.warn(
                f"Cannot read repo config '{rel_cfg}' from base commit: "
                "base SHA or git repository is unavailable."
            )
        elif exc.kind == "unverified_commit":
            common.warn(f"Base commit '{base_sha}' is not available in git; skipping repo workflow config.")
        elif exc.kind == "non_regular":
            common.warn(
                f"Refusing non-regular repo config '{rel_cfg}' (mode {exc.mode}) at base commit '{base_sha}'."
            )
        else:
            common.warn(f"Could not read repo config '{rel_cfg}' at base commit '{base_sha}': {exc}")
        return None
    except _RepoConfigParseError as exc:
        common.warn(f"Could not parse repo workflow config '{exc.location}': {exc.cause}")
        return None


def _checkout_has_path(repo_root: str, rel_cfg: str) -> bool:
    """Say whether the checkout has anything at `rel_cfg`, a dangling symlink included, inside `repo_root`.

    The path is normalized as the git read normalizes it. A parent directory that resolves outside the repo
    counts as absent, so the check never looks outside `repo_root`.
    """
    posix = common.sanitize_git_rel_path(rel_cfg)
    if not posix:
        return False
    parent, name = posixpath.split(posix)
    parent_real = common.resolve_in_repo(repo_root, parent) if parent else os.path.realpath(repo_root)
    return bool(parent_real) and os.path.lexists(os.path.join(parent_real, name))


def _missing_base_warning(kind: str, base_sha: str, rel_cfg: str) -> str:
    """Say that the checkout lacks the base commit, so this run is routed without repo config, and how to fix it."""
    if kind == "unverified_commit":
        cause = f"Base commit '{base_sha}' is not in this checkout"
    else:
        cause = f"The base commit SHA or the git repository is unavailable, so ByteMark cannot read '{rel_cfg}'"
    return (
        f"{cause}. ByteMark routes this run without repo config. "
        f"To read '{rel_cfg}' from the base commit, set 'fetch-depth: 0' on the actions/checkout step."
    )


def repo_config_source_from_env(env: Mapping[str, str]) -> str:
    """Read and strictly validate `REPO_CONFIG_SOURCE`. Unset or empty is the default, `base`."""
    raw = env.get("REPO_CONFIG_SOURCE")
    if not raw:
        return DEFAULT_REPO_CONFIG_SOURCE
    if raw not in VALID_REPO_CONFIG_SOURCES:
        raise ValueError(
            f"Invalid repo-config-source {raw!r}. Expected one of: {', '.join(VALID_REPO_CONFIG_SOURCES)}."
        )
    return raw


def harness_ignored_source_warning(*, engine: str, config_source: str) -> str:
    """Return the warning for `repo-config-source: head` under engine 'harness', else ''.

    The Action never passes this input to the harness, and route reads the base commit under the harness.
    """
    if engine != "harness" or config_source != "head":
        return ""
    return (
        "Input 'repo-config-source: head' has no effect when engine is 'harness'. "
        "ByteMark reads repo-config-path from the base commit. "
        "The Action does not pass this input to the harness, "
        "whose own repo-config-source key is set in operator-config-file."
    )


def choose_repo_config_side(
    *,
    engine: str,
    config_source: str,
    base_sha_override: bool,
    pr_author: str,
    pr_from: str,
    assoc: str,
) -> tuple[str, str]:
    """Return ('base' or 'head', warning) for where route reads repo config; the warning is '' when none applies."""
    if engine == "harness" or base_sha_override or config_source == "base":
        return "base", ""
    reasons: list[str] = []
    if pr_author != "trusted":
        reasons.append(f"the PR author is not trusted (author association {assoc or 'NONE'})")
    if pr_from != "same-repo":
        reasons.append("the pull request is from a fork")
    if reasons:
        return "base", (
            f"Input 'repo-config-source' is 'head', but {' and '.join(reasons)}, "
            "so ByteMark reads repo config from the base commit."
        )
    return "head", ""


_MISSING = object()


def differing_top_level_keys(head: Mapping[str, Any], base: Mapping[str, Any]) -> list[str]:
    """Return the sorted top-level keys whose JSON values differ, counting a key missing on one side."""

    def canonical(value: Any) -> Any:
        if value is _MISSING:
            return value
        try:
            return json.dumps(value, sort_keys=True)
        except RecursionError:  # quiet-ok: json.loads parses deeper than json.dumps writes, so this key counts as different
            return object()

    return sorted(
        key
        for key in set(head) | set(base)
        if canonical(head.get(key, _MISSING)) != canonical(base.get(key, _MISSING))
    )


def _notice_key_name(key: str) -> str:
    """Clip a PR-controlled key name and replace every character outside [A-Za-z0-9_.-] with '?'."""
    clipped = _NOTICE_UNSAFE_KEY_CHAR_RE.sub("?", key[:NOTICE_MAX_KEY_CHARS])
    return f"'{clipped}...'" if len(key) > NOTICE_MAX_KEY_CHARS else f"'{clipped}'"


def format_head_config_notice(rel_cfg: str, keys: list[str], *, head_found: bool) -> str:
    """Build the head repo config notice from bounded, sanitised key names (never values).

    `head_found` is False when the PR head checkout has no usable file at `rel_cfg`: it is absent, or it resolves
    outside the repository. Route then uses no repo config, and `keys` are the base commit's keys.
    """
    shown = ", ".join(_notice_key_name(key) for key in keys[:NOTICE_MAX_KEYS])
    if len(keys) > NOTICE_MAX_KEYS:
        shown += f" and {len(keys) - NOTICE_MAX_KEYS} more"
    if not head_found:
        lead = (
            f"ByteMark found no usable repo config '{rel_cfg}' in the PR head and routed without one. "
            f"The base commit's copy sets these top-level keys: {shown}. "
        )
    else:
        lead = (
            f"ByteMark read repo config '{rel_cfg}' from the PR head because 'repo-config-source' is 'head', "
            f"and these top-level keys differ from the base commit: {shown}. "
        )
    return lead + "To read the base commit instead, set 'repo-config-source: base'."


def _read_head_config_for_compare(head_file: str) -> dict[str, Any] | None:
    """Parse the working-tree repo config without warnings: {} when absent, None when unreadable or not an object."""
    if not head_file:
        return {}
    try:
        parsed = common.read_json_file(head_file)
    except (OSError, ValueError, RecursionError):  # quiet-ok: load_workflows already warns about this file
        return None
    return parsed if isinstance(parsed, dict) else None


def _read_base_config_for_compare(
    repo_root: str,
    base_sha: str,
    rel_cfg: str,
    source: Mapping[str, str],
) -> dict[str, Any] | None:
    """Parse the base commit's repo config without warnings: {} when absent, None when unreadable or not an object."""
    try:
        return _load_repo_config_at_commit(repo_root, base_sha, rel_cfg, source)
    except common.GitBlobError as exc:  # quiet-ok: an unreadable base commit skips the comparison silently
        return {} if exc.kind == "not_found" else None
    except _RepoConfigParseError:  # quiet-ok: an unparsable base config skips the comparison silently
        return None


def head_config_notice(
    repo_root: str,
    base_sha: str,
    rel_cfg: str,
    head_file: str,
    source: Mapping[str, str],
) -> str:
    """Return the notice when the head repo config's top-level keys differ from the base commit's, else ''.

    An unreadable base commit or config (for example a shallow checkout) compares nothing and returns ''.
    """
    head_cfg = _read_head_config_for_compare(head_file)
    if head_cfg is None:
        return ""
    base_cfg = _read_base_config_for_compare(repo_root, base_sha, rel_cfg, source)
    if base_cfg is None:
        return ""
    keys = differing_top_level_keys(head_cfg, base_cfg)
    if not keys:
        return ""
    return format_head_config_notice(rel_cfg, keys, head_found=bool(head_file))


def load_workflows(
    action_path: str,
    repo_override_file: str = "",
    *,
    repo_override_data: Mapping[str, Any] | None = None,
) -> dict[str, dict[str, Any]]:
    """Load bundled workflow JSON files and merge optional repository overrides."""
    wf_dir = Path(action_path) / "workflows"
    bundled: dict[str, dict[str, Any]] = {}
    for wf_path in sorted(wf_dir.glob("*.json")):
        wf = common.read_json_file(wf_path)
        if isinstance(wf, dict) and isinstance(wf.get("name"), str):
            bundled[wf["name"]] = wf

    override_data: Any = repo_override_data
    if override_data is None and repo_override_file and os.path.isfile(repo_override_file):
        try:
            override_data = common.read_json_file(repo_override_file)
        except (OSError, json.JSONDecodeError, RecursionError) as exc:
            common.warn(f"Could not parse repo workflow config '{repo_override_file}': {exc}")
            return bundled

    override_wfs = override_data.get("workflows") if isinstance(override_data, Mapping) else None
    if isinstance(override_wfs, Mapping):
        for wf_name, wf_override in override_wfs.items():
            if isinstance(wf_override, dict):
                merged = common.deep_merge(bundled.get(wf_name, {}), wf_override)
                name = merged.get("name")
                if not isinstance(name, str) or not name.strip():
                    merged = {**merged, "name": wf_name}
                bundled[wf_name] = merged

    return bundled


def check_review_settings(source: Mapping[str, str], workflows: Mapping[str, Any]) -> tuple[str, list[str]]:
    """Check `workflow`, `review-event-mode` and `fail-on-risk`.

    Return the review event mode that the post step uses, and one warning for each invalid value. An empty value
    means the default and is valid.
    """
    problems: list[tuple[str, str, str, str]] = []

    forced_workflow = common.env_str(source, "WORKFLOW_OVERRIDE", "")
    if forced_workflow and forced_workflow not in workflows:
        names = sorted(workflows)
        allowed = ", ".join(common.code_span(name, max_chars=SETTING_MAX_CHARS) for name in names[:SETTING_MAX_NAMES])
        if len(names) > SETTING_MAX_NAMES:
            allowed += f" and {len(names) - SETTING_MAX_NAMES} more"
        problems.append((
            "workflow", forced_workflow, allowed,
            "ByteMark ignores this value and chooses the workflow from the labels and the PR title.",
        ))

    event_mode = common.env_str(source, "REVIEW_EVENT_MODE", "auto")
    if event_mode not in VALID_REVIEW_EVENT_MODES:
        problems.append((
            "review-event-mode", event_mode, ", ".join(common.code_span(mode) for mode in VALID_REVIEW_EVENT_MODES),
            f"ByteMark uses `{FALLBACK_REVIEW_EVENT_MODE}` instead, so it never requests changes.",
        ))
        event_mode = FALLBACK_REVIEW_EVENT_MODE

    raw_risk = common.env_str(source, "FAIL_ON_RISK", "4")
    risk_effect = ""
    try:
        fail_on_risk = int(raw_risk)
    except ValueError:  # quiet-ok: the warning below reports the value
        risk_effect = "ByteMark cannot read this value as a whole number, so the job fails and posts no review."
    else:
        if fail_on_risk > 5:
            risk_effect = (
                "ByteMark uses this value as it is. No Merge Risk reaches it, so ByteMark never requests changes "
                "and the commit status never fails because of Merge Risk."
            )
        elif fail_on_risk < 1:
            risk_effect = (
                "ByteMark uses this value as it is. Every Merge Risk reaches it, so the commit status of every "
                "review is a failure."
            )
    if risk_effect:
        problems.append(("fail-on-risk", raw_risk, "whole numbers from `1` to `5`", risk_effect))

    return event_mode, [
        f"Input `{name}` has the invalid value {common.code_span(value, max_chars=SETTING_MAX_CHARS)}. "
        f"Allowed values: {allowed}. {effect} "
        "The next major release will make this value an error."
        for name, value, allowed, effect in problems
    ]


def _report_setting_warnings(warnings: list[str], env: Mapping[str, str]) -> None:
    """Write each warning to the job log, and list them all in one step summary section."""
    if not warnings:
        return
    for warning in warnings:
        common.warn(warning)
    items = "".join(f"- {warning}\n" for warning in warnings)
    common.append_step_summary(f"### ByteMark setting warnings\n\n{items}\n", env=env)


def _wf_matches(wf: Mapping[str, Any], labels_set: set[str], title_type: str) -> bool:
    wf_labels = [str(lbl).lower() for lbl in (wf.get("labels") or [])]
    if any(lbl in labels_set for lbl in wf_labels):
        return True
    if title_type:
        wf_types = [str(t).lower() for t in (wf.get("title_types") or [])]
        if title_type in wf_types:
            return True
    return False


def docs_trigger_status(
    action_path: str,
    repo_root: str,
    base_ref: str,
    head_sha: str,
    scans_dir: str,
    *,
    timeout_seconds: float = scans.DEFAULT_TIMEOUT_SECONDS,
    env: Mapping[str, str] | None = None,
) -> dict[str, Any] | None:
    """Run docs-manifest through the scan runner and return its status, or None outside a git checkout."""
    if not os.path.exists(os.path.join(repo_root, ".git")):
        return None
    scan_file = os.path.join(action_path, "skills", "docs-drift-review", "scans", "docs-manifest.py")
    if not os.path.isfile(scan_file):
        return None
    effective_base = base_ref if base_ref.startswith("origin/") else f"origin/{base_ref}"
    return scans.run_scan(
        scan_file,
        repo_root,
        effective_base,
        head_sha,
        scans_dir,
        skill="docs-drift-review",
        scan_id="docs-manifest",
        timeout_seconds=timeout_seconds,
        env=env,
    )


def docs_trigger(
    action_path: str,
    repo_root: str,
    base_ref: str,
    head_sha: str,
    scans_dir: str,
    *,
    timeout_seconds: float = scans.DEFAULT_TIMEOUT_SECONDS,
    env: Mapping[str, str] | None = None,
) -> int:
    """Run docs-manifest once and return the emitted doc record count (0 outside a git checkout)."""
    status = docs_trigger_status(
        action_path,
        repo_root,
        base_ref,
        head_sha,
        scans_dir,
        timeout_seconds=timeout_seconds,
        env=env,
    )
    if status is None:
        return 0
    for entry in status.get("kinds") or []:
        if isinstance(entry, Mapping) and entry.get("kind") == "doc":
            return int(entry.get("emitted") or 0)
    return 0


def route_pr(
    event_file: str,
    action_path: str,
    repo_root: str = ".",
    *,
    env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Compute the complete routing decision for a pull request event JSON file."""
    source = os.environ if env is None else env
    engine = harness.engine_from_env(source)
    config_source = repo_config_source_from_env(source)
    event = common.read_json_file(event_file)

    skip_code, skip_reason = check_skip(
        event,
        review_drafts=common.env_bool(source, "REVIEW_DRAFTS", False),
        allow_untrusted=common.env_bool(source, "ALLOW_UNTRUSTED", False),
        allow_bots=common.env_bool(source, "ALLOW_BOTS", False),
    )
    if skip_code:
        _require_skip_code(skip_code)
        return {
            "skip": True,
            "skip_code": skip_code,
            "skip_reason": skip_reason,
            "door": "unspecified",
            "primary_workflow": "none",
            "matched_workflows": [],
            "agent": "",
            "skills": [],
            "model_tier": "none",
            "model_chain": [],
            "review_mode": "",
            "review_event_mode": "",
            "prior_state": None,
            "stored_verdict": None,
        }

    pr = event.get("pull_request") or {}
    repo = str((event.get("repository") or {}).get("full_name") or "")
    pr_number = int(pr["number"])
    pr_title = str(pr.get("title") or "")
    pr_head_sha = str((pr.get("head") or {}).get("sha") or "")
    pr_base_ref = str((pr.get("base") or {}).get("ref") or "main")
    pr_base_sha = _resolve_base_sha(repo_root, pr, pr_base_ref, source)
    head_repo = str(((pr.get("head") or {}).get("repo") or {}).get("full_name") or "")
    assoc = str(pr.get("author_association") or "")
    pr_author = "trusted" if assoc in TRUSTED_ASSOCIATIONS else "untrusted"
    pr_from = "same-repo" if (head_repo and head_repo == repo) else "fork"
    additions = int(pr.get("additions") or 0)
    deletions = int(pr.get("deletions") or 0)
    changed_files = int(pr.get("changed_files") or 0)
    event_action = str(event.get("action") or "opened")

    diff_lines = additions + deletions
    large_lines = common.env_int(source, "LARGE_DIFF_LINES", 500)
    large_files = common.env_int(source, "LARGE_DIFF_FILES", 20)
    large_diff = (diff_lines > large_lines) or (changed_files > large_files)

    title_type = common.title_commit_type(pr_title)
    linked_issues = fetch_linked_issues(repo, pr_number, env=source)

    pr_labels = [
        str(lbl["name"])
        for lbl in (pr.get("labels") or [])
        if isinstance(lbl, dict) and isinstance(lbl.get("name"), str)
    ]
    issue_labels = [
        str(lbl)
        for issue in linked_issues
        for lbl in (issue.get("labels") or [])
    ]
    all_labels = sorted({lbl.lower() for lbl in (pr_labels + issue_labels)})
    labels_set = set(all_labels)

    if "one-way-door" in labels_set and "two-way-door" in labels_set:
        common.warn(
            "Conflicting door labels: both 'one-way-door' and 'two-way-door' are present; "
            "keeping 'one-way-door' precedence."
        )
        door = "one-way-door"
    elif "one-way-door" in labels_set:
        door = "one-way-door"
    elif "two-way-door" in labels_set:
        door = "two-way-door"
    else:
        door = "unspecified"

    repo_override = ""
    repo_override_data: dict[str, Any] | None = None
    rel_cfg = common.env_str(source, "REPO_CONFIG_PATH", ".github/bytemark.json")
    compare_head_config = False
    if common.env_bool(source, "ALLOW_REPO_CONFIG", True):
        ignored_warning = harness_ignored_source_warning(engine=engine, config_source=config_source)
        if ignored_warning:
            harness.report_engine_warnings(engine, [ignored_warning], env=source)
        base_sha_override = bool(common.env_str(source, "REPO_CONFIG_BASE_SHA", ""))
        side, side_warning = choose_repo_config_side(
            engine=engine,
            config_source=config_source,
            base_sha_override=base_sha_override,
            pr_author=pr_author,
            pr_from=pr_from,
            assoc=assoc,
        )
        if side_warning:
            common.warn(side_warning)
        if side == "base":
            # Only the undocumented REPO_CONFIG_BASE_SHA override keeps the older missing-base warning.
            repo_override_data = _read_repo_config_from_commit(
                repo_root,
                pr_base_sha,
                rel_cfg,
                source,
                guide_missing_base=not base_sha_override,
                base_announced=bool(side_warning or ignored_warning),
            )
        else:
            resolved_cfg = common.resolve_in_repo(repo_root, rel_cfg)
            if resolved_cfg and os.path.isfile(resolved_cfg):
                repo_override = resolved_cfg
            compare_head_config = True

    workflows = load_workflows(action_path, repo_override, repo_override_data=repo_override_data)
    if compare_head_config:
        notice = head_config_notice(repo_root, pr_base_sha, rel_cfg, repo_override, source)
        if notice:
            common.warn(notice)
    review_event_mode, setting_warnings = check_review_settings(source, workflows)
    _report_setting_warnings(setting_warnings, source)
    sorted_wfs = sorted(
        (workflows[k] for k in sorted(workflows.keys())),
        key=lambda w: -(w.get("priority") or 0),
    )

    forced_workflow = common.env_str(source, "WORKFLOW_OVERRIDE", "")
    if forced_workflow and forced_workflow in workflows:
        direct_matches = [workflows[forced_workflow]]
    else:
        direct_matches = [
            wf for wf in sorted_wfs if wf.get("name") != "default" and _wf_matches(wf, labels_set, title_type)
        ]

    if (
        door == "one-way-door"
        and "architecture" in workflows
        and all(wf.get("name") != "architecture" for wf in direct_matches)
    ):
        matches_raw = [workflows["architecture"]] + direct_matches
    else:
        matches_raw = direct_matches

    if not matches_raw:
        matched = [workflows["default"]]
    else:
        matched = sorted(matches_raw, key=lambda w: -(w.get("priority") or 0))

    primary = matched[0]
    skills_set = {str(s) for wf in matched for s in (wf.get("skills") or [])}
    skills_set.add("merge-risk")

    if door == "one-way-door":
        tier = "critical"
    elif any(wf.get("model_tier") == "critical" for wf in matched):
        tier = "critical"
    elif len(matched) == 1 and primary.get("model_tier") == "light" and not large_diff:
        tier = "light"
    elif any(wf.get("model_tier") == "default" for wf in matched) or large_diff:
        tier = "default"
    else:
        tier = str(primary.get("model_tier") or "default")

    primary_wf = str(primary["name"])
    matched_names = [str(wf["name"]) for wf in matched]
    agent = str(primary.get("agent") or "")
    prompt_focus = "\n".join(
        str(wf["focus"]) for wf in matched if wf.get("focus") is not None and wf.get("focus") is not False
    )

    if engine != "harness":
        extra_skills_raw = common.env_str(source, "EXTRA_SKILLS", "")
        if extra_skills_raw:
            for item in extra_skills_raw.split(","):
                cleaned = item.strip()
                if cleaned:
                    skills_set.add(cleaned)

        agent_override = common.env_str(source, "AGENT_OVERRIDE", "")
        if agent_override:
            agent = agent_override

    prior_reviews = fetch_prior_reviews(repo, pr_number, env=source)
    prior_state, stored_verdict = read_prior_state(prior_reviews, f"{repo}#{pr_number}", source)

    review_mode = "initial"
    effective_tier = tier

    if prior_state is not None:
        prior_sha = str(prior_state.get("reviewed_sha") or "")
        force_rereview = common.env_bool(source, "FORCE_REREVIEW", False)
        skip_clean = common.env_bool(source, "SKIP_CLEAN_REREVIEW", False)

        if stored_verdict is None:
            # Nothing proven to report or to compare with, so review the whole pull request.
            review_mode = "full-rereview"
        elif prior_sha == pr_head_sha and not force_rereview:
            skip_code = "same-sha"
            skip_reason = f"HEAD {pr_head_sha[:7]} was already reviewed"
        elif (
            door == "one-way-door"
            or stored_verdict["merge_risk"] >= 4
            or stored_verdict["max_severity"] in ("high", "critical")
            # A forced review of the same commit: the other modes would inspect an empty diff.
            or prior_sha == pr_head_sha
        ):
            review_mode = "full-rereview"
        elif stored_verdict["merge_risk"] == 3 or stored_verdict["max_severity"] == "medium":
            review_mode = "delta-rereview"
        elif skip_clean and not force_rereview and _can_carry_over(stored_verdict, source):
            skip_code = "clean-rereview"
            skip_reason = "prior review was low risk and skip-clean-rereview is enabled"
        else:
            review_mode = "quick-rereview"
            if effective_tier == "default" and not large_diff:
                effective_tier = "light"
        if skip_code:
            _require_skip_code(skip_code)
            review_mode = ""

    model_chain = build_model_chain(
        effective_tier,
        primary_override=common.env_str(source, "MODEL_OVERRIDE", ""),
        default_model=common.env_str(source, "DEFAULT_MODEL", harness.DEFAULT_MODEL_VALUE),
        critical_model=common.env_str(source, "CRITICAL_MODEL", harness.CRITICAL_MODEL_VALUE),
        light_model=common.env_str(source, "LIGHT_MODEL", harness.LIGHT_MODEL_VALUE),
        default_fallback=common.env_str(source, "DEFAULT_FALLBACK_MODEL", harness.DEFAULT_FALLBACK_MODEL_VALUE),
        critical_fallback=common.env_str(source, "CRITICAL_FALLBACK_MODEL", harness.CRITICAL_FALLBACK_MODEL_VALUE),
        last_fallback=common.env_str(
            source, "LAST_FALLBACK_MODEL", harness.OPENCODE_LAST_FALLBACK_MODEL_VALUE if engine == "opencode" else ""
        ),
        env=source,
    )

    scans_dir = common.env_str(source, "SCANS_DIR")
    if not scans_dir:
        runner_tmp = common.env_str(source, "RUNNER_TEMP")
        try:
            if runner_tmp:
                os.makedirs(runner_tmp, exist_ok=True)
                scans_dir = tempfile.mkdtemp(prefix="bytemark-scans.", dir=runner_tmp)
            else:
                scans_dir = tempfile.mkdtemp(prefix="bytemark-scans.")
        except OSError as exc:
            common.warn(
                f"Could not create scan directory ({exc}). Leaving scans_dir unset so the scans step retries."
            )
            scans_dir = ""

    if not skip_code and primary_wf != "docs" and "docs-drift-review" not in skills_set:
        if not scans_dir:
            if os.path.exists(os.path.join(repo_root, ".git")):
                common.warn(
                    "Scan directory was unavailable during routing. "
                    "Adding docs-drift-review so the scans step retries."
                )
                skills_set.add("docs-drift-review")
            doc_status = None
        else:
            scan_timeout = scans.parse_timeout_seconds(source)

            try:
                doc_status = docs_trigger_status(
                    action_path,
                    repo_root,
                    pr_base_ref,
                    pr_head_sha,
                    scans_dir,
                    timeout_seconds=scan_timeout,
                    env=source,
                )
            except OSError as exc:
                common.warn(
                    f"docs-manifest scan could not write results during routing ({exc}); "
                    "adding docs-drift-review so the scans step retries and reports status."
                )
                skills_set.add("docs-drift-review")
                doc_status = None

        if doc_status is not None:
            doc_hits = 0
            for entry in doc_status.get("kinds") or []:
                if isinstance(entry, Mapping) and entry.get("kind") == "doc":
                    doc_hits = int(entry.get("emitted") or 0)
                    break
            grade = scans.derive_grade(doc_status)
            if doc_status.get("outcome") != "ok":
                common.warn(
                    f"docs-manifest scan did not succeed ({doc_status.get('outcome')}); "
                    "adding docs-drift-review so the scan failure is reported."
                )
                skills_set.add("docs-drift-review")
            elif grade != "complete":
                detail = doc_status.get("reason") or f"grade={grade}"
                common.warn(
                    f"docs-manifest scan was incomplete ({detail}); "
                    "adding docs-drift-review so the partial scan grade is reported."
                )
                skills_set.add("docs-drift-review")
            elif doc_hits >= 1:
                skills_set.add("docs-drift-review")

    skills = sorted(skills_set)

    return {
        "skip": bool(skip_code),
        "skip_code": skip_code,
        "skip_reason": skip_reason,
        "repository": repo,
        "pr_number": pr_number,
        "pr_title": pr_title,
        "pr_url": str(pr.get("html_url") or ""),
        "head_sha": pr_head_sha,
        "base_ref": pr_base_ref,
        "base_sha": pr_base_sha,
        "pr_author": pr_author,
        "pr_from": pr_from,
        "event_action": event_action,
        "door": door,
        "title_type": title_type,
        "diff_lines": diff_lines,
        "changed_files": changed_files,
        "large_diff": large_diff,
        "linked_issues": linked_issues,
        "labels": all_labels,
        "primary_workflow": primary_wf,
        "matched_workflows": matched_names,
        "agent": agent,
        "skills": skills,
        "prompt_focus": prompt_focus,
        "model_tier": effective_tier,
        "model_chain": model_chain,
        "review_mode": review_mode,
        "review_event_mode": review_event_mode,
        "prior_state": prior_state,
        "stored_verdict": stored_verdict,
        "scans_dir": scans_dir,
    }


def _format_step_summary(route: Mapping[str, Any]) -> str:
    lines = ["### OpenCode Action route", ""]
    if route.get("skip"):
        lines.append(f"- **Skipped:** {route.get('skip_reason', '')}")
    else:
        matched_fmt = ", ".join(common.code_span(w) for w in (route.get("matched_workflows") or []))
        skills_fmt = ", ".join(common.code_span(s) for s in (route.get("skills") or []))
        chain_fmt = " -> ".join(common.code_span(m) for m in (route.get("model_chain") or []))
        lines.append(f"- **Workflow:** {common.code_span(route['primary_workflow'])} (matched: {matched_fmt})")
        lines.append(f"- **Door:** `{route['door']}`")
        lines.append(f"- **Review mode:** `{route['review_mode']}`")
        lines.append(f"- **Agent:** {common.code_span(route['agent'])}")
        lines.append(f"- **Skills:** {skills_fmt}")
        lines.append(f"- **Model tier:** {common.code_span(route['model_tier'])} (candidates: {chain_fmt})")
    lines.append("")
    lines.append("")
    return "\n".join(lines)


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for the route command."""
    source = os.environ if env is None else env
    event_path = common.env_str(source, "GITHUB_EVENT_PATH")
    action_path = common.env_str(source, "ACTION_PATH")
    repo_root = common.env_str(source, "REPO_ROOT", ".")
    if not event_path:
        common.error("GITHUB_EVENT_PATH is required.")
        return 1
    if not action_path:
        common.error("ACTION_PATH is required.")
        return 1

    try:
        route = route_pr(event_path, action_path, repo_root, env=source)
    except ValueError as exc:
        common.error(str(exc))
        return 1
    base_tmp = common.env_str(source, "RUNNER_TEMP") or tempfile.gettempdir()
    out_file = common.env_str(source, "ROUTE_OUTPUT_FILE") or os.path.join(base_tmp, "opencode-route.json")
    common.write_json_file(out_file, route, compact=True)

    common.set_output("route-file", out_file, env=source)
    common.set_output("skip", "true" if route["skip"] else "false", env=source)
    common.set_output("skip-code", str(route["skip_code"]), env=source)
    common.set_output("skip-reason", str(route["skip_reason"]), env=source)
    common.set_output("workflow", str(route["primary_workflow"]), env=source)
    common.set_output("door", str(route["door"]), env=source)
    common.set_output("review-mode", str(route["review_mode"]), env=source)
    common.set_output("review-event-mode", str(route["review_event_mode"]), env=source)
    common.set_output("agent", str(route["agent"]), env=source)
    common.set_output("model-tier", str(route["model_tier"]), env=source)

    common.append_step_summary(_format_step_summary(route), env=source)
    return 0
