//! The `code-graph` Tool: finds symbols by name in the PR head tree and returns their source,
//! their callers and callees, and the call paths between them. The first call indexes the head
//! tree in memory with the shared leaf crate `shared-syntax`; later calls in the same review
//! reuse that index (ADR-0003 invariant 3).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use plugin_api::{
    API_VERSION, BoxFuture, Effect, Manifest, OutputRedactor, Plugin, PluginError, RepoFiles,
    RepoPath, Tool, ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use serde::Deserialize;
use shared_syntax::{MAX_NAME_CHARS, supported_files};

mod graph;
mod out;
mod source;

use graph::{Limits, NONE, RepoIndex, Stop};
use out::{Entry, Out, PassThrough, char_cut, shown_name};
use source::{Source, read_excerpts, source_text};

pub const ID: &str = "code-graph";
pub const EFFECTS: &[Effect] = &[];

/// One deadline for the whole index: the tree listing, every read and every parse. A PR author
/// controls every parsed file and can make one file take minutes, so a limit per file would let
/// many such files add up. In a release build, 64 MiB of Go source ([`MAX_INDEX_SOURCE_BYTES`])
/// takes about 13 s and this repository under 1 s. Past the limit the index is partial and says
/// so.
pub const INDEX_TIME_LIMIT: Duration = Duration::from_secs(20);

/// The largest file indexed: the cap that `read` and `outline` use. Larger files are mostly
/// generated or vendored, and the parse of a hostile file grows in memory with its size: one
/// 1 MiB TypeScript file of `a<` raised the peak memory of a release build by 1.3 GiB, as it
/// does for `outline`. Files are parsed one at a time, so that peak does not add up.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// The most files indexed. It bounds the reads and the per-file cost of a tree of many tiny
/// files: 20,000 small files took about 1 s and 10 MiB in a release build. The tree listing
/// itself stops at the kernel's cap.
pub const MAX_FILES: usize = 20_000;

/// The most source bytes indexed, summed over files. Parsing and querying run at about 5 MB/s
/// in a release build, so this many bytes fit in [`INDEX_TIME_LIMIT`].
pub const MAX_INDEX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

/// The most definitions kept. Each costs about 50 bytes plus its name, so the cap bounds the
/// index's memory when a PR adds many small files full of definitions: a tree that reaches it
/// raised the peak memory of a release build by 133 MiB.
pub const MAX_DEFINITIONS: usize = 500_000;

/// The most call sites kept. Each costs 16 bytes plus 8 in the lookups, and a 1 MiB file of
/// `a();` holds about 260,000 of them, so the cap bounds the index's memory: a tree that reaches
/// it raised the peak memory of a release build by 317 MiB, most of it the parse of one file.
pub const MAX_CALL_SITES: usize = 2_000_000;

/// The most names one call may ask for. Each pair of names gets a call path search, and every
/// name gets its definitions and callers, so more names would not fit the output bound.
pub const MAX_NAMES: usize = 8;

/// The most calls in a call path. Every link is a name match, so a longer chain of name matches
/// is more likely to join unrelated code than to show a real path.
pub const MAX_PATH_CALLS: usize = 6;

/// The most call paths shown in one result, fewest calls first. A path takes up to
/// [`MAX_PATH_CALLS`] + 1 lines; this many fit in a small part of the default 50 KiB output bound.
pub const MAX_CALL_PATHS: usize = 16;

/// Files read in one `read_files_batch` call while indexing. Small batches keep few file bodies
/// in memory at once and let the index stop near its deadline.
pub(crate) const READ_BATCH_FILES: usize = 256;

/// Definitions of one name shown with their source. More are listed by location only.
const MAX_SHOWN_DEFINITIONS: usize = 10;

/// Further definitions of one name listed by location, past [`MAX_SHOWN_DEFINITIONS`].
const MAX_LISTED_DEFINITIONS: usize = 40;

