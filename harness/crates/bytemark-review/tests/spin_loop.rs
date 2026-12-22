//! Runs the real `bytemark-review` binary with the opt-in `spin-loop` guard (#206): off by
//! default, on when the operator layer enables it, refusing an identical tool call past its limit
//! in one model pass, and asked after the required `budget` guard.

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git_fixture::{commit, init};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

const ANSWER: &str = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";

/// One finding, so the opt-in refuter pass runs after the review.
const ANSWER_WITH_FINDING: &str = "## Summary\nOne issue.\n\n```opencode-review-result\n{\"merge_risk\": 3, \"max_severity\": \"medium\", \"verdict\": \"MERGE_WITH_CAUTION\", \"findings\": [{\"id\": \"F1\", \"file\": \"src/lib.rs\", \"line\": 1, \"severity\": \"medium\", \"title\": \"T\", \"summary\": \"S\"}]}\n```\n";

const ENABLE: &str = "version: 1\nplugins:\n  guards:\n    enable: [spin-loop]\n";

const LIB: &str = r#"{"path":"src/lib.rs"}"#;

fn read(id: &str, arguments: &str) -> Value {
    json!({"id": id, "tool": "read", "arguments": arguments})
}

fn calls(calls: Vec<Value>) -> Value {
    json!({ "tool_calls": calls })
}

fn text(text: &str) -> Value {
    json!({ "text": text })
}

/// Four turns that each read `src/lib.rs` with the same argument text, then the answer.
fn four_identical_reads() -> Vec<Value> {
    vec![
        calls(vec![read("c1", LIB)]),
        calls(vec![read("c2", LIB)]),
        calls(vec![read("c3", LIB)]),
        calls(vec![read("c4", LIB)]),
        text(ANSWER),
    ]
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("resolve ByteMark repository root")
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

struct Run {
    output: Output,
    out_dir: PathBuf,
    events: Vec<Value>,
    requests: Vec<Value>,
}

impl Run {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn assert_ok(&self) {
        assert_eq!(self.output.status.code(), Some(0), "{}", self.stderr());
    }

    fn result(&self, call: &str) -> &Value {
        self.events
            .iter()
            .find(|e| e["event"] == "tool_result" && e["call"] == call)
            .unwrap_or_else(|| panic!("no tool_result for {call}: {:?}", self.events))
    }

    fn refused_by(&self, call: &str) -> Option<&str> {
        let result = self.result(call);
        assert_eq!(
            result["status"] == "refused",
            result.get("refused_by").is_some(),
            "{result}"
        );
        result["refused_by"].as_str()
    }

    /// The ids of the loaded guards, in load order.
    fn guards(&self) -> Vec<&str> {
        self.events
            .iter()
            .filter(|e| e["event"] == "plugin_loaded" && e["point"] == "guard")
            .map(|e| e["plugin"].as_str().unwrap())
            .collect()
    }

    fn tool_results(&self) -> Vec<(&Value, &Value, &Value)> {
        self.events
            .iter()
            .filter(|e| e["event"] == "tool_result")
            .map(|e| (&e["call"], &e["status"], &e["result"]))
            .collect()
    }

    fn file(&self, name: &str) -> Vec<u8> {
        fs::read(self.out_dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }
}

struct Repo {
    dir: PathBuf,
    base: String,
    head: String,
}

/// A repository whose base commit holds `base_files` and whose head adds two source files.
fn repo(root: &Path, base_files: &[(&str, Option<&str>)]) -> Repo {
    let dir = root.join("repo");
    init(&dir);
    let base = commit(&dir, base_files, "base");
    let head = commit(
        &dir,
        &[
            (
                "src/lib.rs",
                Some("pub fn add(a: u32, b: u32) -> u32 {\n    a + b\n}\n"),
            ),
            ("src/other.rs", Some("pub fn other() {}\n")),
        ],
        "head",
    );
    Repo { dir, base, head }
}

/// A repository whose base commit holds `review.yaml` with `config`.
fn repo_with_config(root: &Path, config: &str) -> Repo {
    repo(root, &[("review.yaml", Some(config))])
}

/// Runs a review of `repo` on the scripted `turns`. `operator` is the operator config text, and
/// `extra` holds more arguments.
fn run(
    root: &Path,
    name: &str,
    repo: &Repo,
    turns: Vec<Value>,
    operator: Option<&str>,
    extra: &[&str],
) -> Run {
    run_script(
        root,
        name,
        repo,
        &json!({ "turns": turns }),
        operator,
        extra,
        &[],
    )
}

/// Runs a review of `repo` on the fake provider's `script`, with the environment `envs` added.
fn run_script(
    root: &Path,
    name: &str,
    repo: &Repo,
    script: &Value,
    operator: Option<&str>,
    extra: &[&str],
    envs: &[(&str, &str)],
) -> Run {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let script_file = dir.join("script.json");
    fs::write(&script_file, script.to_string()).unwrap();
    let out_dir = dir.join("out");
    let events = dir.join("events.jsonl");
    let requests = dir.join("requests.jsonl");
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_file)
        .arg("--fake-events")
        .arg(&events)
        .arg("--fake-requests")
        .arg(&requests)
        .arg("--repo")
        .arg(&repo.dir)
        .args(["--base", &repo.base, "--head", &repo.head])
        .args(extra)
        .envs(envs.iter().copied());
    if let Some(yaml) = operator {
        let operator = dir.join("operator.yaml");
        fs::write(&operator, yaml).unwrap();
        cmd.arg("--operator-config").arg(operator);
    }
    let output = cmd.output().unwrap();
    Run {
        output,
        out_dir,
        events: read_jsonl(&events),
        requests: read_jsonl(&requests),
    }
}

fn tmp_root() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    (tmp, root)
}

