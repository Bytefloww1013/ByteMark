//! The `outline` Tool: lists the symbols of one file in the PR head tree, parsed with
//! tree-sitter. The parser lives in the shared leaf crate `shared-syntax`, apart from the tool,
//! so that another plugin can reuse it (ADR-0003 invariant 3).

use plugin_api::{
    API_VERSION, BoxFuture, Effect, Manifest, OutputRedactor, Plugin, PluginError, RepoPath,
    RepoReadError, Tool, ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use std::time::Duration;

use serde::Deserialize;

use shared_syntax::{Language, MAX_NAME_CHARS, Outline, ParseError, Symbol};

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
            // The `*_ranges_start_*` tests of `shared-syntax` pin every case that the start-line
            // sentences describe.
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

    let outline = match shared_syntax::outline(language, &bytes, PARSE_TIME_LIMIT) {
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
    render(&path, language, &outline, bound, ctx.output_redactor())
}

/// Formats the outline in whole lines that fit in `bound` bytes. When symbols do not fit, a
/// trailer gives the count shown and the line where the first missing symbol starts. It formats
/// only the lines that fit and the first one that does not, so its time and memory follow `bound`
/// and the number of symbols, not the indentation of deeply nested symbols.
fn render(
    path: &RepoPath,
    language: Language,
    outline: &Outline,
    bound: usize,
    redactor: Option<&dyn OutputRedactor>,
) -> ToolOutput {
    let symbols = &outline.symbols;
    let total = symbols.len();
    let mut out = match total {
        0 => format!("{path} ({}): no symbols found", language.name()),
        1 => format!("{path} ({}): 1 symbol", language.name()),
        n => format!("{path} ({}): {n} symbols", language.name()),
    };
    if outline.has_syntax_errors {
        out.push_str(". The file has syntax errors, so this list can miss symbols.");
    }
    let header_len = out.len();
    // `ends[i]` is the length of `out` once it holds line `i`.
    let mut ends: Vec<usize> = Vec::new();
    // Where each cut name ends in `out`.
    let mut cuts: Vec<usize> = Vec::new();
    let mut first_missing = None;
    for (index, symbol) in symbols.iter().enumerate() {
        // A line is at least as long as its indent, so a line whose indent alone does not fit is
        // never formatted.
        let indent = symbol.depth.saturating_mul(2);
        if out.len().saturating_add(1).saturating_add(indent) > bound {
            first_missing = Some(index);
            break;
        }
        let (line, cut) = symbol_line(symbol, redactor);
        if out.len() + 1 + line.len() > bound {
            first_missing = Some(index);
            break;
        }
        out.push('\n');
        cuts.extend(cut.map(|cut| out.len() + cut));
        out.push_str(&line);
        ends.push(out.len());
    }
    if let Some(missing) = first_missing {
        // Show the lines before the first one that does not fit together with the trailer that
        // would follow it.
        let shown = (0..missing)
            .find(|&i| ends[i] + trailer(i + 1, total, symbols[i + 1].start_line).len() > bound)
            .unwrap_or(missing);
        out.truncate(if shown == 0 {
            header_len
        } else {
            ends[shown - 1]
        });
        cuts.retain(|&cut| cut < out.len());
        out.push_str(&trailer(shown, total, symbols[shown].start_line));
    }
    // Only a bound too small for the header and the trailer gets here; cut to fit.
    if out.len() > bound {
        out = cut_text(&out, bound, false, redactor);
        cuts = vec![out.len()];
    }
    ToolOutput::ok(out).with_cuts(cuts)
}

/// The line for `symbol`. A name longer than [`MAX_NAME_CHARS`] characters keeps that many and ends
/// in `...`; the second value is then the length of the line before `...`.
fn symbol_line(symbol: &Symbol, redactor: Option<&dyn OutputRedactor>) -> (String, Option<usize>) {
    let mut line = format!(
        "{:indent$}{}-{} {} ",
        "",
        symbol.start_line,
        symbol.end_line,
        symbol.kind,
        indent = symbol.depth * 2
    );
    let Some((end, _)) = symbol.name.char_indices().nth(MAX_NAME_CHARS) else {
        line.push_str(&symbol.name);
        return (line, None);
    };
    line.push_str(&cut_text(
        &symbol.name,
        end,
        symbol.name_truncated,
        redactor,
    ));
    let cut = line.len();
    line.push_str("...");
    (line, Some(cut))
}

/// The start of `text`, at most `end` bytes. A held secret that lies across `end` is redacted
/// first, so no part of it stays. `truncated` says that more text followed `text`.
fn cut_text(
    text: &str,
    end: usize,
    truncated: bool,
    redactor: Option<&dyn OutputRedactor>,
) -> String {
    match redactor {
        Some(redactor) => {
            redactor
                .finalize_bounded(text.as_bytes(), end, truncated)
                .text
        }
        None => {
            let end = (0..=end).rev().find(|&end| text.is_char_boundary(end));
            text[..end.unwrap_or(0)].to_string()
        }
    }
}

fn trailer(shown: usize, total: usize, next_line: usize) -> String {
    format!(
        "\n[showing {shown} of {total} symbols. The rest start at line {next_line} and do not fit \
         the output bound. Use `read` with `offset` {next_line} to see them.]"
    )
}

#[cfg(test)]
mod tests;
