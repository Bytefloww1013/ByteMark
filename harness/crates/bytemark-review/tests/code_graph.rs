//! Runs the real `bytemark-review` binary with the opt-in `code-graph` tool (#205): off by
//! default, on when the operator layer enables it, inside its output bound, refused in repo
//! config, numbering lines as `read` numbers them, and running nothing from a hostile checkout.

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::SystemTime;

use git_fixture::{Fixture, commit, git, init, write_executable};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

const FINAL_ANSWER: &str = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";

const OPERATOR_ENABLE: &str = "version: 1\nplugins:\n  tools:\n    enable: [code-graph]\n";

const LIB_RS: &str = "\
pub fn start() {
    helper();
}

/// Calls the Python side by name.
pub fn helper() {
    finish();
}
";

const FINISH_PY: &str = "\
import os


def finish():
    os.getcwd()
";

struct Run {
    output: Output,
    events: Vec<Value>,
    requests: Vec<Value>,
}

impl Run {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn result(&self, call: &str) -> &Value {
        self.events
            .iter()
            .find(|e| e["event"] == "tool_result" && e["call"] == call)
            .unwrap_or_else(|| panic!("no tool_result for {call}: {:?}", self.events))
    }

    fn text(&self, call: &str) -> &str {
        let result = self.result(call);
        assert_eq!(result["status"], "ok", "{result}");
        result["result"].as_str().unwrap()
    }

    /// The whole output of a call as the model got it. The event log keeps only the first
    /// 4096 bytes of a result.
    fn output_text(&self, call: &str) -> &str {
        self.requests
            .iter()
            .filter_map(|request| request["tool_results"].as_array())
            .flatten()
            .find(|result| result["call"] == call)
            .unwrap_or_else(|| panic!("no tool result for {call}: {:?}", self.requests))["output"]
            .as_str()
            .unwrap()
    }

    fn loaded(&self, plugin: &str) -> bool {
        self.events
            .iter()
            .any(|e| e["event"] == "plugin_loaded" && e["plugin"] == plugin)
    }
}

struct Repo {
    dir: PathBuf,
    base: String,
    head: String,
}

fn repo(root: &Path) -> Repo {
    let dir = root.join("repo");
    init(&dir);
    let base = commit(&dir, &[("src/lib.rs", Some("fn old() {}\n"))], "base");
    let head = commit(
        &dir,
        &[
            ("src/lib.rs", Some(LIB_RS)),
            ("py/finish.py", Some(FINISH_PY)),
            ("README.md", Some("# Title\n")),
        ],
        "head",
    );
    Repo { dir, base, head }
}

fn call(id: &str, tool: &str, arguments: Value) -> Value {
    json!({"id": id, "tool": tool, "arguments": arguments.to_string()})
}

/// Runs a review whose model makes `calls` in one turn, then answers.
fn run_calls(
    root: &Path,
    name: &str,
    repo: &Repo,
    operator_yaml: Option<&str>,
    calls: Vec<Value>,
) -> Run {
    run_calls_env(root, name, repo, operator_yaml, calls, &[])
}

/// [`run_calls`] with these environment variables set for the binary.
fn run_calls_env(
    root: &Path,
    name: &str,
    repo: &Repo,
    operator_yaml: Option<&str>,
    calls: Vec<Value>,
    env: &[(&str, &str)],
) -> Run {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let script = json!({
        "turns": [
            {"tool_calls": calls},
            {"text": FINAL_ANSWER}
        ]
    });
    let script_path = dir.join("script.json");
    fs::write(&script_path, script.to_string()).unwrap();
    let events_path = dir.join("events.jsonl");
    let requests_path = dir.join("requests.jsonl");
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(dir.join("out"))
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_path)
        .arg("--fake-events")
        .arg(&events_path)
        .arg("--fake-requests")
        .arg(&requests_path)
        .arg("--repo")
        .arg(&repo.dir)
        .args(["--base", &repo.base, "--head", &repo.head]);
    for (key, value) in env {
        cmd.env(key, value);
    }
    if let Some(yaml) = operator_yaml {
        let operator = dir.join("operator.yaml");
        fs::write(&operator, yaml).unwrap();
        cmd.arg("--operator-config").arg(operator);
    }
    let output = cmd.output().unwrap();
    let jsonl = |path: &Path| -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    Run {
        output,
        events: jsonl(&events_path),
        requests: jsonl(&requests_path),
    }
}

