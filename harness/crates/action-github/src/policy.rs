//! Action policy built on top of the GitHub access seam.
//!
//! These functions keep the existing Action behavior: own-review identification, warn-and-continue
//! routing reads, the three-step review posting ladder, head-aware event selection, dismissal of
//! replaced decisions with the concurrent `DISMISSED` fallback, and commit status reporting.

use serde_json::Value;

use crate::seam::GitHubAccess;
use crate::types::{
    ActionEnv, ActionMessage, CommitStatus, GhError, GhErrorKind, LinkedIssue, OwnReview,
    PostOutcome, PostedReview, PublishOutcome, PublishRequest, Review, ReviewPayload, ReviewState,
    StoredVerdict,
};
use crate::{DECISION_STATES, REVIEW_STATE_KEYS, TRUSTED_ASSOCIATIONS};

/// Return the review author's login, or an empty string when GitHub gives none.
pub fn review_login(review: &Review) -> String {
    review
        .user
        .as_ref()
        .map(|user| user.login.clone())
        .unwrap_or_default()
}

/// Whether a PR review was posted by a Bot, or by an OWNER, MEMBER or COLLABORATOR.
pub fn is_trusted_review_author(review: &Review) -> bool {
    if review
        .user
        .as_ref()
        .and_then(|user| user.user_type.as_deref())
        == Some("Bot")
    {
        return true;
    }
    review
        .author_association
        .as_deref()
        .is_some_and(|association| TRUSTED_ASSOCIATIONS.contains(&association))
}

/// Whether a prior review can hold prior state: trusted author, or no readable author.
pub fn can_hold_prior_state(review: &Review) -> bool {
    is_trusted_review_author(review) || review_login(review).is_empty()
}

fn parse_state_token(token: &str) -> Option<ReviewState> {
    let parsed: Value = serde_json::from_str(token).ok()?;
    let Value::Object(map) = parsed else {
        return None;
    };
    if REVIEW_STATE_KEYS.iter().all(|key| map.contains_key(*key)) {
        Some(map)
    } else {
        None
    }
}

fn full_state_token(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("<!-- ")?;
    let rest = rest
        .strip_prefix("bytemark-state: ")
        .or_else(|| rest.strip_prefix("opencode-action-state: "))?;
    let token = rest.strip_suffix(" -->")?;
    if !token.starts_with('{') || !token.ends_with('}') || token.contains('\n') {
        return None;
    }
    Some(token)
}

fn find_state_tokens(line: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut pos = 0;
    while let Some(relative) = line[pos..].find("<!-- ") {
        let start = pos + relative;
        let rest = &line[start..];
        let after_prefix = rest
            .strip_prefix("<!-- bytemark-state: ")
            .or_else(|| rest.strip_prefix("<!-- opencode-action-state: "));
        if let Some(after) = after_prefix
            && after.starts_with('{')
            && let Some(end) = after.find("} -->")
        {
            let token = &after[..end + 1];
            if !token.contains('\n') {
                tokens.push(token);
            }
            pos = start + (rest.len() - after.len()) + end + 1 + " -->".len();
            continue;
        }
        pos = start + "<!-- ".len();
    }
    tokens
}

/// Return the review state on the last line, or `None` when that line is not a complete state.
pub fn closing_state(body: &str) -> Option<ReviewState> {
    let last_line = body.trim_end().lines().last()?;
    let token = full_state_token(last_line.trim())?;
    parse_state_token(token)
}

/// Return the closing review state when `login` posted the review.
pub fn own_state(review: &Review, login: &str) -> Option<ReviewState> {
    if review_login(review) == login {
        closing_state(&review.body)
    } else {
        None
    }
}

/// Return the state of ByteMark's latest review, asking GitHub for the login only when a review
/// ends with a review state.
pub fn latest_own_state(
    access: &dyn GitHubAccess,
    reviews: &[Review],
) -> Result<Option<ReviewState>, GhError> {
    let mut login = String::new();
    for review in reviews.iter().rev() {
        if closing_state(&review.body).is_none() {
            continue;
        }
        if review_login(review).is_empty() {
            return Err(GhError::invalid_response(
                "a review that ends with a ByteMark review state has no readable author",
            ));
        }
        if login.is_empty() {
            login = access.token_login()?;
        }
        if let Some(state) = own_state(review, &login) {
            return Ok(Some(state));
        }
    }
    Ok(None)
}

