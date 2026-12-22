//! The `diff` Tool: returns a unified diff with hunk context between `merge_base(base, head)` and
//! the pinned PR head commit, through the kernel's [`plugin_api::RepoHistory`] handle.

use std::sync::Mutex;

use plugin_api::{
    API_VERSION, BoundedGitOutput, BoxFuture, Effect, MAX_DIFF_CONTEXT_LINES, Manifest, Plugin,
    PluginError, RepoPath, Tool, ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "diff";
pub const EFFECTS: &[Effect] = &[];

pub const DEFAULT_CONTEXT_LINES: u32 = 3;

/// Extra bytes read past the output bound, so a diff longer than the bound still reaches the
/// kernel's cut. Redaction can shrink a cut read below the bound, so a read that stops at this
/// cap ends the page with [`TRUNCATED_NOTICE`] and a next offset.
const READ_HEADROOM_BYTES: u64 = 4096;

/// Largest raw diff read when paging past the initial bound and headroom. A page beyond this cap
/// asks the caller to narrow the diff with `path`.
const MAX_DIFF_READ_BYTES: u64 = 4 * 1024 * 1024;

/// Ends a page whose git read stopped at the cap.
pub const TRUNCATED_NOTICE: &str =
    "diff output truncated at the read cap; later changes are missing";

const DEFAULT_OFFSET: usize = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    path: Option<String>,
    context: Option<u32>,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Cached read for one `(path, context)` pair for the whole run, so paging does not run `git diff`
/// again for every page of the same diff. One tool instance serves one pinned base and head.
#[derive(Default)]
struct DiffCache {
    last: Mutex<Option<CachedDiff>>,
}

struct CachedDiff {
    path: Option<String>,
    context: u32,
    cap: u64,
    output: BoundedGitOutput,
}

impl DiffCache {
    fn get(&self, path: &Option<String>, context: u32) -> Option<CachedDiff> {
        let guard = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .filter(|cached| cached.path == *path && cached.context == context)
            .map(|cached| CachedDiff {
                path: cached.path.clone(),
                context: cached.context,
                cap: cached.cap,
                output: cached.output.clone(),
            })
    }

    fn store(&self, path: Option<String>, context: u32, cap: u64, output: BoundedGitOutput) {
        let mut guard = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(CachedDiff {
            path,
            context,
            cap,
            output,
        });
    }
}

/// Returns unified diffs between the kernel's pinned `merge_base(base, head)` and `head`.
pub struct DiffTool {
    manifest: Manifest,
    cache: DiffCache,
}

impl DiffTool {
    pub fn new() -> Self {
        DiffTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
            cache: DiffCache::default(),
        }
    }
}

impl Default for DiffTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for DiffTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for DiffTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            "Return unified diffs between the PR merge base and head.",
            r#"{"type":"object","properties":{"path":{"type":"string","description":"Optional repository-relative path filter"},"context":{"type":"integer","minimum":0,"maximum":20,"description":"Number of context lines per hunk"},"offset":{"type":"integer","minimum":1,"description":"1-based starting line in the diff"},"limit":{"type":"integer","minimum":1,"description":"Maximum number of diff lines to return; defaults to as many as fit the output bound"}},"additionalProperties":false}"#,
        )
    }

    fn call<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
        Box::pin(async move { Ok(run_with_cache(ctx, &call.arguments, &self.cache)) })
    }
}