/// The most source bytes shown for one definition: a sixth of the default 50 KiB output bound,
/// so that one long definition leaves room for the others and for the callers.
///
/// It also bounds the memory that one query adds to the index. A query reads the files of one
/// name's shown definitions at a time, in one batch: at most [`MAX_SHOWN_DEFINITIONS`] files of
/// at most [`MAX_FILE_BYTES`], so 10 MiB. From each file it keeps only [`MAX_EXCERPT_BYTES`] from
/// the start of each shown definition and the redactor's lookahead after them, and it drops the
/// files before it formats anything. Once the output is full, it reads, splits and formats
/// nothing more. So one query adds at most 10 MiB of file bodies at a time, plus its output.
const MAX_SHOWN_SOURCE_BYTES: usize = 8 * 1024;

/// The bytes kept from the start of a shown definition: enough for [`MAX_SHOWN_SOURCE_BYTES`] of
/// text, and 4 more, so that the last character shown decodes as it does in the whole file.
const MAX_EXCERPT_BYTES: usize = MAX_SHOWN_SOURCE_BYTES + 4;

/// The most callers listed for one called name, and the most calls listed for one definition.
const MAX_LISTED_CALLS: usize = 40;

/// The most definitions named on the line of one call.
const MAX_LISTED_TARGETS: usize = 3;

/// How long one query may take to read the files of its shown definitions, over all its names.
const SOURCE_READ_TIME_LIMIT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeGraphArgs {
    symbols: Vec<String>,
    path: Option<String>,
}

/// The checked arguments of one call.
struct Query {
    names: Vec<String>,
    prefix: Option<RepoPath>,
}

impl Query {
    fn new(args: CodeGraphArgs) -> Result<Query, String> {
        if args.symbols.is_empty() || args.symbols.len() > MAX_NAMES {
            return Err(format!(
                "`symbols` must list 1 to {MAX_NAMES} names, not {}",
                args.symbols.len()
            ));
        }
        let mut names: Vec<String> = Vec::new();
        for name in args.symbols {
            if name.trim().is_empty() {
                return Err("`symbols` holds an empty name".to_string());
            }
            if name.chars().count() > MAX_NAME_CHARS + "...".len() {
                return Err(format!(
                    "`symbols` holds a name longer than {MAX_NAME_CHARS} characters"
                ));
            }
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let prefix = match args.path {
            None => None,
            Some(path) => {
                Some(RepoPath::new(&path).map_err(|reason| format!("invalid `path`: {reason}"))?)
            }
        };
        Ok(Query { names, prefix })
    }
}

/// Finds symbols by name in the PR head tree, with their source, callers, callees and the call
/// paths between them.
pub struct CodeGraphTool {
    manifest: Manifest,
    /// The index of the head tree that the last call indexed. The first call of a review builds
    /// it; a call for another head commit replaces it. The lock is held while it builds, so a
    /// second call waits for that index instead of building its own.
    index: Mutex<Option<Arc<RepoIndex>>>,
}

impl CodeGraphTool {
    pub fn new() -> Self {
        CodeGraphTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
            index: Mutex::new(None),
        }
    }

    /// The index of `repo`'s head tree: the kept one when it is for the same head commit,
    /// otherwise a new one. A tree that cannot be listed gives an error and keeps nothing, so a
    /// later call tries again.
    fn index_for(&self, repo: &dyn RepoFiles) -> Result<Arc<RepoIndex>, String> {
        let mut kept = self.index.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = kept.as_ref().filter(|index| index.head == repo.head_sha()) {
            return Ok(Arc::clone(index));
        }
        let index = graph::build(repo, Instant::now() + INDEX_TIME_LIMIT, Limits::TOOL)
            .map_err(|err| format!("`code-graph` cannot list the PR head tree: {err}"))?;
        let index = Arc::new(index);
        *kept = Some(Arc::clone(&index));
        Ok(index)
    }

