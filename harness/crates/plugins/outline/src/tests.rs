use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use plugin_api::{RepoFiles, RepoListing, ToolStatus};

use super::*;
#[cfg(any(
    feature = "go",
    feature = "javascript",
    feature = "python",
    feature = "typescript"
))]
use crate::syntax::SymbolKind;

struct MockRepo {
    files: BTreeMap<String, Vec<u8>>,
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
        if path.as_str() == "src/link.rs" {
            return Err(RepoReadError::NotAFile("a symbolic link".into()));
        }
        match self.files.get(path.as_str()) {
            Some(bytes) if bytes.len() as u64 > cap => Err(RepoReadError::TooLarge { cap }),
            Some(bytes) => Ok(Some(bytes.clone())),
            None => Ok(None),
        }
    }
}

fn ctx_with(bound: u64, files: &[(&str, &[u8])]) -> ToolCtx {
    let files = files
        .iter()
        .map(|(path, bytes)| (path.to_string(), bytes.to_vec()))
        .collect();
    ToolCtx::new(bound).with_repo(Arc::new(MockRepo { files }))
}

fn args(path: &str) -> String {
    serde_json::json!({ "path": path }).to_string()
}

/// A time limit that a test file never reaches, so that a slow test machine cannot fail a test
/// that checks symbols.
const NO_LIMIT: Duration = Duration::from_secs(3_600);

fn no_deadline() -> Instant {
    Instant::now() + NO_LIMIT
}

/// 256 KiB of `{`. The parse is quick, but without a deadline the Rust symbol query takes about
/// 35 s in a release build.
#[cfg(feature = "rust")]
fn open_braces() -> Vec<u8> {
    vec![b'{'; 256 * 1024]
}

/// (kind, name, start line, end line, depth) for each symbol.
#[cfg(any(
    feature = "go",
    feature = "javascript",
    feature = "python",
    feature = "typescript"
))]
fn summary(language: &str, source: &str) -> Vec<(SymbolKind, String, usize, usize, usize)> {
    let language = Language::all()
        .find(|l| l.name() == language)
        .expect("language compiled in");
    let outline = syntax::outline(language, source.as_bytes(), NO_LIMIT).unwrap();
    assert!(
        !outline.has_syntax_errors,
        "{language:?} fixture has errors"
    );
    outline
        .symbols
        .into_iter()
        .map(|s| (s.kind, s.name, s.start_line, s.end_line, s.depth))
        .collect()
}

#[cfg(feature = "rust")]
const RUST_FILE: &str = r#"pub const LIMIT: u32 = 3;

pub struct Counter {
    count: u32,
}

impl Counter {
    pub fn new() -> Self {
        Counter { count: 0 }
    }
}

impl std::fmt::Display for Counter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.count)
    }
}

pub trait Tick {
    fn tick(&mut self);
}

mod inner {
    pub fn helper() {}
}
"#;

#[cfg(feature = "rust")]
#[test]
fn outlines_a_supported_file_with_kinds_names_and_line_ranges() {
    let ctx = ctx_with(16_384, &[("src/lib.rs", RUST_FILE.as_bytes())]);
    let output = run(&ctx, &args("src/lib.rs"));
    assert_eq!(output.status, ToolStatus::Ok, "{}", output.text);
    assert_eq!(
        output.text,
        "src/lib.rs (Rust): 10 symbols\n\
         1-1 const LIMIT\n\
         3-5 struct Counter\n\
         7-11 impl Counter\n\
         \x20 8-10 method new\n\
         13-17 impl std::fmt::Display for Counter\n\
         \x20 14-16 method fmt\n\
         19-21 trait Tick\n\
         \x20 20-20 method tick\n\
         23-25 module inner\n\
         \x20 24-24 function helper"
    );

    // The line numbers are the ones `read` shows: each start line holds the symbol's name.
    let lines: Vec<&str> = RUST_FILE.lines().collect();
    for (start, name) in [
        (8, "fn new"),
        (14, "fn fmt"),
        (20, "fn tick"),
        (24, "fn helper"),
    ] {
        assert!(
            lines[start - 1].contains(name),
            "line {start}: {}",
            lines[start - 1]
        );
    }
    assert_eq!(lines[10], "}", "impl Counter ends on line 11");
}