/// The refusal names the tool and the count and tells the model what to do, with no argument text.
fn assert_refusal_text(reason: &str, tool: &str, made: &str) {
    for part in [
        &format!("`{tool}`") as &str,
        &format!("was already made {made} in this pass"),
        "result is already in the conversation",
        "Use that result",
        "other arguments",
        "give your answer",
    ] {
        assert!(reason.contains(part), "missing {part:?} in {reason:?}");
    }
    assert!(!reason.contains("src/"), "argument text in {reason:?}");
}

#[test]
fn spin_loop_refuses_a_call_past_the_limit_and_the_run_goes_on() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let run = run(
        &root,
        "on",
        &repo,
        four_identical_reads(),
        Some(ENABLE),
        &[],
    );
    run.assert_ok();

    for call in ["c1", "c2", "c3"] {
        assert_eq!(run.result(call)["status"], "ok", "{call}");
    }
    assert_eq!(run.refused_by("c4"), Some("spin-loop"));
    let reason = run.result("c4")["result"].as_str().unwrap();
    assert_refusal_text(reason, "read", "3 times");

    // The model gets the refusal as the result of its call, and the run goes on to a normal answer.
    assert_eq!(run.requests.len(), 5);
    let last = &run.requests[4]["tool_results"][0];
    assert_eq!(last["call"], "c4");
    assert_eq!(last["status"], "refused");
    assert_eq!(last["output"], reason);
    let finished = run
        .events
        .iter()
        .find(|e| e["event"] == "run_finished")
        .unwrap();
    assert_eq!(finished["status"], "ok", "{finished}");
    let result: Value = serde_json::from_slice(&run.file("result.json")).unwrap();
    assert_eq!(result["merge_risk"], 1);
}

#[test]
fn other_arguments_or_another_tool_count_apart() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let turns = vec![
        calls(vec![
            read("c1", LIB),
            read("c2", LIB),
            read("c3", LIB),
            read("c4", r#"{"path":"src/other.rs"}"#),
            // The same JSON value with a space: the kernel compares the raw text.
            read("c5", r#"{"path": "src/lib.rs"}"#),
            json!({"id": "c6", "tool": "no-such-tool", "arguments": LIB}),
        ]),
        calls(vec![read("c7", LIB)]),
        text(ANSWER),
    ];
    let run = run(&root, "on", &repo, turns, Some(ENABLE), &[]);
    run.assert_ok();
    for call in ["c1", "c2", "c3", "c4", "c5", "c6"] {
        assert_eq!(run.refused_by(call), None, "{call}");
    }
    assert_eq!(run.result("c5")["status"], "ok");
    assert_eq!(run.refused_by("c7"), Some("spin-loop"));
}

#[test]
fn identical_calls_in_one_turn_count_one_by_one() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let turns = vec![
        calls((1..=5).map(|i| read(&format!("c{i}"), LIB)).collect()),
        text(ANSWER),
    ];
    let run = run(&root, "on", &repo, turns, Some(ENABLE), &[]);
    run.assert_ok();
    for call in ["c1", "c2", "c3"] {
        assert_eq!(run.result(call)["status"], "ok", "{call}");
    }
    // A refused call does not raise the count, so both refusals say 3.
    for call in ["c4", "c5"] {
        assert_eq!(run.refused_by(call), Some("spin-loop"), "{call}");
        assert_refusal_text(
            run.result(call)["result"].as_str().unwrap(),
            "read",
            "3 times",
        );
    }
}

