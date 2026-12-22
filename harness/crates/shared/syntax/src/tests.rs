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
    assert!(
        outer.starts_with("T for [u8; {impl T for [u8; {impl"),
        "{outer}"
    );
    assert!(outer.ends_with("..."), "{outer}");
    assert_eq!(outer.chars().count(), crate::MAX_NAME_CHARS + "...".len());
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
/// each run of whitespace made one space, then cut after `MAX_NAME_CHARS` characters with `...`.
#[test]
fn symbol_names_match_the_whole_text_cut_after_it_is_joined() {
    use crate::NamePart::{Fixed, Source};
    fn whole(parts: &[crate::NamePart<'_>]) -> String {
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
        let mut name: String = text.chars().take(crate::MAX_NAME_CHARS).collect();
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
                crate::symbol_name(&parts),
                whole(&parts),
                "case {case}: {a:?} {b:?}"
            );
        }
    }
}

/// (callee, line, caller name) for each call site that `index` finds in `source`.
#[cfg(any(
    feature = "go",
    feature = "javascript",
    feature = "python",
    feature = "rust",
    feature = "typescript"
))]
fn call_summary(path: &str, source: &str) -> Vec<(String, usize, Option<String>)> {
    let language = Language::for_path(path).expect("language compiled in");
    let index = crate::index(language, source.as_bytes(), no_deadline()).unwrap();
    assert!(!index.has_syntax_errors, "{path} fixture has errors");
    index
        .calls
        .iter()
        .map(|call| {
            let caller = call
                .caller
                .map(|caller| index.definitions[caller].symbol.name.clone());
            (call.callee.clone(), call.line, caller)
        })
        .collect()
}

#[cfg(any(
    feature = "go",
    feature = "javascript",
    feature = "python",
    feature = "rust",
    feature = "typescript"
))]
fn call(callee: &str, line: usize, caller: Option<&str>) -> (String, usize, Option<String>) {
    (callee.to_string(), line, caller.map(str::to_string))
}

#[test]
fn every_compiled_language_loads_its_call_query() {
    for language in Language::all() {
        let index = crate::index(language, b"", no_deadline())
            .unwrap_or_else(|err| panic!("{language:?}: {err}"));
        assert!(index.definitions.is_empty(), "{language:?}");
        assert!(index.calls.is_empty(), "{language:?}");
    }
}