#[test]
fn every_compiled_language_loads_its_grammar_and_query() {
    let names: Vec<&str> = Language::all().map(Language::name).collect();
    let expected: &[&str] = &[
        #[cfg(feature = "go")]
        "Go",
        #[cfg(feature = "javascript")]
        "JavaScript",
        #[cfg(feature = "python")]
        "Python",
        #[cfg(feature = "rust")]
        "Rust",
        #[cfg(feature = "typescript")]
        "TypeScript",
        #[cfg(feature = "typescript")]
        "TSX",
    ];
    assert_eq!(names, expected);
    for language in Language::all() {
        let tree = syntax::parse(language, b"", no_deadline()).unwrap();
        let symbols = syntax::symbols(language, &tree, b"", no_deadline())
            .unwrap_or_else(|err| panic!("{language:?}: {err}"));
        assert!(symbols.is_empty(), "{language:?}");
    }
}

#[cfg(feature = "python")]
#[test]
fn outlines_python_classes_methods_and_functions() {
    let source = "\
import os

class Store:
    def __init__(self):
        self.items = []

    @property
    def size(self):
        return len(self.items)

def main():
    def inner():
        pass
    return Store()
";
    use SymbolKind::*;
    assert_eq!(
        summary("Python", source),
        [
            (Class, "Store".into(), 3, 9, 0),
            (Method, "__init__".into(), 4, 5, 1),
            (Method, "size".into(), 8, 9, 1),
            (Function, "main".into(), 11, 14, 0),
            (Function, "inner".into(), 12, 13, 1),
        ]
    );
}

#[cfg(feature = "go")]
#[test]
fn outlines_go_types_methods_and_functions() {
    let source = "\
package server

const Port = 8080

type Server struct {
\taddr string
}

type Handler interface {
\tServe() error
}

type ID int

func (s *Server) Start() error {
\treturn nil
}

func New() *Server {
\treturn &Server{}
}
";
    use SymbolKind::*;
    assert_eq!(
        summary("Go", source),
        [
            (Const, "Port".into(), 3, 3, 0),
            (Struct, "Server".into(), 5, 7, 0),
            (Interface, "Handler".into(), 9, 11, 0),
            (Type, "ID".into(), 13, 13, 0),
            (Method, "(s *Server) Start".into(), 15, 17, 0),
            (Function, "New".into(), 19, 21, 0),
        ]
    );
}

#[cfg(feature = "javascript")]
#[test]
fn outlines_javascript_classes_and_functions() {
    let source = "\
export class Cart {
  add(item) {
    this.items.push(item);
  }
  total = () => 0;
}

function checkout(cart) {
  return cart.total();
}

const pay = async (amount) => {
  return amount;
};
";
    use SymbolKind::*;
    assert_eq!(
        summary("JavaScript", source),
        [
            (Class, "Cart".into(), 1, 6, 0),
            (Method, "add".into(), 2, 4, 1),
            (Method, "total".into(), 5, 5, 1),
            (Function, "checkout".into(), 8, 10, 0),
            (Function, "pay".into(), 12, 14, 0),
        ]
    );
}

#[cfg(feature = "typescript")]
#[test]
fn outlines_typescript_and_tsx() {
    let source = "\
export interface Shape {
  area(): number;
}

type Point = { x: number; y: number };

enum Color {
  Red,
}

namespace Geometry {
  export class Circle implements Shape {
    area(): number {
      return 3;
    }
  }
}

export const render = (shape: Shape): string => `${shape.area()}`;
";
    use SymbolKind::*;
    let expected = [
        (Interface, "Shape".to_string(), 1, 3, 0),
        (Method, "area".into(), 2, 2, 1),
        (Type, "Point".into(), 5, 5, 0),
        (Enum, "Color".into(), 7, 9, 0),
        (Module, "Geometry".into(), 11, 17, 0),
        (Class, "Circle".into(), 12, 16, 1),
        (Method, "area".into(), 13, 15, 2),
        (Function, "render".into(), 19, 19, 0),
    ];
    assert_eq!(summary("TypeScript", source), expected);

    let tsx = "\
export function App() {
  return <div>hello</div>;
}
";
    assert_eq!(summary("TSX", tsx), [(Function, "App".into(), 1, 3, 0)]);
}