#[test]
fn a_call_that_failed_counts() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let missing = r#"{"path":"src/missing.rs"}"#;
    let turns = vec![
        calls((1..=4).map(|i| read(&format!("c{i}"), missing)).collect()),
        text(ANSWER),
    ];
    let run = run(&root, "on", &repo, turns, Some(ENABLE), &[]);
    run.assert_ok();
    for call in ["c1", "c2", "c3"] {
        assert_eq!(run.result(call)["status"], "error", "{call}");
    }
    assert_eq!(run.refused_by("c4"), Some("spin-loop"));
}

/// `count` calls of `tool` with the same argument text in one turn, named `c1` and up.
fn same_calls(tool: &str, arguments: &str, count: usize) -> Value {
    calls(
        (1..=count)
            .map(|i| json!({"id": format!("c{i}"), "tool": tool, "arguments": arguments}))
            .collect(),
    )
}

#[test]
fn a_call_of_an_unknown_tool_counts() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let turns = vec![same_calls("no-such-tool", "{}", 4), text(ANSWER)];
    let run = run(&root, "on", &repo, turns, Some(ENABLE), &[]);
    run.assert_ok();
    for call in ["c1", "c2", "c3"] {
        assert_eq!(run.result(call)["status"], "error", "{call}");
    }
    assert_eq!(run.refused_by("c4"), Some("spin-loop"));
}

#[test]
fn a_call_that_the_review_profile_refuses_counts() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let profile = root.join("only-read.md");
    fs::write(
        &profile,
        "---\napi: 1\nname: only-read\ntools: [read]\n---\nOnly read is allowed.\n",
    )
    .unwrap();
    let route = root.join("route.json");
    fs::write(
        &route,
        json!({
            "skip": false,
            "primary_workflow": "only-read",
            "door": "two-way-door",
            "model_tier": "default",
        })
        .to_string(),
    )
    .unwrap();
    let operator = format!("{ENABLE}  load:\n    - profile: {}\n", profile.display());
    let bundle = repo_root();
    let extra = [
        "--route",
        route.to_str().unwrap(),
        "--bundle-dir",
        bundle.to_str().unwrap(),
    ];
    let turns = vec![same_calls("find", r#"{"pattern":"*.rs"}"#, 4), text(ANSWER)];
    let run = run(&root, "on", &repo, turns, Some(&operator), &extra);
    run.assert_ok();
    for call in ["c1", "c2", "c3"] {
        assert_eq!(run.refused_by(call), Some("profile"), "{call}");
    }
    assert_eq!(run.refused_by("c4"), Some("spin-loop"));
}

#[test]
fn a_follow_up_pass_counts_from_zero() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let route = root.join("route.json");
    fs::write(
        &route,
        json!({
            "skip": false,
            "primary_workflow": "default",
            "door": "two-way-door",
            "model_tier": "default",
        })
        .to_string(),
    )
    .unwrap();
    let bundle = repo_root();
    let operator = format!("{ENABLE}settings:\n  refuter: true\n");
    let turns = vec![
        // The review pass: three identical reads, then a finding.
        calls(vec![read("c1", LIB)]),
        calls(vec![read("c2", LIB)]),
        calls(vec![read("c3", LIB)]),
        text(ANSWER_WITH_FINDING),
        // The refuter pass: the same three reads run again, and the fourth is refused.
        calls(vec![read("r1", LIB)]),
        calls(vec![read("r2", LIB)]),
        calls(vec![read("r3", LIB)]),
        calls(vec![read("r4", LIB)]),
        text(ANSWER_WITH_FINDING),
    ];
    let run = run(
        &root,
        "refuter",
        &repo,
        turns,
        Some(&operator),
        &[
            "--route",
            route.to_str().unwrap(),
            "--bundle-dir",
            bundle.to_str().unwrap(),
        ],
    );
    run.assert_ok();
    assert_eq!(run.requests.len(), 9, "the refuter pass ran");
    for call in ["c1", "c2", "c3", "r1", "r2", "r3"] {
        assert_eq!(run.result(call)["status"], "ok", "{call}");
    }
    assert_eq!(run.refused_by("r4"), Some("spin-loop"));
}