#[test]
fn code_graph_is_off_by_default_and_links_symbols_once_the_operator_enables_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = repo(&root);
    let calls = || {
        vec![
            call(
                "c-graph",
                "code-graph",
                json!({"symbols": ["start", "finish"]}),
            ),
            call(
                "c-again",
                "code-graph",
                json!({"symbols": ["helper"], "path": "src"}),
            ),
        ]
    };

    // Default config: the tool is not loaded, so the model's call gets the kernel's error.
    let default = run_calls(&root, "default", &repo, None, calls());
    assert_eq!(
        default.output.status.code(),
        Some(0),
        "{}",
        default.stderr()
    );
    assert!(
        !default.loaded("code-graph"),
        "code-graph stays off by default until it runs in a process without credentials (#209)"
    );
    let off = default.result("c-graph");
    assert_eq!(off["status"], "error");
    assert_eq!(
        off["result"],
        "no tool named `code-graph` is available in this review"
    );

    // Operator opt-in: a call path across two languages, by name, from the PR head tree.
    let enabled = run_calls(&root, "enabled", &repo, Some(OPERATOR_ENABLE), calls());
    assert_eq!(
        enabled.output.status.code(),
        Some(0),
        "{}",
        enabled.stderr()
    );
    assert!(enabled.loaded("code-graph"));
    let text = enabled.text("c-graph");
    let head = &repo.head[..12];
    assert!(
        text.starts_with(&format!(
            "code-graph for `start`, `finish` in the PR head tree at {head}. The index holds 2 \
             files, 3 definitions and 3 call sites.\n"
        )),
        "{text}"
    );
    for words in [
        "Every link is a name match",
        "The index is partial. Not indexed: 1 file in another language. A caller",
        "`start` -> `finish`, 2 calls:\n  function start at src/lib.rs:1-3\n  src/lib.rs:2 calls \
         `helper`: function helper at src/lib.rs:6-8\n  src/lib.rs:7 calls `finish`: function \
         finish at py/finish.py:4-5\n",
        "function finish at py/finish.py:4-5\n4: def finish():\n5:     os.getcwd()\n",
    ] {
        assert!(text.contains(words), "{words}\n---\n{text}");
    }
    let again = enabled.text("c-again");
    assert!(
        again.contains("`helper`: 1 definition under `src`.\n"),
        "{again}"
    );

    // A lower output bound: the tool stops between entries with its own note, so the kernel
    // cuts nothing.
    let bounded = run_calls(
        &root,
        "bounded",
        &repo,
        Some(&format!(
            "{OPERATOR_ENABLE}settings:\n  output-bounds:\n    code-graph: 900\n"
        )),
        calls(),
    );
    assert_eq!(
        bounded.output.status.code(),
        Some(0),
        "{}",
        bounded.stderr()
    );
    let cut = bounded.result("c-graph");
    assert_eq!(cut["status"], "ok");
    assert_eq!(cut["bytes_cut"], 0, "{cut}");
    let text = cut["result"].as_str().unwrap();
    assert!(text.len() <= 900, "{}", text.len());
    assert!(
        text.contains("[The output stops at its 900-byte bound. Left out: "),
        "{text}"
    );
}

