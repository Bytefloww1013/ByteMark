//! Runs the real `bytemark-review` binary with the opt-in `telemetry-log` observer: default-off
//! behavior, complete redacted trace files, path safety and non-fatal I/O failures.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");
const KEY_ENV: &str = "BYTEMARK_FAKE_PROVIDER_KEY";
const KEY: &str = "bytemark-dummy-key-106-not-a-secret";
const ANSWER: &str =
    "## Summary\nFine.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";

struct Run {
    dir: PathBuf,
    out_dir: PathBuf,
    output: Output,
}

impl Run {
    fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn outputs(&self) -> [Option<Vec<u8>>; 2] {
        ["result.json", "review-body.md"].map(|name| fs::read(self.out_dir.join(name)).ok())
    }

    fn events(&self, name: &str) -> Vec<Value> {
        fs::read_to_string(self.dir.join(name))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn trace(&self, path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn scratch() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "telemetry-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct Options<'a> {
    input: Input,
    key: bool,
    extra_args: Vec<&'a str>,
    config: Option<&'a str>,
    events_name: Option<&'a str>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options {
            input: Input::Answer(ANSWER.to_string()),
            key: false,
            extra_args: Vec::new(),
            config: None,
            events_name: None,
        }
    }
}

enum Input {
    Answer(String),
    Script(String),
}

fn run(options: Options) -> Run {
    let dir = scratch();
    let out_dir = dir.join("out");
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake"]);
    match &options.input {
        Input::Answer(text) => {
            let answer = dir.join("answer.md");
            fs::write(&answer, text).unwrap();
            cmd.arg("--fake-answer").arg(answer);
        }
        Input::Script(text) => {
            let script = dir.join("script.json");
            fs::write(&script, text).unwrap();
            cmd.arg("--fake-script").arg(script);
        }
    }
    if let Some(name) = options.events_name {
        cmd.arg("--fake-events").arg(dir.join(name));
    }
    if let Some(config) = options.config {
        let path = dir.join("operator.yaml");
        fs::write(&path, config).unwrap();
        cmd.arg("--operator-config").arg(path);
    }
    cmd.args(&options.extra_args);
    if options.key {
        cmd.env(KEY_ENV, KEY);
    } else {
        cmd.env_remove(KEY_ENV);
    }
    Run {
        dir,
        out_dir,
        output: cmd.output().unwrap(),
    }
}

const ENABLE: &str = "version: 1\nplugins:\n  observers:\n    enable: [telemetry-log]\n";

fn telemetry_path(run: &Run) -> PathBuf {
    run.out_dir.join("telemetry.jsonl")
}

#[test]
fn default_review_writes_no_telemetry_file_and_does_not_load_the_observer() {
    let run = run(Options {
        key: true,
        events_name: Some("events.jsonl"),
        ..Default::default()
    });
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert!(run.outputs()[0].is_some());
    assert!(run.outputs()[1].is_some());
    assert!(
        !telemetry_path(&run).exists(),
        "default run wrote a telemetry file"
    );
    let loaded: Vec<String> = run
        .events("events.jsonl")
        .iter()
        .filter(|e| e["event"] == "plugin_loaded")
        .map(|e| e["plugin"].as_str().unwrap().to_string())
        .collect();
    assert!(
        !loaded.contains(&"telemetry-log".to_string()),
        "default run loaded telemetry-log: {loaded:?}"
    );
    assert!(!run.stderr().contains("telemetry"), "{}", run.stderr());
}

#[test]
fn opt_in_config_writes_a_complete_redacted_chronological_trace() {
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(&repo, &[("src/lib.rs", Some("fn a() {}\n"))], "base");
    let head = git_fixture::commit(
        &repo,
        &[(
            "src/lib.rs",
            Some(&format!("fn a() {{ println!(\"{KEY}\"); }}\n")),
        )],
        "head",
    );
    let block = json!({
        "merge_risk": 2,
        "max_severity": "low",
        "findings": [{
            "id": "F1",
            "file": "src/lib.rs",
            "line": 1,
            "severity": "low",
            "title": format!("Key {KEY} in a log line"),
            "summary": format!("The change prints {KEY}."),
            "evidence": [format!("src/lib.rs:1 prints {KEY}")]
        }]
    });
    let answer = format!(
        "I read the file.\n\n## Summary\nOne leak.\n\n```opencode-review-result\n{block}\n```\n"
    );
    let script = json!({
        "skills": [{
            "profile": "default",
            "name": format!("blast-radius-{KEY}"),
            "text": format!("Never print {KEY}.")
        }],
        "turns": [
            {
                "tool_calls": [{
                    "id": "c1",
                    "tool": "read",
                    "arguments": json!({"path": "src/lib.rs", "extra": KEY}).to_string()
                }],
                "usage": {"input_tokens": 100, "output_tokens": 10, "cost": 0.5}
            },
            {
                "tool_calls": [{
                    "id": "c2",
                    "tool": "read",
                    "arguments": json!({"path": "src/lib.rs"}).to_string()
                }],
                "usage": {"input_tokens": 200, "output_tokens": 20}
            },
            {"text": answer, "usage": {"input_tokens": 300, "output_tokens": 30, "cost": 0.25}}
        ]
    });

    let out_dir = dir.join("out");
    let operator = dir.join("operator.yaml");
    fs::write(&operator, ENABLE).unwrap();
    let script_path = dir.join("script.json");
    fs::write(&script_path, script.to_string()).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_path)
        .arg("--operator-config")
        .arg(&operator)
        .arg("--repo")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .env(KEY_ENV, KEY)
        .output()
        .unwrap();
    let run = Run {
        dir: dir.clone(),
        out_dir: out_dir.clone(),
        output,
    };
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let trace_path = telemetry_path(&run);
    let text = fs::read_to_string(&trace_path).expect("telemetry trace file");
    assert!(
        !text.contains(KEY),
        "the telemetry trace holds the key: {text}"
    );
    assert!(
        text.contains("[REDACTED]"),
        "the planted key was not redacted: {text}"
    );

    let trace = run.trace(&trace_path);
    let names: Vec<&str> = trace.iter().map(|e| e["event"].as_str().unwrap()).collect();
    for name in [
        "run_started",
        "plugin_loaded",
        "skill_loaded",
        "request_sent",
        "response_received",
        "tool_called",
        "tool_result",
        "finding_produced",
        "run_finished",
    ] {
        assert!(names.contains(&name), "no `{name}` in trace: {names:?}");
    }
    assert_eq!(names.first(), Some(&"run_started"));
    assert_eq!(names.last(), Some(&"run_finished"));
    let run_id = &trace[0]["run_id"];
    assert!(run_id.is_string(), "{}", trace[0]);
    for (i, event) in trace.iter().enumerate() {
        assert_eq!(event["schema_version"], 1, "{event}");
        assert_eq!(&event["run_id"], run_id, "{event}");
        assert_eq!(event["seq"], (i + 1) as u64, "{event}");
        assert!(event["time"].as_str().unwrap().ends_with('Z'), "{event}");
    }
    let loaded: Vec<&str> = trace
        .iter()
        .filter(|e| e["event"] == "plugin_loaded")
        .map(|e| e["plugin"].as_str().unwrap())
        .collect();
    assert!(loaded.contains(&"telemetry-log"), "{loaded:?}");
    assert!(loaded.contains(&"usage-log"), "{loaded:?}");
    let skill = trace.iter().find(|e| e["event"] == "skill_loaded").unwrap();
    assert!(
        skill["skill"].as_str().unwrap().contains("[REDACTED]"),
        "{skill}"
    );
    let called: Vec<&Value> = trace
        .iter()
        .filter(|e| e["event"] == "tool_called")
        .collect();
    assert_eq!(called.len(), 2, "{called:?}");
    assert!(
        called[0]["arguments"]
            .as_str()
            .unwrap()
            .contains("[REDACTED]"),
        "{}",
        called[0]
    );
    let results: Vec<&Value> = trace
        .iter()
        .filter(|e| e["event"] == "tool_result")
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[1]["status"], "ok", "{}", results[1]);
    assert!(
        results[1]["result"]
            .as_str()
            .unwrap()
            .contains("[REDACTED]"),
        "{}",
        results[1]
    );
    let finding = trace
        .iter()
        .find(|e| e["event"] == "finding_produced")
        .unwrap();
    assert_eq!(
        finding["title"], "Key [REDACTED] in a log line",
        "{finding}"
    );
    assert!(finding["summary"].as_str().unwrap().contains("[REDACTED]"));
    assert!(
        finding["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item.as_str().unwrap().contains("[REDACTED]")),
        "{finding}"
    );
    let finished = trace.last().unwrap();
    assert_eq!(finished["event"], "run_finished");
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["input_tokens"], 600);
    assert_eq!(finished["output_tokens"], 60);
    assert_eq!(finished["cost"], 0.75);
    assert_eq!(finished["findings_kept"], 1);
}