#[test]
fn the_guard_is_off_by_default_and_its_limit_alone_does_not_turn_it_on() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let default = run(&root, "default", &repo, four_identical_reads(), None, &[]);
    let limit_only = run(
        &root,
        "limit-only",
        &repo,
        four_identical_reads(),
        Some("version: 1\nsettings:\n  spin-loop:\n    max-identical-calls: 1\n"),
        &[],
    );
    for run in [&default, &limit_only] {
        run.assert_ok();
        assert_eq!(run.guards(), ["budget"]);
        for call in ["c1", "c2", "c3", "c4"] {
            assert_eq!(run.result(call)["status"], "ok", "{call}");
        }
    }
    assert_eq!(default.tool_results(), limit_only.tool_results());
    assert_eq!(default.requests, limit_only.requests);
    assert_eq!(default.file("result.json"), limit_only.file("result.json"));
    assert!(
        !default.stderr().contains("spin-loop"),
        "a default run does not mention the guard: {}",
        default.stderr()
    );
    assert!(
        limit_only
            .stderr()
            .contains("settings.spin-loop.max-identical-calls: 1  # "),
        "{}",
        limit_only.stderr()
    );
}

#[test]
fn a_review_with_no_repeated_call_gives_the_same_findings_with_the_guard_on_and_off() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let turns = || {
        vec![
            calls(vec![
                read("c1", LIB),
                read("c2", r#"{"path":"src/other.rs"}"#),
            ]),
            calls(vec![read("c3", r#"{"path":"README.md"}"#)]),
            text(ANSWER_WITH_FINDING),
        ]
    };
    let off = run(&root, "off", &repo, turns(), None, &[]);
    let on = run(&root, "on", &repo, turns(), Some(ENABLE), &[]);
    off.assert_ok();
    on.assert_ok();
    assert_eq!(on.guards(), ["budget", "spin-loop"]);
    assert_eq!(off.file("result.json"), on.file("result.json"));
    assert_eq!(off.file("review-body.md"), on.file("review-body.md"));
    assert_eq!(off.tool_results(), on.tool_results());
    assert_eq!(off.requests, on.requests);
}

#[test]
fn the_limit_is_an_operator_setting_that_repo_config_may_only_lower() {
    let (_tmp, root) = tmp_root();

    // The operator sets 1: the second identical call is refused.
    let repo1 = repo(&root.join("one"), &[("README.md", Some("# Title\n"))]);
    let one = run(
        &root,
        "one",
        &repo1,
        four_identical_reads(),
        Some(&format!(
            "{ENABLE}settings:\n  spin-loop:\n    max-identical-calls: 1\n"
        )),
        &[],
    );
    one.assert_ok();
    assert_eq!(one.result("c1")["status"], "ok");
    for call in ["c2", "c3", "c4"] {
        assert_eq!(one.refused_by(call), Some("spin-loop"), "{call}");
    }
    assert_refusal_text(
        one.result("c2")["result"].as_str().unwrap(),
        "read",
        "1 time",
    );

    // Repo config lowers the operator's 5 to 2.
    let lowered = repo_with_config(
        &root.join("lowered"),
        "version: 1\nsettings:\n  spin-loop:\n    max-identical-calls: 2\n",
    );
    let two = run(
        &root,
        "two",
        &lowered,
        four_identical_reads(),
        Some(&format!(
            "{ENABLE}settings:\n  spin-loop:\n    max-identical-calls: 5\n"
        )),
        &["--repo-config", "review.yaml"],
    );
    two.assert_ok();
    assert!(
        two.stderr()
            .contains("settings.spin-loop.max-identical-calls: 2  # review.yaml (repo layer)"),
        "{}",
        two.stderr()
    );
    assert_eq!(two.result("c2")["status"], "ok");
    assert_eq!(two.refused_by("c3"), Some("spin-loop"));

    // Repo config may not raise the default.
    let raised = repo_with_config(
        &root.join("raised"),
        "version: 1\nsettings:\n  spin-loop:\n    max-identical-calls: 4\n",
    );
    let refused = run(
        &root,
        "raised",
        &raised,
        four_identical_reads(),
        Some(ENABLE),
        &["--repo-config", "review.yaml"],
    );
    assert_eq!(
        refused.output.status.code(),
        Some(2),
        "{}",
        refused.stderr()
    );
    assert!(
        refused
            .stderr()
            .contains("settings.spin-loop.max-identical-calls")
            && refused.stderr().contains("may only lower"),
        "{}",
        refused.stderr()
    );
}

#[test]
fn a_limit_that_is_not_a_whole_number_from_1_to_4294967295_is_a_config_error_that_names_the_key() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    let values = ["0", "2.5", "-1", "three", "\"3\"", "[3]", "4294967296"];
    for (i, value) in values.iter().enumerate() {
        let operator =
            format!("version: 1\nsettings:\n  spin-loop:\n    max-identical-calls: {value}\n");
        let bad = run(
            &root,
            &format!("bad-{i}"),
            &repo,
            vec![text(ANSWER)],
            Some(&operator),
            &[],
        );
        assert_eq!(
            bad.output.status.code(),
            Some(2),
            "{value}: {}",
            bad.stderr()
        );
        assert!(
            bad.stderr()
                .contains("settings.spin-loop.max-identical-calls"),
            "{value}: {}",
            bad.stderr()
        );
    }
}

#[test]
fn spin_loop_runs_only_after_budget_and_a_spent_budget_is_still_reported_as_budget() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);

    // No config layer can turn `budget` off, so `spin-loop` never loads without it, and the
    // kernel's fallback for an empty guard list never applies to a run with `spin-loop`.
    let operator = run(
        &root,
        "operator-disables-budget",
        &repo,
        vec![text(ANSWER)],
        Some("version: 1\nplugins:\n  guards:\n    enable: [spin-loop]\n    disable: [budget]\n"),
        &[],
    );
    let disabling = repo_with_config(
        &root.join("repo-disables-budget"),
        "version: 1\nplugins:\n  guards:\n    disable: [budget]\n",
    );
    let repo_layer = run(
        &root,
        "repo-disables-budget",
        &disabling,
        vec![text(ANSWER)],
        Some(ENABLE),
        &["--repo-config", "review.yaml"],
    );
    for bad in [&operator, &repo_layer] {
        assert_eq!(bad.output.status.code(), Some(2), "{}", bad.stderr());
        assert!(
            bad.stderr().contains("plugins.guards.disable")
                && bad.stderr().contains("`budget` is required"),
            "{}",
            bad.stderr()
        );
        assert!(bad.guards().is_empty());
    }

    // Turn 2 ends the two-turn budget. Its call would also pass the identical-call limit of 1,
    // and `budget`, asked first, refuses it.
    let spent = run(
        &root,
        "spent",
        &repo,
        vec![
            calls(vec![read("c1", LIB)]),
            calls(vec![read("c2", LIB)]),
            text(ANSWER),
        ],
        Some(&format!(
            "{ENABLE}settings:\n  budget:\n    max-turns: 2\n  spin-loop:\n    max-identical-calls: 1\n"
        )),
        &[],
    );
    assert_eq!(spent.guards(), ["budget", "spin-loop"]);
    assert_eq!(spent.result("c1")["status"], "ok");
    assert_eq!(spent.refused_by("c2"), Some("budget"));
}