#[test]
fn repo_config_cannot_enable_code_graph() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let dir = root.join("repo");
    init(&dir);
    let base = commit(
        &dir,
        &[(
            "review.yaml",
            Some("version: 1\nplugins:\n  tools:\n    enable: [code-graph]\n"),
        )],
        "base",
    );
    let answer = root.join("answer.md");
    fs::write(&answer, FINAL_ANSWER).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(root.join("out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--repo")
        .arg(&dir)
        .args(["--base", &base, "--head", &base])
        .args(["--repo-config", "review.yaml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("plugins.tools.enable[0]"), "{stderr}");
    assert!(stderr.contains("only the operator layer"), "{stderr}");
}

/// The start line of each definition, passed to `read` as its offset, is the line that holds
/// the definition's name, and `read` shows it as `code-graph` does.
#[test]
fn start_lines_are_the_lines_read_shows() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = repo(&root);
    let graph = run_calls(
        &root,
        "graph",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![call(
            "c",
            "code-graph",
            json!({"symbols": ["start", "helper", "finish"]}),
        )],
    );
    assert_eq!(graph.output.status.code(), Some(0), "{}", graph.stderr());
    let text = graph.text("c");

    // Each definition heading is `<kind> <name> at <path>:<start>-<end>`, then its first line.
    let lines: Vec<&str> = text.lines().collect();
    let mut expected = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        let Some((head, range)) = line.rsplit_once(':') else {
            continue;
        };
        let Some((kind_and_name, path)) = head.rsplit_once(" at ") else {
            continue;
        };
        if !line.starts_with("function ") {
            continue;
        }
        let name = kind_and_name.split(' ').nth(1).unwrap().to_string();
        let start: usize = range.split('-').next().unwrap().parse().unwrap();
        let shown = lines[n + 1].to_string();
        if expected
            .iter()
            .any(|(_, p, s, _, _)| p == path && *s == start)
        {
            continue;
        }
        expected.push((
            format!("r{}", expected.len()),
            path.to_string(),
            start,
            name,
            shown,
        ));
    }
    let names: Vec<&str> = expected
        .iter()
        .map(|(_, _, _, name, _)| name.as_str())
        .collect();
    assert_eq!(names, ["start", "helper", "finish"], "{text}");

    let read_calls = expected
        .iter()
        .map(|(id, path, start, _, _)| {
            call(
                id,
                "read",
                json!({ "path": path, "offset": start, "limit": 1 }),
            )
        })
        .collect();
    let read = run_calls(&root, "read", &repo, Some(OPERATOR_ENABLE), read_calls);
    assert_eq!(read.output.status.code(), Some(0), "{}", read.stderr());
    for (id, path, start, name, shown) in &expected {
        let first = read.text(id).lines().next().unwrap();
        assert_eq!(first, shown, "{path}: line {start}");
        assert!(
            first.starts_with(&format!("{start}: ")) && first.contains(name.as_str()),
            "{path}: line {start} should hold `{name}`, but `read` returned {first:?}"
        );
    }
}

/// A definition whose first line is longer than `code-graph` shows: the cut sends `read` to that
/// line, and `read` shows the line to its end.
#[test]
fn a_cut_first_line_sends_read_to_that_line() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let dir = root.join("repo");
    init(&dir);
    let base = commit(&dir, &[("src/lib.rs", Some("fn old() {}\n"))], "base");
    let source = format!(
        "fn first() {{}}\npub fn long() {{ let s = \"{}\"; }} // the end\n",
        "x".repeat(20_000)
    );
    let head = commit(&dir, &[("src/lib.rs", Some(&source))], "head");
    let repo = Repo { dir, base, head };

    let graph = run_calls(
        &root,
        "graph",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![call("c", "code-graph", json!({"symbols": ["long"]}))],
    );
    assert_eq!(graph.output.status.code(), Some(0), "{}", graph.stderr());
    assert_eq!(graph.result("c")["status"], "ok");
    let text = graph.output_text("c");
    assert!(
        text.contains(
            " [line cut]\n[source cut inside line 2 of 2-2: `read` with offset 2 shows that line \
             and the rest]\n"
        ),
        "{text}"
    );
    assert!(!text.contains("// the end"), "{text}");

    let read = run_calls(
        &root,
        "read",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![call(
            "r",
            "read",
            json!({"path": "src/lib.rs", "offset": 2, "limit": 1}),
        )],
    );
    assert_eq!(read.output.status.code(), Some(0), "{}", read.stderr());
    assert_eq!(read.result("r")["status"], "ok");
    let first = read.output_text("r").lines().next().unwrap();
    assert!(first.starts_with("2: pub fn long() {"), "{first:.80}");
    assert!(
        first.ends_with("; } // the end"),
        "{}",
        &first[first.len() - 80..]
    );
}