#[test]
fn dropped_findings_and_cached_tokens_are_attributed_in_the_trace() {
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(
        &repo,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - rules: rules.yaml\n"),
            ),
            (
                "rules.yaml",
                Some(
                    "api: 1\nfilters:\n  - id: drop-low\n    paths: [\"src/**\"]\n    severities: [low]\n",
                ),
            ),
            ("src/lib.rs", Some("fn keep() {}\n")),
        ],
        "base",
    );
    let head = git_fixture::commit(
        &repo,
        &[("src/lib.rs", Some("fn keep() {}\nfn changed() {}\n"))],
        "head",
    );
    let block = json!({
        "merge_risk": 2,
        "findings": [{
            "id": "F1",
            "file": "src/lib.rs",
            "line": 1,
            "severity": "low",
            "title": "Dropped low finding",
            "summary": "Outside the diff."
        }]
    });
    let answer = format!("## Summary\nOne finding.\n\n```opencode-review-result\n{block}\n```\n");
    let script = json!({
        "turns": [{
            "text": answer,
            "usage": {
                "input_tokens": 100,
                "output_tokens": 20,
                "cost": 0.1,
                "cached_input_tokens": 60,
                "cache_creation_input_tokens": 25,
                "reasoning_tokens": 4
            }
        }]
    });
    let out_dir = dir.join("out");
    let operator = dir.join("operator.yaml");
    fs::write(&operator, ENABLE).unwrap();
    let script_path = dir.join("script.json");
    fs::write(&script_path, script.to_string()).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_path)
        .arg("--operator-config")
        .arg(&operator)
        .arg("--repo-config")
        .arg("review.yaml")
        .arg("--repo")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .output()
        .unwrap();
    let run = Run {
        dir,
        out_dir,
        output,
    };
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let trace_path = telemetry_path(&run);
    let trace = run.trace(&trace_path);
    let names: Vec<&str> = trace.iter().map(|e| e["event"].as_str().unwrap()).collect();
    assert!(names.contains(&"finding_dropped"), "{names:?}");
    assert!(!names.contains(&"finding_produced"), "{names:?}");
    let dropped = trace
        .iter()
        .find(|e| e["event"] == "finding_dropped")
        .unwrap();
    assert_eq!(dropped["filter"], "in-diff");
    assert_eq!(dropped["finding"], "F1");
    assert_eq!(dropped["file"], "src/lib.rs");
    assert_eq!(dropped["line"], 1);
    assert_eq!(dropped["severity"], "low");
    assert_eq!(dropped["title"], "Dropped low finding");
    let response = trace
        .iter()
        .find(|e| e["event"] == "response_received")
        .unwrap();
    assert_eq!(response["cached_input_tokens"], 60);
    assert_eq!(response["cache_creation_input_tokens"], 25);
    assert_eq!(response["reasoning_tokens"], 4);
    let finished = trace.last().unwrap();
    assert_eq!(finished["event"], "run_finished");
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["findings_kept"], 0);
    assert_eq!(finished["findings_dropped"]["in-diff"], 1);
    assert_eq!(finished["cached_input_tokens"], 60);
    assert_eq!(finished["cache_creation_input_tokens"], 25);
    assert_eq!(finished["reasoning_tokens"], 4);
    let stderr = run.stderr();
    assert!(
        stderr.contains("bytemark-review: findings dropped: in-diff=1"),
        "{stderr}"
    );
    assert!(
        stderr.contains("cached_input_tokens=60 cache_creation_input_tokens=25 reasoning_tokens=4"),
        "{stderr}"
    );
}

#[test]
fn provider_errors_are_redacted_in_the_telemetry_trace() {
    let script = json!({
        "turns": [
            {"error": {"class": "transient", "message": format!("upstream reset for {KEY}"), "should_retry": false}}
        ]
    });
    let run = run(Options {
        input: Input::Script(script.to_string()),
        key: true,
        config: Some(ENABLE),
        ..Default::default()
    });
    assert_eq!(run.code(), Some(1), "{}", run.stderr());
    let path = telemetry_path(&run);
    let text = fs::read_to_string(&path).expect("telemetry trace file");
    assert!(
        !text.contains(KEY),
        "the telemetry trace holds the key: {text}"
    );
    assert!(text.contains("[REDACTED]"), "{text}");
    let trace = run.trace(&path);
    let response = trace
        .iter()
        .find(|e| e["event"] == "response_received")
        .unwrap();
    assert_eq!(response["error"]["class"], "transient", "{response}");
    assert_eq!(
        response["error"]["message"], "upstream reset for [REDACTED]",
        "{response}"
    );
    let finished = trace.last().unwrap();
    assert_eq!(finished["event"], "run_finished");
    assert_eq!(finished["status"], "failed", "{finished}");
    assert!(
        finished["error"].as_str().unwrap().contains("[REDACTED]"),
        "{finished}"
    );
}