const REPO_DISABLE: &str = "version: 1\nplugins:\n  guards:\n    disable: [spin-loop]\n";

const REQUIRE: &str = "version: 1\nplugins:\n  guards:\n    require: [spin-loop]\n";

#[test]
fn repo_config_cannot_enable_spin_loop_and_may_only_disable_it() {
    let (_tmp, root) = tmp_root();
    let repo_config = ["--repo-config", "review.yaml"];

    // Repo config cannot turn the guard on.
    let enabling = repo_with_config(&root.join("enabling"), ENABLE);
    let refused = run(
        &root,
        "enabling",
        &enabling,
        four_identical_reads(),
        None,
        &repo_config,
    );
    let stderr = refused.stderr();
    assert_eq!(refused.output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("plugins.guards.enable[0]"), "{stderr}");
    assert!(stderr.contains("only the operator layer"), "{stderr}");
    assert!(!refused.out_dir.join("result.json").exists());

    // Repo config may turn off the guard that the operator turned on.
    let disabling = repo_with_config(&root.join("disabling"), REPO_DISABLE);
    let off = run(
        &root,
        "disabled",
        &disabling,
        four_identical_reads(),
        Some(ENABLE),
        &repo_config,
    );
    off.assert_ok();
    assert_eq!(off.guards(), ["budget"]);
    for call in ["c1", "c2", "c3", "c4"] {
        assert_eq!(off.result(call)["status"], "ok", "{call}");
    }

    // The operator's `require` alone turns the guard on.
    let plain = repo(&root.join("plain"), &[("README.md", Some("# Title\n"))]);
    let required = run(
        &root,
        "required",
        &plain,
        four_identical_reads(),
        Some(REQUIRE),
        &[],
    );
    required.assert_ok();
    assert_eq!(required.guards(), ["budget", "spin-loop"]);
    assert_eq!(required.refused_by("c4"), Some("spin-loop"));

    // Repo config cannot turn off the guard that the operator requires.
    let kept = run(
        &root,
        "kept",
        &disabling,
        four_identical_reads(),
        Some(REQUIRE),
        &repo_config,
    );
    let stderr = kept.stderr();
    assert_eq!(kept.output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("plugins.guards.disable"), "{stderr}");
    assert!(
        stderr.contains("`spin-loop` is required by the operator layer"),
        "{stderr}"
    );
    assert!(!kept.out_dir.join("result.json").exists());
}

