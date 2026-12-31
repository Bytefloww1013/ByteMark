//! Stateful in-memory adapter for policy tests.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

use crate::json::{decode_json_stream, parse_own_review_pages, parse_posted_review};
use crate::policy::{can_hold_prior_state, own_state, resolve_commit_status_target};
use crate::redact::redacted_stderr_detail;
use crate::seam::GitHubAccess;
use crate::types::{
    ActionEnv, CommitStatus, CommitStatusResult, DismissalRecord, GhError, LinkedIssue, OwnReview,
    PostedReview, Review, ReviewPayload, SentStatus,
};

const DEFAULT_LOGIN: &str = "github-actions[bot]";
const DEFAULT_HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

#[derive(Clone, Debug)]
struct MemoryState {
    reviews: Vec<Review>,
    next_id: i64,
    head: String,
    head_after_post: Option<String>,
    viewer_login: Option<String>,
    post_login: String,
    viewer_failure: Option<GhError>,
    linked_issues: Vec<LinkedIssue>,
    linked_issues_failure: Option<GhError>,
    prior_reviews_failure: Option<GhError>,
    list_failure: Option<GhError>,
    list_response_override: Option<String>,
    head_failure: Option<(GhError, Option<usize>)>,
    post_error: String,
    deny_post: bool,
    reject_events: BTreeSet<String>,
    reject_comments: bool,
    post_response_override: Option<String>,
    anonymous_response: bool,
    dismiss_failure: Option<String>,
    dismissed_by_other_run: bool,
    status_failure: Option<GhError>,
    sent_dismissals: Vec<DismissalRecord>,
    statuses: Vec<SentStatus>,
    calls: Vec<String>,
    viewer_calls: usize,
    post_attempts: usize,
}

impl Default for MemoryState {
    fn default() -> Self {
        Self {
            reviews: Vec::new(),
            next_id: 100,
            head: DEFAULT_HEAD.to_string(),
            head_after_post: None,
            viewer_login: Some(DEFAULT_LOGIN.to_string()),
            post_login: DEFAULT_LOGIN.to_string(),
            viewer_failure: None,
            linked_issues: Vec::new(),
            linked_issues_failure: None,
            prior_reviews_failure: None,
            list_failure: None,
            list_response_override: None,
            head_failure: None,
            post_error: "Unprocessable Entity (HTTP 422)".to_string(),
            deny_post: false,
            reject_events: BTreeSet::new(),
            reject_comments: false,
            post_response_override: None,
            anonymous_response: false,
            dismiss_failure: None,
            dismissed_by_other_run: false,
            status_failure: None,
            sent_dismissals: Vec::new(),
            statuses: Vec::new(),
            calls: Vec::new(),
            viewer_calls: 0,
            post_attempts: 0,
        }
    }
}

/// A stateful in-memory GitHub used to test Action policy without a `gh` process.
#[derive(Clone, Debug)]
pub struct InMemoryGitHub {
    env: ActionEnv,
    state: RefCell<MemoryState>,
}

impl InMemoryGitHub {
    pub fn new(env: ActionEnv) -> Self {
        Self {
            env,
            state: RefCell::new(MemoryState::default()),
        }
    }

    /// Set the viewer login and the login of reviews this adapter posts.
    pub fn set_login(&self, login: &str) {
        let mut state = self.state.borrow_mut();
        state.viewer_login = Some(login.to_string());
        state.post_login = login.to_string();
    }

    pub fn set_reviews(&self, reviews: Vec<Review>) {
        self.state.borrow_mut().reviews = reviews;
    }

    pub fn add_review(&self, review: Review) {
        self.state.borrow_mut().reviews.push(review);
    }

    pub fn set_head(&self, head: &str) {
        self.state.borrow_mut().head = head.to_string();
    }

    pub fn set_head_after_post(&self, head: Option<&str>) {
        self.state.borrow_mut().head_after_post = head.map(str::to_string);
    }