    fn run(&self, ctx: &ToolCtx, raw_args: &str) -> ToolOutput {
        let Some(repo) = ctx.repo() else {
            return ToolOutput::error("no repository is open for this review");
        };
        let args: CodeGraphArgs = match serde_json::from_str(raw_args) {
            Ok(args) => args,
            Err(err) => {
                return ToolOutput::error(format!("invalid arguments for `code-graph`: {err}"));
            }
        };
        let query = match Query::new(args) {
            Ok(query) => query,
            Err(reason) => return ToolOutput::error(reason),
        };
        let index = match self.index_for(repo) {
            Ok(index) => index,
            Err(reason) => return ToolOutput::error(reason),
        };
        let bound = usize::try_from(ctx.output_bound()).unwrap_or(usize::MAX);
        ToolOutput::ok(render(repo, &index, &query, bound, ctx.output_redactor()))
    }
}

impl Default for CodeGraphTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for CodeGraphTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for CodeGraphTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            format!(
                "Find definitions by name in the PR head tree, with their callers, their \
                 callees and the call paths between them. For each name it returns the source of \
                 its first {MAX_SHOWN_DEFINITIONS} definitions, the location of up to \
                 {MAX_LISTED_DEFINITIONS} more, up to {MAX_LISTED_CALLS} callers per called \
                 name, and up to {MAX_LISTED_CALLS} calls inside each shown definition. A shown \
                 definition has its kind, path, line range and up to {MAX_SHOWN_SOURCE_BYTES} \
                 bytes of source, numbered as `read` numbers lines. For two or more names it \
                 also returns the shortest call path between each pair, of up to \
                 {MAX_PATH_CALLS} calls, and at most {MAX_CALL_PATHS} paths, fewest calls first. \
                 Every link is a name match. Only an identifier gives a name, so a string, number \
                 or computed name links nothing. Tree-sitter gives names, not types, so a call \
                 links to every definition of the called name, and the output says how many \
                 there are. Calls inside Rust macro arguments and Go calls with one type \
                 argument, such as `Map[int](x)`, are not seen. The first call indexes the whole \
                 tree, which can take up to {} s. Later calls reuse the index. The output says \
                 when the index is partial and what it left out, so an empty list of callers is \
                 not proof that nothing calls a name. When the output reaches its bound, it ends \
                 with what it left out. Supported files: {}.",
                INDEX_TIME_LIMIT.as_secs(),
                supported_files()
            ),
            format!(
                r#"{{"type":"object","properties":{{"symbols":{{"type":"array","items":{{"type":"string"}},"minItems":1,"maxItems":{MAX_NAMES},"description":"Names as the code calls them, such as `parse` or `Counter`, or as `outline` lists them. Give two or more to get the call paths between them."}},"path":{{"type":"string","description":"Optional repository-relative directory or file. Only definitions there match the names; callers and callees still come from the whole tree."}}}},"required":["symbols"],"additionalProperties":false}}"#
            ),
        )
    }

    fn call<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
        Box::pin(async move { Ok(self.run(ctx, &call.arguments)) })
    }
}

/// `n` with the singular or the plural noun.
fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// The line that ends a cut list: `  and n more` with the singular or the plural noun.
fn more(n: usize, one: &str, many: &str) -> String {
    format!("  and {n} more {}\n", if n == 1 { one } else { many })
}