/// A made-up token that the kernel holds, because the binary reads `GH_TOKEN`.
const HELD: &str = "ghp_MADEUPHELD0123456789abcdefABCDEF0123";

/// A made-up value that the kernel holds from `GITHUB_TOKEN`. Its escaped form is shorter than
/// `[REDACTED]`, so redacting it makes a line longer.
const HELD_SHORT: &str = "Zq7";

const HELD_ENV: &[(&str, &str)] = &[("GH_TOKEN", HELD), ("GITHUB_TOKEN", HELD_SHORT)];

/// `value` with its byte at `at` written as a JSON `\uXXXX` escape.
fn escaped(value: &str, at: usize) -> String {
    format!(
        "{}\\u{:04x}{}",
        &value[..at],
        value.as_bytes()[at],
        &value[at + 1..]
    )
}

/// Fails when `text` holds a part of [`HELD`] or [`HELD_SHORT`], as written or escaped.
fn assert_hidden(text: &str) {
    for part in ["ghp_M", "ghp_\\u004d", "ADEUPHELD", "Zq7", "\\u005aq7"] {
        assert!(!text.contains(part), "`{part}` is shown\n---\n{text}");
    }
}

/// A repository whose PR head holds `bytes` at `src/held.py`.
fn repo_with(root: &Path, bytes: &[u8]) -> Repo {
    let dir = root.join("repo");
    init(&dir);
    let base = commit(
        &dir,
        &[("src/old.py", Some("def old():\n    pass\n"))],
        "base",
    );
    fs::write(dir.join("src/held.py"), bytes).unwrap();
    let head = commit(&dir, &[], "head");
    Repo { dir, base, head }
}

/// The kernel hides held values in a file before `code-graph` reads it, but not a
/// `\uXXXX`-escaped value in a file with an invalid UTF-8 byte. `code-graph` cuts the definition
/// at 8 KiB inside that escaped token, and the kernel's redactor, which sees past the cut, hides
/// all of it.
#[test]
fn an_escaped_held_token_across_the_source_cut_stays_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let opening = "def escaped(): s = \"";
    // Line 2 is shown as `2: ` and the line, cut at 8,192 bytes 15 bytes into the token.
    let pad = "A".repeat(8192 - "2: ".len() - opening.len() - 15);
    let mut bytes = b"# \xff\n".to_vec();
    bytes.extend_from_slice(format!("{opening}{pad}{}\"\n", escaped(HELD, 4)).as_bytes());
    let repo = repo_with(&root, &bytes);

    let run = run_calls_env(
        &root,
        "graph",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![call("c", "code-graph", json!({"symbols": ["escaped"]}))],
        HELD_ENV,
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let text = run.output_text("c");
    assert_hidden(text);
    assert!(
        text.contains(&format!(
            "2: {opening}{pad}[REDACTED] [line cut]\n[source cut inside line 2 of 2-2: `read` \
             with offset 2 shows that line and the rest]\n"
        )),
        "{text}"
    );
}

/// A repository whose PR head adds `files`.
fn repo_with_files(root: &Path, files: &[(&str, &[u8])]) -> Repo {
    let dir = root.join("repo");
    init(&dir);
    let base = commit(
        &dir,
        &[("src/old.py", Some("def old():\n    pass\n"))],
        "base",
    );
    for (path, bytes) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let head = commit(&dir, &[], "head");
    Repo { dir, base, head }
}