    pub fn set_next_id(&self, id: i64) {
        self.state.borrow_mut().next_id = id;
    }

    pub fn set_linked_issues(&self, issues: Vec<LinkedIssue>) {
        self.state.borrow_mut().linked_issues = issues;
    }

    pub fn set_linked_issues_failure(&self, error: Option<GhError>) {
        self.state.borrow_mut().linked_issues_failure = error;
    }

    pub fn set_prior_reviews_failure(&self, error: Option<GhError>) {
        self.state.borrow_mut().prior_reviews_failure = error;
    }

    pub fn set_list_failure(&self, error: Option<GhError>) {
        self.state.borrow_mut().list_failure = error;
    }

    /// Replace the raw paginated review-list response with this text.
    pub fn set_list_response_override(&self, raw: Option<&str>) {
        self.state.borrow_mut().list_response_override = raw.map(str::to_string);
    }

    pub fn set_viewer_failure(&self, error: Option<GhError>) {
        self.state.borrow_mut().viewer_failure = error;
    }

    pub fn set_head_failure(&self, error: GhError, once: bool) {
        self.state.borrow_mut().head_failure = Some((error, once.then_some(1)));
    }

    pub fn set_post_error(&self, detail: &str) {
        self.state.borrow_mut().post_error = detail.to_string();
    }

    pub fn set_deny_post(&self, deny: bool) {
        self.state.borrow_mut().deny_post = deny;
    }

    pub fn set_reject_events(&self, events: &[&str]) {
        self.state.borrow_mut().reject_events =
            events.iter().map(|event| (*event).to_string()).collect();
    }

    pub fn set_reject_comments(&self, reject: bool) {
        self.state.borrow_mut().reject_comments = reject;
    }

    pub fn set_post_response_override(&self, raw: Option<&str>) {
        self.state.borrow_mut().post_response_override = raw.map(str::to_string);
    }

    pub fn set_anonymous_response(&self, anonymous: bool) {
        self.state.borrow_mut().anonymous_response = anonymous;
    }

    pub fn set_dismiss_failure(&self, detail: Option<&str>) {
        self.state.borrow_mut().dismiss_failure = detail.map(str::to_string);
    }

    pub fn set_dismissed_by_other_run(&self, yes: bool) {
        self.state.borrow_mut().dismissed_by_other_run = yes;
    }

    pub fn set_status_failure(&self, error: Option<GhError>) {
        self.state.borrow_mut().status_failure = error;
    }

    pub fn review_states(&self) -> BTreeMap<i64, String> {
        self.state
            .borrow()
            .reviews
            .iter()
            .filter_map(|review| Some((review.id?, review.state.clone()?)))
            .collect()
    }

    pub fn reviews(&self) -> Vec<Review> {
        self.state.borrow().reviews.clone()
    }

    pub fn dismissals(&self) -> Vec<DismissalRecord> {
        self.state.borrow().sent_dismissals.clone()
    }

    pub fn statuses(&self) -> Vec<SentStatus> {
        self.state.borrow().statuses.clone()
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.borrow().calls.clone()
    }

    pub fn viewer_calls(&self) -> usize {
        self.state.borrow().viewer_calls
    }

    pub fn post_attempts(&self) -> usize {
        self.state.borrow().post_attempts
    }
}

fn nonzero_stderr(stderr: &str, env: &ActionEnv) -> GhError {
    GhError::nonzero(1, redacted_stderr_detail(stderr.as_bytes(), env))
}

fn event_review_state(event: &str) -> &'static str {
    match event {
        "APPROVE" => "APPROVED",
        "REQUEST_CHANGES" => "CHANGES_REQUESTED",
        _ => "COMMENTED",
    }
}

impl GitHubAccess for InMemoryGitHub {
    fn linked_issues(&self, _repo: &str, _pr_number: u64) -> Result<Vec<LinkedIssue>, GhError> {
        let mut state = self.state.borrow_mut();
        state
            .calls
            .push("GET graphql closingIssuesReferences".into());
        if let Some(error) = &state.linked_issues_failure {
            return Err(error.clone());
        }
        Ok(state.linked_issues.clone())
    }

