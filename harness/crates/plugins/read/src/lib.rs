//! The `read` Tool: reads regular files from the PR head tree, paged by line.

use plugin_api::{
    API_VERSION, BoxFuture, Effect, Manifest, Plugin, PluginError, RepoPath, RepoReadError, Tool,
    ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "read";
pub const EFFECTS: &[Effect] = &[];

/// The largest blob that `read` loads from the repository object database (1 MiB).
pub const MAX_BLOB_BYTES: u64 = 1024 * 1024;

/// Bytes checked for a NUL byte to detect binary content.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

const DEFAULT_OFFSET: usize = 1;
const DEFAULT_LIMIT: usize = 400;
const MAX_LIMIT: usize = 1000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Reads a regular file from the PR head tree, numbered and paged by line.
pub struct ReadTool {
    manifest: Manifest,
}

impl ReadTool {
    pub fn new() -> Self {
        ReadTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for ReadTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ReadTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for ReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            "Read a regular file from the PR head tree, numbered and paged by line.",
            r#"{"type":"object","properties":{"path":{"type":"string","description":"Repository-relative file path"},"offset":{"type":"integer","minimum":1,"description":"1-based starting line number"},"limit":{"type":"integer","minimum":1,"maximum":1000,"description":"Maximum number of lines to return"}},"required":["path"],"additionalProperties":false}"#,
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
    let args: ReadArgs = match serde_json::from_str(raw_args) {
        Ok(args) => args,
        Err(err) => return ToolOutput::error(format!("invalid arguments for `read`: {err}")),
    };
    let path = match RepoPath::new(&args.path) {
        Ok(path) => path,
        Err(reason) => return ToolOutput::error(format!("invalid `path`: {reason}")),
    };
    let offset = args.offset.unwrap_or(DEFAULT_OFFSET);
    if offset == 0 {
        return ToolOutput::error("`offset` must be at least 1");
    }
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > MAX_LIMIT {
        return ToolOutput::error(format!("`limit` must be between 1 and {MAX_LIMIT}"));
    }

    let bytes = match repo.read_file(&path, MAX_BLOB_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return ToolOutput::error(format!("file `{path}` was not found in the PR head tree"));
        }
        Err(RepoReadError::NotAFile(what)) => {
            return ToolOutput::error(format!(
                "cannot read `{path}`: it is {what}, not a regular file"
            ));
        }
        Err(RepoReadError::TooLarge { cap }) => {
            return ToolOutput::error(format!(
                "cannot read `{path}`: the file is larger than the {cap}-byte cap"
            ));
        }
        Err(err) => return ToolOutput::error(format!("cannot read `{path}`: {err}")),
    };

    let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
    if bytes[..sniff_len].contains(&0) {
        return ToolOutput::ok(format!(
            "{path}: binary file ({} bytes), not shown",
            bytes.len()
        ));
    }

    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return ToolOutput::ok(format!("{path}: empty file (0 lines)"));
    }
    if offset > lines.len() {
        return ToolOutput::ok(format!(
            "{path}: offset {offset} is past end of file ({} lines)",
            lines.len()
        ));
    }

    let start = offset - 1;
    let end = (start + limit).min(lines.len());
    let mut out = String::new();
    for (idx, line) in lines[start..end].iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!("{}: {line}", offset + idx));
    }
    if end < lines.len() {
        out.push_str(&format!(
            "\n[showing lines {offset}-{end} of {}; next offset: {}]",
            lines.len(),
            end + 1
        ));
    }
    ToolOutput::ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use plugin_api::{RepoFiles, RepoListing, ToolStatus};

    use super::*;

    struct MockRepo {
        files: BTreeMap<String, Result<Vec<u8>, RepoReadError>>,
    }

    impl RepoFiles for MockRepo {
        fn base_sha(&self) -> &str {
            "0000000000000000000000000000000000000001"
        }

        fn head_sha(&self) -> &str {
            "0000000000000000000000000000000000000002"
        }

        fn list_tree(&self, _prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
            Ok(RepoListing::new(Vec::new(), false))
        }

        fn read_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
            match self.files.get(path.as_str()) {
                Some(Ok(bytes)) if bytes.len() as u64 > cap => Err(RepoReadError::TooLarge { cap }),
                Some(Ok(bytes)) => Ok(Some(bytes.clone())),
                Some(Err(err)) => Err(err.clone()),
                None => Ok(None),
            }
        }
    }

    fn ctx_with(files: BTreeMap<String, Result<Vec<u8>, RepoReadError>>) -> ToolCtx {
        ToolCtx::new(16_384).with_repo(Arc::new(MockRepo { files }))
    }

    #[test]
    fn pages_lines_with_numbers_and_next_offset_trailer() {
        let content = (1..=5)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let ctx = ctx_with(BTreeMap::from([("src/a.rs".into(), Ok(content.into()))]));

        let first = run(&ctx, r#"{"path":"src/a.rs","offset":1,"limit":2}"#);
        assert_eq!(first.status, ToolStatus::Ok);
        assert_eq!(
            first.text,
            "1: line 1\n2: line 2\n[showing lines 1-2 of 5; next offset: 3]"
        );

        let last = run(&ctx, r#"{"path":"src/a.rs","offset":4,"limit":10}"#);
        assert_eq!(last.status, ToolStatus::Ok);
        assert_eq!(last.text, "4: line 4\n5: line 5");
    }

    #[test]
    fn reports_binary_not_a_file_missing_and_no_repo() {
        let ctx = ctx_with(BTreeMap::from([
            ("bin.dat".into(), Ok(b"ELF\0\x01\x02".to_vec())),
            (
                "link".into(),
                Err(RepoReadError::NotAFile("a symbolic link".into())),
            ),
        ]));

        let bin = run(&ctx, r#"{"path":"bin.dat"}"#);
        assert_eq!(bin.status, ToolStatus::Ok);
        assert!(bin.text.contains("binary file"), "{}", bin.text);

        let link = run(&ctx, r#"{"path":"link"}"#);
        assert_eq!(link.status, ToolStatus::Error);
        assert!(link.text.contains("symbolic link"), "{}", link.text);

        let missing = run(&ctx, r#"{"path":"missing.rs"}"#);
        assert_eq!(missing.status, ToolStatus::Error);
        assert!(missing.text.contains("not found"), "{}", missing.text);

        let no_repo = run(&ToolCtx::new(16_384), r#"{"path":"src/a.rs"}"#);
        assert_eq!(no_repo.status, ToolStatus::Error);
    }

    #[test]
    fn validates_path_offset_and_limit() {
        let ctx = ctx_with(BTreeMap::new());
        for bad in [
            r#"{"path":"../escape"}"#,
            r#"{"path":".git/config"}"#,
            r#"{"path":"a.rs","offset":0}"#,
            r#"{"path":"a.rs","limit":0}"#,
            r#"{"path":"a.rs","limit":1001}"#,
            r#"{"path":"a.rs","unknown":1}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
    }

    #[test]
    fn defaults_to_400_lines_and_accepts_up_to_1000() {
        let content = (1..=1200)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let ctx = ctx_with(BTreeMap::from([("big.txt".into(), Ok(content.into()))]));

        let default_page = run(&ctx, r#"{"path":"big.txt"}"#);
        assert_eq!(default_page.status, ToolStatus::Ok);
        assert!(default_page.text.starts_with("1: line 1\n"));
        assert!(default_page.text.contains("400: line 400\n"));
        assert!(
            default_page
                .text
                .ends_with("[showing lines 1-400 of 1200; next offset: 401]")
        );

        let large_page = run(&ctx, r#"{"path":"big.txt","limit":1000}"#);
        assert_eq!(large_page.status, ToolStatus::Ok);
        assert!(large_page.text.starts_with("1: line 1\n"));
        assert!(large_page.text.contains("1000: line 1000\n"));
        assert!(
            large_page
                .text
                .ends_with("[showing lines 1-1000 of 1200; next offset: 1001]")
        );
    }
}
