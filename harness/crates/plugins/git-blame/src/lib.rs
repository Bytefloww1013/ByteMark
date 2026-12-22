//! The `git-blame` Tool: reads bounded line history pinned to the PR head commit through the
//! kernel's [`plugin_api::RepoHistory`] handle.

use std::collections::HashMap;

use plugin_api::{
    API_VERSION, BoxFuture, Effect, Manifest, Plugin, PluginError, RepoPath, RepoReadError, Tool,
    ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "git-blame";
pub const EFFECTS: &[Effect] = &[];

/// Default window length when only `start_line` is given.
const DEFAULT_LINE_WINDOW: u32 = 200;

/// Multiplier from output bound to raw porcelain byte cap, because porcelain metadata is much
/// more verbose than the compact formatted output lines.
const PORCELAIN_EXPANSION_FACTOR: u64 = 8;
const MIN_PORCELAIN_CAP: u64 = 64 * 1024;
const MAX_PORCELAIN_CAP: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitBlameArgs {
    path: String,
    start_line: Option<u32>,
    end_line: Option<u32>,
}

/// Reads bounded line history for a regular file at the pinned PR head commit.
pub struct GitBlameTool {
    manifest: Manifest,
}

impl GitBlameTool {
    pub fn new() -> Self {
        GitBlameTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for GitBlameTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for GitBlameTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for GitBlameTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            "Read bounded line history for a regular file at the pinned PR head commit.",
            r#"{"type":"object","properties":{"path":{"type":"string","description":"Repository-relative file path"},"start_line":{"type":"integer","minimum":1,"description":"1-based inclusive start line"},"end_line":{"type":"integer","minimum":1,"description":"1-based inclusive end line"}},"required":["path"],"additionalProperties":false}"#,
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
    let Some(history) = ctx.history() else {
        return ToolOutput::error("no repository is open for this review");
    };
    let args: GitBlameArgs = match serde_json::from_str(raw_args) {
        Ok(args) => args,
        Err(err) => return ToolOutput::error(format!("invalid arguments for `git-blame`: {err}")),
    };
    let path = match RepoPath::new(&args.path) {
        Ok(path) => path,
        Err(reason) => return ToolOutput::error(format!("invalid `path`: {reason}")),
    };
    let line_range = match (args.start_line, args.end_line) {
        (None, None) => None,
        (Some(0), _) => return ToolOutput::error("`start_line` must be at least 1"),
        (_, Some(0)) => return ToolOutput::error("`end_line` must be at least 1"),
        (Some(start), Some(end)) if end < start => {
            return ToolOutput::error("`end_line` must be greater than or equal to `start_line`");
        }
        (Some(start), Some(end)) => Some((start, end)),
        (Some(start), None) => Some((start, start.saturating_add(DEFAULT_LINE_WINDOW - 1))),
        (None, Some(end)) => Some((1, end)),
    };

    let porcelain_cap = ctx
        .output_bound()
        .saturating_mul(PORCELAIN_EXPANSION_FACTOR)
        .clamp(MIN_PORCELAIN_CAP, MAX_PORCELAIN_CAP);
    let output = match history.blame(&path, line_range, porcelain_cap) {
        Ok(output) => output,
        Err(RepoReadError::NotAFile(what)) => {
            return ToolOutput::error(format!(
                "cannot blame `{path}`: it is {what}, not a regular file"
            ));
        }
        Err(err) => return ToolOutput::error(format!("cannot blame `{path}`: {err}")),
    };

    let mut formatted = format_porcelain(&output.text);
    if formatted.is_empty() {
        if output.truncated {
            return ToolOutput::error(format!(
                "git-blame output for `{path}` was truncated at the kernel cap before the first source line"
            ));
        }
        return ToolOutput::ok(format!("{path}: no blame lines"));
    }
    let mut cut = None;
    if output.truncated {
        // The cap can cut the source line that ends git's output.
        let last = output.text.rsplit('\n').next();
        cut = last
            .is_some_and(|line| line.starts_with('\t'))
            .then_some(formatted.len());
        formatted.push_str("\n[git-blame output truncated at kernel cap]");
    }
    ToolOutput::ok(formatted).with_cuts(cut)
}

#[derive(Default)]
struct CommitMeta {
    author: String,
    date: String,
}

/// Formats `git blame --porcelain` into compact readable lines:
/// `<short-sha> (<author> <YYYY-MM-DD>) L<line>: <content>`.
fn format_porcelain(porcelain: &str) -> String {
    let mut commits: HashMap<String, CommitMeta> = HashMap::new();
    let mut out = String::new();
    let mut current_sha: Option<String> = None;
    let mut current_line: Option<u32> = None;

    for raw_line in porcelain.lines() {
        if let Some(content) = raw_line.strip_prefix('\t') {
            if let (Some(sha), Some(line_no)) = (current_sha.take(), current_line.take()) {
                let meta = commits.get(&sha);
                let author = meta
                    .map(|m| m.author.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown");
                let date = meta
                    .map(|m| m.date.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown");
                let short = &sha[..sha.len().min(12)];
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&format!("{short} ({author} {date}) L{line_no}: {content}"));
            }
            continue;
        }

        if current_sha.is_none() {
            let mut parts = raw_line.split_whitespace();
            if let (Some(sha), Some(_orig), Some(final_line)) =
                (parts.next(), parts.next(), parts.next())
                && (sha.len() == 40 || sha.len() == 64)
                && sha.chars().all(|c| c.is_ascii_hexdigit())
                && let Ok(line_no) = final_line.parse::<u32>()
            {
                current_sha = Some(sha.to_string());
                current_line = Some(line_no);
                commits.entry(sha.to_string()).or_default();
            }
            continue;
        }

        if let Some(sha) = &current_sha {
            if let Some(author) = raw_line.strip_prefix("author ") {
                if let Some(meta) = commits.get_mut(sha) {
                    meta.author = author.to_string();
                }
            } else if let Some(ts) = raw_line.strip_prefix("author-time ")
                && let Ok(secs) = ts.trim().parse::<i64>()
                && let Some(meta) = commits.get_mut(sha)
            {
                meta.date = format_unix_date(secs);
            }
        }
    }
    out
}

/// Converts a Unix timestamp (seconds since 1970-01-01 UTC) to `YYYY-MM-DD`.
fn format_unix_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use plugin_api::{BoundedGitOutput, RepoHistory, ToolStatus};

    use super::*;

    struct MockHistory {
        blame_result: Result<BoundedGitOutput, RepoReadError>,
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
            Ok(BoundedGitOutput::new("", false))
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
            self.blame_result.clone()
        }
    }

    #[test]
    fn formats_porcelain_including_repeated_commit_headers() {
        let porcelain = "\
0123456789abcdef0123456789abcdef01234567 1 1 2
author Alice
author-mail <alice@example.invalid>
author-time 1767225600
author-tz +0000
summary init
filename src/lib.rs
\tfn main() {
0123456789abcdef0123456789abcdef01234567 2 2
\t}
";
        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            blame_result: Ok(BoundedGitOutput::new(porcelain, false)),
        }));
        let out = run(&ctx, r#"{"path":"src/lib.rs","start_line":1,"end_line":2}"#);
        assert_eq!(out.status, ToolStatus::Ok);
        assert_eq!(
            out.text,
            "0123456789ab (Alice 2026-01-01) L1: fn main() {\n0123456789ab (Alice 2026-01-01) L2: }"
        );
    }

    #[test]
    fn reports_truncation_when_header_fills_cap_before_first_line() {
        let header_only = format!(
            "0123456789abcdef0123456789abcdef01234567 1 1 1\nauthor Alice\nsummary {}\n",
            "x".repeat(200)
        );
        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            blame_result: Ok(BoundedGitOutput::new(header_only, true)),
        }));
        let out = run(&ctx, r#"{"path":"src/lib.rs"}"#);
        assert_eq!(out.status, ToolStatus::Error, "{}", out.text);
        assert!(out.text.contains("truncated"), "{}", out.text);
        assert!(!out.text.contains("no blame lines"), "{}", out.text);
    }

    /// The cap can stop git's output in a source line, after one or in a header. Only the first
    /// leaves part of a line in the text.
    #[test]
    fn reports_a_cut_only_inside_the_last_source_line() {
        let header = "0123456789abcdef0123456789abcdef01234567 1 1 2\nauthor Alice\n";
        let next = "0123456789abcdef0123456789abcdef01234567 2 2\n";
        for (porcelain, truncated, cut) in [
            (format!("{header}\tfn main() {{\n{next}\tlet a"), true, true),
            (
                format!("{header}\tfn main() {{\n{next}\tlet a\n"),
                true,
                false,
            ),
            (format!("{header}\tfn main() {{\n{next}"), true, false),
            (format!("{header}\tfn main() {{\n01234"), true, false),
            (format!("{header}\tfn main() {{"), false, false),
        ] {
            let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
                blame_result: Ok(BoundedGitOutput::new(porcelain.clone(), truncated)),
            }));
            let out = run(&ctx, r#"{"path":"src/lib.rs"}"#);
            assert_eq!(out.status, ToolStatus::Ok, "{}", out.text);
            let end = out.text.rfind("\n[git-blame output truncated");
            assert_eq!(end.is_some(), truncated, "{}", out.text);
            let want: Vec<usize> = end.into_iter().filter(|_| cut).collect();
            assert_eq!(out.cuts, want, "{porcelain:?}: {}", out.text);
        }
    }

    #[test]
    fn rejects_invalid_args_and_non_regular_files() {
        let no_repo = run(&ToolCtx::new(16_384), r#"{"path":"a.rs"}"#);
        assert_eq!(no_repo.status, ToolStatus::Error);

        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            blame_result: Err(RepoReadError::NotAFile("a symbolic link".into())),
        }));
        let link = run(&ctx, r#"{"path":"link.rs"}"#);
        assert_eq!(link.status, ToolStatus::Error);
        assert!(link.text.contains("symbolic link"));

        for bad in [
            r#"{"path":"../escape"}"#,
            r#"{"path":"a.rs","start_line":0}"#,
            r#"{"path":"a.rs","end_line":0}"#,
            r#"{"path":"a.rs","start_line":10,"end_line":5}"#,
            r#"{"path":"a.rs","extra":1}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
    }
}
