//! The `outline` Tool: lists the symbols of one file in the PR head tree, parsed with
//! tree-sitter. The parser lives in [`syntax`], apart from the tool. Another plugin cannot reuse
//! it until ADR-0003 invariant 3, which lets a plugin crate depend only on `plugin-api`, changes.

pub mod syntax;

use plugin_api::{
    API_VERSION, BoxFuture, Effect, Manifest, Plugin, PluginError, RepoPath, RepoReadError, Tool,
    ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use std::time::Duration;

use serde::Deserialize;

use crate::syntax::{Language, Outline, ParseError, Symbol};

pub const ID: &str = "outline";
pub const EFFECTS: &[Effect] = &[];

/// The largest blob that `outline` loads from the repository object database: the same cap as
/// `read` (1 MiB).
pub const MAX_BLOB_BYTES: u64 = 1024 * 1024;

/// How long `outline` may spend parsing and querying one file. Valid 1 MiB files take about
/// 0.4 s in a release build. Some short pathological files take minutes without a limit.
pub const PARSE_TIME_LIMIT: Duration = Duration::from_secs(2);

/// Bytes checked for a NUL byte to detect binary content, as `read` does.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// Longest symbol name shown, in characters. A longer name ends in `...`.
const MAX_NAME_CHARS: usize = 120;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutlineArgs {
    path: String,
}

/// Lists the symbols of one file in the PR head tree, with each symbol's line range and kind.
pub struct OutlineTool {
    manifest: Manifest,
}

impl OutlineTool {
    pub fn new() -> Self {
        OutlineTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for OutlineTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for OutlineTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for OutlineTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            // The `*_ranges_start_*` tests pin every case the start-line sentences describe.
            format!(
                "List the symbols of one file in the PR head tree: the line range, kind and name of \
                 each function, method, type and module, indented by nesting. Comments, Rust \
                 attributes and Python decorators sit above a symbol's start line. In JavaScript, \
                 TypeScript and TSX, a decorator sits on the start line or above it. An entry in a \
                 Go `type (...)` or `const (...)` group, and a variable that holds an arrow \
                 function, start at the name. Supported files: {}. Use it to see a file's \
                 structure, then `read` the lines you need.",
                supported_files()
            ),
            r#"{"type":"object","properties":{"path":{"type":"string","description":"Repository-relative file path"}},"required":["path"],"additionalProperties":false}"#,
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

/// The supported languages and their extensions, for the tool description and the error for an
/// unsupported file.
fn supported_files() -> String {
    Language::all()
        .map(|language| {
            let extensions: Vec<String> = language
                .extensions()
                .iter()
                .map(|extension| format!(".{extension}"))
                .collect();
            format!("{} ({})", language.name(), extensions.join(", "))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn run(ctx: &ToolCtx, raw_args: &str) -> ToolOutput {
    let Some(repo) = ctx.repo() else {
        return ToolOutput::error("no repository is open for this review");
    };
    let args: OutlineArgs = match serde_json::from_str(raw_args) {
        Ok(args) => args,
        Err(err) => return ToolOutput::error(format!("invalid arguments for `outline`: {err}")),
    };
    let path = match RepoPath::new(&args.path) {
        Ok(path) => path,
        Err(reason) => return ToolOutput::error(format!("invalid `path`: {reason}")),
    };
    let Some(language) = Language::for_path(path.as_str()) else {
        return ToolOutput::error(format!(
            "`outline` does not support the file type of `{path}`. Supported files: {}. Use \
             `read` for other files.",
            supported_files()
        ));
    };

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
        return ToolOutput::error(format!(
            "`outline` cannot parse `{path}` because it is a binary file"
        ));
    }

    let outline = match syntax::outline(language, &bytes, PARSE_TIME_LIMIT) {
        Ok(outline) => outline,
        Err(ParseError::TimedOut { .. }) => {
            return ToolOutput::error(format!(
                "`outline` stopped after {} s because `{path}` takes too long to parse. Use \
                 `read` to see the file.",
                PARSE_TIME_LIMIT.as_secs()
            ));
        }
        Err(err) => return ToolOutput::error(format!("cannot outline `{path}`: {err}")),
    };
    let bound = usize::try_from(ctx.output_bound()).unwrap_or(usize::MAX);
    ToolOutput::ok(render(&path, language, &outline, bound))
}

/// Formats the outline in whole lines that fit in `bound` bytes. When symbols do not fit, a
/// trailer gives the count shown and the line where the first missing symbol starts.
fn render(path: &RepoPath, language: Language, outline: &Outline, bound: usize) -> String {
    let symbols = &outline.symbols;
    let total = symbols.len();
    let mut header = match total {
        0 => format!("{path} ({}): no symbols found", language.name()),
        1 => format!("{path} ({}): 1 symbol", language.name()),
        n => format!("{path} ({}): {n} symbols", language.name()),
    };
    if outline.has_syntax_errors {
        header.push_str(". The file has syntax errors, so this list can miss symbols.");
    }
    let lines: Vec<String> = symbols.iter().map(symbol_line).collect();
    let full_len = header.len() + lines.iter().map(|line| 1 + line.len()).sum::<usize>();
    let mut out = header;
    if full_len <= bound {
        for line in &lines {
            out.push('\n');
            out.push_str(line);
        }
        return out;
    }
    for (index, (symbol, line)) in symbols.iter().zip(&lines).enumerate() {
        let trailer_if_cut_after = symbols
            .get(index + 1)
            .map(|next| trailer(index + 1, total, next.start_line))
            .unwrap_or_default();
        let needed = out.len() + 1 + line.len() + trailer_if_cut_after.len();
        if needed > bound {
            out.push_str(&trailer(index, total, symbol.start_line));
            break;
        }
        out.push('\n');
        out.push_str(line);
    }
    // Only a bound too small for the header and the trailer gets here; cut to fit.
    if out.len() > bound {
        let mut end = bound;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

fn symbol_line(symbol: &Symbol) -> String {
    let mut name: String = symbol.name.chars().take(MAX_NAME_CHARS).collect();
    if name.len() < symbol.name.len() {
        name.push_str("...");
    }
    format!(
        "{:indent$}{}-{} {} {name}",
        "",
        symbol.start_line,
        symbol.end_line,
        symbol.kind,
        indent = symbol.depth * 2
    )
}

fn trailer(shown: usize, total: usize, next_line: usize) -> String {
    format!(
        "\n[showing {shown} of {total} symbols. The rest start at line {next_line} and do not fit \
         the output bound. Use `read` with `offset` {next_line} to see them.]"
    )
}

#[cfg(test)]
mod tests;
