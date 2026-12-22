//! Parses one source file with tree-sitter and lists its symbols and call sites.
//!
//! This is a shared leaf crate (ADR-0003 invariant 3). A plugin crate may depend on it. It
//! depends on no plugin crate, not on `review-kernel` and not on `plugin-api`, does no I/O and
//! declares no tool. The crate exports what its two users need: [`outline`] for the `outline`
//! tool, [`index`] for the `code-graph` tool, and [`supported_files`] for the description of
//! each. [`outline`] and [`index`] each parse a file once. No tree-sitter type is public.
//!
//! The parse and the queries stop at a deadline, because some short inputs take minutes:
//! querying 1 MiB of `{` in a release build takes about 12 minutes. The deadline limits time
//! only. It does not limit memory, and it cannot stop a loop inside a grammar's C scanner.
//!
//! Each language has one symbol query. A query names each definition node with a capture named
//! for its [`SymbolKind`] (`@function`, `@struct`, ...) and the node that holds its name with
//! `@name`. Two optional captures add to the name: `@impl.trait` (Rust `impl Trait for Type`) and
//! `@method.receiver` (a Go method's receiver). When two patterns match the same definition, the
//! pattern that comes first in the query wins.
//!
//! Each language also has one call query, used by [`index`] only. It captures the name that a
//! call, a method call or a constructor call names with `@call`. Tree-sitter gives names, not
//! types, so a call site records the called name and nothing about which definition it reaches.
//! Both a definition's call name and a call's name come from an identifier node only, so a
//! string, number or computed name gives no name and joins nothing.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::{ControlFlow, Range};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use streaming_iterator::StreamingIterator;
use tree_sitter::{
    Node, ParseOptions, ParseState, Parser, Query, QueryCursor, QueryCursorOptions,
    QueryCursorState, Tree,
};

/// A language that this build can parse.
#[derive(Clone, Copy)]
pub struct Language(&'static Spec);

struct Spec {
    name: &'static str,
    extensions: &'static [&'static str],
    grammar: fn() -> tree_sitter::Language,
    query: &'static str,
    /// The compiled query, built on first use and kept for the life of the process.
    compiled: &'static CompiledCell,
    calls: &'static str,
    /// The compiled call query, built on first use and kept for the life of the process.
    compiled_calls: &'static CallsCell,
}

/// A compiled symbol query and the role of each of its captures.
struct Compiled {
    query: Query,
    roles: Vec<Role>,
}

type CompiledCell = OnceLock<Result<Compiled, ParseError>>;
type CallsCell = OnceLock<Result<Query, ParseError>>;

#[cfg(feature = "go")]
static GO_COMPILED: CompiledCell = OnceLock::new();
#[cfg(feature = "go")]
static GO_CALLS_COMPILED: CallsCell = OnceLock::new();
#[cfg(feature = "javascript")]
static JAVASCRIPT_COMPILED: CompiledCell = OnceLock::new();
#[cfg(feature = "javascript")]
static JAVASCRIPT_CALLS_COMPILED: CallsCell = OnceLock::new();
#[cfg(feature = "python")]
static PYTHON_COMPILED: CompiledCell = OnceLock::new();
#[cfg(feature = "python")]
static PYTHON_CALLS_COMPILED: CallsCell = OnceLock::new();
#[cfg(feature = "rust")]
static RUST_COMPILED: CompiledCell = OnceLock::new();
#[cfg(feature = "rust")]
static RUST_CALLS_COMPILED: CallsCell = OnceLock::new();
#[cfg(feature = "typescript")]
static TYPESCRIPT_COMPILED: CompiledCell = OnceLock::new();
#[cfg(feature = "typescript")]
static TYPESCRIPT_CALLS_COMPILED: CallsCell = OnceLock::new();
#[cfg(feature = "typescript")]
static TSX_COMPILED: CompiledCell = OnceLock::new();
#[cfg(feature = "typescript")]
static TSX_CALLS_COMPILED: CallsCell = OnceLock::new();

