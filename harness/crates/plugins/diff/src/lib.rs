//! The `diff` Tool: returns a unified diff with hunk context between `merge_base(base, head)` and
//! the pinned PR head commit, through the kernel's [`plugin_api::RepoHistory`] handle.

use plugin_api::{
    API_VERSION, BoxFuture, Effect, MAX_DIFF_CONTEXT_LINES, Manifest, Plugin, PluginError,
    RepoPath, Tool, ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "diff";
pub const EFFECTS: &[Effect] = &[];

pub const DEFAULT_CONTEXT_LINES: u32 = 3;

/// Extra bytes read past the output bound, so a diff longer than the bound still reaches the
/// kernel's cut. Redaction can shrink a cut read below the bound, so a read that stops at this
/// cap adds [`TRUNCATED_NOTICE`] itself.
const READ_HEADROOM_BYTES: u64 = 4096;

/// Ends a diff whose git read stopped at the cap.
pub const TRUNCATED_NOTICE: &str =
    "[diff output truncated at the read cap; later changes are missing]";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    path: Option<String>,
    context: Option<u32>,
}

/// Returns unified diffs between the kernel's pinned `merge_base(base, head)` and `head`.
pub struct DiffTool {
    manifest: Manifest,
}

impl DiffTool {
    pub fn new() -> Self {
        DiffTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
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
            r#"{"type":"object","properties":{"path":{"type":"string","description":"Optional repository-relative path filter"},"context":{"type":"integer","minimum":0,"maximum":20,"description":"Number of context lines per hunk"}},"additionalProperties":false}"#,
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
    let args: DiffArgs = if raw_args.trim().is_empty() {
        DiffArgs {
            path: None,
            context: None,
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

    let cap = ctx.output_bound().saturating_add(READ_HEADROOM_BYTES);
    let output = match history.diff(path.as_ref(), context, cap) {
        Ok(output) => output,
        Err(err) => return ToolOutput::error(format!("cannot compute diff: {err}")),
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

    let mut text = output.text;
    let has_symlink = text.lines().any(|line| {
        matches!(
            line,
            "new file mode 120000"
                | "deleted file mode 120000"
                | "old mode 120000"
                | "new mode 120000"
        )
    });
    let has_submodule = text.lines().any(|line| {
        matches!(
            line,
            "new file mode 160000"
                | "deleted file mode 160000"
                | "old mode 160000"
                | "new mode 160000"
        ) || line.starts_with("+Subproject commit ")
            || line.starts_with("-Subproject commit ")
    });
    if has_symlink {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[note: symbolic link entries show target text only and are never followed]");
    }
    if has_submodule {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[note: submodule entries show commit pointers only and are never entered]");
    }
    if output.truncated {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(TRUNCATED_NOTICE);
    }
    ToolOutput::ok(text)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use plugin_api::{BoundedGitOutput, RepoHistory, RepoReadError, ToolStatus};

    use super::*;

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
    fn a_read_cut_that_fits_the_bound_still_says_it_is_incomplete() {
        // Redaction can shrink a cut read below the bound, so the kernel cuts nothing and only
        // the tool can say changes are missing.
        let raw =
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+[REDACTED]";
        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new(raw, true)),
        }));
        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Ok);
        assert_eq!(out.text, format!("{raw}\n{TRUNCATED_NOTICE}"));

        let ctx = ToolCtx::new(16_384).with_history(Arc::new(MockHistory {
            diff_result: Ok(BoundedGitOutput::new("", true)),
        }));
        let out = run(&ctx, "{}");
        assert_eq!(out.status, ToolStatus::Error, "{}", out.text);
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
            r#"{"unknown":true}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
    }
}