#[cfg(feature = "rust")]
#[test]
fn indexes_rust_calls_with_their_innermost_caller() {
    let source = "\
const LIMIT: u32 = compute();

impl Counter {
    fn tick(&mut self) {
        self.bump();
        Counter::reset::<u8>();
        helpers::log(format!(\"{}\", hidden()));
        fn inner() {
            deep();
        }
        after();
    }
}

fn main() {
    let c = Counter::new();
    c.tick();
    parse::<u32>(\"1\");
    my_macro!();
}
";
    assert_eq!(
        call_summary("src/lib.rs", source),
        vec![
            call("compute", 1, Some("LIMIT")),
            call("bump", 5, Some("tick")),
            call("reset", 6, Some("tick")),
            call("log", 7, Some("tick")),
            call("format", 7, Some("tick")),
            call("deep", 9, Some("inner")),
            call("after", 11, Some("tick")),
            call("new", 16, Some("main")),
            call("tick", 17, Some("main")),
            call("parse", 18, Some("main")),
            call("my_macro", 19, Some("main")),
        ]
    );
}

#[cfg(feature = "python")]
#[test]
fn indexes_python_calls_with_their_innermost_caller() {
    let source = "\
import os

setup()

class Runner:
    limit = compute()

    def run(self):
        self.prepare()
        os.path.join('a', 'b')
        return Result(1)
";
    assert_eq!(
        call_summary("tool.py", source),
        vec![
            call("setup", 3, None),
            call("compute", 6, Some("Runner")),
            call("prepare", 9, Some("run")),
            call("join", 10, Some("run")),
            call("Result", 11, Some("run")),
        ]
    );
}

#[cfg(feature = "go")]
#[test]
fn indexes_go_calls_with_their_innermost_caller() {
    let source = "\
package main

func (c *Counter) Inc() {
	c.add(1)
	fmt.Println(c)
}

func main() {
	run()
}
";
    assert_eq!(
        call_summary("main.go", source),
        vec![
            call("add", 4, Some("(c *Counter) Inc")),
            call("Println", 5, Some("(c *Counter) Inc")),
            call("run", 9, Some("main")),
        ]
    );
    let language = Language::for_path("main.go").unwrap();
    let index = crate::index(language, source.as_bytes(), no_deadline()).unwrap();
    let call_names: Vec<&str> = index
        .definitions
        .iter()
        .map(|definition| definition.call_name.as_str())
        .collect();
    assert_eq!(call_names, ["Inc", "main"]);
}

#[cfg(any(feature = "javascript", feature = "typescript"))]
const SCRIPT_WITH_CALLS: &str = "\
class Shop {
  #total() {
    return sum(this.items);
  }
  pay() {
    this.#total();
    return new Receipt(api.client.send());
  }
}
const helper = () => new models.Order();
start();
";

#[cfg(any(feature = "javascript", feature = "typescript"))]
fn script_calls() -> Vec<(String, usize, Option<String>)> {
    vec![
        call("sum", 3, Some("#total")),
        call("#total", 6, Some("pay")),
        call("Receipt", 7, Some("pay")),
        call("send", 7, Some("pay")),
        call("Order", 10, Some("helper")),
        call("start", 11, None),
    ]
}

#[cfg(feature = "javascript")]
#[test]
fn indexes_javascript_calls_and_constructors() {
    assert_eq!(call_summary("shop.js", SCRIPT_WITH_CALLS), script_calls());
}

#[cfg(feature = "typescript")]
#[test]
fn indexes_typescript_and_tsx_calls_and_constructors() {
    assert_eq!(call_summary("shop.ts", SCRIPT_WITH_CALLS), script_calls());
    assert_eq!(call_summary("shop.tsx", SCRIPT_WITH_CALLS), script_calls());
    assert_eq!(
        call_summary("generic.ts", "function f() { return parse<number>(x); }\n"),
        vec![call("parse", 1, Some("f"))]
    );
}

/// `index` lists the same symbols as `outline` for the same file, from one parse.
#[cfg(feature = "rust")]
#[test]
fn index_definitions_are_the_outline_symbols() {
    let source = "\
mod a {
    pub struct S;
    impl std::fmt::Display for S {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }
    }
    impl<T> Vec<T> { fn push(&mut self) {} }
}
broken(
";
    let language = Language::for_path("a.rs").unwrap();
    let outline = crate::outline(language, source.as_bytes(), NO_LIMIT).unwrap();
    let index = crate::index(language, source.as_bytes(), no_deadline()).unwrap();
    assert!(index.has_syntax_errors);
    assert_eq!(index.has_syntax_errors, outline.has_syntax_errors);
    let symbols: Vec<Symbol> = index
        .definitions
        .iter()
        .map(|definition| definition.symbol.clone())
        .collect();
    assert_eq!(symbols, outline.symbols);
    let call_names: Vec<&str> = index
        .definitions
        .iter()
        .map(|definition| definition.call_name.as_str())
        .collect();
    assert_eq!(call_names, ["a", "S", "S", "fmt", "Vec", "push"]);
}

