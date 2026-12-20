//! A test that runs a script it wrote must write the script with `write_executable`
//! (`tests/support/git_fixture.rs`). `fs::write` and `File::create` hold a writable descriptor in
//! the test process. If another test thread forks while that descriptor is open, the child
//! inherits it, and running the script fails with ETXTBSY (#188). This guard scans every Rust
//! file under `harness/crates/` for a raw write whose path then gets an executable mode in the
//! same function (#196).

use std::fs;
use std::path::{Path, PathBuf};

/// Test functions that write a file raw and give it an executable mode on purpose. Nothing runs
/// the file. Each entry is the file under `harness/`, the function and the reason.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "crates/bytemark-review/tests/route.rs",
        "d7_skill_with_inert_scans_directory_loads_and_runs_nothing",
        "an inert trap: the test asserts that its marker file never appears",
    ),
    (
        "crates/plugins/markdown/src/lib.rs",
        "inert_scans_directory_is_never_executed",
        "an inert trap: the test asserts that its marker file never appears",
    ),
    (
        "crates/review-kernel/src/git.rs",
        "a_path_entry_through_the_repository_is_dropped_even_when_it_leads_outside",
        "a PATH lookup: find_git reads the mode bits and never runs the file",
    ),
    (
        "crates/review-kernel/src/git.rs",
        "an_indirect_link_through_the_checkout_or_a_loop_is_dropped",
        "a PATH lookup: find_git reads the mode bits and never runs the file",
    ),
    (
        "crates/review-kernel/src/git.rs",
        "broken_trailing_slash_symlink_is_skipped_for_valid_fallback",
        "a PATH lookup: find_git reads the mode bits and never runs the file",
    ),
    (
        "crates/review-kernel/src/git.rs",
        "git_comes_from_an_absolute_path_directory_outside_the_repository",
        "a PATH lookup: find_git reads the mode bits and never runs the file",
    ),
    (
        "crates/review-kernel/src/git.rs",
        "helper_program_resolution_skips_repo_planted_binaries_and_reports_missing_tools",
        "a PATH lookup: find_program reads the mode bits and never runs the file",
    ),
    (
        "crates/review-kernel/src/git.rs",
        "rg_path_symlinks_resolving_into_the_repository_are_rejected",
        "a PATH lookup: find_program reads the mode bits and never runs the file",
    ),
];

/// The raw writers. The first argument of each is the path written.
const WRITERS: [&str; 3] = ["fs::write(", "File::create(", "File::create_new("];

/// A raw write whose path later gets an executable mode, or a mode this scan cannot read.
#[derive(Debug, PartialEq)]
struct Hit {
    function: String,
    writer: &'static str,
    write_line: usize,
    mode_line: usize,
}

/// Every raw write in `source` whose path gets an executable mode before the next `fn`. Text in
/// comments and in string and character literals does not count.
fn executable_writes(source: &str) -> Vec<Hit> {
    // `code` gives the structure. Paths and modes are read from `spelled` at the same offsets:
    // it keeps the text of literals, such as `"run.sh"`, and blanks comments.
    let code = mask(source);
    let spelled = mask_with(source, true);
    let mut hits = Vec::new();
    for writer in WRITERS {
        for (at, _) in code.match_indices(writer) {
            if !token_starts(&code, at) {
                continue;
            }
            let open = at + writer.len();
            let args = call_args(&code, &spelled, open);
            let Some(path) = args.first().map(|arg| normalize(arg)) else {
                continue;
            };
            let handles = if writer == "fs::write(" {
                Vec::new()
            } else {
                bound_names(&code, at)
            };
            let function = enclosing_fn(&code, at);
            let end = next_fn(&code, open);
            for (offset, _) in code[open..end].match_indices("set_permissions(") {
                let call = open + offset;
                if !token_starts(&code, call) {
                    continue;
                }
                let args = call_args(&code, &spelled, call + "set_permissions(".len());
                let mode = if code[..call].ends_with('.') {
                    // `file.set_permissions(perms)` on the handle that the writer returned.
                    // rustfmt puts `.set_permissions(` on its own line after a long name.
                    let receiver = trailing_ident(code[..call - 1].trim_end());
                    match args.first() {
                        Some(mode) if handles.iter().any(|handle| handle == receiver) => *mode,
                        _ => continue,
                    }
                } else {
                    match args.as_slice() {
                        [target, mode, ..] if normalize(target) == path => *mode,
                        _ => continue,
                    }
                };
                let window = &code[function.unwrap_or(0)..call];
                if mode_bits(mode, window).is_none_or(|bits| bits & 0o111 != 0) {
                    hits.push(Hit {
                        function: function
                            .map(|start| fn_name(&code, start))
                            .unwrap_or_default(),
                        writer: &writer[..writer.len() - 1],
                        write_line: line_of(source, at),
                        mode_line: line_of(source, call),
                    });
                }
            }
        }
    }
    hits.sort_by_key(|hit| (hit.write_line, hit.mode_line));
    hits
}

