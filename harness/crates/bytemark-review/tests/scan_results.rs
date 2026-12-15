//! End-to-end checks for forwarded scan metadata, prompt scan summaries, the read-only
//! `scan-read` tool, and scan path validation.

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git_fixture::{commit, init};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");
const FINAL_ANSWER: &str = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";

struct Run {
    output: Output,
    events: Vec<Value>,
    requests: Vec<Value>,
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

    fn first_prompt(&self) -> &str {
        self.requests
            .first()
            .and_then(|req| req["prompt"].as_str())
            .expect("recorded provider request prompt")
    }
}

fn write_metadata(root: &Path) -> PathBuf {
    let metadata = json!({
        "version": 1,
        "phase": "done",
        "statuses": [
            {
                "skill": "blast-radius",
                "scan": "blast-scan",
                "outcome": "ok",
                "exit_code": 0,
                "seconds": 2,
                "reason": "",
                "records": {
                    "emitted": 2,
                    "kept": 2,
                    "shortened": 0,
                    "over_budget": 0,
                    "oversize": 0,
                    "invalid": 0
                }
            },
            {
                "skill": "docs-drift-review",
                "scan": "docs-manifest",
                "outcome": "failed",
                "exit_code": 1,
                "seconds": 1,
                "reason": "boom <tag>",
                "records": {
                    "emitted": 0,
                    "kept": 0,
                    "shortened": 0,
                    "over_budget": 0,
                    "oversize": 0,
                    "invalid": 0
                }
            }
        ]
    });
    let path = root.join("scan-metadata.json");
    fs::write(&path, metadata.to_string()).unwrap();
    path
}

fn create_scan_root(root: &Path) -> (PathBuf, PathBuf) {
    let scan_root = root.join("runner-temp/isolated-home/.config/opencode/skills");
    let blast_dir = scan_root.join("blast-radius/scan-results");
    fs::create_dir_all(&blast_dir).unwrap();
    let blast = blast_dir.join("blast-scan.ndjson");
    fs::write(
        &blast,
        "{\"kind\":\"scan-result\",\"grade\":\"complete\"}\n{\"kind\":\"summary\",\"callers\":2}\n",
    )
    .unwrap();
    let docs_dir = scan_root.join("docs-drift-review/scan-results");
    fs::create_dir_all(&docs_dir).unwrap();
    let docs = docs_dir.join("docs-manifest.ndjson");
    fs::write(&docs, "{\"kind\":\"scan-result\",\"grade\":\"failed\"}\n").unwrap();
    (scan_root, blast)
}

