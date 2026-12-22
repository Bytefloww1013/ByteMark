//! The `git-log` Tool: reads bounded commit history pinned to the PR head commit through the
//! kernel's [`plugin_api::RepoHistory`] handle.

use plugin_api::{
    API_VERSION, BoxFuture, Effect, MAX_LOG_COUNT, Manifest, Plugin, PluginError, RepoPath, Tool,
    ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "git-log";
pub const EFFECTS: &[Effect] = &[];

pub const DEFAULT_MAX_COUNT: u32 = 20;

/// Extra bytes read past the output bound, so a log longer than the bound still reaches the
/// kernel's cut. Trimming and redaction can shrink a cut read below the bound, so a read that
/// stops at this cap adds [`TRUNCATED_NOTICE`] itself.
const READ_HEADROOM_BYTES: u64 = 4096;

/// Ends a log whose git read stopped at the cap.
pub const TRUNCATED_NOTICE: &str =
    "[git-log output truncated at the read cap; older commits are missing]";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitLogArgs {
    path: Option<String>,
    max_count: Option<u32>,
}

/// Reads bounded commit history starting at the pinned PR head commit.
pub struct GitLogTool {
    manifest: Manifest,
}

impl GitLogTool {
    pub fn new() -> Self {
        GitLogTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for GitLogTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for GitLogTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for GitLogTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            "Read bounded commit history starting at the pinned PR head commit.",
            r#"{"type":"object","properties":{"path":{"type":"string","description":"Optional repository-relative path filter"},"max_count":{"type":"integer","minimum":1,"maximum":100,"description":"Maximum number of commits to return"}},"additionalProperties":false}"#,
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
    let args: GitLogArgs = if raw_args.trim().is_empty() {
        GitLogArgs {
            path: None,
            max_count: None,
        }
    } else {
        match serde_json::from_str(raw_args) {
            Ok(args) => args,
            Err(err) => {
                return ToolOutput::error(format!("invalid arguments for `git-log`: {err}"));
            }
        }
    };
    let path = match args.path {
        Some(raw) => match RepoPath::new(&raw) {
            Ok(path) => Some(path),
            Err(reason) => return ToolOutput::error(format!("invalid `path`: {reason}")),
        },
        None => None,
    };
    let max_count = args.max_count.unwrap_or(DEFAULT_MAX_COUNT);
    if max_count == 0 || max_count > MAX_LOG_COUNT {
        return ToolOutput::error(format!("`max_count` must be between 1 and {MAX_LOG_COUNT}"));
    }

    let cap = ctx.output_bound().saturating_add(READ_HEADROOM_BYTES);
    let output = match history.log(path.as_ref(), max_count, cap) {
        Ok(output) => output,
        Err(err) => return ToolOutput::error(format!("cannot read git log: {err}")),
    };

    let trimmed = output.text.trim_end();
    if trimmed.is_empty() {
        if output.truncated {
            return ToolOutput::error(
                "git-log output was truncated at the read cap before the first commit",
            );
        }
        return match path {
            Some(path) => ToolOutput::ok(format!("no commits found for `{path}`")),
            None => ToolOutput::ok("no commits found"),
        };
    }
    let mut text = trimmed.to_string();
    let mut cut = None;
    if output.truncated {
        // White space after the kept text means that the read cap cut no word.
        cut = (trimmed.len() == output.text.len()).then_some(trimmed.len());
        text.push('\n');
        text.push_str(TRUNCATED_NOTICE);
    }
    ToolOutput::ok(text).with_cuts(cut)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use plugin_api::{BoundedGitOutput, RepoHistory, RepoReadError, ToolStatus};

    use super::*;

    struct MockHistory {
        log_text: String,
        truncated: bool,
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
            Ok(BoundedGitOutput::new(self.log_text.clone(), self.truncated))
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
    fn returns_log_and_validates_inputs() {
        let no_repo = run(&ToolCtx::new(16_384), "{}");
        assert_eq!(no_repo.status, ToolStatus::Error);

        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            log_text: "aaaa 2026-01-01T00:00:00Z Alice | initial commit\n".into(),
            truncated: false,
        }));
        let out = run(&ctx, r#"{"path":"src/lib.rs","max_count":5}"#);
        assert_eq!(out.status, ToolStatus::Ok);
        assert_eq!(out.text, "aaaa 2026-01-01T00:00:00Z Alice | initial commit");

        for bad in [
            r#"{"max_count":0}"#,
            r#"{"max_count":101}"#,
            r#"{"path":"../escape"}"#,
            r#"{"extra":1}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
    }

    #[test]
    fn a_read_cut_that_trims_below_the_bound_still_says_it_is_incomplete() {
        // The read stopped inside a run of spaces: trimming leaves far less than the bound, so
        // the kernel cuts nothing and only the tool can say commits are missing.
        let log_text = format!("aaaa 2026-01-01T00:00:00Z Alice | spaced{}", " ".repeat(64));
        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            log_text,
            truncated: true,
        }));
        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Ok);
        assert!(out.text.len() < 16_384);
        assert_eq!(
            out.text,
            format!("aaaa 2026-01-01T00:00:00Z Alice | spaced\n{TRUNCATED_NOTICE}")
        );
        assert!(
            out.cuts.is_empty(),
            "the cut is after a word: {:?}",
            out.cuts
        );

        // A read that stopped inside a word reports where the kept text ends.
        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            log_text: "aaaa 2026-01-01T00:00:00Z Alice | spa".into(),
            truncated: true,
        }));
        let out = run(&ctx, "{}");
        let cuts: Vec<&str> = out.cuts.iter().map(|&cut| &out.text[..cut]).collect();
        assert_eq!(cuts, ["aaaa 2026-01-01T00:00:00Z Alice | spa"]);

        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            log_text: " \n ".into(),
            truncated: true,
        }));
        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Error, "{}", out.text);
        assert!(out.text.contains("truncated"), "{}", out.text);
    }
}
