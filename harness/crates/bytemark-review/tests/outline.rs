//! Runs the real `bytemark-review` binary with the opt-in `outline` tool (#204): off by default,
//! on when the operator layer enables it, inside its output bound, refused in repo config, and
//! numbering lines as `read` numbers them.

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use git_fixture::{commit, init};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

const FINAL_ANSWER: &str = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";

const OPERATOR_ENABLE: &str = "version: 1\nplugins:\n  tools:\n    enable: [outline]\n";

const LIB_RS: &str = "\
pub struct Counter {
    count: u32,
}

impl Counter {
    pub fn new() -> Self {
        Counter { count: 0 }
    }
}
";

struct Run {
    output: Output,
    events: Vec<Value>,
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

    fn loaded(&self, plugin: &str) -> bool {
        self.events
            .iter()
            .any(|e| e["event"] == "plugin_loaded" && e["plugin"] == plugin)
    }
}

struct Repo {
    dir: std::path::PathBuf,
    base: String,
    head: String,
}

fn repo(root: &Path, base_files: &[(&str, Option<&str>)]) -> Repo {
    let dir = root.join("repo");
    init(&dir);
    let base = commit(&dir, base_files, "base");
    let many: String = (1..=300)
        .map(|i| format!("fn function_{i:03}() {{}}\n"))
        .collect();
    let head = commit(
        &dir,
        &[
            ("src/lib.rs", Some(LIB_RS)),
            ("src/many.rs", Some(&many)),
            ("README.md", Some("# Title\n")),
        ],
        "head",
    );
    Repo { dir, base, head }
}

