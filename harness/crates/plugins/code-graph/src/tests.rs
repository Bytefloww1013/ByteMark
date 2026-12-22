use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use plugin_api::{
    BoundedGitOutput, RepoEntry, RepoEntryKind, RepoFilesBatchResult, RepoListing, RepoReadError,
    ToolStatus,
};

use super::*;
use crate::out::{closing_note, cut_text};
use crate::source::{Excerpt, decode, excerpt, numbered_lines};

const HEAD: &str = "1111111111111111111111111111111111111111";

/// A head tree in memory that counts how often it is listed and records every path read and
/// every batch of paths.
struct MockRepo {
    head: String,
    entries: Vec<RepoEntry>,
    files: BTreeMap<String, Vec<u8>>,
    truncated: bool,
    list_delay: Duration,
    /// How long each file read takes. A batch ignores its timeout, as the default batch does.
    read_delay: Duration,
    fail_list: AtomicBool,
    lists: AtomicUsize,
    reads: Mutex<Vec<String>>,
    batches: Mutex<Vec<Vec<String>>>,
}

impl MockRepo {
    /// A tree of regular files, listed in path order as git lists them.
    fn new(files: &[(&str, &str)]) -> MockRepo {
        let mut repo = MockRepo {
            head: HEAD.to_string(),
            entries: Vec::new(),
            files: BTreeMap::new(),
            truncated: false,
            list_delay: Duration::ZERO,
            read_delay: Duration::ZERO,
            fail_list: AtomicBool::new(false),
            lists: AtomicUsize::new(0),
            reads: Mutex::new(Vec::new()),
            batches: Mutex::new(Vec::new()),
        };
        for (path, text) in files {
            repo.add_file(path, text.as_bytes().to_vec());
        }
        repo
    }

    fn add_file(&mut self, path: &str, bytes: Vec<u8>) {
        self.entries.push(RepoEntry::new(
            path,
            RepoEntryKind::File,
            "0",
            bytes.len() as u64,
        ));
        self.files.insert(path.to_string(), bytes);
    }

    /// A listed entry with no readable content.
    fn add_entry(&mut self, path: &str, kind: RepoEntryKind, size: u64) {
        self.entries.push(RepoEntry::new(path, kind, "0", size));
    }

    fn lists(&self) -> usize {
        self.lists.load(Ordering::SeqCst)
    }

    fn reads(&self) -> Vec<String> {
        self.reads.lock().unwrap().clone()
    }

    /// The batches read since the last call, and forgets them.
    #[cfg(feature = "rust")]
    fn take_batches(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut *self.batches.lock().unwrap())
    }
}

impl RepoFiles for MockRepo {
    fn base_sha(&self) -> &str {
        "0000000000000000000000000000000000000000"
    }

    fn head_sha(&self) -> &str {
        &self.head
    }

    fn list_tree(&self, _prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.list_delay);
        if self.fail_list.load(Ordering::SeqCst) {
            return Err(RepoReadError::Git("listing failed".into()));
        }
        Ok(RepoListing::new(self.entries.clone(), self.truncated))
    }

    fn read_files_batch(
        &self,
        paths: &[RepoPath],
        cap: u64,
        _timeout: Duration,
    ) -> RepoFilesBatchResult {
        self.batches
            .lock()
            .unwrap()
            .push(paths.iter().map(|path| path.as_str().to_string()).collect());
        Ok(paths.iter().map(|path| self.read_file(path, cap)).collect())
    }

    fn read_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
        std::thread::sleep(self.read_delay);
        self.reads.lock().unwrap().push(path.as_str().to_string());
        let kind = self
            .entries
            .iter()
            .find(|entry| entry.path == path.as_str())
            .map(|entry| entry.kind);
        if kind.is_some_and(|kind| kind != RepoEntryKind::File) {
            return Err(RepoReadError::NotAFile("not a regular file".into()));
        }
        if path.as_str().ends_with("unreadable.rs") {
            return Err(RepoReadError::Git("bad object".into()));
        }
        match self.files.get(path.as_str()) {
            Some(bytes) if bytes.len() as u64 > cap => Err(RepoReadError::TooLarge { cap }),
            Some(bytes) => Ok(Some(bytes.clone())),
            None => Ok(None),
        }
    }
}

fn ctx(bound: u64, repo: &Arc<MockRepo>) -> ToolCtx {
    ToolCtx::new(bound).with_repo(Arc::clone(repo) as Arc<dyn RepoFiles>)
}

fn names(symbols: &[&str]) -> String {
    serde_json::json!({ "symbols": symbols }).to_string()
}

fn call(tool: &CodeGraphTool, ctx: &ToolCtx, args: &str) -> String {
    let output = tool.run(ctx, args);
    assert_eq!(output.status, ToolStatus::Ok, "{}", output.text);
    output.text
}

fn error(tool: &CodeGraphTool, ctx: &ToolCtx, args: &str) -> String {
    let output = tool.run(ctx, args);
    assert_eq!(output.status, ToolStatus::Error, "{}", output.text);
    output.text
}

/// A redactor that holds one value and cuts as the kernel's redactor does: it replaces each copy
/// of the value it sees, lookahead included; when the output is truncated, it also hides the
/// longest start of the value that ends what it sees; it drops every byte from `cap` on, and
/// returns at most `cap` bytes.
struct Held {
    value: &'static str,
    /// Whether `redact_text` redacts too. Off, only the cuts hide the value, so a test sees each
    /// cut on its own.
    rewrite: bool,
    /// Whether a truncated output hides the start of the value that ends it. Off, only the
    /// lookahead finds a value on a cut, so a test sees that the redactor gets its lookahead.
    prefix: bool,
    /// The bytes past a cut that it asks to see. The kernel's covers each held value as written
    /// but not every escaped form, which can be longer.
    lookahead: usize,
}

/// A redactor that holds `value` and does everything the kernel's does.
fn holding(value: &'static str) -> Held {
    Held {
        value,
        rewrite: true,
        prefix: true,
        lookahead: value.len(),
    }
}

/// A value that no test text holds: with it, [`Held`] changes nothing but still cuts.
const NEVER: &str = "\u{7}\u{7}";

impl OutputRedactor for Held {
    fn lookahead_bytes(&self) -> usize {
        self.lookahead
    }

    fn finalize_bounded(&self, bytes: &[u8], cap: usize, truncated: bool) -> BoundedGitOutput {
        let text = String::from_utf8_lossy(bytes);
        let mut limit = cap.min(text.len());
        while !text.is_char_boundary(limit) {
            limit -= 1;
        }
        let mut spans: Vec<(usize, usize)> = text
            .match_indices(self.value)
            .map(|(at, value)| (at, at + value.len()))
            .collect();
        if truncated
            && self.prefix
            && let Some(len) = (1..self.value.len())
                .rev()
                .find(|&len| text.ends_with(&self.value[..len]))
            && text.len() - len < limit
        {
            spans.push((text.len() - len, text.len()));
        }
        spans.sort_unstable();
        let mut out = String::new();
        let mut at = 0;
        for (start, end) in spans {
            if start >= limit {
                break;
            }
            if start >= at {
                out.push_str(&text[at..start]);
                out.push_str("[REDACTED]");
            }
            at = at.max(end);
        }
        if at < limit {
            out.push_str(&text[at..limit]);
        }
        let mut end = cap.min(out.len());
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        BoundedGitOutput::new(out, truncated || bytes.len() > cap)
    }

    fn redact_text(&self, text: &str) -> Option<String> {
        (self.rewrite && text.contains(self.value)).then(|| text.replace(self.value, "[REDACTED]"))
    }

    fn redact_object_keys(&self, keys: &[String]) -> Result<Vec<String>, String> {
        Ok(keys.to_vec())
    }
}

#[test]
fn the_definition_is_read_only_and_its_schema_names_every_argument() {
    let tool = CodeGraphTool::new();
    assert_eq!(tool.manifest().id, ID);
    assert!(tool.manifest().effects.is_empty());
    assert!(EFFECTS.is_empty());
    let definition = tool.definition();
    assert_eq!(definition.name, ID);
    for words in [
        // What each name returns, with the numbers that README.md and the spec give.
        "For each name it returns the source of its first 10 definitions, the location of up to \
         40 more, up to 40 callers per called name, and up to 40 calls inside each shown \
         definition.",
        &format!(
            "the source of its first {MAX_SHOWN_DEFINITIONS} definitions, the location of up to \
             {MAX_LISTED_DEFINITIONS} more, up to {MAX_LISTED_CALLS} callers per called name, \
             and up to {MAX_LISTED_CALLS} calls inside each shown definition"
        ),
        &format!(
            "up to {MAX_SHOWN_SOURCE_BYTES} bytes of source, numbered as `read` numbers lines"
        ),
        &format!(
            "of up to {MAX_PATH_CALLS} calls, and at most {MAX_CALL_PATHS} paths, fewest calls \
             first"
        ),
        "Every link is a name match. Only an identifier gives a name, so a string, number or \
         computed name links nothing.",
        "Calls inside Rust macro arguments and Go calls with one type argument, such as \
         `Map[int](x)`, are not seen.",
        &format!("which can take up to {} s", INDEX_TIME_LIMIT.as_secs()),
        "an empty list of callers is not proof",
        "When the output reaches its bound, it ends with what it left out.",
        &format!("Supported files: {}.", shared_syntax::supported_files()),
    ] {
        assert!(
            definition.description.contains(words),
            "{}",
            definition.description
        );
    }
    let schema: serde_json::Value = serde_json::from_str(&definition.parameters).unwrap();
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], serde_json::json!(["symbols"]));
    assert_eq!(schema["properties"]["symbols"]["minItems"], 1);
    assert_eq!(schema["properties"]["symbols"]["maxItems"], MAX_NAMES);
    let properties: Vec<&String> = schema["properties"].as_object().unwrap().keys().collect();
    assert_eq!(properties, ["path", "symbols"]);
}