static SPECS: &[Spec] = &[
    #[cfg(feature = "go")]
    Spec {
        name: "Go",
        extensions: &["go"],
        grammar: || tree_sitter_go::LANGUAGE.into(),
        query: GO,
        compiled: &GO_COMPILED,
        calls: GO_CALLS,
        compiled_calls: &GO_CALLS_COMPILED,
    },
    #[cfg(feature = "javascript")]
    Spec {
        name: "JavaScript",
        extensions: &["js", "jsx", "mjs", "cjs"],
        grammar: || tree_sitter_javascript::LANGUAGE.into(),
        query: JAVASCRIPT,
        compiled: &JAVASCRIPT_COMPILED,
        calls: SCRIPT_CALLS,
        compiled_calls: &JAVASCRIPT_CALLS_COMPILED,
    },
    #[cfg(feature = "python")]
    Spec {
        name: "Python",
        extensions: &["py", "pyi"],
        grammar: || tree_sitter_python::LANGUAGE.into(),
        query: PYTHON,
        compiled: &PYTHON_COMPILED,
        calls: PYTHON_CALLS,
        compiled_calls: &PYTHON_CALLS_COMPILED,
    },
    #[cfg(feature = "rust")]
    Spec {
        name: "Rust",
        extensions: &["rs"],
        grammar: || tree_sitter_rust::LANGUAGE.into(),
        query: RUST,
        compiled: &RUST_COMPILED,
        calls: RUST_CALLS,
        compiled_calls: &RUST_CALLS_COMPILED,
    },
    #[cfg(feature = "typescript")]
    Spec {
        name: "TypeScript",
        extensions: &["ts", "mts", "cts"],
        grammar: || tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        query: TYPESCRIPT,
        compiled: &TYPESCRIPT_COMPILED,
        calls: SCRIPT_CALLS,
        compiled_calls: &TYPESCRIPT_CALLS_COMPILED,
    },
    #[cfg(feature = "typescript")]
    Spec {
        name: "TSX",
        extensions: &["tsx"],
        grammar: || tree_sitter_typescript::LANGUAGE_TSX.into(),
        query: TYPESCRIPT,
        compiled: &TSX_COMPILED,
        calls: SCRIPT_CALLS,
        compiled_calls: &TSX_CALLS_COMPILED,
    },
];

impl Language {
    /// Every language that this build can parse.
    pub fn all() -> impl Iterator<Item = Language> {
        SPECS.iter().map(Language)
    }

    /// The language of a repository path, from its file extension (case ignored).
    pub fn for_path(path: &str) -> Option<Language> {
        let file_name = path.rsplit('/').next()?;
        let (_, extension) = file_name.rsplit_once('.')?;
        Language::all().find(|language| {
            language
                .extensions()
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
    }

    pub fn name(self) -> &'static str {
        self.0.name
    }

    pub fn extensions(self) -> &'static [&'static str] {
        self.0.extensions
    }

    /// The tree-sitter grammar.
    fn grammar(self) -> tree_sitter::Language {
        (self.0.grammar)()
    }
}

impl fmt::Debug for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a symbol is. The query captures use `as_str` as their names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Struct,
    Enum,
    Union,
    Interface,
    Trait,
    Impl,
    Module,
    Type,
    Const,
    Static,
    Macro,
}

impl SymbolKind {
    const ALL: [SymbolKind; 14] = [
        SymbolKind::Function,
        SymbolKind::Method,
        SymbolKind::Class,
        SymbolKind::Struct,
        SymbolKind::Enum,
        SymbolKind::Union,
        SymbolKind::Interface,
        SymbolKind::Trait,
        SymbolKind::Impl,
        SymbolKind::Module,
        SymbolKind::Type,
        SymbolKind::Const,
        SymbolKind::Static,
        SymbolKind::Macro,
    ];

    fn as_str(self) -> &'static str {
        match self {
            SymbolKind::Function => "function",
            SymbolKind::Method => "method",
            SymbolKind::Class => "class",
            SymbolKind::Struct => "struct",
            SymbolKind::Enum => "enum",
            SymbolKind::Union => "union",
            SymbolKind::Interface => "interface",
            SymbolKind::Trait => "trait",
            SymbolKind::Impl => "impl",
            SymbolKind::Module => "module",
            SymbolKind::Type => "type",
            SymbolKind::Const => "const",
            SymbolKind::Static => "static",
            SymbolKind::Macro => "macro",
        }
    }

    fn from_capture(name: &str) -> Option<SymbolKind> {
        SymbolKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == name)
    }

    /// Whether a function directly inside a symbol of this kind is a method.
    fn holds_methods(self) -> bool {
        matches!(
            self,
            SymbolKind::Class | SymbolKind::Impl | SymbolKind::Trait | SymbolKind::Interface
        )
    }
}