/// The header: what was asked, what the index holds, and what it left out.
fn header(index: &RepoIndex, query: &Query) -> String {
    let names: Vec<String> = query.names.iter().map(|name| format!("`{name}`")).collect();
    // The head is a commit id in hex, which holds no secret, so its cut needs no redactor.
    let head = char_cut(&index.head, 12);
    let mut out = format!(
        "code-graph for {} in the PR head tree at {head}. The index holds {}, {} and {}.\n\
         Every link is a name match. Tree-sitter gives names, not types, so a call links to \
         every definition of the called name.\n",
        names.join(", "),
        count(index.files.len(), "file", "files"),
        count(index.definitions.len(), "definition", "definitions"),
        count(index.calls.len(), "call site", "call sites"),
    );
    let coverage = &index.coverage;
    if coverage.partial() {
        let mut missing: Vec<String> = Vec::new();
        let mut add = |n: usize, one: &str, many: &str| {
            if n > 0 {
                missing.push(count(n, one, many));
            }
        };
        add(
            coverage.other_languages,
            "file in another language",
            "files in other languages",
        );
        add(
            coverage.too_large,
            &format!("file over {MAX_FILE_BYTES} bytes"),
            &format!("files over {MAX_FILE_BYTES} bytes"),
        );
        add(coverage.binary, "binary file", "binary files");
        add(
            coverage.unreadable,
            "file that could not be read",
            "files that could not be read",
        );
        add(
            coverage.unparsable,
            "file that could not be parsed",
            "files that could not be parsed",
        );
        add(
            coverage.symlinks,
            "symbolic link, never followed",
            "symbolic links, never followed",
        );
        add(
            coverage.submodules,
            "submodule, never entered",
            "submodules, never entered",
        );
        add(
            coverage.other_entries,
            "other tree entry",
            "other tree entries",
        );
        for cut in &coverage.cuts {
            let why = match &cut.stop {
                Stop::TimeLimit => format!(
                    "because indexing reached its {} s time limit",
                    INDEX_TIME_LIMIT.as_secs()
                ),
                Stop::Files => format!("past the cap of {} files", index.limits.files),
                Stop::SourceBytes => {
                    format!("past the cap of {} source bytes", index.limits.source_bytes)
                }
                Stop::Definitions => {
                    format!("past the cap of {} definitions", index.limits.definitions)
                }
                Stop::CallSites => {
                    format!("past the cap of {} call sites", index.limits.call_sites)
                }
                Stop::ReadFailed(reason) => format!("after a read failed: {reason}"),
            };
            missing.push(format!(
                "{} {why}",
                count(
                    cut.files,
                    "file in a supported language",
                    "files in supported languages"
                )
            ));
        }
        if coverage.listing_truncated {
            missing.push("every file past the size cap of the tree listing".to_string());
        }
        out.push_str(&format!(
            "The index is partial. Not indexed: {}. A caller, callee or path in those files is \
             missing, so an empty list is not proof.\n",
            missing.join("; ")
        ));
    } else {
        out.push_str("Every file in the tree is indexed.\n");
    }
    if coverage.with_syntax_errors > 0 {
        out.push_str(&format!(
            "{} syntax errors, so the index can miss definitions and calls in {}.\n",
            count(
                coverage.with_syntax_errors,
                "indexed file has",
                "indexed files have"
            ),
            if coverage.with_syntax_errors == 1 {
                "it"
            } else {
                "them"
            }
        ));
    }
    out
}

/// `kind name at path:start-end`.
fn place(index: &RepoIndex, definition: u32, redactor: &dyn OutputRedactor) -> String {
    let definition = &index.definitions[definition as usize];
    format!(
        "{} {} at {}:{}-{}",
        definition.kind,
        shown_name(redactor, &definition.name),
        index.path(definition.file),
        definition.start_line,
        definition.end_line
    )
}

/// A definition with its source, numbered as `read` numbers lines, and the calls inside it.
fn definition_entry(
    index: &RepoIndex,
    source: &Source,
    id: u32,
    redactor: &dyn OutputRedactor,
) -> String {
    let definition = &index.definitions[id as usize];
    let mut out = format!("\n{}\n", place(index, id, redactor));
    match source {
        Ok(excerpt) => out.push_str(&source_text(
            excerpt,
            definition.start_line as usize,
            definition.end_line as usize,
            redactor,
        )),
        Err(reason) => out.push_str(&format!("[source not shown: {reason}]\n")),
    }
    let calls = index.calls_from(id);
    if calls.is_empty() {
        out.push_str("Calls from it: none found.\n");
        return out;
    }
    out.push_str(&format!("Calls from it ({}):\n", calls.len()));
    for &call in calls.iter().take(MAX_LISTED_CALLS) {
        let call = &index.calls[call as usize];
        let targets = index.definitions_named(call.callee);
        let reaches = match targets {
            [] => "no definition in the index".to_string(),
            [only] => place(index, *only, redactor),
            many => {
                let first: Vec<String> = many
                    .iter()
                    .take(MAX_LISTED_TARGETS)
                    .map(|&target| {
                        let target = &index.definitions[target as usize];
                        format!("{}:{}", index.path(target.file), target.start_line)
                    })
                    .collect();
                let more = many.len().saturating_sub(MAX_LISTED_TARGETS);
                let tail = if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                };
                format!("{} definitions: {}{tail}", many.len(), first.join(", "))
            }
        };
        out.push_str(&format!(
            "  line {} `{}`: {reaches}\n",
            call.line,
            shown_name(redactor, index.name(call.callee))
        ));
    }
    if calls.len() > MAX_LISTED_CALLS {
        out.push_str(&more(calls.len() - MAX_LISTED_CALLS, "call", "calls"));
    }
    out
}