#[test]
fn picks_the_language_from_the_file_extension() {
    let name = |path: &str| Language::for_path(path).map(Language::name);
    #[cfg(feature = "rust")]
    assert_eq!(name("src/main.rs"), Some("Rust"));
    #[cfg(feature = "typescript")]
    {
        assert_eq!(name("web/App.TSX"), Some("TSX"));
        assert_eq!(name("types/index.d.ts"), Some("TypeScript"));
    }
    #[cfg(feature = "python")]
    assert_eq!(name("stubs/os.pyi"), Some("Python"));
    assert_eq!(name("README.md"), None);
    assert_eq!(name("Makefile"), None);
    assert_eq!(name("src.rs/Makefile"), None);
}

#[test]
fn returns_a_tool_error_for_an_unsupported_language() {
    let ctx = ctx_with(
        16_384,
        &[("README.md", b"# Title\n"), ("Makefile", b"all:\n")],
    );
    for path in ["README.md", "Makefile"] {
        let output = run(&ctx, &args(path));
        assert_eq!(output.status, ToolStatus::Error, "{path}");
        assert!(
            output.text.starts_with(&format!(
                "`outline` does not support the file type of `{path}`."
            )),
            "{}",
            output.text
        );
        assert!(output.text.contains("Use `read` for other files."));
        #[cfg(feature = "rust")]
        assert!(output.text.contains("Rust (.rs)"), "{}", output.text);
    }
}

#[cfg(feature = "rust")]
#[test]
fn keeps_whole_lines_inside_the_output_bound() {
    let source: String = (1..=500)
        .map(|i| format!("fn function_{i:03}() {{}}\n"))
        .collect();
    let ctx_for = |bound| ctx_with(bound, &[("src/many.rs", source.as_bytes())]);

    let bound = 2_000;
    let output = run(&ctx_for(bound), &args("src/many.rs"));
    assert_eq!(output.status, ToolStatus::Ok);
    assert!(output.text.len() <= bound as usize, "{}", output.text.len());
    let lines: Vec<&str> = output.text.lines().collect();
    assert_eq!(lines[0], "src/many.rs (Rust): 500 symbols");
    let shown = lines.len() - 2;
    for (i, line) in lines[1..=shown].iter().enumerate() {
        let n = i + 1;
        assert_eq!(*line, format!("{n}-{n} function function_{n:03}"));
    }
    let next = shown + 1;
    assert_eq!(
        lines[shown + 1],
        format!(
            "[showing {shown} of 500 symbols. The rest start at line {next} and do not fit the \
             output bound. Use `read` with `offset` {next} to see them.]"
        )
    );
    // The bound is nearly full: the cut leaves less room than one more line and the trailer.
    assert!(shown > 10, "{shown}");
    assert!(
        output.text.len() > bound as usize - 200,
        "{}",
        output.text.len()
    );

    // A bound that holds every symbol shows them all, with no trailer.
    let all = run(&ctx_for(1_000_000), &args("src/many.rs"));
    assert_eq!(all.text.lines().count(), 501);
    assert!(!all.text.contains("[showing"));

    // A bound that the whole outline fits exactly, or with less room to spare than the trailer
    // takes, still shows every symbol. One byte less cuts the list.
    let full = all.text.len() as u64;
    for fits in [full, full + 50] {
        assert_eq!(run(&ctx_for(fits), &args("src/many.rs")).text, all.text);
    }
    let cut = run(&ctx_for(full - 1), &args("src/many.rs"));
    assert!(cut.text.len() < all.text.len());
    assert!(cut.text.contains("[showing"), "{}", cut.text);

    // A bound smaller than the header and the trailer still holds: the text is cut to fit.
    for tiny in [0, 1, 20, 40] {
        let output = run(&ctx_for(tiny), &args("src/many.rs"));
        assert_eq!(output.status, ToolStatus::Ok);
        assert!(
            output.text.len() <= tiny as usize,
            "{tiny}: {}",
            output.text
        );
    }
}

