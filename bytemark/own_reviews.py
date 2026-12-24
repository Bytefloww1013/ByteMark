"""Tell ByteMark's own pull request reviews from every other review.

The route step trusts a stored verdict, and the post step dismisses a decision, only in a review that ByteMark's own
login posted and that ends with a review state. Both steps use the rule in `own_state`.
"""

from __future__ import annotations

import json
import re
import subprocess
from collections.abc import Mapping, Sequence
from typing import Any

from bytemark import collect_logs, common

STATE_COMMENT_RE = re.compile(r"<!-- (?:bytemark|opencode-action)-state: (\{[^\n]*?\}) -->")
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


def gh_error_detail(stderr: bytes, env: Mapping[str, str]) -> str:
    """Return the first line of gh's stderr with secrets removed. Redact first, so the cut cannot split a secret."""
    text = stderr.decode("utf-8", errors="replace")
    return common.format_stderr_detail(collect_logs.redact_text(text, env=env))


def gh_api_json(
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
        raise ValueError(f"gh exited with code {proc.returncode}{gh_error_detail(proc.stderr, env)}")
    return common.decode_json_stream(proc.stdout.decode("utf-8", errors="replace"))


def read_field(
    args: Sequence[str],
    env: Mapping[str, str],
    *keys: str,
    payload: Mapping[str, Any] | None = None,
) -> str:
    """Return one text field of a gh api response. Raise ValueError when the call fails or the field is missing."""
    value: Any = next(iter(gh_api_json(args, env, payload)), None)
    for key in keys:
        value = value.get(key) if isinstance(value, Mapping) else None
    if not isinstance(value, str) or not value:
        raise ValueError(f"GitHub's response has no {'.'.join(keys)}")
    return value


def review_login(review: Mapping[str, Any]) -> str:
    """Return the login of the review's author, or an empty string when GitHub gives none."""
    user = review.get("user")
    return str(user.get("login") or "") if isinstance(user, Mapping) else ""


def token_login(env: Mapping[str, str]) -> str:
    """Return the login that the token posts as. Raise ValueError when GitHub does not give it."""
    # GET /user refuses a workflow token, so ask GraphQL.
    return read_field(["graphql"], env, "data", "viewer", "login", payload={"query": "query { viewer { login } }"})


def closing_state(body: Any) -> dict[str, Any] | None:
    """Return the review state on the last line, or None when that line is not a complete ByteMark review state."""
    lines = str(body or "").rstrip().splitlines()
    match = STATE_COMMENT_RE.fullmatch(lines[-1].strip()) if lines else None
    if match is None:
        return None
    try:
        state = json.loads(match.group(1))
    except (ValueError, RecursionError):  # quiet-ok: another action's review can end with a broken copy
        return None
    return state if isinstance(state, dict) and REVIEW_STATE_KEYS <= state.keys() else None


def own_state(review: Mapping[str, Any], login: str) -> dict[str, Any] | None:
    """Return the closing review state when login posted the review, else None."""
    return closing_state(review.get("body")) if review_login(review) == login else None


def latest_own_state(reviews: Sequence[Mapping[str, Any]], env: Mapping[str, str]) -> dict[str, Any] | None:
    """Return the state of ByteMark's latest review in a list that is in posting order, or None.

    Ask GitHub for the login only when a review ends with a review state. Raise ValueError when the login is
    unknown, or when a review that could be ByteMark's latest has no readable author.
    """
    login = ""
    for review in reversed(reviews):
        if closing_state(review.get("body")) is None:
            continue
        if not review_login(review):
            raise ValueError("a review that ends with a ByteMark review state has no readable author")
        login = login or token_login(env)
        state = own_state(review, login)
        if state is not None:
            return state
    return None