/// `n` with a comma between each group of three digits, as README.md writes numbers.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[test]
fn the_readme_and_the_spec_give_the_limits_the_code_uses() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    let section = readme
        .split("### Call graph (`code-graph`)")
        .nth(1)
        .and_then(|rest| rest.split("\n### ").next())
        .expect("README.md has a code-graph section");
    let spec = std::fs::read_to_string(root.join("docs/harness-v1-spec.md")).unwrap();
    let row = spec
        .lines()
        .find(|line| line.starts_with("| `Tool` | `code-graph` |"))
        .expect("the spec has a code-graph row");
    let returns = format!(
        "the source of its first {MAX_SHOWN_DEFINITIONS} definitions, the location of up to \
         {MAX_LISTED_DEFINITIONS} more, up to {MAX_LISTED_CALLS} callers per called name, and \
         up to {MAX_LISTED_CALLS} calls inside each shown definition"
    );
    for words in [
        format!("gives it 1 to {MAX_NAMES} names"),
        returns.clone(),
        format!("up to {} bytes of source", grouped(MAX_SHOWN_SOURCE_BYTES)),
        format!(
            "of up to {MAX_PATH_CALLS} calls, and at most {MAX_CALL_PATHS} paths, fewest calls \
             first"
        ),
        format!(
            "The index stops after {} seconds, {} files, {} MiB of source, {} definitions or {} \
             call sites. It skips files over {} MiB.",
            INDEX_TIME_LIMIT.as_secs(),
            grouped(MAX_FILES),
            MAX_INDEX_SOURCE_BYTES >> 20,
            grouped(MAX_DEFINITIONS),
            grouped(MAX_CALL_SITES),
            MAX_FILE_BYTES >> 20
        ),
    ] {
        assert!(section.contains(&words), "README.md lacks: {words}");
    }
    for words in [
        format!("Finds up to {MAX_NAMES} names"),
        returns,
        format!("at most {MAX_CALL_PATHS}, fewest calls first"),
    ] {
        assert!(row.contains(&words), "the spec lacks: {words}");
    }
}