#[cfg(feature = "rust")]
#[test]
fn marks_a_file_with_syntax_errors_and_keeps_the_symbols_it_found() {
    let source = "fn good() {}\n\nfn broken( {\n\nstruct Kept;\n";
    let ctx = ctx_with(16_384, &[("src/bad.rs", source.as_bytes())]);
    let output = run(&ctx, &args("src/bad.rs"));
    assert_eq!(output.status, ToolStatus::Ok);
    let first = output.text.lines().next().unwrap();
    assert!(
        first.ends_with(". The file has syntax errors, so this list can miss symbols."),
        "{}",
        output.text
    );
    assert!(output.text.contains("1-1 function good"), "{}", output.text);
}

#[cfg(feature = "rust")]
#[test]
fn reports_no_symbols_long_names_and_read_errors() {
    let long_type = format!("impl Wrapper<{}> {{}}\n", "A".repeat(200));
    let big = vec![b'a'; (MAX_BLOB_BYTES + 1) as usize];
    let ctx = ctx_with(
        16_384,
        &[
            ("src/empty.rs", b"// nothing here\n"),
            ("src/long.rs", long_type.as_bytes()),
            ("src/bin.rs", b"fn a() {}\0\x01"),
            ("src/big.rs", &big),
        ],
    );

    let empty = run(&ctx, &args("src/empty.rs"));
    assert_eq!(empty.status, ToolStatus::Ok);
    assert_eq!(empty.text, "src/empty.rs (Rust): no symbols found");

    let long = run(&ctx, &args("src/long.rs"));
    let line = long.text.lines().nth(1).unwrap();
    assert!(line.starts_with("1-1 impl Wrapper<AAA"), "{line}");
    assert!(line.ends_with("..."), "{line}");
    assert_eq!(
        line.len(),
        "1-1 impl ".len() + syntax::MAX_NAME_CHARS + "...".len()
    );

    let error = |raw: &str| {
        let output = run(&ctx, raw);
        assert_eq!(output.status, ToolStatus::Error, "{raw}");
        output.text
    };
    assert_eq!(
        error(&args("src/bin.rs")),
        "`outline` cannot parse `src/bin.rs` because it is a binary file"
    );
    assert_eq!(
        error(&args("src/missing.rs")),
        "file `src/missing.rs` was not found in the PR head tree"
    );
    assert_eq!(
        error(&args("src/link.rs")),
        "cannot read `src/link.rs`: it is a symbolic link, not a regular file"
    );
    assert_eq!(
        error(&args("src/big.rs")),
        "cannot read `src/big.rs`: the file is larger than the 1048576-byte cap"
    );
    assert!(
        error(r#"{"path":"src/a.rs","limit":3}"#).starts_with("invalid arguments for `outline`")
    );
    assert!(error(&args("../etc/passwd.rs")).starts_with("invalid `path`"));

    let no_repo = run(&ToolCtx::new(16_384), &args("src/lib.rs"));
    assert_eq!(no_repo.status, ToolStatus::Error);
    assert_eq!(no_repo.text, "no repository is open for this review");
}

#[cfg(feature = "javascript")]
#[test]
fn deep_nesting_does_not_overflow_the_stack() {
    let depth = 3_000;
    let mut source = String::new();
    for i in 0..depth {
        source.push_str(&format!("function f{i}() {{\n"));
    }
    for _ in 0..depth {
        source.push_str("}\n");
    }
    let language = Language::for_path("deep.js").unwrap();
    let outline = syntax::outline(language, source.as_bytes(), NO_LIMIT).unwrap();
    assert_eq!(outline.symbols.len(), depth);
    assert_eq!(outline.symbols.last().unwrap().depth, depth - 1);
}

#[test]
fn declares_no_effects_and_lists_the_languages_in_its_description() {
    let tool = OutlineTool::new();
    assert!(tool.manifest().effects.is_empty());
    let definition = tool.definition();
    assert_eq!(definition.name, ID);
    assert!(definition.description.contains(&supported_files()));
    serde_json::from_str::<serde_json::Value>(&definition.parameters).unwrap();
}

#[cfg(feature = "rust")]
#[test]
fn parse_and_query_stop_at_their_deadline() {
    let rust = Language::for_path("braces.rs").unwrap();
    let source = open_braces();
    let timed_out = ParseError::TimedOut { language: "Rust" };

    // A deadline that has passed stops the parse.
    assert_eq!(
        syntax::parse(rust, &source, Instant::now()).unwrap_err(),
        timed_out
    );

    // A parse that is already running stops at its deadline. Without one, 1 MiB of `a?b:` takes
    // about 10 s to parse in a release build.
    let slow_parse: Vec<u8> = b"a?b:".iter().copied().cycle().take(1024 * 1024).collect();
    let start = Instant::now();
    let result = syntax::parse(rust, &slow_parse, start + Duration::from_millis(100));
    let elapsed = start.elapsed();
    assert_eq!(result.unwrap_err(), timed_out);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");

    // The query stops at its own deadline, long before it would finish.
    let tree = syntax::parse(rust, &source, no_deadline()).unwrap();
    let start = Instant::now();
    let result = syntax::symbols(rust, &tree, &source, start + Duration::from_millis(100));
    let elapsed = start.elapsed();
    assert_eq!(result.unwrap_err(), timed_out);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

#[cfg(feature = "rust")]
#[test]
fn returns_a_tool_error_when_a_file_takes_too_long_to_parse() {
    let source = open_braces();
    let ctx = ctx_with(50_000, &[("src/braces.rs", &source)]);
    let start = Instant::now();
    let output = run(&ctx, &args("src/braces.rs"));
    let elapsed = start.elapsed();
    assert_eq!(output.status, ToolStatus::Error, "{}", output.text);
    assert_eq!(
        output.text,
        "`outline` stopped after 2 s because `src/braces.rs` takes too long to parse. Use `read` \
         to see the file."
    );
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
}

/// Checks the start line, kind and name of every symbol in `source`, in source order. The tool
/// description's sentence about where ranges start must hold for every case pinned with this.
#[cfg(any(
    feature = "go",
    feature = "javascript",
    feature = "python",
    feature = "rust",
    feature = "typescript"
))]
fn assert_starts(path: &str, source: &str, expected: &[(usize, &str)]) {
    let language = Language::for_path(path).expect("language compiled in");
    let outline = syntax::outline(language, source.as_bytes(), NO_LIMIT).unwrap();
    assert!(!outline.has_syntax_errors, "{path} fixture has errors");
    let actual: Vec<(usize, String)> = outline
        .symbols
        .iter()
        .map(|s| (s.start_line, format!("{} {}", s.kind, s.name)))
        .collect();
    let actual: Vec<(usize, &str)> = actual.iter().map(|(l, s)| (*l, s.as_str())).collect();
    assert_eq!(actual, expected, "{path}");
}