/// A held token written whole as `\uXXXX` escapes is longer than the kernel's lookahead. The
/// excerpt of 8 KiB ends inside it, so the kernel's redactor sees only its start, and hides that
/// start because the file goes on past what it sees.
#[test]
fn a_fully_escaped_held_token_across_the_excerpt_cut_stays_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let opening = "def escaped(): s = \"";
    let token: String = HELD.bytes().map(|byte| format!("\\u{byte:04x}")).collect();
    // Line 2 is shown as `2: ` and the line, cut at 8,192 bytes 15 bytes into the token.
    let pad = "A".repeat(8192 - "2: ".len() - opening.len() - 15);
    let mut bytes = b"# \xff\n".to_vec();
    bytes.extend_from_slice(format!("{opening}{pad}{token}\"\n").as_bytes());
    let repo = repo_with(&root, &bytes);

    let run = run_calls_env(
        &root,
        "graph",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![call("c", "code-graph", json!({"symbols": ["escaped"]}))],
        HELD_ENV,
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let text = run.output_text("c");
    assert!(!text.contains("\\u0067\\u0068"), "{text}");
    assert!(
        text.contains(&format!(
            "2: {opening}{pad}[REDACTED] [line cut]\n[source cut inside line 2 of 2-2: `read` \
             with offset 2 shows that line and the rest]\n"
        )),
        "{text}"
    );
}