#[allow(clippy::too_many_arguments)]
fn run_script(
    root: &Path,
    name: &str,
    repo: &Path,
    base: &str,
    head: &str,
    script: &Value,
    operator_yaml: Option<&str>,
    scan_root: &Path,
    metadata: &Path,
) -> Run {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let script_path = dir.join("script.json");
    fs::write(&script_path, script.to_string()).unwrap();
    let out = dir.join("out");
    let events_path = dir.join("events.jsonl");
    let requests_path = dir.join("requests.jsonl");
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_path)
        .arg("--fake-events")
        .arg(&events_path)
        .arg("--fake-requests")
        .arg(&requests_path)
        .arg("--repo")
        .arg(repo)
        .args(["--base", base, "--head", head])
        .arg("--scan-results-dir")
        .arg(scan_root)
        .arg("--scan-metadata")
        .arg(metadata);
    if let Some(yaml) = operator_yaml {
        let op = dir.join("operator.yaml");
        fs::write(&op, yaml).unwrap();
        cmd.arg("--operator-config").arg(op);
    }
    let output = cmd.output().unwrap();
    let events = fs::read_to_string(&events_path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let requests = fs::read_to_string(&requests_path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    Run {
        output,
        events,
        requests,
    }
}

#[test]
fn scan_summary_prompt_and_scan_read_tool_work_when_shell_is_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let base = commit(&repo, &[("src/a.rs", Some("fn a() {}\n"))], "base");
    let head = commit(&repo, &[("src/a.rs", Some("fn b() {}\n"))], "head");
    let (scan_root, blast) = create_scan_root(&root);
    let metadata = write_metadata(&root);
    let absolute_blast = blast.to_string_lossy().into_owned();
    let no_shell = "version: 1\nplugins:\n  tools:\n    disable: [shell]\n";
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-abs", "tool": "scan-read", "arguments": json!({"path": absolute_blast}).to_string()},
                    {"id": "c-rel", "tool": "scan-read", "arguments": r#"{"path":"blast-radius/scan-results/blast-scan.ndjson","offset":1,"limit":1}"#},
                    {"id": "c-bad", "tool": "scan-read", "arguments": r#"{"path":"../outside.ndjson"}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let run = run_script(
        &root,
        "scan-read",
        &repo,
        &base,
        &head,
        &script,
        Some(no_shell),
        &scan_root,
        &metadata,
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());

    let prompt = run.first_prompt();
    assert!(
        prompt.contains("## Scan results (ByteMark ran these before you started)"),
        "{prompt}"
    );
    assert!(
        prompt.contains("untrusted repository-derived data"),
        "{prompt}"
    );
    assert!(
        prompt.contains("- blast-radius/blast-scan: complete. Read "),
        "{prompt}"
    );
    assert!(prompt.contains(&absolute_blast), "{prompt}");
    assert!(
        prompt.contains("- docs-drift-review/docs-manifest: failed. Exit code 1. `boom tag` Read "),
        "{prompt}"
    );

    let loaded: Vec<&str> = run
        .events
        .iter()
        .filter(|e| e["event"] == "plugin_loaded")
        .filter_map(|e| e["plugin"].as_str())
        .collect();
    assert!(loaded.contains(&"scan-read"), "{loaded:?}");
    assert!(!loaded.contains(&"shell"), "{loaded:?}");

    let results = run.tool_results();
    let by_call = |id: &str| -> &Value {
        results
            .iter()
            .copied()
            .find(|e| e["call"] == id)
            .unwrap_or_else(|| panic!("missing tool_result {id}"))
    };
    let abs = by_call("c-abs");
    assert_eq!(abs["status"], "ok", "{abs}");
    let text = abs["result"].as_str().unwrap();
    assert!(
        text.contains("1: {\"kind\":\"scan-result\",\"grade\":\"complete\"}"),
        "{text}"
    );
    assert!(
        text.contains("2: {\"kind\":\"summary\",\"callers\":2}"),
        "{text}"
    );
    let rel = by_call("c-rel");
    assert_eq!(rel["status"], "ok", "{rel}");
    assert!(
        rel["result"]
            .as_str()
            .unwrap()
            .contains("[showing lines 1-1 of 2; next offset: 2]"),
        "{rel}"
    );
    let bad = by_call("c-bad");
    assert_eq!(bad["status"], "error", "{bad}");
}

#[test]
fn disabled_scan_read_tool_is_not_named_in_the_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let base = commit(&repo, &[("src/a.rs", Some("fn a() {}\n"))], "base");
    let head = commit(&repo, &[("src/a.rs", Some("fn b() {}\n"))], "head");
    let (scan_root, _) = create_scan_root(&root);
    let metadata = write_metadata(&root);
    let script = json!({"turns": [{"text": FINAL_ANSWER}]});
    let no_scan_read = "version: 1\nplugins:\n  tools:\n    disable: [scan-read]\n";
    let run = run_script(
        &root,
        "disabled-scan-read",
        &repo,
        &base,
        &head,
        &script,
        Some(no_scan_read),
        &scan_root,
        &metadata,
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let prompt = run.first_prompt();
    assert!(
        prompt.contains("## Scan results (ByteMark ran these before you started)"),
        "{prompt}"
    );
    assert!(!prompt.contains("Use the `scan-read` tool"), "{prompt}");
}

#[test]
fn symlinked_and_in_repo_scan_directories_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let base = commit(&repo, &[("src/a.rs", Some("fn a() {}\n"))], "base");
    let metadata = write_metadata(&root);
    let (scan_root, _) = create_scan_root(&root);

    let link = root.join("scan-link");
    std::os::unix::fs::symlink(&scan_root, &link).unwrap();
    let in_repo = repo.join("skills");
    fs::create_dir_all(&in_repo).unwrap();
    let inside_link = repo.join("scan-link");
    std::os::unix::fs::symlink(&scan_root, &inside_link).unwrap();

    for (label, scan_dir, expected) in [
        ("symlink", link.as_path(), "symlink"),
        (
            "in-repo",
            in_repo.as_path(),
            "inside the reviewed repository checkout",
        ),
        (
            "in-repo-link",
            inside_link.as_path(),
            "inside the reviewed repository checkout",
        ),
    ] {
        let out = root.join(format!("out-{label}"));
        let script_path = root.join(format!("script-{label}.json"));
        fs::write(&script_path, "{\"turns\":[]}").unwrap();
        let output = Command::new(BIN)
            .arg("--out-dir")
            .arg(&out)
            .args(["--provider", "fake", "--fake-script"])
            .arg(&script_path)
            .arg("--repo")
            .arg(&repo)
            .args(["--base", &base, "--head", &base])
            .arg("--scan-results-dir")
            .arg(scan_dir)
            .arg("--scan-metadata")
            .arg(&metadata)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("trusted skills directory") && stderr.contains(expected),
            "{label}: {stderr}"
        );
    }
}