#[cfg(feature = "python")]
#[test]
fn python_ranges_start_below_comments_and_decorators() {
    let source = concat!(
        "# comment\n",
        "@decorator\n",
        "class Widget:\n",
        "    # comment\n",
        "    @property\n",
        "    def size(self):\n",
        "        return 1\n",
        "\n",
        "@functools.cache\n",
        "def helper():\n",
        "    pass\n",
    );
    assert_starts(
        "a.py",
        source,
        &[
            (3, "class Widget"),
            (6, "method size"),
            (10, "function helper"),
        ],
    );
}

#[cfg(feature = "rust")]
#[test]
fn rust_ranges_start_below_doc_comments_and_attributes() {
    let source = concat!(
        "/// Doc.\n",
        "#[derive(Debug)]\n",
        "pub struct Point;\n",
        "\n",
        "#[cfg(test)]\n",
        "pub(crate) mod tests {}\n",
        "\n",
        "impl Point {\n",
        "    /// Doc.\n",
        "    #[inline]\n",
        "    pub fn new() -> Self {\n",
        "        Point\n",
        "    }\n",
        "}\n",
        "\n",
        "#[macro_export]\n",
        "macro_rules! point {\n",
        "    () => {};\n",
        "}\n",
        "\n",
        "pub trait Shape {}\n",
        "pub const ORIGIN: Point = Point;\n",
    );
    assert_starts(
        "a.rs",
        source,
        &[
            (3, "struct Point"),
            (6, "module tests"),
            (8, "impl Point"),
            (11, "method new"),
            (17, "macro point"),
            (21, "trait Shape"),
            (22, "const ORIGIN"),
        ],
    );
}

