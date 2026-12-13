//! Runs the real `bytemark-review` binary on the fake provider.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

struct Run {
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

    fn assert_wrote_nothing(&self) {
        assert!(
            !self.out_dir.join("result.json").exists(),
            "result.json exists after a failed run"
        );
        assert!(
            !self.out_dir.join("review-body.md").exists(),
            "review-body.md exists after a failed run"
        );
    }
}

fn scratch() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "review-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn review(answer: &str) -> Run {
    review_into(&scratch().join("out"), answer)
}

/// Runs a review that writes into `out_dir`. The answer file goes beside it.
fn review_into(out_dir: &Path, answer: &str) -> Run {
    let answer_file = out_dir.with_extension("answer.md");
    fs::write(&answer_file, answer).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(out_dir)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .output()
        .unwrap();
    Run {
        out_dir: out_dir.to_path_buf(),
        output,
    }
}

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn with_block(block: &str) -> String {
    format!(
        "I read the diff first.\n\n## Summary\nThe change renames one helper.\n\n```opencode-review-result\n{block}\n```\n"
    )
}

const GOOD_BLOCK: &str = r#"{
  "merge_risk": 2,
  "max_severity": "low",
  "verdict": "MERGE_WITH_NOTES",
  "blast_radius": {"reach": "local", "safety_fact": "Only one caller.", "proof_step": 4, "proven": true},
  "risk_breakdown": {"blast_radius": 1, "finding_severity": 2, "reversibility": 1, "verification": 2, "scope_alignment": 1},
  "findings": [
    {"id": "F1", "file": "src/lib.rs", "line": 3, "end_line": 5, "severity": "low", "confidence": "high",
     "title": "Old name stays in a comment", "summary": "A comment names the old helper. Fix: rename it.",
     "evidence": ["src/lib.rs:4"]}
  ],
  "resolved_findings": [],
  "cleared": ["Callers"],
  "not_checked": ["Docs"]
}"#;

#[test]
fn a_review_writes_the_result_and_the_body() {
    let run = review(&with_block(GOOD_BLOCK));
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());

    let body = fs::read_to_string(run.out_dir.join("review-body.md")).unwrap();
    assert_eq!(body, "## Summary\nThe change renames one helper.\n");

    let result: Value =
        serde_json::from_str(&fs::read_to_string(run.out_dir.join("result.json")).unwrap())
            .unwrap();
    let block: Value = serde_json::from_str(GOOD_BLOCK).unwrap();
    let mut without_version = result.as_object().unwrap().clone();
    without_version.remove("schema_version");
    assert_eq!(
        Value::Object(without_version),
        block,
        "the sink changed the block's keys"
    );
}

#[test]
fn the_sink_output_passes_the_shared_schema_and_carries_schema_version_1() {
    let run = review(&with_block(GOOD_BLOCK));
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let result: Value =
        serde_json::from_str(&fs::read_to_string(run.out_dir.join("result.json")).unwrap())
            .unwrap();

    // The shared schema describes only the model's block, so `schema_version` is checked alone.
    assert_eq!(result["schema_version"], Value::from(1));
    let mut block = result.as_object().unwrap().clone();
    block.remove("schema_version");
    assert_eq!(plugin_schema::validate_block(&Value::Object(block)), Ok(()));
}