impl fmt::Display for SymbolKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One symbol of a file. Lines are 1-based and inclusive, numbered as `read` numbers them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub kind: SymbolKind,
    /// The name as written, with each run of whitespace made one space. A name longer than
    /// [`MAX_NAME_CHARS`] characters keeps that many and ends in `...`.
    pub name: String,
    pub start_line: usize,
    pub end_line: usize,
    pub byte_range: Range<usize>,
    /// The number of symbols that enclose this one.
    pub depth: usize,
}

/// The symbols of one file, in source order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outline {
    pub symbols: Vec<Symbol>,
    /// The parser recovered from at least one syntax error, so `symbols` can miss some.
    pub has_syntax_errors: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// The grammar does not fit this tree-sitter runtime.
    Grammar {
        language: &'static str,
        reason: String,
    },
    /// The built-in symbol query does not compile against its grammar.
    Query {
        language: &'static str,
        reason: String,
    },
    /// The built-in call query does not compile against its grammar.
    CallQuery {
        language: &'static str,
        reason: String,
    },
    /// The parser returned no tree.
    NoTree { language: &'static str },
    /// Parsing or querying passed its deadline and stopped.
    TimedOut { language: &'static str },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::Grammar { language, reason } => {
                write!(f, "the {language} grammar cannot load: {reason}")
            }
            ParseError::Query { language, reason } => {
                write!(f, "the {language} symbol query is invalid: {reason}")
            }
            ParseError::CallQuery { language, reason } => {
                write!(f, "the {language} call query is invalid: {reason}")
            }
            ParseError::NoTree { language } => {
                write!(f, "the {language} parser returned no syntax tree")
            }
            ParseError::TimedOut { language } => {
                write!(
                    f,
                    "the {language} parse or symbol query passed its deadline"
                )
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// Parses `source` into a syntax tree. Syntax errors do not fail the parse, because the tree
/// marks them. Returns [`ParseError::TimedOut`] if the parse is still running at `deadline`.
/// A tiny file can finish before the parser first checks the deadline, even one already passed.
fn parse(language: Language, source: &[u8], deadline: Instant) -> Result<Tree, ParseError> {
    let mut parser = Parser::new();
    parser
        .set_language(&language.grammar())
        .map_err(|err| ParseError::Grammar {
            language: language.name(),
            reason: err.to_string(),
        })?;
    let timed_out = Cell::new(false);
    let mut stop_at_deadline = |_: &ParseState| past(deadline, &timed_out);
    let tree = parser.parse_with_options(
        &mut |offset, _| source.get(offset..).unwrap_or_default(),
        None,
        Some(ParseOptions::new().progress_callback(&mut stop_at_deadline)),
    );
    match tree {
        Some(tree) => Ok(tree),
        None if timed_out.get() => Err(ParseError::TimedOut {
            language: language.name(),
        }),
        None => Err(ParseError::NoTree {
            language: language.name(),
        }),
    }
}

/// Parses `source` and lists its symbols, giving up with [`ParseError::TimedOut`] once both
/// steps together take longer than `limit`.
pub fn outline(language: Language, source: &[u8], limit: Duration) -> Result<Outline, ParseError> {
    let deadline = Instant::now() + limit;
    let tree = parse(language, source, deadline)?;
    Ok(Outline {
        symbols: symbols(language, &tree, source, deadline)?,
        has_syntax_errors: tree.root_node().has_error(),
    })
}

/// The compiled-in languages and their extensions, as both tools write them in their
/// descriptions: `Go (.go), JavaScript (.js, .jsx, .mjs, .cjs), ...`.
pub fn supported_files() -> String {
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

/// One definition that [`index`] found: the symbol as [`outline`] lists it, and the name that a
/// call uses to reach it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definition {
    pub symbol: Symbol,
    /// The identifier that names the definition in a call, taken from the identifier node in
    /// the name node alone: `Inc` for the Go method `(c *Counter) Inc`, `Counter` for the Rust
    /// `impl Display for Counter`, `Vec` for `impl<T> Vec<T>`, `#total` for the JavaScript
    /// private method `#total`. Empty when the name is not an identifier, such as the string
    /// `"foo-bar"`, the computed `[getKey()]` or the Rust type `[u8; 4]`, or when the parser cut
    /// the identifier out of a longer word, and then no call reaches the definition.
    pub call_name: String,
}

/// One call in a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallSite {
    /// The called name, from the identifier that the callee ends in: `run` for `run()`,
    /// `self.run()`, `Runner::run()` and `new Run()` alike. A call through a string or a
    /// computed key, such as `obj["run"]()`, has no identifier and is not listed, and neither
    /// is a call whose identifier the parser cut out of a longer word.
    pub callee: String,
    /// The 1-based line of the called name.
    pub line: usize,
    /// The index in [`FileIndex::definitions`] of the innermost definition that holds the call,
    /// or `None` for a call outside every definition.
    pub caller: Option<usize>,
}

/// The definitions and call sites of one file, each in source order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIndex {
    /// The symbols that [`outline`] lists for the same file, in the same order.
    pub definitions: Vec<Definition>,
    pub calls: Vec<CallSite>,
    /// The parser recovered from at least one syntax error, so either list can miss entries.
    pub has_syntax_errors: bool,
}