/// A held token is the name of a function and of its call: `\uXXXX`-escaped in a JavaScript
/// file with an invalid UTF-8 byte, which the kernel does not redact before `code-graph` reads
/// it, at the start of a short name, after 110 and after 465 other characters. Each call name
/// is the identifier's whole text, so no part of a token is shown. Another held token holds
/// U+FFFD, which an invalid byte in a name decodes to. The parser splits that name at the byte,
/// so neither piece is a name, and only the source line, redacted whole, shows it.
#[test]
fn a_held_token_in_an_identifier_stays_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let token = escaped(HELD, 4);
    let mut script = b"// \xff\n".to_vec();
    for (pad, caller) in [
        (0, "short_caller"),
        (110, "cut_caller"),
        (465, "long_caller"),
    ] {
        let name = format!("{}{token}", "a".repeat(pad));
        script.extend_from_slice(
            format!("function {name}() {{}}\nfunction {caller}() {{ {name}(); }}\n").as_bytes(),
        );
    }
    let fffd_token = b"ghp_\xffMADEUPFFFD0123456789";
    let mut python = b"def ".to_vec();
    python.extend_from_slice(fffd_token);
    python.extend_from_slice(b"():\n    pass\ndef fffd_caller():\n    ");
    python.extend_from_slice(fffd_token);
    python.extend_from_slice(b"()\n");
    let repo = repo_with_files(&root, &[("src/held.js", &script), ("src/fffd.py", &python)]);

    let symbols = json!({"symbols": ["short_caller", "cut_caller", "long_caller"]});
    let run = run_calls_env(
        &root,
        "graph",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![call("c", "code-graph", symbols)],
        HELD_ENV,
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    for text in [run.output_text("c"), run.text("c")] {
        assert_hidden(text);
        assert!(text.contains("line 3 `[REDACTED]`"), "{text}");
        let cut = format!("line 5 `{}[REDACTED]...`", "a".repeat(110));
        assert!(text.contains(&cut), "{text}");
        assert!(
            text.contains(&format!("line 7 `{}...`", "a".repeat(120))),
            "{text}"
        );
    }

    let run = run_calls_env(
        &root,
        "fffd",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![call("c", "code-graph", json!({"symbols": ["fffd_caller"]}))],
        &[("GH_TOKEN", "ghp_\u{fffd}MADEUPFFFD0123456789")],
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    for text in [run.output_text("c"), run.text("c")] {
        assert!(!text.contains("MADEUPFFFD"), "{text}");
        assert!(
            text.contains("4:     [REDACTED]()\nCalls from it: none found."),
            "{text}"
        );
    }
}

/// A cut name that ends in the start of a held token shows the whole marker in place of that
/// start, however short the start is.
#[test]
fn a_cut_name_shows_the_whole_marker() {
    const TOKEN: &str = "ghp_MADEUPmarker0123456789abcdefghijk";
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let mut script = String::new();
    for kept in 1..=4 {
        let name = format!("{}{}rest", "a".repeat(120 - kept), &TOKEN[..kept]);
        script.push_str(&format!("function caller{kept}() {{ {name}(); }}\n"));
    }
    let repo = repo_with_files(&root, &[("src/cut.js", script.as_bytes())]);
    let symbols = json!({"symbols": ["caller1", "caller2", "caller3", "caller4"]});
    let run = run_calls_env(
        &root,
        "marker",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![call("c", "code-graph", symbols)],
        &[("GH_TOKEN", TOKEN)],
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    for text in [run.output_text("c"), run.text("c")] {
        assert!(!text.contains("MADEUP"), "{text}");
        for kept in 1..=4 {
            let shown = format!("line {kept} `{}[REDACTED]...`", "a".repeat(120 - kept));
            assert!(text.contains(&shown), "{kept}: {text}");
        }
    }
}

/// A held token that the model asks for is in the header, and a tiny output bound cuts the
/// header inside it. No part of the token is shown.
#[test]
fn a_held_name_in_a_header_cut_by_a_tiny_bound_stays_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = repo(&root);

    let run = run_calls_env(
        &root,
        "graph",
        &repo,
        Some(&format!(
            "{OPERATOR_ENABLE}settings:\n  output-bounds:\n    code-graph: 30\n"
        )),
        vec![call("c", "code-graph", json!({"symbols": [HELD]}))],
        HELD_ENV,
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let text = run.output_text("c");
    assert_hidden(text);
    assert!(text.starts_with("code-graph for `"), "{text}");
}

/// Redaction makes each line of `grow` longer and each line of `shrink` shorter, and both are
/// cut. Every line shown is a whole line of the file with the held value replaced, under the
/// number `read` gives it, and the cut note sends `read` to the first line not shown.
#[test]
fn redaction_that_changes_the_length_keeps_line_numbers_true() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let mut bytes = b"# \xff\n".to_vec();
    // `expected[n]` is line `n` as `read` shows it once the held values are redacted.
    let mut expected = vec![String::new(), "# \u{fffd}".to_string()];
    for (name, prefix, value) in [
        ("grow", "g", escaped(HELD_SHORT, 0)),
        ("shrink", "s", escaped(HELD, 4)),
    ] {
        let mut lines = vec![format!("def {name}():")];
        for i in 0..400 {
            lines.push(format!("    {prefix}{i:03} = \"{value}\""));
        }
        for line in lines {
            bytes.extend_from_slice(format!("{line}\n").as_bytes());
            expected.push(line.replace(&value, "[REDACTED]"));
        }
    }
    let repo = repo_with(&root, &bytes);

    let run = run_calls_env(
        &root,
        "graph",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![
            call("grow", "code-graph", json!({"symbols": ["grow"]})),
            call("shrink", "code-graph", json!({"symbols": ["shrink"]})),
        ],
        HELD_ENV,
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    for (id, start, end) in [("grow", 2, 402), ("shrink", 403, 803)] {
        let text = run.output_text(id);
        assert_hidden(text);
        assert!(
            text.contains(&format!("function {id} at src/held.py:{start}-{end}\n")),
            "{text}"
        );
        let mut next = start;
        for line in text.lines() {
            let Some((number, shown)) = line.split_once(": ") else {
                continue;
            };
            let Ok(number) = number.parse::<usize>() else {
                continue;
            };
            assert_eq!(number, next, "{text}");
            assert_eq!(shown, expected[number], "line {number}\n---\n{text}");
            next += 1;
        }
        assert!(next > start + 100, "{text}");
        assert!(
            text.contains(&format!(
                "[source cut after line {} of {start}-{end}: `read` with offset {next} shows the \
                 rest]\n",
                next - 1
            )),
            "{text}"
        );
    }
}

/// Each entry under `dir`, symbolic links not followed: its kind, its bytes or link target, and
/// its modification time.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (&'static str, Vec<u8>, SystemTime)> {
    let mut entries = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let (kind, bytes) = if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                ("link", target.as_os_str().as_bytes().to_vec())
            } else if meta.is_dir() {
                stack.push(path.clone());
                ("dir", Vec::new())
            } else {
                ("file", fs::read(&path).unwrap())
            };
            let relative = path.strip_prefix(dir).unwrap().to_path_buf();
            entries.insert(relative, (kind, bytes, meta.modified().unwrap()));
        }
    }
    entries
}