/// The call sites that call the name `name`, with the definition that holds each one.
fn callers_entry(index: &RepoIndex, name: u32, redactor: &dyn OutputRedactor) -> String {
    let calls = index.calls_to(name);
    let mut out = format!(
        "\nCallers of `{}` ({}, matched by name):\n",
        shown_name(redactor, index.name(name)),
        count(calls.len(), "call site", "call sites")
    );
    if calls.is_empty() {
        out.push_str("  none found in the index\n");
    }
    for &call in calls.iter().take(MAX_LISTED_CALLS) {
        let call = &index.calls[call as usize];
        let holder = if call.caller == NONE {
            "at the top level of the file".to_string()
        } else {
            format!("in {}", place(index, call.caller, redactor))
        };
        out.push_str(&format!(
            "  {}:{} {holder}\n",
            index.path(call.file),
            call.line
        ));
    }
    if calls.len() > MAX_LISTED_CALLS {
        out.push_str(&more(
            calls.len() - MAX_LISTED_CALLS,
            "call site",
            "call sites",
        ));
    }
    out
}

/// A call path, one line per step.
fn path_entry(
    index: &RepoIndex,
    from: &str,
    to: &str,
    steps: &[graph::Step],
    redactor: &dyn OutputRedactor,
) -> String {
    let mut out = format!(
        "`{from}` -> `{to}`, {}:\n",
        count(steps.len() - 1, "call", "calls")
    );
    for step in steps {
        match step.call {
            None => out.push_str(&format!("  {}\n", place(index, step.definition, redactor))),
            Some(call) => {
                let call = &index.calls[call as usize];
                out.push_str(&format!(
                    "  {}:{} calls `{}`: {}\n",
                    index.path(call.file),
                    call.line,
                    shown_name(redactor, index.name(call.callee)),
                    place(index, step.definition, redactor)
                ));
            }
        }
    }
    out
}