/// Parses `source` once and lists its definitions and call sites, giving up with
/// [`ParseError::TimedOut`] once the parse or a query is still running at `deadline`. An index of
/// many files passes them all the same `deadline`, so that one limit covers the whole index.
pub fn index(
    language: Language,
    source: &[u8],
    deadline: Instant,
) -> Result<FileIndex, ParseError> {
    // The parser checks the deadline only from its progress callback, which a small file can
    // finish before it first runs, so a call that starts past the deadline stops here.
    if Instant::now() >= deadline {
        return Err(ParseError::TimedOut {
            language: language.name(),
        });
    }
    let tree = parse(language, source, deadline)?;
    let definitions = definitions(language, &tree, source, deadline)?;
    let calls = calls(language, &tree, source, deadline, &definitions)?;
    Ok(FileIndex {
        definitions,
        calls,
        has_syntax_errors: tree.root_node().has_error(),
    })
}

/// The progress callback for the parser and the query cursor: stops the work once `deadline`
/// has passed and records that it did.
fn past(deadline: Instant, timed_out: &Cell<bool>) -> ControlFlow<()> {
    if Instant::now() >= deadline {
        timed_out.set(true);
        ControlFlow::Break(())
    } else {
        ControlFlow::Continue(())
    }
}

/// What a query capture means.
#[derive(Clone, Copy)]
enum Role {
    Definition(SymbolKind),
    Name,
    ImplTrait,
    Receiver,
}

/// Compiles the symbol query for `language` and gives each capture its role.
fn compile(language: Language) -> Result<Compiled, ParseError> {
    let query =
        Query::new(&language.grammar(), language.0.query).map_err(|err| ParseError::Query {
            language: language.name(),
            reason: err.to_string(),
        })?;
    let roles = query
        .capture_names()
        .iter()
        .map(|name| match *name {
            "name" => Ok(Role::Name),
            "impl.trait" => Ok(Role::ImplTrait),
            "method.receiver" => Ok(Role::Receiver),
            other => SymbolKind::from_capture(other)
                .map(Role::Definition)
                .ok_or_else(|| ParseError::Query {
                    language: language.name(),
                    reason: format!("unknown capture `@{other}`"),
                }),
        })
        .collect::<Result<Vec<Role>, ParseError>>()?;
    Ok(Compiled { query, roles })
}

/// Lists the symbols of a tree that [`parse`] built from `source` for `language`. Returns
/// [`ParseError::TimedOut`] if the query is still running at `deadline`.
fn symbols(
    language: Language,
    tree: &Tree,
    source: &[u8],
    deadline: Instant,
) -> Result<Vec<Symbol>, ParseError> {
    Ok(definitions(language, tree, source, deadline)?
        .into_iter()
        .map(|definition| definition.symbol)
        .collect())
}