/// Extract the last state token across review bodies, warning on malformed JSON.
pub fn extract_prior_state<'a>(
    bodies: impl IntoIterator<Item = &'a str>,
    messages: &mut Vec<ActionMessage>,
) -> Option<ReviewState> {
    let mut last_token = String::new();
    for body in bodies {
        for line in body.lines() {
            for token in find_state_tokens(line) {
                last_token = token.to_string();
            }
        }
    }
    if last_token.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(&last_token) {
        Err(error) => {
            messages.push(ActionMessage::warning(format!(
                "Ignoring malformed bytemark-state JSON in prior review: {error}"
            )));
            None
        }
        Ok(Value::Object(map)) => Some(map),
        Ok(_) => None,
    }
}

fn string_field(state: &ReviewState, key: &str) -> String {
    match state.get(key) {
        Some(Value::String(value)) => value.clone(),
        _ => String::new(),
    }
}

fn is_commit_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// Return the verdict that a skip can report, or `None` when the state has no Merge Risk 1..5.
pub fn read_stored_verdict(prior_state: &ReviewState) -> Option<StoredVerdict> {
    let merge_risk = prior_state
        .get("merge_risk")
        .and_then(Value::as_i64)
        .filter(|risk| (1..=5).contains(risk))?;
    let severity = string_field(prior_state, "max_severity").to_ascii_lowercase();
    let max_severity = if ["none", "low", "medium", "high", "critical"].contains(&severity.as_str())
    {
        severity
    } else {
        "unknown".to_string()
    };
    let reviewed_sha = string_field(prior_state, "reviewed_sha");
    let reviewed_sha = if is_commit_oid(&reviewed_sha) {
        reviewed_sha
    } else {
        String::new()
    };
    let verdict = match string_field(prior_state, "verdict").as_str() {
        "" => "unknown".to_string(),
        value => value.to_string(),
    };
    Some(StoredVerdict {
        merge_risk,
        max_severity,
        verdict,
        reviewed_sha,
    })
}

/// Return the prior state for the review prompt and the stored verdict when ByteMark's own
/// review proves it.
pub fn read_prior_state(
    access: &dyn GitHubAccess,
    reviews: &[Review],
    pull: &str,
    messages: &mut Vec<ActionMessage>,
) -> (Option<ReviewState>, Option<StoredVerdict>) {
    let own = match latest_own_state(access, reviews) {
        Ok(state) => state,
        Err(error) => {
            messages.push(ActionMessage::warning(format!(
                "Could not confirm which earlier review of {pull} is ByteMark's own ({error}). ByteMark does not use a stored verdict and reviews the whole pull request."
            )));
            None
        }
    };
    if let Some(state) = own {
        let stored = read_stored_verdict(&state);
        return (Some(state), stored);
    }
    let bodies = reviews
        .iter()
        .filter(|review| is_trusted_review_author(review))
        .map(|review| review.body.as_str());
    (extract_prior_state(bodies, messages), None)
}

fn parenthetical_failure(error: &GhError) -> String {
    match error.kind {
        GhErrorKind::Spawn => format!("({})", error.detail),
        GhErrorKind::NonZero => {
            let code = error.exit_code.unwrap_or(-1);
            format!("(exit {code}{})", error.detail)
        }
        _ => format!("({error})"),
    }
}

/// Fetch linked closing issues, warning and returning an empty list on failure.
pub fn fetch_linked_issues(
    access: &dyn GitHubAccess,
    repo: &str,
    pr_number: u64,
    messages: &mut Vec<ActionMessage>,
) -> Vec<LinkedIssue> {
    if !repo.contains('/') {
        messages.push(ActionMessage::warning(format!(
            "Invalid repository name '{repo}'; continuing with PR labels only."
        )));
        return Vec::new();
    }
    match access.linked_issues(repo, pr_number) {
        Ok(issues) => issues,
        Err(error) => {
            match error.kind {
                GhErrorKind::Parse | GhErrorKind::InvalidResponse => {
                    messages.push(ActionMessage::warning(format!(
                        "Could not parse closingIssuesReferences response for {repo}#{pr_number} ({error}); continuing with PR labels only."
                    )));
                }
                _ => {
                    messages.push(ActionMessage::warning(format!(
                        "Could not query closingIssuesReferences for {repo}#{pr_number} {}; continuing with PR labels only.",
                        parenthetical_failure(&error)
                    )));
                }
            }
            Vec::new()
        }
    }
}

