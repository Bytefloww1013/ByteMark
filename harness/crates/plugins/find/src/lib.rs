//! The `find` Tool: finds paths in the PR head tree matching a glob pattern, marking symbolic
//! links and submodules without following them.

use globset::GlobBuilder;
use plugin_api::{
    API_VERSION, BoxFuture, Effect, Manifest, Plugin, PluginError, RepoEntryKind, RepoPath, Tool,
    ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "find";
pub const EFFECTS: &[Effect] = &[];

const MAX_PATTERN_BYTES: usize = 1024;
const DEFAULT_MAX_RESULTS: usize = 200;
const MAX_RESULTS_CAP: usize = 500;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindArgs {
    pattern: String,
    path: Option<String>,
    max_results: Option<usize>,
}

/// Finds entries in the PR head tree by glob pattern.
pub struct FindTool {
    manifest: Manifest,
}

impl FindTool {
    pub fn new() -> Self {
        FindTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for FindTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for FindTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for FindTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            "Find entries in the PR head tree matching a glob pattern.",
            r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Glob pattern to match paths"},"path":{"type":"string","description":"Optional repository-relative directory prefix"},"max_results":{"type":"integer","minimum":1,"description":"Maximum matching paths to return"}},"required":["pattern"],"additionalProperties":false}"#,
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
    let Some(repo) = ctx.repo() else {
        return ToolOutput::error("no repository is open for this review");
    };
    let args: FindArgs = match serde_json::from_str(raw_args) {
        Ok(args) => args,
        Err(err) => return ToolOutput::error(format!("invalid arguments for `find`: {err}")),
    };
    if args.pattern.is_empty() {
        return ToolOutput::error("`pattern` must not be empty");
    }
    if args.pattern.len() > MAX_PATTERN_BYTES {
        return ToolOutput::error(format!(
            "`pattern` is longer than the {MAX_PATTERN_BYTES}-byte limit"
        ));
    }
    let prefix = match args.path.as_deref() {
        Some(raw) => match RepoPath::new(raw) {
            Ok(path) => Some(path),
            Err(reason) => return ToolOutput::error(format!("invalid `path`: {reason}")),
        },
        None => None,
    };
    let max_results = args.max_results.unwrap_or(DEFAULT_MAX_RESULTS);
    if max_results == 0 || max_results > MAX_RESULTS_CAP {
        return ToolOutput::error(format!(
            "`max_results` must be between 1 and {MAX_RESULTS_CAP}"
        ));
    }

    let match_full_path = args.pattern.contains('/');
    let matcher = match GlobBuilder::new(&args.pattern)
        .literal_separator(true)
        .build()
    {
        Ok(glob) => glob.compile_matcher(),
        Err(err) => return ToolOutput::error(format!("invalid glob pattern: {err}")),
    };

    let listing = match repo.list_tree(prefix.as_ref()) {
        Ok(listing) => listing,
        Err(err) => return ToolOutput::error(format!("cannot list the PR head tree: {err}")),
    };

    let mut results = Vec::new();
    let mut capped = false;
    for entry in &listing.entries {
        let target = if match_full_path {
            entry.path.as_str()
        } else {
            entry.path.rsplit('/').next().unwrap_or(entry.path.as_str())
        };
        if !matcher.is_match(target) {
            continue;
        }
        if results.len() >= max_results {
            capped = true;
            break;
        }
        let line = match entry.kind {
            RepoEntryKind::File => entry.path.clone(),
            RepoEntryKind::Symlink => format!("{} [symlink]", entry.path),
            RepoEntryKind::Submodule => format!("{} [submodule]", entry.path),
            _ => format!("{} [other]", entry.path),
        };
        results.push(line);
    }

    let mut notes = Vec::new();
    if capped {
        notes.push(format!("results capped at {max_results} entries"));
    }
    if listing.truncated {
        notes.push("tree listing reached the kernel cap".to_string());
    }

    if results.is_empty() {
        let mut out = "no matching paths found".to_string();
        if !notes.is_empty() {
            out.push_str(&format!("\n[{}]", notes.join("; ")));
        }
        return ToolOutput::ok(out);
    }

    let mut out = results.join("\n");
    if !notes.is_empty() {
        out.push_str(&format!("\n[{}]", notes.join("; ")));
    }
    ToolOutput::ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use plugin_api::{RepoEntry, RepoFiles, RepoListing, RepoReadError, ToolStatus};

    use super::*;

    struct MockRepo {
        entries: Vec<RepoEntry>,
    }

    impl RepoFiles for MockRepo {
        fn base_sha(&self) -> &str {
            "0000000000000000000000000000000000000001"
        }

        fn head_sha(&self) -> &str {
            "0000000000000000000000000000000000000002"
        }

        fn list_tree(&self, prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
            let entries = self
                .entries
                .iter()
                .filter(|e| match prefix {
                    None => true,
                    Some(p) => {
                        e.path == p.as_str()
                            || e.path
                                .strip_prefix(p.as_str())
                                .is_some_and(|rest| rest.starts_with('/'))
                    }
                })
                .cloned()
                .collect();
            Ok(RepoListing::new(entries, false))
        }

        fn read_file(&self, _path: &RepoPath, _cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
            Ok(None)
        }
    }

    fn mock_ctx() -> ToolCtx {
        let entries = vec![
            RepoEntry::new("src/lib.rs", RepoEntryKind::File, "oid1", 10),
            RepoEntry::new("src/sub/mod.rs", RepoEntryKind::File, "oid2", 20),
            RepoEntry::new("src/link.rs", RepoEntryKind::Symlink, "oid3", 5),
            RepoEntry::new("vendor/submod", RepoEntryKind::Submodule, "oid4", 0),
            RepoEntry::new("README.md", RepoEntryKind::File, "oid5", 15),
        ];
        ToolCtx::new(16_384).with_repo(Arc::new(MockRepo { entries }))
    }

    #[test]
    fn matches_globs_and_marks_symlinks_and_submodules() {
        let ctx = mock_ctx();

        let rs = run(&ctx, r#"{"pattern":"*.rs"}"#);
        assert_eq!(rs.status, ToolStatus::Ok);
        assert_eq!(rs.text, "src/lib.rs\nsrc/sub/mod.rs\nsrc/link.rs [symlink]");

        let direct = run(&ctx, r#"{"pattern":"src/*.rs"}"#);
        assert_eq!(direct.status, ToolStatus::Ok);
        assert_eq!(direct.text, "src/lib.rs\nsrc/link.rs [symlink]");

        let sub = run(&ctx, r#"{"pattern":"*","path":"vendor"}"#);
        assert_eq!(sub.status, ToolStatus::Ok);
        assert_eq!(sub.text, "vendor/submod [submodule]");
    }

    #[test]
    fn caps_results_and_validates_inputs() {
        let ctx = mock_ctx();
        let capped = run(&ctx, r#"{"pattern":"*","max_results":2}"#);
        assert_eq!(capped.status, ToolStatus::Ok);
        assert!(
            capped.text.contains("results capped at 2 entries"),
            "{}",
            capped.text
        );

        for bad in [
            r#"{"pattern":""}"#,
            r#"{"pattern":"["}"#,
            r#"{"pattern":"*","path":"../up"}"#,
            r#"{"pattern":"*","max_results":0}"#,
            r#"{"pattern":"*","max_results":501}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
        let no_repo = run(&ToolCtx::new(16_384), r#"{"pattern":"*.rs"}"#);
        assert_eq!(no_repo.status, ToolStatus::Error);
    }
}