#[test]
fn cli_opt_in_path_works_and_config_disable_wins() {
    let dir = scratch();
    let trace = dir.join("custom-trace.jsonl");
    let trace_str = trace.to_str().unwrap();
    let enabled = run(Options {
        extra_args: vec!["--telemetry-log", trace_str],
        events_name: Some("events.jsonl"),
        ..Default::default()
    });
    assert_eq!(enabled.code(), Some(0), "{}", enabled.stderr());
    assert!(!telemetry_path(&enabled).exists());
    let lines = enabled.trace(&trace);
    assert_eq!(lines.first().unwrap()["event"], "run_started");
    assert_eq!(lines.last().unwrap()["event"], "run_finished");

    let dir = scratch();
    let trace = dir.join("custom-trace.jsonl");
    let trace_str = trace.to_str().unwrap();
    let disabled = run(Options {
        extra_args: vec!["--telemetry-log", trace_str],
        config: Some("version: 1\nplugins:\n  observers:\n    disable: [telemetry-log]\n"),
        ..Default::default()
    });
    assert_eq!(disabled.code(), Some(0), "{}", disabled.stderr());
    assert!(
        !trace.exists(),
        "a config disable did not win over --telemetry-log"
    );
    assert!(!telemetry_path(&disabled).exists());
}

#[test]
fn a_telemetry_path_inside_the_reviewed_repository_is_refused() {
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(&repo, &[("src/lib.rs", Some("fn a() {}\n"))], "base");
    let head = git_fixture::commit(
        &repo,
        &[("src/lib.rs", Some("fn a() {}\nfn b() {}\n"))],
        "head",
    );
    let answer = dir.join("answer.md");
    fs::write(&answer, ANSWER).unwrap();
    let operator = dir.join("operator.yaml");
    fs::write(&operator, ENABLE).unwrap();
    let out_dir = dir.join("out");
    let inside = repo.join("trace.jsonl");
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--operator-config")
        .arg(&operator)
        .arg("--telemetry-log")
        .arg(&inside)
        .arg("--repo")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .output()
        .unwrap();
    let run = Run {
        dir: dir.clone(),
        out_dir: out_dir.clone(),
        output,
    };
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert!(
        run.stderr()
            .contains("the telemetry observer is off for this run, and the review goes on"),
        "{}",
        run.stderr()
    );
    assert!(
        run.stderr()
            .contains("resolves inside the reviewed repository"),
        "{}",
        run.stderr()
    );
    assert!(
        !inside.exists(),
        "the telemetry file was created in the checkout"
    );
    assert!(run.outputs()[0].is_some());

    // A symlink outside the checkout that points at a checkout path is refused too.
    #[cfg(unix)]
    {
        let link = dir.join("link.jsonl");
        std::os::unix::fs::symlink(&inside, &link).unwrap();
        let output = Command::new(BIN)
            .arg("--out-dir")
            .arg(dir.join("out-link"))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer)
            .arg("--operator-config")
            .arg(&operator)
            .arg("--telemetry-log")
            .arg(&link)
            .arg("--repo")
            .arg(&repo)
            .arg("--base")
            .arg(&base)
            .arg("--head")
            .arg(&head)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{stderr}");
        assert!(stderr.contains("telemetry observer is off"), "{stderr}");
        assert!(
            !inside.exists(),
            "a symlinked telemetry path wrote into the checkout"
        );
    }

    // The default path inside an output directory in the checkout is refused as well.
    let repo_out = repo.join("out");
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&repo_out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--operator-config")
        .arg(&operator)
        .arg("--repo")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("resolves inside the reviewed repository"),
        "{stderr}"
    );
    assert!(!repo_out.join("telemetry.jsonl").exists());
}

#[test]
fn existing_files_and_symlink_targets_are_never_overwritten() {
    let dir = scratch();
    let trace = dir.join("existing.jsonl");
    fs::write(&trace, "keep me\n").unwrap();
    let trace_str = trace.to_str().unwrap();
    let existing = run(Options {
        extra_args: vec!["--telemetry-log", trace_str],
        ..Default::default()
    });
    assert_eq!(existing.code(), Some(0), "{}", existing.stderr());
    assert!(
        existing.stderr().contains("telemetry observer is off"),
        "{}",
        existing.stderr()
    );
    assert_eq!(fs::read_to_string(&trace).unwrap(), "keep me\n");

    #[cfg(unix)]
    {
        let dir = scratch();
        let target = dir.join("target.jsonl");
        fs::write(&target, "target data\n").unwrap();
        let link = dir.join("link.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let link_str = link.to_str().unwrap();
        let linked = run(Options {
            extra_args: vec!["--telemetry-log", link_str],
            ..Default::default()
        });
        assert_eq!(linked.code(), Some(0), "{}", linked.stderr());
        assert!(
            linked.stderr().contains("telemetry observer is off"),
            "{}",
            linked.stderr()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "target data\n");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}

#[test]
fn telemetry_io_failures_are_non_fatal_warnings() {
    let baseline = run(Options::default());
    assert_eq!(baseline.code(), Some(0), "{}", baseline.stderr());

    let dir = scratch();
    let missing_parent = dir.join("missing").join("trace.jsonl");
    let path_str = missing_parent.to_str().unwrap();
    let run = run(Options {
        extra_args: vec!["--telemetry-log", path_str],
        ..Default::default()
    });
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert_eq!(run.outputs(), baseline.outputs());
    assert!(
        run.stderr().contains(
            "warning: the telemetry observer is off for this run, and the review goes on"
        ),
        "{}",
        run.stderr()
    );
    assert!(
        run.stderr().contains("cannot create the telemetry log"),
        "{}",
        run.stderr()
    );
    assert!(!missing_parent.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_telemetry_file_cannot_stop_the_review() {
    let baseline = run(Options::default());
    assert_eq!(baseline.code(), Some(0), "{}", baseline.stderr());
    let dir = scratch();
    let answer = dir.join("answer.md");
    fs::write(&answer, ANSWER).unwrap();
    let out = dir.join("out");
    let trace = dir.join("telemetry.jsonl");
    let mut cmd = Command::new("prlimit");
    cmd.args(["--core=0", "--fsize=1024", "--", BIN])
        .arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--telemetry-log")
        .arg(&trace);
    let output = cmd.output().unwrap();
    let run = Run {
        dir,
        out_dir: out,
        output,
    };
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert_eq!(run.outputs(), baseline.outputs());
    assert!(
        run.stderr().contains(
            "warning: observer `telemetry-log` failed and gets no more events in this run; the review goes on"
        ),
        "{}",
        run.stderr()
    );
    assert_eq!(fs::metadata(&trace).unwrap().len(), 1024);
}

const REPO_ENABLE: &str = "version: 1\nplugins:\n  observers:\n    enable: [telemetry-log]\n";
const REPO_DISABLE: &str = "version: 1\nplugins:\n  observers:\n    disable: [telemetry-log]\n";

#[test]
fn repo_config_cannot_enable_telemetry_log() {
    // Base repo config cannot opt in: the merge rejects `enable` with a named error.
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(
        &repo,
        &[
            ("src/lib.rs", Some("fn a() {}\n")),
            ("review.yaml", Some(REPO_ENABLE)),
        ],
        "base with repo opt-in",
    );
    let head = git_fixture::commit(
        &repo,
        &[("src/lib.rs", Some("fn a() {}\nfn b() {}\n"))],
        "head",
    );
    let answer = dir.join("answer.md");
    fs::write(&answer, ANSWER).unwrap();
    let out_base = dir.join("out-base");
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_base)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--repo")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .args(["--repo-config", "review.yaml"])
        .env_remove(KEY_ENV)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("plugins.observers.enable[0]"),
        "error lacks the enable key path: {stderr}"
    );
    assert!(
        stderr.contains("only the operator layer"),
        "error does not name the operator-only rule: {stderr}"
    );
    assert!(!out_base.join("telemetry.jsonl").exists());
    assert!(!out_base.exists(), "invalid config created the output dir");

    // The same rejection applies when an operator selects `repo-config-source: head`.
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(&repo, &[("review.yaml", Some("version: 1\n"))], "base");
    let head = git_fixture::commit(
        &repo,
        &[("review.yaml", Some(REPO_ENABLE))],
        "head with repo opt-in",
    );
    let operator = dir.join("operator.yaml");
    fs::write(&operator, "version: 1\nrepo-config-source: head\n").unwrap();
    let answer = dir.join("answer.md");
    fs::write(&answer, ANSWER).unwrap();
    let out_head = dir.join("out-head");
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_head)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--operator-config")
        .arg(&operator)
        .arg("--repo")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .args([
            "--repo-config",
            "review.yaml",
            "--pr-author",
            "trusted",
            "--pr-from",
            "same-repo",
        ])
        .env_remove(KEY_ENV)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("plugins.observers.enable[0]"),
        "head repo error lacks the enable key path: {stderr}"
    );
    assert!(
        stderr.contains("only the operator layer"),
        "head repo error does not name the operator-only rule: {stderr}"
    );
    assert!(!out_head.join("telemetry.jsonl").exists());
    assert!(
        !out_head.exists(),
        "invalid head config created the output dir"
    );
}

