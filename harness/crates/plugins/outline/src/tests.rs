use std::collections::BTreeMap;
use std::sync::Arc;
#[cfg(feature = "rust")]
use std::time::{Duration, Instant};

use plugin_api::{RepoFiles, RepoListing, ToolStatus};

use super::*;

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

/// 256 KiB of `{`. The parse is quick, but without a deadline the Rust symbol query takes about
/// 35 s in a release build.
#[cfg(feature = "rust")]
fn open_braces() -> Vec<u8> {
    vec![b'{'; 256 * 1024]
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
        "1-1 impl ".len() + shared_syntax::MAX_NAME_CHARS + "...".len()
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

#[test]
fn declares_no_effects_and_lists_the_languages_in_its_description() {
    let tool = OutlineTool::new();
    assert!(tool.manifest().effects.is_empty());
    let definition = tool.definition();
    assert_eq!(definition.name, ID);
    assert!(definition.description.contains(&supported_files()));
    serde_json::from_str::<serde_json::Value>(&definition.parameters).unwrap();
}

/// The description stays word for word what it was before the list of supported files moved
/// into `shared-syntax`.
#[cfg(all(
    feature = "go",
    feature = "javascript",
    feature = "python",
    feature = "rust",
    feature = "typescript"
))]
#[test]
fn the_description_text_is_unchanged() {
    assert_eq!(
        OutlineTool::new().definition().description,
        "List the symbols of one file in the PR head tree: the line range, kind and name of each \
         function, method, type and module, indented by nesting. Comments, Rust attributes and \
         Python decorators sit above a symbol's start line. In JavaScript, TypeScript and TSX, a \
         decorator sits on the start line or above it. An entry in a Go `type (...)` or \
         `const (...)` group, and a variable that holds an arrow function, start at the name. \
         Supported files: Go (.go), JavaScript (.js, .jsx, .mjs, .cjs), Python (.py, .pyi), Rust \
         (.rs), TypeScript (.ts, .mts, .cts), TSX (.tsx). Use it to see a file's structure, then \
         `read` the lines you need."
    );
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
    let mut name: String = symbol
        .name
        .chars()
        .take(shared_syntax::MAX_NAME_CHARS)
        .collect();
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

/// The name that `shared-syntax` gives a symbol whose name is valid UTF-8 with no whitespace:
/// the first `MAX_NAME_CHARS` characters, then `...` when the name is longer. The `shared-syntax`
/// tests check the whole rule.
#[cfg(feature = "rust")]
fn cut_name(name: &str) -> String {
    let mut cut: String = name.chars().take(shared_syntax::MAX_NAME_CHARS).collect();
    if cut.len() < name.len() {
        cut.push_str("...");
    }
    cut
}

/// A small xorshift generator, so the differential tests are the same on every run.
#[cfg(feature = "rust")]
struct Rng(u64);

#[cfg(feature = "rust")]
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
    use shared_syntax::SymbolKind as K;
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
        // `shared-syntax` now cuts long names; the eager `render` cut them itself.
        let mut cut = outline.clone();
        for symbol in &mut cut.symbols {
            symbol.name = cut_name(&symbol.name);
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
        kind: shared_syntax::SymbolKind::Module,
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