/// A call name is the identifier's whole text, decoded as `read` decodes it, so a held secret
/// in it reaches the redactor whole. Only a name longer than [`crate::MAX_NAME_CHARS`]
/// characters is cut, and the cut ends in `...`.
#[test]
fn call_names_keep_the_whole_identifier_and_cut_only_a_long_one() {
    let cases: &[(&[u8], &str)] = &[
        (b"run", "run"),
        (b"#total", "#total"),
        (b"r#type", "r#type"),
        (b"$store", "$store"),
        ("größe".as_bytes(), "größe"),
        ("नमस्ते".as_bytes(), "नमस्ते"),
        (b"ghp_\\u004dZq", "ghp_\\u004dZq"),
        (b"ghp_\xffZq", "ghp_\u{fffd}Zq"),
        (b"", ""),
    ];
    for (text, expected) in cases {
        assert_eq!(crate::call_name(text), *expected, "{text:?}");
    }
    // The whole name, decoded, up to the cut: whatever characters it holds and wherever they
    // sit, `\` and an invalid byte included, before or after the bytes that `call_name` reads.
    let max = crate::MAX_NAME_CHARS;
    let mut long: Vec<Vec<u8>> = vec![
        "x".repeat(max + 1).into_bytes(),
        "😀".repeat(max).into_bytes(),
        "😀".repeat(max + 1).into_bytes(),
        format!("{}x", "😀".repeat(max)).into_bytes(),
        format!("{}😀", "a".repeat(4 * max + 3)).into_bytes(),
        b"\xf0\x9f\x98".repeat(max + 1),
        b"\xff".repeat(max),
    ];
    for at in [100, 119, 120, 364, 470, 483, 484, 485] {
        let mut name = b"a".repeat(at);
        name.extend_from_slice(b"\\u004dZq7\xffZq7");
        name.extend(b"b".repeat(40));
        long.push(name);
    }
    for text in long {
        let decoded = String::from_utf8_lossy(&text);
        let mut expected: String = decoded.chars().take(max).collect();
        if decoded.chars().count() > max {
            expected.push_str("...");
        }
        assert_eq!(crate::call_name(&text), expected, "{text:?}");
    }
    // A 1 MiB name costs no more than a short one, and keeps the cut.
    let huge = "y".repeat(1024 * 1024);
    assert_eq!(
        crate::call_name(huge.as_bytes()),
        format!("{}...", &huge[..max])
    );
}

/// The call query stops at the deadline that `index` passes to it, as the parse and the symbol
/// query do.
#[cfg(feature = "rust")]
#[test]
fn the_call_query_stops_at_its_deadline() {
    let rust = Language::for_path("braces.rs").unwrap();
    let source = open_braces();
    let tree = crate::parse(rust, &source, no_deadline()).unwrap();
    let start = Instant::now();
    let result = crate::calls(
        rust,
        &tree,
        &source,
        start + Duration::from_millis(100),
        &[],
    );
    let elapsed = start.elapsed();
    assert_eq!(
        result.unwrap_err(),
        ParseError::TimedOut { language: "Rust" }
    );
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    // A deadline that has passed stops `index` too.
    assert_eq!(
        crate::index(rust, &source, Instant::now()).unwrap_err(),
        ParseError::TimedOut { language: "Rust" }
    );
}

/// Each definition as `name -> call name`, and each call's name, as `index` gives them.
#[cfg(any(
    feature = "go",
    feature = "javascript",
    feature = "python",
    feature = "rust",
    feature = "typescript"
))]
fn call_names(path: &str, source: &str) -> (Vec<String>, Vec<String>) {
    let language = Language::for_path(path).expect("language compiled in");
    let index = crate::index(language, source.as_bytes(), no_deadline()).unwrap();
    assert!(!index.has_syntax_errors, "{path} fixture has errors");
    let definitions = index
        .definitions
        .iter()
        .map(|definition| format!("{} -> {}", definition.symbol.name, definition.call_name))
        .collect();
    let calls = index.calls.iter().map(|call| call.callee.clone()).collect();
    (definitions, calls)
}