/// A copy of `source` with the same byte offsets, in which comments and the text inside string
/// and character literals are spaces. Line breaks stay, so line numbers do not change.
fn mask(source: &str) -> String {
    mask_with(source, false)
}

/// `mask`, but the text inside literals stays when `keep_literals` is true. Comments are always
/// blanked.
fn mask_with(source: &str, keep_literals: bool) -> String {
    let mut code = String::with_capacity(source.len());
    let mut at = 0;
    while at < source.len() {
        let (open, text, close) = lexeme(source, at);
        let rest = &source[at..];
        code.push_str(&rest[..open]);
        // Only a comment has text and no opening delimiter.
        if keep_literals && open > 0 {
            code.push_str(&rest[open..open + text]);
        } else {
            for c in rest[open..open + text].chars() {
                if c == '\n' {
                    code.push('\n');
                } else {
                    code.extend(std::iter::repeat_n(' ', c.len_utf8()));
                }
            }
        }
        code.push_str(&rest[open + text..open + text + close]);
        at += open + text + close;
    }
    code
}

/// The lexeme at `at`, as byte counts: the delimiter that opens it, the text that `mask` blanks,
/// and the delimiter that closes it. A comment is all text. Plain code is one character that
/// opens nothing and holds no text.
fn lexeme(source: &str, at: usize) -> (usize, usize, usize) {
    let rest = &source[at..];
    if rest.starts_with("//") {
        return (0, rest.find('\n').unwrap_or(rest.len()), 0);
    }
    if rest.starts_with("/*") {
        return (0, block_comment_len(rest), 0);
    }
    if let Some(hashes) = raw_string_hashes(source, at) {
        let open = hashes + 2;
        let close = format!("\"{}", "#".repeat(hashes));
        return match rest[open..].find(&close) {
            Some(text) => (open, text, close.len()),
            None => (open, rest.len() - open, 0),
        };
    }
    let c = rest.chars().next().unwrap();
    if c == '"' {
        let text = string_text_len(&rest[1..]);
        return (1, text, usize::from(1 + text < rest.len()));
    }
    if c == '\''
        && let Some(text) = char_text_len(&rest[1..])
    {
        return (1, text, 1);
    }
    (c.len_utf8(), 0, 0)
}

/// The length of the block comment that starts `text`, nested comments included.
fn block_comment_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i + 1 < bytes.len() {
        match &bytes[i..i + 2] {
            b"/*" => {
                depth += 1;
                i += 2;
            }
            b"*/" => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    text.len()
}

/// The number of `#` in the raw string literal (`r"`, `r#"`, `br"`, `cr"`) whose `r` is at `at`.
fn raw_string_hashes(source: &str, at: usize) -> Option<usize> {
    let rest = source[at..].strip_prefix('r')?;
    let prefixed = source[..at].ends_with(['b', 'c']) && token_starts(source, at - 1);
    if !token_starts(source, at) && !prefixed {
        return None;
    }
    let hashes = rest.len() - rest.trim_start_matches('#').len();
    rest[hashes..].starts_with('"').then_some(hashes)
}

/// The length of a string literal's text, up to its closing `"`.
fn string_text_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return i,
            _ => i += 1,
        }
    }
    text.len()
}

