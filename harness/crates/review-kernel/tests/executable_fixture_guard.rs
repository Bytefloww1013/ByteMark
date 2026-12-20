//! A test that runs a script it wrote must write the script with `write_executable`
//! (`tests/support/git_fixture.rs`). `fs::write` and `File::create` hold a writable descriptor in
//! the test process. If another test thread forks while that descriptor is open, the child
//! inherits it, and running the script fails with ETXTBSY (#188). This guard scans every Rust
//! file under `harness/crates/` for a raw write whose path then gets an executable mode in the
//! same function (#196).

use std::fs;
use std::path::{Path, PathBuf};

/// This file, which names the patterns in its own unit tests.
const SELF: &str = "crates/review-kernel/tests/executable_fixture_guard.rs";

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
const WRITERS: [&str; 2] = ["fs::write(", "File::create("];

/// A raw write whose path later gets an executable mode, or a mode this scan cannot read.
#[derive(Debug, PartialEq)]
struct Hit {
    function: String,
    writer: &'static str,
    write_line: usize,
    mode_line: usize,
}

/// Every raw write in `source` whose path gets an executable mode before the next `fn`.
fn executable_writes(source: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    for writer in WRITERS {
        for (at, _) in source.match_indices(writer) {
            if !token_starts(source, at) {
                continue;
            }
            let open = at + writer.len();
            let args = call_args(source, open);
            let Some(path) = args.first().map(|arg| normalize(arg)) else {
                continue;
            };
            let handle = (writer == "File::create(")
                .then(|| bound_name(source, at))
                .flatten();
            let end = next_fn(source, open);
            for (offset, _) in source[open..end].match_indices("set_permissions(") {
                let call = open + offset;
                let args = call_args(source, call + "set_permissions(".len());
                let mode = if source[..call].ends_with('.') {
                    // `file.set_permissions(perms)` on the handle `File::create` returned.
                    let receiver = trailing_ident(&source[..call - 1]);
                    match (&handle, args.first()) {
                        (Some(handle), Some(mode)) if handle == receiver => mode,
                        _ => continue,
                    }
                } else {
                    match args.as_slice() {
                        [target, mode, ..] if normalize(target) == path => mode,
                        _ => continue,
                    }
                };
                if mode_bits(mode, &source[open..call]).is_none_or(|bits| bits & 0o111 != 0) {
                    hits.push(Hit {
                        function: enclosing_fn(source, at),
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

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// True when the match at `at` starts a path, not the tail of a longer name.
fn token_starts(source: &str, at: usize) -> bool {
    !source[..at].ends_with(is_ident)
}

/// The top-level arguments of the call whose `(` ends just before `open`. Tracks brackets and
/// plain string literals.
fn call_args(source: &str, open: usize) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut chars = source[open..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                current.push(c);
                while let Some(s) = chars.next() {
                    current.push(s);
                    if s == '\\' {
                        if let Some(escaped) = chars.next() {
                            current.push(escaped);
                        }
                    } else if s == '"' {
                        break;
                    }
                }
            }
            '(' | '[' | '{' => {
                depth += 1;
                current.push(c);
            }
            ')' | ']' | '}' if depth > 0 => {
                depth -= 1;
                current.push(c);
            }
            ')' => {
                if !current.trim().is_empty() {
                    args.push(current);
                }
                return args;
            }
            ',' if depth == 0 => args.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    args
}

/// The argument without whitespace or leading `&`, so `&script` and `script` compare equal.
fn normalize(arg: &str) -> String {
    let compact: String = arg.chars().filter(|c| !c.is_whitespace()).collect();
    compact.trim_start_matches('&').to_string()
}

/// The name in `let name =` or `let mut name =` that the expression at `at` is bound to.
fn bound_name(source: &str, at: usize) -> Option<String> {
    let statement = source[..at].rsplit([';', '{', '}']).next()?.trim();
    let rest = statement.strip_prefix("let ")?.trim_start();
    let rest = rest.strip_prefix("mut ").unwrap_or(rest);
    let name: String = rest.chars().take_while(|c| is_ident(*c)).collect();
    (!name.is_empty()).then_some(name)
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

/// The offsets of each `fn` keyword in `source`.
fn fn_keywords(source: &str) -> impl Iterator<Item = usize> + '_ {
    source
        .match_indices("fn ")
        .map(|(at, _)| at)
        .filter(|at| token_starts(source, *at))
}

/// Where the next function after `from` starts, or the end of `source`.
fn next_fn(source: &str, from: usize) -> usize {
    fn_keywords(source)
        .find(|at| *at >= from)
        .unwrap_or(source.len())
}

/// The name of the last function that starts before `at`.
fn enclosing_fn(source: &str, at: usize) -> String {
    let Some(start) = fn_keywords(source).take_while(|start| *start < at).last() else {
        return String::new();
    };
    source[start + "fn ".len()..]
        .chars()
        .take_while(|c| is_ident(*c))
        .collect()
}

/// The mode bits `expr` sets: the literal in `from_mode(..)`, or, for a `Permissions` variable,
/// the literal in its last `.set_mode(..)` within `before`. `None` when no literal is found.
fn mode_bits(expr: &str, before: &str) -> Option<u32> {
    let expr = normalize(expr);
    let literal_after = |text: &str, call: &str| -> Option<u32> {
        let start = text.rfind(call)? + call.len();
        let literal: String = text[start..]
            .chars()
            .take_while(|c| *c != ')')
            .filter(|c| !c.is_whitespace() && *c != '_')
            .collect();
        match literal.strip_prefix("0o") {
            Some(octal) => u32::from_str_radix(octal, 8).ok(),
            None => literal.parse().ok(),
        }
    };
    if expr.contains("from_mode(") {
        literal_after(&expr, "from_mode(")
    } else if !expr.is_empty() && expr.chars().all(is_ident) {
        literal_after(before, &format!("{expr}.set_mode("))
    } else {
        None
    }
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
        if rel == SELF {
            continue;
        }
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

#[test]
fn other_ways_to_set_an_executable_mode_are_found() {
    let cases = [
        // A `Permissions` value changed with `set_mode`.
        r##"fn set_mode_variable() {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o700);
            fs::set_permissions(path, perms).unwrap();
        }"##,
        // The handle that `File::create` returned.
        r##"fn file_create_handle() {
            let mut file = fs::File::create(&tool).unwrap();
            file.write_all(b"#!/bin/sh\n").unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        // `File::create` and the path.
        r##"fn file_create_path() {
            File::create(&tool).unwrap().write_all(b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&tool, Permissions::from_mode(0o750)).unwrap();
        }"##,
        // A mode this scan cannot read counts as executable.
        r##"fn mode_from_a_variable(mode: u32) {
            fs::write(&git, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&git, fs::Permissions::from_mode(mode)).unwrap();
        }"##,
    ];
    for case in cases {
        let hits = executable_writes(case);
        assert_eq!(hits.len(), 1, "{case}");
        assert_eq!(hits[0].mode_line, case.lines().count() - 1, "{case}");
    }
}

#[test]
fn data_writes_directory_modes_and_write_executable_pass() {
    let cases = [
        // A data file with no mode change.
        r#"fn data_file() {
            fs::write(&answer, GOOD_ANSWER).unwrap();
        }"#,
        // A data file made unreadable and then restored.
        r#"fn data_file_modes() {
            fs::write(&reviewer, "---\napi: 1\n---\nBody.\n").unwrap();
            fs::set_permissions(&reviewer, fs::Permissions::from_mode(0o000)).unwrap();
            let _ = fs::set_permissions(&reviewer, fs::Permissions::from_mode(0o644));
        }"#,
        // A non-executable mode through `set_mode`.
        r#"fn data_file_set_mode() {
            fs::write(&secret, "token").unwrap();
            let mut perms = fs::metadata(&secret).unwrap().permissions();
            perms.set_mode(0o600);
            fs::set_permissions(&secret, perms).unwrap();
        }"#,
        // A directory mode next to an unrelated data write.
        r#"fn directory_mode() {
            fs::create_dir_all(&scan_dir).unwrap();
            fs::write(&scan_file, "{}\n").unwrap();
            fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o311)).unwrap();
        }"#,
        // The helper this guard asks for.
        r##"fn helper() {
            write_executable(&script, "#!/bin/sh\necho ran\n");
        }"##,
        // The same name made executable in a later function.
        r##"fn writes_data() {
            fs::write(&path, "data").unwrap();
        }
        fn other_test() {
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
    ];
    for case in cases {
        assert_eq!(executable_writes(case), [], "{case}");
    }
}