    fn prior_reviews(&self, repo: &str, pr_number: u64) -> Result<Vec<Review>, GhError> {
        let mut state = self.state.borrow_mut();
        state
            .calls
            .push(format!("GET repos/{repo}/pulls/{pr_number}/reviews"));
        if let Some(error) = &state.prior_reviews_failure {
            return Err(error.clone());
        }
        Ok(state
            .reviews
            .iter()
            .filter(|review| can_hold_prior_state(review))
            .cloned()
            .collect())
    }

    fn pull_head_sha(&self, repo: &str, pr_number: u64) -> Result<String, GhError> {
        let mut state = self.state.borrow_mut();
        state
            .calls
            .push(format!("GET repos/{repo}/pulls/{pr_number}"));
        let failure = state.head_failure.clone();
        if let Some((error, remaining)) = failure {
            match remaining {
                None => return Err(error),
                Some(count) if count > 0 => {
                    if count == 1 {
                        state.head_failure = None;
                    } else {
                        state.head_failure = Some((error.clone(), Some(count - 1)));
                    }
                    return Err(error);
                }
                Some(_) => state.head_failure = None,
            }
        }
        if state.head.is_empty() {
            return Err(GhError::invalid_response(
                "GitHub's response has no head.sha",
            ));
        }
        Ok(state.head.clone())
    }

    fn token_login(&self) -> Result<String, GhError> {
        let mut state = self.state.borrow_mut();
        state.viewer_calls += 1;
        state.calls.push("GET graphql viewer".into());
        if let Some(error) = &state.viewer_failure {
            return Err(error.clone());
        }
        match &state.viewer_login {
            Some(login) if !login.is_empty() => Ok(login.clone()),
            _ => Err(GhError::invalid_response(
                "GitHub's response has no data.viewer.login",
            )),
        }
    }

    fn list_own_reviews(
        &self,
        repo: &str,
        pr_number: u64,
        login: &str,
    ) -> Result<Vec<OwnReview>, GhError> {
        let mut state = self.state.borrow_mut();
        state.calls.push(format!(
            "GET repos/{repo}/pulls/{pr_number}/reviews?per_page=100"
        ));
        if let Some(error) = &state.list_failure {
            return Err(error.clone());
        }
        if let Some(raw) = &state.list_response_override {
            let pages = decode_json_stream(raw)?;
            return parse_own_review_pages(&pages, login);
        }
        let mut own = Vec::new();
        for review in &state.reviews {
            let (Some(id), Some(review_state)) = (review.id, review.state.as_ref()) else {
                continue;
            };
            if own_state(review, login).is_some() {
                own.push(OwnReview {
                    id,
                    state: review_state.clone(),
                    body: review.body.clone(),
                    commit_id: review.commit_id.clone(),
                    html_url: review.html_url.clone(),
                });
            }
        }
        Ok(own)
    }

    fn post_review(
        &self,
        repo: &str,
        pr_number: u64,
        payload: &ReviewPayload,
    ) -> Result<PostedReview, GhError> {
        let mut state = self.state.borrow_mut();
        state
            .calls
            .push(format!("POST repos/{repo}/pulls/{pr_number}/reviews"));
        state.post_attempts += 1;
        if state.deny_post
            || state.reject_events.contains(&payload.event)
            || (state.reject_comments && !payload.comments.is_empty())
        {
            let stderr = format!("gh: {}\n", state.post_error);
            return Err(nonzero_stderr(&stderr, &self.env));
        }
        let id = state.next_id;
        state.next_id += 1;
        let review_state = event_review_state(&payload.event).to_string();
        let html_url = format!("https://github.com/{repo}/pull/{pr_number}#pullrequestreview-{id}");
        let response = json!({
            "id": id,
            "state": review_state,
            "body": payload.body,
            "commit_id": payload.commit_id,
            "user": {"login": state.post_login, "type": "Bot"},
            "html_url": html_url,
        });
        let review = Review::from_value(&response);
        state.reviews.push(review);
        if let Some(new_head) = state.head_after_post.clone() {
            state.head = new_head;
        }
        let raw = if let Some(override_raw) = &state.post_response_override {
            override_raw.clone()
        } else if state.anonymous_response {
            json!({"html_url": html_url}).to_string()
        } else {
            response.to_string()
        };
        Ok(parse_posted_review(&raw))
    }

