//! The `github-pr` Tool: reads pull request metadata, body, issue comments, inline review
//! comments, and check runs through the kernel's origin-bound GET-only
//! [`plugin_api::GitHubPrReader`] handle. It never sees a token value and never writes to GitHub.

use plugin_api::{
    API_VERSION, BoxFuture, Effect, MAX_GITHUB_PAGES, Manifest, Plugin, PluginError, Tool,
    ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "github-pr";
pub const EFFECTS: &[Effect] = &[];

pub const DEFAULT_MAX_PAGES: u32 = MAX_GITHUB_PAGES;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitHubPrArgs {
    section: Option<String>,
    max_pages: Option<u32>,
}

/// Reads PR metadata, body, comments, and check runs via [`ToolCtx::github_pr`].
pub struct GitHubPrTool {
    manifest: Manifest,
}

impl GitHubPrTool {
    pub fn new() -> Self {
        GitHubPrTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for GitHubPrTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for GitHubPrTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for GitHubPrTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            "Read pull request metadata, body, comments, and check runs.",
            r#"{"type":"object","properties":{"section":{"type":"string","enum":["summary","issue-comments","review-comments","checks"],"description":"Section of PR data to inspect"},"max_pages":{"type":"integer","minimum":1,"maximum":5,"description":"Maximum pages to fetch for list sections"}},"additionalProperties":false}"#,
        )
    }

    fn call<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
        Box::pin(async move { Ok(run(ctx, &call.arguments)) })
    }
}

#[derive(Clone, Copy)]
enum Section {
    All,
    PullRequest,
    IssueComments,
    ReviewComments,
    CheckRuns,
}

fn parse_section(raw: Option<&str>) -> Result<Section, String> {
    match raw.unwrap_or("all") {
        "all" => Ok(Section::All),
        "summary" | "pr" | "body" => Ok(Section::PullRequest),
        "issue-comments" | "comments" | "issue_comments" => Ok(Section::IssueComments),
        "review-comments" | "review_comments" => Ok(Section::ReviewComments),
        "checks" | "check_runs" => Ok(Section::CheckRuns),
        other => Err(format!(
            "unknown `section` `{other}`; expected one of: all, summary, pr, body, issue-comments, comments, issue_comments, review-comments, review_comments, checks, check_runs"
        )),
    }
}