/// The length of a character literal's text when `text` follows its opening `'`, or `None` for a
/// lifetime or a label.
fn char_text_len(text: &str) -> Option<usize> {
    if let Some(escape) = text.strip_prefix('\\') {
        // `'\n'`, `'\''`, `'\u{1F600}'`: the escaped character, then up to the closing `'`.
        let escaped = escape.chars().next()?;
        let close = escape[escaped.len_utf8()..].find('\'')?;
        return (close <= 8).then_some(1 + escaped.len_utf8() + close);
    }
    let c = text.chars().next()?;
    (c != '\'' && text[c.len_utf8()..].starts_with('\'')).then_some(c.len_utf8())
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// True when the match at `at` starts a path, not the tail of a longer name.
fn token_starts(source: &str, at: usize) -> bool {
    !source[..at].ends_with(is_ident)
}

/// The top-level arguments of the call whose `(` ends just before `open`, as text of `source`.
/// The brackets and commas come from `code`, so none inside a comment or literal counts.
fn call_args<'a>(code: &str, source: &'a str, open: usize) -> Vec<&'a str> {
    let mut args = Vec::new();
    let mut start = open;
    let mut depth = 0usize;
    for (offset, byte) in code.as_bytes()[open..].iter().enumerate() {
        let i = open + offset;
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth > 0 => depth -= 1,
            b')' => {
                if !source[start..i].trim().is_empty() {
                    args.push(&source[start..i]);
                }
                return args;
            }
            b',' if depth == 0 => {
                args.push(&source[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    args
}

/// The argument without whitespace or leading `&`, so `&script` and `script` compare equal.
fn normalize(arg: &str) -> String {
    let compact: String = arg.chars().filter(|c| !c.is_whitespace()).collect();
    compact.trim_start_matches('&').to_string()
}

/// The names that a `let`, `if let`, `while let` or `let .. else` binds the expression at `at`
/// in `code` to: each lower-case name in the pattern, such as `f` in `let Ok(mut f) =`. Empty
/// when no `let` binds it. A lower-case name in a type, such as `io` in `f: io::Result<File>`,
/// also counts, but a module never calls `.set_permissions(`.
fn bound_names(code: &str, at: usize) -> Vec<String> {
    let Some(pattern) = let_pattern(code, at) else {
        return Vec::new();
    };
    pattern
        .split(|c| !is_ident(c))
        .filter(|name| name.starts_with(|c: char| c.is_lowercase() || c == '_'))
        .filter(|name| !matches!(*name, "_" | "mut" | "ref"))
        .map(str::to_string)
        .collect()
}

/// The pattern and type of the `let` whose `=` comes just before the expression at `at` in
/// `code`. Attributes such as `#[cfg(unix)]` may come before the `let`.
fn let_pattern(code: &str, at: usize) -> Option<&str> {
    let mut statement = code[..at].rsplit([';', '{', '}']).next()?.trim();
    while let Some(attribute) = statement.strip_prefix("#[") {
        let mut depth = 1;
        let end = attribute.find(|c| {
            match c {
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
            depth == 0
        })?;
        statement = attribute[end + 1..].trim_start();
    }
    for keyword in ["else ", "if ", "while "] {
        statement = statement
            .strip_prefix(keyword)
            .map_or(statement, str::trim_start);
    }
    // The text up to the writer also holds the start of the value, such as `fs::`.
    let (pattern, value) = statement.strip_prefix("let ")?.split_once('=')?;
    (!value.starts_with(['=', '>'])).then_some(pattern)
}

/// The identifier that ends `text`.
fn trailing_ident(text: &str) -> &str {
    let start = text
        .char_indices()
        .rev()
        .find(|(_, c)| !is_ident(*c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    &text[start..]
}

/// The offsets of each `fn` keyword in `code`.
fn fn_keywords(code: &str) -> impl Iterator<Item = usize> + '_ {
    code.match_indices("fn ")
        .map(|(at, _)| at)
        .filter(|at| token_starts(code, *at))
}

/// Where the next function after `from` starts, or the end of `code`.
fn next_fn(code: &str, from: usize) -> usize {
    fn_keywords(code)
        .find(|at| *at >= from)
        .unwrap_or(code.len())
}

/// The offset of the `fn` keyword of the last function that starts before `at`.
fn enclosing_fn(code: &str, at: usize) -> Option<usize> {
    fn_keywords(code).take_while(|start| *start < at).last()
}

/// The name of the function whose `fn` keyword is at `start`.
fn fn_name(code: &str, start: usize) -> String {
    code[start + "fn ".len()..]
        .chars()
        .take_while(|c| is_ident(*c))
        .collect()
}

/// The mode bits that `expr` sets. That is the literal in `from_mode(..)`, or, for a variable,
/// the literal in its last `.set_mode(..)` in `window` when the code after it only calls methods
/// on the variable. `None` when no literal is found, and the caller counts that as executable.
fn mode_bits(expr: &str, window: &str) -> Option<u32> {
    let expr = normalize(expr);
    if let Some(at) = expr.find("from_mode(") {
        return mode_literal(&expr[at + "from_mode(".len()..]);
    }
    if expr.is_empty() || !expr.chars().all(is_ident) {
        return None;
    }
    let call = format!("{expr}.set_mode(");
    let set = window
        .rmatch_indices(&call)
        .map(|(at, _)| at)
        .find(|at| token_starts(window, *at))?;
    let after = &window[set + call.len()..];
    if !only_calls_methods_on(after, &expr) {
        return None;
    }
    mode_literal(after)
}

/// The number written before the first `)` in `text`, in octal with `0o` or in decimal.
fn mode_literal(text: &str) -> Option<u32> {
    let literal: String = text
        .chars()
        .take_while(|c| *c != ')')
        .filter(|c| !c.is_whitespace() && *c != '_')
        .collect();
    match literal.strip_prefix("0o") {
        Some(octal) => u32::from_str_radix(octal, 8).ok(),
        None => literal.parse().ok(),
    }
}

/// True when each mention of `name` in `code` calls a method on it, as `perms.mode()` does. Any
/// other mention may bind or replace the value: `let perms`, `perms =`, `let (perms, _)`,
/// `if let Some(perms)`, or a call that takes `perms`.
fn only_calls_methods_on(code: &str, name: &str) -> bool {
    code.match_indices(name).all(|(at, _)| {
        let end = at + name.len();
        !token_starts(code, at)
            || code[end..].starts_with(is_ident)
            || code[end..].trim_start().starts_with('.')
    })
}

fn line_of(source: &str, at: usize) -> usize {
    source[..at].matches('\n').count() + 1
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                rs_files(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_test_makes_a_raw_written_file_executable_outside_the_allowlist() {
    let harness = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let harness = harness.canonicalize().unwrap();
    let mut files = Vec::new();
    rs_files(&harness.join("crates"), &mut files);
    files.sort();
    let mut used = vec![false; ALLOWED.len()];
    let mut offenders = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&harness)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(&path).unwrap();
        for hit in executable_writes(&text) {
            let entry = ALLOWED
                .iter()
                .position(|(file, function, _)| *file == rel && *function == hit.function);
            match entry {
                Some(i) => used[i] = true,
                None => offenders.push(format!(
                    "harness/{rel}:{}: `{}` writes a file with {}, and line {} gives it an \
                     executable mode",
                    hit.write_line, hit.function, hit.writer, hit.mode_line
                )),
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "Write each script a test runs with write_executable \
         (harness/crates/review-kernel/tests/support/git_fixture.rs), so no writable descriptor \
         is open when another test thread forks (#188). If nothing runs the file, add its test \
         function to ALLOWED in this file with the reason.\n{}",
        offenders.join("\n")
    );
    let stale: Vec<String> = ALLOWED
        .iter()
        .zip(&used)
        .filter(|(_, used)| !**used)
        .map(|((file, function, _), _)| format!("harness/{file}: `{function}`"))
        .collect();
    assert!(
        stale.is_empty(),
        "These ALLOWED entries match no executable write. Remove them:\n{}",
        stale.join("\n")
    );
}

const SPAWNED_SCRIPT: &str = r##"
#[test]
fn spawns_a_script() {
    let script = dir.join("run.sh");
    fs::write(
        &script,
        "#!/bin/sh\necho ran\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
}
"##;

#[test]
fn a_raw_write_made_executable_is_found_at_both_lines() {
    assert_eq!(
        executable_writes(SPAWNED_SCRIPT),
        [Hit {
            function: "spawns_a_script".to_string(),
            writer: "fs::write",
            write_line: 5,
            mode_line: 13,
        }]
    );
}

/// The layout rustfmt gives a handle whose name is too long for one line.
#[test]
fn a_handle_whose_call_starts_its_own_line_is_found() {
    let source = r##"fn long_handle_name() {
    let mut script_file = File::create(&tool).unwrap();
    script_file.write_all(b"#!/bin/sh\n").unwrap();
    script_file
        .set_permissions(fs::Permissions::from_mode(0o755))
        .unwrap();
}"##;
    assert_eq!(
        executable_writes(source),
        [Hit {
            function: "long_handle_name".to_string(),
            writer: "File::create",
            write_line: 2,
            mode_line: 5,
        }]
    );
}

/// Each case is (name, source, function, writer, write line, mode line). The mode call spans
/// lines or sits in a block, so it is not on the second-to-last line.
#[test]
fn calls_that_span_lines_or_sit_in_a_block_are_found_at_their_lines() {
    let cases = [
        // Probe `comment_before_first_arg_of_set_permissions` in review r2.
        (
            "comment_before_first_arg_of_set_permissions",
            r##"fn comment_in_args() {
            fs::write(&script, "#!/bin/sh\n").unwrap();
            fs::set_permissions(
                // make it runnable
                &script,
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }"##,
            "comment_in_args",
            "fs::write",
            2,
            3,
        ),
        // Probe `if_let_ok_handle` in review r2.
        (
            "if_let_ok_handle",
            r##"fn if_let_ok() {
            if let Ok(mut f) = File::create(&script) {
                f.write_all(b"#!/bin/sh\n").unwrap();
                f.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
            }
        }"##,
            "if_let_ok",
            "File::create",
            2,
            4,
        ),
        // Probe `while_let` in review r2.
        (
            "while_let",
            r##"fn while_let() {
            while let Ok(mut f) = File::create(&script) {
                f.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
                break;
            }
        }"##,
            "while_let",
            "File::create",
            2,
            3,
        ),
        // Probe `if_let_rebind_of_perms` in review r2.
        (
            "if_let_rebind_of_perms",
            r##"fn if_let_rebind() {
            fs::write(&script, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(&data).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&data, perms).unwrap();
            if let Some(perms) = Some(fs::Permissions::from_mode(0o755)) {
                fs::set_permissions(&script, perms).unwrap();
            }
        }"##,
            "if_let_rebind",
            "fs::write",
            2,
            7,
        ),
    ];
    for (name, source, function, writer, write_line, mode_line) in cases {
        assert_eq!(
            executable_writes(source),
            [Hit {
                function: function.to_string(),
                writer,
                write_line,
                mode_line,
            }],
            "{name}"
        );
    }
}

/// Each case is (name, writer, source). The source gives the written file an executable mode on
/// its second-to-last line.
#[test]
fn other_ways_to_set_an_executable_mode_are_found() {
    let cases = [
        (
            "set_mode_variable",
            "fs::write",
            r##"fn set_mode_variable() {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o700);
            fs::set_permissions(path, perms).unwrap();
        }"##,
        ),
        (
            "file_create_handle",
            "File::create",
            r##"fn file_create_handle() {
            let mut file = fs::File::create(&tool).unwrap();
            file.write_all(b"#!/bin/sh\n").unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        (
            "file_create_path",
            "File::create",
            r##"fn file_create_path() {
            File::create(&tool).unwrap().write_all(b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&tool, Permissions::from_mode(0o750)).unwrap();
        }"##,
        ),
        (
            "mode_from_a_variable",
            "fs::write",
            r##"fn mode_from_a_variable(mode: u32) {
            fs::write(&git, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&git, fs::Permissions::from_mode(mode)).unwrap();
        }"##,
        ),
        // Probe `file_create_new` in review r1.
        (
            "file_create_new",
            "File::create_new",
            r##"fn uses_create_new() {
            let mut file = File::create_new(&tool).unwrap();
            file.write_all(b"#!/bin/sh\n").unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `shadowed_perms` in review r1: a later `let` replaces the variable `set_mode` set.
        (
            "shadowed_perms",
            "fs::write",
            r##"fn reused_perms_name() {
            let script = dir.join("run.sh");
            fs::write(&script, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(&data).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&data, perms).unwrap();
            let perms = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();
        }"##,
        ),
        // A later `=` replaces the variable `set_mode` set.
        (
            "reassigned_perms",
            "fs::write",
            r##"fn reassigned_perms() {
            fs::write(&script, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o644);
            perms = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();
        }"##,
        ),
        // Probe `typed_let` in review r2: a `let` with a type replaces the variable.
        (
            "typed_let",
            "fs::write",
            r##"fn typed_let() {
            fs::write(&script, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(&data).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&data, perms).unwrap();
            let perms: fs::Permissions = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();
        }"##,
        ),
        // Probe `destructured_rebind_of_perms` in review r2.
        (
            "destructured_rebind_of_perms",
            "fs::write",
            r##"fn destructure() {
            fs::write(&script, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(&data).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&data, perms).unwrap();
            let (perms, _n) = (fs::Permissions::from_mode(0o755), 1);
            fs::set_permissions(&script, perms).unwrap();
        }"##,
        ),
        // The handle is the second name in the pattern.
        (
            "second_name_in_the_pattern",
            "File::create",
            r##"fn tuple_handle() {
            let (tool, mut file) = (dir.join("run.sh"), File::create(&script).unwrap());
            file.write_all(b"#!/bin/sh\n").unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `let_else` in review r2.
        (
            "let_else",
            "File::create",
            r##"fn let_else() {
            let Ok(mut f) = File::create(&script) else { panic!() };
            f.write_all(b"#!/bin/sh\n").unwrap();
            f.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
    ];
    for (name, writer, case) in cases {
        let hits = executable_writes(case);
        assert_eq!(hits.len(), 1, "{name}: {hits:?}");
        assert_eq!(hits[0].writer, writer, "{name}");
        assert_eq!(hits[0].mode_line, case.lines().count() - 1, "{name}");
    }
}

/// Each case is (name, function, source). A comment, a literal or an attribute sits where it
/// once ended the search or hid the handle. The source gives the written file an executable mode
/// on its second-to-last line.
#[test]
fn comments_literals_and_attributes_do_not_hide_an_executable_write() {
    let cases = [
        // Probe `fn_in_string` in review r1.
        (
            "fn_in_string",
            "runs_script_with_fn_in_body",
            r##"fn runs_script_with_fn_in_body() {
            let script = dir.join("run.sh");
            fs::write(&script, "#!/bin/sh\necho 'fn main() {}'\n").unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `fn_in_comment` in review r1.
        (
            "fn_in_comment",
            "runs_script_with_fn_in_comment",
            r##"fn runs_script_with_fn_in_comment() {
            let script = dir.join("run.sh");
            fs::write(&script, "#!/bin/sh\necho ran\n").unwrap();
            // Like fn write_executable does
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `corrupt_enclosing_fn` in review r1.
        (
            "corrupt_enclosing_fn",
            "real_test",
            r##"fn real_test() {
            // see fn fake_name for context
            let script = dir.join("run.sh");
            fs::write(&script, "#!/bin/sh\necho ran\n").unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `comment_above_file_create` in review r1.
        (
            "comment_above_file_create",
            "file_create_comment_above",
            r##"fn file_create_comment_above() {
            let tool = dir.join("run.sh");
            // Create the script file.
            let mut file = File::create(&tool).unwrap();
            file.write_all(b"#!/bin/sh\n").unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `inline_comment_prev_file_create` in review r1.
        (
            "inline_comment_prev_file_create",
            "file_create_inline_comment",
            r##"fn file_create_inline_comment() {
            let tool = dir.join("run.sh"); // fixture script
            let mut file = File::create(&tool).unwrap();
            file.write_all(b"#!/bin/sh\n").unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        (
            "attribute_above_file_create",
            "file_create_attribute",
            r##"fn file_create_attribute() {
            #[allow(unused_mut)]
            let mut file = File::create(&tool).unwrap();
            file.write_all(b"#!/bin/sh\n").unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // A raw string with quotes, brackets, commas and comment markers in the script.
        (
            "raw_string_script",
            "writes_with_raw_string",
            r##"fn writes_with_raw_string() {
            fs::write(&script, r#"#!/bin/sh
echo "a, (b" '{c' /* fn d
"#).unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // A `"` character literal and lifetimes.
        (
            "char_literal_quote",
            "writes_after_char_quote",
            r##"fn writes_after_char_quote<'a>(dir: &'a Path) {
            let quote = '"';
            fs::write(&script, format!("#!/bin/sh\necho {quote}\n")).unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `raw_hash_discriminator` in review r2: with the hashes ignored, `fn x` counts.
        (
            "raw_hash_discriminator",
            "writes_with_hashes",
            r##"fn writes_with_hashes() {
            let body = r#"a " fn x() { " b"#;
            fs::write(&script, body).unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `comment_before_first_arg_of_write` in review r2.
        (
            "comment_before_first_arg_of_write",
            "comment_in_write",
            r##"fn comment_in_write() {
            fs::write(
                // the fixture
                &script,
                "#!/bin/sh\n",
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `block_comment_in_path_arg` in review r2.
        (
            "block_comment_in_path_arg",
            "block_in_arg",
            r##"fn block_in_arg() {
            fs::write(&script, "#!/bin/sh\n").unwrap();
            fs::set_permissions(/* the script */ &script, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
    ];
    for (name, function, case) in cases {
        let hits = executable_writes(case);
        assert_eq!(hits.len(), 1, "{name}: {hits:?}");
        assert_eq!(hits[0].function, function, "{name}");
        assert_eq!(hits[0].mode_line, case.lines().count() - 1, "{name}");
    }
}

#[test]
fn data_writes_directory_modes_and_write_executable_pass() {
    let cases = [
        (
            "data_file",
            r#"fn data_file() {
            fs::write(&answer, GOOD_ANSWER).unwrap();
        }"#,
        ),
        (
            "data_file_modes",
            r#"fn data_file_modes() {
            fs::write(&reviewer, "---\napi: 1\n---\nBody.\n").unwrap();
            fs::set_permissions(&reviewer, fs::Permissions::from_mode(0o000)).unwrap();
            let _ = fs::set_permissions(&reviewer, fs::Permissions::from_mode(0o644));
        }"#,
        ),
        (
            "data_file_set_mode",
            r#"fn data_file_set_mode() {
            fs::write(&secret, "token").unwrap();
            let mut perms = fs::metadata(&secret).unwrap().permissions();
            perms.set_mode(0o600);
            fs::set_permissions(&secret, perms).unwrap();
        }"#,
        ),
        // A method call on the variable after `set_mode` leaves the mode known.
        (
            "method_call_after_set_mode",
            r#"fn reads_the_mode_back() {
            fs::write(&secret, "token").unwrap();
            let mut perms = fs::metadata(&secret).unwrap().permissions();
            perms.set_mode(0o600);
            assert!(!perms.readonly());
            fs::set_permissions(&secret, perms).unwrap();
        }"#,
        ),
        (
            "directory_mode",
            r#"fn directory_mode() {
            fs::create_dir_all(&scan_dir).unwrap();
            fs::write(&scan_file, "{}\n").unwrap();
            fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o311)).unwrap();
        }"#,
        ),
        (
            "write_executable",
            r##"fn helper() {
            write_executable(&script, "#!/bin/sh\necho ran\n");
        }"##,
        ),
        (
            "same_name_in_a_later_fn",
            r##"fn writes_data() {
            fs::write(&path, "data").unwrap();
        }
        fn other_test() {
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
        // Probe `my_set_permissions` in review r1.
        (
            "my_set_permissions",
            r#"fn calls_helper_named_set_permissions() {
            fs::write(&data, "hello").unwrap();
            my_set_permissions(&data, fs::Permissions::from_mode(0o755));
        }"#,
        ),
        // Paths that differ only inside a literal are different paths.
        (
            "paths_differ_in_a_literal",
            r#"fn data_beside_a_tool_directory() {
            fs::write(dir.join("data.txt"), "data").unwrap();
            fs::set_permissions(dir.join("bin"), fs::Permissions::from_mode(0o755)).unwrap();
        }"#,
        ),
        // As at `events.rs:874`: the file is an argument, so no name holds it.
        (
            "file_create_as_an_argument",
            r#"fn stderr_goes_to_a_file() {
            let mut cmd = Command::new("sh");
            cmd.stderr(fs::File::create(&log).unwrap());
            cmd.set_permissions(fs::Permissions::from_mode(0o755));
        }"#,
        ),
        (
            "pattern_in_a_comment",
            r##"fn documents_the_race() {
            // fs::write(&script, "#!/bin/sh\n") and then
            // fs::set_permissions(&script, fs::Permissions::from_mode(0o755)) would race.
            write_executable(&script, "#!/bin/sh\n");
        }"##,
        ),
        (
            "pattern_in_a_string",
            r##"fn reviews_rust_code() {
            let diff = "fs::write(&s, b)?;\nfs::set_permissions(&s, Permissions::from_mode(0o755))?;\n";
            fs::write(&patch, diff).unwrap();
        }"##,
        ),
    ];
    for (name, case) in cases {
        assert_eq!(executable_writes(case), [], "{name}");
    }
}

#[test]
fn mask_keeps_every_offset_and_line_break() {
    let source = r##"fn a<'a>(x: &'a str) -> char {
    // é fn b() {
    /* outer /* inner */ fn c() */
    let s = "fn d() \" é";
    let r = r#"fn e() "quoted""#;
    let q = '"';
    '\''
}
"##;
    let code = mask(source);
    assert_eq!(code.len(), source.len());
    let breaks =
        |text: &str| -> Vec<usize> { text.match_indices('\n').map(|(at, _)| at).collect() };
    assert_eq!(breaks(&code), breaks(source));
    assert_eq!(fn_keywords(&code).collect::<Vec<_>>(), [0]);
    assert!(
        code.starts_with("fn a<'a>(x: &'a str) -> char {\n"),
        "{code}"
    );
    assert!(code.contains("let q = ' ';"), "{code}");
    assert!(code.contains("\n    '  '\n"), "{code}");
}