/// Fetch prior reviews that can hold prior state, warning and returning an empty list on failure.
pub fn fetch_prior_reviews(
    access: &dyn GitHubAccess,
    repo: &str,
    pr_number: u64,
    messages: &mut Vec<ActionMessage>,
) -> Vec<Review> {
    match access.prior_reviews(repo, pr_number) {
        Ok(reviews) => reviews,
        Err(error) => {
            match error.kind {
                GhErrorKind::Parse => {
                    messages.push(ActionMessage::warning(format!(
                        "Could not parse prior PR reviews JSON for {repo}#{pr_number} ({error}); continuing as an initial review."
                    )));
                }
                _ => {
                    messages.push(ActionMessage::warning(format!(
                        "Could not fetch prior PR reviews for {repo}#{pr_number} {}; continuing as an initial review.",
                        parenthetical_failure(&error)
                    )));
                }
            }
            Vec::new()
        }
    }
}

fn decision_state(review_event: &str) -> Option<&'static str> {
    DECISION_STATES
        .iter()
        .find(|(event, _)| *event == review_event)
        .map(|(_, state)| *state)
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

/// Return the event to post and whether the pull request has a newer push than `head_sha`.
pub fn choose_event_for_head(
    access: &dyn GitHubAccess,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    review_event: &str,
    messages: &mut Vec<ActionMessage>,
) -> (String, bool) {
    if decision_state(review_event).is_none() {
        return (review_event.to_string(), false);
    }
    let approving = review_event == "APPROVE";
    let current_head = match access.pull_head_sha(repo, pr_number) {
        Ok(head) => head,
        Err(error) => {
            let action = if approving {
                "a comment, not an approval"
            } else {
                "a change request"
            };
            messages.push(ActionMessage::warning(format!(
                "Could not read the head of {repo}#{pr_number} ({error}). Posting the review as {action}."
            )));
            return (
                if approving {
                    "COMMENT".to_string()
                } else {
                    review_event.to_string()
                },
                false,
            );
        }
    };
    if current_head == head_sha {
        return (review_event.to_string(), false);
    }

    let newer_push = format!(
        "The pull request has a newer push than {}",
        short_sha(head_sha)
    );
    if approving {
        messages.push(ActionMessage::notice(format!(
            "{newer_push}. Posting the review as a comment, not an approval."
        )));
        return ("COMMENT".to_string(), true);
    }

    let own = match access
        .token_login()
        .and_then(|login| access.list_own_reviews(repo, pr_number, &login))
    {
        Ok(reviews) => reviews,
        Err(error) => {
            messages.push(ActionMessage::warning(format!(
                "{newer_push}, and ByteMark could not check for its own review of that push ({error}). Posting the review as a change request."
            )));
            return (review_event.to_string(), true);
        }
    };
    let newer = own
        .iter()
        .filter(|review| review.commit_id.as_deref() == Some(current_head.as_str()))
        .max_by_key(|review| review.id);
    if newer.is_none()
        || newer.is_some_and(|review| Some(review.state.as_str()) == decision_state(review_event))
    {
        messages.push(ActionMessage::notice(format!(
            "{newer_push}. No ByteMark review clears that push, so this review requests changes."
        )));
        return (review_event.to_string(), true);
    }
    messages.push(ActionMessage::notice(format!(
        "{newer_push}, and ByteMark's review of that push does not request changes. Posting this review as a comment."
    )));
    ("COMMENT".to_string(), true)
}

fn warn_post_failure(
    repo: &str,
    pr_number: u64,
    error: &GhError,
    messages: &mut Vec<ActionMessage>,
) {
    let message = match error.kind {
        GhErrorKind::Spawn => {
            format!("Failed to invoke gh api for PR review: {}", error.detail)
        }
        GhErrorKind::NonZero => {
            let code = error.exit_code.unwrap_or(-1);
            format!(
                "gh api POST repos/{repo}/pulls/{pr_number}/reviews failed (exit {code}{}).",
                error.detail
            )
        }
        _ => format!("gh api POST repos/{repo}/pulls/{pr_number}/reviews failed ({error})."),
    };
    messages.push(ActionMessage::warning(message));
}

fn attempt_post(
    access: &dyn GitHubAccess,
    repo: &str,
    pr_number: u64,
    payload: &ReviewPayload,
    messages: &mut Vec<ActionMessage>,
) -> Result<PostedReview, GhError> {
    match access.post_review(repo, pr_number, payload) {
        Ok(posted) => Ok(posted),
        Err(error) => {
            warn_post_failure(repo, pr_number, &error, messages);
            Err(error)
        }
    }
}