/// Lists the definitions of a tree that [`parse`] built from `source` for `language`, in source
/// order. Returns [`ParseError::TimedOut`] if the query is still running at `deadline`.
fn definitions(
    language: Language,
    tree: &Tree,
    source: &[u8],
    deadline: Instant,
) -> Result<Vec<Definition>, ParseError> {
    let Compiled { query, roles } = language
        .0
        .compiled
        .get_or_init(|| compile(language))
        .as_ref()
        .map_err(Clone::clone)?;

    // Keyed by definition node and name start, so two patterns that match the same definition
    // give one symbol; the lower pattern index wins.
    let mut found: BTreeMap<(usize, usize), (usize, Definition)> = BTreeMap::new();
    let timed_out = Cell::new(false);
    let mut stop_at_deadline = |_: &QueryCursorState| past(deadline, &timed_out);
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches_with_options(
        query,
        tree.root_node(),
        source,
        QueryCursorOptions::new().progress_callback(&mut stop_at_deadline),
    );
    while let Some(found_match) = matches.next() {
        let mut definition: Option<(SymbolKind, Node)> = None;
        let mut name: Option<Node> = None;
        let mut impl_trait: Option<Node> = None;
        let mut receiver: Option<Node> = None;
        for capture in found_match.captures {
            match roles[capture.index as usize] {
                Role::Definition(kind) => definition = Some((kind, capture.node)),
                Role::Name => name = Some(capture.node),
                Role::ImplTrait => impl_trait = Some(capture.node),
                Role::Receiver => receiver = Some(capture.node),
            }
        }
        let (Some((kind, node)), Some(name_node)) = (definition, name) else {
            continue;
        };
        let key = (node.id(), name_node.start_byte());
        if found
            .get(&key)
            .is_some_and(|(pattern, _)| *pattern <= found_match.pattern_index)
        {
            continue;
        }
        let text = |node: Node| NamePart::Source(&source[node.byte_range()]);
        let mut parts = Vec::new();
        if let Some(receiver) = receiver {
            parts.extend([text(receiver), NamePart::Fixed(" ")]);
        }
        if let Some(impl_trait) = impl_trait {
            parts.extend([text(impl_trait), NamePart::Fixed(" for ")]);
        }
        parts.push(text(name_node));
        let name = symbol_name(&parts);
        found.insert(
            key,
            (
                found_match.pattern_index,
                Definition {
                    symbol: Symbol {
                        kind,
                        name,
                        start_line: node.start_position().row + 1,
                        end_line: end_line(node),
                        byte_range: node.byte_range(),
                        depth: 0,
                    },
                    call_name: identifier(name_node)
                        .and_then(|node| whole_call_name(source, node))
                        .unwrap_or_default(),
                },
            ),
        );
    }

    if timed_out.get() {
        return Err(ParseError::TimedOut {
            language: language.name(),
        });
    }

    let mut definitions: Vec<Definition> = found
        .into_values()
        .map(|(_, definition)| definition)
        .collect();
    nest(&mut definitions);
    Ok(definitions)
}

/// Sorts definitions into source order, sets each one's depth, and makes a function directly
/// inside a class, impl, trait or interface a method. Uses a stack, not recursion, so deep nesting
/// in untrusted input cannot overflow the thread's stack.
fn nest(definitions: &mut [Definition]) {
    definitions.sort_by(|a, b| {
        a.symbol
            .byte_range
            .start
            .cmp(&b.symbol.byte_range.start)
            .then(b.symbol.byte_range.end.cmp(&a.symbol.byte_range.end))
    });
    let mut open: Vec<(usize, SymbolKind)> = Vec::new();
    for symbol in definitions
        .iter_mut()
        .map(|definition| &mut definition.symbol)
    {
        while open
            .last()
            .is_some_and(|(end, _)| *end <= symbol.byte_range.start)
        {
            open.pop();
        }
        symbol.depth = open.len();
        if symbol.kind == SymbolKind::Function
            && open
                .last()
                .is_some_and(|(_, parent)| parent.holds_methods())
        {
            symbol.kind = SymbolKind::Method;
        }
        open.push((symbol.byte_range.end, symbol.kind));
    }
}