fn run_with_cache(ctx: &ToolCtx, raw_args: &str, cache: &DiffCache) -> ToolOutput {
    let Some(history) = ctx.history() else {
        return ToolOutput::error("no repository is open for this review");
    };
    let args: DiffArgs = if raw_args.trim().is_empty() {
        DiffArgs {
            path: None,
            context: None,
            offset: None,
            limit: None,
        }
    } else {
        match serde_json::from_str(raw_args) {
            Ok(args) => args,
            Err(err) => return ToolOutput::error(format!("invalid arguments for `diff`: {err}")),
        }
    };
    let path = match args.path {
        Some(raw) => match RepoPath::new(&raw) {
            Ok(path) => Some(path),
            Err(reason) => return ToolOutput::error(format!("invalid `path`: {reason}")),
        },
        None => None,
    };
    let context = args.context.unwrap_or(DEFAULT_CONTEXT_LINES);
    if context > MAX_DIFF_CONTEXT_LINES {
        return ToolOutput::error(format!(
            "`context` must be between 0 and {MAX_DIFF_CONTEXT_LINES}"
        ));
    }
    let offset = args.offset.unwrap_or(DEFAULT_OFFSET);
    if offset == 0 {
        return ToolOutput::error("`offset` must be at least 1");
    }
    if args.limit == Some(0) {
        return ToolOutput::error("`limit` must be at least 1");
    }
    let limit = args.limit;

    let bound = ctx.output_bound();
    let bound_bytes = usize::try_from(bound).unwrap_or(usize::MAX);
    let initial_cap = bound.saturating_add(READ_HEADROOM_BYTES).max(1);
    let max_cap = MAX_DIFF_READ_BYTES.max(initial_cap);
    let key_path = path.as_ref().map(|path| path.as_str().to_string());
    let (output, read_cap) = match cache.get(&key_path, context) {
        Some(cached)
            if !cached.output.truncated
                || offset <= complete_line_count(&cached.output.text, cached.output.truncated)
                || cached.cap >= max_cap =>
        {
            (cached.output, cached.cap)
        }
        Some(_) => {
            let output = match history.diff(path.as_ref(), context, max_cap) {
                Ok(output) => output,
                Err(err) => return ToolOutput::error(format!("cannot compute diff: {err}")),
            };
            cache.store(key_path.clone(), context, max_cap, output.clone());
            (output, max_cap)
        }
        None => {
            let first = match history.diff(path.as_ref(), context, initial_cap) {
                Ok(output) => output,
                Err(err) => return ToolOutput::error(format!("cannot compute diff: {err}")),
            };
            if first.truncated
                && !first.text.is_empty()
                && offset > complete_line_count(&first.text, first.truncated)
                && initial_cap < max_cap
            {
                let output = match history.diff(path.as_ref(), context, max_cap) {
                    Ok(output) => output,
                    Err(err) => return ToolOutput::error(format!("cannot compute diff: {err}")),
                };
                cache.store(key_path.clone(), context, max_cap, output.clone());
                (output, max_cap)
            } else {
                cache.store(key_path.clone(), context, initial_cap, first.clone());
                (first, initial_cap)
            }
        }
    };

    if output.text.is_empty() {
        if output.truncated {
            return ToolOutput::error(
                "diff output was truncated at the read cap before any change",
            );
        }
        return match path {
            Some(path) => ToolOutput::ok(format!("no diff changes for `{path}`")),
            None => ToolOutput::ok("no diff changes between merge base and PR head"),
        };
    }

    let mut lines: Vec<&str> = output.text.split('\n').collect();
    if output.text.ends_with('\n') {
        lines.pop();
    }
    if output.truncated && !output.text.ends_with('\n') && !lines.is_empty() {
        // The read cap cut a line. Drop that partial line so the next offset resumes a whole line.
        lines.pop();
    }
    if lines.is_empty() {
        return ToolOutput::error(format!(
            "diff output was truncated at the {read_cap}-byte read cap before a complete line"
        ));
    }
    if offset > lines.len() {
        if output.truncated {
            return ToolOutput::error(format!(
                "`offset` {offset} is past the {} diff lines read before the {read_cap}-byte read cap; narrow the diff with `path`",
                lines.len()
            ));
        }
        return ToolOutput::ok(format!(
            "offset {offset} is past end of diff ({} lines)",
            lines.len()
        ));
    }
    if bound_bytes == 0 {
        return ToolOutput::ok("");
    }

    let start = offset - 1;
    let remaining = &lines[start..];
    let max_lines = limit.unwrap_or(usize::MAX).min(remaining.len());
    let mut take = 0usize;
    let mut bytes = 0usize;
    while take < max_lines {
        let line_len = remaining[take].len();
        let extra = if take == 0 {
            line_len
        } else {
            line_len.saturating_add(1)
        };
        if bytes.saturating_add(extra) > bound_bytes {
            break;
        }
        bytes += extra;
        take += 1;
    }
    if take == 0 {
        return cut_line_page(remaining[0], offset, bound_bytes);
    }

    loop {
        let more = take < remaining.len() || (take == remaining.len() && output.truncated);
        let trailer = more.then(|| {
            let first = offset;
            let last = offset + take - 1;
            let next = last + 1;
            if output.truncated {
                format!(
                    "\n[showing lines {first}-{last}; {TRUNCATED_NOTICE}; next offset: {next}]"
                )
            } else {
                format!(
                    "\n[showing lines {first}-{last}; more diff content remains; next offset: {next}]"
                )
            }
        });
        let notes = page_notes(&remaining[..take]);
        let suffix_len = notes.len() + trailer.as_ref().map_or(0, String::len);
        if bytes.saturating_add(suffix_len) <= bound_bytes {
            let mut text = remaining[..take].join("\n");
            text.push_str(&notes);
            if let Some(trailer) = trailer {
                text.push_str(&trailer);
            }
            return ToolOutput::ok(text);
        }
        let last_index = take - 1;
        let line_len = remaining[last_index].len();
        let removed = if last_index == 0 {
            line_len
        } else {
            line_len + 1
        };
        bytes -= removed;
        take -= 1;
        if take == 0 {
            return cut_line_page(remaining[0], offset, bound_bytes);
        }
    }
}