fn run(ctx: &ToolCtx, raw_args: &str) -> ToolOutput {
    let Some(gh) = ctx.github_pr() else {
        return ToolOutput::error(
            "no GitHub pull request handle is available for this review; pass --pr and --github-repo",
        );
    };
    let args: GitHubPrArgs = if raw_args.trim().is_empty() {
        GitHubPrArgs {
            section: None,
            max_pages: None,
        }
    } else {
        match serde_json::from_str(raw_args) {
            Ok(args) => args,
            Err(err) => {
                return ToolOutput::error(format!("invalid arguments for `github-pr`: {err}"));
            }
        }
    };
    let section = match parse_section(args.section.as_deref()) {
        Ok(s) => s,
        Err(msg) => return ToolOutput::error(msg),
    };
    let max_pages = args.max_pages.unwrap_or(DEFAULT_MAX_PAGES);
    if max_pages == 0 || max_pages > MAX_GITHUB_PAGES {
        return ToolOutput::error(format!(
            "`max_pages` must be between 1 and {MAX_GITHUB_PAGES}"
        ));
    }

    let mut sections: Vec<String> = Vec::new();

    if matches!(section, Section::All | Section::PullRequest) {
        match gh.pull_request() {
            Ok(pr) => {
                let labels = if pr.labels.is_empty() {
                    "(none)".to_string()
                } else {
                    pr.labels.join(", ")
                };
                let body = if pr.body.trim().is_empty() {
                    "(empty)".to_string()
                } else {
                    pr.body
                };
                sections.push(format!(
                    "## Pull request #{}: {}\nstate: {} (draft: {})\nauthor: @{}\nrefs: {} -> {} (head {})\nlabels: {}\n\n{}",
                    pr.number, pr.title, pr.state, pr.draft, pr.author, pr.head_ref, pr.base_ref, pr.head_sha, labels, body
                ));
            }
            Err(err) => return ToolOutput::error(format!("cannot read pull request: {err}")),
        }
    }

    if matches!(section, Section::All | Section::IssueComments) {
        match gh.issue_comments(max_pages) {
            Ok(list) => {
                let mut block = String::from("## Issue comments");
                if list.items.is_empty() {
                    block.push_str("\n(none)");
                } else {
                    for c in &list.items {
                        block.push_str(&format!(
                            "\n- #{} @{} ({}):\n{}",
                            c.id, c.author, c.created_at, c.body
                        ));
                    }
                }
                if list.truncated {
                    block.push_str("\n[issue comments truncated at pagination cap]");
                }
                sections.push(block);
            }
            Err(err) => return ToolOutput::error(format!("cannot read issue comments: {err}")),
        }
    }

    if matches!(section, Section::All | Section::ReviewComments) {
        match gh.review_comments(max_pages) {
            Ok(list) => {
                let mut block = String::from("## Review comments");
                if list.items.is_empty() {
                    block.push_str("\n(none)");
                } else {
                    for c in &list.items {
                        let loc = match c.line {
                            Some(line) => format!("{}:{line}", c.path),
                            None => c.path.clone(),
                        };
                        block.push_str(&format!(
                            "\n- #{} @{} {} ({}):\n{}",
                            c.id, c.author, loc, c.created_at, c.body
                        ));
                    }
                }
                if list.truncated {
                    block.push_str("\n[review comments truncated at pagination cap]");
                }
                sections.push(block);
            }
            Err(err) => return ToolOutput::error(format!("cannot read review comments: {err}")),
        }
    }

    if matches!(section, Section::All | Section::CheckRuns) {
        match gh.check_runs(max_pages) {
            Ok(checks) => {
                // The live PR head above can be newer than the commit these checks ran on.
                let mut block = format!("## Check runs on commit {}", checks.commit);
                let list = checks.runs;
                if list.items.is_empty() {
                    block.push_str("\n(none)");
                } else {
                    for check in &list.items {
                        let conclusion = check.conclusion.as_deref().unwrap_or("pending");
                        block.push_str(&format!(
                            "\n- {} (status={}, conclusion={})",
                            check.name, check.status, conclusion
                        ));
                        if let Some(title) = check.title.as_deref().filter(|s| !s.is_empty()) {
                            block.push_str(&format!(": {title}"));
                        }
                        if let Some(summary) = check.summary.as_deref().filter(|s| !s.is_empty()) {
                            block.push_str(&format!(" - {summary}"));
                        }
                    }
                }
                if list.truncated {
                    block.push_str("\n[check runs truncated at pagination cap]");
                }
                sections.push(block);
            }
            Err(err) => return ToolOutput::error(format!("cannot read check runs: {err}")),
        }
    }

    ToolOutput::ok(sections.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use plugin_api::{
        CheckRuns, GitHubPrReader, PagedList, PrCheckRun, PrIssueComment, PrReviewComment,
        PullRequestInfo, ToolStatus,
    };

    use super::*;

    const PR_JSON: &str = include_str!("../tests/fixtures/pull_request.json");
    const ISSUE_COMMENTS_JSON: &str = include_str!("../tests/fixtures/issue_comments.json");
    const REVIEW_COMMENTS_JSON: &str = include_str!("../tests/fixtures/review_comments.json");
    const CHECK_RUNS_JSON: &str = include_str!("../tests/fixtures/check_runs.json");

    struct FixtureReader {
        truncated_comments: bool,
    }

    impl GitHubPrReader for FixtureReader {
        fn pull_request(&self) -> Result<PullRequestInfo, PluginError> {
            let v: serde_json::Value = serde_json::from_str(PR_JSON).unwrap();
            let labels = v["labels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["name"].as_str().unwrap().to_string())
                .collect();
            Ok(PullRequestInfo::new(
                v["number"].as_u64().unwrap(),
                v["title"].as_str().unwrap(),
                v["body"].as_str().unwrap(),
                v["state"].as_str().unwrap(),
                v["draft"].as_bool().unwrap(),
                v["user"]["login"].as_str().unwrap(),
                v["base"]["ref"].as_str().unwrap(),
                v["head"]["ref"].as_str().unwrap(),
                v["head"]["sha"].as_str().unwrap(),
                labels,
            ))
        }

        fn issue_comments(
            &self,
            _max_pages: u32,
        ) -> Result<PagedList<PrIssueComment>, PluginError> {
            let arr: Vec<serde_json::Value> = serde_json::from_str(ISSUE_COMMENTS_JSON).unwrap();
            let items = arr
                .into_iter()
                .map(|c| {
                    PrIssueComment::new(
                        c["id"].as_u64().unwrap(),
                        c["user"]["login"].as_str().unwrap(),
                        c["created_at"].as_str().unwrap(),
                        c["body"].as_str().unwrap(),
                    )
                })
                .collect();
            Ok(PagedList::new(items, self.truncated_comments))
        }

        fn review_comments(
            &self,
            _max_pages: u32,
        ) -> Result<PagedList<PrReviewComment>, PluginError> {
            let arr: Vec<serde_json::Value> = serde_json::from_str(REVIEW_COMMENTS_JSON).unwrap();
            let items = arr
                .into_iter()
                .map(|c| {
                    PrReviewComment::new(
                        c["id"].as_u64().unwrap(),
                        c["user"]["login"].as_str().unwrap(),
                        c["path"].as_str().unwrap(),
                        c["line"].as_u64(),
                        c["created_at"].as_str().unwrap(),
                        c["body"].as_str().unwrap(),
                    )
                })
                .collect();
            Ok(PagedList::new(items, false))
        }

        fn check_runs(&self, _max_pages: u32) -> Result<CheckRuns, PluginError> {
            let v: serde_json::Value = serde_json::from_str(CHECK_RUNS_JSON).unwrap();
            let items = v["check_runs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    PrCheckRun::new(
                        r["id"].as_u64().unwrap(),
                        r["name"].as_str().unwrap(),
                        r["status"].as_str().unwrap(),
                        r["conclusion"].as_str().map(str::to_string),
                        r["output"]["title"].as_str().map(str::to_string),
                        r["output"]["summary"].as_str().map(str::to_string),
                    )
                })
                .collect();
            Ok(CheckRuns::new(CHECKED_COMMIT, PagedList::new(items, false)))
        }
    }

    /// A commit that differs from the PR head in the fixture, as when the PR moved on.
    const CHECKED_COMMIT: &str = "1111111111111111111111111111111111111111";

    #[test]
    fn reads_recorded_fixtures_reports_truncation_and_exposes_no_token() {
        let ctx = ToolCtx::new(16_384).with_github_pr(Arc::new(FixtureReader {
            truncated_comments: true,
        }));
        let ctx_debug = format!("{ctx:?}");
        assert!(!ctx_debug.contains("token"), "{ctx_debug}");
        assert!(!ctx_debug.contains("ghp_"), "{ctx_debug}");

        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Ok);
        assert!(out.text.contains("Pull request #63:"), "{}", out.text);
        assert!(
            out.text
                .contains("Adds diff, history, and PR context tools."),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("Please confirm symlink handling."),
            "{}",
            out.text
        );
        assert!(out.text.contains("src/git.rs:42"), "{}", out.text);
        assert!(
            out.text
                .contains("harness (status=completed, conclusion=success)"),
            "{}",
            out.text
        );
        assert!(
            out.text
                .contains("[issue comments truncated at pagination cap]"),
            "{}",
            out.text
        );
    }

    #[test]
    fn names_the_checked_commit_when_the_pr_head_has_moved() {
        let ctx = ToolCtx::new(16_384).with_github_pr(Arc::new(FixtureReader {
            truncated_comments: false,
        }));
        let api_head = FixtureReader {
            truncated_comments: false,
        }
        .pull_request()
        .unwrap()
        .head_sha;
        assert_ne!(api_head, CHECKED_COMMIT);

        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Ok);
        assert!(
            out.text.contains(&format!("(head {api_head})")),
            "{}",
            out.text
        );
        assert!(
            out.text
                .contains(&format!("## Check runs on commit {CHECKED_COMMIT}")),
            "{}",
            out.text
        );
    }

    #[test]
    fn accepts_every_advertised_section_and_existing_aliases() {
        let ctx = ToolCtx::new(16_384).with_github_pr(Arc::new(FixtureReader {
            truncated_comments: false,
        }));
        let definition: serde_json::Value =
            serde_json::from_str(&GitHubPrTool::new().definition().parameters).unwrap();
        let advertised: Vec<&str> = definition["properties"]["section"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(
            advertised,
            vec!["summary", "issue-comments", "review-comments", "checks"]
        );
        let all_headings = [
            "## Pull request #63:",
            "## Issue comments",
            "## Review comments",
            "## Check runs on commit",
        ];
        let cases: [(&str, &str, &[&str], &str); 11] = [
            (
                "summary",
                all_headings[0],
                &all_headings[1..],
                "Adds diff, history, and PR context tools.",
            ),
            (
                "pr",
                all_headings[0],
                &all_headings[1..],
                "Adds diff, history, and PR context tools.",
            ),
            (
                "body",
                all_headings[0],
                &all_headings[1..],
                "Adds diff, history, and PR context tools.",
            ),
            (
                "issue-comments",
                all_headings[1],
                &[all_headings[0], all_headings[2], all_headings[3]],
                "Please confirm symlink handling.",
            ),
            (
                "comments",
                all_headings[1],
                &[all_headings[0], all_headings[2], all_headings[3]],
                "Please confirm symlink handling.",
            ),
            (
                "issue_comments",
                all_headings[1],
                &[all_headings[0], all_headings[2], all_headings[3]],
                "Please confirm symlink handling.",
            ),
            (
                "review-comments",
                all_headings[2],
                &[all_headings[0], all_headings[1], all_headings[3]],
                "src/git.rs:42",
            ),
            (
                "review_comments",
                all_headings[2],
                &[all_headings[0], all_headings[1], all_headings[3]],
                "src/git.rs:42",
            ),
            (
                "checks",
                all_headings[3],
                &[all_headings[0], all_headings[1], all_headings[2]],
                "harness (status=completed, conclusion=success)",
            ),
            (
                "check_runs",
                all_headings[3],
                &[all_headings[0], all_headings[1], all_headings[2]],
                "harness (status=completed, conclusion=success)",
            ),
            (
                "all",
                all_headings[0],
                &[],
                "Please confirm symlink handling.",
            ),
        ];
        for (section, expected, absent, unique) in cases {
            let out = run(&ctx, &format!(r#"{{"section":"{section}"}}"#));
            assert_eq!(out.status, ToolStatus::Ok, "{section}: {}", out.text);
            assert!(
                out.text.contains(expected),
                "{section} should contain `{expected}`: {}",
                out.text
            );
            assert!(
                out.text.contains(unique),
                "{section} should contain its unique content `{unique}`: {}",
                out.text
            );
            for heading in absent {
                assert!(
                    !out.text.contains(heading),
                    "{section} must not include `{heading}`: {}",
                    out.text
                );
            }
        }
        let all = run(&ctx, r#"{"section":"all"}"#);
        for heading in all_headings {
            assert!(
                all.text.contains(heading),
                "all should contain `{heading}`: {}",
                all.text
            );
        }
    }

    #[test]
    fn returns_clean_error_without_pr_handle_and_rejects_bad_args() {
        let missing = run(&ToolCtx::new(16_384), "{}");
        assert_eq!(missing.status, ToolStatus::Error);
        assert!(missing.text.contains("--pr"), "{}", missing.text);

        let ctx = ToolCtx::new(16_384).with_github_pr(Arc::new(FixtureReader {
            truncated_comments: false,
        }));
        for bad in [
            r#"{"section":"mutations"}"#,
            r#"{"max_pages":0}"#,
            r#"{"max_pages":6}"#,
            r#"{"unknown":true}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
    }
}
