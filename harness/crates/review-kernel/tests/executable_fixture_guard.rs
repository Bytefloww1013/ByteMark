//! A test that runs a script it wrote must write the script with `write_executable`
//! (`tests/support/git_fixture.rs`). `fs::write` and `File::create` hold a writable descriptor in
//! the test process. If another test thread forks while that descriptor is open, the child
//! inherits it, and running the script fails with ETXTBSY (#188). This guard scans every Rust
//! file under `harness/crates/` for a raw write whose path then gets an executable mode in the
//! same function (#196).
//!
//! Like `head_read_boundary.rs`, it reads lines, not Rust syntax. A function runs from one `fn`
//! line to the next, and comments do not count. Text in string literals does count, so the scan
//! skips this file, whose unit tests hold the pattern it looks for. A `//` or `/*` inside a string
//! still starts a comment.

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

/// A `set_permissions` call that gives a file written raw an executable mode.
#[derive(Debug, PartialEq)]
struct Hit {
    function: String,
    line: usize,
}

/// Every `set_permissions` call in `source` that gives a file an executable mode in the function
/// that wrote it raw: `fs::set_permissions(path, mode)` on the first argument of a raw writer, or
/// `.set_permissions(mode)` on a handle in a function that calls `File::create`.
fn executable_writes(source: &str) -> Vec<Hit> {
    let lines: Vec<&str> = source.lines().collect();
    let starts: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| Some((i, fn_name(line)?)))
        .collect();
    let mut hits = Vec::new();
    for (k, &(start, function)) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map_or(lines.len(), |(next, _)| *next);
        let body = without_comments(&lines[start..end]);
        let paths: Vec<String> = WRITERS
            .iter()
            .flat_map(|writer| body.match_indices(writer).map(|(at, _)| at + writer.len()))
            .filter_map(|open| call_args(&body, open).first().map(|path| normalize(path)))
            .collect();
        for (at, call) in body.match_indices("set_permissions(") {
            let before = body[..at].trim_end();
            let mode = match call_args(&body, at + call.len()).as_slice() {
                [path, mode, ..]
                    if before.ends_with("fs::") && paths.contains(&normalize(path)) =>
                {
                    *mode
                }
                [mode, ..] if before.ends_with('.') && body.contains("File::create") => *mode,
                _ => continue,
            };
            if executable(mode, &body) {
                hits.push(Hit {
                    function: function.to_string(),
                    line: start + 1 + body[..at].matches('\n').count(),
                });
            }
        }
    }
    hits
}

/// The name of the function that `line` starts, such as `run` in `pub async fn run(`.
fn fn_name(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace().skip_while(|word| {
        *word == "pub" || word.starts_with("pub(") || matches!(*word, "async" | "unsafe")
    });
    if words.next()? != "fn" {
        return None;
    }
    let name = words.next()?;
    let end = name
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(name.len());
    Some(&name[..end])
}

/// `lines` joined with their line breaks, with `//` comments cut off and `/* */` comments blanked.
fn without_comments(lines: &[&str]) -> String {
    let mut body = lines
        .iter()
        .map(|line| line.find("//").map_or(*line, |at| &line[..at]))
        .collect::<Vec<_>>()
        .join("\n");
    while let Some(open) = body.find("/*") {
        let Some(len) = body[open + 2..].find("*/") else {
            break;
        };
        let comment = open..open + 2 + len + 2;
        let blank: String = body[comment.clone()]
            .chars()
            .map(|c| if c == '\n' { c } else { ' ' })
            .collect();
        body.replace_range(comment, &blank);
    }
    body
}

/// The top-level arguments of the call whose `(` ends just before `open` in `body`.
fn call_args(body: &str, open: usize) -> Vec<&str> {
    let mut args = Vec::new();
    let mut start = open;
    let mut depth = 0usize;
    for (i, byte) in body.bytes().enumerate().skip(open) {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth > 0 => depth -= 1,
            b')' => {
                args.push(&body[start..i]);
                break;
            }
            b',' if depth == 0 => {
                args.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    args
}

/// The argument without whitespace or leading `&`, so `&script` and `script` compare equal.
fn normalize(arg: &str) -> String {
    let compact: String = arg.split_whitespace().collect();
    compact.trim_start_matches('&').to_string()
}

/// True when `mode` may set an execute bit: an octal literal with one in `from_mode(..)`, any other
/// `from_mode` argument, or a variable when `body` holds such a literal in `set_mode(..)` or
/// `from_mode(..)`.
fn executable(mode: &str, body: &str) -> bool {
    let has_x = |bits: u32| bits & 0o111 != 0;
    match mode.split_once("from_mode(") {
        Some((_, arg)) => mode_literal(arg).is_none_or(has_x),
        None => ["set_mode(", "from_mode("].iter().any(|call| {
            body.match_indices(call)
                .any(|(at, _)| mode_literal(&body[at + call.len()..]).is_some_and(has_x))
        }),
    }
}

/// The octal literal written before the first `)` in `text`, such as `0o755`.
fn mode_literal(text: &str) -> Option<u32> {
    let literal: String = text
        .chars()
        .take_while(|c| *c != ')')
        .filter(|c| !c.is_whitespace() && *c != '_')
        .collect();
    u32::from_str_radix(literal.strip_prefix("0o")?, 8).ok()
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
        // The unit tests below hold the pattern this test looks for.
        if rel == "crates/review-kernel/tests/executable_fixture_guard.rs" {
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
                    "harness/{rel}:{}: `{}` gives a file it wrote with fs::write or File::create \
                     an executable mode",
                    hit.line, hit.function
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

/// The write spans four lines, and the mode call sits in a block.
#[test]
fn a_raw_write_made_executable_is_found_at_its_mode_line() {
    assert_eq!(
        executable_writes(SPAWNED_SCRIPT),
        [Hit {
            function: "spawns_a_script".to_string(),
            line: 13,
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
            line: 5,
        }]
    );
}

/// Each case is (name, source). The source gives the written file an executable mode on its
/// second-to-last line.
#[test]
fn other_ways_to_set_an_executable_mode_are_found() {
    let cases = [
        (
            "set_mode_variable",
            r##"fn set_mode_variable() {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o700);
            fs::set_permissions(path, perms).unwrap();
        }"##,
        ),
        (
            "mode_from_a_variable",
            r##"fn mode_from_a_variable(mode: u32) {
            fs::write(&git, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&git, fs::Permissions::from_mode(mode)).unwrap();
        }"##,
        ),
        (
            "file_create_path",
            r##"fn file_create_path() {
            File::create(&tool).unwrap().write_all(b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&tool, Permissions::from_mode(0o750)).unwrap();
        }"##,
        ),
        (
            "file_create_new",
            r##"fn uses_create_new() {
            let mut file = File::create_new(&tool).unwrap();
            file.write_all(b"#!/bin/sh\n").unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o755)).unwrap();
        }"##,
        ),
    ];
    for (name, case) in cases {
        let hits = executable_writes(case);
        assert_eq!(hits.len(), 1, "{name}: {hits:?}");
        assert_eq!(hits[0].line, case.lines().count() - 1, "{name}");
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
        (
            "pattern_in_a_comment",
            r##"fn documents_the_race() {
            // fs::write(&script, "#!/bin/sh\n") and then
            // fs::set_permissions(&script, fs::Permissions::from_mode(0o755)) would race.
            write_executable(&script, "#!/bin/sh\n");
        }"##,
        ),
    ];
    for (name, case) in cases {
        assert_eq!(executable_writes(case), [], "{name}");
    }
}