fn page_notes(lines: &[&str]) -> String {
    let has_symlink = lines.iter().any(|line| {
        matches!(
            *line,
            "new file mode 120000"
                | "deleted file mode 120000"
                | "old mode 120000"
                | "new mode 120000"
        )
    });
    let has_submodule = lines.iter().any(|line| {
        matches!(
            *line,
            "new file mode 160000"
                | "deleted file mode 160000"
                | "old mode 160000"
                | "new mode 160000"
        ) || line.starts_with("+Subproject commit ")
            || line.starts_with("-Subproject commit ")
    });
    let mut notes = String::new();
    if has_symlink {
        notes.push_str(
            "\n[note: symbolic link entries show target text only and are never followed]",
        );
    }
    if has_submodule {
        notes.push_str(
            "\n[note: submodule entries show commit pointers only and are never entered]",
        );
    }
    notes
}

fn cut_line_page(line: &str, offset: usize, bound_bytes: usize) -> ToolOutput {
    let next = offset + 1;
    let markers = [
        format!(
            "[showing lines {offset}-{offset}; line {offset} cut at the {bound_bytes}-byte output bound; next offset: {next}]"
        ),
        format!("[line {offset} cut at the {bound_bytes}-byte output bound; next offset: {next}]"),
        format!("[next offset: {next}]"),
    ];
    let notes = page_notes(&[line]);
    for include_notes in [true, false] {
        let notes_part = if include_notes { notes.as_str() } else { "" };
        for marker in &markers {
            let suffix = if notes_part.is_empty() {
                format!("\n{marker}")
            } else {
                format!("{notes_part}\n{marker}")
            };
            if suffix.len() > bound_bytes {
                continue;
            }
            let max_prefix = bound_bytes - suffix.len();
            let end = floor_char_boundary(line, max_prefix);
            let mut text = String::with_capacity(end + suffix.len());
            text.push_str(&line[..end]);
            text.push_str(&suffix);
            return ToolOutput::ok(text).with_cuts((end < line.len()).then_some(end));
        }
    }
    let marker = &markers[2];
    let end = floor_char_boundary(marker, bound_bytes);
    ToolOutput::ok(&marker[..end])
}