#[test]
fn repo_config_disable_turns_off_operator_enabled_telemetry_log() {
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(
        &repo,
        &[
            ("src/lib.rs", Some("fn a() {}\n")),
            ("review.yaml", Some(REPO_DISABLE)),
        ],
        "base with repo disable",
    );
    let head = git_fixture::commit(
        &repo,
        &[("src/lib.rs", Some("fn a() {}\nfn b() {}\n"))],
        "head",
    );
    let answer = dir.join("answer.md");
    fs::write(&answer, ANSWER).unwrap();
    let operator = dir.join("operator.yaml");
    fs::write(&operator, ENABLE).unwrap();
    let events = dir.join("events.jsonl");
    let out_dir = dir.join("out");
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--fake-events")
        .arg(&events)
        .arg("--operator-config")
        .arg(&operator)
        .arg("--repo")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .args(["--repo-config", "review.yaml"])
        .env_remove(KEY_ENV)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(out_dir.join("result.json").exists());
    assert!(
        !out_dir.join("telemetry.jsonl").exists(),
        "repo disable did not turn off the operator-enabled observer"
    );
    let loaded: Vec<String> = fs::read_to_string(&events)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "plugin_loaded")
        .map(|event| event["plugin"].as_str().unwrap().to_string())
        .collect();
    assert!(
        !loaded.contains(&"telemetry-log".to_string()),
        "repo disable still loaded telemetry-log: {loaded:?}"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_out_dir_with_missing_dotdot_creates_nothing_in_the_checkout() {
    use std::os::unix::fs::symlink;

    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(&repo, &[("src/lib.rs", Some("fn a() {}\n"))], "base");
    let head = git_fixture::commit(
        &repo,
        &[("src/lib.rs", Some("fn a() {}\nfn b() {}\n"))],
        "head",
    );
    let link = dir.join("link-to-repo");
    symlink(&repo, &link).unwrap();
    let out_dir = link.join("new_sub").join("..").join("out2");
    let operator = dir.join("operator.yaml");
    fs::write(&operator, ENABLE).unwrap();
    let script = json!({
        "turns": [
            {"error": {"class": "transient", "message": "stop", "should_retry": false}}
        ]
    });
    let script_path = dir.join("script.json");
    fs::write(&script_path, script.to_string()).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_path)
        .arg("--operator-config")
        .arg(&operator)
        .arg("--repo")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .env_remove(KEY_ENV)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("telemetry observer is off"),
        "telemetry guard did not warn: {stderr}"
    );
    assert!(
        stderr.contains("resolves inside the reviewed repository"),
        "symlink + missing .. bypassed the guard: {stderr}"
    );
    assert!(
        !repo.join("new_sub").exists(),
        "the telemetry guard created new_sub inside the checkout"
    );
    assert!(
        !repo.join("out2").exists(),
        "the telemetry guard created out2 inside the checkout"
    );
    assert!(!repo.join("telemetry.jsonl").exists());
}

#[cfg(unix)]
#[test]
fn telemetry_path_symlink_traversal_before_missing_dotdot_is_refused() {
    use std::os::unix::fs::symlink;

    let answer_text = ANSWER.to_string();
    let run_case = |dir: &Path, repo: &Path, base: &str, head: &str, trace: &Path| {
        let answer = dir.join("answer.md");
        fs::write(&answer, &answer_text).unwrap();
        let out_dir = dir.join("out");
        let output = Command::new(BIN)
            .arg("--out-dir")
            .arg(&out_dir)
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer)
            .arg("--telemetry-log")
            .arg(trace)
            .arg("--repo")
            .arg(repo)
            .arg("--base")
            .arg(base)
            .arg("--head")
            .arg(head)
            .env_remove(KEY_ENV)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{stderr}");
        assert!(
            stderr.contains("telemetry observer is off"),
            "telemetry observer stayed on: {stderr}"
        );
        assert!(
            stderr.contains("resolves inside the reviewed repository"),
            "symlink + missing .. bypassed the guard: {stderr}"
        );
        assert!(out_dir.join("result.json").exists());
        assert!(!out_dir.join("telemetry.jsonl").exists());
        assert!(!repo.join("missing_sub").exists());
        assert!(!repo.join("escape.jsonl").exists());
    };

    // `<symlink_to_repo>/missing_sub/../escape.jsonl`.
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(&repo, &[("src/lib.rs", Some("fn a() {}\n"))], "base");
    let head = git_fixture::commit(
        &repo,
        &[("src/lib.rs", Some("fn a() {}\nfn b() {}\n"))],
        "head",
    );
    let into_repo = dir.join("into-repo");
    symlink(&repo, &into_repo).unwrap();
    let trace = into_repo
        .join("missing_sub")
        .join("..")
        .join("escape.jsonl");
    run_case(&dir, &repo, &base, &head, &trace);

    // `<symlink_to_outside>/../../<repo>/missing_sub/../escape.jsonl`: POSIX resolves the
    // symlink to its deeper target before applying the two `..` components, so the path enters
    // the checkout even though lexical normalization removes the symlink and stays outside.
    let dir = scratch();
    let repo = dir.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(&repo, &[("src/lib.rs", Some("fn a() {}\n"))], "base");
    let head = git_fixture::commit(
        &repo,
        &[("src/lib.rs", Some("fn a() {}\nfn b() {}\n"))],
        "head",
    );
    let deep = dir.join("a").join("b");
    fs::create_dir_all(&deep).unwrap();
    let into_outside = dir.join("into-outside");
    symlink(&deep, &into_outside).unwrap();
    let trace = into_outside
        .join("..")
        .join("..")
        .join("repo")
        .join("missing_sub")
        .join("..")
        .join("escape.jsonl");
    run_case(&dir, &repo, &base, &head, &trace);
}