/// Compiles the call query for `language` and checks that `@call` is its only capture.
fn compile_calls(language: Language) -> Result<Query, ParseError> {
    let invalid = |reason: String| ParseError::CallQuery {
        language: language.name(),
        reason,
    };
    let query = Query::new(&language.grammar(), language.0.calls)
        .map_err(|err| invalid(err.to_string()))?;
    if let Some(other) = query.capture_names().iter().find(|name| **name != "call") {
        return Err(invalid(format!("unknown capture `@{other}`")));
    }
    Ok(query)
}

/// Lists the call sites of a tree that [`parse`] built from `source` for `language`, in source
/// order, each with the innermost of `definitions` that holds it. `definitions` must be in the
/// order that [`definitions`] returns. Returns [`ParseError::TimedOut`] if the query is still
/// running at `deadline`.
fn calls(
    language: Language,
    tree: &Tree,
    source: &[u8],
    deadline: Instant,
    definitions: &[Definition],
) -> Result<Vec<CallSite>, ParseError> {
    let query = language
        .0
        .compiled_calls
        .get_or_init(|| compile_calls(language))
        .as_ref()
        .map_err(Clone::clone)?;

    // Keyed by the start of the called name, so a name that two patterns capture counts once.
    let mut found: BTreeMap<usize, CallSite> = BTreeMap::new();
    let timed_out = Cell::new(false);
    let mut stop_at_deadline = |_: &QueryCursorState| past(deadline, &timed_out);
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches_with_options(
        query,
        tree.root_node(),
        source,
        QueryCursorOptions::new().progress_callback(&mut stop_at_deadline),
    );
    while let Some(found_match) = matches.next() {
        for capture in found_match.captures {
            let Some(node) = identifier(capture.node) else {
                continue;
            };
            let Some(callee) = whole_call_name(source, node) else {
                continue;
            };
            found.entry(node.start_byte()).or_insert_with(|| CallSite {
                callee,
                line: node.start_position().row + 1,
                caller: None,
            });
        }
    }
    if timed_out.get() {
        return Err(ParseError::TimedOut {
            language: language.name(),
        });
    }

    // Both lists are in source order, so one pass with a stack of the open definitions finds
    // each call's innermost definition. A definition left on the stack that does not hold the
    // call ended before it, so it is popped before the top is read.
    let mut open: Vec<usize> = Vec::new();
    let mut next = 0;
    let mut calls = Vec::with_capacity(found.len());
    for (start, mut call) in found {
        while definitions
            .get(next)
            .is_some_and(|definition| definition.symbol.byte_range.start <= start)
        {
            open.push(next);
            next += 1;
        }
        while open
            .last()
            .is_some_and(|&index| definitions[index].symbol.byte_range.end <= start)
        {
            open.pop();
        }
        call.caller = open.last().copied();
        calls.push(call);
    }
    Ok(calls)
}

/// The identifier node that a call can name, found in a definition's name node or a callee
/// node, or `None` when it holds no identifier that a call could name: a string, number,
/// computed or template name, or a Rust tuple, array or primitive type. A Rust type goes to the
/// type it names (`Vec` in `&'a mut Vec<T>`), and a path or a dotted name goes to its last part
/// (`Order` in `crate::model::Order`). A loop, not recursion, so a deeply nested type in
/// untrusted input cannot overflow the thread's stack.
fn identifier(mut node: Node) -> Option<Node> {
    loop {
        let field = match node.kind() {
            "identifier"
            | "type_identifier"
            | "field_identifier"
            | "property_identifier"
            | "private_property_identifier" => return Some(node),
            "generic_type" | "reference_type" | "pointer_type" => "type",
            "scoped_type_identifier" | "scoped_identifier" => "name",
            "nested_identifier" => "property",
            _ => return None,
        };
        node = node.child_by_field_name(field)?;
    }
}

/// The call name of an identifier node that [`identifier`] found, or `None` when the node is a
/// piece of a longer word: a character that the grammar did not lex into it touches it, such as
/// an invalid UTF-8 byte, a letter the language does not allow in a name or a `\` that does not
/// end a line. The word can be a held secret, which the redactor recognizes only whole.
fn whole_call_name(source: &[u8], node: Node) -> Option<String> {
    let range = node.byte_range();
    // A character is at most 4 bytes, so these windows hold the characters next to the node.
    let before = String::from_utf8_lossy(&source[range.start.saturating_sub(4)..range.start]);
    let after = String::from_utf8_lossy(&source[range.end..source.len().min(range.end + 4)]);
    let mut after = after.chars();
    let word = |c: char, next: Option<char>| match c {
        '\\' => !matches!(next, Some('\n' | '\r')),
        '_' => true,
        '\u{feff}' => false,
        c if c.is_ascii() => c.is_ascii_alphanumeric(),
        c => !c.is_whitespace(),
    };
    let glued_before = before.chars().next_back().is_some_and(|c| word(c, None));
    let glued_after = after.next().is_some_and(|c| word(c, after.next()));
    if glued_before || glued_after {
        return None;
    }
    Some(call_name(&source[range]))
}

