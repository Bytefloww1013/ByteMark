//! Runs the real `bytemark-review` binary on the fake provider.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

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
    without_version.remove("shell");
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

    // The shared schema describes only the model's block, so `schema_version` and `shell` are
    // checked alone.
    assert_eq!(result["schema_version"], Value::from(1));
    let mut block = result.as_object().unwrap().clone();
    block.remove("schema_version");
    block.remove("shell");
    assert_eq!(plugin_schema::validate_block(&Value::Object(block)), Ok(()));
}

/// The kernel's shell state sits beside `schema_version`, as its own case. A run with no
/// repository has no checkout for the sandbox, so the kernel records the sandbox reason. The
/// shared block schema does not list the key, and refuses it in a block.
#[test]
fn the_sink_output_carries_the_kernel_shell_state_beside_schema_version() {
    let run = review(&with_block(GOOD_BLOCK));
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let result: Value =
        serde_json::from_str(&fs::read_to_string(run.out_dir.join("result.json")).unwrap())
            .unwrap();
    let expected_reason = if cfg!(feature = "shell") {
        "sandbox"
    } else {
        "operator"
    };
    assert_eq!(result["schema_version"], Value::from(1));
    assert_eq!(
        result["shell"],
        serde_json::json!({"state": "denied", "reason": expected_reason})
    );

    let schema: Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../schemas/review-result.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        schema["properties"].get("shell").is_none(),
        "the shared result-block schema must not list `shell`"
    );
    let mut block = result.as_object().unwrap().clone();
    block.remove("schema_version");
    assert!(plugin_schema::validate_block(&Value::Object(block)).is_err());
}

#[test]
fn a_minimal_block_keeps_only_its_own_keys() {
    let run = review(&with_block(r#"{"merge_risk":1}"#));
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());
    let result: Value =
        serde_json::from_str(&fs::read_to_string(run.out_dir.join("result.json")).unwrap())
            .unwrap();
    let expected_reason = if cfg!(feature = "shell") {
        "sandbox"
    } else {
        "operator"
    };
    assert_eq!(
        result,
        serde_json::json!({
            "merge_risk": 1,
            "schema_version": 1,
            "shell": {"state": "denied", "reason": expected_reason}
        })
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
    assert_eq!(output.status.code(), Some(2), "{output:?}");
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

    // `usage-log` and the kernel's observer warnings write to the closed stream too.
    let turn = |text: &str| serde_json::json!({"text": text, "usage": {"input_tokens": 5}});
    for (answer, code) in [(with_block(GOOD_BLOCK), 0), ("no block".to_owned(), 1)] {
        for mode in ["panic", "error"] {
            let dir = scratch();
            let script = dir.join("script.json");
            let out = dir.join("out");
            fs::write(
                &script,
                serde_json::json!({"turns": [turn(&answer)]}).to_string(),
            )
            .unwrap();
            let status = command()
                .arg("--out-dir")
                .arg(&out)
                .args([
                    "--provider",
                    "fake",
                    "--fake-observers",
                    mode,
                    "--fake-script",
                ])
                .arg(script)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(code), "{mode}");
            for name in ["result.json", "review-body.md"] {
                assert_eq!(out.join(name).is_file(), code == 0, "{mode}");
            }
        }
    }
}

/// Writes each `(flag, name, text)` config file into `dir` and passes it with `flag`. Repo
/// config comes only from a commit, so `--repo-config` commits `name` to a repository in `dir`
/// and passes that repository with its one commit as base and head.
fn add_config(cmd: &mut Command, dir: &Path, files: &[(&str, &str, &str)]) {
    for (flag, name, text) in files {
        if *flag == "--repo-config" {
            let repo = dir.join("repo");
            git_fixture::init(&repo);
            git_fixture::commit(&repo, &[(name, Some(text))], "repo config");
            cmd.arg("--repo").arg(&repo).args([
                "--base",
                "HEAD",
                "--head",
                "HEAD",
                "--repo-config",
                name,
            ]);
            continue;
        }
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        cmd.arg(flag).arg(path);
    }
}

/// Runs a review with config files. Each `(flag, name, text)` writes `name` beside the output.
fn review_with_config(files: &[(&str, &str, &str)], env: &[(&str, &str)]) -> Run {
    let env: Vec<(&str, &OsStr)> = env.iter().map(|(k, v)| (*k, OsStr::new(v))).collect();
    review_with_config_os(files, &env)
}

/// [`review_with_config`] with environment values that need not be UTF-8.
fn review_with_config_os(files: &[(&str, &str, &str)], env: &[(&str, &OsStr)]) -> Run {
    let dir = scratch();
    let out = dir.join("out");
    let answer = dir.join("answer.md");
    fs::write(&answer, with_block(GOOD_BLOCK)).unwrap();
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer);
    add_config(&mut cmd, &dir, files);
    cmd.envs(env.iter().copied());
    Run {
        out_dir: out,
        output: cmd.output().unwrap(),
    }
}