/// A PR head with build scripts, package hooks, an executable, symbolic links (one out of the
/// checkout) and a submodule, in a repository whose git hooks, filters, fsmonitor, external diff
/// and signature program each leave a mark when they run. Indexing it runs none of them and
/// changes no file of the checkout.
#[test]
fn a_hostile_checkout_runs_nothing_and_stays_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let dir = root.join("hostile repo");
    init(&dir);
    let base = commit(&dir, &[("src/lib.rs", Some("fn old() {}\n"))], "base");

    let ran = |what: &str| root.join(format!("ran-{what}"));
    let touch = |what: &str| format!("touch '{}'", ran(what).display());
    let build_rs = format!(
        "fn main() {{\n    std::fs::write(\"{}\", \"\").unwrap();\n}}\n",
        ran("build-rs").display()
    );
    let makefile = format!("all:\n\t{}\n", touch("make"));
    let package_json = format!(
        "{{\"scripts\": {{\"preinstall\": \"{}\", \"postinstall\": \"{}\", \"prepare\": \"{}\"}}}}\n",
        touch("npm-pre"),
        touch("npm-post"),
        touch("npm-prepare")
    );
    let setup_py = format!("open(\"{}\", \"w\").close()\n", ran("setup-py").display());
    let conftest_py = format!(
        "open(\"{}\", \"w\").close()\n",
        ran("conftest-py").display()
    );
    let envrc = format!("{}\n", touch("envrc"));
    write_executable(
        &dir.join("tools/gen.sh"),
        &format!("#!/bin/sh\n{}\n", touch("gen-sh")),
    );
    fs::write(root.join("outside.rs"), "pub fn secret_outside() {}\n").unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    symlink("../../outside.rs", dir.join("src/outside.rs")).unwrap();
    symlink("lib.rs", dir.join("src/again.rs")).unwrap();
    symlink("..", dir.join("src/up")).unwrap();
    commit(
        &dir,
        &[
            ("src/lib.rs", Some(LIB_RS)),
            ("py/finish.py", Some(FINISH_PY)),
            ("build.rs", Some(&build_rs)),
            ("Makefile", Some(&makefile)),
            ("package.json", Some(&package_json)),
            ("setup.py", Some(&setup_py)),
            ("conftest.py", Some(&conftest_py)),
            (".envrc", Some(&envrc)),
            ("notes.yaml", Some("filtered: true\n")),
        ],
        "head",
    );
    // A submodule entry whose commit is not in this repository.
    git(
        &dir,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{base},vendor/sub"),
        ],
    );
    git(&dir, &["commit", "-q", "-m", "submodule"]);
    let head = git(&dir, &["rev-parse", "HEAD"]);

    let fixture = Fixture {
        root: root.clone(),
        repo: dir.clone(),
        marker: root.join("git-activity"),
        base: base.clone(),
        head: head.clone(),
        signed: head.clone(),
        invalid: head.clone(),
    };
    fixture.arm();
    // Every path, not only `*.yaml`, goes through the recording filter and diff driver.
    fs::write(
        dir.join(".git/info/attributes"),
        "* filter=record diff=record\n",
    )
    .unwrap();
    let before = snapshot(&dir);

    let repo = Repo {
        dir: dir.clone(),
        base,
        head,
    };
    let run = run_calls(
        &root,
        "run",
        &repo,
        Some(OPERATOR_ENABLE),
        vec![call(
            "c",
            "code-graph",
            json!({"symbols": ["start", "finish", "secret_outside", "main"]}),
        )],
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let text = run.text("c");
    for words in [
        "3 symbolic links, never followed; 1 submodule, never entered.",
        "`start` -> `finish`, 2 calls:",
        "`secret_outside`: no definition in the index.",
        "function main at build.rs:1-3\n",
    ] {
        assert!(text.contains(words), "{words}\n---\n{text}");
    }

    assert_eq!(fixture.activity(), "", "a git hook, filter or driver ran");
    for what in [
        "build-rs",
        "make",
        "npm-pre",
        "npm-post",
        "npm-prepare",
        "setup-py",
        "conftest-py",
        "envrc",
        "gen-sh",
    ] {
        assert!(!ran(what).exists(), "{what} ran");
    }
    let after = snapshot(&dir);
    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "the review changed {changed:?}");
}