#[test]
fn explicit_telemetry_path_in_a_new_out_dir_is_created() {
    let dir = scratch();
    let out_dir = dir.join("new_out");
    let trace = out_dir.join("custom-trace.jsonl");
    let answer = dir.join("answer.md");
    fs::write(&answer, ANSWER).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--telemetry-log")
        .arg(&trace)
        .env_remove(KEY_ENV)
        .output()
        .unwrap();
    let run = Run {
        dir,
        out_dir,
        output,
    };
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert!(run.outputs()[0].is_some());
    let lines = run.trace(&trace);
    assert_eq!(lines.first().unwrap()["event"], "run_started");
    assert_eq!(lines.last().unwrap()["event"], "run_finished");
}

/// One review of a two-commit repository with a fake script, for the #203 trace settings.
struct Review<'a> {
    /// Files of the base commit, beside `src/lib.rs`.
    base_files: Vec<(&'a str, String)>,
    script: Value,
    operator: Option<String>,
    /// The repo `review.yaml` at the base commit.
    repo_config: Option<&'a str>,
}

impl Review<'_> {
    fn run(&self) -> Run {
        self.run_with_key(None)
    }

    /// Runs the review with `key` as the provider key, which the kernel holds as a secret.
    fn run_with_key(&self, key: Option<&str>) -> Run {
        self.launch(key, false)
    }

    /// Runs the review on the bundled `default` review profile, as the Action routes it, so that
    /// the opt-in `refuter` pass applies.
    fn run_on_the_default_profile(&self) -> Run {
        self.launch(None, true)
    }

    fn launch(&self, key: Option<&str>, on_profile: bool) -> Run {
        let dir = scratch();
        // The bundle is this checkout, which must not contain the reviewed repository.
        let outside = on_profile.then(|| tempfile::tempdir().unwrap());
        let repo = match &outside {
            Some(tmp) => fs::canonicalize(tmp.path()).unwrap().join("repo"),
            None => dir.join("repo"),
        };
        git_fixture::init(&repo);
        let mut files: Vec<(&str, Option<&str>)> = vec![("src/lib.rs", Some("fn a() {}\n"))];
        files.extend(self.base_files.iter().map(|(p, t)| (*p, Some(t.as_str()))));
        if let Some(repo_config) = self.repo_config {
            files.push(("review.yaml", Some(repo_config)));
        }
        let base = git_fixture::commit(&repo, &files, "base");
        let head = git_fixture::commit(
            &repo,
            &[("src/lib.rs", Some("fn a() {}\nfn b() {}\n"))],
            "head",
        );
        let script = dir.join("script.json");
        fs::write(&script, self.script.to_string()).unwrap();
        let out_dir = dir.join("out");
        let mut cmd = Command::new(BIN);
        cmd.arg("--out-dir")
            .arg(&out_dir)
            .args(["--provider", "fake", "--fake-script"])
            .arg(&script)
            .arg("--repo")
            .arg(&repo)
            .arg("--base")
            .arg(&base)
            .arg("--head")
            .arg(&head);
        match key {
            Some(key) => cmd.env(KEY_ENV, key),
            None => cmd.env_remove(KEY_ENV),
        };
        if let Some(operator) = &self.operator {
            let path = dir.join("operator.yaml");
            fs::write(&path, operator).unwrap();
            cmd.arg("--operator-config").arg(path);
        }
        if self.repo_config.is_some() {
            cmd.args(["--repo-config", "review.yaml"]);
        }
        if on_profile {
            let route = dir.join("route.json");
            let profile = json!({
                "skip": false,
                "primary_workflow": "default",
                "door": "two-way-door",
                "model_tier": "default",
            });
            fs::write(&route, profile.to_string()).unwrap();
            cmd.arg("--route")
                .arg(&route)
                .arg("--bundle-dir")
                .arg(repo_root());
        }
        let output = cmd.output().unwrap();
        Run {
            dir,
            out_dir,
            output,
        }
    }
}

/// `ENABLE` plus a `settings.telemetry-log` block.
fn enable_with(settings: &str) -> String {
    format!("{ENABLE}settings:\n  telemetry-log:\n{settings}")
}

/// A script that loads one skill, reads a file that names it, and reports one finding.
fn skill_script() -> Value {
    let block = json!({
        "merge_risk": 2,
        "max_severity": "low",
        "findings": [{
            "id": "F1",
            "file": "src/lib.rs",
            "line": 1,
            "severity": "low",
            "title": "A new function",
            "summary": "The change adds b.",
            "evidence": ["src/lib.rs:2 adds b"]
        }]
    });
    json!({
        "skills": [{"profile": "default", "name": "trace-check", "text": "Read the notes."}],
        "turns": [
            {
                "tool_calls": [{
                    "id": "c1",
                    "tool": "read",
                    "arguments": json!({"path": "trace-check/notes.md"}).to_string()
                }],
                "usage": {"input_tokens": 100, "output_tokens": 10}
            },
            {
                "text": format!("## Summary\nOne.\n\n```opencode-review-result\n{block}\n```\n"),
                "usage": {"input_tokens": 200, "output_tokens": 20}
            }
        ]
    })
}

fn skill_review(operator: Option<String>) -> Review<'static> {
    Review {
        base_files: vec![("trace-check/notes.md", "Notes.\n".to_string())],
        script: skill_script(),
        operator,
        repo_config: None,
    }
}

#[test]
fn the_summary_level_trace_holds_no_tool_or_finding_text() {
    let run = skill_review(Some(enable_with("    level: summary\n"))).run();
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert!(
        run.stderr()
            .contains("settings.telemetry-log.level: summary"),
        "{}",
        run.stderr()
    );
    let trace = run.trace(&telemetry_path(&run));
    let find = |name: &str| trace.iter().find(|e| e["event"] == name).unwrap();
    assert!(find("tool_called").get("arguments").is_none(), "{trace:?}");
    assert!(find("tool_result").get("result").is_none(), "{trace:?}");
    let finding = find("finding_produced");
    assert_eq!(finding["title"], "A new function");
    assert!(finding.get("summary").is_none() && finding.get("evidence").is_none());
    assert!(find("run_finished").get("skills_applied").is_none());
    for (i, event) in trace.iter().enumerate() {
        assert_eq!(event["seq"], (i + 1) as u64, "{event}");
    }
}