#[test]
fn a_run_prints_the_merged_config_with_the_source_of_each_value() {
    let secret = "sentinel-credential-value";
    let dir = scratch();
    let out = dir.join("out");
    let answer = dir.join("answer.md");
    fs::write(&answer, with_block(GOOD_BLOCK)).unwrap();
    let inputs = dir.join("inputs.yaml");
    fs::write(
        &inputs,
        "version: 1\nplugins:\n  tools:\n    disable: [shell]\n",
    )
    .unwrap();
    let operator = dir.join("operator.yaml");
    fs::write(
        &operator,
        "version: 1\nplugins:\n  tools:\n    disable: [jq]\nproviders:\n  - id: opencode\n    origin: https://opencode.ai/inference\n    credential-env: BYTEMARK_TEST_CREDENTIAL\n",
    )
    .unwrap();
    let repo_dir = dir.join("repo");
    git_fixture::init(&repo_dir);
    let skill_path = format!("skills/{secret}.md");
    let repo_yaml = format!(
        "version: 1\nplugins:\n  load:\n    - skill: \"{skill_path}\"\nsettings:\n  budget:\n    run-time: 10m\n"
    );
    git_fixture::commit(
        &repo_dir,
        &[
            ("repo.yaml", Some(&repo_yaml)),
            (
                &skill_path,
                Some("---\napi: 1\nname: test-skill\n---\nSkill instructions.\n"),
            ),
        ],
        "repo config and skill",
    );
    let run = Run {
        out_dir: out,
        output: Command::new(BIN)
            .arg("--out-dir")
            .arg(dir.join("out"))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer)
            .arg("--action-inputs")
            .arg(&inputs)
            .arg("--operator-config")
            .arg(&operator)
            .arg("--repo")
            .arg(&repo_dir)
            .args([
                "--base",
                "HEAD",
                "--head",
                "HEAD",
                "--repo-config",
                "repo.yaml",
            ])
            .env("BYTEMARK_TEST_CREDENTIAL", secret)
            .output()
            .unwrap(),
    };
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("bytemark-review: merged config, secrets removed."),
        "{stderr}"
    );
    let expected_lines: Vec<(&str, &str)> = [
        cfg!(feature = "shell").then_some((
            "plugins.tools.disable: shell  # ",
            "inputs.yaml (operator layer, Action inputs)",
        )),
        cfg!(feature = "jq").then_some((
            "plugins.tools.disable: jq  # ",
            "operator.yaml (operator layer, operator file)",
        )),
        Some((
            "settings.budget.run-time: 10m  # ",
            "repo.yaml (repo layer)",
        )),
        Some((
            "plugins.load.skill: skills/[REDACTED].md  # ",
            "repo.yaml (repo layer)",
        )),
        Some((
            "providers.opencode: https://opencode.ai/inference, credential from $BYTEMARK_TEST_CREDENTIAL  # ",
            "operator.yaml (operator layer, operator file)",
        )),
    ]
    .into_iter()
    .flatten()
    .collect();
    for (line, file) in expected_lines {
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

/// The lines of both streams that hold `text`.
fn lines_with(run: &Run, text: &str) -> Vec<String> {
    let stdout = String::from_utf8_lossy(&run.output.stdout).to_string();
    stdout
        .lines()
        .chain(run.stderr().lines())
        .filter(|l| l.contains(text))
        .map(str::to_string)
        .collect()
}

#[test]
fn a_bound_credential_never_prints_in_a_warning_an_error_or_a_path() {
    // The Action inputs bind the credential, and the operator file replaces their providers:
    // the value is still a secret. File names, a tool id and a load path carry it.
    let secret = "dummy-token-59";
    let inputs = "version: 1\nproviders:\n  - id: example\n    origin: https://example.test\n    credential-env: BYTEMARK_TEST_BINDING\n";
    let operator = if cfg!(feature = "grep") {
        "version: 1\nproviders: []\ngrants:\n  env-allowlist: [RUST_LOG]\n  output-bounds:\n    grep: 32768\n"
    } else {
        "version: 1\nproviders: []\ngrants:\n  env-allowlist: [RUST_LOG]\n"
    };
    let op_name = format!("{secret}-op.yaml");
    let repo_name = format!("{secret}-repo.yaml");
    for (repo, code) in [
        ("version: 1\n".to_string(), 0),
        (
            "version: 1\nplugins:\n  load:\n    - profile: dummy-token-59.md\n".to_string(),
            0,
        ),
        (
            "version: 1\nplugins:\n  tools:\n    disable: [schema]\n".to_string(),
            2,
        ),
        (
            format!("version: 1\nplugins:\n  tools:\n    {secret}: []\n"),
            2,
        ),
    ] {
        let dir = scratch();
        let out = dir.join("out");
        let answer = dir.join("answer.md");
        fs::write(&answer, with_block(GOOD_BLOCK)).unwrap();
        let inputs_path = dir.join("inputs.yaml");
        fs::write(&inputs_path, inputs).unwrap();
        let op_path = dir.join(&op_name);
        fs::write(&op_path, operator).unwrap();
        let repo_dir = dir.join("repo");
        git_fixture::init(&repo_dir);
        git_fixture::commit(
            &repo_dir,
            &[
                (&repo_name, Some(&repo)),
                (
                    "dummy-token-59.md",
                    Some("---\napi: 1\nname: custom\n---\nBody.\n"),
                ),
            ],
            "repo config",
        );
        let run = Run {
            out_dir: out,
            output: Command::new(BIN)
                .arg("--out-dir")
                .arg(dir.join("out"))
                .args(["--provider", "fake", "--fake-answer"])
                .arg(&answer)
                .arg("--action-inputs")
                .arg(&inputs_path)
                .arg("--operator-config")
                .arg(&op_path)
                .arg("--repo")
                .arg(&repo_dir)
                .args([
                    "--base",
                    "HEAD",
                    "--head",
                    "HEAD",
                    "--repo-config",
                    &repo_name,
                ])
                .env("BYTEMARK_TEST_BINDING", secret)
                .output()
                .unwrap(),
        };
        assert_eq!(run.code(), Some(code), "{}", run.stderr());
        assert_eq!(lines_with(&run, secret), Vec::<String>::new(), "{repo}");
        assert!(
            !lines_with(&run, "[REDACTED]").is_empty(),
            "{}",
            run.stderr()
        );
        if code == 0 {
            let warnings = lines_with(&run, "bytemark-review: warning: grants.");
            let expected_warnings = if cfg!(feature = "grep") { 2 } else { 1 };
            assert_eq!(warnings.len(), expected_warnings, "{warnings:?}");
            assert!(
                warnings[0].contains("grants.env-allowlist[0] passes `RUST_LOG`"),
                "{warnings:?}"
            );
            assert!(
                warnings[expected_warnings - 1]
                    .contains("[REDACTED]-op.yaml (operator layer, operator file)"),
                "{warnings:?}"
            );
        }
    }

    // An operator file that the strict parse refuses still gives its own binding.
    let operator = "version: 1\nproviders:\n  - id: example\n    origin: https://example.test\n    credential-env: BYTEMARK_TEST_BINDING\nplugins:\n  tools:\n    enabel: []\n";
    let run = review_with_config(
        &[("--operator-config", &op_name, operator)],
        &[("BYTEMARK_TEST_BINDING", secret)],
    );
    assert_eq!(run.code(), Some(2), "{}", run.stderr());
    assert_eq!(lines_with(&run, secret), Vec::<String>::new());
    assert!(
        run.stderr().contains(
            "[REDACTED]-op.yaml:8:5 (operator layer, operator file): plugins.tools.enabel"
        ),
        "{}",
        run.stderr()
    );

    // A later type error keeps full credential discovery and prints the redacted path; a syntax
    // error stops the scan early and hides the path so no later unread binding can leak.
    for (tail, expected_path) in [
        ("settings: [", "<operator-config>"),
        ("providers: [bad]", "[REDACTED]-op.yaml"),
        ("providers: [{credential-env: []}]", "[REDACTED]-op.yaml"),
    ] {
        let malformed = format!("{inputs}{tail}\n");
        let run = review_with_config(
            &[("--operator-config", &op_name, &malformed)],
            &[("BYTEMARK_TEST_BINDING", secret)],
        );
        assert_eq!(run.code(), Some(2), "{}", run.stderr());
        assert!(lines_with(&run, secret).is_empty(), "{}", run.stderr());
        assert!(
            run.stderr().contains(expected_path),
            "tail={tail}: {}",
            run.stderr()
        );
    }

    // So does a file refused for a duplicate key, even when the key is the secret itself.
    let operator = format!(
        "version: 1\nproviders:\n  - id: example\n    origin: https://example.test\n    credential-env: BYTEMARK_TEST_BINDING\nmodels: {{chains: {{{secret}: [a], {secret}: [b]}}}}\n"
    );
    let run = review_with_config(
        &[("--operator-config", &op_name, &operator)],
        &[("BYTEMARK_TEST_BINDING", secret)],
    );
    assert_eq!(run.code(), Some(2), "{}", run.stderr());
    assert_eq!(lines_with(&run, secret), Vec::<String>::new());
    assert!(
        run.stderr()
            .contains("models.chains.[REDACTED]: duplicate mapping key: [REDACTED]"),
        "{}",
        run.stderr()
    );
}

#[test]
fn a_grant_of_a_secret_or_token_name_fails_with_its_index() {
    for (grant, reason) in [
        ("[RUST_LOG, GITHUB_TOKEN]", "is a GitHub or runner token"),
        (
            "[RUST_LOG, AWS_SECRET_ACCESS_KEY]",
            "matches the secret-name rule",
        ),
        (
            "[RUST_LOG, OWN_BINDING]",
            "is the `credential-env` of a provider",
        ),
        (
            "[RUST_LOG, HOME]",
            "`HOME` is a key that the shell sandbox sets itself",
        ),
    ] {
        let operator = format!(
            "version: 1\nproviders:\n  - id: x\n    origin: https://example.test\n    credential-env: OWN_BINDING\ngrants:\n  env-allowlist: {grant}\n"
        );
        let run = review_with_config(&[("--operator-config", "operator.yaml", &operator)], &[]);
        let stderr = run.stderr();
        assert_eq!(run.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains(
                "operator.yaml (operator layer, operator file): grants.env-allowlist[1]: "
            ),
            "{stderr}"
        );
        assert!(stderr.contains(reason), "{stderr}");
        run.assert_wrote_nothing();
    }
}

/// An unset granted name is left out and the review runs. A granted value that is not UTF-8
/// fails the run before the review, names the entry and never shows the value.
#[cfg(unix)]
#[test]
fn a_granted_value_that_is_not_utf8_fails_and_an_unset_name_is_left_out() {
    use std::os::unix::ffi::OsStrExt;

    const OPERATOR: &str = "version: 1\ngrants:\n  env-allowlist: [NOT_SET_HERE, RUST_LOG]\n";
    let config = [("--operator-config", "operator.yaml", OPERATOR)];
    let unset = review_with_config(&config, &[]);
    assert_eq!(unset.code(), Some(0), "{}", unset.stderr());

    let value = OsStr::from_bytes(b"marker-\xff-value");
    let run = review_with_config_os(&config, &[("RUST_LOG", value)]);
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(
            "operator.yaml (operator layer, operator file): grants.env-allowlist[1]: the value of `RUST_LOG` is not valid UTF-8"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("marker"), "{stderr}");
    run.assert_wrote_nothing();
}

#[test]
fn a_config_error_names_the_exact_key() {
    #[cfg_attr(not(feature = "in-diff"), allow(unused_mut))]
    let mut cases = vec![
        (
            "plugins:\n  tools:\n    disable: [shel]\n",
            "repo.yaml (repo layer): plugins.tools.disable[0]: `shel` is not a known tool",
        ),
        (
            "plugins:\n  tools:\n    disable: [schema]\n",
            "repo.yaml (repo layer): plugins.tools.disable[0]: `schema` is a filter, not a tool",
        ),
        (
            "providers: null\n",
            "repo.yaml:2:12 (repo layer): providers: this key has no value; leave the key out",
        ),
        (
            "plugins:\n  sinks:\n    require:\n",
            "(repo layer): plugins.sinks.require: this key has no value",
        ),
        (
            "models:\n  chains:\n    light: [a]\n    light: [b]\n",
            "repo.yaml:5:5 (repo layer): models.chains.light: duplicate mapping key: light",
        ),
        (
            "plugins:\n  load:\n    - rules: r.yml\n      command: x\n",
            "(repo layer): plugins.load[0].command: `command` registers or runs a command",
        ),
    ];
    #[cfg(feature = "in-diff")]
    cases.push((
        "plugins:\n  filters:\n    order: [schema]\n",
        "repo.yaml (repo layer): plugins.filters.order: the enabled filter `in-diff` is missing",
    ));
    for (repo, expect) in cases {
        let repo = format!("version: 1\n{repo}");
        let run = review_with_config(&[("--repo-config", "repo.yaml", &repo)], &[]);
        let stderr = run.stderr();
        assert_eq!(run.code(), Some(2), "{stderr}");
        assert!(stderr.contains(expect), "`{expect}` not in:\n{stderr}");
        run.assert_wrote_nothing();
    }
}

#[cfg(feature = "in-diff")]
#[test]
fn a_later_load_list_and_filter_order_replace_the_earlier_ones() {
    let run = review_with_config(
        &[
            (
                "--action-inputs",
                "inputs.yaml",
                "version: 1\nplugins:\n  load:\n    - rules: inputs.yml\n",
            ),
            (
                "--operator-config",
                "operator.yaml",
                "version: 1\nplugins:\n  load:\n    - rules: operator.yml\n  filters:\n    order: [schema, in-diff]\n",
            ),
            (
                "--repo-config",
                "repo.yaml",
                "version: 1\nplugins:\n  load: []\n  filters:\n    order: [in-diff, schema]\n",
            ),
        ],
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "{stderr}");
    let load = lines_with(&run, "plugins.load: []  # ");
    assert_eq!(load.len(), 1, "{stderr}");
    assert!(load[0].ends_with("repo.yaml (repo layer)"), "{stderr}");
    assert!(!stderr.contains("plugins.load.rules"), "{stderr}");
    let order = lines_with(&run, "plugins.filters.order: in-diff, schema  # ");
    assert_eq!(order.len(), 1, "{stderr}");
    assert!(order[0].ends_with("repo.yaml (repo layer)"), "{stderr}");
}

#[test]
fn a_reserved_plugin_prints_as_not_built() {
    let run = review_with_config(
        &[("--operator-config", "operator.yaml", "version: 1\n")],
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "{stderr}");
    // Every v1 plugin — including `filters.in-diff` — is now built into the binary, so no
    // reserved-plugin notice prints.
    assert!(
        lines_with(&run, "not built into this binary yet").is_empty(),
        "{stderr}"
    );
    let run = review_with_config(
        &[(
            "--operator-config",
            "operator.yaml",
            "version: 1\nplugins:\n  filters:\n    disable: [in-diff]\n",
        )],
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "{stderr}");
    assert!(
        lines_with(&run, "not built into this binary yet").is_empty(),
        "{stderr}"
    );
}

/// A config run with the event recorder on, for the given answer. Returns the run and its
/// events.
fn review_with_events(
    answer: &str,
    files: &[(&str, &str, &str)],
    env: &[(&str, &str)],
) -> (Run, Vec<Value>) {
    let dir = scratch();
    let out = dir.join("out");
    let answer_file = dir.join("answer.md");
    let events = dir.join("events.jsonl");
    fs::write(&answer_file, answer).unwrap();
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .arg("--fake-events")
        .arg(&events);
    add_config(&mut cmd, &dir, files);
    cmd.envs(env.iter().copied());
    let run = Run {
        out_dir: out,
        output: cmd.output().unwrap(),
    };
    let events = fs::read_to_string(&events)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (run, events)
}

#[cfg(feature = "usage-log")]
fn loaded_plugins(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .filter(|e| e["event"] == "plugin_loaded")
        .map(|e| e["plugin"].as_str().unwrap().to_string())
        .collect()
}

#[cfg(all(feature = "grep", feature = "read"))]
#[test]
fn run_started_names_each_active_grant_and_no_value() {
    let operator = "version: 1\ngrants:\n  env-allowlist: [RUST_LOG]\n  output-bounds:\n    grep: 32768\n    read: 1024\n";
    let (run, events) = review_with_events(
        &with_block(GOOD_BLOCK),
        &[("--operator-config", "operator.yaml", operator)],
        &[("RUST_LOG", "grant-value-59")],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert_eq!(events[0]["event"], "run_started");
    // A bound that only lowers the kernel bound relaxes nothing, so it is not a grant.
    assert_eq!(
        events[0]["grants"],
        serde_json::json!(["grants.env-allowlist.RUST_LOG", "grants.output-bounds.grep"])
    );
    let text = serde_json::to_string(&events).unwrap();
    assert!(!text.contains("grant-value-59"), "{text}");
    assert_eq!(
        lines_with(&run, "bytemark-review: warning: grants.").len(),
        2
    );

    // Duplicate env-allowlist entries emit one warning and one `run_started` entry.
    let (run, events) = review_with_events(
        &with_block(GOOD_BLOCK),
        &[(
            "--operator-config",
            "operator.yaml",
            "version: 1\ngrants:\n  env-allowlist: [RUST_LOG, RUST_LOG]\n",
        )],
        &[("RUST_LOG", "grant-value-59")],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert_eq!(
        events[0]["grants"],
        serde_json::json!(["grants.env-allowlist.RUST_LOG"])
    );
    assert_eq!(
        lines_with(&run, "bytemark-review: warning: grants.").len(),
        1,
        "{}",
        run.stderr()
    );
}

#[cfg(feature = "usage-log")]
#[test]
fn turning_off_usage_log_stops_its_lines_and_leaves_the_review_unchanged() {
    let usage = |run: &Run| lines_with(run, "bytemark-review: usage:");
    // The review without the kernel's `shell` key, and that key on its own.
    let outputs = |run: &Run| {
        let mut result: Value =
            serde_json::from_str(&fs::read_to_string(run.out_dir.join("result.json")).unwrap())
                .unwrap();
        let shell = result.as_object_mut().unwrap().remove("shell");
        let body = fs::read_to_string(run.out_dir.join("review-body.md")).unwrap();
        (result, body, shell)
    };
    // Both runs pass the same repo config, so both get a checkout (`--repo`) and the same
    // shell sandbox setup: the operator disable is the only input that differs. A run with no
    // checkout drops the shell before setup, so it would record the shell as denied while a
    // run with one records it on wherever bwrap starts.
    let repo_enable = (
        "--repo-config",
        "repo.yaml",
        "version: 1\nplugins:\n  observers:\n    enable: [usage-log]\n",
    );
    let (on, on_events) = review_with_events(&with_block(GOOD_BLOCK), &[repo_enable], &[]);
    assert_eq!(on.code(), Some(0), "{}", on.stderr());
    assert_eq!(usage(&on).len(), 1, "{}", on.stderr());
    assert!(loaded_plugins(&on_events).contains(&"usage-log".to_string()));

    // The operator turns it off, and a repo enable cannot turn it back on.
    let (off, off_events) = review_with_events(
        &with_block(GOOD_BLOCK),
        &[
            (
                "--operator-config",
                "operator.yaml",
                "version: 1\nplugins:\n  observers:\n    disable: [usage-log]\n",
            ),
            repo_enable,
        ],
        &[],
    );
    assert_eq!(off.code(), Some(0), "{}", off.stderr());
    assert_eq!(usage(&off), Vec::<String>::new(), "{}", off.stderr());
    assert!(!loaded_plugins(&off_events).contains(&"usage-log".to_string()));

    let (off_result, off_body, off_shell) = outputs(&off);
    let (on_result, on_body, on_shell) = outputs(&on);
    let stderrs = format!(
        "usage-log off stderr:\n{}\nusage-log on stderr:\n{}",
        off.stderr(),
        on.stderr()
    );
    assert_eq!(off_result, on_result, "result.json differs\n{stderrs}");
    assert_eq!(off_body, on_body, "review-body.md differs\n{stderrs}");
    assert_eq!(
        off_shell, on_shell,
        "both runs had the same checkout, so the shell state must match: a difference means \
         sandbox setup gave two results on one machine\n{stderrs}"
    );
}

#[test]
fn both_operator_sources_bind_secrets_before_any_test_file_is_read() {
    let first = "first-binding-59";
    let second = "second-binding-59";
    let provider = |env: &str| {
        format!(
            "version: 1\nproviders:\n  - id: example\n    origin: https://example.test\n    credential-env: {env}\n"
        )
    };
    let files = [
        ("--action-inputs", "inputs.yaml", provider("FIRST_BINDING")),
        (
            "--operator-config",
            "operator.yaml",
            provider("SECOND_BINDING"),
        ),
    ];
    let files: Vec<(&str, &str, &str)> = files
        .iter()
        .map(|(flag, name, text)| (*flag, *name, text.as_str()))
        .collect();
    let env = [("FIRST_BINDING", first), ("SECOND_BINDING", second)];

    // The operator file replaces the inputs' provider, and both values stay secret in the
    // events and in the sink output.
    let block = format!(
        r#"{{"merge_risk": 1, "findings": [{{"id": "F1", "file": "src/lib.rs", "severity": "low", "title": "t", "summary": "{first} {second}"}}]}}"#
    );
    let (run, events) = review_with_events(&with_block(&block), &files, &env);
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let text = serde_json::to_string(&events).unwrap();
    let result = fs::read_to_string(run.out_dir.join("result.json")).unwrap();
    for value in [first, second] {
        assert!(!text.contains(value), "{text}");
        assert!(!result.contains(value), "{result}");
        assert_eq!(lines_with(&run, value), Vec::<String>::new());
    }
    assert!(text.contains("[REDACTED] [REDACTED]"), "{text}");
    assert!(result.contains("[REDACTED] [REDACTED]"), "{result}");

    // A fake answer that cannot be read names its path, and the path holds a bound value.
    let dir = scratch();
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(dir.join("out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(dir.join(format!("{second}.md")));
    for (flag, name, text) in &files {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        cmd.arg(flag).arg(path);
    }
    let output = cmd.envs(env).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("cannot read the fake answer"), "{stderr}");
    assert!(stderr.contains("[REDACTED].md"), "{stderr}");
    assert!(!stderr.contains(second), "{stderr}");
}

#[test]
fn overlapping_bound_values_and_a_value_inside_the_marker_never_print() {
    let provider = |env: &str| {
        format!(
            "version: 1\nproviders:\n  - id: example\n    origin: https://example.test\n    credential-env: {env}\ngrants:\n  env-allowlist: [RUST_LOG]\n"
        )
    };
    // Two bound values overlap in "token-ab12-tail", and "REDACTED" sits inside the marker.
    for (env, joined) in [
        (
            vec![
                ("FIRST_BINDING", "token-ab12"),
                ("SECOND_BINDING", "ab12-tail"),
            ],
            "token-ab12-tail",
        ),
        (
            vec![
                ("FIRST_BINDING", "REDACTED"),
                ("SECOND_BINDING", "unused-59"),
            ],
            "REDACTED",
        ),
    ] {
        let operator_name = format!("{joined}-op.yaml");
        let inputs = provider("FIRST_BINDING");
        let operator = provider("SECOND_BINDING");
        let block = format!(
            r#"{{"merge_risk": 1, "findings": [{{"id": "F1", "file": "src/lib.rs", "severity": "low", "title": "t", "summary": "{joined}"}}]}}"#
        );
        let (run, events) = review_with_events(
            &with_block(&block),
            &[
                ("--action-inputs", "inputs.yaml", &inputs),
                ("--operator-config", &operator_name, &operator),
            ],
            &env,
        );
        assert_eq!(run.code(), Some(0), "{}", run.stderr());
        // The operator file's name is in a grant warning, so the store had a line to clean.
        assert_eq!(
            lines_with(&run, "bytemark-review: warning: ").len(),
            1,
            "{}",
            run.stderr()
        );
        let text = serde_json::to_string(&events).unwrap();
        let result = fs::read_to_string(run.out_dir.join("result.json")).unwrap();
        for (_, value) in &env {
            assert_eq!(lines_with(&run, value), Vec::<String>::new(), "{joined}");
            assert!(!text.contains(value), "{joined}: {text}");
            assert!(!result.contains(value), "{joined}: {result}");
        }
        assert!(!result.contains(joined), "{result}");

        // A config error that quotes the file name is cleaned the same way.
        let (failed, _) = review_with_events(
            &with_block(&block),
            &[
                ("--action-inputs", "inputs.yaml", &inputs),
                (
                    "--operator-config",
                    &operator_name,
                    &format!("{operator}plugins:\n  tools:\n    disable: [shel]\n"),
                ),
            ],
            &env,
        );
        assert_eq!(failed.code(), Some(2), "{}", failed.stderr());
        assert!(
            failed.stderr().contains("bytemark-review: "),
            "{}",
            failed.stderr()
        );
        for (_, value) in &env {
            assert_eq!(lines_with(&failed, value), Vec::<String>::new(), "{joined}");
        }
    }
}

#[test]
fn boolean_credential_names_and_initial_read_errors_never_leak_secrets() {
    let secret = "dummy-value-59";
    let file_name = format!("{secret}.yaml");

    // Unquoted TRUE and FALSE bind in both operator sources even when strict parsing fails.
    for flag in ["--operator-config", "--action-inputs"] {
        for name in ["TRUE", "FALSE"] {
            let text = format!(
                "version: 1\nproviders: [{{id: x, origin: https://example.test, credential-env: {name}}}]\n{secret}: x\n"
            );
            let run = review_with_config(&[(flag, &file_name, &text)], &[(name, secret)]);
            assert_eq!(run.code(), Some(2), "{flag} {name}: {}", run.stderr());
            assert_eq!(
                lines_with(&run, secret),
                Vec::<String>::new(),
                "{flag} {name}: {}",
                run.stderr()
            );
            assert!(
                run.stderr().contains("[REDACTED].yaml"),
                "{flag} {name}: {}",
                run.stderr()
            );
            assert!(
                run.stderr().contains("unknown field `[REDACTED]`"),
                "{flag} {name}: {}",
                run.stderr()
            );
        }
    }

    // Oversized and invalid UTF-8 operator files never leak a bound secret in the filename or
    // in a missing fake-answer path, and fail before plugin setup runs.
    let binding = "version: 1\nproviders: [{id: x, origin: https://example.test, credential-env: TEST_BINDING}]\n";
    let mut oversized = String::from(binding);
    oversized.push('#');
    oversized.push_str(&"x".repeat(16500));
    let mut bad_utf8 = binding.as_bytes().to_vec();
    bad_utf8.extend_from_slice(b"#\xff");

    for (label, bytes) in [
        ("oversize", oversized.as_bytes()),
        ("bad utf8", bad_utf8.as_slice()),
    ] {
        let dir = scratch();
        let op = dir.join(&file_name);
        fs::write(&op, bytes).unwrap();
        // Missing fake answer whose path holds a secret that could sit past the read failure.
        let missing_answer = dir.join(format!("{secret}-answer.md"));
        let output = Command::new(BIN)
            .arg("--out-dir")
            .arg(dir.join(format!("{secret}-out")))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&missing_answer)
            .arg("--operator-config")
            .arg(&op)
            .env("TEST_BINDING", secret)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{label}: {stderr}");
        assert!(!stderr.contains(secret), "{label}: {stderr}");
        assert!(
            stderr.contains("<operator-config> (operator layer, operator file):"),
            "{label}: {stderr}"
        );
        assert!(
            !stderr.contains("cannot read the fake answer"),
            "{label} ran plugin setup after operator read failed: {stderr}"
        );
    }

    // Interrupted YAML credential scans (parse budget or malformed tag before a binding)
    // mark discovery incomplete and sanitize untrusted paths and diagnostics in both sources.
    let budget_prefix = format!(
        "version: 1\nmodels: {{chains: {{a: [{}]}}}}\n",
        "x,".repeat(1800)
    );
    for (flag, expected_tag) in [
        (
            "--operator-config",
            "<operator-config> (operator layer, operator file):",
        ),
        (
            "--action-inputs",
            "<action-inputs> (operator layer, Action inputs):",
        ),
    ] {
        for name in ["TRUE", "FALSE", "TEST_BINDING"] {
            let binding_line = format!(
                "providers: [{{id: x, origin: https://example.test, credential-env: {name}}}]\n"
            );
            let budget_case = format!("{budget_prefix}{binding_line}");
            let bad_tag_case = format!(
                "version: 1\nproviders: [{{credential-env: !!binary ???}}, {{id: x, origin: https://example.test, credential-env: {name}}}]\n"
            );
            for (kind, text) in [("budget", budget_case), ("bad_tag", bad_tag_case)] {
                let run = review_with_config(&[(flag, &file_name, &text)], &[(name, secret)]);
                assert_eq!(
                    run.code(),
                    Some(2),
                    "{flag} {kind} {name}: {}",
                    run.stderr()
                );
                assert_eq!(
                    lines_with(&run, secret),
                    Vec::<String>::new(),
                    "{flag} {kind} {name} leaked secret: {}",
                    run.stderr()
                );
                assert!(
                    run.stderr().contains(expected_tag),
                    "{flag} {kind} {name}: {}",
                    run.stderr()
                );
            }
        }
    }

    // Unknown keys containing budget/document phrases in one operator source must not trigger
    // false error categories when the other operator source stops its credential scan early.
    for key in ["parse budget", "more than one YAML document"] {
        let action_text = format!("version: 1\n\"{key}\": x\n");
        let op_text = "version: 1\nproviders: [{credential-env: !!binary ???}]\n";
        let run = review_with_config(
            &[
                ("--action-inputs", "inputs.yaml", &action_text),
                ("--operator-config", &file_name, op_text),
            ],
            &[("TEST_BINDING", secret)],
        );
        assert_eq!(run.code(), Some(2), "{key}: {}", run.stderr());
        assert!(
            run.stderr().contains(
                "<action-inputs> (operator layer, Action inputs): cannot load the file; details hidden"
            ),
            "{key}: {}",
            run.stderr()
        );
    }

    // Invalid operator output bound fails even when repo config tightens it below the default.
    let run = review_with_config(
        &[
            (
                "--operator-config",
                "operator.yaml",
                "version: 1\nsettings:\n  output-bounds:\n    read: 20000\n",
            ),
            (
                "--repo-config",
                "repo.yaml",
                "version: 1\nsettings:\n  output-bounds:\n    read: 10\n",
            ),
        ],
        &[],
    );
    assert_eq!(run.code(), Some(2), "{}", run.stderr());
    assert!(
        run.stderr()
            .contains("operator.yaml (operator layer, operator file): settings.output-bounds.read"),
        "{}",
        run.stderr()
    );
}

#[test]
fn held_secrets_are_redacted_from_all_sink_files_and_outputs() {
    let dir = scratch();
    let out = dir.join("out");
    let answer_file = dir.join("answer.md");
    let events_file = dir.join("events.jsonl");
    let summary_file = dir.join("attempt-summary.md");
    let catalog_file = dir.join("catalog.yaml");
    let operator_file = dir.join("operator.yaml");

    let provider_key = "sk-cli-provider-secret-89";
    let fake_key = "fake-planted-secret-89";
    let catalog_key = "cat-custom-secret-89";
    let github_token = "ghp_cli_github_secret_89";
    let runner_token = "actions_cli_runner_secret_89";
    let all_secrets = [
        provider_key,
        fake_key,
        catalog_key,
        github_token,
        runner_token,
    ];

    fs::write(
        &catalog_file,
        "models:\n  - model: custom/model-89\n    wire-format: openai-chat\n    origin: https://custom.example.test\n    credential-env: CUSTOM_CATALOG_KEY_89\n",
    )
    .unwrap();
    fs::write(
        &operator_file,
        "version: 1\nplugins:\n  load:\n    - catalog: catalog.yaml\nproviders:\n  - id: openai-chat\n    origin: https://provider.example.test\n    credential-env: CUSTOM_PROVIDER_KEY_89\n",
    )
    .unwrap();

    let block = serde_json::json!({
        "merge_risk": 3,
        "max_severity": "medium",
        "verdict": format!("MERGE_WITH_NOTES {provider_key}"),
        "blast_radius": {
            "reach": "local",
            "safety_fact": format!("checked {catalog_key} and {fake_key}")
        },
        "risk_breakdown": {
            "blast_radius": 1,
            "finding_severity": 2,
            "reversibility": 1,
            "verification": 2,
            "scope_alignment": 1
        },
        "findings": [{
            "id": "F1",
            "file": format!("src/{github_token}.rs"),
            "line": 7,
            "severity": "medium",
            "confidence": "high",
            "title": format!("Quotes {provider_key} and {catalog_key}"),
            "summary": format!("Body quotes {runner_token} and {fake_key}"),
            "evidence": [format!("src/lib.rs:7 {github_token}")]
        }],
        "resolved_findings": [{
            "id": "R1",
            "note": format!("resolved {runner_token}")
        }],
        "cleared": [format!("cleared {catalog_key}")],
        "not_checked": [format!("unchecked {provider_key}")]
    });
    let answer = format!(
        "## Summary\nProse quotes {provider_key}, {fake_key}, {catalog_key}, {github_token}, and {runner_token}.\n\n\
         ```opencode-review-result\n{block}\n```\n"
    );
    fs::write(&answer_file, &answer).unwrap();

    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .arg("--operator-config")
        .arg(&operator_file)
        .arg("--fake-events")
        .arg(&events_file)
        .arg("--attempt-summary")
        .arg(&summary_file)
        .envs([
            ("CUSTOM_PROVIDER_KEY_89", provider_key),
            ("BYTEMARK_FAKE_PROVIDER_KEY", fake_key),
            ("CUSTOM_CATALOG_KEY_89", catalog_key),
            ("GITHUB_TOKEN", github_token),
            ("ACTIONS_RUNTIME_TOKEN", runner_token),
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let body = fs::read_to_string(out.join("review-body.md")).unwrap();
    let result_raw = fs::read_to_string(out.join("result.json")).unwrap();
    let events_raw = fs::read_to_string(&events_file).unwrap();
    let summary_raw = fs::read_to_string(&summary_file).unwrap();

    let parsed_result: Value =
        serde_json::from_str(&result_raw).expect("result.json must parse as valid JSON");
    assert_eq!(parsed_result["schema_version"], 1);
    assert!(body.contains("[REDACTED]"), "{body}");
    assert!(result_raw.contains("[REDACTED]"), "{result_raw}");

    for (label, text) in [
        ("review-body.md", body.as_str()),
        ("result.json", result_raw.as_str()),
        ("events.jsonl", events_raw.as_str()),
        ("attempt-summary.md", summary_raw.as_str()),
        ("stdout", stdout.as_str()),
        ("stderr", stderr.as_str()),
    ] {
        for secret in all_secrets {
            assert!(
                !text.contains(secret),
                "{label} leaked held secret `{secret}`:\n{text}"
            );
        }
    }
}

fn collect_cli_json_strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(s) => out.push(s.as_str()),
        Value::Array(items) => {
            for item in items {
                collect_cli_json_strings(item, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                out.push(k.as_str());
                collect_cli_json_strings(v, out);
            }
        }
        _ => {}
    }
}

#[test]
fn json_escaped_secrets_and_colliding_keys_are_handled_in_cli_outputs() {
    let dir = scratch();
    let out = dir.join("out");
    let answer_file = dir.join("answer.md");
    let events_file = dir.join("events.jsonl");
    let summary_file = dir.join("attempt-summary.md");
    let catalog_file = dir.join("catalog.yaml");
    let operator_file = dir.join("operator.yaml");

    let provider_key = "dummy-provider-cli-89";
    let catalog_key = "cat\"quoted\\path\n\u{0001}end89";
    let github_token = "ghp_cli_collide_89";
    let catalog_escaped = serde_json::to_string(catalog_key).unwrap();
    let catalog_escaped = catalog_escaped
        .strip_prefix('"')
        .unwrap()
        .strip_suffix('"')
        .unwrap();
    let nested_json = format!(r#"{{"token":"{catalog_escaped}"}}"#);
    let combined = format!("raw={catalog_key} esc={catalog_escaped} nested={nested_json}");

    fs::write(
        &catalog_file,
        "models:\n  - model: custom/model-89\n    wire-format: openai-chat\n    origin: https://custom.example.test\n    credential-env: CUSTOM_CATALOG_KEY_89\n",
    )
    .unwrap();
    fs::write(
        &operator_file,
        "version: 1\nplugins:\n  load:\n    - catalog: catalog.yaml\nproviders:\n  - id: openai-chat\n    origin: https://provider.example.test\n    credential-env: CUSTOM_PROVIDER_KEY_89\n",
    )
    .unwrap();

    let block = serde_json::json!({
        "merge_risk": 3,
        "max_severity": "medium",
        "verdict": combined,
        "blast_radius": {
            provider_key: "first",
            github_token: "second",
            "[REDACTED]": "literal"
        },
        "findings": [{
            "id": "F-1",
            "file": "src/lib.rs",
            "line": 9,
            "severity": "medium",
            "confidence": "high",
            "title": combined,
            "summary": nested_json,
            "evidence": [combined]
        }]
    });
    let answer = format!(
        "## Summary\nProse quotes {catalog_key} and {catalog_escaped} and {nested_json}.\n\n\
         ```opencode-review-result\n{block}\n```\n"
    );
    fs::write(&answer_file, &answer).unwrap();

    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .arg("--operator-config")
        .arg(&operator_file)
        .arg("--fake-events")
        .arg(&events_file)
        .arg("--attempt-summary")
        .arg(&summary_file)
        .envs([
            ("CUSTOM_PROVIDER_KEY_89", provider_key),
            ("CUSTOM_CATALOG_KEY_89", catalog_key),
            ("GH_TOKEN", github_token),
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let body = fs::read_to_string(out.join("review-body.md")).unwrap();
    let result_raw = fs::read_to_string(out.join("result.json")).unwrap();
    let events_raw = fs::read_to_string(&events_file).unwrap();
    let summary_raw = fs::read_to_string(&summary_file).unwrap();

    let parsed_result: Value = serde_json::from_str(&result_raw).unwrap();
    let mut decoded_result_leaves = Vec::new();
    collect_cli_json_strings(&parsed_result, &mut decoded_result_leaves);
    let decoded_result_text = decoded_result_leaves.join("\n");

    let parsed_events: Vec<Value> = events_raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut decoded_event_leaves = Vec::new();
    for ev in &parsed_events {
        collect_cli_json_strings(ev, &mut decoded_event_leaves);
    }
    let decoded_events_text = decoded_event_leaves.join("\n");

    for (label, text) in [
        ("review-body.md", body.as_str()),
        ("result.json raw", result_raw.as_str()),
        ("result.json decoded", decoded_result_text.as_str()),
        ("events.jsonl raw", events_raw.as_str()),
        ("events.jsonl decoded", decoded_events_text.as_str()),
        ("attempt-summary.md", summary_raw.as_str()),
        ("stdout", stdout.as_str()),
        ("stderr", stderr.as_str()),
    ] {
        for needle in [provider_key, catalog_key, catalog_escaped, github_token] {
            assert!(!text.contains(needle), "{label} leaked `{needle}`:\n{text}");
        }
    }

    let br = parsed_result["blast_radius"].as_object().unwrap();
    assert_eq!(
        br.len(),
        3,
        "all three blast_radius entries must survive: {br:?}"
    );
    assert_eq!(
        br.get("[REDACTED]").and_then(|v| v.as_str()),
        Some("literal")
    );
    let mut br_values: Vec<&str> = br.values().filter_map(|v| v.as_str()).collect();
    br_values.sort_unstable();
    assert_eq!(br_values, vec!["first", "literal", "second"]);
}

#[test]
fn embedded_json_numeric_and_separator_spanning_secrets_in_cli_outputs() {
    let dir = scratch();
    let out = dir.join("out");
    let answer_file = dir.join("answer.md");
    let events_file = dir.join("events.jsonl");

    let secret_a = "provider-89-r2-a";
    let secret_b = "alpha/beta-gt89";
    let nested_secret = "cat\"quoted\\path\n\r\t\u{0001}end89";
    let numeric_secret = "819347562091837";
    let numeric_u64: u64 = numeric_secret.parse().unwrap();

    let unicode_payload = r#"{"token":"\u0061lpha/beta-gt89"}"#;
    let slash_payload = r#"{"token":"alpha\/beta-gt89"}"#;
    let twice_nested_payload = serde_json::json!({
        "data": serde_json::json!({ "token": nested_secret }).to_string()
    })
    .to_string();

    let block = serde_json::json!({
        "merge_risk": 3,
        "max_severity": "medium",
        "verdict": unicode_payload,
        "blast_radius": {
            format!("{secret_a}tail"): "first",
            format!("{secret_b}tail"): "second",
            "echo": numeric_u64
        },
        "risk_breakdown": {
            "echo": numeric_u64
        },
        "resolved_findings": [{
            "echo": numeric_u64,
            "slash": slash_payload
        }],
        "findings": [{
            "id": "F-1",
            "file": "src/lib.rs",
            "line": 3,
            "severity": "medium",
            "confidence": "high",
            "title": slash_payload,
            "summary": twice_nested_payload,
            "evidence": [unicode_payload]
        }]
    });
    let answer = format!(
        "## Summary\n{unicode_payload}\n{slash_payload}\n{twice_nested_payload}\n\n\
         ```opencode-review-result\n{block}\n```\n"
    );
    fs::write(&answer_file, &answer).unwrap();

    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .arg("--fake-events")
        .arg(&events_file)
        .envs([
            ("GH_TOKEN", secret_b),
            ("GITHUB_TOKEN", secret_a),
            ("ACTIONS_RUNTIME_TOKEN", numeric_secret),
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", nested_secret),
            ("BYTEMARK_FAKE_PROVIDER_KEY", "tail#"),
        ])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let body = fs::read_to_string(out.join("review-body.md")).unwrap();
    let result_raw = fs::read_to_string(out.join("result.json")).unwrap();
    let events_raw = fs::read_to_string(&events_file).unwrap();

    let parsed_result: Value = serde_json::from_str(&result_raw).unwrap();
    for (label, text) in [
        ("review-body.md", body.as_str()),
        ("result.json", result_raw.as_str()),
        ("events.jsonl", events_raw.as_str()),
    ] {
        for forbidden in [
            secret_a,
            secret_b,
            nested_secret,
            numeric_secret,
            r"\u0061lpha/beta-gt89",
            r"alpha\/beta-gt89",
            "tail#",
        ] {
            assert!(
                !text.contains(forbidden),
                "{label} leaked `{forbidden}`:\n{text}"
            );
        }
    }

    // Decode embedded JSON payloads in result.json and verify no secret recovers.
    let decoded_verdict: Value =
        serde_json::from_str(parsed_result["verdict"].as_str().unwrap()).unwrap();
    assert!(
        !decoded_verdict["token"]
            .as_str()
            .unwrap()
            .contains(secret_b)
    );
    let decoded_nested_outer: Value =
        serde_json::from_str(parsed_result["findings"][0]["summary"].as_str().unwrap()).unwrap();
    let decoded_nested_inner: Value =
        serde_json::from_str(decoded_nested_outer["data"].as_str().unwrap()).unwrap();
    assert!(
        !decoded_nested_inner["token"]
            .as_str()
            .unwrap()
            .contains(nested_secret)
    );

    // Numeric credentials redacted across all three open structures, and colliding tail keys preserved.
    let br = parsed_result["blast_radius"].as_object().unwrap();
    assert_eq!(br["echo"].as_str(), Some("[REDACTED]"));
    assert_eq!(
        br.len(),
        3,
        "both colliding tail keys + echo must survive: {br:?}"
    );
    assert_eq!(
        parsed_result["risk_breakdown"]["echo"].as_str(),
        Some("[REDACTED]")
    );
    assert_eq!(
        parsed_result["resolved_findings"][0]["echo"].as_str(),
        Some("[REDACTED]")
    );
}

#[test]
fn kernel_token_inventory_line_coords_and_wire_recreated_secrets_in_cli_outputs() {
    use review_kernel::config::{GITHUB_TOKEN_ENVS, RUNNER_TOKEN_ENVS};

    let dir = scratch();
    let out = dir.join("out");
    let answer_file = dir.join("answer.md");
    let events_file = dir.join("events.jsonl");

    // Exercise every variable in the kernel's token inventory without PR flags.
    let mut env_pairs: Vec<(&str, String)> = Vec::new();
    let numeric_secret = "819347562091837";
    let numeric_u64: u64 = numeric_secret.parse().unwrap();
    let wire_secret = r"token89\nend89";

    for (idx, name) in GITHUB_TOKEN_ENVS
        .iter()
        .chain(RUNNER_TOKEN_ENVS.iter())
        .enumerate()
    {
        let value = match *name {
            "ACTIONS_RUNTIME_TOKEN" => numeric_secret.to_string(),
            "ACTIONS_ID_TOKEN_REQUEST_TOKEN" => wire_secret.to_string(),
            _ => format!("inv-secret-{idx}-{name}-89"),
        };
        env_pairs.push((*name, value));
    }
    let all_inventory_prose = env_pairs
        .iter()
        .map(|(_, v)| v.as_str())
        .collect::<Vec<_>>()
        .join(" ");

    let block = serde_json::json!({
        "merge_risk": 3,
        "max_severity": "medium",
        "verdict": all_inventory_prose,
        "findings": [
            {
                "id": "F-LINE",
                "file": "src/a.rs",
                "line": numeric_u64,
                "severity": "medium",
                "title": "Line coord + wire",
                "summary": "Real newline: token89\nend89"
            },
            {
                "id": "F-END",
                "file": "src/b.rs",
                "line": 5,
                "end_line": numeric_u64,
                "severity": "low",
                "title": "End-line coord",
                "summary": all_inventory_prose
            }
        ]
    });
    let answer = format!(
        "## Summary\n{all_inventory_prose}\ntoken89\nend89\n\n\
         ```opencode-review-result\n{block}\n```\n"
    );
    fs::write(&answer_file, &answer).unwrap();

    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .arg("--fake-events")
        .arg(&events_file)
        .envs(env_pairs.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let body = fs::read_to_string(out.join("review-body.md")).unwrap();
    let result_raw = fs::read_to_string(out.join("result.json")).unwrap();
    let events_raw = fs::read_to_string(&events_file).unwrap();
    let parsed_result: Value = serde_json::from_str(&result_raw).unwrap();

    for (label, text) in [
        ("review-body.md", body.as_str()),
        ("result.json", result_raw.as_str()),
        ("events.jsonl", events_raw.as_str()),
    ] {
        for (name, value) in &env_pairs {
            assert!(
                !text.contains(value.as_str()),
                "{label} leaked inventory secret {name} (`{value}`):\n{text}"
            );
        }
    }
    assert!(parsed_result["findings"][0].get("line").is_none());
    assert!(parsed_result["findings"][0].get("end_line").is_none());
    assert!(parsed_result["findings"][1].get("line").is_none());
    assert!(parsed_result["findings"][1].get("end_line").is_none());
}
