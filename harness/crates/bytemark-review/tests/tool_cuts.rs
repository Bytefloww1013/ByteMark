//! Runs the real `bytemark-review` binary with each built-in tool that cuts its own text (#240).
//! A secret that lies across the cut must leave no part: a value the kernel holds in the model's
//! text or the trace, and a token shape in the trace.
//!
//! `shell` needs bubblewrap, so its test is `a_held_secret_across_a_shell_cut_leaves_no_part` in
//! `sandbox.rs`. The kernel cuts its output, and the kernel's `sandbox` tests and the
//! `plugin-shell` tests cover how the cut is reported.

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use git_fixture::{commit, init};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");
const FINAL_ANSWER: &str = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";
const SCAN_FILE: &str = "blast-radius/scan-results/long.ndjson";
/// The output bound of every tool. It is below the 4 KiB event text bound, so each tool's cut
/// reaches the trace.
const BOUND: usize = 3700;
/// How much of the secret comes before the cut.
const SHOWN: usize = 10;

/// What stands between the two halves of the held key. `jq` writes it between two strings of an
/// array.
const KEY_MIDDLE: &str = "\",\"";

/// The held key. It is long, so that a tool with a high read cap still gives a short text once the
/// kernel has replaced each copy of the key.
fn key() -> String {
    let words = |from: usize| -> String {
        (from..from + 29)
            .map(|i| format!("{:03}Q", i * 37 % 1000))
            .collect()
    };
    format!("Hk{}{KEY_MIDDLE}Rk{} end", words(0), words(29))
}

/// A token shape that the kernel does not hold. It is built at run time, so the source holds no
/// token-shaped literal.
fn token() -> String {
    format!("ghp_{}", "Zq7".repeat(9))
}

/// Text in which each place is different, so a tool's output shows where the tool cut it.
fn filler() -> String {
    (0..1000).map(|i| format!("_{i:04}")).collect()
}

/// The long text that each tool reads, by call id.
type Texts = BTreeMap<&'static str, String>;

/// What a run gave for each call: the model's text, and the `tool_result` event of the trace.
struct Results {
    model: BTreeMap<String, String>,
    trace: BTreeMap<String, Value>,
}

/// Copies of the held key that come before the text of a tool whose read cap is higher than its
/// output bound.
fn padded(call: &str, text: &str) -> String {
    let copies = match call {
        "git-blame" => 266,
        "git-log" | "jq" => 30,
        _ => 0,
    };
    format!("{}{text}", format!("{} ", key()).repeat(copies))
}

fn review(texts: &Texts, outline_path: &str, outline_bound: usize) -> Results {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let text = |call: &str| padded(call, &texts[call]);
    let blame = format!("{}\n", text("git-blame"));
    // No value of the file holds the key, or `jq` would redact it before its cut. The key forms in
    // the text that `jq` writes.
    let data = json!({ "a": text("jq").replace(KEY_MIDDLE, "|") }).to_string();
    let base = commit(
        &repo,
        &[
            ("src/long.txt", Some("short\n")),
            ("blame.txt", Some(&blame)),
            ("data.json", Some(&data)),
            (outline_path, Some(&texts["outline"])),
        ],
        "base",
    );
    let head = commit(
        &repo,
        &[("src/long.txt", Some(&format!("{}\n", texts["diff"])))],
        &text("git-log"),
    );
    let skills = root.join("skills");
    let scan = skills.join(SCAN_FILE);
    fs::create_dir_all(scan.parent().unwrap()).unwrap();
    fs::write(&scan, format!("{}\n", texts["scan-read"])).unwrap();
    let metadata = root.join("scan-metadata.json");
    let statuses = json!({"version": 1, "phase": "done", "statuses": []});
    fs::write(&metadata, statuses.to_string()).unwrap();

    let calls = [
        // The added line comes after the five lines of the diff header and the removed line.
        ("diff", json!({"path": "src/long.txt", "offset": 7})),
        ("git-blame", json!({"path": "blame.txt"})),
        ("git-log", json!({})),
        (
            "jq",
            json!({"path": "data.json", "filter": ".a | split(\"|\")"}),
        ),
        ("outline", json!({"path": outline_path})),
        ("scan-read", json!({"path": SCAN_FILE})),
    ];
    let tool_calls: Vec<Value> = calls
        .iter()
        .map(|(tool, args)| json!({"id": tool, "tool": tool, "arguments": args.to_string()}))
        .collect();
    let script = json!({"turns": [{"tool_calls": tool_calls}, {"text": FINAL_ANSWER}]});
    let script_path = root.join("script.json");
    fs::write(&script_path, script.to_string()).unwrap();
    let bounds: String = calls
        .iter()
        .map(|(tool, _)| {
            let bound = if *tool == "outline" {
                outline_bound
            } else {
                BOUND
            };
            format!("    {tool}: {bound}\n")
        })
        .collect();
    let operator = root.join("operator.yaml");
    fs::write(
        &operator,
        format!(
            "version: 1\nplugins:\n  tools:\n    enable: [outline]\n    disable: [shell]\n  \
             observers:\n    enable: [telemetry-log]\nsettings:\n  output-bounds:\n{bounds}"
        ),
    )
    .unwrap();
    let requests = root.join("requests.jsonl");
    let out = root.join("out");
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_path)
        .arg("--fake-requests")
        .arg(&requests)
        .arg("--repo")
        .arg(&repo)
        .args(["--base", &base, "--head", &head])
        .arg("--skills-root")
        .arg(&skills)
        .arg("--scan-metadata")
        .arg(&metadata)
        .arg("--operator-config")
        .arg(&operator)
        .env("BYTEMARK_FAKE_PROVIDER_KEY", key())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");

    let lines = |path: &Path| -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let last_request = lines(&requests).pop().unwrap();
    let model = last_request["tool_results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| {
            let field = |name: &str| result[name].as_str().unwrap().to_string();
            assert_eq!(result["status"], "ok", "{result}");
            (field("call"), field("output"))
        })
        .collect();
    let trace = lines(&out.join("telemetry.jsonl"))
        .into_iter()
        .filter(|event| event["event"] == "tool_result")
        .map(|event| (event["call"].as_str().unwrap().to_string(), event))
        .collect();
    Results { model, trace }
}