/// Post a review payload, retrying body-only when inline comments fail and then as `COMMENT`
/// when another event fails.
#[allow(clippy::too_many_arguments)]
pub fn post_review_with_fallback(
    access: &dyn GitHubAccess,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    requested_event: &str,
    body: &str,
    inline_comments: &[Value],
    messages: &mut Vec<ActionMessage>,
) -> PostOutcome {
    let mut current_event = requested_event.to_string();
    let payload_for = |event: &str, comments: Vec<Value>| ReviewPayload {
        commit_id: head_sha.to_string(),
        event: event.to_string(),
        body: body.to_string(),
        comments,
    };

    let mut result = attempt_post(
        access,
        repo,
        pr_number,
        &payload_for(&current_event, inline_comments.to_vec()),
        messages,
    );
    if result.is_err() {
        if !inline_comments.is_empty() {
            messages.push(ActionMessage::warning(format!(
                "GitHub rejected PR review with {} inline comment(s); retrying body-only.",
                inline_comments.len()
            )));
            result = attempt_post(
                access,
                repo,
                pr_number,
                &payload_for(&current_event, Vec::new()),
                messages,
            );
        }
        if result.is_err() && current_event != "COMMENT" {
            messages.push(ActionMessage::warning(format!(
                "GitHub rejected review event '{current_event}'; retrying as COMMENT."
            )));
            current_event = "COMMENT".to_string();
            result = attempt_post(
                access,
                repo,
                pr_number,
                &payload_for(&current_event, Vec::new()),
                messages,
            );
        }
        if result.is_err() {
            messages.push(ActionMessage::error(format!(
                "Failed to publish PR review to {repo}#{pr_number}."
            )));
            return PostOutcome {
                published: false,
                event: current_event,
                posted: PostedReview::default(),
            };
        }
    }
    let posted = result.expect("posting succeeded");
    if let Some(parse_error) = &posted.parse_error {
        messages.push(ActionMessage::warning(format!(
            "Could not parse review response JSON for html_url: {parse_error}"
        )));
    }
    PostOutcome {
        published: true,
        event: current_event,
        posted,
    }
}

/// Dismiss ByteMark's own decisions that the posted review replaces. A failure only warns.
#[allow(clippy::too_many_arguments)]
pub fn dismiss_replaced_decisions(
    access: &dyn GitHubAccess,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    posted: &PostedReview,
    review_event: &str,
    messages: &mut Vec<ActionMessage>,
) {
    let login = posted.author_login.clone().unwrap_or_default();
    let Some(posted_id) = posted.id else {
        messages.push(ActionMessage::warning(
            "GitHub's response did not name the author and id of the new review, so ByteMark did not look for its earlier approvals or change requests. Dismiss any that no longer apply by hand.",
        ));
        return;
    };
    if login.is_empty() {
        messages.push(ActionMessage::warning(
            "GitHub's response did not name the author and id of the new review, so ByteMark did not look for its earlier approvals or change requests. Dismiss any that no longer apply by hand.",
        ));
        return;
    }
    let keep = decision_state(review_event);
    let stale_states: Vec<&str> = DECISION_STATES
        .iter()
        .map(|(_, state)| *state)
        .filter(|state| Some(*state) != keep)
        .collect();

    let stale = match access.list_own_reviews(repo, pr_number, &login) {
        Ok(owned) => owned
            .into_iter()
            .filter(|review| review.id < posted_id && stale_states.contains(&review.state.as_str()))
            .collect::<Vec<OwnReview>>(),
        Err(error) => {
            messages.push(ActionMessage::warning(format!(
                "Could not check for replaced ByteMark decisions on {repo}#{pr_number} ({error}). An approval or change request that no longer applies may still be in force. Dismiss it by hand."
            )));
            return;
        }
    };
    if stale.is_empty() {
        return;
    }
    let current_head = match access.pull_head_sha(repo, pr_number) {
        Ok(head) => head,
        Err(error) => {
            messages.push(ActionMessage::warning(format!(
                "Could not check for replaced ByteMark decisions on {repo}#{pr_number} ({error}). An approval or change request that no longer applies may still be in force. Dismiss it by hand."
            )));
            return;
        }
    };
    if current_head != head_sha {
        messages.push(ActionMessage::notice(format!(
            "The pull request has a newer push than {}, so this run left earlier ByteMark decisions in place.",
            short_sha(head_sha)
        )));
        return;
    }

    let message = format!(
        "The ByteMark review of {} replaces this decision: {}",
        short_sha(head_sha),
        posted.html_url.clone().unwrap_or_default()
    );
    let mut failures = Vec::new();
    for review in stale {
        if let Err(error) = access.dismiss_review(repo, pr_number, review.id, &message) {
            let label = review
                .html_url
                .clone()
                .unwrap_or_else(|| review.id.to_string());
            failures.push(format!("{label} ({error})"));
        }
    }
    if !failures.is_empty() {
        messages.push(ActionMessage::warning(format!(
            "Could not dismiss {} replaced ByteMark decision(s), which may still be in force: {}. Check that the token has `pull-requests: write` and that branch protection lets it dismiss reviews, or dismiss them by hand.",
            failures.len(),
            failures.join(", ")
        )));
    }
}

