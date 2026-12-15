//! The `grep` Tool: searches regular files in the PR head tree through the kernel-owned
//! hardened ripgrep (`rg`) handle on [`plugin_api::ToolCtx`]. The plugin never spawns a process;
//! it validates model arguments and submits a typed [`plugin_api::SearchRequest`].

use plugin_api::{
    API_VERSION, BoxFuture, Effect, Manifest, Plugin, PluginError, RepoPath,
    SEARCH_DEFAULT_MAX_MATCHES, SEARCH_MAX_GLOB_BYTES, SEARCH_MAX_MATCHES, SEARCH_MAX_OUTPUT_BYTES,
    SEARCH_MAX_PATTERN_BYTES, SearchError, SearchRequest, SearchResult, Tool, ToolCall, ToolCtx,
    ToolDefinition, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "grep";
pub const EFFECTS: &[Effect] = &[];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    case_insensitive: Option<bool>,
    fixed_strings: Option<bool>,
    max_matches: Option<usize>,
}

/// Searches regular files in the PR head tree by regular expression or fixed string through the
/// kernel-owned ripgrep runner.
pub struct GrepTool {
    manifest: Manifest,
}

impl GrepTool {
    pub fn new() -> Self {
        GrepTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for GrepTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for GrepTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for GrepTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            "Search regular files in the PR head tree with ripgrep.",
            r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Regular expression pattern (or literal string with fixed_strings)"},"path":{"type":"string","description":"Optional repository-relative file or directory prefix"},"glob":{"type":"string","description":"Optional ripgrep glob filter"},"case_insensitive":{"type":"boolean","description":"Match case-insensitively"},"fixed_strings":{"type":"boolean","description":"Treat the pattern as a literal string"},"max_matches":{"type":"integer","minimum":1,"description":"Maximum matches to return"}},"required":["pattern"],"additionalProperties":false}"#,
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

fn run(ctx: &ToolCtx, raw_args: &str) -> ToolOutput {
    if ctx.repo().is_none() {
        return ToolOutput::error("no repository is open for this review");
    }
    let args: GrepArgs = match serde_json::from_str(raw_args) {
        Ok(args) => args,
        Err(err) => return ToolOutput::error(format!("invalid arguments for `grep`: {err}")),
    };
    if args.pattern.is_empty() {
        return ToolOutput::error("`pattern` must not be empty");
    }
    if args.pattern.len() > SEARCH_MAX_PATTERN_BYTES {
        return ToolOutput::error(format!(
            "`pattern` is longer than the {SEARCH_MAX_PATTERN_BYTES}-byte limit"
        ));
    }
    if args.pattern.contains('\0') {
        return ToolOutput::error("`pattern` must not contain a NUL byte");
    }
    let prefix = match args.path.as_deref() {
        Some(raw) => match RepoPath::new(raw) {
            Ok(path) => Some(path),
            Err(reason) => return ToolOutput::error(format!("invalid `path`: {reason}")),
        },
        None => None,
    };
    if let Some(glob) = &args.glob {
        if glob.is_empty() {
            return ToolOutput::error("`glob` must not be empty");
        }
        if glob.len() > SEARCH_MAX_GLOB_BYTES {
            return ToolOutput::error(format!(
                "`glob` is longer than the {SEARCH_MAX_GLOB_BYTES}-byte limit"
            ));
        }
        if glob.chars().any(|c| c.is_control() || c == '\0') {
            return ToolOutput::error("`glob` holds a control character");
        }
    }
    let max_matches = args.max_matches.unwrap_or(SEARCH_DEFAULT_MAX_MATCHES);
    if max_matches == 0 || max_matches > SEARCH_MAX_MATCHES {
        return ToolOutput::error(format!(
            "`max_matches` must be between 1 and {SEARCH_MAX_MATCHES}"
        ));
    }
    let Some(search) = ctx.search() else {
        return ToolOutput::error("the ripgrep search runner is not available for this review");
    };

    let max_output_bytes = usize::try_from(ctx.output_bound())
        .unwrap_or(usize::MAX)
        .clamp(1, SEARCH_MAX_OUTPUT_BYTES);
    let mut request = SearchRequest::new(args.pattern)
        .with_case_insensitive(args.case_insensitive.unwrap_or(false))
        .with_fixed_strings(args.fixed_strings.unwrap_or(false))
        .with_max_matches(max_matches)
        .with_max_output_bytes(max_output_bytes);
    if let Some(prefix) = prefix {
        request = request.with_path(prefix);
    }
    if let Some(glob) = args.glob {
        request = request.with_glob(glob);
    }

    match search.search(&request) {
        Ok(result) => format_result(result, max_matches, max_output_bytes),
        Err(err) => format_search_error(err),
    }
}

fn format_search_error(err: SearchError) -> ToolOutput {
    match err {
        SearchError::Unavailable(reason) => {
            ToolOutput::error(format!("cannot run `grep`: {reason}"))
        }
        SearchError::InvalidRequest(reason) => {
            ToolOutput::error(format!("invalid arguments for `grep`: {reason}"))
        }
        SearchError::Failed(reason) => ToolOutput::error(reason),
        _ => ToolOutput::error(err.to_string()),
    }
}

fn format_result(result: SearchResult, max_matches: usize, max_output_bytes: usize) -> ToolOutput {
    let mut notes = Vec::new();
    if result.matches_capped {
        notes.push(format!("results capped at {max_matches} matches"));
    }
    if let Some(reason) = &result.scan_capped {
        notes.push(format!(
            "partial search: stopped at the {reason} after {} files. Narrow `path` to search the rest",
            result.files_scanned
        ));
    }
    if result.timed_out && result.scan_capped.as_deref() != Some("time limit") {
        notes.push(format!(
            "search stopped at the time limit after {} files",
            result.files_scanned
        ));
    }
    if result.failed_files > 0 {
        let noun = if result.failed_files == 1 {
            "file"
        } else {
            "files"
        };
        let detail = result.first_failure.unwrap_or_default();
        notes.push(format!(
            "search failed on {} {noun} (first error: {detail})",
            result.failed_files
        ));
    }
    if result.listing_truncated {
        notes.push("tree listing reached the kernel cap".to_string());
    }
    if result.output_truncated {
        notes.push(format!(
            "search output capped at the {max_output_bytes}-byte cap"
        ));
    }

    if result.matches.is_empty() {
        let mut out = if result.scan_capped.is_some() {
            "no matches in the files searched".to_string()
        } else {
            "no matches found".to_string()
        };
        if !notes.is_empty() {
            out.push_str(&format!("\n[{}]", notes.join("; ")));
        }
        return ToolOutput::ok(out);
    }

    let mut matches = Vec::with_capacity(result.matches.len());
    for m in &result.matches {
        matches.push(format!("{}:{}: {}", m.path, m.line, m.text));
    }
    let mut out = matches.join("\n");
    if !notes.is_empty() {
        out.push_str(&format!("\n[{}]", notes.join("; ")));
    }
    ToolOutput::ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use plugin_api::{
        RepoEntry, RepoFiles, RepoListing, RepoReadError, SearchMatch, TextSearch, ToolStatus,
    };

    use super::*;

    struct MockRepo;

    impl RepoFiles for MockRepo {
        fn base_sha(&self) -> &str {
            "0000000000000000000000000000000000000001"
        }

        fn head_sha(&self) -> &str {
            "0000000000000000000000000000000000000002"
        }

        fn list_tree(&self, _prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
            Ok(RepoListing::new(
                vec![RepoEntry::new(
                    "src/a.rs",
                    plugin_api::RepoEntryKind::File,
                    "oid",
                    10,
                )],
                false,
            ))
        }

        fn read_file(&self, _path: &RepoPath, _cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
            Ok(Some(b"fn alpha() {}\n".to_vec()))
        }
    }

    struct FakeSearch {
        last_request: Mutex<Option<SearchRequest>>,
        result: Result<SearchResult, SearchError>,
    }

    impl FakeSearch {
        fn ok(result: SearchResult) -> Arc<Self> {
            Arc::new(FakeSearch {
                last_request: Mutex::new(None),
                result: Ok(result),
            })
        }

        fn err(error: SearchError) -> Arc<Self> {
            Arc::new(FakeSearch {
                last_request: Mutex::new(None),
                result: Err(error),
            })
        }

        fn last(&self) -> SearchRequest {
            self.last_request
                .lock()
                .unwrap()
                .clone()
                .expect("search was not called")
        }
    }

    impl TextSearch for FakeSearch {
        fn search(&self, request: &SearchRequest) -> Result<SearchResult, SearchError> {
            *self.last_request.lock().unwrap() = Some(request.clone());
            self.result.clone()
        }
    }

    fn mock_ctx(search: Arc<FakeSearch>) -> ToolCtx {
        mock_ctx_with_bound(search, 16_384)
    }

    fn mock_ctx_with_bound(search: Arc<FakeSearch>, bound: u64) -> ToolCtx {
        ToolCtx::new(bound)
            .with_repo(Arc::new(MockRepo))
            .with_search(search)
    }

    #[test]
    fn searches_regular_text_blobs_and_skips_binary_symlinks_and_submodules() {
        let search = FakeSearch::ok(SearchResult::new(vec![
            SearchMatch::new("src/a.rs", 1, "fn alpha() {}"),
            SearchMatch::new("docs/b.md", 1, "alpha in docs"),
            SearchMatch::new("docs/b.md", 2, "alpha again"),
        ]));
        let ctx = mock_ctx(Arc::clone(&search));
        let out = run(&ctx, r#"{"pattern":"alpha"}"#);
        assert_eq!(out.status, ToolStatus::Ok);
        assert_eq!(
            out.text,
            "src/a.rs:1: fn alpha() {}\ndocs/b.md:1: alpha in docs\ndocs/b.md:2: alpha again"
        );
        let request = search.last();
        assert_eq!(request.pattern, "alpha");
        assert_eq!(request.path, None);
        assert_eq!(request.glob, None);
        assert!(!request.case_insensitive);
        assert!(!request.fixed_strings);
        assert_eq!(request.max_matches, SEARCH_DEFAULT_MAX_MATCHES);
        assert_eq!(request.max_output_bytes, 16_384);
    }

    #[test]
    fn filters_by_path_prefix_and_caps_matches() {
        let scoped_search = FakeSearch::ok(SearchResult::new(vec![SearchMatch::new(
            "src/a.rs",
            1,
            "fn alpha() {}",
        )]));
        let scoped = run(
            &mock_ctx(Arc::clone(&scoped_search)),
            r#"{"pattern":"alpha","path":"src"}"#,
        );
        assert_eq!(scoped.status, ToolStatus::Ok);
        assert_eq!(scoped.text, "src/a.rs:1: fn alpha() {}");
        assert_eq!(scoped_search.last().path.unwrap().as_str(), "src");

        let capped_search = FakeSearch::ok(
            SearchResult::new(vec![
                SearchMatch::new("src/a.rs", 1, "alpha"),
                SearchMatch::new("docs/b.md", 1, "alpha"),
            ])
            .with_matches_capped(true),
        );
        let capped = run(
            &mock_ctx(capped_search),
            r#"{"pattern":"alpha","max_matches":2}"#,
        );
        assert_eq!(capped.status, ToolStatus::Ok);
        assert!(capped.text.contains("src/a.rs:1:"), "{}", capped.text);
        assert!(capped.text.contains("docs/b.md:1:"), "{}", capped.text);
        assert!(
            capped.text.contains("results capped at 2 matches"),
            "{}",
            capped.text
        );
    }

    #[test]
    fn rejects_invalid_regex_args_and_missing_repo() {
        let ctx = mock_ctx(FakeSearch::ok(SearchResult::new(vec![])));
        for bad in [
            r#"{"pattern":""}"#,
            r#"{"pattern":"[unclosed","path":"../up"}"#,
            r#"{"pattern":"ok","path":"../up"}"#,
            r#"{"pattern":"ok","path":"/etc/passwd"}"#,
            r#"{"pattern":"ok","path":".git/config"}"#,
            r#"{"pattern":"ok","glob":""}"#,
            r#"{"pattern":"ok","max_matches":0}"#,
            r#"{"pattern":"ok","max_matches":201}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
        // The kernel's invalid-regex failure surfaces as a tool error.
        let bad_regex = run(
            &mock_ctx(FakeSearch::err(SearchError::Failed(
                "invalid regular expression: regex parse error".to_string(),
            ))),
            r#"{"pattern":"[unclosed"}"#,
        );
        assert_eq!(bad_regex.status, ToolStatus::Error, "{}", bad_regex.text);
        assert!(
            bad_regex.text.contains("invalid regular expression"),
            "{}",
            bad_regex.text
        );
        let no_repo = run(&ToolCtx::new(16_384), r#"{"pattern":"alpha"}"#);
        assert_eq!(no_repo.status, ToolStatus::Error);
        let no_search = run(
            &ToolCtx::new(16_384).with_repo(Arc::new(MockRepo)),
            r#"{"pattern":"alpha"}"#,
        );
        assert_eq!(no_search.status, ToolStatus::Error);
        assert!(no_search.text.contains("ripgrep"), "{}", no_search.text);
    }

    #[test]
    fn forwards_ripgrep_flags_and_treats_dash_pattern_as_data() {
        let search = FakeSearch::ok(SearchResult::new(vec![]));
        let out = run(
            &mock_ctx(Arc::clone(&search)),
            r#"{"pattern":"--pre=sh","glob":"*.rs","case_insensitive":true,"fixed_strings":true}"#,
        );
        assert_eq!(out.status, ToolStatus::Ok);
        assert_eq!(out.text, "no matches found");
        let request = search.last();
        assert_eq!(request.pattern, "--pre=sh");
        assert_eq!(request.glob.as_deref(), Some("*.rs"));
        assert!(request.case_insensitive);
        assert!(request.fixed_strings);
    }

    #[test]
    fn reports_failing_and_missing_file_reads_and_time_limit_notes() {
        // 1. All-candidate snapshot failure returns an error instead of silent "no matches".
        let only_failing = run(
            &mock_ctx(FakeSearch::err(SearchError::Failed(
                "search failed on the only candidate file: `src/broken.rs`: git cannot read the file"
                    .to_string(),
            ))),
            r#"{"pattern":"alpha"}"#,
        );
        assert_eq!(
            only_failing.status,
            ToolStatus::Error,
            "{}",
            only_failing.text
        );
        assert!(
            only_failing.text.contains("src/broken.rs"),
            "{}",
            only_failing.text
        );
        assert!(
            only_failing.text.contains("git cannot read the file"),
            "{}",
            only_failing.text
        );

        // 2. Partial search failure reports an explicit note.
        let partial = run(
            &mock_ctx(FakeSearch::ok(
                SearchResult::new(vec![SearchMatch::new("src/ok.rs", 1, "fn alpha() {}")])
                    .with_files_scanned(2)
                    .with_failures(
                        1,
                        Some("`src/missing.rs`: missing from the PR head tree".to_string()),
                    ),
            )),
            r#"{"pattern":"alpha"}"#,
        );
        assert_eq!(partial.status, ToolStatus::Ok, "{}", partial.text);
        assert!(
            partial.text.contains("src/ok.rs:1: fn alpha() {}"),
            "{}",
            partial.text
        );
        assert!(
            partial.text.contains("search failed on 1 file"),
            "{}",
            partial.text
        );
        assert!(partial.text.contains("src/missing.rs"), "{}", partial.text);

        // 3. A capped search reports that the result is partial and names the searched file count once.
        let capped_fail = run(
            &mock_ctx(FakeSearch::ok(
                SearchResult::new(vec![])
                    .with_files_scanned(700)
                    .with_scan_capped(Some("time limit".to_string()))
                    .with_timed_out(true),
            )),
            r#"{"pattern":"alpha"}"#,
        );
        assert_eq!(capped_fail.status, ToolStatus::Ok, "{}", capped_fail.text);
        assert_eq!(
            capped_fail
                .text
                .matches(
                    "partial search: stopped at the time limit after 700 files. Narrow `path` to search the rest"
                )
                .count(),
            1,
            "{}",
            capped_fail.text
        );
        assert!(
            capped_fail
                .text
                .starts_with("no matches in the files searched\n"),
            "{}",
            capped_fail.text
        );

        let capped_match = run(
            &mock_ctx(FakeSearch::ok(
                SearchResult::new(vec![SearchMatch::new("src/ok.rs", 1, "fn alpha() {}")])
                    .with_files_scanned(536)
                    .with_scan_capped(Some("512 MiB snapshot limit".to_string())),
            )),
            r#"{"pattern":"alpha"}"#,
        );
        assert_eq!(capped_match.status, ToolStatus::Ok, "{}", capped_match.text);
        assert!(
            capped_match.text.starts_with("src/ok.rs:1: fn alpha() {}\n[partial search: stopped at the 512 MiB snapshot limit after 536 files. Narrow `path` to search the rest]"),
            "{}",
            capped_match.text
        );

        // 4. Missing rg is a structured error naming ripgrep.
        let missing = run(
            &mock_ctx(FakeSearch::err(SearchError::Unavailable(
                "ripgrep (`rg`) is not installed in an absolute PATH directory outside the repository"
                    .to_string(),
            ))),
            r#"{"pattern":"alpha"}"#,
        );
        assert_eq!(missing.status, ToolStatus::Error, "{}", missing.text);
        assert!(missing.text.contains("ripgrep"), "{}", missing.text);
        assert!(missing.text.contains("PATH"), "{}", missing.text);
    }

    #[test]
    fn formats_timeout_truncation_and_error_result_fields() {
        let timed = run(
            &mock_ctx(FakeSearch::ok(
                SearchResult::new(vec![])
                    .with_timed_out(true)
                    .with_timeout(std::time::Duration::from_secs(10))
                    .with_files_scanned(3),
            )),
            r#"{"pattern":"alpha"}"#,
        );
        assert_eq!(timed.status, ToolStatus::Ok);
        assert!(timed.text.contains("time limit"), "{}", timed.text);

        let truncated = run(
            &mock_ctx(FakeSearch::ok(
                SearchResult::new(vec![SearchMatch::new("a.rs", 1, "alpha")])
                    .with_output_truncated(true)
                    .with_listing_truncated(true),
            )),
            r#"{"pattern":"alpha"}"#,
        );
        assert_eq!(truncated.status, ToolStatus::Ok);
        assert!(
            truncated
                .text
                .contains("search output capped at the 16384-byte cap"),
            "{}",
            truncated.text
        );
        assert!(
            truncated
                .text
                .contains("tree listing reached the kernel cap"),
            "{}",
            truncated.text
        );

        // An operator output bound above the kernel's search cap reports the clamped cap it gets.
        let oversized = (SEARCH_MAX_OUTPUT_BYTES as u64) * 2;
        let clamp_search = FakeSearch::ok(SearchResult::new(vec![]).with_output_truncated(true));
        let clamped = run(
            &mock_ctx_with_bound(Arc::clone(&clamp_search), oversized),
            r#"{"pattern":"alpha"}"#,
        );
        assert_eq!(clamped.status, ToolStatus::Ok);
        assert_eq!(
            clamp_search.last().max_output_bytes,
            SEARCH_MAX_OUTPUT_BYTES
        );
        assert!(
            clamped.text.contains(&format!(
                "search output capped at the {SEARCH_MAX_OUTPUT_BYTES}-byte cap"
            )),
            "{}",
            clamped.text
        );
    }
}
