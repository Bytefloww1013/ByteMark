//! End-to-end checks for the read-only file tools (`read`, `grep`, `find`, `jq`), kernel output
//! bounds, operator `grants.output-bounds`, and FF-0003-6 under tree listings.

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use git_fixture::{Fixture, commit, init};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

const FINAL_ANSWER: &str = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";

struct Run {
    output: Output,
    events: Vec<Value>,
}

impl Run {
    fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn tool_results(&self) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|e| e["event"] == "tool_result")
            .collect()
    }
}

struct RepoRef<'a> {
    dir: &'a std::path::Path,
    base: &'a str,
    head: &'a str,
}

fn run_script(
    root: &std::path::Path,
    name: &str,
    repo: RepoRef<'_>,
    script: &Value,
    operator_yaml: Option<&str>,
    repo_config_path: Option<&str>,
) -> Run {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let script_path = dir.join("script.json");
    fs::write(&script_path, script.to_string()).unwrap();
    let out = dir.join("out");
    let events_path = dir.join("events.jsonl");

    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_path)
        .arg("--fake-events")
        .arg(&events_path)
        .arg("--repo")
        .arg(repo.dir)
        .args(["--base", repo.base, "--head", repo.head]);
    if let Some(yaml) = operator_yaml {
        let op = dir.join("operator.yaml");
        fs::write(&op, yaml).unwrap();
        cmd.arg("--operator-config").arg(op);
    }
    if let Some(rc) = repo_config_path {
        cmd.args(["--repo-config", rc]);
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
fn scripted_review_calls_read_grep_find_and_jq_on_head_tree_with_bounds_and_grants() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);

    let base = commit(
        &repo_dir,
        &[
            ("src/existing.rs", Some("fn old_name() {}\n")),
            ("data/config.json", Some(r#"{"version":1,"items":["a"]}"#)),
        ],
        "base",
    );

    // Big file (~20 KiB) exceeds the 16 KiB default kernel output bound.
    let big_file = (1..=350)
        .map(|i| format!("line-{i:03}: {}", "x".repeat(55)))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(big_file.len() > 20_000);

    let _ = commit(
        &repo_dir,
        &[
            ("src/existing.rs", Some("fn updated_name() {}\n")),
            (
                "src/only_in_head.rs",
                Some("pub fn head_needle() -> u32 {\n    42\n}\n"),
            ),
            (
                "data/config.json",
                Some(r#"{"version":2,"items":["alpha","beta","gamma"]}"#),
            ),
            ("data/large.txt", Some(&big_file)),
        ],
        "head changes",
    );
    // Add a binary file and a symlink in HEAD.
    fs::write(repo_dir.join("data/bin.dat"), b"PNG\0\x01\x02head_needle").unwrap();
    std::os::unix::fs::symlink("src/only_in_head.rs", repo_dir.join("src/link.rs")).unwrap();
    let head = commit(&repo_dir, &[], "binary and symlink");

    // Dirty uncommitted edits on disk must NEVER be visible to any tool.
    fs::write(
        repo_dir.join("src/only_in_head.rs"),
        "pub fn DIRTY_DISK_SECRET() {}\n",
    )
    .unwrap();
    fs::write(
        repo_dir.join("src/untracked.rs"),
        "pub fn head_needle() {}\n",
    )
    .unwrap();

    // 1. All four tools inspect the PR head tree, never disk, and default bound truncates large.txt.
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-read", "tool": "read", "arguments": r#"{"path":"src/only_in_head.rs","offset":1,"limit":10}"#},
                    {"id": "c-read-link", "tool": "read", "arguments": r#"{"path":"src/link.rs"}"#},
                    {"id": "c-read-bin", "tool": "read", "arguments": r#"{"path":"data/bin.dat"}"#},
                    {"id": "c-grep", "tool": "grep", "arguments": r#"{"pattern":"head_needle"}"#},
                    {"id": "c-find", "tool": "find", "arguments": r#"{"pattern":"*.rs"}"#},
                    {"id": "c-jq", "tool": "jq", "arguments": r#"{"path":"data/config.json","filter":".items[]"}"#},
                    {"id": "c-big", "tool": "read", "arguments": r#"{"path":"data/large.txt","offset":1,"limit":400}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });

    let main_repo = RepoRef {
        dir: &repo_dir,
        base: &base,
        head: &head,
    };

    let run = run_script(
        &root,
        "default",
        RepoRef {
            dir: main_repo.dir,
            base: main_repo.base,
            head: main_repo.head,
        },
        &script,
        None,
        None,
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let results = run.tool_results();
    assert_eq!(results.len(), 7, "{results:?}");

    let by_call = |id: &str| -> &Value {
        results
            .iter()
            .copied()
            .find(|e| e["call"] == id)
            .unwrap_or_else(|| panic!("missing call {id}"))
    };

    // read sees HEAD file, never dirty disk content.
    let r_read = by_call("c-read");
    assert_eq!(r_read["status"], "ok");
    assert_eq!(r_read["bytes_cut"], 0);
    let read_text = r_read["result"].as_str().unwrap();
    assert!(read_text.contains("1: pub fn head_needle()"), "{read_text}");
    assert!(!read_text.contains("DIRTY_DISK_SECRET"), "{read_text}");

    // read rejects symlinks.
    let r_link = by_call("c-read-link");
    assert_eq!(r_link["status"], "error");
    assert!(
        r_link["result"].as_str().unwrap().contains("symbolic link"),
        "{r_link}"
    );

    // read returns binary note.
    let r_bin = by_call("c-read-bin");
    assert_eq!(r_bin["status"], "ok");
    assert!(
        r_bin["result"].as_str().unwrap().contains("binary file"),
        "{r_bin}"
    );

    // grep matches only HEAD regular text files (skips binary, symlink, and untracked disk file).
    let r_grep = by_call("c-grep");
    assert_eq!(r_grep["status"], "ok");
    assert_eq!(
        r_grep["result"].as_str().unwrap(),
        "src/only_in_head.rs:1: pub fn head_needle() -> u32 {"
    );

    // find finds HEAD files and marks symlinks without following them.
    let r_find = by_call("c-find");
    assert_eq!(r_find["status"], "ok");
    assert_eq!(
        r_find["result"].as_str().unwrap(),
        "src/existing.rs\nsrc/link.rs [symlink]\nsrc/only_in_head.rs"
    );

    // jq queries the HEAD JSON file cleanly.
    let r_jq = by_call("c-jq");
    assert_eq!(r_jq["status"], "ok");
    assert_eq!(
        r_jq["result"].as_str().unwrap(),
        "\"alpha\"\n\"beta\"\n\"gamma\""
    );

    // Default 16 KiB bound cuts large.txt and records bytes > 16384 and bytes_cut > 0.
    let r_big = by_call("c-big");
    assert_eq!(r_big["status"], "ok");
    let big_bytes = r_big["bytes"].as_u64().unwrap();
    let big_cut = r_big["bytes_cut"].as_u64().unwrap();
    assert!(big_bytes > 16_384, "{r_big}");
    assert_eq!(big_cut, big_bytes - 16_384, "{r_big}");

    // 2. Lowered bound (200 bytes) proves the truncation note names the tool and bound.
    let small_bound_script = json!({
        "turns": [
            {"tool_calls": [{"id": "c-small", "tool": "read", "arguments": r#"{"path":"data/large.txt","offset":1,"limit":50}"#}]},
            {"text": FINAL_ANSWER}
        ]
    });
    let lowered = run_script(
        &root,
        "lowered-bound",
        RepoRef {
            dir: main_repo.dir,
            base: main_repo.base,
            head: main_repo.head,
        },
        &small_bound_script,
        Some("version: 1\nsettings:\n  output-bounds:\n    read: 200\n"),
        None,
    );
    assert_eq!(lowered.code(), Some(0), "{}", lowered.stderr());
    let r_small = lowered.tool_results()[0];
    assert_eq!(r_small["status"], "ok");
    let small_cut = r_small["bytes_cut"].as_u64().unwrap();
    assert!(small_cut > 0, "{r_small}");
    let small_text = r_small["result"].as_str().unwrap();
    assert!(
        small_text.contains(&format!(
            "[output truncated for `read` at the 200-byte bound; {small_cut} bytes omitted]"
        )),
        "{small_text}"
    );

    // 3. Operator `grants.output-bounds` raises the bound to 32768 so large.txt is NOT cut,
    //    and logs the grant warning naming both the relaxed rule and its trade-off.
    let big_only_script = json!({
        "turns": [
            {"tool_calls": [{"id": "c-big", "tool": "read", "arguments": r#"{"path":"data/large.txt","offset":1,"limit":400}"#}]},
            {"text": FINAL_ANSWER}
        ]
    });
    let granted = run_script(
        &root,
        "granted-bound",
        main_repo,
        &big_only_script,
        Some("version: 1\ngrants:\n  output-bounds:\n    read: 32768\n"),
        None,
    );
    assert_eq!(granted.code(), Some(0), "{}", granted.stderr());
    assert_eq!(
        granted.events[0]["grants"],
        json!(["grants.output-bounds.read"])
    );
    let r_granted = granted.tool_results()[0];
    assert_eq!(r_granted["status"], "ok");
    assert!(r_granted["bytes"].as_u64().unwrap() > 16_384);
    assert_eq!(r_granted["bytes_cut"], 0, "{r_granted}");
    let stderr = granted.stderr();
    assert!(
        stderr.contains(
            "bytemark-review: warning: grants.output-bounds.read raises the output bound of `read` from 16384 to 32768 bytes; larger tool outputs use more model context and token budget; set by "
        ),
        "{stderr}"
    );

    // 4. Repo config trying to raise an output bound fails to load with exit 2.
    let repo_raise_dir = root.join("repo-raise");
    init(&repo_raise_dir);
    let raise_sha = commit(
        &repo_raise_dir,
        &[(
            "review.yaml",
            Some("version: 1\nsettings:\n  output-bounds:\n    read: 32768\n"),
        )],
        "raise output bound",
    );
    let raised = run_script(
        &root,
        "repo-raise-run",
        RepoRef {
            dir: &repo_raise_dir,
            base: &raise_sha,
            head: &raise_sha,
        },
        &big_only_script,
        None,
        Some("review.yaml"),
    );
    assert_eq!(raised.code(), Some(2), "{}", raised.stderr());
    assert!(
        raised.stderr().contains("settings.output-bounds.read"),
        "{}",
        raised.stderr()
    );
    assert!(
        raised
            .stderr()
            .contains("only an operator `grants.output-bounds` entry raises it"),
        "{}",
        raised.stderr()
    );
}

#[test]
fn file_tools_run_no_repository_code_on_armed_repo() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    fixture.arm();

    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c1", "tool": "find", "arguments": r#"{"pattern":"*"}"#},
                    {"id": "c2", "tool": "grep", "arguments": r#"{"pattern":"version"}"#},
                    {"id": "c3", "tool": "read", "arguments": r#"{"path":"review.yaml"}"#},
                    {"id": "c4", "tool": "jq", "arguments": r#"{"path":"review.yaml","filter":"."}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let root: PathBuf = fixture.root.clone();
    let run = run_script(
        &root,
        "armed-tools",
        RepoRef {
            dir: &fixture.repo,
            base: "main",
            head: &fixture.head,
        },
        &script,
        None,
        Some("review.yaml"),
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert_eq!(
        fixture.activity(),
        "",
        "a repository hook, filter driver, or fsmonitor trap ran during file tool execution"
    );
}

#[test]
fn end_to_end_bounds_unknown_tool_and_jq_limits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let sha = commit(
        &repo_dir,
        &[("data/config.json", Some(r#"{"name":"demo"}"#))],
        "seed",
    );

    let huge_tool = "q".repeat(20_000);
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "unknown", "tool": huge_tool, "arguments": "{}"},
                    {"id": "cap", "tool": "jq", "arguments": r#"{"path":"data/config.json","filter":"1, error(\"second\")","max_outputs":1}"#},
                    {"id": "long", "tool": "jq", "arguments": r#"{"path":"data/config.json","filter":"\"a\" * 1100000","max_outputs":1}"#},
                    {"id": "runaway-arr", "tool": "jq", "arguments": r#"{"path":"data/config.json","filter":"[range(10000000)] | length"}"#},
                    {"id": "runaway-reduce", "tool": "jq", "arguments": r#"{"path":"data/config.json","filter":"reduce range(10000000) as $i (0; . + $i)"}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let run = run_script(
        &root,
        "limits-regression",
        RepoRef {
            dir: &repo_dir,
            base: &sha,
            head: &sha,
        },
        &script,
        Some("version: 1\ngrants:\n  output-bounds:\n    jq: 2000000\n"),
        None,
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let results = run.tool_results();
    assert_eq!(results.len(), 5, "{results:?}");

    let by_call = |id: &str| -> &Value {
        results
            .iter()
            .copied()
            .find(|e| e["call"] == id)
            .unwrap_or_else(|| panic!("missing call {id}"))
    };

    let r_unknown = by_call("unknown");
    assert_eq!(r_unknown["status"], "error");
    assert!(r_unknown["bytes_cut"].as_u64().unwrap() > 0, "{r_unknown}");

    let r_cap = by_call("cap");
    assert_eq!(r_cap["status"], "ok", "{r_cap}");
    assert_eq!(r_cap["bytes_cut"], 0);
    assert_eq!(
        r_cap["result"].as_str().unwrap(),
        "1\n[max_outputs limit of 1 reached]"
    );

    let r_long = by_call("long");
    assert_eq!(r_long["status"], "error", "{r_long}");
    assert!(
        r_long["result"]
            .as_str()
            .unwrap()
            .contains("plugin collection cap"),
        "{r_long}"
    );

    let r_runaway_arr = by_call("runaway-arr");
    assert_eq!(r_runaway_arr["status"], "error", "{r_runaway_arr}");
    assert!(
        r_runaway_arr["result"]
            .as_str()
            .unwrap()
            .contains("collection limit"),
        "{r_runaway_arr}"
    );

    let r_runaway_reduce = by_call("runaway-reduce");
    assert_eq!(r_runaway_reduce["status"], "error", "{r_runaway_reduce}");
    assert!(
        r_runaway_reduce["result"]
            .as_str()
            .unwrap()
            .contains("evaluation limit"),
        "{r_runaway_reduce}"
    );
}
