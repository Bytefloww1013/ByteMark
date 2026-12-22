use std::time::{Duration, Instant};

use super::*;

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
    let outline = crate::outline(language, source.as_bytes(), NO_LIMIT).unwrap();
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
        let tree = crate::parse(language, b"", no_deadline()).unwrap();
        let symbols = crate::symbols(language, &tree, b"", no_deadline())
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
    let outline = crate::outline(language, source.as_bytes(), NO_LIMIT).unwrap();
    assert_eq!(outline.symbols.len(), depth);
    assert_eq!(outline.symbols.last().unwrap().depth, depth - 1);
}

#[cfg(feature = "rust")]
#[test]
fn parse_and_query_stop_at_their_deadline() {
    let rust = Language::for_path("braces.rs").unwrap();
    let source = open_braces();
    let timed_out = ParseError::TimedOut { language: "Rust" };

    // A deadline that has passed stops the parse.
    assert_eq!(
        crate::parse(rust, &source, Instant::now()).unwrap_err(),
        timed_out
    );

    // A parse that is already running stops at its deadline. Without one, 1 MiB of `a?b:` takes
    // about 10 s to parse in a release build.
    let slow_parse: Vec<u8> = b"a?b:".iter().copied().cycle().take(1024 * 1024).collect();
    let start = Instant::now();
    let result = crate::parse(rust, &slow_parse, start + Duration::from_millis(100));
    let elapsed = start.elapsed();
    assert_eq!(result.unwrap_err(), timed_out);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");

    // The query stops at its own deadline, long before it would finish.
    let tree = crate::parse(rust, &source, no_deadline()).unwrap();
    let start = Instant::now();
    let result = crate::symbols(rust, &tree, &source, start + Duration::from_millis(100));
    let elapsed = start.elapsed();
    assert_eq!(result.unwrap_err(), timed_out);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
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
    let outline = crate::outline(language, source.as_bytes(), NO_LIMIT).unwrap();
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
    let outline = crate::outline(language, source.as_bytes(), NO_LIMIT).unwrap();
    assert!(!outline.has_syntax_errors);
    assert_eq!(outline.symbols.len(), depth);
    let outer = &outline.symbols[0].name;
    assert!(outline.symbols[0].name_truncated);
    assert!(
        outer.starts_with("T for [u8; {impl T for [u8; {impl"),
        "{outer}"
    );
    assert_eq!(
        outer.chars().count(),
        crate::MAX_NAME_CHARS + crate::NAME_LOOKAHEAD_CHARS
    );
    assert_eq!(outline.symbols[depth - 1].name, "T for [u8; { 1 }]");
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

/// `symbol_name` gives the name the tool gave when it copied the whole text first: lossy UTF-8,
/// each run of whitespace made one space, then cut after `MAX_NAME_CHARS` and
/// `NAME_LOOKAHEAD_CHARS` characters.
#[test]
fn symbol_names_match_the_whole_text_cut_after_it_is_joined() {
    use crate::NamePart::{Fixed, Source};
    fn whole(parts: &[crate::NamePart<'_>]) -> (String, bool) {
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
        let name: String = text
            .chars()
            .take(crate::MAX_NAME_CHARS + crate::NAME_LOOKAHEAD_CHARS)
            .collect();
        let truncated = name.len() < text.len();
        (name, truncated)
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
    let most = crate::MAX_NAME_CHARS + crate::NAME_LOOKAHEAD_CHARS;
    for n in most - 5..=most + 5 {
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
                crate::symbol_name(&parts),
                whole(&parts),
                "case {case}: {a:?} {b:?}"
            );
        }
    }
}