/// The parts of a secret that `call` left, in a run whose secret is the token and in one whose
/// secret is the held key, at the same place.
fn parts_left(call: &str, with_token: &Results, with_key: &Results) -> Vec<String> {
    // The model sees the start of a token that the kernel does not hold, and no more of it. This
    // proves that the secret lies across a cut that the tool made, not the kernel.
    let shown = &token()[..SHOWN];
    let model = &with_token.model[call];
    assert!(model.contains(shown), "{call}: {model}");
    assert!(
        !model.contains(&token()[..SHOWN + 1]),
        "{call}: the token is not at the cut: {model}"
    );
    for results in [with_token, with_key] {
        let event = &results.trace[call];
        assert_eq!(event["bytes_cut"], 0, "{call}: the kernel cut: {event}");
        assert!(event["text_cut"].is_null(), "{call}: {event}");
        // The list of cuts stays inside the harness.
        assert!(event.get("cuts").is_none(), "{call}: {event}");
    }

    let mut left = Vec::new();
    let traced = with_token.trace[call]["result"].as_str().unwrap();
    if traced != model.replace(shown, "[REDACTED]") {
        left.push(format!("{call}: the token in the trace: {traced}"));
    }
    let model = &with_key.model[call];
    if model.contains("Hk0") || model.contains("Rk0") || !model.contains("[REDACTED]") {
        left.push(format!("{call}: the held key in the model's text: {model}"));
    }
    if with_key.trace[call]["result"] != model.as_str() {
        left.push(format!("{call}: the trace differs from the model's text"));
    }
    left
}

#[test]
fn a_secret_across_a_cut_that_a_tool_made_leaves_no_part() {
    let filler = filler();
    let calls = ["diff", "git-blame", "git-log", "jq", "outline", "scan-read"];
    let symbol = |name: &str| format!("impl {name} {{}}\n");
    let texts = |text: &dyn Fn(&str) -> String| -> Texts {
        calls.iter().map(|call| (*call, text(call))).collect()
    };

    // Where each tool cuts the filler.
    let plain = review(
        &texts(&|call| match call {
            "outline" => symbol(&filler),
            _ => filler.clone(),
        }),
        "src/a.rs",
        BOUND,
    );
    let cut = |call: &str| -> usize {
        let model = &plain.model[call];
        let shown = (0..=filler.len()).rfind(|&end| model.contains(&filler[..end]));
        let shown = shown.unwrap();
        assert!(shown > 100 && shown < filler.len(), "{call}: {shown}");
        shown
    };

    let with_token = review(
        &texts(&|call| {
            let before = &filler[..cut(call) - SHOWN - 2];
            match call {
                // A type list, so the source stays valid Rust.
                "outline" => symbol(&format!("A<{},{}>", &before[..before.len() - 1], token())),
                _ => format!("{before}, {} and more{filler}", token()),
            }
        }),
        "src/a.rs",
        BOUND,
    );
    let with_key = review(
        &texts(&|call| {
            let before = &filler[..cut(call) - SHOWN - 2];
            match call {
                // The file does not hold the key. The name does, once the spaces are joined.
                "outline" => symbol(&format!(
                    "A<{{ f(\"{}{}\") }}>",
                    &before[..before.len() - 5],
                    key().replace(' ', "  ")
                )),
                _ => format!("{before}, {} and more{filler}", key()),
            }
        }),
        "src/a.rs",
        BOUND,
    );
    let mut left: Vec<String> = calls
        .iter()
        .flat_map(|call| parts_left(call, &with_token, &with_key))
        .collect();

    // `outline` also cuts its header when the bound is too small for it.
    let bound = 60;
    let before = format!("src/{}/", &filler[..bound - SHOWN - "src//".len()]);
    let with_path = |secret: &str| {
        let path = format!("{before}{secret}.rs");
        review(&texts(&|_| "fn a() {}\n".to_string()), &path, bound)
    };
    let (with_token, with_key) = (with_path(&token()), with_path(&key()));
    left.extend(parts_left("outline", &with_token, &with_key));
    assert!(left.is_empty(), "{}", left.join("\n\n"));
}
