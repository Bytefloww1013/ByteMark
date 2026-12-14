//! Test-only fixture-backed [`plugin_api::GitHubPrReader`] for `--github-fixture <dir>`.
//!
//! Compiled only under `feature = "test-provider"`, so release builds never link fixture code.
//! Uses `review_kernel::github`'s production JSON parsers on recorded GitHub REST JSON files:
//! - `pull_request.json`
//! - `issue_comments.json` (or `issue_comments.page1.json`, `issue_comments.page2.json`, ...)
//! - `review_comments.json` (or `review_comments.page1.json`, ...)
//! - `check_runs.json` (or `check_runs.page1.json`, ...)

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use plugin_api::{
    CheckRuns, GitHubPrReader, MAX_GITHUB_PAGES, PagedList, PluginError, PrIssueComment,
    PrReviewComment, PullRequestInfo,
};
use review_kernel::github::{
    parse_check_runs_json, parse_issue_comments_json, parse_pull_request_json,
    parse_review_comments_json,
};

pub struct FixtureGitHubPr {
    dir: PathBuf,
}

impl FixtureGitHubPr {
    pub fn open(dir: &Path) -> Result<Arc<dyn GitHubPrReader>, String> {
        if !dir.is_dir() {
            return Err(format!(
                "`--github-fixture`: {} is not a directory",
                dir.display()
            ));
        }
        Ok(Arc::new(FixtureGitHubPr {
            dir: dir.to_path_buf(),
        }))
    }

    fn read_file(&self, name: &str) -> Result<String, PluginError> {
        let path = self.dir.join(name);
        fs::read_to_string(&path).map_err(|_| {
            PluginError::Request(format!("GitHub fixture file `{name}` could not be read"))
        })
    }

    fn read_pages<T, F>(
        &self,
        stem: &str,
        max_pages: u32,
        mut parse: F,
    ) -> Result<PagedList<T>, PluginError>
    where
        F: FnMut(&str) -> Result<Vec<T>, PluginError>,
    {
        let limit = max_pages.clamp(1, MAX_GITHUB_PAGES);
        let first_paged = self.dir.join(format!("{stem}.page1.json"));
        if first_paged.is_file() {
            let mut items = Vec::new();
            let mut page = 1u32;
            let mut truncated = false;
            while page <= limit {
                let name = format!("{stem}.page{page}.json");
                let path = self.dir.join(&name);
                if !path.is_file() {
                    break;
                }
                let text = self.read_file(&name)?;
                items.extend(parse(&text)?);
                let next_path = self.dir.join(format!("{stem}.page{}.json", page + 1));
                if page == limit && next_path.is_file() {
                    truncated = true;
                }
                page += 1;
            }
            return Ok(PagedList::new(items, truncated));
        }

        let single = format!("{stem}.json");
        if !self.dir.join(&single).is_file() {
            return Ok(PagedList::new(Vec::new(), false));
        }
        let text = self.read_file(&single)?;
        Ok(PagedList::new(parse(&text)?, false))
    }
}

impl GitHubPrReader for FixtureGitHubPr {
    fn pull_request(&self) -> Result<PullRequestInfo, PluginError> {
        let text = self.read_file("pull_request.json")?;
        parse_pull_request_json(&text)
    }

    fn issue_comments(&self, max_pages: u32) -> Result<PagedList<PrIssueComment>, PluginError> {
        self.read_pages("issue_comments", max_pages, parse_issue_comments_json)
    }

    fn review_comments(&self, max_pages: u32) -> Result<PagedList<PrReviewComment>, PluginError> {
        self.read_pages("review_comments", max_pages, parse_review_comments_json)
    }

    fn check_runs(&self, max_pages: u32) -> Result<CheckRuns, PluginError> {
        let commit = self.pull_request()?.head_sha;
        let runs = self.read_pages("check_runs", max_pages, parse_check_runs_json)?;
        Ok(CheckRuns::new(commit, runs))
    }
}