/// A two-model `default` chain. The fake provider answers for both models.
const CHAIN: &str = "providers:
  - id: opencode
    origin: https://opencode.ai/inference
    credential-env: OPENCODE_API_KEY
  - id: opencode-go
    origin: https://opencode.ai/inference/go
    credential-env: OPENCODE_API_KEY
models:
  chains:
    default: [opencode/glm-5.3, opencode-go/glm-5.3]
  retry:
    backoff-start: 1ms
    backoff-max: 5ms
";

#[test]
fn a_chain_move_to_the_next_model_counts_from_zero() {
    let (_tmp, root) = tmp_root();
    let repo = repo(&root, &[("README.md", Some("# Title\n"))]);
    // The first model reads `src/lib.rs` three times, then fails with a quota error, so the
    // review moves to the second model, which reads it four times.
    let script = json!({"models": {
        "opencode/glm-5.3": [
            calls(vec![read("a1", LIB)]),
            calls(vec![read("a2", LIB)]),
            calls(vec![read("a3", LIB)]),
            {"error": {"class": "quota", "message": "spend cap", "status": 429}},
        ],
        "opencode-go/glm-5.3": [
            calls(vec![read("b1", LIB)]),
            calls(vec![read("b2", LIB)]),
            calls(vec![read("b3", LIB)]),
            calls(vec![read("b4", LIB)]),
            text(ANSWER),
        ],
    }});
    let run = run_script(
        &root,
        "chain",
        &repo,
        &script,
        Some(&format!("{ENABLE}{CHAIN}")),
        &["--tier", "default"],
        &[("OPENCODE_API_KEY", "dummy-key-206")],
    );
    run.assert_ok();
    for call in ["a1", "a2", "a3", "b1", "b2", "b3"] {
        assert_eq!(run.result(call)["status"], "ok", "{call}");
    }
    assert_eq!(run.refused_by("b4"), Some("spin-loop"));

    // The second model sees the refusal as the result of its fourth call.
    let second: Vec<&Value> = run
        .requests
        .iter()
        .filter(|r| r["model"] == "opencode-go/glm-5.3")
        .collect();
    assert_eq!(second.len(), 5, "{:?}", run.requests);
    let last = &second[4]["tool_results"][0];
    assert_eq!(last["call"], "b4");
    assert_eq!(last["status"], "refused");
    assert_refusal_text(last["output"].as_str().unwrap(), "read", "3 times");
}
