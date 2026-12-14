//! In-memory recorded GitHub PR data for the binary's `--github-fixture` mode.
//!
//! The fixture holds plain records only: no token, secret store, HTTP transport or
//! caller-supplied reader. [`crate::Host`] builds an inert [`GitHubPrReader`] from it when a
//! review starts, so a fixture build cannot carry another review's authenticated reader.

use std::sync::Arc;

use plugin_api::{
    CheckRuns, GitHubPrReader, MAX_GITHUB_PAGES, PagedList, PluginError, PrCheckRun,
    PrIssueComment, PrReviewComment, PullRequestInfo,
};

/// Recorded GitHub pull request data served by an inert in-memory reader.
#[derive(Clone, Debug)]
pub struct GitHubPrFixture {
    pull_request: PullRequestInfo,
    issue_comment_pages: Vec<Vec<PrIssueComment>>,
    review_comment_pages: Vec<Vec<PrReviewComment>>,
    check_run_pages: Vec<Vec<PrCheckRun>>,
}

impl GitHubPrFixture {
    /// A fixture with pull request metadata and no comments or check runs.
    pub fn new(pull_request: PullRequestInfo) -> Self {
        Self {
            pull_request,
            issue_comment_pages: Vec::new(),
            review_comment_pages: Vec::new(),
            check_run_pages: Vec::new(),
        }
    }

    /// Sets the issue-comment pages, one `Vec` per recorded page.
    pub fn with_issue_comment_pages(mut self, pages: Vec<Vec<PrIssueComment>>) -> Self {
        self.issue_comment_pages = pages;
        self
    }

    /// Sets the review-comment pages, one `Vec` per recorded page.
    pub fn with_review_comment_pages(mut self, pages: Vec<Vec<PrReviewComment>>) -> Self {
        self.review_comment_pages = pages;
        self
    }

    /// Sets the check-run pages, one `Vec` per recorded page.
    pub fn with_check_run_pages(mut self, pages: Vec<Vec<PrCheckRun>>) -> Self {
        self.check_run_pages = pages;
        self
    }
}

/// Builds the inert reader that `fixture` describes.
pub(crate) fn reader(fixture: Arc<GitHubPrFixture>) -> Arc<dyn GitHubPrReader> {
    Arc::new(FixtureGitHubPr { fixture })
}

struct FixtureGitHubPr {
    fixture: Arc<GitHubPrFixture>,
}

fn page<T: Clone>(pages: &[Vec<T>], max_pages: u32) -> PagedList<T> {
    let limit = max_pages.clamp(1, MAX_GITHUB_PAGES) as usize;
    let taken = pages.len().min(limit);
    let items = pages[..taken].iter().flatten().cloned().collect();
    PagedList::new(items, pages.len() > limit)
}

impl GitHubPrReader for FixtureGitHubPr {
    fn pull_request(&self) -> Result<PullRequestInfo, PluginError> {
        Ok(self.fixture.pull_request.clone())
    }

    fn issue_comments(&self, max_pages: u32) -> Result<PagedList<PrIssueComment>, PluginError> {
        Ok(page(&self.fixture.issue_comment_pages, max_pages))
    }

    fn review_comments(&self, max_pages: u32) -> Result<PagedList<PrReviewComment>, PluginError> {
        Ok(page(&self.fixture.review_comment_pages, max_pages))
    }

    fn check_runs(&self, max_pages: u32) -> Result<CheckRuns, PluginError> {
        Ok(CheckRuns::new(
            self.fixture.pull_request.head_sha.clone(),
            page(&self.fixture.check_run_pages, max_pages),
        ))
    }
}