    fn dismiss_review(
        &self,
        repo: &str,
        pr_number: u64,
        review_id: i64,
        message: &str,
    ) -> Result<(), GhError> {
        let mut state = self.state.borrow_mut();
        state.calls.push(format!(
            "PUT repos/{repo}/pulls/{pr_number}/reviews/{review_id}/dismissals"
        ));
        let mut reason: Option<String> = state.dismiss_failure.as_ref().map(|detail| {
            let stderr = format!("gh: {detail}\n");
            format!(
                "gh exited with code 1{}",
                redacted_stderr_detail(stderr.as_bytes(), &self.env)
            )
        });
        if state.dismissed_by_other_run {
            if let Some(review) = state
                .reviews
                .iter_mut()
                .find(|review| review.id == Some(review_id))
            {
                review.state = Some("DISMISSED".to_string());
            }
            reason = Some("gh exited with code 1: gh: Validation Failed (HTTP 422)".to_string());
        }
        if reason.is_none() {
            let index = state
                .reviews
                .iter()
                .position(|review| review.id == Some(review_id));
            if let Some(index) = index {
                let review_state = state.reviews[index].state.clone();
                if matches!(
                    review_state.as_deref(),
                    Some("APPROVED" | "CHANGES_REQUESTED")
                ) {
                    state.reviews[index].state = Some("DISMISSED".to_string());
                    state.sent_dismissals.push(DismissalRecord {
                        review_id,
                        message: message.to_string(),
                    });
                    return Ok(());
                }
                reason =
                    Some("gh exited with code 1: gh: Validation Failed (HTTP 422)".to_string());
            } else {
                reason = Some("gh exited with code 1: gh: Not Found (HTTP 404)".to_string());
            }
        }
        let reason = reason.unwrap_or_else(|| "gh exited with code 1".to_string());
        state.calls.push(format!(
            "GET repos/{repo}/pulls/{pr_number}/reviews/{review_id}"
        ));
        let dismissed = state.reviews.iter().any(|review| {
            review.id == Some(review_id) && review.state.as_deref() == Some("DISMISSED")
        });
        if dismissed {
            Ok(())
        } else {
            Err(GhError::dismissal(reason))
        }
    }

    fn set_commit_status(&self, status: &CommitStatus) -> Result<CommitStatusResult, GhError> {
        let (repo, sha) = resolve_commit_status_target(&self.env, status);
        if self.env.is_dry_run() {
            return Ok(CommitStatusResult {
                recorded: true,
                dry_run: true,
                dry_run_message: Some(format!(
                    "[dry-run] status {} ({}) on {repo}@{sha}: {}",
                    status.state, status.context, status.description
                )),
            });
        }
        if repo.is_empty() || sha.is_empty() || self.env.github_token().is_none() {
            return Ok(CommitStatusResult::default());
        }
        let mut state = self.state.borrow_mut();
        state
            .calls
            .push(format!("POST repos/{repo}/statuses/{sha}"));
        if let Some(error) = &state.status_failure {
            return Err(error.clone());
        }
        state.statuses.push(SentStatus {
            state: status.state.clone(),
            description: status.description.chars().take(140).collect(),
            context: status.context.clone(),
            target_url: status.target_url.clone().filter(|value| !value.is_empty()),
            repo,
            sha,
        });
        Ok(CommitStatusResult {
            recorded: true,
            dry_run: false,
            dry_run_message: None,
        })
    }

    fn env(&self) -> &ActionEnv {
        &self.env
    }
}
