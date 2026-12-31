//! The GitHub access seam used by Action policy code.

use crate::types::{
    ActionEnv, CommitStatus, CommitStatusResult, GhError, LinkedIssue, OwnReview, PostedReview,
    Review, ReviewPayload,
};

/// One seam for every GitHub operation the Action performs.
///
/// `GhCli` is the production adapter; `InMemoryGitHub` is the stateful test adapter. Neither
/// review-kernel nor any plugin crate depends on this trait.
pub trait GitHubAccess {
    /// Linked closing issues from the GraphQL `closingIssuesReferences` query.
    fn linked_issues(&self, repo: &str, pr_number: u64) -> Result<Vec<LinkedIssue>, GhError>;

    /// Paginated pull request reviews filtered to trusted-author or authorless reviews.
    fn prior_reviews(&self, repo: &str, pr_number: u64) -> Result<Vec<Review>, GhError>;

    /// The pull request's current head commit SHA.
    fn pull_head_sha(&self, repo: &str, pr_number: u64) -> Result<String, GhError>;

    /// The login that the token posts as.
    fn token_login(&self) -> Result<String, GhError>;

    /// The pull request's own reviews that end with a complete review state.
    fn list_own_reviews(
        &self,
        repo: &str,
        pr_number: u64,
        login: &str,
    ) -> Result<Vec<OwnReview>, GhError>;

    /// POST a review payload and parse its response.
    fn post_review(
        &self,
        repo: &str,
        pr_number: u64,
        payload: &ReviewPayload,
    ) -> Result<PostedReview, GhError>;

    /// Dismiss a review, treating a concurrent `DISMISSED` state as success.
    fn dismiss_review(
        &self,
        repo: &str,
        pr_number: u64,
        review_id: i64,
        message: &str,
    ) -> Result<(), GhError>;

    /// Post a commit status. Dry-run and missing-config results are part of the return value.
    fn set_commit_status(&self, status: &CommitStatus) -> Result<CommitStatusResult, GhError>;

    /// The environment the adapter resolves tokens, dry-run and default repo/SHA from.
    fn env(&self) -> &ActionEnv;
}