fn render(
    repo: &dyn RepoFiles,
    index: &RepoIndex,
    query: &Query,
    bound: usize,
    redactor: Option<&dyn OutputRedactor>,
) -> String {
    let redactor = redactor.unwrap_or(&PassThrough);
    let prefix = query.prefix.as_ref();
    let found: Vec<Vec<u32>> = query
        .names
        .iter()
        .map(|name| index.lookup(name, prefix))
        .collect();
    let mut out = Out::new(bound, &query.names, header(index, query), redactor);

    if query.names.len() > 1 {
        let mut no_path: Vec<String> = Vec::new();
        let mut paths: Vec<(usize, usize, Vec<graph::Step>)> = Vec::new();
        for (from, sources) in found.iter().enumerate() {
            let targets: Vec<Vec<u32>> = found
                .iter()
                .enumerate()
                .map(|(to, definitions)| {
                    if to == from {
                        Vec::new()
                    } else {
                        definitions.clone()
                    }
                })
                .collect();
            let shortest = index.shortest_paths(sources, &targets, MAX_PATH_CALLS);
            for (to, path) in shortest.into_iter().enumerate() {
                if to == from {
                    continue;
                }
                match path {
                    None => {
                        no_path.push(format!("`{}` -> `{}`", query.names[from], query.names[to]))
                    }
                    Some(steps) => paths.push((from, to, steps)),
                }
            }
        }
        // Fewest calls first, then in the order of the names asked for, and only then the cap:
        // a short path of the last pair is never dropped for a long path of the first.
        paths.sort_by_key(|(from, to, steps)| (steps.len(), *from, *to));
        let over_cap = paths.len().saturating_sub(MAX_CALL_PATHS);
        paths.truncate(MAX_CALL_PATHS);
        // The heading and the pairs without a path come first: they are short, and they say
        // what the paths below cover.
        out.push(Entry::PathSummary, None, || {
            let mut heading = format!(
                "\nCall paths, shortest first, of up to {}:\n",
                count(MAX_PATH_CALLS, "call", "calls")
            );
            if !no_path.is_empty() {
                heading.push_str(&format!(
                    "No path of up to {}: {}.\n",
                    count(MAX_PATH_CALLS, "call", "calls"),
                    no_path.join(", ")
                ));
            }
            if over_cap > 0 {
                heading.push_str(&format!(
                    "{} not shown: at most {MAX_CALL_PATHS} are shown, fewest calls first.\n",
                    count(over_cap, "more path is", "more paths are")
                ));
            }
            heading
        });
        for (from, to, steps) in &paths {
            out.push(Entry::Path, None, || {
                path_entry(
                    index,
                    &query.names[*from],
                    &query.names[*to],
                    steps,
                    redactor,
                )
            });
        }
    }

    let read_deadline = Instant::now() + SOURCE_READ_TIME_LIMIT;
    let lookahead = redactor.lookahead_bytes();
    let under = prefix
        .map(|prefix| format!(" under `{prefix}`"))
        .unwrap_or_default();
    for (position, (name, definitions)) in query.names.iter().zip(&found).enumerate() {
        let name_at = Some(position);
        out.push(Entry::NameHeading, name_at, || {
            if definitions.is_empty() {
                let elsewhere = match prefix {
                    Some(_) => index.lookup(name, None).len(),
                    None => 0,
                };
                let note = if elsewhere > 0 {
                    format!(
                        " ({} elsewhere)",
                        count(elsewhere, "definition", "definitions")
                    )
                } else {
                    String::new()
                };
                format!("\n`{name}`: no definition in the index{under}{note}.\n")
            } else {
                format!(
                    "\n`{name}`: {}{under}.\n",
                    count(definitions.len(), "definition", "definitions")
                )
            }
        });
        let shown = &definitions[..definitions.len().min(MAX_SHOWN_DEFINITIONS)];
        // Read this name's files only while the output has room. `push` formats an entry only
        // then too, so whenever an entry below runs, `sources` holds one item per shown
        // definition.
        let sources = if out.full {
            Vec::new()
        } else {
            read_excerpts(repo, index, shown, read_deadline, lookahead)
        };
        for (shown_at, &definition) in shown.iter().enumerate() {
            out.push(Entry::Definition, name_at, || {
                definition_entry(index, &sources[shown_at], definition, redactor)
            });
        }
        if definitions.len() > MAX_SHOWN_DEFINITIONS {
            out.push(Entry::MoreDefinitions, name_at, || {
                let rest = &definitions[MAX_SHOWN_DEFINITIONS..];
                let mut text = format!(
                    "\nMore definitions of `{name}`, without source ({}):\n",
                    rest.len()
                );
                for &definition in rest.iter().take(MAX_LISTED_DEFINITIONS) {
                    text.push_str(&format!("  {}\n", place(index, definition, redactor)));
                }
                if rest.len() > MAX_LISTED_DEFINITIONS {
                    text.push_str(&more(
                        rest.len() - MAX_LISTED_DEFINITIONS,
                        "definition",
                        "definitions",
                    ));
                }
                text
            });
        }
        // The callers of each name that reaches these definitions, or of the name itself when
        // nothing defines it.
        let mut call_names: Vec<u32> = definitions
            .iter()
            .map(|&definition| index.definitions[definition as usize].call_name)
            .filter(|&id| id != NONE)
            .collect();
        if call_names.is_empty()
            && let Some(id) = index.name_id(name)
        {
            call_names.push(id);
        }
        call_names.sort_unstable();
        call_names.dedup();
        for call_name in call_names {
            out.push(Entry::Callers, name_at, || {
                callers_entry(index, call_name, redactor)
            });
        }
    }
    out.finish()
}

#[cfg(test)]
mod tests;