#[test]
fn the_full_level_trace_records_that_a_loaded_skill_was_applied() {
    for operator in [ENABLE.to_string(), enable_with("    level: full\n")] {
        let run = skill_review(Some(operator)).run();
        assert_eq!(run.code(), Some(0), "{}", run.stderr());
        let trace = run.trace(&telemetry_path(&run));
        let called = trace.iter().find(|e| e["event"] == "tool_called").unwrap();
        assert_eq!(called["arguments"], r#"{"path":"trace-check/notes.md"}"#);
        let finished = trace.last().unwrap();
        assert_eq!(finished["event"], "run_finished");
        assert_eq!(
            finished["skills_applied"],
            json!([{"skill": "trace-check", "applied": true, "evidence": [called["seq"]]}])
        );
    }
}

#[test]
fn findings_are_the_same_with_the_trace_off_at_summary_and_at_full() {
    let off = skill_review(None).run();
    assert_eq!(off.code(), Some(0), "{}", off.stderr());
    assert!(!telemetry_path(&off).exists());
    let expected = off.outputs();
    assert!(expected.iter().all(Option::is_some));
    for level in ["summary", "full"] {
        let run = skill_review(Some(enable_with(&format!("    level: {level}\n")))).run();
        assert_eq!(run.code(), Some(0), "{}", run.stderr());
        assert!(telemetry_path(&run).exists());
        assert_eq!(run.outputs(), expected, "the outputs differ at {level}");
    }
}

#[test]
fn repo_config_may_lower_the_trace_level_and_cap_but_never_raise_them() {
    let lower = Review {
        repo_config: Some(
            "version: 1\nsettings:\n  telemetry-log:\n    level: summary\n    max-file-bytes: 70000\n",
        ),
        ..skill_review(Some(ENABLE.to_string()))
    }
    .run();
    assert_eq!(lower.code(), Some(0), "{}", lower.stderr());
    let trace = lower.trace(&telemetry_path(&lower));
    let called = trace.iter().find(|e| e["event"] == "tool_called").unwrap();
    assert!(called.get("arguments").is_none(), "{called}");

    for (repo, key) in [
        (
            "version: 1\nsettings:\n  telemetry-log:\n    level: full\n",
            "settings.telemetry-log.level",
        ),
        (
            "version: 1\nsettings:\n  telemetry-log:\n    max-file-bytes: 30000000\n",
            "settings.telemetry-log.max-file-bytes",
        ),
    ] {
        let raise = Review {
            repo_config: Some(repo),
            ..skill_review(Some(enable_with(
                "    level: summary\n    max-file-bytes: 1000000\n",
            )))
        }
        .run();
        assert_ne!(raise.code(), Some(0), "{key} was raised by repo config");
        let stderr = raise.stderr();
        assert!(stderr.contains(key), "{stderr}");
        assert!(stderr.contains("may only lower"), "{stderr}");
        assert!(!telemetry_path(&raise).exists());
    }
}

#[test]
fn a_trace_file_cap_below_the_minimum_is_a_config_error() {
    let run = skill_review(Some(enable_with("    max-file-bytes: 65535\n"))).run();
    assert_ne!(run.code(), Some(0));
    let stderr = run.stderr();
    assert!(
        stderr.contains("settings.telemetry-log.max-file-bytes"),
        "{stderr}"
    );
    assert!(stderr.contains("at least 65536 bytes"), "{stderr}");
}

#[test]
fn the_trace_file_stays_within_its_cap_and_counts_what_it_dropped() {
    const CAP: u64 = 65536;
    let calls: Vec<Value> = (0..40)
        .map(|i| {
            json!({
                "id": format!("c{i}"),
                "tool": "read",
                "arguments": json!({"path": "big.txt"}).to_string()
            })
        })
        .collect();
    let script = json!({
        "turns": [
            {"tool_calls": calls, "usage": {"input_tokens": 100, "output_tokens": 10}},
            {"text": ANSWER, "usage": {"input_tokens": 200, "output_tokens": 20}}
        ]
    });
    let review = |operator: Option<String>| Review {
        base_files: vec![("big.txt", "0123456789abcdef\n".repeat(400))],
        script: script.clone(),
        operator,
        repo_config: None,
    };
    let run = review(Some(enable_with(&format!("    max-file-bytes: {CAP}\n")))).run();
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let path = telemetry_path(&run);
    let size = fs::metadata(&path).unwrap().len();
    assert!(
        size <= CAP,
        "the trace is {size} bytes, over its {CAP}-byte cap"
    );
    let trace = run.trace(&path);
    let capped = trace.last().unwrap();
    assert_eq!(capped["event"], "trace_capped", "{capped}");
    assert_eq!(capped["max_file_bytes"], CAP);
    assert!(
        capped["events_text_dropped"].as_u64().unwrap() > 0,
        "{capped}"
    );
    let finished = &trace[trace.len() - 2];
    assert_eq!(finished["event"], "run_finished");
    assert_eq!(capped["seq"], finished["seq"].as_u64().unwrap() + 1);
    let written = (trace.len() - 1) as u64;
    assert_eq!(
        capped["events_dropped"].as_u64().unwrap(),
        finished["seq"].as_u64().unwrap() - written
    );

    // The cap changes the trace, never the review.
    let off = review(None).run();
    assert_eq!(off.code(), Some(0), "{}", off.stderr());
    assert_eq!(run.outputs(), off.outputs());
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("resolve ByteMark repository root")
}

/// What `python3 -m bytemark.run_trace score` reports for the trace at `path`.
fn python_score(path: &Path) -> Value {
    let out = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(repo_root())
        .args(["-m", "bytemark.run_trace", "score"])
        .arg(path)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "score failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn the_python_scorer_reads_a_trace_this_writer_just_wrote() {
    let run = skill_review(Some(enable_with("    level: full\n"))).run();
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let score = python_score(&telemetry_path(&run));
    assert_eq!(score["requests"], 2, "{score}");
    assert_eq!(score["input_tokens"], 300, "{score}");
    assert_eq!(score["output_tokens"], 20 + 10, "{score}");
    assert_eq!(score["tools"], json!({"read": 1}), "{score}");
    assert_eq!(score["status"], "ok", "{score}");
    assert_eq!(score["trace_capped"], Value::Null, "{score}");

    // A capped trace has gaps in `seq` and `full` events without their text. The scorer reads
    // it, and takes the token totals from `run_finished`.
    let calls: Vec<Value> = (0..150)
        .map(|i| {
            json!({
                "id": format!("c{i}"),
                "tool": "read",
                "arguments": json!({"path": "big.txt"}).to_string()
            })
        })
        .collect();
    let run = Review {
        base_files: vec![("big.txt", "0123456789abcdef\n".repeat(60))],
        script: json!({
            "turns": [
                {"tool_calls": calls, "usage": {"input_tokens": 100, "output_tokens": 10}},
                {"text": ANSWER, "usage": {"input_tokens": 200, "output_tokens": 20}}
            ]
        }),
        operator: Some(enable_with("    level: full\n    max-file-bytes: 65536\n")),
        repo_config: None,
    }
    .run();
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let path = telemetry_path(&run);
    let trace = run.trace(&path);
    let seqs: Vec<u64> = trace.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(
        seqs.windows(2).any(|w| w[1] > w[0] + 1),
        "no gap in seq: {seqs:?}"
    );
    assert!(
        trace
            .iter()
            .any(|e| e["event"] == "tool_result" && e.get("result").is_none()),
        "no event lost its text"
    );
    let finished = trace.iter().find(|e| e["event"] == "run_finished").unwrap();
    let capped = trace.last().unwrap();
    assert_eq!(capped["event"], "trace_capped", "{capped}");
    let kept_input: u64 = trace
        .iter()
        .filter(|e| e["event"] == "response_received")
        .map(|e| e["input_tokens"].as_u64().unwrap())
        .sum();
    assert!(
        kept_input < 300,
        "the cap kept every response: {kept_input}"
    );
    let score = python_score(&path);
    assert_eq!(score["input_tokens"], finished["input_tokens"], "{score}");
    assert_eq!(score["input_tokens"], 300, "{score}");
    assert_eq!(score["output_tokens"], 30, "{score}");
    assert_eq!(
        score["trace_capped"],
        json!({
            "events_text_dropped": capped["events_text_dropped"],
            "events_dropped": capped["events_dropped"]
        }),
        "{score}"
    );
    assert_eq!(score["status"], "ok", "{score}");
}

/// The answers of a reviewer pass with two findings and of a `refuter` pass that upholds F1 and
/// refutes F2. The title and summary of F2 hold `token`.
fn refuter_answers(token: &str) -> (String, String) {
    let upheld = json!({
        "id": "F1", "file": "src/lib.rs", "line": 2, "severity": "medium",
        "title": "Upheld", "summary": "Kept."
    });
    let refuted = json!({
        "id": "F2", "file": "src/lib.rs", "line": 2, "severity": "low",
        "title": format!("Leaks {token}"), "summary": format!("Uses {token}.")
    });
    let answer = |findings: Value| {
        let block = json!({"merge_risk": 3, "max_severity": "medium", "findings": findings});
        format!("## Summary\nOne.\n\n```opencode-review-result\n{block}\n```\n")
    };
    (answer(json!([upheld, refuted])), answer(json!([upheld])))
}

/// `ENABLE` with the `refuter` pass on and the trace at `level`.
fn refuter_on_at(level: &str) -> String {
    format!("{ENABLE}settings:\n  refuter: true\n  telemetry-log:\n    level: {level}\n")
}

#[test]
fn a_refuter_run_is_redacted_at_full_has_no_refuter_text_at_summary_and_scores_every_request() {
    // Built at run time, so the source holds no token-shaped literal.
    let token = format!("ghp_{}", "Zq7".repeat(9));
    let body = &token["ghp_".len()..];
    let (primary, refuter) = refuter_answers(&token);
    // The reviewer answers, then the refuter reads a file that holds the token and answers.
    let review = |level: &str| Review {
        base_files: vec![("config.env", format!("TOKEN={token}\n"))],
        script: json!({
            "turns": [
                {"text": primary, "usage": {"input_tokens": 100, "output_tokens": 20}},
                {
                    "tool_calls": [{
                        "id": "c1",
                        "tool": "read",
                        "arguments": json!({"path": "config.env"}).to_string()
                    }],
                    "usage": {"input_tokens": 30, "output_tokens": 3}
                },
                {"text": refuter, "usage": {"input_tokens": 40, "output_tokens": 5}}
            ]
        }),
        operator: Some(refuter_on_at(level)),
        repo_config: None,
    };

    let run = review("full").run_on_the_default_profile();
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let path = telemetry_path(&run);
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.contains(body), "the trace holds the token: {text}");
    let trace = run.trace(&path);
    let dropped: Vec<&Value> = trace
        .iter()
        .filter(|e| e["event"] == "finding_dropped")
        .collect();
    assert_eq!(dropped.len(), 1, "{trace:?}");
    assert_eq!(dropped[0]["filter"], "refuter", "{}", dropped[0]);
    assert_eq!(dropped[0]["finding"], "F2", "{}", dropped[0]);
    assert_eq!(dropped[0]["title"], "Leaks [REDACTED]", "{}", dropped[0]);
    let result = trace.iter().find(|e| e["event"] == "tool_result").unwrap();
    assert!(
        result["result"]
            .as_str()
            .unwrap()
            .contains("TOKEN=[REDACTED]"),
        "{result}"
    );
    let finished = trace.iter().find(|e| e["event"] == "run_finished").unwrap();
    assert_eq!(finished["findings_dropped"]["refuter"], 1, "{finished}");
    // Every request counts, the refuter's two included.
    let score = python_score(&path);
    assert_eq!(score["requests"], 3, "{score}");
    assert_eq!(score["input_tokens"], 100 + 30 + 40, "{score}");
    assert_eq!(score["output_tokens"], 20 + 3 + 5, "{score}");
    assert_eq!(score["input_tokens"], finished["input_tokens"], "{score}");
    assert_eq!(score["tools"], json!({"read": 1}), "{score}");

    let run = review("summary").run_on_the_default_profile();
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let path = telemetry_path(&run);
    let text = fs::read_to_string(&path).unwrap();
    for absent in [body, "Leaks", "TOKEN="] {
        assert!(!text.contains(absent), "the trace holds {absent}: {text}");
    }
    let trace = run.trace(&path);
    let dropped = trace
        .iter()
        .find(|e| e["event"] == "finding_dropped")
        .unwrap();
    assert_eq!(dropped["filter"], "refuter", "{dropped}");
    assert!(dropped.get("title").is_none(), "{dropped}");
    for event in trace
        .iter()
        .filter(|e| e["event"] == "tool_called" || e["event"] == "tool_result")
    {
        assert!(
            event.get("arguments").is_none() && event.get("result").is_none(),
            "{event}"
        );
    }
    assert_eq!(python_score(&path)["requests"], 3);

    // A capped trace: the reviewer reads one file 150 times, so the trace passes its 64 KiB cap.
    // The score takes its token totals, the refuter's included, from `run_finished`.
    let calls: Vec<Value> = (0..150)
        .map(|i| {
            json!({
                "id": format!("c{i}"),
                "tool": "read",
                "arguments": json!({"path": "big.txt"}).to_string()
            })
        })
        .collect();
    let run = Review {
        base_files: vec![("big.txt", "0123456789abcdef\n".repeat(60))],
        script: json!({
            "turns": [
                {"tool_calls": calls, "usage": {"input_tokens": 100, "output_tokens": 10}},
                {"text": primary, "usage": {"input_tokens": 200, "output_tokens": 20}},
                {"text": refuter, "usage": {"input_tokens": 40, "output_tokens": 5}}
            ]
        }),
        operator: Some(format!(
            "{}    max-file-bytes: 65536\n",
            refuter_on_at("full")
        )),
        repo_config: None,
    }
    .run_on_the_default_profile();
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let path = telemetry_path(&run);
    let trace = run.trace(&path);
    assert_eq!(trace.last().unwrap()["event"], "trace_capped");
    let finished = trace.iter().find(|e| e["event"] == "run_finished").unwrap();
    assert_eq!(finished["findings_dropped"]["refuter"], 1, "{finished}");
    let kept_input: u64 = trace
        .iter()
        .filter(|e| e["event"] == "response_received")
        .map(|e| e["input_tokens"].as_u64().unwrap())
        .sum();
    assert!(
        kept_input < 340,
        "the cap kept every response: {kept_input}"
    );
    let score = python_score(&path);
    assert_eq!(score["input_tokens"], 100 + 200 + 40, "{score}");
    assert_eq!(score["output_tokens"], 10 + 20 + 5, "{score}");
    assert_eq!(score["input_tokens"], finished["input_tokens"], "{score}");
}