/// The most bytes of a node that [`call_name`] reads: enough for a name of [`MAX_NAME_CHARS`]
/// four-byte characters and one more.
const CALL_NAME_SCAN_BYTES: usize = 4 * (MAX_NAME_CHARS + 1);

/// The name that a call uses: the whole text of an identifier node that [`identifier`] found,
/// decoded as [`String::from_utf8_lossy`] decodes it. It keeps every character, so `#total`
/// stays `#total` and `r#type` stays `r#type`, and a held secret in a name reaches the redactor
/// whole. A name longer than [`MAX_NAME_CHARS`] characters keeps that many and ends in `...`.
/// Definitions and call sites both go through this function, so the same identifier gives the
/// same name on both sides.
pub(crate) fn call_name(text: &[u8]) -> String {
    // A character or an invalid sequence takes at most 4 bytes, so the scanned bytes hold the
    // first `MAX_NAME_CHARS` characters whole and show whether one more follows.
    let scanned = String::from_utf8_lossy(&text[..text.len().min(CALL_NAME_SCAN_BYTES)]);
    let mut name: String = scanned.chars().take(MAX_NAME_CHARS).collect();
    if scanned.chars().nth(MAX_NAME_CHARS).is_some() {
        name.push_str("...");
    }
    name
}

/// The 1-based last line of a node. A node that ends at the start of a line ends on the line
/// before it.
fn end_line(node: Node) -> usize {
    let start = node.start_position();
    let end = node.end_position();
    if end.column == 0 && end.row > start.row {
        end.row
    } else {
        end.row + 1
    }
}

/// The most characters a symbol name keeps. A longer name keeps this many and ends in `...`.
pub const MAX_NAME_CHARS: usize = 120;