fn run(root: &Path, name: &str, repo: &Repo, operator_yaml: Option<&str>) -> Run {
    let calls = vec![
        json!({"id": "c-lib", "tool": "outline", "arguments": r#"{"path":"src/lib.rs"}"#}),
        json!({"id": "c-readme", "tool": "outline", "arguments": r#"{"path":"README.md"}"#}),
        json!({"id": "c-many", "tool": "outline", "arguments": r#"{"path":"src/many.rs"}"#}),
    ];
    run_calls(root, name, repo, operator_yaml, calls)
}

/// Runs a review whose model makes `calls` in one turn, then answers.
fn run_calls(
    root: &Path,
    name: &str,
    repo: &Repo,
    operator_yaml: Option<&str>,
    calls: Vec<Value>,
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
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(dir.join("out"))
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_path)
        .arg("--fake-events")
        .arg(&events_path)
        .arg("--repo")
        .arg(&repo.dir)
        .args(["--base", &repo.base, "--head", &repo.head]);
    if let Some(yaml) = operator_yaml {
        let operator = dir.join("operator.yaml");
        fs::write(&operator, yaml).unwrap();
        cmd.arg("--operator-config").arg(operator);
    }
    let output = cmd.output().unwrap();
    let events = fs::read_to_string(&events_path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    Run { output, events }
}

#[test]
fn outline_is_off_by_default_and_lists_symbols_once_the_operator_enables_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = repo(&root, &[("src/lib.rs", Some("fn old() {}\n"))]);

    // Default config: the tool is not loaded, so the model's call gets the kernel's error.
    let default = run(&root, "default", &repo, None);
    assert_eq!(
        default.output.status.code(),
        Some(0),
        "{}",
        default.stderr()
    );
    assert!(
        !default.loaded("outline"),
        "outline stays off by default until it runs in a process without credentials (#209)"
    );
    let off = default.result("c-lib");
    assert_eq!(off["status"], "error");
    assert_eq!(
        off["result"],
        "no tool named `outline` is available in this review"
    );

    // Operator opt-in: symbols with kinds, names and line ranges from the PR head tree.
    let enabled = run(&root, "enabled", &repo, Some(OPERATOR_ENABLE));
    assert_eq!(
        enabled.output.status.code(),
        Some(0),
        "{}",
        enabled.stderr()
    );
    assert!(enabled.loaded("outline"));
    let lib = enabled.result("c-lib");
    assert_eq!(lib["status"], "ok", "{lib}");
    assert_eq!(
        lib["result"],
        "src/lib.rs (Rust): 3 symbols\n1-3 struct Counter\n5-9 impl Counter\n  6-8 method new"
    );
    let readme = enabled.result("c-readme");
    assert_eq!(readme["status"], "error");
    assert!(
        readme["result"]
            .as_str()
            .unwrap()
            .starts_with("`outline` does not support the file type of `README.md`."),
        "{readme}"
    );
    // 300 symbols fit the default 50 KiB bound. The event shows only the first 4 KiB of text
    // (the run event text limit), so check the kernel's cut count, not the line count.
    let many = enabled.result("c-many");
    assert_eq!(many["status"], "ok");
    assert_eq!(many["bytes_cut"], 0);
    assert!(
        many["result"]
            .as_str()
            .unwrap()
            .starts_with("src/many.rs (Rust): 300 symbols\n1-1 function function_001\n")
    );

    // A lower output bound: the tool cuts at a whole line with its own trailer, so the kernel
    // cuts nothing.
    let bounded = run(
        &root,
        "bounded",
        &repo,
        Some(&format!(
            "{OPERATOR_ENABLE}settings:\n  output-bounds:\n    outline: 400\n"
        )),
    );
    assert_eq!(
        bounded.output.status.code(),
        Some(0),
        "{}",
        bounded.stderr()
    );
    let cut = bounded.result("c-many");
    assert_eq!(cut["status"], "ok");
    assert_eq!(cut["bytes_cut"], 0, "{cut}");
    let text = cut["result"].as_str().unwrap();
    assert!(text.len() <= 400, "{}", text.len());
    assert!(text.starts_with("src/many.rs (Rust): 300 symbols\n1-1 function function_001\n"));
    assert!(text.ends_with(" to see them.]"), "{text}");
}

#[test]
fn repo_config_cannot_enable_outline() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = repo(
        &root,
        &[(
            "review.yaml",
            Some("version: 1\nplugins:\n  tools:\n    enable: [outline]\n"),
        )],
    );
    let answer = root.join("answer.md");
    fs::write(&answer, FINAL_ANSWER).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(root.join("out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--repo")
        .arg(&repo.dir)
        .args(["--base", &repo.base, "--head", &repo.head])
        .args(["--repo-config", "review.yaml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("plugins.tools.enable[0]"), "{stderr}");
    assert!(stderr.contains("only the operator layer"), "{stderr}");
}

/// `outline` counts lines with tree-sitter and `read` with `str::lines`. A model passes the start
/// line from `outline` to `read` as `offset`, so the line `read` returns there must hold the
/// symbol, in a CRLF file and in files with no final newline.
#[test]
fn read_at_a_start_line_from_outline_shows_the_symbol() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let files = [
        (
            "src/crlf.rs",
            "//! Doc.\r\n\r\npub struct Point;\r\n\r\nimpl Point {\r\n    pub fn new() -> Self {\r\n        \
             Point\r\n    }\r\n}\r\n\r\nmod tests {\r\n    fn check() {}\r\n}\r\n",
        ),
        (
            "src/no_final_newline.py",
            "class Shape:\n    def area(self):\n        return 0\n\ndef helper():\n    pass",
        ),
        (
            "src/crlf_no_final_newline.js",
            "class A {\r\n  m() {}\r\n}\r\n\r\nfunction f() {}",
        ),
    ];
    let dir = root.join("repo");
    init(&dir);
    let base = commit(&dir, &[("README.md", Some("# Title\n"))], "base");
    let head = commit(&dir, &files.map(|(path, text)| (path, Some(text))), "head");
    let repo = Repo { dir, base, head };

    let outline_calls = files
        .iter()
        .enumerate()
        .map(|(i, (path, _))| {
            let arguments = json!({ "path": path }).to_string();
            json!({"id": format!("o{i}"), "tool": "outline", "arguments": arguments})
        })
        .collect();
    let outlined = run_calls(
        &root,
        "outline",
        &repo,
        Some(OPERATOR_ENABLE),
        outline_calls,
    );
    assert_eq!(
        outlined.output.status.code(),
        Some(0),
        "{}",
        outlined.stderr()
    );

    // Each symbol line is `<indent><start>-<end> <kind> <name>`.
    let mut read_calls = Vec::new();
    let mut expected = Vec::new();
    for (i, (path, _)) in files.iter().enumerate() {
        let result = outlined.result(&format!("o{i}"));
        assert_eq!(result["status"], "ok", "{result}");
        for line in result["result"].as_str().unwrap().lines().skip(1) {
            let mut fields = line.trim_start().splitn(3, ' ');
            let range = fields.next().unwrap();
            let name = fields.nth(1).unwrap().to_string();
            let start: usize = range.split('-').next().unwrap().parse().unwrap();
            let id = format!("r{}", read_calls.len());
            let arguments = json!({ "path": path, "offset": start, "limit": 1 }).to_string();
            read_calls.push(json!({"id": id, "tool": "read", "arguments": arguments}));
            expected.push((id, *path, start, name));
        }
    }
    let names: Vec<&str> = expected
        .iter()
        .map(|(_, _, _, name)| name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "Point", "Point", "new", "tests", "check", "Shape", "area", "helper", "A", "m", "f"
        ]
    );

    let read = run_calls(&root, "read", &repo, Some(OPERATOR_ENABLE), read_calls);
    assert_eq!(read.output.status.code(), Some(0), "{}", read.stderr());
    for (id, path, start, name) in &expected {
        let result = read.result(id);
        assert_eq!(result["status"], "ok", "{result}");
        let first = result["result"].as_str().unwrap().lines().next().unwrap();
        assert!(
            first.starts_with(&format!("{start}: ")) && first.contains(name.as_str()),
            "{path}: line {start} should hold `{name}`, but `read` returned {first:?}"
        );
    }
}