#[test]
fn a_secret_the_kernel_never_held_is_redacted_in_the_trace_file() {
    // Built at run time, so the source holds no token-shaped literal.
    let token = format!("ghp_{}", "Zq7".repeat(9));
    let review = Review {
        base_files: vec![("config.env", format!("TOKEN={token}\n"))],
        script: json!({
            "turns": [
                {
                    "tool_calls": [{
                        "id": "c1",
                        "tool": "read",
                        "arguments": json!({"path": "config.env"}).to_string()
                    }],
                    "usage": {"input_tokens": 100, "output_tokens": 10}
                },
                {"text": ANSWER, "usage": {"input_tokens": 200, "output_tokens": 20}}
            ]
        }),
        operator: Some(ENABLE.to_string()),
        repo_config: None,
    };
    let run = review.run();
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let text = fs::read_to_string(telemetry_path(&run)).unwrap();
    assert!(!text.contains(&token), "the trace holds the token: {text}");
    let trace = run.trace(&telemetry_path(&run));
    let result = trace.iter().find(|e| e["event"] == "tool_result").unwrap();
    assert!(
        result["result"]
            .as_str()
            .unwrap()
            .contains("TOKEN=[REDACTED]"),
        "{result}"
    );
}

#[test]
fn a_token_a_lowered_output_bound_cuts_after_a_held_secret_leaves_no_part_of_its_body() {
    // Built at run time, so the source holds no token-shaped literal. The kernel removes the
    // held key, measures, cuts the result at the bound `k` bytes into the token, then appends
    // its note. The held key is longer than `[REDACTED]`, so a writer that counted the cut on
    // the text before the kernel's redaction would miss the token.
    let token = format!("ghp_{}", "Zq7".repeat(9));
    let (bound, k) = (200, 10);
    // `read` prints `1: ` before the line.
    let pad = "a".repeat(bound - k - "1: ".len() - "[REDACTED] ".len() - 1);
    let review = Review {
        base_files: vec![(
            "config.env",
            format!("{KEY} {pad} {token}{}\n", "z".repeat(200)),
        )],
        script: json!({
            "turns": [
                {
                    "tool_calls": [{
                        "id": "c1",
                        "tool": "read",
                        "arguments": json!({"path": "config.env"}).to_string()
                    }],
                    "usage": {"input_tokens": 100, "output_tokens": 10}
                },
                {"text": ANSWER, "usage": {"input_tokens": 200, "output_tokens": 20}}
            ]
        }),
        operator: Some(format!(
            "{ENABLE}settings:\n  output-bounds:\n    read: {bound}\n"
        )),
        repo_config: None,
    };
    let run = review.run_with_key(Some(KEY));
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let text = fs::read_to_string(telemetry_path(&run)).unwrap();
    assert!(
        !text.contains("Zq7"),
        "the trace holds part of the token: {text}"
    );
    assert!(!text.contains(KEY), "the trace holds the held key: {text}");
    let trace = run.trace(&telemetry_path(&run));
    let result = trace.iter().find(|e| e["event"] == "tool_result").unwrap();
    let bytes = result["bytes"].as_u64().unwrap();
    let bytes_cut = result["bytes_cut"].as_u64().unwrap();
    assert!(bytes_cut > 0, "{result}");
    assert_eq!(bytes - bytes_cut, bound as u64, "{result}");
    let got = result["result"].as_str().unwrap();
    assert!(
        got.starts_with(&format!("1: [REDACTED] {pad} [REDACTED]\n")),
        "{got}"
    );
}