/// One piece of a symbol name.
pub(crate) enum NamePart<'a> {
    /// Source bytes. Invalid UTF-8 is replaced as [`String::from_utf8_lossy`] replaces it, and
    /// each run of whitespace becomes one space, with none at either end.
    Source(&'a [u8]),
    /// Text used as written, such as the ` for ` between a trait and a type.
    Fixed(&'static str),
}

/// Joins `parts` into a symbol name of at most [`MAX_NAME_CHARS`] characters, plus `...` when it
/// is cut. It stops reading at the cut, so a name node that holds other definitions, such as a
/// Rust array type with a block for its length, costs no more than a short name.
pub(crate) fn symbol_name(parts: &[NamePart<'_>]) -> String {
    let mut name = String::new();
    let mut chars = 0;
    // Adds one character, or returns `false` when the name is already full.
    let mut push = |name: &mut String, c: char| {
        if chars == MAX_NAME_CHARS {
            return false;
        }
        name.push(c);
        chars += 1;
        true
    };
    for part in parts {
        match part {
            NamePart::Fixed(text) => {
                for c in text.chars() {
                    if !push(&mut name, c) {
                        name.push_str("...");
                        return name;
                    }
                }
            }
            NamePart::Source(bytes) => {
                let mut started = false;
                let mut space = false;
                for chunk in bytes.utf8_chunks() {
                    let invalid =
                        (!chunk.invalid().is_empty()).then_some(char::REPLACEMENT_CHARACTER);
                    for c in chunk.valid().chars().chain(invalid) {
                        if c.is_whitespace() {
                            space = started;
                            continue;
                        }
                        if (space && !push(&mut name, ' ')) || !push(&mut name, c) {
                            name.push_str("...");
                            return name;
                        }
                        started = true;
                        space = false;
                    }
                }
            }
        }
    }
    name
}

#[cfg(feature = "go")]
const GO: &str = r#"
(function_declaration name: (identifier) @name) @function
(method_declaration receiver: (parameter_list) @method.receiver name: (field_identifier) @name) @method
(type_spec name: (type_identifier) @name type: (struct_type)) @struct
(type_spec name: (type_identifier) @name type: (interface_type)) @interface
(type_spec name: (type_identifier) @name) @type
(type_alias name: (type_identifier) @name) @type
(const_spec name: (identifier) @name) @const
"#;

#[cfg(feature = "javascript")]
const JAVASCRIPT: &str = r#"
(function_declaration name: (identifier) @name) @function
(generator_function_declaration name: (identifier) @name) @function
(class_declaration name: (identifier) @name) @class
(method_definition name: (_) @name) @method
(field_definition property: (_) @name value: [(arrow_function) (function_expression)]) @method
(variable_declarator name: (identifier) @name value: [(arrow_function) (function_expression) (generator_function)]) @function
"#;

#[cfg(feature = "python")]
const PYTHON: &str = r#"
(class_definition name: (identifier) @name) @class
(function_definition name: (identifier) @name) @function
"#;

#[cfg(feature = "rust")]
const RUST: &str = r#"
(function_item name: (identifier) @name) @function
(function_signature_item name: (identifier) @name) @function
(struct_item name: (type_identifier) @name) @struct
(enum_item name: (type_identifier) @name) @enum
(union_item name: (type_identifier) @name) @union
(trait_item name: (type_identifier) @name) @trait
(impl_item trait: (_) @impl.trait type: (_) @name) @impl
(impl_item type: (_) @name) @impl
(mod_item name: (identifier) @name) @module
(type_item name: (type_identifier) @name) @type
(const_item name: (identifier) @name) @const
(static_item name: (identifier) @name) @static
(macro_definition name: (identifier) @name) @macro
"#;

#[cfg(feature = "typescript")]
const TYPESCRIPT: &str = r#"
(function_declaration name: (identifier) @name) @function
(generator_function_declaration name: (identifier) @name) @function
(function_signature name: (identifier) @name) @function
(class_declaration name: (type_identifier) @name) @class
(abstract_class_declaration name: (type_identifier) @name) @class
(method_definition name: (_) @name) @method
(method_signature name: (_) @name) @method
(abstract_method_signature name: (_) @name) @method
(public_field_definition name: (_) @name value: [(arrow_function) (function_expression)]) @method
(interface_declaration name: (type_identifier) @name) @interface
(type_alias_declaration name: (type_identifier) @name) @type
(enum_declaration name: (identifier) @name) @enum
(internal_module name: (_) @name) @module
(module name: (_) @name) @module
(variable_declarator name: (identifier) @name value: [(arrow_function) (function_expression) (generator_function)]) @function
"#;

#[cfg(feature = "go")]
const GO_CALLS: &str = r#"
(call_expression function: (identifier) @call)
(call_expression function: (selector_expression field: (field_identifier) @call))
"#;

#[cfg(feature = "python")]
const PYTHON_CALLS: &str = r#"
(call function: (identifier) @call)
(call function: (attribute attribute: (identifier) @call))
"#;

/// Calls inside a macro's arguments are a token tree to tree-sitter, so the query cannot see
/// them.
#[cfg(feature = "rust")]
const RUST_CALLS: &str = r#"
(call_expression function: (identifier) @call)
(call_expression function: (scoped_identifier name: (identifier) @call))
(call_expression function: (field_expression field: (field_identifier) @call))
(call_expression function: (generic_function function: (identifier) @call))
(call_expression function: (generic_function function: (scoped_identifier name: (identifier) @call)))
(call_expression function: (generic_function function: (field_expression field: (field_identifier) @call)))
(macro_invocation macro: (identifier) @call)
(macro_invocation macro: (scoped_identifier name: (identifier) @call))
"#;

/// JavaScript, TypeScript and TSX name calls with the same nodes.
#[cfg(any(feature = "javascript", feature = "typescript"))]
const SCRIPT_CALLS: &str = r#"
(call_expression function: (identifier) @call)
(call_expression function: (member_expression property: (_) @call))
(new_expression constructor: (identifier) @call)
(new_expression constructor: (member_expression property: (_) @call))
"#;

#[cfg(test)]
mod tests;