/// A class whose methods have a string, computed, template and number name, none of which a
/// call can name, beside names that a call can.
#[cfg(any(feature = "javascript", feature = "typescript"))]
const SCRIPT_NAMES: &str = "\
class Client {
  \"foo-bar\"() { this.ping(); }
  [getKey()]() {}
  [`tpl`]() {}
  42() {}
  #secret() {}
  plain() {}
}
function bar() {}
function trigger() { bar(); obj[\"bar\"](); obj[key](); tag`x`; }
";

#[cfg(any(feature = "javascript", feature = "typescript"))]
fn script_names() -> Vec<String> {
    [
        "Client -> Client",
        "\"foo-bar\" -> ",
        "[getKey()] -> ",
        "[`tpl`] -> ",
        "42 -> ",
        "#secret -> #secret",
        "plain -> plain",
        "bar -> bar",
        "trigger -> trigger",
    ]
    .map(str::to_string)
    .to_vec()
}

/// A string, number, computed or template name gives no call name, so no call reaches the
/// method through a word inside it.
#[cfg(feature = "javascript")]
#[test]
fn javascript_names_only_identifiers() {
    let (definitions, calls) = call_names("a.js", SCRIPT_NAMES);
    assert_eq!(definitions, script_names());
    assert_eq!(calls, ["ping", "getKey", "bar", "tag"]);
}

#[cfg(feature = "typescript")]
#[test]
fn typescript_and_tsx_name_only_identifiers() {
    for path in ["a.ts", "a.tsx"] {
        let (definitions, calls) = call_names(path, SCRIPT_NAMES);
        assert_eq!(definitions, script_names(), "{path}");
        assert_eq!(calls, ["ping", "getKey", "bar", "tag"], "{path}");
    }
    let modules = "\
declare module \"pkg/utils\" {
  export function helper(): void;
}
namespace A.B {
  export function inner() {}
}
";
    let (definitions, _) = call_names("b.ts", modules);
    assert_eq!(
        definitions,
        [
            "\"pkg/utils\" -> ",
            "helper -> helper",
            "A.B -> B",
            "inner -> inner"
        ]
    );
}

#[cfg(feature = "python")]
#[test]
fn python_names_only_identifiers() {
    let source = "\
class Handler:
    def run(self):
        handlers[\"run\"]()
        getattr(self, \"run\")()
        self.done()
";
    let (definitions, calls) = call_names("a.py", source);
    assert_eq!(definitions, ["Handler -> Handler", "run -> run"]);
    assert_eq!(calls, ["getattr", "done"]);
}

#[cfg(feature = "go")]
#[test]
fn go_names_only_identifiers() {
    let source = "\
package main

func (c *Counter) Inc() {}

func main() {
	handlers[\"run\"]()
	Map[int](x)
	Pair[int, string](1, \"a\")
}
";
    let (definitions, calls) = call_names("main.go", source);
    assert_eq!(definitions, ["(c *Counter) Inc -> Inc", "main -> main"]);
    // Tree-sitter reads `Map[int](x)` as a call of the index expression `Map[int]`, so a call
    // with one type argument is not seen. Two type arguments cannot be an index, so `Pair` is.
    assert_eq!(calls, ["Pair"]);
}

#[cfg(feature = "rust")]
#[test]
fn rust_names_only_identifiers() {
    let source = "\
impl Tr for [u8; 4] {}
impl Tr for (A, B) {}
impl Tr for u8 {}
impl<'a, T> Tr for &'a mut Vec<T> {}
impl Tr for crate::model::Order {}
impl Tr for *const Q {}
fn main() { (handlers[0])(); run(); }
";
    let (definitions, calls) = call_names("a.rs", source);
    assert_eq!(
        definitions,
        [
            "Tr for [u8; 4] -> ",
            "Tr for (A, B) -> ",
            "Tr for u8 -> ",
            "Tr for &'a mut Vec<T> -> Vec",
            "Tr for crate::model::Order -> Order",
            "Tr for *const Q -> Q",
            "main -> main",
        ]
    );
    assert_eq!(calls, ["run"]);
}

/// Each definition as `name -> call name`, and each call's name, as `index` gives them for a
/// file that can have syntax errors.
fn call_names_of(path: &str, source: &[u8]) -> (Vec<String>, Vec<String>) {
    let language = Language::for_path(path).expect("language compiled in");
    let index = crate::index(language, source, no_deadline()).unwrap();
    let definitions = index
        .definitions
        .iter()
        .map(|definition| format!("{} -> {}", definition.symbol.name, definition.call_name))
        .collect();
    let calls = index.calls.iter().map(|call| call.callee.clone()).collect();
    (definitions, calls)
}

/// Every grammar ends an identifier at an invalid UTF-8 byte, and all but JavaScript's end it
/// at a `\`, so one word of the file becomes two identifiers. Neither piece is a name: a held
/// secret that the word holds would show as a piece that the redactor does not know. A `\` that
/// ends a line, a BOM and a no-break space are not part of a word.
#[cfg(all(
    feature = "go",
    feature = "javascript",
    feature = "python",
    feature = "rust",
    feature = "typescript"
))]
#[test]
fn a_word_that_the_parser_splits_gives_no_name() {
    let split: &[(&str, &[u8], &[&str])] = &[
        (
            "a.js",
            b"function ab\xffcd() {}\nfunction go() { ab\xffcd(); }\n",
            &["ab -> ", "go -> go"],
        ),
        (
            "a.ts",
            b"function ab\xffcd() {}\nfunction go() { ab\xffcd(); }\n",
            &["ab -> ", "go -> go"],
        ),
        (
            "a.py",
            b"def ab\xffcd():\n    pass\ndef go():\n    ab\xffcd()\n    ab\\u0063d()\n",
            &["ab -> ", "go -> go"],
        ),
        (
            "a.rs",
            b"fn ab\xffcd() {}\nfn go() { ab\xffcd(); ab\\u0063d(); }\n",
            &["ab -> ", "go -> go"],
        ),
        (
            "a.go",
            b"package p\nfunc ab\xffcd() {}\nfunc go() { ab\xffcd(); ab\\u0063d() }\n",
            &["ab -> "],
        ),
    ];
    for (path, source, definitions) in split {
        let (found, calls) = call_names_of(path, source);
        assert_eq!(found, *definitions, "{path}");
        assert!(calls.is_empty(), "{path}: {calls:?}");
    }
    let whole: &[(&str, &str, &[&str])] = &[
        ("b.py", "x = compute\\\n(1)\n", &["compute"]),
        (
            "b.js",
            "\u{feff}start();\nfunction go() {\u{a0}start(); }\n",
            &["start", "start"],
        ),
    ];
    for (path, source, expected) in whole {
        let (_, calls) = call_names_of(path, source.as_bytes());
        assert_eq!(calls, *expected, "{path}");
    }
}

/// A raw identifier keeps its `r#` in the definition and in the call, so the call finds it.
#[cfg(feature = "rust")]
#[test]
fn rust_raw_identifiers_keep_their_prefix() {
    let source = "fn r#type() {}\nfn main() { r#type(); }\n";
    let (definitions, calls) = call_names("a.rs", source);
    assert_eq!(definitions, ["r#type -> r#type", "main -> main"]);
    assert_eq!(calls, ["r#type"]);
}

/// A name with a combining mark, such as the virama in `नमस्ते`, is one name in the definition
/// and in the call.
#[cfg(any(feature = "javascript", feature = "python"))]
#[test]
fn a_name_with_a_combining_mark_stays_one_name() {
    for (path, source) in [
        #[cfg(feature = "javascript")]
        ("a.js", "function नमस्ते() {}\nfunction go() { नमस्ते(); }\n"),
        #[cfg(feature = "python")]
        ("a.py", "def नमस्ते():\n    pass\ndef go():\n    नमस्ते()\n"),
    ] {
        let (definitions, calls) = call_names(path, source);
        assert_eq!(definitions, ["नमस्ते -> नमस्ते", "go -> go"], "{path}");
        assert_eq!(calls, ["नमस्ते"], "{path}");
    }
}

/// `index` stops at a deadline that has passed before it parses even a tiny file, which the
/// parser's progress callback would finish before it first runs. `outline` keeps its own
/// behaviour: a tiny file still gets its symbols.
#[cfg(feature = "rust")]
#[test]
fn index_checks_its_deadline_before_it_parses() {
    let rust = Language::for_path("a.rs").unwrap();
    assert_eq!(
        crate::index(rust, b"fn a() {}", Instant::now()).unwrap_err(),
        ParseError::TimedOut { language: "Rust" }
    );
    let outline = crate::outline(rust, b"fn a() {}", Duration::ZERO).unwrap();
    assert_eq!(outline.symbols.len(), 1);
}

#[test]
fn supported_files_lists_each_compiled_language_with_its_extensions() {
    let expected: Vec<&str> = [
        #[cfg(feature = "go")]
        "Go (.go)",
        #[cfg(feature = "javascript")]
        "JavaScript (.js, .jsx, .mjs, .cjs)",
        #[cfg(feature = "python")]
        "Python (.py, .pyi)",
        #[cfg(feature = "rust")]
        "Rust (.rs)",
        #[cfg(feature = "typescript")]
        "TypeScript (.ts, .mts, .cts)",
        #[cfg(feature = "typescript")]
        "TSX (.tsx)",
    ]
    .to_vec();
    assert_eq!(crate::supported_files(), expected.join(", "));
}
