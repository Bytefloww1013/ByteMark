//! Test-only recorded GitHub PR data for `--github-fixture <dir>`.
//!
//! Compiled only under `feature = "test-provider"`, so release builds never link fixture code.
//! Reads recorded GitHub REST JSON files into a [`GitHubPrFixture`], which holds plain records
//! only: no token, secret store or reader handle. Uses `review_kernel::github`'s production JSON
//! parsers:
//! - `pull_request.json`
//! - `issue_comments.json` (or `issue_comments.page1.json`, `issue_comments.page2.json`, ...)
//! - `review_comments.json` (or `review_comments.page1.json`, ...)
//! - `check_runs.json` (or `check_runs.page1.json`, ...)

use std::fs;
use std::path::Path;

use plugin_api::PluginError;
use review_kernel::GitHubPrFixture;
use review_kernel::github::{
    parse_check_runs_json, parse_issue_comments_json, parse_pull_request_json,
    parse_review_comments_json,
};

/// Reads the recorded GitHub PR files in `dir` into an inert fixture.
pub fn load(dir: &Path) -> Result<GitHubPrFixture, String> {
    if !dir.is_dir() {
        return Err(format!(
            "`--github-fixture`: {} is not a directory",
            dir.display()
        ));
    }
    let pull_request = read_file(dir, "pull_request.json", parse_pull_request_json)?;
    Ok(GitHubPrFixture::new(pull_request)
        .with_issue_comment_pages(read_pages(
            dir,
            "issue_comments",
            parse_issue_comments_json,
        )?)
        .with_review_comment_pages(read_pages(
            dir,
            "review_comments",
            parse_review_comments_json,
        )?)
        .with_check_run_pages(read_pages(dir, "check_runs", parse_check_runs_json)?))
}

fn read_file<T>(
    dir: &Path,
    name: &str,
    parse: fn(&str) -> Result<T, PluginError>,
) -> Result<T, String> {
    let path = dir.join(name);
    let text = fs::read_to_string(&path)
        .map_err(|_| format!("GitHub fixture file `{name}` could not be read"))?;
    parse(&text).map_err(|error| format!("GitHub fixture file `{name}`: {error}"))
}

fn read_pages<T>(
    dir: &Path,
    stem: &str,
    parse: fn(&str) -> Result<Vec<T>, PluginError>,
) -> Result<Vec<Vec<T>>, String> {
    let first_paged = dir.join(format!("{stem}.page1.json"));
    if first_paged.is_file() {
        let mut pages = Vec::new();
        let mut page = 1u32;
        loop {
            let name = format!("{stem}.page{page}.json");
            if !dir.join(&name).is_file() {
                break;
            }
            pages.push(read_file(dir, &name, parse)?);
            page += 1;
        }
        return Ok(pages);
    }

    let single = format!("{stem}.json");
    if dir.join(&single).is_file() {
        return Ok(vec![read_file(dir, &single, parse)?]);
    }
    Ok(Vec::new())
}