#[cfg(feature = "go")]
#[test]
fn go_ranges_start_below_doc_comments_and_at_the_name_in_a_group() {
    let source = concat!(
        "package shapes\n",
        "\n",
        "// Area doc.\n",
        "func Area() int { return 0 }\n",
        "\n",
        "// Scale doc.\n",
        "func (p *Point) Scale() {}\n",
        "\n",
        "type (\n",
        "\tPoint struct{}\n",
        "\tSize int\n",
        ")\n",
        "\n",
        "const (\n",
        "\tZero = 0\n",
        ")\n",
        "\n",
        "type Shape interface{}\n",
    );
    assert_starts(
        "a.go",
        source,
        &[
            (4, "function Area"),
            (7, "method (p *Point) Scale"),
            (10, "struct Point"),
            (11, "type Size"),
            (15, "const Zero"),
            (18, "interface Shape"),
        ],
    );
}

/// Decorated and exported JavaScript and TypeScript definitions. Lines 9 and 10 hold
/// `export @dec class B`, and lines 14 and 15 hold `export const g = () => {}`.
#[cfg(any(feature = "javascript", feature = "typescript"))]
const DECORATED_SCRIPT: &str = concat!(
    "/** Doc. */\n",
    "@dec\n",
    "class A {\n",
    "  @mdec\n",
    "  m() {}\n",
    "  @fdec\n",
    "  field = () => {};\n",
    "}\n",
    "export @dec\n",
    "class B {}\n",
    "@edec\n",
    "export class C {}\n",
    "export function f() {}\n",
    "export const\n",
    "  g = () => {};\n",
);

#[cfg(feature = "javascript")]
#[test]
fn javascript_ranges_start_at_a_decorator_or_below_it() {
    assert_starts(
        "a.js",
        DECORATED_SCRIPT,
        &[
            // The decorator on a class, a method or a field starts the range.
            (2, "class A"),
            (4, "method m"),
            (6, "method field"),
            (9, "class B"),
            // A decorator before `export` sits above it.
            (12, "class C"),
            (13, "function f"),
            // An arrow function held by a variable starts at the variable's name.
            (15, "function g"),
        ],
    );
}

#[cfg(feature = "typescript")]
#[test]
fn typescript_and_tsx_ranges_start_at_a_decorator_or_below_it() {
    let typescript = format!(
        "{DECORATED_SCRIPT}{}",
        concat!(
            "export interface I {}\n",
            "export type T = number;\n",
            "export enum E {}\n",
        )
    );
    // As in JavaScript, except that a method's decorator sits above the method.
    let decorated = [
        (2, "class A"),
        (5, "method m"),
        (6, "method field"),
        (9, "class B"),
        (12, "class C"),
        (13, "function f"),
    ];
    let mut expected = decorated.to_vec();
    expected.extend([
        (15, "function g"),
        (16, "interface I"),
        (17, "type T"),
        (18, "enum E"),
    ]);
    assert_starts("a.ts", &typescript, &expected);

    let tsx = DECORATED_SCRIPT.replace("g = () => {};", "App = () => <div />;");
    let mut expected = decorated.to_vec();
    expected.push((15, "function App"));
    assert_starts("a.tsx", &tsx, &expected);
}

