//! The `grep` Tool: searches regular files in the PR head tree using `grep-searcher` and
//! `grep-regex`, with strict match, file, byte, and time caps.

use std::time::{Duration, Instant};

use grep_regex::RegexMatcherBuilder;
use grep_searcher::sinks::Lossy;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use plugin_api::{
    API_VERSION, BoxFuture, Manifest, Plugin, PluginError, RepoEntryKind, RepoPath, Tool, ToolCall,
    ToolCtx, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "grep";

const MAX_BLOB_BYTES: u64 = 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const MAX_PATTERN_BYTES: usize = 1024;
const DEFAULT_MAX_MATCHES: usize = 50;
const MAX_MATCHES_CAP: usize = 200;
const MAX_FILES_SCANNED: usize = 500;
const MAX_BYTES_SCANNED: u64 = 16 * 1024 * 1024;
const MAX_SCAN_TIME: Duration = Duration::from_secs(10);
const REGEX_SIZE_LIMIT: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    max_matches: Option<usize>,
}

/// Searches regular files in the PR head tree by regular expression.
pub struct GrepTool {
    manifest: Manifest,
}

impl GrepTool {
    pub fn new() -> Self {
        GrepTool {
            manifest: Manifest::new(ID, API_VERSION, []),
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
    let args: GrepArgs = match serde_json::from_str(raw_args) {
        Ok(args) => args,
        Err(err) => return ToolOutput::error(format!("invalid arguments for `grep`: {err}")),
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
    let max_matches = args.max_matches.unwrap_or(DEFAULT_MAX_MATCHES);
    if max_matches == 0 || max_matches > MAX_MATCHES_CAP {
        return ToolOutput::error(format!(
            "`max_matches` must be between 1 and {MAX_MATCHES_CAP}"
        ));
    }

    let matcher = match RegexMatcherBuilder::new()
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build(&args.pattern)
    {
        Ok(matcher) => matcher,
        Err(err) => return ToolOutput::error(format!("invalid regular expression: {err}")),
    };

    let listing = match repo.list_tree(prefix.as_ref()) {
        Ok(listing) => listing,
        Err(err) => return ToolOutput::error(format!("cannot list the PR head tree: {err}")),
    };

    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(b'\x00'))
        .build();

    let started = Instant::now();
    let mut matches = Vec::new();
    let mut matches_capped = false;
    let mut scan_capped_reason: Option<&'static str> = None;
    let mut files_scanned: usize = 0;
    let mut bytes_scanned: u64 = 0;

    for entry in &listing.entries {
        if entry.kind != RepoEntryKind::File || entry.size > MAX_BLOB_BYTES {
            continue;
        }
        if files_scanned >= MAX_FILES_SCANNED {
            scan_capped_reason = Some("file scan cap");
            break;
        }
        if bytes_scanned >= MAX_BYTES_SCANNED {
            scan_capped_reason = Some("byte scan cap");
            break;
        }
        if started.elapsed() >= MAX_SCAN_TIME {
            scan_capped_reason = Some("time limit");
            break;
        }
        let Ok(bytes) = repo.read_blob(&entry.oid, MAX_BLOB_BYTES) else {
            continue;
        };
        files_scanned += 1;
        bytes_scanned = bytes_scanned.saturating_add(bytes.len() as u64);

        let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
        if bytes[..sniff_len].contains(&0) {
            continue;
        }

        let path = &entry.path;
        let _ = searcher.search_slice(
            &matcher,
            &bytes,
            Lossy(|line_no, line| {
                if matches.len() >= max_matches {
                    matches_capped = true;
                    return Ok(false);
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                matches.push(format!("{path}:{line_no}: {trimmed}"));
                Ok(true)
            }),
        );
        if matches_capped {
            break;
        }
    }

    let mut notes = Vec::new();
    if matches_capped {
        notes.push(format!("results capped at {max_matches} matches"));
    }
    if let Some(reason) = scan_capped_reason {
        notes.push(format!(
            "search stopped at the {reason} after {files_scanned} files"
        ));
    }
    if listing.truncated {
        notes.push("tree listing reached the kernel cap".to_string());
    }

    if matches.is_empty() {
        let mut out = "no matches found".to_string();
        if !notes.is_empty() {
            out.push_str(&format!("\n[{}]", notes.join("; ")));
        }
        return ToolOutput::ok(out);
    }

    let mut out = matches.join("\n");
    if !notes.is_empty() {
        out.push_str(&format!("\n[{}]", notes.join("; ")));
    }
    ToolOutput::ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use plugin_api::{RepoEntry, RepoFiles, RepoListing, RepoReadError, ToolStatus};

    use super::*;

    struct MockRepo {
        entries: Vec<RepoEntry>,
        blobs: BTreeMap<String, Vec<u8>>,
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

        fn read_blob(&self, oid: &str, _cap: u64) -> Result<Vec<u8>, RepoReadError> {
            self.blobs
                .get(oid)
                .cloned()
                .ok_or_else(|| RepoReadError::Git("missing blob".into()))
        }
    }

    fn mock_ctx() -> ToolCtx {
        let entries = vec![
            RepoEntry::new("src/a.rs", RepoEntryKind::File, "oid-a", 30),
            RepoEntry::new("src/bin.dat", RepoEntryKind::File, "oid-bin", 12),
            RepoEntry::new("src/link", RepoEntryKind::Symlink, "oid-link", 8),
            RepoEntry::new("submod", RepoEntryKind::Submodule, "oid-sub", 0),
            RepoEntry::new("docs/b.md", RepoEntryKind::File, "oid-b", 25),
        ];
        let blobs = BTreeMap::from([
            ("oid-a".into(), b"fn alpha() {}\nfn beta() {}\n".to_vec()),
            ("oid-bin".into(), b"\0alpha\0beta".to_vec()),
            ("oid-link".into(), b"alpha".to_vec()),
            ("oid-b".into(), b"alpha in docs\nalpha again\n".to_vec()),
        ]);
        ToolCtx::new(16_384).with_repo(Arc::new(MockRepo { entries, blobs }))
    }

    #[test]
    fn searches_regular_text_blobs_and_skips_binary_symlinks_and_submodules() {
        let ctx = mock_ctx();
        let out = run(&ctx, r#"{"pattern":"alpha"}"#);
        assert_eq!(out.status, ToolStatus::Ok);
        assert_eq!(
            out.text,
            "src/a.rs:1: fn alpha() {}\ndocs/b.md:1: alpha in docs\ndocs/b.md:2: alpha again"
        );
    }

    #[test]
    fn filters_by_path_prefix_and_caps_matches() {
        let ctx = mock_ctx();
        let scoped = run(&ctx, r#"{"pattern":"alpha","path":"src"}"#);
        assert_eq!(scoped.status, ToolStatus::Ok);
        assert_eq!(scoped.text, "src/a.rs:1: fn alpha() {}");

        let capped = run(&ctx, r#"{"pattern":"alpha","max_matches":2}"#);
        assert_eq!(capped.status, ToolStatus::Ok);
        assert!(capped.text.contains("src/a.rs:1:"), "{}", capped.text);
        assert!(capped.text.contains("docs/b.md:1:"), "{}", capped.text);
        assert!(!capped.text.contains("docs/b.md:2:"), "{}", capped.text);
        assert!(
            capped.text.contains("results capped at 2 matches"),
            "{}",
            capped.text
        );
    }

    #[test]
    fn rejects_invalid_regex_args_and_missing_repo() {
        let ctx = mock_ctx();
        for bad in [
            r#"{"pattern":""}"#,
            r#"{"pattern":"[unclosed"}"#,
            r#"{"pattern":"ok","path":"../up"}"#,
            r#"{"pattern":"ok","max_matches":0}"#,
            r#"{"pattern":"ok","max_matches":201}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
        let no_repo = run(&ToolCtx::new(16_384), r#"{"pattern":"alpha"}"#);
        assert_eq!(no_repo.status, ToolStatus::Error);
    }
}
