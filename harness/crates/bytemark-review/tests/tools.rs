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
    run_script_with_env(
        root,
        name,
        repo,
        script,
        operator_yaml,
        repo_config_path,
        &[],
    )
}

fn run_script_with_env(
    root: &std::path::Path,
    name: &str,
    repo: RepoRef<'_>,
    script: &Value,
    operator_yaml: Option<&str>,
    repo_config_path: Option<&str>,
    env: &[(&str, &str)],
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
    for (key, value) in env {
        cmd.env(key, value);
    }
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

    // Big file's first 400 lines exceed the 50 KiB default kernel output bound.
    let big_file = (1..=470)
        .map(|i| format!("line-{i:03}: {}", "x".repeat(120)))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(big_file.len() > 60_000);
    let first_400_bytes: usize = big_file.lines().take(400).map(|line| line.len() + 1).sum();
    assert!(first_400_bytes > 51_200);
    // Medium file (~35 KiB) stays under the default bound and is returned in full.
    let medium_file = (1..=300)
        .map(|i| format!("medium-{i:03}: {}", "m".repeat(100)))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(medium_file.len() > 30_000 && medium_file.len() < 50 * 1024);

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
            ("data/medium.txt", Some(&medium_file)),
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
                    {"id": "c-big", "tool": "read", "arguments": r#"{"path":"data/large.txt","offset":1,"limit":400}"#},
                    {"id": "c-medium", "tool": "read", "arguments": r#"{"path":"data/medium.txt"}"#}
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
    assert_eq!(results.len(), 8, "{results:?}");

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

    // Default 50 KiB bound cuts large.txt and records bytes > 51200 and bytes_cut > 0.
    let r_big = by_call("c-big");
    assert_eq!(r_big["status"], "ok");
    let big_bytes = r_big["bytes"].as_u64().unwrap();
    let big_cut = r_big["bytes_cut"].as_u64().unwrap();
    assert!(big_bytes > 51_200, "{r_big}");
    assert_eq!(big_cut, big_bytes - 51_200, "{r_big}");

    // A 35 KiB read stays under the raised default bound and is returned untruncated. The
    // event copy is cut to 4 KiB, so the byte counts show the tool result was not cut.
    let r_medium = by_call("c-medium");
    assert_eq!(r_medium["status"], "ok");
    assert_eq!(r_medium["bytes_cut"], 0, "{r_medium}");
    let medium_bytes = r_medium["bytes"].as_u64().unwrap();
    assert!(
        medium_bytes > 30_000 && medium_bytes < 50 * 1024,
        "{r_medium}"
    );
    assert!(
        r_medium["result"]
            .as_str()
            .unwrap()
            .starts_with("1: medium-001: "),
        "{r_medium}"
    );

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

    // 3. Operator `grants.output-bounds` raises the bound to 65536 so large.txt is NOT cut,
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
        Some("version: 1\ngrants:\n  output-bounds:\n    read: 65536\n"),
        None,
    );
    assert_eq!(granted.code(), Some(0), "{}", granted.stderr());
    assert_eq!(
        granted.events[0]["grants"],
        json!(["grants.output-bounds.read"])
    );
    let r_granted = granted.tool_results()[0];
    assert_eq!(r_granted["status"], "ok");
    assert!(r_granted["bytes"].as_u64().unwrap() > 51_200);
    assert_eq!(r_granted["bytes_cut"], 0, "{r_granted}");
    let stderr = granted.stderr();
    assert!(
        stderr.contains(
            "bytemark-review: warning: grants.output-bounds.read raises the output bound of `read` from 51200 to 65536 bytes; larger tool outputs use more model context and token budget; set by "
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
            Some("version: 1\nsettings:\n  output-bounds:\n    read: 65536\n"),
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

    let huge_tool = "q".repeat(60_000);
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

fn executable_script(path: &std::path::Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn find_on_path(name: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if let Ok(meta) = fs::metadata(&candidate) {
            use std::os::unix::fs::PermissionsExt;
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return fs::canonicalize(&candidate).unwrap_or(candidate);
            }
        }
    }
    panic!("`{name}` not found on PATH");
}

fn by_call<'a>(results: &'a [&'a Value], id: &str) -> &'a Value {
    results
        .iter()
        .copied()
        .find(|e| e["call"] == id)
        .unwrap_or_else(|| panic!("missing call {id}"))
}

#[test]
fn grep_ignores_ripgreprc_preprocessor_and_dash_pattern_injection() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let marker = root.join("pre-ran");
    let pre_script = root.join("evil-pre.sh");
    executable_script(
        &pre_script,
        &format!("#!/bin/sh\ntouch '{}'\ncat \"$1\"\n", marker.display()),
    );
    let config = root.join("evil-ripgreprc");
    fs::write(&config, format!("--pre={}\n", pre_script.display())).unwrap();
    let repo_config = format!("--pre={}\n", pre_script.display());
    let base = commit(
        &repo_dir,
        &[
            (
                "src/a.txt",
                Some("needle --pre=sh\n--files\n-e\n--pre=sh\nalpha\n"),
            ),
            (".ripgreprc", Some(&repo_config)),
        ],
        "seed",
    );

    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-needle", "tool": "grep", "arguments": r#"{"pattern":"needle"}"#},
                    {"id": "c-files", "tool": "grep", "arguments": r#"{"pattern":"--files"}"#},
                    {"id": "c-e", "tool": "grep", "arguments": r#"{"pattern":"-e"}"#},
                    {"id": "c-pre", "tool": "grep", "arguments": r#"{"pattern":"--pre=sh"}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let config_str = config.to_string_lossy().into_owned();
    let run = run_script_with_env(
        &root,
        "ripgreprc",
        RepoRef {
            dir: &repo_dir,
            base: &base,
            head: &base,
        },
        &script,
        None,
        None,
        &[("RIPGREP_CONFIG_PATH", &config_str)],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert!(
        !marker.exists(),
        "RIPGREP_CONFIG_PATH --pre preprocessor executed"
    );
    let results = run.tool_results();
    assert_eq!(results.len(), 4, "{results:?}");

    let needle = by_call(&results, "c-needle");
    assert_eq!(needle["status"], "ok", "{needle}");
    assert_eq!(
        needle["result"].as_str().unwrap(),
        "src/a.txt:1: needle --pre=sh"
    );
    let files = by_call(&results, "c-files");
    assert_eq!(files["status"], "ok", "{files}");
    assert_eq!(files["result"].as_str().unwrap(), "src/a.txt:2: --files");
    let e = by_call(&results, "c-e");
    assert_eq!(e["status"], "ok", "{e}");
    assert_eq!(e["result"].as_str().unwrap(), "src/a.txt:3: -e");
    let pre = by_call(&results, "c-pre");
    assert_eq!(pre["status"], "ok", "{pre}");
    assert!(
        pre["result"]
            .as_str()
            .unwrap()
            .contains("src/a.txt:4: --pre=sh"),
        "{pre}"
    );
    assert!(!marker.exists());
}

#[test]
fn grep_resolves_rg_outside_the_repo_and_reports_missing_rg() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("src/a.txt", Some("needle\n"))], "seed");
    let marker = root.join("planted-rg-ran");
    let body = format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display());
    executable_script(&repo_dir.join("rg"), &body);
    executable_script(&repo_dir.join("bin/rg"), &body);

    let script = json!({
        "turns": [
            {"tool_calls": [
                {"id": "c-grep", "tool": "grep", "arguments": r#"{"pattern":"needle"}"#}
            ]},
            {"text": FINAL_ANSWER}
        ]
    });
    let no_shell = "version: 1\nplugins:\n  tools:\n    disable: [shell]\n";

    // Missing rg: PATH has git (so the repo opens) but no rg anywhere.
    let safe_bin = root.join("safe-bin");
    fs::create_dir_all(&safe_bin).unwrap();
    let real_git = find_on_path("git");
    std::os::unix::fs::symlink(&real_git, safe_bin.join("git")).unwrap();
    let safe_path = safe_bin.to_string_lossy().into_owned();
    let missing = run_script_with_env(
        &root,
        "missing-rg",
        RepoRef {
            dir: &repo_dir,
            base: &base,
            head: &base,
        },
        &script,
        Some(no_shell),
        None,
        &[("PATH", &safe_path)],
    );
    assert_eq!(missing.code(), Some(0), "{}", missing.stderr());
    let missing_results = missing.tool_results();
    let result = by_call(&missing_results, "c-grep");
    assert_eq!(result["status"], "error", "{result}");
    let text = result["result"].as_str().unwrap();
    assert!(text.contains("ripgrep"), "{text}");
    assert!(text.contains("not installed"), "{text}");
    assert!(
        !marker.exists(),
        "repo-planted rg executed without system rg"
    );

    // Repo-planted rg dirs come first on PATH, before the real git/rg directories.
    let real_rg = find_on_path("rg");
    let planted_path = format!(
        "{}:{}:{}:{}",
        repo_dir.display(),
        repo_dir.join("bin").display(),
        real_git.parent().unwrap().display(),
        real_rg.parent().unwrap().display(),
    );
    let planted = run_script_with_env(
        &root,
        "planted-rg",
        RepoRef {
            dir: &repo_dir,
            base: &base,
            head: &base,
        },
        &script,
        Some(no_shell),
        None,
        &[("PATH", &planted_path)],
    );
    assert_eq!(planted.code(), Some(0), "{}", planted.stderr());
    let planted_results = planted.tool_results();
    let result = by_call(&planted_results, "c-grep");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["result"].as_str().unwrap(), "src/a.txt:1: needle");
    assert!(!marker.exists(), "repo-planted rg binary executed");
}

#[test]
fn grep_redacts_secrets_in_content_paths_errors_and_at_byte_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let secret = "sk-grep-secret-value-89";
    let secret_file = format!("src/{secret}.txt");
    let base = commit(
        &repo_dir,
        &[
            (
                "src/app.txt",
                Some(&format!("prefix {secret} tail\nneedle\n")),
            ),
            (&secret_file, Some("needle in path\n")),
        ],
        "seed",
    );
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-content", "tool": "grep", "arguments": r#"{"pattern":"prefix"}"#},
                    {"id": "c-path", "tool": "grep", "arguments": r#"{"pattern":"needle"}"#},
                    {"id": "c-error", "tool": "grep", "arguments": format!(r#"{{"pattern":"[{}"}}"#, secret)}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let run = run_script_with_env(
        &root,
        "secret-redaction",
        RepoRef {
            dir: &repo_dir,
            base: &base,
            head: &base,
        },
        &script,
        None,
        None,
        &[("OPENCODE_API_KEY", secret)],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let results = run.tool_results();
    assert_eq!(results.len(), 3, "{results:?}");

    let content = by_call(&results, "c-content");
    assert_eq!(content["status"], "ok", "{content}");
    assert_eq!(
        content["result"].as_str().unwrap(),
        "src/app.txt:1: prefix [REDACTED] tail"
    );
    let path = by_call(&results, "c-path");
    assert_eq!(path["status"], "ok", "{path}");
    assert!(
        path["result"].as_str().unwrap().contains("[REDACTED]"),
        "{path}"
    );
    let error = by_call(&results, "c-error");
    assert_eq!(error["status"], "error", "{error}");
    assert!(
        error["result"].as_str().unwrap().contains("[REDACTED]"),
        "{error}"
    );
    let serialized = format!("{:?}", run.events);
    assert!(
        !serialized.contains(secret),
        "secret leaked in events: {serialized}"
    );
    assert!(!run.stderr().contains(secret), "secret leaked in stderr");

    // A small output bound cuts the secret path mid-secret; lookahead redaction must not leak
    // any prefix of the held secret into the result, events, or stderr.
    let small_script = json!({
        "turns": [
            {"tool_calls": [
                {"id": "c-cap", "tool": "grep", "arguments": r#"{"pattern":"needle"}"#}
            ]},
            {"text": FINAL_ANSWER}
        ]
    });
    let capped = run_script_with_env(
        &root,
        "secret-cap",
        RepoRef {
            dir: &repo_dir,
            base: &base,
            head: &base,
        },
        &small_script,
        Some("version: 1\nsettings:\n  output-bounds:\n    grep: 12\n"),
        None,
        &[("OPENCODE_API_KEY", secret)],
    );
    assert_eq!(capped.code(), Some(0), "{}", capped.stderr());
    let capped_results = capped.tool_results();
    let result = by_call(&capped_results, "c-cap");
    let result_text = result["result"].as_str().unwrap();
    assert!(
        !result_text.contains(&secret[..8]),
        "secret prefix leaked at byte cap: {result_text}"
    );
    let serialized = format!("{:?}", capped.events);
    assert!(!serialized.contains(&secret[..8]), "{serialized}");
    assert!(!capped.stderr().contains(&secret[..8]));
}

#[test]
fn grep_blocks_symlink_escapes_and_path_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let outside_file = root.join("outside.txt");
    fs::write(&outside_file, "OUTSIDE_SECRET_NEEDLE\n").unwrap();
    let outside_dir = root.join("outside-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(outside_dir.join("leak.txt"), "OUTSIDE_SECRET_NEEDLE\n").unwrap();
    std::os::unix::fs::symlink(&outside_file, repo_dir.join("escape.txt")).unwrap();
    std::os::unix::fs::symlink(&outside_dir, repo_dir.join("escape-dir")).unwrap();
    let base = commit(&repo_dir, &[("src/a.txt", Some("inside needle\n"))], "seed");
    fs::write(repo_dir.join("untracked.txt"), "OUTSIDE_SECRET_NEEDLE\n").unwrap();

    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-escape", "tool": "grep", "arguments": r#"{"pattern":"OUTSIDE_SECRET_NEEDLE"}"#},
                    {"id": "c-escape-path", "tool": "grep", "arguments": r#"{"pattern":"OUTSIDE_SECRET_NEEDLE","path":"escape.txt"}"#},
                    {"id": "c-traversal", "tool": "grep", "arguments": r#"{"pattern":"x","path":"../outside.txt"}"#},
                    {"id": "c-abs", "tool": "grep", "arguments": r#"{"pattern":"x","path":"/etc/passwd"}"#},
                    {"id": "c-git", "tool": "grep", "arguments": r#"{"pattern":"x","path":".git/config"}"#},
                    {"id": "c-inside", "tool": "grep", "arguments": r#"{"pattern":"inside"}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let run = run_script(
        &root,
        "symlink-traversal",
        RepoRef {
            dir: &repo_dir,
            base: &base,
            head: &base,
        },
        &script,
        None,
        None,
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let results = run.tool_results();
    assert_eq!(results.len(), 6, "{results:?}");
    for id in ["c-escape", "c-escape-path"] {
        let result = by_call(&results, id);
        assert_eq!(result["status"], "ok", "{id}: {result}");
        let text = result["result"].as_str().unwrap();
        assert!(!text.contains("OUTSIDE_SECRET_NEEDLE"), "{id}: {text}");
        assert_eq!(text, "no matches found", "{id}: {text}");
    }
    for id in ["c-traversal", "c-abs", "c-git"] {
        let result = by_call(&results, id);
        assert_eq!(result["status"], "error", "{id}: {result}");
    }
    let inside = by_call(&results, "c-inside");
    assert_eq!(inside["status"], "ok", "{inside}");
    assert_eq!(
        inside["result"].as_str().unwrap(),
        "src/a.txt:1: inside needle"
    );
}

#[test]
fn grep_finds_a_match_past_five_hundred_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let mut files: Vec<(String, String)> = (0..505)
        .map(|index| {
            (
                format!("src/file{index:04}.txt"),
                "nothing here\n".to_string(),
            )
        })
        .collect();
    files.push((
        "z/target.txt".to_string(),
        "needle past five hundred files\n".to_string(),
    ));
    let entries: Vec<(&str, Option<&str>)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), Some(text.as_str())))
        .collect();
    let sha = commit(&repo_dir, &entries, "many files");

    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-grep", "tool": "grep", "arguments": r#"{"pattern":"needle"}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let run = run_script(
        &root,
        "past-500",
        RepoRef {
            dir: &repo_dir,
            base: &sha,
            head: &sha,
        },
        &script,
        None,
        None,
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let results = run.tool_results();
    let grep = by_call(&results, "c-grep");
    assert_eq!(grep["status"], "ok", "{grep}");
    assert_eq!(
        grep["result"].as_str().unwrap(),
        "z/target.txt:1: needle past five hundred files"
    );
}