/// Resolve the effective repo and SHA for a commit status request.
pub fn resolve_commit_status_target(env: &ActionEnv, status: &CommitStatus) -> (String, String) {
    let repo = status
        .repo
        .clone()
        .filter(|value| !value.is_empty())
        .or_else(|| env.get_nonempty("GITHUB_REPOSITORY").map(str::to_string))
        .unwrap_or_default();
    let sha = status
        .sha
        .clone()
        .filter(|value| !value.is_empty())
        .or_else(|| env.get_nonempty("PR_HEAD_SHA").map(str::to_string))
        .unwrap_or_default();
    (repo, sha)
}

/// Post a commit status, printing the dry-run line and warning on failure.
pub fn set_commit_status(
    access: &dyn GitHubAccess,
    status: &CommitStatus,
    messages: &mut Vec<ActionMessage>,
) -> bool {
    match access.set_commit_status(status) {
        Ok(result) => {
            if let Some(line) = result.dry_run_message {
                messages.push(ActionMessage::plain(line));
            }
            result.recorded
        }
        Err(error) => {
            let (repo, sha) = resolve_commit_status_target(access.env(), status);
            let warning = match error.kind {
                GhErrorKind::Spawn => format!(
                    "Could not update commit status '{}' on {repo}@{sha}: {}. Ensure the workflow has 'statuses: write' permission.",
                    status.context, error.detail
                ),
                GhErrorKind::NonZero => {
                    let code = error.exit_code.unwrap_or(-1);
                    format!(
                        "Could not update commit status '{}' on {repo}@{sha} (exit {code}{}). Ensure the workflow has 'statuses: write' permission.",
                        status.context, error.detail
                    )
                }
                _ => format!(
                    "Could not update commit status '{}' on {repo}@{sha} ({error}). Ensure the workflow has 'statuses: write' permission.",
                    status.context
                ),
            };
            messages.push(ActionMessage::warning(warning));
            false
        }
    }
}

/// Publish a review decision: choose the event for the current head, post with the fallback
/// ladder, set the commit status, and dismiss replaced decisions. When `post_review` is false,
/// skip choosing, posting and dismissal while still setting status.
pub fn publish_review(
    access: &dyn GitHubAccess,
    request: &PublishRequest,
    messages: &mut Vec<ActionMessage>,
) -> PublishOutcome {
    let mut review_event = request.scored_event.clone();
    let mut review_url = String::new();
    let mut posted: Option<PostedReview> = None;
    let mut head_moved = false;

    if request.post_review {
        if access.env().is_dry_run() {
            messages.push(ActionMessage::plain(format!(
                "[dry-run] post PR review ({}, {} inline comments) to {}#{}",
                request.scored_event,
                request.inline_comments.len(),
                request.repo,
                request.pr_number
            )));
            review_url = format!(
                "https://github.com/{}/pull/{}#dry-run",
                request.repo, request.pr_number
            );
        } else {
            let (chosen, moved) = choose_event_for_head(
                access,
                &request.repo,
                request.pr_number,
                &request.head_sha,
                &request.scored_event,
                messages,
            );
            review_event = chosen;
            head_moved = moved;
            let outcome = post_review_with_fallback(
                access,
                &request.repo,
                request.pr_number,
                &request.head_sha,
                &review_event,
                &request.body,
                &request.inline_comments,
                messages,
            );
            if !outcome.published {
                return PublishOutcome {
                    published: false,
                    review_event: outcome.event,
                    review_url,
                    posted: None,
                    head_moved,
                    status_ok: None,
                };
            }
            review_event = outcome.event;
            let published = outcome.posted;
            review_url = published.html_url.clone().unwrap_or_default();
            posted = Some(published);
        }
    }

    let mut status_ok = None;
    if let Some(status) = &request.status {
        let mut effective = status.clone();
        effective.target_url = if review_url.is_empty() {
            None
        } else {
            Some(review_url.clone())
        };
        status_ok = Some(set_commit_status(access, &effective, messages));
    }

    if let Some(posted) = &posted
        && !head_moved
    {
        dismiss_replaced_decisions(
            access,
            &request.repo,
            request.pr_number,
            &request.head_sha,
            posted,
            &request.scored_event,
            messages,
        );
    }

    PublishOutcome {
        published: true,
        review_event,
        review_url,
        posted,
        head_moved,
        status_ok,
    }
}