#[test]
fn a_minimal_block_keeps_only_its_own_keys() {
    let run = review(&with_block(r#"{"merge_risk":1}"#));
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let result: Value =
        serde_json::from_str(&fs::read_to_string(run.out_dir.join("result.json")).unwrap())
            .unwrap();
    assert_eq!(
        result,
        serde_json::json!({"merge_risk": 1, "schema_version": 1})
    );
}

#[test]
fn an_answer_without_a_result_block_fails_and_writes_nothing() {
    let run = review("## Summary\nLooks fine.\n");
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    assert!(
        run.stderr()
            .contains("no closed opencode-review-result block"),
        "{}",
        run.stderr()
    );
    run.assert_wrote_nothing();
}

#[test]
fn a_block_that_breaks_the_schema_fails_and_writes_nothing() {
    let run = review(&with_block(r#"{"merge_risk":99,"findings":[]}"#));
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    assert!(
        run.stderr().contains("shared result-block schema"),
        "{}",
        run.stderr()
    );
    run.assert_wrote_nothing();

    let run = review(&with_block(r#"{"merge_risk":1,"surprise":true}"#));
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    run.assert_wrote_nothing();
}

#[test]
fn a_block_that_is_not_json_fails_and_writes_nothing() {
    let run = review(&with_block("{\"merge_risk\": 1,"));
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    assert!(run.stderr().contains("not valid JSON"), "{}", run.stderr());
    run.assert_wrote_nothing();
}

#[test]
fn end_line_below_line_fails_the_finding_contract_before_any_sink() {
    let block = r#"{"merge_risk":2,"findings":[{"id":"F1","file":"a.rs","line":9,"end_line":4,"severity":"low","title":"T","summary":"S."}]}"#;
    let run = review(&with_block(block));
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    assert!(
        run.stderr().contains("Finding contract")
            && run.stderr().contains("end_line 4, lower than its line 9"),
        "{}",
        run.stderr()
    );
    run.assert_wrote_nothing();
}

#[test]
fn invalid_arguments_exit_2() {
    for args in [
        vec!["--provider", "fake"],
        vec!["--out-dir", "x"],
        vec!["--out-dir", "x", "--provider", "fake", "--bogus"],
        vec!["--out-dir", "x", "--out-dir", "y", "--provider", "fake"],
    ] {
        let output = Command::new(BIN).args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "args {args:?}");
    }
}

#[test]
fn an_unknown_provider_exits_2_and_writes_nothing() {
    let dir = scratch();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(dir.join("out"))
        .args(["--provider", "nope"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no provider has the id `nope`"));
    assert!(!dir.join("out").exists());
}

#[test]
fn an_output_directory_that_cannot_be_created_exits_2_and_writes_nothing() {
    let dir = scratch();
    let answer_file = dir.join("answer.md");
    fs::write(&answer_file, with_block(GOOD_BLOCK)).unwrap();
    let blocker = dir.join("not-a-dir");
    fs::write(&blocker, "file").unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(blocker.join("out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("plugin `json-file`: config error: cannot create"),
        "{stderr}"
    );
    assert!(!blocker.join("out").exists());
}

fn finding_with_file(file: &str) -> String {
    with_block(&format!(
        r#"{{"merge_risk":2,"findings":[{{"id":"F1","file":{},"severity":"low","title":"T","summary":"S."}}]}}"#,
        serde_json::to_string(file).unwrap()
    ))
}

#[test]
fn a_finding_file_outside_the_repo_fails_the_contract_and_writes_nothing() {
    for (file, problem) in [
        ("/tmp/file", "which is absolute"),
        ("../outside", "which has a `..` segment"),
        ("", "which is empty"),
        ("src/../../other", "which has a `..` segment"),
        ("src/a\0.rs", "which holds a NUL byte"),
    ] {
        let run = review(&finding_with_file(file));
        assert_eq!(run.code(), Some(1), "{file:?}: {}", run.stderr());
        assert!(
            run.stderr().contains("Finding contract") && run.stderr().contains(problem),
            "{file:?}: {}",
            run.stderr()
        );
        run.assert_wrote_nothing();
    }
    let run = review(&finding_with_file("valid.rs"));
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
}

#[test]
fn a_reused_output_directory_exits_2_and_keeps_the_earlier_files() {
    for second_answer in [with_block(r#"{"merge_risk":1}"#), "invalid".to_string()] {
        let out_dir = scratch().join("out");
        let first = review_into(&out_dir, &with_block(GOOD_BLOCK));
        assert_eq!(first.code(), Some(0), "stderr: {}", first.stderr());
        let result = fs::read(out_dir.join("result.json")).unwrap();
        let body = fs::read(out_dir.join("review-body.md")).unwrap();

        let second = review_into(&out_dir, &second_answer);
        assert_eq!(second.code(), Some(2), "stderr: {}", second.stderr());
        assert!(
            second
                .stderr()
                .contains("already exists. Use a fresh output directory for each review"),
            "{}",
            second.stderr()
        );
        assert_eq!(fs::read(out_dir.join("result.json")).unwrap(), result);
        assert_eq!(fs::read(out_dir.join("review-body.md")).unwrap(), body);
        assert_eq!(names(&out_dir), ["result.json", "review-body.md"]);
    }
}

#[test]
fn either_output_name_in_any_form_makes_the_directory_reused() {
    for (name, as_dir) in [
        ("result.json", false),
        ("review-body.md", false),
        ("result.json", true),
        ("review-body.md", true),
    ] {
        let out_dir = scratch().join("out");
        fs::create_dir(&out_dir).unwrap();
        let taken = out_dir.join(name);
        if as_dir {
            fs::create_dir(&taken).unwrap();
        } else {
            fs::write(&taken, "earlier").unwrap();
        }
        let run = review_into(&out_dir, &with_block(GOOD_BLOCK));
        assert_eq!(run.code(), Some(2), "{name}: {}", run.stderr());
        assert!(
            run.stderr().contains("fresh output directory"),
            "{}",
            run.stderr()
        );
        assert_eq!(names(&out_dir), [name], "{name}");
        if !as_dir {
            assert_eq!(fs::read_to_string(&taken).unwrap(), "earlier");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_dangling_symlink_at_an_output_name_is_refused_and_never_followed() {
    let dir = scratch();
    let out_dir = dir.join("out");
    fs::create_dir(&out_dir).unwrap();
    let target = dir.join("elsewhere.json");
    std::os::unix::fs::symlink(&target, out_dir.join("result.json")).unwrap();
    let run = review_into(&out_dir, &with_block(GOOD_BLOCK));
    assert_eq!(run.code(), Some(2), "stderr: {}", run.stderr());
    assert!(!target.exists(), "the run wrote through the symlink");
    assert_eq!(names(&out_dir), ["result.json"]);
}

#[test]
fn an_existing_empty_directory_takes_the_review() {
    let out_dir = scratch().join("out");
    fs::create_dir(&out_dir).unwrap();
    let run = review_into(&out_dir, &with_block(GOOD_BLOCK));
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    assert_eq!(names(&out_dir), ["result.json", "review-body.md"]);
}

#[cfg(unix)]
#[test]
fn a_review_keeps_other_files_and_follows_no_scratch_symlink() {
    let dir = scratch();
    let out_dir = dir.join("out");
    fs::create_dir(&out_dir).unwrap();
    fs::write(out_dir.join("notes.txt"), "keep me").unwrap();
    // The names an earlier version of the sink wrote its scratch files to.
    let target = dir.join("victim.txt");
    fs::write(&target, "untouched").unwrap();
    for name in [".result.json.tmp", ".review-body.md.tmp"] {
        std::os::unix::fs::symlink(&target, out_dir.join(name)).unwrap();
    }

    let run = review_into(&out_dir, &with_block(GOOD_BLOCK));
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
    assert_eq!(
        fs::read_to_string(out_dir.join("notes.txt")).unwrap(),
        "keep me"
    );
    assert_eq!(
        names(&out_dir),
        [
            ".result.json.tmp",
            ".review-body.md.tmp",
            "notes.txt",
            "result.json",
            "review-body.md"
        ]
    );
}

#[test]
fn a_failed_review_in_an_existing_directory_leaves_it_as_it_was() {
    let out_dir = scratch().join("out");
    fs::create_dir(&out_dir).unwrap();
    fs::write(out_dir.join("notes.txt"), "keep me").unwrap();
    let run = review_into(&out_dir, "## Summary\nNo block.\n");
    assert_eq!(run.code(), Some(1), "stderr: {}", run.stderr());
    assert_eq!(names(&out_dir), ["notes.txt"]);
}

#[cfg(target_os = "linux")]
#[test]
fn a_file_size_limit_cannot_publish_a_partial_result() {
    let dir = scratch();
    let answer = dir.join("answer.md");
    let out = dir.join("out");
    let block = serde_json::json!({"merge_risk": 2, "cleared": ["x".repeat(16384)]});
    fs::write(&answer, with_block(&block.to_string())).unwrap();
    // The body fits. The kernel interrupts the larger JSON write with SIGXFSZ.
    let output = Command::new("sh")
        .args([
            "-c",
            r#"ulimit -c 0 && ulimit -f 2 || exit 125; exec "$@""#,
            "review",
        ])
        .arg(BIN)
        .arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .output()
        .unwrap();
    assert_ne!(output.status.code(), Some(125));
    assert!(!output.status.success());
    assert!(out.is_dir());
    Run {
        out_dir: out,
        output,
    }
    .assert_wrote_nothing();
}

#[cfg(unix)]
#[test]
fn closed_log_streams_preserve_the_exit_status_and_outputs() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    fn command() -> Command {
        let (writer, reader) = UnixStream::pair().unwrap();
        drop(reader);
        let mut cmd = Command::new(BIN);
        cmd.stdout(OwnedFd::from(writer.try_clone().unwrap()))
            .stderr(OwnedFd::from(writer));
        cmd
    }

    assert_eq!(command().arg("--help").status().unwrap().code(), Some(0));
    assert_eq!(command().status().unwrap().code(), Some(2));
    for (answer, code) in [(with_block(GOOD_BLOCK), 0), ("no block".to_owned(), 1)] {
        let dir = scratch();
        let source = dir.join("answer.md");
        let out = dir.join("out");
        fs::write(&source, answer).unwrap();
        let status = command()
            .arg("--out-dir")
            .arg(&out)
            .args(["--provider", "fake", "--fake-answer"])
            .arg(source)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(code));
        for name in ["result.json", "review-body.md"] {
            assert_eq!(out.join(name).is_file(), code == 0);
        }
    }
}

/// Runs a review with config files. Each `(flag, name, text)` writes `name` beside the output.
fn review_with_config(files: &[(&str, &str, &str)], env: &[(&str, &str)]) -> Run {
    let dir = scratch();
    let out = dir.join("out");
    let answer = dir.join("answer.md");
    fs::write(&answer, with_block(GOOD_BLOCK)).unwrap();
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer);
    for (flag, name, text) in files {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        cmd.arg(flag).arg(path);
    }
    cmd.envs(env.iter().copied());
    Run {
        out_dir: out,
        output: cmd.output().unwrap(),
    }
}

#[test]
fn a_run_prints_the_merged_config_with_the_source_of_each_value() {
    let secret = "sentinel-credential-value";
    let run = review_with_config(
        &[
            (
                "--action-inputs",
                "inputs.yaml",
                "version: 1\nplugins:\n  tools:\n    disable: [shell]\n",
            ),
            (
                "--operator-config",
                "operator.yaml",
                "version: 1\nplugins:\n  tools:\n    disable: [jq]\nproviders:\n  - id: opencode\n    origin: https://opencode.ai/inference\n    credential-env: BYTEMARK_TEST_CREDENTIAL\n",
            ),
            (
                "--repo-config",
                "repo.yaml",
                &format!(
                    "version: 1\nplugins:\n  load:\n    - rules: \"rules/{secret}.yml\"\nsettings:\n  budget:\n    run-time: 10m\n"
                ),
            ),
        ],
        &[("BYTEMARK_TEST_CREDENTIAL", secret)],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("bytemark-review: merged config, secrets removed."),
        "{stderr}"
    );
    for (line, file) in [
        (
            "plugins.tools.disable: shell  # ",
            "inputs.yaml (operator layer, Action inputs)",
        ),
        (
            "plugins.tools.disable: jq  # ",
            "operator.yaml (operator layer, operator file)",
        ),
        (
            "settings.budget.run-time: 10m  # ",
            "repo.yaml (repo layer)",
        ),
        (
            "plugins.load.rules: rules/***.yml  # ",
            "repo.yaml (repo layer)",
        ),
        (
            "providers.opencode: https://opencode.ai/inference, credential from $BYTEMARK_TEST_CREDENTIAL  # ",
            "operator.yaml (operator layer, operator file)",
        ),
    ] {
        let found = stderr
            .lines()
            .any(|l| l.starts_with(&format!("  {line}")) && l.ends_with(file));
        assert!(found, "no line `{line}...{file}` in:\n{stderr}");
    }
    assert!(
        stderr.contains("  models.retry.resends-per-run: 6  # built-in defaults"),
        "{stderr}"
    );
    assert!(!stderr.contains(secret), "{stderr}");
}

#[test]
fn a_config_error_exits_2_writes_nothing_and_names_the_key_file_and_layer() {
    let run = review_with_config(
        &[(
            "--repo-config",
            "repo.yaml",
            "version: 1\nplugins:\n  tools:\n    enabel: [shell]\n",
        )],
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("repo.yaml:4:5 (repo layer): plugins.tools.enabel: unknown field `enabel`"),
        "{stderr}"
    );
    assert!(
        !run.out_dir.exists(),
        "the run created the output directory"
    );

    let run = review_with_config(
        &[(
            "--operator-config",
            "operator.yaml",
            "version: 1\nmodels:\n  retry:\n    resends-per-run: not-a-number-sk-123\n",
        )],
        &[],
    );
    assert_eq!(run.code(), Some(2), "{}", run.stderr());
    assert!(!run.stderr().contains("sk-123"), "{}", run.stderr());
}

#[test]
fn a_disabled_sink_leaves_a_review_that_writes_nothing() {
    let run = review_with_config(
        &[(
            "--operator-config",
            "operator.yaml",
            "version: 1\nplugins:\n  sinks:\n    disable: [json-file]\n",
        )],
        &[],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let stdout = String::from_utf8_lossy(&run.output.stdout);
    assert!(
        stdout.contains("no sink is on, so it wrote no file"),
        "{stdout}"
    );
    run.assert_wrote_nothing();
}

#[test]
fn config_flags_need_a_value_and_take_it_once() {
    for args in [
        vec!["--out-dir", "x", "--provider", "fake", "--repo-config"],
        vec![
            "--out-dir",
            "x",
            "--provider",
            "fake",
            "--operator-config",
            "a",
            "--operator-config",
            "b",
        ],
    ] {
        let output = Command::new(BIN).args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "args {args:?}");
    }
}

#[cfg(unix)]
#[test]
fn closed_log_streams_preserve_the_exit_status_of_config_runs() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    for (config, code) in [
        ("version: 1\nplugins:\n  tools:\n    disable: [shell]\n", 0),
        (
            "version: 1\nplugins:\n  guards:\n    disable: [budget]\n",
            2,
        ),
    ] {
        let dir = scratch();
        let source = dir.join("answer.md");
        let operator = dir.join("operator.yaml");
        let out = dir.join("out");
        fs::write(&source, with_block(GOOD_BLOCK)).unwrap();
        fs::write(&operator, config).unwrap();
        let (writer, reader) = UnixStream::pair().unwrap();
        drop(reader);
        let status = Command::new(BIN)
            .stdout(OwnedFd::from(writer.try_clone().unwrap()))
            .stderr(OwnedFd::from(writer))
            .arg("--out-dir")
            .arg(&out)
            .args(["--provider", "fake", "--fake-answer"])
            .arg(source)
            .arg("--operator-config")
            .arg(operator)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(code), "{config}");
        assert_eq!(out.join("result.json").is_file(), code == 0);
    }
}