/// 30,000 nested modules on one line: a 205 KiB file whose full outline would hold about 900 MB
/// of indentation. Only the lines that fit the bound are formatted.
#[cfg(feature = "rust")]
#[test]
fn deep_nesting_stays_inside_the_bound_without_formatting_every_line() {
    let depth = 30_000;
    let source = format!("{}{}", "mod a{".repeat(depth), "}".repeat(depth));
    let bound = 50_000;
    let ctx = ctx_with(bound, &[("src/deep.rs", source.as_bytes())]);
    let started = Instant::now();
    let output = run(&ctx, &args("src/deep.rs"));
    let elapsed = started.elapsed();
    assert_eq!(output.status, ToolStatus::Ok, "{}", output.text);
    assert!(output.text.len() <= bound as usize, "{}", output.text.len());
    assert!(
        output
            .text
            .starts_with("src/deep.rs (Rust): 30000 symbols\n1-1 module a\n  1-1 module a\n"),
        "{}",
        &output.text[..200]
    );
    assert!(
        output
            .text
            .contains(" of 30000 symbols. The rest start at line 1 and do not fit"),
        "{}",
        &output.text[output.text.len() - 200..]
    );
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

/// A name node can hold other definitions: each `impl`'s type here holds the next `impl`. A
/// symbol keeps only the first characters of its name, so the names of nested symbols do not
/// copy the nested text again at every level.
#[cfg(feature = "rust")]
#[test]
fn a_name_that_holds_other_definitions_keeps_only_its_first_characters() {
    let depth = 2_000;
    let source = format!(
        "{}{}",
        "impl T for [u8; {".repeat(depth),
        " 1 }] {}".repeat(depth)
    );
    let language = Language::for_path("a.rs").unwrap();
    let outline = syntax::outline(language, source.as_bytes(), NO_LIMIT).unwrap();
    assert!(!outline.has_syntax_errors);
    assert_eq!(outline.symbols.len(), depth);
    let outer = &outline.symbols[0].name;
    assert!(
        outer.starts_with("T for [u8; {impl T for [u8; {impl"),
        "{outer}"
    );
    assert!(outer.ends_with("..."), "{outer}");
    assert_eq!(outer.chars().count(), syntax::MAX_NAME_CHARS + "...".len());
    assert_eq!(outline.symbols[depth - 1].name, "T for [u8; { 1 }]");
}

/// The `render` of 0a19c13, which formatted every line before it checked the bound. The
/// differential test below checks that the bounded `render` gives the same text.
#[cfg(feature = "rust")]
fn eager_render(path: &RepoPath, language: Language, outline: &Outline, bound: usize) -> String {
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
    let lines: Vec<String> = symbols.iter().map(eager_symbol_line).collect();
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

#[cfg(feature = "rust")]
fn eager_symbol_line(symbol: &Symbol) -> String {
    let mut name: String = symbol.name.chars().take(syntax::MAX_NAME_CHARS).collect();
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

/// A small xorshift generator, so the differential tests are the same on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// The bounded `render` gives the text the eager one gave, for symbol sets with deep nesting,
/// line numbers out of order, multi-byte and cut names, and syntax errors, at every bound from 0
/// to 60, every bound within 60 bytes of the full length, random bounds and `usize::MAX`.
#[cfg(feature = "rust")]
#[test]
fn render_matches_the_eager_render_at_every_bound() {
    use syntax::SymbolKind as K;
    let kinds = [
        K::Function,
        K::Method,
        K::Class,
        K::Impl,
        K::Module,
        K::Interface,
    ];
    let alphabet = ['a', 'Z', '_', '0', 'é', '日', '🦀'];
    let language = Language::for_path("a.rs").unwrap();
    let path = RepoPath::new("src/日本/a.rs").unwrap();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..250 {
        let count = rng.below(40);
        let (mut depth, mut line) = (0, 1);
        let symbols: Vec<Symbol> = (0..count)
            .map(|_| {
                depth = match rng.below(20) {
                    0 => 40 + rng.below(200),
                    1..=4 => 0,
                    _ => (depth + rng.below(3)).saturating_sub(1),
                };
                line = match rng.below(10) {
                    0 => 1 + rng.below(2_000),
                    _ => line + rng.below(30),
                };
                let len = match rng.below(5) {
                    0 => 100 + rng.below(60),
                    _ => 1 + rng.below(12),
                };
                Symbol {
                    kind: kinds[rng.below(kinds.len())],
                    name: (0..len)
                        .map(|_| alphabet[rng.below(alphabet.len())])
                        .collect(),
                    start_line: line,
                    end_line: line + rng.below(50),
                    byte_range: 0..0,
                    depth,
                }
            })
            .collect();
        let outline = Outline {
            symbols,
            has_syntax_errors: rng.below(3) == 0,
        };
        // `syntax` now cuts long names; the eager `render` cut them itself.
        let mut cut = outline.clone();
        for symbol in &mut cut.symbols {
            symbol.name = syntax::symbol_name(&[syntax::NamePart::Source(symbol.name.as_bytes())]);
        }
        let full_len = eager_render(&path, language, &outline, usize::MAX).len();
        let mut bounds: Vec<usize> = (0..=60)
            .chain(full_len.saturating_sub(60)..=full_len + 2)
            .chain([usize::MAX])
            .collect();
        bounds.extend((0..20).map(|_| rng.below(full_len + 1)));
        for bound in bounds {
            assert_eq!(
                render(&path, language, &cut, bound),
                eager_render(&path, language, &outline, bound),
                "case {case}, bound {bound}, full length {full_len}"
            );
        }
    }
}

/// A line whose indent alone does not fit the bound is never formatted. Formatting this one
/// would overflow, as it did in the eager `render`.
#[cfg(feature = "rust")]
#[test]
fn render_never_formats_a_line_whose_indent_alone_passes_the_bound() {
    let symbol = |name: &str, depth| Symbol {
        kind: syntax::SymbolKind::Module,
        name: name.into(),
        start_line: 1,
        end_line: 1,
        byte_range: 0..0,
        depth,
    };
    let outline = Outline {
        symbols: vec![symbol("a", 0), symbol("b", usize::MAX), symbol("c", 0)],
        has_syntax_errors: false,
    };
    let path = RepoPath::new("src/a.rs").unwrap();
    let text = render(&path, Language::for_path("a.rs").unwrap(), &outline, 1_000);
    assert_eq!(
        text,
        "src/a.rs (Rust): 3 symbols\n1-1 module a\n[showing 1 of 3 symbols. The rest start at line 1 \
         and do not fit the output bound. Use `read` with `offset` 1 to see them.]"
    );
}

/// `symbol_name` gives the name the tool gave when it copied the whole text first: lossy UTF-8,
/// each run of whitespace made one space, then cut after `MAX_NAME_CHARS` characters with `...`.
#[test]
fn symbol_names_match_the_whole_text_cut_after_it_is_joined() {
    use syntax::NamePart::{Fixed, Source};
    fn whole(parts: &[syntax::NamePart<'_>]) -> String {
        let text: String = parts
            .iter()
            .map(|part| match part {
                Source(bytes) => String::from_utf8_lossy(bytes)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                Fixed(text) => text.to_string(),
            })
            .collect();
        let mut name: String = text.chars().take(syntax::MAX_NAME_CHARS).collect();
        if name.len() < text.len() {
            name.push_str("...");
        }
        name
    }
    let pieces: [&[u8]; 15] = [
        b"a",
        b"Zz",
        b" ",
        b"\t",
        b"\r\n",
        "\u{a0}".as_bytes(),
        "\u{3000}".as_bytes(),
        "é".as_bytes(),
        "日".as_bytes(),
        "🦀".as_bytes(),
        b"\xff",
        b"\xc3",
        b"\xe6\x97",
        b"{",
        b"}",
    ];
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut sources: Vec<(Vec<u8>, Vec<u8>)> = (0..3_000)
        .map(|_| {
            let mut source = || -> Vec<u8> {
                let count = match rng.below(4) {
                    0 => 100 + rng.below(200),
                    _ => rng.below(40),
                };
                (0..count)
                    .flat_map(|_| pieces[rng.below(pieces.len())].iter().copied())
                    .collect()
            };
            (source(), source())
        })
        .collect();
    // Names that end at, just before or just after the cut, with and without trailing space.
    for n in 115..=125 {
        for tail in ["", " ", "  x"] {
            let a = format!("{}{tail}", "x".repeat(n)).into_bytes();
            sources.push((a.clone(), b"y".to_vec()));
            sources.push((b" y ".to_vec(), a));
        }
    }
    for (case, (a, b)) in sources.iter().enumerate() {
        for parts in [
            vec![Source(a)],
            vec![Source(a), Fixed(" for "), Source(b)],
            vec![Source(a), Fixed(" "), Source(b)],
        ] {
            assert_eq!(
                syntax::symbol_name(&parts),
                whole(&parts),
                "case {case}: {a:?} {b:?}"
            );
        }
    }
}