fn floor_char_boundary(text: &str, max: usize) -> usize {
    let mut end = max.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn complete_line_count(text: &str, truncated: bool) -> usize {
    if text.is_empty() {
        return 0;
    }
    let count = text.split('\n').count() - usize::from(text.ends_with('\n'));
    if truncated && !text.ends_with('\n') && count > 0 {
        count - 1
    } else {
        count
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use plugin_api::{BoundedGitOutput, RepoHistory, RepoReadError, ToolStatus};

    use super::*;

    fn run(ctx: &ToolCtx, raw_args: &str) -> ToolOutput {
        run_with_cache(ctx, raw_args, &DiffCache::default())
    }

    struct MockHistory {
        diff_result: Result<BoundedGitOutput, RepoReadError>,
    }

    impl RepoHistory for MockHistory {
        fn base_sha(&self) -> &str {
            "0000000000000000000000000000000000000001"
        }

        fn head_sha(&self) -> &str {
            "0000000000000000000000000000000000000002"
        }

        fn merge_base(&self) -> Result<String, RepoReadError> {
            Ok(self.base_sha().to_string())
        }

        fn diff_numstat(&self, _cap: u64) -> Result<BoundedGitOutput, RepoReadError> {
            Ok(BoundedGitOutput::new("", false))
        }

        fn diff(
            &self,
            _path: Option<&RepoPath>,
            _context_lines: u32,
            _cap: u64,
        ) -> Result<BoundedGitOutput, RepoReadError> {
            self.diff_result.clone()
        }

        fn log(
            &self,
            _path: Option<&RepoPath>,
            _max_count: u32,
            _cap: u64,
        ) -> Result<BoundedGitOutput, RepoReadError> {
            Ok(BoundedGitOutput::new("", false))
        }

        fn blame(
            &self,
            _path: &RepoPath,
            _line_range: Option<(u32, u32)>,
            _cap: u64,
        ) -> Result<BoundedGitOutput, RepoReadError> {
            Ok(BoundedGitOutput::new("", false))
        }
    }

    #[test]
    fn returns_unified_diff_and_notes_symlink_and_submodule_markers() {
        let raw = "diff --git a/link.txt b/link.txt\nnew file mode 120000\n--- /dev/null\n+++ b/link.txt\n@@ -0,0 +1 @@\n+target.txt\ndiff --git a/sub b/sub\nnew file mode 160000\n+Subproject commit 1111111111111111111111111111111111111111\n";
        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new(raw, false)),
        }));
        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Ok);
        assert!(
            out.text
                .contains("symbolic link entries show target text only")
        );
        assert!(
            out.text
                .contains("submodule entries show commit pointers only")
        );
    }

    #[test]
    fn a_read_cut_that_fits_the_bound_still_says_it_is_incomplete_and_names_the_next_offset() {
        // Redaction can shrink a cut read below the bound, so the kernel cuts nothing and only
        // the tool can say changes are missing.
        let raw = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+[REDACTED]\n";
        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new(raw, true)),
        }));
        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Ok);
        assert!(out.text.contains(TRUNCATED_NOTICE), "{}", out.text);
        assert!(out.text.ends_with("next offset: 7]"), "{}", out.text);
        assert!(out.text.contains("+[REDACTED]"), "{}", out.text);

        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new("", true)),
        }));
        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Error, "{}", out.text);
    }

    #[test]
    fn paginates_lines_with_offset_and_limit_and_reports_next_offset() {
        let raw = (1..=12)
            .map(|i| format!("line-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new(raw, false)),
        }));

        let first = run(&ctx, r#"{"offset":1,"limit":5}"#);
        assert_eq!(first.status, ToolStatus::Ok);
        assert_eq!(
            first.text,
            "line-01\nline-02\nline-03\nline-04\nline-05\n[showing lines 1-5; more diff content remains; next offset: 6]"
        );

        let second = run(&ctx, r#"{"offset":6,"limit":5}"#);
        assert_eq!(second.status, ToolStatus::Ok);
        assert_eq!(
            second.text,
            "line-06\nline-07\nline-08\nline-09\nline-10\n[showing lines 6-10; more diff content remains; next offset: 11]"
        );

        let last = run(&ctx, r#"{"offset":11,"limit":5}"#);
        assert_eq!(last.status, ToolStatus::Ok);
        assert_eq!(last.text, "line-11\nline-12");

        let past = run(&ctx, r#"{"offset":99}"#);
        assert_eq!(past.status, ToolStatus::Ok);
        assert!(
            past.text.contains("past end of diff (12 lines)"),
            "{}",
            past.text
        );
    }

    #[test]
    fn fits_large_pages_to_the_output_bound_and_advances_offsets() {
        let raw = (1..=200)
            .map(|i| format!("line-{i:03}: {}", "x".repeat(80)))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let ctx = ToolCtx::new(1024).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new(raw, false)),
        }));
        let mut offset = 1usize;
        let mut seen = Vec::new();
        loop {
            let out = run(&ctx, &format!(r#"{{"offset":{offset}}}"#));
            assert_eq!(out.status, ToolStatus::Ok);
            assert!(
                out.text.len() <= 1024,
                "page exceeds bound: {} bytes",
                out.text.len()
            );
            let Some(trailer_start) = out.text.rfind("\n[showing lines ") else {
                let lines: Vec<&str> = out.text.lines().collect();
                seen.push(lines.first().unwrap().to_string());
                seen.push(lines.last().unwrap().to_string());
                break;
            };
            let page = &out.text[..trailer_start];
            let first_line = page.lines().next().unwrap();
            seen.push(first_line.to_string());
            let trailer = &out.text[trailer_start..];
            let next = trailer
                .rsplit("next offset: ")
                .next()
                .unwrap()
                .trim_end_matches(']')
                .parse::<usize>()
                .unwrap();
            assert!(next > offset);
            offset = next;
            if !trailer.contains("more diff content remains") {
                break;
            }
        }
        assert!(seen.len() > 10, "expected many pages, got {}", seen.len());
        assert!(seen.first().unwrap().starts_with("line-001: "));
        assert!(seen.last().unwrap().starts_with("line-200: "));

        let smaller = run(&ctx, r#"{"offset":1,"limit":2}"#);
        assert_eq!(smaller.status, ToolStatus::Ok);
        assert!(smaller.text.starts_with("line-001: "));
        assert!(smaller.text.contains("next offset: 3]"), "{}", smaller.text);
    }

    struct CappedHistory {
        full: String,
        caps: std::sync::Mutex<Vec<u64>>,
    }

    impl RepoHistory for CappedHistory {
        fn base_sha(&self) -> &str {
            "0000000000000000000000000000000000000001"
        }
        fn head_sha(&self) -> &str {
            "0000000000000000000000000000000000000002"
        }
        fn merge_base(&self) -> Result<String, RepoReadError> {
            Ok(self.base_sha().to_string())
        }
        fn diff_numstat(&self, _cap: u64) -> Result<BoundedGitOutput, RepoReadError> {
            Ok(BoundedGitOutput::new("", false))
        }
        fn diff(
            &self,
            _path: Option<&RepoPath>,
            _context_lines: u32,
            cap: u64,
        ) -> Result<BoundedGitOutput, RepoReadError> {
            self.caps.lock().unwrap().push(cap);
            let end = usize::try_from(cap)
                .unwrap_or(usize::MAX)
                .min(self.full.len());
            let truncated = end < self.full.len();
            Ok(BoundedGitOutput::new(
                self.full[..end].to_string(),
                truncated,
            ))
        }
        fn log(
            &self,
            _path: Option<&RepoPath>,
            _max_count: u32,
            _cap: u64,
        ) -> Result<BoundedGitOutput, RepoReadError> {
            Ok(BoundedGitOutput::new("", false))
        }
        fn blame(
            &self,
            _path: &RepoPath,
            _line_range: Option<(u32, u32)>,
            _cap: u64,
        ) -> Result<BoundedGitOutput, RepoReadError> {
            Ok(BoundedGitOutput::new("", false))
        }
    }

    #[test]
    fn enlarges_the_diff_read_to_reach_an_offset_past_the_first_cap() {
        let full = (1..=300)
            .map(|i| format!("line-{i:03}: {}", "y".repeat(90)))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let history = Arc::new(CappedHistory {
            full,
            caps: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = ToolCtx::new(1024).with_history(history.clone());
        let out = run(&ctx, r#"{"offset":100,"limit":2}"#);
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.text);
        assert!(
            out.text.starts_with("line-100: y"),
            "{}",
            out.text.lines().next().unwrap_or("")
        );
        assert!(out.text.contains("line-101: y"), "{}", out.text);
        let caps = history.caps.lock().unwrap();
        assert!(caps.len() > 1, "expected the read cap to grow: {caps:?}");
        assert!(caps.last().unwrap() > &caps[0], "{caps:?}");
    }

    #[test]
    fn truncates_an_over_long_line_and_walks_to_the_last_line() {
        let mut lines: Vec<String> = (1..=6).map(|i| format!("+short-{i}")).collect();
        lines.insert(3, format!("+{}", "m".repeat(3000)));
        let raw = lines.join("\n") + "\n";
        let ctx = ToolCtx::new(1024).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new(raw, false)),
        }));
        let mut offset = 1usize;
        let mut seen = Vec::new();
        let mut pages = 0usize;
        let mut long_page = None;
        loop {
            let out = run(&ctx, &format!(r#"{{"offset":{offset}}}"#));
            assert_eq!(out.status, ToolStatus::Ok);
            assert!(
                out.text.len() <= 1024,
                "page over bound: {}",
                out.text.len()
            );
            pages += 1;
            assert!(pages < 20, "paging did not converge");
            let Some(at) = out.text.rfind("\n[showing lines ") else {
                seen.extend(out.text.lines().map(str::to_string));
                break;
            };
            let page = &out.text[..at];
            let trailer = &out.text[at..];
            if offset == 4 {
                assert!(
                    trailer.contains("line 4 cut at the 1024-byte output bound"),
                    "{trailer}"
                );
                assert!(
                    page.starts_with("+mmm"),
                    "{}",
                    page.get(..16).unwrap_or(page)
                );
                assert_eq!(out.cuts, [out.text.rfind('m').unwrap() + 1]);
                long_page = Some(out.text.clone());
            } else {
                assert!(out.cuts.is_empty(), "{:?}", out.cuts);
                seen.extend(page.lines().map(str::to_string));
            }
            let next = trailer
                .rsplit("next offset: ")
                .next()
                .unwrap()
                .trim_end_matches(']')
                .parse::<usize>()
                .unwrap();
            assert!(next > offset, "{trailer}");
            offset = next;
            if !trailer.contains("more diff content remains") && pages > 2 {
                break;
            }
        }
        assert!(long_page.is_some(), "expected the over-long line to be cut");
        assert_eq!(
            seen,
            vec![
                "+short-1".to_string(),
                "+short-2".to_string(),
                "+short-3".to_string(),
                "+short-4".to_string(),
                "+short-5".to_string(),
                "+short-6".to_string(),
            ]
        );
        assert!(pages <= 4, "expected a short walk, got {pages}");
    }

    #[test]
    fn cuts_an_over_long_line_at_a_utf8_boundary() {
        let long = format!("+{}", "é".repeat(1500));
        let raw = format!("+first\n{long}\n+last\n");
        let ctx = ToolCtx::new(1024).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new(raw, false)),
        }));
        let out = run(&ctx, r#"{"offset":2}"#);
        assert_eq!(out.status, ToolStatus::Ok);
        assert!(out.text.len() <= 1024, "{}", out.text.len());
        assert!(out.text.is_char_boundary(out.text.len()));
        assert!(out.text.contains("next offset: 3]"), "{}", out.text);
        let next = run(&ctx, r#"{"offset":3}"#);
        assert_eq!(next.status, ToolStatus::Ok);
        assert_eq!(next.text, "+last");
    }

    #[test]
    fn keeps_carriage_returns_in_diff_lines() {
        let ctx = ToolCtx::new(1024).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new("-old\r\n+new\r\n", false)),
        }));
        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Ok);
        assert_eq!(out.text, "-old\r\n+new\r");
    }

    #[test]
    fn computes_symlink_and_submodule_notes_only_from_the_page_shown() {
        let raw = "new file mode 120000\n+target\nnormal-1\nnormal-2\nnormal-3\nnormal-4\n";
        let ctx = ToolCtx::new(1024).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new(raw, false)),
        }));
        let first = run(&ctx, r#"{"offset":1,"limit":1}"#);
        assert!(
            first
                .text
                .contains("symbolic link entries show target text only"),
            "{}",
            first.text
        );
        assert!(first.text.contains("next offset: 2]"), "{}", first.text);
        let later = run(&ctx, r#"{"offset":3,"limit":2}"#);
        assert!(
            !later.text.contains("symbolic link entries"),
            "{}",
            later.text
        );
        assert!(!later.text.contains("submodule entries"), "{}", later.text);

        let sub_raw =
            "normal-1\nnormal-2\n+Subproject commit 1111111111111111111111111111111111111111\n";
        let ctx = ToolCtx::new(1024).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new(sub_raw, false)),
        }));
        let before = run(&ctx, r#"{"offset":1,"limit":1}"#);
        assert!(
            !before.text.contains("submodule entries"),
            "{}",
            before.text
        );
        let with_sub = run(&ctx, r#"{"offset":2,"limit":2}"#);
        assert!(
            with_sub
                .text
                .contains("submodule entries show commit pointers only"),
            "{}",
            with_sub.text
        );
    }

    #[test]
    fn caches_the_diff_read_for_the_run_instead_of_rereading_per_page() {
        let full = (1..=300)
            .map(|i| format!("line-{i:03}: {}", "y".repeat(90)))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let history = Arc::new(CappedHistory {
            full,
            caps: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = ToolCtx::new(1024).with_history(history.clone());
        let cache = DiffCache::default();
        let mut offset = 1usize;
        let mut seen = 0usize;
        let mut pages = 0usize;
        loop {
            let out = run_with_cache(&ctx, &format!(r#"{{"offset":{offset}}}"#), &cache);
            assert_eq!(out.status, ToolStatus::Ok, "{}", out.text);
            assert!(out.text.len() <= 1024);
            pages += 1;
            assert!(pages < 100, "paging did not converge");
            let Some(at) = out.text.rfind("\n[showing lines ") else {
                seen += out.text.lines().count();
                break;
            };
            seen += out.text[..at].lines().count();
            let trailer = &out.text[at..];
            let next = trailer
                .rsplit("next offset: ")
                .next()
                .unwrap()
                .trim_end_matches(']')
                .parse::<usize>()
                .unwrap();
            assert!(next > offset);
            offset = next;
        }
        assert_eq!(seen, 300);
        let caps = history.caps.lock().unwrap();
        assert_eq!(
            caps.len(),
            2,
            "expected one initial and one max read: {caps:?}"
        );
        assert!(caps[1] > caps[0], "{caps:?}");
        drop(caps);

        let small = Arc::new(CappedHistory {
            full: "+a\n+b\n+c\n".to_string(),
            caps: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = ToolCtx::new(1024).with_history(small.clone());
        let cache = DiffCache::default();
        let first = run_with_cache(&ctx, r#"{"offset":1,"limit":1}"#, &cache);
        assert!(first.text.starts_with("+a\n"), "{}", first.text);
        let second = run_with_cache(&ctx, r#"{"offset":2,"limit":1}"#, &cache);
        assert!(second.text.starts_with("+b\n"), "{}", second.text);
        assert_eq!(
            small.caps.lock().unwrap().len(),
            1,
            "a small diff costs one read across its pages"
        );
    }

    #[test]
    fn validates_arguments_and_handles_missing_repo_and_errors() {
        let no_repo = run(&ToolCtx::new(16_384), "{}");
        assert_eq!(no_repo.status, ToolStatus::Error);
        assert!(no_repo.text.contains("no repository"));

        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            diff_result: Err(RepoReadError::Git("unrelated histories".into())),
        }));
        let unrelated = run(&ctx, "{}");
        assert_eq!(unrelated.status, ToolStatus::Error);
        assert!(unrelated.text.contains("unrelated histories"));

        for bad in [
            r#"{"path":"../escape"}"#,
            r#"{"context":21}"#,
            r#"{"offset":0}"#,
            r#"{"limit":0}"#,
            r#"{"unknown":true}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
    }
}