#[test]
fn a_token_the_event_text_bound_cuts_leaves_no_part_of_its_body_in_the_trace() {
    // Built at run time, so the source holds no token-shaped literal. The kernel bounds each
    // text field before the writer sees it; the writer redacts a token that runs into the cut.
    let token = format!("ghp_{}", "Zq7".repeat(9));
    let limit = 4096;
    let prefix = r#"{"path":"config.env","note":""#;
    // The bound falls after `k` bytes of the token: in its prefix, in its body, or after it.
    let splits = [1, 4, 5, 12, 23, 24, token.len()];
    let calls: Vec<Value> = splits
        .iter()
        .map(|k| {
            let pad = format!("{} ", "a".repeat(limit - prefix.len() - k - 1));
            json!({
                "id": format!("c{k}"),
                "tool": "read",
                "arguments": format!(r#"{prefix}{pad}{token} tail"}}"#)
            })
        })
        .collect();
    let review = Review {
        base_files: vec![("config.env", "plain\n".to_string())],
        script: json!({
            "turns": [
                {"tool_calls": calls, "usage": {"input_tokens": 100, "output_tokens": 10}},
                {"text": ANSWER, "usage": {"input_tokens": 200, "output_tokens": 20}}
            ]
        }),
        operator: Some(ENABLE.to_string()),
        repo_config: None,
    };
    let run = review.run();
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let text = fs::read_to_string(telemetry_path(&run)).unwrap();
    assert!(
        !text.contains("Zq7"),
        "the trace holds part of the token: {text}"
    );
    let trace = run.trace(&telemetry_path(&run));
    for k in splits {
        let called = trace
            .iter()
            .find(|e| e["event"] == "tool_called" && e["call"] == format!("c{k}"))
            .unwrap();
        assert!(
            called["text_cut"]["arguments"].as_u64().unwrap() > 0,
            "{called}"
        );
        let pad = format!("{} ", "a".repeat(limit - prefix.len() - k - 1));
        // A marker longer than the part it replaces moves left over the text before it.
        let room = limit - "[REDACTED]".len();
        let head = format!("{prefix}{pad}");
        let want = if k <= 4 {
            format!("{prefix}{pad}{}", &token[..k])
        } else {
            format!("{}[REDACTED]", &head[..head.len().min(room)])
        };
        assert_eq!(called["arguments"], want.as_str(), "cut after {k} bytes");
    }
}