#[test]
fn bad_arguments_are_errors_and_index_nothing() {
    let repo = Arc::new(MockRepo::new(&[("README.md", "# hi\n")]));
    let ctx = ctx(16_384, &repo);
    let tool = CodeGraphTool::new();
    let too_many: Vec<String> = (0..=MAX_NAMES).map(|n| format!("f{n}")).collect();
    let long = "x".repeat(MAX_NAME_CHARS + 4);
    for (args, reason) in [
        (
            r#"{"symbols":["a"],"depth":3}"#.to_string(),
            "unknown field `depth`",
        ),
        (r#"{"symbol":["a"]}"#.to_string(), "unknown field `symbol`"),
        (r#"{"path":"src"}"#.to_string(), "missing field `symbols`"),
        (r#"{"symbols":"a"}"#.to_string(), "invalid type"),
        (
            r#"{"symbols":[]}"#.to_string(),
            "`symbols` must list 1 to 8 names, not 0",
        ),
        (
            serde_json::json!({ "symbols": too_many }).to_string(),
            "`symbols` must list 1 to 8 names, not 9",
        ),
        (names(&[" "]), "`symbols` holds an empty name"),
        (names(&[&long]), "longer than 120 characters"),
        (
            r#"{"symbols":["a"],"path":"../etc"}"#.to_string(),
            "invalid `path`",
        ),
        (
            r#"{"symbols":["a"],"path":"/src"}"#.to_string(),
            "invalid `path`",
        ),
    ] {
        let text = error(&tool, &ctx, &args);
        assert!(text.contains(reason), "{args}: {text}");
    }
    assert_eq!(repo.lists(), 0, "a bad call lists nothing");
    assert!(repo.reads().is_empty(), "a bad call reads nothing");

    let no_repo = ToolCtx::new(16_384);
    let text = error(&tool, &no_repo, &names(&["a"]));
    assert_eq!(text, "no repository is open for this review");
}

#[test]
fn a_failed_listing_is_an_error_and_the_next_call_tries_again() {
    let repo = Arc::new(MockRepo::new(&[("README.md", "# hi\n")]));
    repo.fail_list.store(true, Ordering::SeqCst);
    let ctx = ctx(16_384, &repo);
    let tool = CodeGraphTool::new();
    let text = error(&tool, &ctx, &names(&["a"]));
    assert!(
        text.starts_with("`code-graph` cannot list the PR head tree:"),
        "{text}"
    );
    repo.fail_list.store(false, Ordering::SeqCst);
    let text = call(&tool, &ctx, &names(&["a"]));
    assert!(text.contains("`a`: no definition in the index."), "{text}");
    assert_eq!(repo.lists(), 2);
}

/// Links, submodules and other entries are counted and never read, with or without grammars.
#[test]
fn entries_that_are_not_regular_files_are_counted_and_never_read() {
    let mut repo = MockRepo::new(&[("README.md", "# hi\n")]);
    repo.add_entry("link.rs", RepoEntryKind::Symlink, 0);
    repo.add_entry("vendor/lib", RepoEntryKind::Submodule, 0);
    repo.add_entry("odd", RepoEntryKind::Other, 0);
    let repo = Arc::new(repo);
    let tool = CodeGraphTool::new();
    let text = call(&tool, &ctx(16_384, &repo), &names(&["a"]));
    assert!(
        text.contains(
            "The index is partial. Not indexed: 1 file in another language; 1 symbolic link, \
             never followed; 1 submodule, never entered; 1 other tree entry. A caller, callee \
             or path in those files is missing, so an empty list is not proof.\n"
        ),
        "{text}"
    );
    assert!(repo.reads().is_empty(), "{:?}", repo.reads());
}

#[test]
fn the_closing_note_says_what_did_not_fit() {
    let names = vec!["a".to_string(), "zzz".to_string()];
    let mut out = Out::new(1000, &names, "header\n".to_string(), &PassThrough);
    out.push(Entry::PathSummary, None, || "paths\n".to_string());
    out.push(Entry::Path, None, || "p".repeat(1000));
    // Once the output is full, no entry is formatted: this closure pins that cost.
    out.push(Entry::NameHeading, Some(0), || {
        unreachable!("no entry is formatted once the output is full")
    });
    out.push(Entry::Definition, Some(0), String::new);
    out.push(Entry::MoreDefinitions, Some(0), String::new);
    out.push(Entry::Callers, Some(0), String::new);
    out.push(Entry::Callers, Some(0), String::new);
    out.push(Entry::NameHeading, Some(1), String::new);
    assert_eq!(
        out.finish(),
        "header\npaths\n[The output stops at its 1000-byte bound. Left out: 1 call path, 2 name \
         headings, 1 definition, 1 list of more definitions, 2 lists of callers. Names with \
         results left out: `a`, `zzz`. Ask for fewer names, or narrow them with `path`.]\n"
    );

    // Only the heading of the last name is cut: the note still names it.
    let mut out = Out::new(300, &names, "header\n".to_string(), &PassThrough);
    out.push(Entry::NameHeading, Some(0), || "a\n".to_string());
    out.push(Entry::NameHeading, Some(1), || "z".repeat(300));
    assert_eq!(
        out.finish(),
        "header\na\n[The output stops at its 300-byte bound. Left out: 1 name heading. Names \
         with results left out: `zzz`. Ask for fewer names, or narrow them with `path`.]\n"
    );

    // When the note does not fit, whole entries are taken back from the end until it does.
    let mut out = Out::new(220, &names, "header\n".to_string(), &PassThrough);
    out.push(Entry::NameHeading, Some(0), || "a\n".to_string());
    out.push(Entry::Definition, Some(0), || "d".repeat(150) + "\n");
    out.push(Entry::Callers, Some(0), || "c".repeat(100));
    assert_eq!(
        out.finish(),
        "header\na\n[The output stops at its 220-byte bound. Left out: 1 definition, 1 list \
         of callers. Names with results left out: `a`. Ask for fewer names, or narrow them \
         with `path`.]\n"
    );

    // A bound too small for the header and the note cuts the note to fit.
    let mut out = Out::new(100, &names, "header\n".to_string(), &PassThrough);
    out.push(Entry::Path, None, || "p".repeat(150));
    let text = out.finish();
    assert!(text.len() <= 100, "{}", text.len());
    assert!(text.starts_with("header\n[The output stops at its 100-byte bound."));
}

/// The closing note reads every kind of entry, so a kind with no words cannot reach the model.
#[test]
fn every_kind_of_entry_has_words_in_the_note() {
    for kind in [
        Entry::PathSummary,
        Entry::Path,
        Entry::NameHeading,
        Entry::Definition,
        Entry::MoreDefinitions,
        Entry::Callers,
    ] {
        let (one, many) = kind.label();
        assert!(!one.is_empty() && !many.is_empty(), "{kind:?}");
        let note = closing_note(10, &[], &[(kind, None)]);
        assert!(note.contains(&format!("Left out: 1 {one}.")), "{note}");
    }
}

/// `decode` decodes as `read` does and counts the kept bytes in the text: a character that
/// the raw count splits is left out, and an invalid byte kept is its replacement character.
#[test]
fn decode_counts_the_kept_bytes_in_the_text() {
    for (bytes, raw, kept) in [
        (&b"a\xc3\xa9b"[..], 2, 1),
        (b"a\xc3\xa9b", 3, 3),
        (b"a\xffb", 1, 1),
        (b"a\xffb", 2, 4),
        (b"\xe2\x82", 1, 0),
        (b"ab", 9, 2),
    ] {
        let (text, at) = decode(bytes, raw);
        assert_eq!(text, String::from_utf8_lossy(bytes), "{bytes:?}");
        assert_eq!(at, kept, "{bytes:?} {raw}");
    }
}

/// [`numbered_lines`] splits and numbers the decoded text as `read` does: `str::lines` of
/// `String::from_utf8_lossy` of the whole file.
#[test]
fn numbered_lines_split_as_read_does() {
    for bytes in [
        &b""[..],
        b"\n",
        b"a",
        b"a\n",
        b"a\r",
        b"a\r\n",
        b"a\r\r\n",
        b"\r\n\r\n",
        b"a\n\rb\n",
        b"\xff\n\xe2\x82\r\n\xe2\x82\xac\xf0\x9f",
        b"caf\xc3\xa9\n\xc3\n\xa9\n",
        b"x\xed\xa0\x80y\n\xf4\x90\x80\x80",
    ] {
        let text = String::from_utf8_lossy(bytes);
        let lines: Vec<&str> = text.lines().collect();
        let expected: String = (7..)
            .zip(&lines)
            .map(|(number, line)| format!("{number}: {line}\n"))
            .collect();
        assert_eq!(
            numbered_lines(&text, 7),
            (expected, 7 + lines.len()),
            "{bytes:?}"
        );
    }
}

/// What `code-graph` showed for this definition before it kept only an excerpt: every line of
/// the whole file, cut at the same bound.
fn shown_from_whole_file(bytes: &[u8], start: usize, end: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    for number in start..=end.min(lines.len()) {
        let line = format!("{number}: {}\n", lines[number - 1]);
        if out.len() + line.len() > MAX_SHOWN_SOURCE_BYTES {
            if number == start {
                let mut cut = MAX_SHOWN_SOURCE_BYTES;
                while !line.is_char_boundary(cut) {
                    cut -= 1;
                }
                out.push_str(&line[..cut]);
            }
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The excerpt keeps at most [`MAX_EXCERPT_BYTES`] of a definition, and the source shown from
/// it is the source shown from the whole file, wherever a character or an invalid byte falls.
/// Definitions as file bytes and lines: long lines with a character or an invalid sequence on
/// each cut, many short lines before a long one, a definition at the end of a file without a
/// line break, and one whose last line is past the end of its file.
fn excerpt_cases() -> Vec<(Vec<u8>, usize, usize)> {
    let mut cases: Vec<(Vec<u8>, usize, usize)> = Vec::new();
    for pad in 0..4 {
        // One long line, with a character or an invalid sequence on the cut.
        for filler in [
            &b"\xe2\x82\xac"[..],
            b"\xff",
            b"\xe2\x82",
            b"\xf0\x9f\x98\x80",
            b"\r",
        ] {
            let mut line = b"x".repeat(pad);
            while line.len() < MAX_SHOWN_SOURCE_BYTES + 64 {
                line.extend_from_slice(filler);
            }
            let mut bytes = b"fn before() {}\n".to_vec();
            bytes.extend_from_slice(&line);
            bytes.extend_from_slice(b"\nfn after() {}\n");
            cases.push((bytes, 2, 3));
        }
        // Many short lines, then a long one.
        let mut bytes = "let a = 1;\r\n".repeat(600 + pad).into_bytes();
        bytes.extend_from_slice(&b"\xc3\xa9".repeat(MAX_SHOWN_SOURCE_BYTES));
        bytes.push(b'\n');
        cases.push((bytes, 1, 602 + pad));
    }
    cases.push((b"fn a() {}\n\nfn b() {}".to_vec(), 3, 3));
    cases.push((b"fn a() {}\n".to_vec(), 1, 9));
    let mut long = b"fn long() { let s = \"".to_vec();
    long.extend_from_slice(&b"x".repeat(MAX_SHOWN_SOURCE_BYTES));
    long.extend_from_slice(b"\"; }\n");
    let mut two = b"fn two() {\n".to_vec();
    two.extend_from_slice(&long);
    cases.push((long, 1, 1));
    cases.push((two, 1, 2));
    cases
}

#[test]
fn an_excerpt_shows_what_the_whole_file_shows() {
    for (bytes, start, end) in excerpt_cases() {
        let kept = excerpt(&bytes, start, end, 0);
        assert!(kept.kept <= MAX_EXCERPT_BYTES, "{}", kept.kept);
        let shown = source_text(&kept, start, end, &PassThrough);
        let source = shown
            .split_once(" [line cut]\n")
            .map(|(source, _)| source.to_string())
            .unwrap_or_else(|| {
                shown
                    .lines()
                    .filter(|line| !line.starts_with("[source cut "))
                    .map(|line| format!("{line}\n"))
                    .collect()
            });
        assert_eq!(
            source,
            shown_from_whole_file(&bytes, start, end),
            "{start}-{end}"
        );
    }
}

/// When the first line itself is cut, `read` is sent to that line, which it shows from its
/// start; after a later line, to the first line not shown.
#[test]
fn a_cut_says_which_line_read_shows_next() {
    let mut long = b"fn long() { let s = \"".to_vec();
    long.extend_from_slice(&b"x".repeat(MAX_SHOWN_SOURCE_BYTES));
    long.extend_from_slice(b"\"; }\n");
    let shown = source_text(&excerpt(&long, 1, 1, 0), 5, 5, &PassThrough);
    assert!(
        shown.ends_with(
            " [line cut]\n[source cut inside line 5 of 5-5: `read` with offset 5 shows that \
             line and the rest]\n"
        ),
        "{}",
        &shown[shown.len() - 200..]
    );
    assert!(shown.len() < MAX_SHOWN_SOURCE_BYTES + 200);

    let mut lines = b"fn two() {\n".to_vec();
    lines.extend_from_slice(&long);
    let shown = source_text(&excerpt(&lines, 1, 2, 0), 7, 8, &PassThrough);
    assert_eq!(
        shown,
        "7: fn two() {\n[source cut after line 7 of 7-8: `read` with offset 8 shows the rest]\n"
    );
}

/// The source as the redactor gives it to [`source_text`]: with its lookahead.
fn redacted(bytes: &[u8], start: usize, end: usize, held: &Held) -> String {
    let kept = excerpt(bytes, start, end, held.lookahead_bytes());
    source_text(&kept, start, end, held)
}

/// A redactor that finds nothing changes no source: the lookahead it reads and the cuts it makes
/// give the text that the same excerpt gives without one.
#[test]
fn a_redactor_that_finds_nothing_changes_no_source() {
    let held = holding(NEVER);
    for (bytes, start, end) in excerpt_cases() {
        assert_eq!(
            redacted(&bytes, start, end, &held),
            source_text(&excerpt(&bytes, start, end, 0), start, end, &PassThrough),
            "{start}-{end}"
        );
    }
    assert_eq!(redacted(b"", 1, 1, &held), "");
}

/// A held value on any cut of a long line is hidden whole: no start of it is shown, wherever the
/// excerpt or the shown line ends, and also by a redactor that finds it only in the lookahead.
#[test]
fn a_held_value_across_a_source_cut_is_hidden() {
    const VALUE: &str = "ZQheld0123456789abcdef";
    for prefix in [true, false] {
        let held = Held {
            rewrite: false,
            prefix,
            ..holding(VALUE)
        };
        for at in MAX_SHOWN_SOURCE_BYTES - 40..MAX_EXCERPT_BYTES + 4 {
            let mut bytes = b"a".repeat(at);
            bytes.extend_from_slice(VALUE.as_bytes());
            bytes.extend_from_slice(&b"a".repeat(100));
            bytes.extend_from_slice(b"\nfn after() {}\n");
            let shown = redacted(&bytes, 1, 1, &held);
            assert!(
                !shown.contains('Z'),
                "{prefix} {at}: {}",
                &shown[shown.len() - 200..]
            );
            let (source, note) = shown.split_once(" [line cut]\n").expect("a cut line");
            assert_eq!(
                note,
                "[source cut inside line 1 of 1-1: `read` with offset 1 shows that line and the \
                 rest]\n"
            );
            assert!(source.len() <= MAX_SHOWN_SOURCE_BYTES, "{at}");
            // The filler, with one marker in place of the value, perhaps cut short by the bound.
            let rest = source
                .strip_prefix("1: ")
                .unwrap()
                .replacen("[REDACTED]", "", 1);
            let tail = rest.trim_start_matches('a');
            assert!("[REDACTED]".starts_with(tail), "{prefix} {at}: {tail}");
            // Without a redactor, the same cut shows the start of the value.
            let plain = source_text(&excerpt(&bytes, 1, 1, 0), 1, 1, &PassThrough);
            assert_eq!(plain.contains('Z'), at < MAX_SHOWN_SOURCE_BYTES - 3, "{at}");
        }
    }
}

/// Redaction that makes a line longer or shorter still numbers each line as `read` does, and the
/// note sends `read` to the first line not shown.
#[test]
fn redaction_that_changes_the_length_keeps_line_numbers_true() {
    // Longer: the kernel bounds the redacted text at the length of the definition, so only the
    // lines that still fit whole are shown.
    let held = Held {
        rewrite: false,
        ..holding("Zq7")
    };
    let bytes = format!("x{}\n", "Zq7".repeat(40)).repeat(10);
    let line = format!("x{}", "[REDACTED]".repeat(40));
    assert_eq!(
        redacted(bytes.as_bytes(), 1, 10, &held),
        format!(
            "1: {line}\n2: {line}\n3: {line}\n[source cut after line 3 of 1-10: `read` with \
             offset 4 shows the rest]\n"
        )
    );
    // A one-line definition that grows is cut inside its line, and `read` goes back to it.
    let bytes = format!("x{}\n{}", "Zq7".repeat(40), "b".repeat(40));
    let shown = redacted(bytes.as_bytes(), 1, 1, &held);
    let line = &line[..1 + 12 * "[REDACTED]".len() + 1];
    assert_eq!(
        shown,
        format!(
            "1: {line} [line cut]\n[source cut inside line 1 of 1-1: `read` with offset 1 \
             shows that line and the rest]\n"
        )
    );
    // Longer, and the bound falls just after a line break: 12 lines of 5 bytes give 60 bytes,
    // which hold 5 redacted lines of 12 bytes. The text ends in a line break but lacks 7 lines.
    let bytes = "xZq7\n".repeat(12);
    let mut expected: String = (1..=5).map(|n| format!("{n}: x[REDACTED]\n")).collect();
    expected.push_str("[source cut after line 5 of 1-12: `read` with offset 6 shows the rest]\n");
    assert_eq!(redacted(bytes.as_bytes(), 1, 12, &held), expected);

    // Shorter: a cut excerpt fits under the bound before its last, partial line, which is left
    // out whole.
    const VALUE: &str = "Z123456789012345678901234567890123456789";
    let held = Held {
        rewrite: false,
        ..holding(VALUE)
    };
    let bytes = format!("y{VALUE}\n").repeat(300);
    let kept = MAX_EXCERPT_BYTES / (VALUE.len() + 2);
    let mut expected: String = (1..=kept).map(|n| format!("{n}: y[REDACTED]\n")).collect();
    expected.push_str(&format!(
        "[source cut after line {kept} of 1-300: `read` with offset {} shows the rest]\n",
        kept + 1
    ));
    assert_eq!(redacted(bytes.as_bytes(), 1, 300, &held), expected);
    // Without a redactor, fewer lines fit.
    let plain = source_text(&excerpt(bytes.as_bytes(), 1, 300, 0), 1, 300, &PassThrough);
    assert!(plain.lines().count() < kept, "{}", plain.lines().count());
}

/// An excerpt cut just after a line break is still a cut definition when redaction makes its
/// lines fit: the note sends `read` to the first line left out.
#[test]
fn an_excerpt_cut_after_a_line_break_still_says_where_read_goes_on() {
    const VALUE: &str = "Z123456789012345678901234567890123456789";
    let held = Held {
        rewrite: false,
        ..holding(VALUE)
    };
    let head = "fn long() {\n";
    let line = format!("    let s = \"{VALUE}\"; //");
    let pad = "x".repeat(MAX_EXCERPT_BYTES - head.len() - line.len() - 1);
    let bytes = format!("{head}{line}{pad}\n}}\n");
    let kept = excerpt(bytes.as_bytes(), 1, 3, held.lookahead_bytes());
    assert!(kept.cut && kept.bytes[kept.kept - 1] == b'\n');
    let shown = format!("    let s = \"[REDACTED]\"; //{pad}");
    assert_eq!(
        source_text(&kept, 1, 3, &held),
        format!(
            "1: fn long() {{\n2: {shown}\n[source cut after line 2 of 1-3: `read` with offset 3 \
             shows the rest]\n"
        )
    );
}

/// A cut that the redactor cannot see past is a truncated one, even when nothing follows the
/// text: a held value that starts before the cut and runs past what the redactor sees is hidden
/// by its start, as an escaped form longer than the kernel's lookahead is.
#[test]
fn a_cut_the_redactor_cannot_see_past_hides_the_start_of_a_held_value() {
    const VALUE: &str = "Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7";
    let held = Held {
        rewrite: false,
        lookahead: 4,
        ..holding(VALUE)
    };
    let shown = cut_text(&held, &format!("abc{VALUE}def"), 6, false);
    assert!(shown.starts_with("abc[") && !shown.contains('Z'), "{shown}");
}

#[test]
fn the_header_names_each_stop() {
    let query = Query::new(CodeGraphArgs {
        symbols: vec!["a".into()],
        path: None,
    })
    .unwrap();
    for (stop, why) in [
        (
            Stop::TimeLimit,
            "because indexing reached its 20 s time limit",
        ),
        (Stop::Files, "past the cap of 20000 files"),
        (Stop::SourceBytes, "past the cap of 67108864 source bytes"),
        (Stop::Definitions, "past the cap of 500000 definitions"),
        (Stop::CallSites, "past the cap of 2000000 call sites"),
        (
            Stop::ReadFailed("git died".into()),
            "after a read failed: git died",
        ),
    ] {
        let mut index = RepoIndex::default();
        index.head = HEAD.into();
        index.coverage.cuts = vec![graph::Cut { stop, files: 3 }];
        let text = header(&index, &query);
        assert!(
            text.contains(&format!(
                "The index is partial. Not indexed: 3 files in supported languages {why}. A \
                 caller"
            )),
            "{text}"
        );
    }
    let mut index = RepoIndex::default();
    index.coverage.listing_truncated = true;
    let text = header(&index, &query);
    assert!(
        text.contains(
            "The index is partial. Not indexed: every file past the size cap of the tree \
             listing. A caller"
        ),
        "{text}"
    );
    let text = header(&RepoIndex::default(), &query);
    assert!(
        text.contains("\nEvery file in the tree is indexed.\n"),
        "{text}"
    );
}

#[cfg(feature = "javascript")]
mod javascript {
    use super::*;

    const CART: &str = "class Cart {
  #total() {}
  total() {}
  checkout() {
    this.#total();
  }
  render() {
    this.total();
  }
}
";

    /// `#total` and `total` are two members of one class, so each has its own callers. A query
    /// for the bare name finds both and lists the callers of each apart.
    #[test]
    fn a_private_member_and_a_public_one_have_separate_callers() {
        let repo = Arc::new(MockRepo::new(&[("src/cart.js", CART)]));
        let tool = CodeGraphTool::new();
        let private_callers = "Callers of `#total` (1 call site, matched by name):\n  \
                               src/cart.js:5 in method checkout at src/cart.js:4-6\n";
        let public_callers = "Callers of `total` (1 call site, matched by name):\n  \
                              src/cart.js:8 in method render at src/cart.js:7-9\n";
        let private = call(&tool, &ctx(50 * 1024, &repo), &names(&["#total"]));
        assert!(private.contains("`#total`: 1 definition."), "{private}");
        assert!(private.contains(private_callers), "{private}");
        assert!(!private.contains("Callers of `total`"), "{private}");
        let public = call(&tool, &ctx(50 * 1024, &repo), &names(&["total"]));
        assert!(public.contains("`total`: 2 definitions."), "{public}");
        assert!(public.contains(private_callers), "{public}");
        assert!(public.contains(public_callers), "{public}");
    }
}

#[cfg(feature = "rust")]
mod rust {
    use std::sync::Barrier;
    use std::time::Instant;

    use super::*;

    const LIB: &str = "pub fn start() {
    let c = Counter::new();
    c.step();
}

pub struct Counter;

impl Counter {
    pub fn new() -> Self {
        Counter
    }

    pub fn step(&self) {
        finish();
    }
}
";

    const UTIL: &str = "pub fn finish() {}

pub fn step() {
    finish();
    println!(\"{}\", hidden());
}
";

    fn small_repo() -> Arc<MockRepo> {
        Arc::new(MockRepo::new(&[("src/lib.rs", LIB), ("src/util.rs", UTIL)]))
    }

    /// `fn r#type` keeps its `r#` as its name, and a query for `type` finds it as one for
    /// `r#type` does.
    #[test]
    fn a_bare_name_finds_a_raw_identifier() {
        let repo = Arc::new(MockRepo::new(&[(
            "src/kw.rs",
            "pub fn r#type() {}\npub fn main() {\n    r#type();\n}\n",
        )]));
        let tool = CodeGraphTool::new();
        for query in ["type", "r#type"] {
            let text = call(&tool, &ctx(50 * 1024, &repo), &names(&[query]));
            assert!(
                text.contains(&format!(
                    "`{query}`: 1 definition.\n\nfunction r#type at src/kw.rs:1-1\n"
                )),
                "{text}"
            );
            assert!(
                text.contains(
                    "Callers of `r#type` (1 call site, matched by name):\n  src/kw.rs:3 in \
                     function main at src/kw.rs:2-4\n"
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn returns_source_callers_callees_and_paths_by_name() {
        let repo = small_repo();
        let tool = CodeGraphTool::new();
        let text = call(&tool, &ctx(50 * 1024, &repo), &names(&["start", "finish"]));
        assert_eq!(
            text,
            "code-graph for `start`, `finish` in the PR head tree at 111111111111. The index \
             holds 2 files, 7 definitions and 5 call sites.
Every link is a name match. Tree-sitter gives names, not types, so a call links to every \
             definition of the called name.
Every file in the tree is indexed.

Call paths, shortest first, of up to 6 calls:
No path of up to 6 calls: `finish` -> `start`.
`start` -> `finish`, 2 calls:
  function start at src/lib.rs:1-4
  src/lib.rs:3 calls `step`: method step at src/lib.rs:13-15
  src/lib.rs:14 calls `finish`: function finish at src/util.rs:1-1

`start`: 1 definition.

function start at src/lib.rs:1-4
1: pub fn start() {
2:     let c = Counter::new();
3:     c.step();
4: }
Calls from it (2):
  line 2 `new`: method new at src/lib.rs:9-11
  line 3 `step`: 2 definitions: src/lib.rs:13, src/util.rs:3

Callers of `start` (0 call sites, matched by name):
  none found in the index

`finish`: 1 definition.

function finish at src/util.rs:1-1
1: pub fn finish() {}
Calls from it: none found.

Callers of `finish` (2 call sites, matched by name):
  src/lib.rs:14 in method step at src/lib.rs:13-15
  src/util.rs:4 in function step at src/util.rs:3-6
"
        );
    }

    /// The start line of each definition is the line `read` shows its name on.
    #[test]
    fn line_numbers_are_the_lines_read_shows() {
        let repo = small_repo();
        let tool = CodeGraphTool::new();
        let text = call(&tool, &ctx(50 * 1024, &repo), &names(&["step", "new"]));
        let lines: Vec<&str> = LIB.lines().collect();
        for (place, name) in [
            ("method step at src/lib.rs:13-15", "pub fn step"),
            ("method new at src/lib.rs:9-11", "pub fn new"),
        ] {
            assert!(text.contains(place), "{text}");
            let start: usize = place
                .rsplit(':')
                .next()
                .unwrap()
                .split('-')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(lines[start - 1].contains(name), "{}", lines[start - 1]);
            assert!(
                text.contains(&format!("{start}: {}", lines[start - 1])),
                "{text}"
            );
        }
    }

    #[test]
    fn a_second_call_reuses_the_index_and_a_new_head_replaces_it() {
        let first = small_repo();
        let mut other = MockRepo::new(&[("src/lib.rs", LIB)]);
        other.head = "2222222222222222222222222222222222222222".into();
        let other = Arc::new(other);
        let tool = CodeGraphTool::new();
        call(&tool, &ctx(16_384, &first), &names(&["start"]));
        let reads = first.reads().len();
        call(&tool, &ctx(16_384, &first), &names(&["finish"]));
        assert_eq!(first.lists(), 1, "the second call lists nothing");
        // The second call reads only the file it shows, not the tree again.
        assert_eq!(first.reads()[reads..], ["src/util.rs"]);

        let text = call(&tool, &ctx(16_384, &other), &names(&["start"]));
        assert!(
            text.contains("at 222222222222. The index holds 1 file,"),
            "{text}"
        );
        assert_eq!(other.lists(), 1);
        call(&tool, &ctx(16_384, &first), &names(&["start"]));
        assert_eq!(first.lists(), 2, "only the last head's index is kept");
    }

    #[test]
    fn concurrent_first_calls_build_one_index() {
        let mut repo = MockRepo::new(&[("src/lib.rs", LIB), ("src/util.rs", UTIL)]);
        repo.list_delay = Duration::from_millis(200);
        let repo = Arc::new(repo);
        let tool = Arc::new(CodeGraphTool::new());
        let barrier = Arc::new(Barrier::new(4));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (repo, tool, barrier) =
                    (Arc::clone(&repo), Arc::clone(&tool), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    call(&tool, &ctx(16_384, &repo), &names(&["start", "finish"]))
                })
            })
            .collect();
        let texts: Vec<String> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(repo.lists(), 1);
        assert!(texts.iter().all(|text| *text == texts[0]));
    }

    #[test]
    fn the_same_tree_and_query_give_the_same_bytes() {
        let repo = big_repo(300);
        let query = names(&["run", "helper", "start", "missing"]);
        let first = call(&CodeGraphTool::new(), &ctx(50 * 1024, &repo), &query);
        let second = call(&CodeGraphTool::new(), &ctx(50 * 1024, &repo), &query);
        assert_eq!(first, second);
    }

    /// `n` files that each define `run`, which calls `helper`, and one `start` that calls `run`.
    fn big_repo(n: usize) -> Arc<MockRepo> {
        let mut repo = MockRepo::new(&[
            ("a/start.rs", "fn start() {\n    run();\n}\n"),
            ("a/helper.rs", "fn helper() {}\n"),
        ]);
        for file in 0..n {
            repo.add_file(
                &format!("b/{file:05}.rs"),
                b"fn run() {\n    helper();\n}\n".to_vec(),
            );
        }
        Arc::new(repo)
    }

    #[test]
    fn a_name_defined_thousands_of_times_is_listed_and_searched_once() {
        let repo = big_repo(3000);
        let tool = CodeGraphTool::new();
        let started = Instant::now();
        let text = call(
            &tool,
            &ctx(50 * 1024, &repo),
            &names(&["start", "helper", "run"]),
        );
        assert!(started.elapsed() < Duration::from_secs(60));
        for words in [
            "The index holds 3002 files, 3002 definitions and 3001 call sites.",
            "`start` -> `helper`, 2 calls:\n  function start at a/start.rs:1-3\n  \
             a/start.rs:2 calls `run`: function run at b/00000.rs:1-3\n  b/00000.rs:2 calls \
             `helper`: function helper at a/helper.rs:1-1\n",
            "`run`: 3000 definitions.",
            "More definitions of `run`, without source (2990):\n  function run at \
             b/00010.rs:1-3\n",
            "  and 2950 more definitions\n",
            "  line 2 `run`: 3000 definitions: b/00000.rs:1, b/00001.rs:1, b/00002.rs:1 and \
             2997 more\n",
            "Callers of `helper` (3000 call sites, matched by name):\n",
            "  and 2960 more call sites\n",
        ] {
            assert!(text.contains(words), "{words}\n---\n{text}");
        }
        // Only the shown definitions' files are read again.
        let reads = repo.reads();
        assert_eq!(reads.len(), 3002 + 12, "{}", reads.len());
    }

    #[test]
    fn a_call_cycle_ends_and_paths_stop_at_the_call_limit() {
        let mut files: Vec<(String, String)> = Vec::new();
        for n in 0..8 {
            let next = (n + 1) % 8;
            files.push((
                format!("src/f{n}.rs"),
                format!("fn f{n}() {{\n    f{next}();\n}}\n"),
            ));
        }
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let repo = Arc::new(MockRepo::new(&files));
        let tool = CodeGraphTool::new();
        let text = call(&tool, &ctx(50 * 1024, &repo), &names(&["f0", "f6", "f7"]));
        for words in [
            "No path of up to 6 calls: `f0` -> `f7`, `f7` -> `f6`.\n",
            "`f0` -> `f6`, 6 calls:\n",
            "`f6` -> `f7`, 1 call:\n",
            "`f7` -> `f0`, 1 call:\n",
            "`f6` -> `f0`, 2 calls:\n",
        ] {
            assert!(text.contains(words), "{words}\n---\n{text}");
        }
    }

    #[test]
    fn the_path_argument_matches_whole_directories() {
        let repo = Arc::new(MockRepo::new(&[
            ("src/a/x.rs", "fn go() {\n    stop();\n}\n"),
            ("src/ab/y.rs", "fn go() {}\n"),
            ("src/b/z.rs", "fn caller() {\n    go();\n}\nfn stop() {}\n"),
        ]));
        let tool = CodeGraphTool::new();
        let ctx = ctx(16_384, &repo);
        let text = call(&tool, &ctx, r#"{"symbols":["go"],"path":"src/a"}"#);
        assert!(text.contains("`go`: 1 definition under `src/a`."), "{text}");
        assert!(text.contains("function go at src/a/x.rs:1-3"), "{text}");
        assert!(!text.contains("src/ab/y.rs"), "{text}");
        // Callers and callees still come from the whole tree.
        assert!(
            text.contains("  line 2 `stop`: function stop at src/b/z.rs:4-4\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "Callers of `go` (1 call site, matched by name):\n  src/b/z.rs:2 in function \
                 caller at src/b/z.rs:1-3\n"
            ),
            "{text}"
        );
        let text = call(&tool, &ctx, r#"{"symbols":["go"],"path":"src/a/x.rs"}"#);
        assert!(
            text.contains("`go`: 1 definition under `src/a/x.rs`."),
            "{text}"
        );
        let text = call(&tool, &ctx, r#"{"symbols":["go"],"path":"src/c"}"#);
        assert!(
            text.contains(
                "`go`: no definition in the index under `src/c` (2 definitions elsewhere)."
            ),
            "{text}"
        );
    }

    #[test]
    fn a_full_name_from_outline_finds_its_definition() {
        let repo = Arc::new(MockRepo::new(&[(
            "src/lib.rs",
            "struct S;\nimpl std::fmt::Display for S {\n    fn fmt(&self) {}\n}\n",
        )]));
        let tool = CodeGraphTool::new();
        let text = call(
            &tool,
            &ctx(16_384, &repo),
            &names(&[
                "impl std::fmt::Display for S",
                "std::fmt::Display for S",
                "Display",
            ]),
        );
        for name in ["impl std::fmt::Display for S", "std::fmt::Display for S"] {
            assert!(
                text.contains(&format!(
                    "`{name}`: 1 definition.\n\nimpl std::fmt::Display for S at src/lib.rs:2-4\n"
                )),
                "{text}"
            );
        }
        assert!(
            text.contains("`Display`: no definition in the index."),
            "{text}"
        );
    }

    #[test]
    fn the_header_names_every_file_left_out() {
        let mut repo = MockRepo::new(&[
            ("README.md", "# hi\n"),
            ("src/binary.rs", "fn a() {}\0\n"),
            ("src/broken.rs", "fn broken( {\n"),
            ("src/ok.rs", "fn ok() {}\n"),
            ("src/unreadable.rs", "fn u() {}\n"),
        ]);
        repo.add_entry("src/big.rs", RepoEntryKind::File, MAX_FILE_BYTES + 1);
        repo.add_entry("src/link.rs", RepoEntryKind::Symlink, 0);
        repo.add_entry("vendor/sub", RepoEntryKind::Submodule, 0);
        repo.truncated = true;
        let repo = Arc::new(repo);
        let tool = CodeGraphTool::new();
        let text = call(&tool, &ctx(16_384, &repo), &names(&["ok"]));
        assert!(
            text.contains("The index holds 2 files, 1 definition and 0 call sites.\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "The index is partial. Not indexed: 1 file in another language; 1 file over \
                 1048576 bytes; 1 binary file; 1 file that could not be read; 1 symbolic link, \
                 never followed; 1 submodule, never entered; every file past the size cap of \
                 the tree listing. A caller, callee or path in those files is missing, so an \
                 empty list is not proof.\n1 indexed file has syntax errors, so the index can \
                 miss definitions and calls in it.\n"
            ),
            "{text}"
        );
        let reads = repo.reads();
        for never in ["README.md", "src/big.rs", "src/link.rs", "vendor/sub"] {
            assert!(
                !reads.iter().any(|read| read == never),
                "{never}: {reads:?}"
            );
        }
    }

    fn tree(files: usize, calls_per_file: usize) -> MockRepo {
        let mut repo = MockRepo::new(&[]);
        for file in 0..files {
            let mut text = format!("fn f{file}() {{\n");
            for _ in 0..calls_per_file {
                text.push_str("    g();\n");
            }
            text.push_str("}\n");
            repo.add_file(&format!("src/{file:03}.rs"), text.into_bytes());
        }
        repo
    }

    /// Each cap stops the index, and the header that the model reads names the cap and counts
    /// the files left out.
    #[test]
    fn each_cap_stops_the_index_and_counts_the_files_left_out() {
        let repo = tree(10, 3);
        let size = repo.entries[0].size;
        let far = Instant::now() + Duration::from_secs(60);
        let query = Query::new(CodeGraphArgs {
            symbols: vec!["g".into()],
            path: None,
        })
        .unwrap();
        for (limits, indexed, why) in [
            (
                Limits {
                    files: 4,
                    ..Limits::TOOL
                },
                4,
                "past the cap of 4 files".to_string(),
            ),
            (
                Limits {
                    source_bytes: size * 3 + 1,
                    ..Limits::TOOL
                },
                3,
                format!("past the cap of {} source bytes", size * 3 + 1),
            ),
            (
                Limits {
                    definitions: 5,
                    ..Limits::TOOL
                },
                5,
                "past the cap of 5 definitions".to_string(),
            ),
            (
                Limits {
                    call_sites: 7,
                    ..Limits::TOOL
                },
                2,
                "past the cap of 7 call sites".to_string(),
            ),
        ] {
            let index = graph::build(&repo, far, limits).unwrap();
            assert_eq!(index.files.len(), indexed, "{why}");
            assert!(index.definitions.len() <= limits.definitions);
            assert!(index.calls.len() <= limits.call_sites);
            let text = header(&index, &query);
            assert!(
                text.contains(&format!(
                    "The index holds {indexed} files, {} definitions and {} call sites.\n",
                    index.definitions.len(),
                    index.calls.len()
                )),
                "{text}"
            );
            assert!(
                text.contains(&format!(
                    "The index is partial. Not indexed: {} files in supported languages {why}. \
                     A caller, callee or path in those files is missing, so an empty list is \
                     not proof.\n",
                    10 - indexed
                )),
                "{text}"
            );
        }
        let index = graph::build(&repo, far, Limits::TOOL).unwrap();
        let text = header(&index, &query);
        assert!(
            text.contains(
                "The index holds 10 files, 10 definitions and 30 call sites.\nEvery link is"
            ),
            "{text}"
        );
        assert!(
            text.ends_with("Every file in the tree is indexed.\n"),
            "{text}"
        );
    }

    /// 256 KiB of `{`: without a deadline the symbol query takes about 35 s in a release build.
    #[test]
    fn the_index_stops_at_its_deadline() {
        let mut repo = MockRepo::new(&[]);
        repo.add_file("src/a.rs", vec![b'{'; 256 * 1024]);
        repo.add_file("src/b.rs", b"fn b() {}\n".to_vec());
        let started = Instant::now();
        let index = graph::build(
            &repo,
            Instant::now() + Duration::from_millis(100),
            Limits::TOOL,
        )
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let cut = graph::Cut {
            stop: Stop::TimeLimit,
            files: 2,
        };
        assert_eq!(index.coverage.cuts, [cut]);

        // A deadline already passed reads nothing.
        let repo = tree(3, 1);
        let index = graph::build(&repo, Instant::now(), Limits::TOOL).unwrap();
        let cut = graph::Cut {
            stop: Stop::TimeLimit,
            files: 3,
        };
        assert_eq!(index.coverage.cuts, [cut]);
        assert!(repo.reads().is_empty());
    }

    /// A batch that returns after the deadline stops the index before the next file, even one
    /// that would be counted without a parse: it counts as cut, not as binary.
    #[test]
    fn the_index_checks_its_deadline_before_each_file_of_a_batch() {
        let mut repo = MockRepo::new(&[]);
        repo.add_file("src/a.rs", b"fn a() {}\0\n".to_vec());
        repo.add_file("src/b.rs", b"fn b() {}\n".to_vec());
        repo.read_delay = Duration::from_millis(100);
        let index = graph::build(
            &repo,
            Instant::now() + Duration::from_millis(50),
            Limits::TOOL,
        )
        .unwrap();
        assert_eq!(repo.reads().len(), 2, "both files were read in one batch");
        assert_eq!(index.coverage.binary, 0);
        let query = Query::new(CodeGraphArgs {
            symbols: vec!["a".into()],
            path: None,
        })
        .unwrap();
        let text = header(&index, &query);
        assert!(
            text.contains(
                "The index is partial. Not indexed: 2 files in supported languages because \
                 indexing reached its 20 s time limit. A caller"
            ),
            "{text}"
        );
    }

    /// The callers of a name point at the definition that holds each call, even after a
    /// definition with no call name.
    #[test]
    fn a_definition_without_a_call_name_keeps_the_callers_in_place() {
        let repo = Arc::new(MockRepo::new(&[(
            "src/lib.rs",
            "impl Tr for [u8; 4] {}\nfn caller() {\n    target();\n}\nfn target() {}\n",
        )]));
        let tool = CodeGraphTool::new();
        let text = call(&tool, &ctx(50 * 1024, &repo), &names(&["target"]));
        assert!(
            text.contains(
                "Callers of `target` (1 call site, matched by name):\n  src/lib.rs:3 in \
                 function caller at src/lib.rs:2-4\n"
            ),
            "{text}"
        );
    }

    /// Paths are sorted by their number of calls before the cap: with 8 names, the 1-call path
    /// of the last pair comes before the 5-call paths of the first pairs.
    #[test]
    fn the_shortest_paths_of_any_pair_are_kept_under_the_cap() {
        let mut source = String::new();
        for n in 0..6 {
            source.push_str(&format!("fn n{n}() {{\n    h1();\n}}\n"));
        }
        source.push_str("fn h1() {\n    h2();\n}\nfn h2() {\n    h3();\n}\n");
        source.push_str("fn h3() {\n    h4();\n}\nfn h4() {\n");
        for n in 0..6 {
            source.push_str(&format!("    n{n}();\n"));
        }
        source.push_str("}\nfn n6() {\n    n7();\n}\nfn n7() {}\n");
        let repo = Arc::new(MockRepo::new(&[("src/lib.rs", &source)]));
        let tool = CodeGraphTool::new();
        let all: Vec<String> = (0..8).map(|n| format!("n{n}")).collect();
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        let text = call(&tool, &ctx(200 * 1024, &repo), &names(&all));
        let paths: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with('`') && line.contains("` -> `"))
            .collect();
        assert_eq!(paths.len(), MAX_CALL_PATHS, "{text}");
        assert_eq!(paths[0], "`n6` -> `n7`, 1 call:", "{text}");
        assert!(
            paths[1..].iter().all(|path| path.ends_with(", 5 calls:")),
            "{text}"
        );
        // 30 paths of 5 calls among `n0` to `n5`, and 1 of 1 call.
        assert!(
            text.contains(
                "15 more paths are not shown: at most 16 are shown, fewest calls first.\n"
            ),
            "{text}"
        );
        assert_eq!(
            paths[1], "`n0` -> `n1`, 5 calls:",
            "query order breaks ties"
        );
    }

    /// A query reads the files of one name at a time, and none once the output is full.
    #[test]
    fn a_query_reads_one_name_at_a_time_and_nothing_once_full() {
        let repo = Arc::new(MockRepo::new(&[
            ("src/a.rs", "fn a() {}\n"),
            ("src/b.rs", "fn b() {}\n"),
            ("src/c.rs", "fn c() {\n    a();\n}\n"),
        ]));
        let tool = CodeGraphTool::new();
        let full = call(&tool, &ctx(50 * 1024, &repo), &names(&["a", "b"]));
        let batches = repo.take_batches();
        assert_eq!(
            &batches[1..],
            [vec!["src/a.rs".to_string()], vec!["src/b.rs".to_string()]],
            "{batches:?}"
        );

        // A bound that ends before the heading of `b`: the output is full before `b`, so its
        // file is never read. `finish` may take back entries of `a` to fit the note.
        let cut = full.find("\n`b`:").unwrap();
        let text = call(&tool, &ctx(cut as u64, &repo), &names(&["a", "b"]));
        assert!(text.contains("Names with results left out: "), "{text}");
        assert!(text.contains("`b`. Ask for fewer names"), "{text}");
        assert_eq!(repo.take_batches(), [vec!["src/a.rs".to_string()]]);

        // A bound that holds only the header is full from the first entry and reads nothing.
        let header = full.find("\nCall paths").unwrap();
        let text = call(&tool, &ctx(header as u64 + 1, &repo), &names(&["a", "b"]));
        assert!(text.starts_with(&full[..header]), "{text}");
        assert!(!text.contains("\n`a`:"), "{text}");
        assert!(repo.take_batches().is_empty());
    }

    /// The name heading of the last name is the only entry cut: the note names that name.
    #[test]
    fn a_cut_heading_alone_is_named_in_the_note() {
        let repo = small_repo();
        let tool = CodeGraphTool::new();
        let query = names(&["finish", "zzz"]);
        let full = call(&tool, &ctx(u64::MAX, &repo), &query);
        assert!(
            full.ends_with("\n`zzz`: no definition in the index.\n"),
            "{full}"
        );
        let text = call(&tool, &ctx(full.len() as u64 - 1, &repo), &query);
        let (_, note) = text.split_once("[The output stops at its ").unwrap();
        assert!(note.contains("name heading"), "{note}");
        assert!(note.contains("Names with results left out: "), "{note}");
        assert!(note.contains("`zzz`"), "{note}");
    }

    #[test]
    fn deep_nesting_and_one_file_of_many_calls_index_fully() {
        let depth = 2000;
        let mut deep = String::new();
        for level in 0..depth {
            deep.push_str(&format!("mod m{level} {{\n"));
        }
        deep.push_str("fn inner() {\n    leaf();\n}\n");
        deep.push_str(&"}\n".repeat(depth));
        let mut many = String::from("fn main() {\n");
        for _ in 0..20_000 {
            many.push_str("    a();\n");
        }
        many.push_str("}\n");
        let repo = Arc::new(MockRepo::new(&[
            ("src/deep.rs", &deep),
            ("src/many.rs", &many),
        ]));
        let tool = CodeGraphTool::new();
        let text = call(&tool, &ctx(50 * 1024, &repo), &names(&["leaf", "a"]));
        for words in [
            "Every file in the tree is indexed.",
            &format!(
                "Callers of `leaf` (1 call site, matched by name):\n  src/deep.rs:{} in \
                 function inner at src/deep.rs:{}-{}\n",
                depth + 2,
                depth + 1,
                depth + 3
            ),
            "Callers of `a` (20000 call sites, matched by name):\n  src/many.rs:2 in function \
             main at src/many.rs:1-20002\n",
            "  and 19960 more call sites\n",
        ] {
            assert!(text.contains(words), "{words}\n---\n{text}");
        }
        // A shown definition lists its first 40 calls and counts the rest.
        let text = call(&tool, &ctx(50 * 1024, &repo), &names(&["main"]));
        let calls = format!(
            "Calls from it (20000):\n{}  and 19960 more calls\n",
            (2..42)
                .map(|line| format!("  line {line} `a`: no definition in the index\n"))
                .collect::<String>()
        );
        assert!(text.contains(&calls), "{text}");
    }

    /// Past the query's read deadline, no file is read and each source says why.
    #[test]
    fn source_reads_stop_at_their_deadline() {
        let repo = MockRepo::new(&[("src/a.rs", "fn a() {}\n")]);
        let far = Instant::now() + Duration::from_secs(60);
        let index = graph::build(&repo, far, Limits::TOOL).unwrap();
        repo.take_batches();
        let shown = index.lookup("a", None);
        assert_eq!(
            read_excerpts(&repo, &index, &shown, Instant::now(), 0),
            [Err("the repository read timed out".to_string())]
        );
        assert!(repo.take_batches().is_empty());
        assert_eq!(
            read_excerpts(&repo, &index, &shown, far, 0),
            [Ok(Excerpt {
                bytes: b"fn a() {}\n".to_vec(),
                kept: 10,
                cut: false,
                more: false,
            })]
        );
        assert_eq!(repo.take_batches(), [vec!["src/a.rs".to_string()]]);
    }

    #[test]
    fn long_source_is_cut_at_a_line_and_says_where_read_goes_on() {
        let mut body = String::from("fn long() {\n");
        for n in 0..1000 {
            body.push_str(&format!("    let v{n} = {n};\n"));
        }
        body.push_str("}\n");
        let repo = Arc::new(MockRepo::new(&[("src/long.rs", &body)]));
        let tool = CodeGraphTool::new();
        let text = call(&tool, &ctx(50 * 1024, &repo), &names(&["long"]));
        let cut = text
            .lines()
            .find(|line| line.starts_with("[source cut after line "))
            .unwrap_or_else(|| panic!("{text}"));
        let shown: usize = cut["[source cut after line ".len()..]
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            cut,
            format!(
                "[source cut after line {shown} of 1-1002: `read` with offset {} shows the rest]",
                shown + 1
            )
        );
        let source: usize = text
            .lines()
            .filter(|line| {
                line.split_once(": ")
                    .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
            })
            .map(|line| line.len() + 1)
            .sum();
        assert!(source <= MAX_SHOWN_SOURCE_BYTES, "{source}");
        assert!(text.contains(&format!("{shown}: ")), "{text}");
        assert!(!text.contains(&format!("\n{}: ", shown + 1)), "{text}");
    }

    /// Every bound gives at most that many bytes, made of whole entries: the text before the
    /// closing note is the start of the full output.
    #[test]
    fn the_output_keeps_to_its_bound_and_cuts_between_entries() {
        let repo = big_repo(200);
        let query = names(&["start", "run", "helper"]);
        let full = call(&CodeGraphTool::new(), &ctx(u64::MAX, &repo), &query);
        assert!(!full.contains("[The output stops"));
        let tool = CodeGraphTool::new();
        let mut cut = 0;
        for bound in (1000..full.len() + 100).step_by(997) {
            let text = call(&tool, &ctx(bound as u64, &repo), &query);
            assert!(text.len() <= bound, "{bound}: {}", text.len());
            match text.split_once("[The output stops at its ") {
                Some((body, note)) => {
                    cut += 1;
                    assert!(full.starts_with(body), "{bound}");
                    assert!(body.ends_with('\n'), "{bound}");
                    assert!(note.starts_with(&format!("{bound}-byte bound. Left out: ")));
                    assert!(note.ends_with("narrow them with `path`.]\n"), "{note}");
                }
                None => assert_eq!(text, full, "{bound}"),
            }
        }
        assert!(cut > 3, "{cut}");
    }

    fn with_held(bound: usize, repo: &Arc<MockRepo>, held: Held) -> ToolCtx {
        ctx(bound as u64, repo).with_output_redactor(Arc::new(held))
    }

    /// Runs each query at bounds that cut the header, fall between entries and cut the source,
    /// and checks the output that a context with `redactor` gives against the output with none.
    fn same_output_at_every_bound(redactor: impl Fn() -> Arc<dyn OutputRedactor>) {
        let mut body = String::from("fn long() {\n");
        for n in 0..1000 {
            body.push_str(&format!("    let v{n} = {n};\n"));
        }
        body.push_str("}\n");
        let long = Arc::new(MockRepo::new(&[("src/long.rs", &body)]));
        for (repo, query) in [
            (big_repo(50), names(&["start", "run", "helper"])),
            (long, names(&["long"])),
        ] {
            let tool = CodeGraphTool::new();
            let full = call(&tool, &ctx(u64::MAX, &repo), &query);
            for bound in (1..400)
                .step_by(7)
                .chain((400..full.len() + 100).step_by(211))
            {
                let redacted = ctx(bound as u64, &repo).with_output_redactor(redactor());
                assert_eq!(
                    call(&tool, &redacted, &query),
                    call(&tool, &ctx(bound as u64, &repo), &query),
                    "{bound}"
                );
            }
        }
    }

    /// A redactor that finds nothing changes no output, at any bound: tiny ones that cut the
    /// header, ones that cut between entries, and ones that cut the source.
    #[test]
    fn a_redactor_that_finds_nothing_changes_no_output() {
        same_output_at_every_bound(|| Arc::new(holding(NEVER)));
    }

    /// A context with no redactor gives the output that the pass-through gives, which stands in
    /// for it: the output is built one way.
    #[test]
    fn no_redactor_builds_the_output_the_pass_through_builds() {
        same_output_at_every_bound(|| Arc::new(PassThrough));
    }

    /// A bound that splits a character shows no part of it: no bound shows a replacement
    /// character, here with no redactor in the context.
    #[test]
    fn a_bound_inside_a_character_shows_no_part_of_it() {
        let repo = small_repo();
        let query = names(&["\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}"]);
        let tool = CodeGraphTool::new();
        for bound in 1..120 {
            let text = call(&tool, &ctx(bound, &repo), &query);
            assert!(text.len() <= bound as usize, "{bound}");
            assert!(!text.contains('\u{fffd}'), "{bound}: {text}");
        }
    }

    /// A held value asked for as a name is hidden whole at every bound, wherever the bound cuts
    /// the header, an entry or the note: each `Z` left starts the whole value, which the kernel
    /// redacts in the full output.
    #[test]
    fn a_held_name_cut_by_any_bound_is_hidden() {
        const VALUE: &str = "ZQheldname0123456789";
        let repo = small_repo();
        let tool = CodeGraphTool::new();
        // Asked for last, the name is left out while the entries before it fit, so the closing
        // note names it.
        for query in [names(&[VALUE, "start"]), names(&["start", VALUE])] {
            let full = call(&tool, &ctx(u64::MAX, &repo), &query);
            assert_eq!(
                full.matches('Z').count(),
                full.matches(VALUE).count(),
                "{full}"
            );
            for (rewrite, prefix) in [(true, true), (false, true), (false, false)] {
                let held = || Held {
                    rewrite,
                    prefix,
                    ..holding(VALUE)
                };
                for bound in 1..full.len() + 10 {
                    let text = call(&tool, &with_held(bound, &repo, held()), &query);
                    assert!(text.len() <= bound, "{bound}: {}", text.len());
                    let whole = if rewrite {
                        0
                    } else {
                        text.matches(VALUE).count()
                    };
                    assert_eq!(
                        text.matches('Z').count(),
                        whole,
                        "{rewrite} {prefix} {bound}: {text}"
                    );
                }
            }
        }
    }

    /// A held value that one entry starts and the next one ends is hidden when the bound leaves
    /// the second entry out: the redactor sees the entries left out past the cut.
    #[test]
    fn a_held_value_across_two_entries_is_hidden_at_their_cut() {
        const VALUE: &str = "1 definition.\n\nfunction start";
        let repo = small_repo();
        let tool = CodeGraphTool::new();
        let query = names(&["start"]);
        let full = call(&tool, &ctx(u64::MAX, &repo), &query);
        assert!(full.contains(VALUE), "{full}");
        let starts = |text: &str| -> bool {
            let body = text.split("[The output stops").next().unwrap();
            // From 2 bytes on: the head in a cut header can end in `1`.
            (2..VALUE.len()).any(|len| body.ends_with(&VALUE[..len]))
        };
        let mut plain_leaks = 0;
        for bound in 1..full.len() + 10 {
            if starts(&call(&tool, &ctx(bound as u64, &repo), &query)) {
                plain_leaks += 1;
            }
            let held = Held {
                prefix: false,
                ..holding(VALUE)
            };
            let text = call(&tool, &with_held(bound, &repo, held), &query);
            assert!(!starts(&text), "{bound}: {text}");
        }
        assert!(plain_leaks > 0);
    }

    /// The query reads each excerpt with the redactor's lookahead after it, so a held value
    /// across the cut of a long line is hidden by a redactor that finds it only there.
    #[test]
    fn a_held_value_across_the_excerpt_cut_is_hidden_by_its_lookahead() {
        const VALUE: &str = "ZQheld0123456789abcdef";
        let opening = "fn long() { let s = \"";
        for at in MAX_EXCERPT_BYTES - VALUE.len()..MAX_EXCERPT_BYTES + 1 {
            let pad = "a".repeat(at - opening.len());
            let body = format!("{opening}{pad}{VALUE}\"; }}\n");
            let repo = Arc::new(MockRepo::new(&[("src/long.rs", &body)]));
            let held = Held {
                rewrite: false,
                prefix: false,
                ..holding(VALUE)
            };
            let text = call(
                &CodeGraphTool::new(),
                &with_held(50_000, &repo, held),
                &names(&["long"]),
            );
            let shown = text.split(" [line cut]\n").next().unwrap();
            assert!(
                !shown.contains('Z'),
                "{at}: {}",
                &shown[shown.len() - 100..]
            );
        }
    }

    /// A cut name that ends in the start of a held value shows the whole marker in place of that
    /// start, however short the start is.
    #[test]
    fn a_cut_name_shows_the_whole_marker() {
        const TOKEN: &str = "ghp_MADEUPmarker0123456789abcdefghijk";
        for kept in 1..=4 {
            let pad = "b".repeat(MAX_NAME_CHARS - kept);
            let repo = Arc::new(MockRepo::new(&[(
                "src/lib.rs",
                &format!("fn caller() {{\n    {pad}{}rest();\n}}\n", &TOKEN[..kept]),
            )]));
            let text = call(
                &CodeGraphTool::new(),
                &with_held(16_384, &repo, holding(TOKEN)),
                &names(&["caller"]),
            );
            assert!(
                text.contains(&format!("  line 2 `{pad}[REDACTED]...`")),
                "{kept}: {text}"
            );
        }
    }

    /// A cut name can hold many values shorter than the marker. Each one becomes a whole marker,
    /// also when the markers are longer than the name.
    #[test]
    fn a_cut_name_with_short_held_values_shows_whole_markers() {
        const VALUE: &str = "Zq7";
        let long = VALUE.repeat(MAX_NAME_CHARS / VALUE.len());
        let repo = Arc::new(MockRepo::new(&[(
            "src/lib.rs",
            &format!("fn caller() {{\n    {long}rest();\n}}\n"),
        )]));
        let held = Held {
            rewrite: false,
            ..holding(VALUE)
        };
        let text = call(
            &CodeGraphTool::new(),
            &with_held(16_384, &repo, held),
            &names(&["caller"]),
        );
        let markers = "[REDACTED]".repeat(MAX_NAME_CHARS / VALUE.len());
        assert!(text.contains(&format!("  line 2 `{markers}...`")), "{text}");
    }

    /// A name that `shared-syntax` cut inside a held value shows no start of the value: not as
    /// a call, not as the definition that the call reaches, and not in a call path.
    #[test]
    fn a_cut_name_hides_the_start_of_a_held_value() {
        const VALUE: &str = "Zq7Zq7Zq7Zq7Zq7";
        let long = format!("{}{VALUE}", "b".repeat(110));
        let repo = Arc::new(MockRepo::new(&[(
            "src/lib.rs",
            &format!("fn caller() {{\n    {long}();\n}}\n\nfn {long}() {{}}\n"),
        )]));
        let tool = CodeGraphTool::new();
        let line = |name: &str| format!("  line 2 `{name}`: function {name} at src/lib.rs:5-5\n");
        let step = |name: &str| {
            format!("  src/lib.rs:2 calls `{name}`: function {name} at src/lib.rs:5-5\n")
        };
        let cut = format!("{}{}...", "b".repeat(110), &VALUE[..10]);
        let shown = format!("{}[REDACTED]...", "b".repeat(110));
        let plain = call(&tool, &ctx(16_384, &repo), &names(&["caller"]));
        assert!(plain.contains(&line(&cut)), "{plain}");
        let path = call(&tool, &ctx(16_384, &repo), &names(&["caller", &cut]));
        assert!(path.contains(&step(&cut)), "{path}");
        for rewrite in [false, true] {
            let held = || Held {
                rewrite,
                ..holding(VALUE)
            };
            let text = call(
                &tool,
                &with_held(16_384, &repo, held()),
                &names(&["caller"]),
            );
            assert!(text.contains(&line(&shown)), "{text}");
            assert!(!text.contains('Z'), "{text}");
            let text = call(
                &tool,
                &with_held(16_384, &repo, held()),
                &names(&["caller", &cut]),
            );
            assert!(text.contains(&step(&shown)), "{text}");
            assert!(
                text.contains(&format!("\nCallers of `{shown}` (")),
                "{text}"
            );
        }
    }
}

#[cfg(all(feature = "python", feature = "go", feature = "typescript"))]
#[test]
fn links_calls_across_languages_by_name() {
    let repo = Arc::new(MockRepo::new(&[
        ("app/main.py", "def handle():\n    render()\n"),
        (
            "srv/main.go",
            "package main\n\nfunc render() {\n\tsend()\n}\n",
        ),
        ("web/send.ts", "export function send() {}\n"),
    ]));
    let tool = CodeGraphTool::new();
    let text = call(&tool, &ctx(16_384, &repo), &names(&["handle", "send"]));
    assert!(
        text.contains(
            "`handle` -> `send`, 2 calls:\n  function handle at app/main.py:1-2\n  \
             app/main.py:2 calls `render`: function render at srv/main.go:3-5\n  srv/main.go:4 \
             calls `send`: function send at web/send.ts:1-1\n"
        ),
        "{text}"
    );
}
