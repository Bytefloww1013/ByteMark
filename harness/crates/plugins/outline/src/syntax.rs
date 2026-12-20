//! Parses one source file with tree-sitter and lists its symbols.
//!
//! The `outline` tool formats this module's output. The module does no I/O and knows nothing of
//! the tool, so another tool (the later `code-graph`) can reuse [`parse`] and [`symbols`].
//!
//! Each language has one tree-sitter query. A query names each definition node with a capture
//! named for its [`SymbolKind`] (`@function`, `@struct`, ...) and the node that holds its name
//! with `@name`. Two optional captures add to the name: `@impl.trait` (Rust `impl Trait for Type`)
//! and `@method.receiver` (a Go method's receiver). When two patterns match the same definition,
//! the pattern that comes first in the query wins.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;

use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Parser, Query, QueryCursor, Tree};

/// A language that this build can parse.
#[derive(Clone, Copy)]
pub struct Language(&'static Spec);

struct Spec {
    name: &'static str,
    extensions: &'static [&'static str],
    grammar: fn() -> tree_sitter::Language,
    query: &'static str,
}

const SPECS: &[Spec] = &[
    #[cfg(feature = "go")]
    Spec {
        name: "Go",
        extensions: &["go"],
        grammar: || tree_sitter_go::LANGUAGE.into(),
        query: GO,
    },
    #[cfg(feature = "javascript")]
    Spec {
        name: "JavaScript",
        extensions: &["js", "jsx", "mjs", "cjs"],
        grammar: || tree_sitter_javascript::LANGUAGE.into(),
        query: JAVASCRIPT,
    },
    #[cfg(feature = "python")]
    Spec {
        name: "Python",
        extensions: &["py", "pyi"],
        grammar: || tree_sitter_python::LANGUAGE.into(),
        query: PYTHON,
    },
    #[cfg(feature = "rust")]
    Spec {
        name: "Rust",
        extensions: &["rs"],
        grammar: || tree_sitter_rust::LANGUAGE.into(),
        query: RUST,
    },
    #[cfg(feature = "typescript")]
    Spec {
        name: "TypeScript",
        extensions: &["ts", "mts", "cts"],
        grammar: || tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        query: TYPESCRIPT,
    },
    #[cfg(feature = "typescript")]
    Spec {
        name: "TSX",
        extensions: &["tsx"],
        grammar: || tree_sitter_typescript::LANGUAGE_TSX.into(),
        query: TYPESCRIPT,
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
    pub fn grammar(self) -> tree_sitter::Language {
        (self.0.grammar)()
    }
}

impl fmt::Debug for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a symbol is. The query captures use [`SymbolKind::as_str`] as their names.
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

    pub fn as_str(self) -> &'static str {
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
    /// The name as written, with each run of whitespace made one space.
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
    /// The parser returned no tree.
    NoTree { language: &'static str },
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
            ParseError::NoTree { language } => {
                write!(f, "the {language} parser returned no syntax tree")
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// Parses `source` into a syntax tree. Syntax errors do not fail the parse: the tree marks them.
pub fn parse(language: Language, source: &[u8]) -> Result<Tree, ParseError> {
    let mut parser = Parser::new();
    parser
        .set_language(&language.grammar())
        .map_err(|err| ParseError::Grammar {
            language: language.name(),
            reason: err.to_string(),
        })?;
    parser.parse(source, None).ok_or(ParseError::NoTree {
        language: language.name(),
    })
}

/// Parses `source` and lists its symbols.
pub fn outline(language: Language, source: &[u8]) -> Result<Outline, ParseError> {
    let tree = parse(language, source)?;
    Ok(Outline {
        symbols: symbols(language, &tree, source)?,
        has_syntax_errors: tree.root_node().has_error(),
    })
}

/// What a query capture means.
#[derive(Clone, Copy)]
enum Role {
    Definition(SymbolKind),
    Name,
    ImplTrait,
    Receiver,
}

/// Lists the symbols of a tree that [`parse`] built from `source` for `language`.
pub fn symbols(language: Language, tree: &Tree, source: &[u8]) -> Result<Vec<Symbol>, ParseError> {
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

    // Keyed by definition node and name start, so two patterns that match the same definition
    // give one symbol; the lower pattern index wins.
    let mut found: BTreeMap<(usize, usize), (usize, Symbol)> = BTreeMap::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&query, tree.root_node(), source);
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
        let mut name = node_text(name_node, source);
        if let Some(impl_trait) = impl_trait {
            name = format!("{} for {name}", node_text(impl_trait, source));
        }
        if let Some(receiver) = receiver {
            name = format!("{} {name}", node_text(receiver, source));
        }
        found.insert(
            key,
            (
                found_match.pattern_index,
                Symbol {
                    kind,
                    name,
                    start_line: node.start_position().row + 1,
                    end_line: end_line(node),
                    byte_range: node.byte_range(),
                    depth: 0,
                },
            ),
        );
    }

    let mut symbols: Vec<Symbol> = found.into_values().map(|(_, symbol)| symbol).collect();
    nest(&mut symbols);
    Ok(symbols)
}

/// Sorts symbols into source order, sets each one's depth, and makes a function directly inside
/// a class, impl, trait or interface a method. Uses a stack, not recursion, so deep nesting in
/// untrusted input cannot overflow the thread's stack.
fn nest(symbols: &mut [Symbol]) {
    symbols.sort_by(|a, b| {
        a.byte_range
            .start
            .cmp(&b.byte_range.start)
            .then(b.byte_range.end.cmp(&a.byte_range.end))
    });
    let mut open: Vec<(usize, SymbolKind)> = Vec::new();
    for symbol in symbols.iter_mut() {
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

fn node_text(node: Node, source: &[u8]) -> String {
    let text = String::from_utf8_lossy(&source[node.byte_range()]);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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
