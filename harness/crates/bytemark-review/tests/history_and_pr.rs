//! End-to-end checks for issue #63:
//! - D1: Scripted fake-provider review calling `diff`, `git-log`, and `git-blame`, bounded by
//!   the kernel output bound.
//! - D2: `diff` uses the kernel's pinned base SHA even when the head merges base or local `main`
//!   moves past the kernel base SHA.
//! - D3: `github-pr` reads recorded PR body, issue comments, review comments, and check runs via
//!   `--github-fixture`, reports pagination truncation, and never exposes `GITHUB_TOKEN`.
//! - D4: `pr-context` loads and runs cleanly with `--repo` and `--github-fixture`, and CLI flags
//!   validate `--pr`, `--github-repo`, and `--github-api-url`.

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git_fixture::{commit, git, init};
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

    fn by_call(&self, id: &str) -> &Value {
        self.tool_results()
            .into_iter()
            .find(|e| e["call"] == id)
            .unwrap_or_else(|| panic!("missing tool call `{id}`"))
    }
}

fn run_script(
    root: &Path,
    name: &str,
    script: &Value,
    extra_args: &[&str],
    operator_yaml: Option<&str>,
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
        .args(extra_args)
        .envs(env.iter().copied());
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
    Run { output, events }
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../plugins/github-pr/tests/fixtures")
        .canonicalize()
        .unwrap()
}

#[test]
fn d1_scripted_review_calls_diff_git_log_and_git_blame_with_bounds_and_safety() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);

    let _base = commit(
        &repo,
        &[
            (
                "src/lib.rs",
                Some("pub fn greet() -> &'static str {\n    \"hello\"\n}\n"),
            ),
            ("data/bin.dat", Some("old-binary")),
        ],
        "initial commit",
    );
    // Replace data/bin.dat with real NUL bytes in base, then modify in head.
    fs::write(repo.join("data/bin.dat"), b"BIN\0\x01\x02").unwrap();
    let base = commit(&repo, &[], "add binary in base");

    // Large file to exceed the default 16 KiB output bound in diff.
    let big_body = (1..=350)
        .map(|i| format!("pub const ITEM_{i:03}: &str = \"{}\";", "a".repeat(55)))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(big_body.len() > 20_000);

    let _ = commit(
        &repo,
        &[
            (
                "src/lib.rs",
                Some("pub fn greet() -> &'static str {\n    \"hello world\"\n}\n"),
            ),
            ("src/big.rs", Some(&big_body)),
        ],
        "update greeting and add big file",
    );
    fs::write(repo.join("data/bin.dat"), b"BIN\0\x01\x02\x03\x04").unwrap();
    std::os::unix::fs::symlink("src/lib.rs", repo.join("src/link.rs")).unwrap();
    let head = commit(&repo, &[], "update binary and add symlink");

    // Dirty disk edits must never appear in diff, git-log, or git-blame.
    fs::write(repo.join("src/lib.rs"), "pub fn DIRTY_UNCOMMITTED() {}\n").unwrap();

    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-diff", "tool": "diff", "arguments": r#"{"path":"src/lib.rs","context":3}"#},
                    {"id": "c-diff-bin", "tool": "diff", "arguments": r#"{"path":"data/bin.dat"}"#},
                    {"id": "c-diff-link", "tool": "diff", "arguments": r#"{"path":"src/link.rs"}"#},
                    {"id": "c-diff-big", "tool": "diff", "arguments": r#"{"path":"src/big.rs"}"#},
                    {"id": "c-log", "tool": "git-log", "arguments": r#"{"path":"src/lib.rs","max_count":5}"#},
                    {"id": "c-blame", "tool": "git-blame", "arguments": r#"{"path":"src/lib.rs","start_line":1,"end_line":3}"#},
                    {"id": "c-blame-link", "tool": "git-blame", "arguments": r#"{"path":"src/link.rs"}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });

    let repo_str = repo.to_str().unwrap();
    let run = run_script(
        &root,
        "d1-default",
        &script,
        &["--repo", repo_str, "--base", &base, "--head", &head],
        None,
        &[],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());

    let r_diff = run.by_call("c-diff");
    assert_eq!(r_diff["status"], "ok");
    let diff_text = r_diff["result"].as_str().unwrap();
    assert!(
        diff_text.contains("-\"hello\"") || diff_text.contains("-    \"hello\""),
        "{diff_text}"
    );
    assert!(diff_text.contains("+    \"hello world\""), "{diff_text}");
    assert!(diff_text.contains("pub fn greet()"), "{diff_text}");
    assert!(!diff_text.contains("DIRTY_UNCOMMITTED"), "{diff_text}");

    let r_bin = run.by_call("c-diff-bin");
    assert_eq!(r_bin["status"], "ok");
    assert!(
        r_bin["result"].as_str().unwrap().contains("Binary files"),
        "{r_bin}"
    );

    let r_link = run.by_call("c-diff-link");
    assert_eq!(r_link["status"], "ok");
    let link_text = r_link["result"].as_str().unwrap();
    assert!(link_text.contains("new file mode 120000"), "{link_text}");
    assert!(
        link_text.contains("symbolic link entries show target text only"),
        "{link_text}"
    );

    // Big diff is cut by the default 16 KiB kernel bound.
    let r_big = run.by_call("c-diff-big");
    assert_eq!(r_big["status"], "ok");
    assert!(r_big["bytes_cut"].as_u64().unwrap() > 0, "{r_big}");

    let r_log = run.by_call("c-log");
    assert_eq!(r_log["status"], "ok");
    let log_text = r_log["result"].as_str().unwrap();
    assert!(
        log_text.contains("update greeting and add big file"),
        "{log_text}"
    );
    assert!(log_text.contains("initial commit"), "{log_text}");

    let r_blame = run.by_call("c-blame");
    assert_eq!(r_blame["status"], "ok");
    let blame_text = r_blame["result"].as_str().unwrap();
    assert!(blame_text.contains("L1: pub fn greet()"), "{blame_text}");
    assert!(
        blame_text.contains("L2:     \"hello world\""),
        "{blame_text}"
    );
    assert!(!blame_text.contains("DIRTY_UNCOMMITTED"), "{blame_text}");

    let r_blame_link = run.by_call("c-blame-link");
    assert_eq!(r_blame_link["status"], "error");
    assert!(
        r_blame_link["result"]
            .as_str()
            .unwrap()
            .contains("symbolic link"),
        "{r_blame_link}"
    );

    // Lowered 200-byte bound proves truncation note names `diff` and the bound.
    let small_script = json!({
        "turns": [
            {"tool_calls": [{"id": "c-small", "tool": "diff", "arguments": r#"{"path":"src/big.rs"}"#}]},
            {"text": FINAL_ANSWER}
        ]
    });
    let lowered = run_script(
        &root,
        "d1-lowered",
        &small_script,
        &["--repo", repo_str, "--base", &base, "--head", &head],
        Some("version: 1\nsettings:\n  output-bounds:\n    diff: 200\n"),
        &[],
    );
    assert_eq!(lowered.code(), Some(0), "{}", lowered.stderr());
    let r_small = lowered.by_call("c-small");
    let cut = r_small["bytes_cut"].as_u64().unwrap();
    assert!(cut > 0, "{r_small}");
    assert!(
        r_small["result"].as_str().unwrap().contains(&format!(
            "[output truncated for `diff` at the 200-byte bound; {cut} bytes omitted]"
        )),
        "{r_small}"
    );
}

#[test]
fn d2_diff_uses_pinned_base_sha_even_when_head_merges_base_or_main_moves() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);

    // Common ancestor A on main.
    let _a = commit(
        &repo,
        &[("base.txt", Some("v1\n")), ("feature.txt", Some("v1\n"))],
        "ancestor A",
    );
    // Topic branches off A and edits feature.txt.
    git(&repo, &["switch", "-qc", "topic"]);
    let topic_before_merge = commit(
        &repo,
        &[("feature.txt", Some("v2-from-topic\n"))],
        "topic change",
    );

    // Main advances to B (editing base.txt).
    git(&repo, &["switch", "-q", "main"]);
    let pinned_base_b = commit(&repo, &[("base.txt", Some("v2-on-main\n"))], "main B");

    // Case 1: topic merges B (moving the merge base from A to B) and edits feature.txt again.
    git(&repo, &["switch", "-q", "topic"]);
    git(
        &repo,
        &[
            "merge",
            "--no-ff",
            "-q",
            "-m",
            "merge main B",
            &pinned_base_b,
        ],
    );
    let merged_head = commit(
        &repo,
        &[("feature.txt", Some("v3-after-merge\n"))],
        "after merge",
    );

    // Case 2: local `main` advances further to C past `pinned_base_b`!
    git(&repo, &["switch", "-q", "main"]);
    let _moved_main_c = commit(
        &repo,
        &[("moved_main.txt", Some("should-not-affect-pinned-base\n"))],
        "main C",
    );

    let script = json!({
        "turns": [
            {"tool_calls": [{"id": "c-diff", "tool": "diff", "arguments": "{}"}]},
            {"text": FINAL_ANSWER}
        ]
    });
    let repo_str = repo.to_str().unwrap();

    // Run 1: pinned base = B, head = topic_before_merge (merge_base = A).
    // Even though local `main` moved to C, diff shows ONLY feature.txt (A..topic_before_merge),
    // and never reverts base.txt or moved_main.txt!
    let run_before = run_script(
        &root,
        "before-merge",
        &script,
        &[
            "--repo",
            repo_str,
            "--base",
            &pinned_base_b,
            "--head",
            &topic_before_merge,
        ],
        None,
        &[],
    );
    assert_eq!(run_before.code(), Some(0), "{}", run_before.stderr());
    let diff_before = run_before.by_call("c-diff")["result"].as_str().unwrap();
    assert!(diff_before.contains("v2-from-topic"), "{diff_before}");
    assert!(!diff_before.contains("base.txt"), "{diff_before}");
    assert!(!diff_before.contains("moved_main.txt"), "{diff_before}");

    // Run 2: pinned base = B, head = merged_head (head merged B, so merge_base moved to B).
    // Local `main` is at C, yet diff uses pinned base B (merge_base(B, merged_head) == B),
    // showing only feature.txt (v1 -> v3-after-merge) and never moved_main.txt or base.txt!
    let run_after = run_script(
        &root,
        "after-merge",
        &script,
        &[
            "--repo",
            repo_str,
            "--base",
            &pinned_base_b,
            "--head",
            &merged_head,
        ],
        None,
        &[],
    );
    assert_eq!(run_after.code(), Some(0), "{}", run_after.stderr());
    let diff_after = run_after.by_call("c-diff")["result"].as_str().unwrap();
    assert!(diff_after.contains("v3-after-merge"), "{diff_after}");
    assert!(!diff_after.contains("base.txt"), "{diff_after}");
    assert!(!diff_after.contains("moved_main.txt"), "{diff_after}");

    // Unrelated histories return a clean tool error instead of an empty diff.
    git(&repo, &["checkout", "-q", "--orphan", "orphan-branch"]);
    git(&repo, &["rm", "-rfq", "."]);
    let orphan_sha = commit(&repo, &[("orphan.txt", Some("unrelated\n"))], "orphan");
    let run_orphan = run_script(
        &root,
        "unrelated",
        &script,
        &[
            "--repo",
            repo_str,
            "--base",
            &pinned_base_b,
            "--head",
            &orphan_sha,
        ],
        None,
        &[],
    );
    assert_eq!(run_orphan.code(), Some(0), "{}", run_orphan.stderr());
    let r_orphan = run_orphan.by_call("c-diff");
    assert_eq!(r_orphan["status"], "error", "{r_orphan}");
    assert!(
        r_orphan["result"].as_str().unwrap().contains("merge base"),
        "{r_orphan}"
    );
}

#[test]
fn d3_and_d4_github_pr_reads_recorded_fixture_redacts_token_and_loads_pr_context() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let base = commit(&repo, &[("a.rs", Some("fn a() {}\n"))], "base");
    let head = commit(&repo, &[("a.rs", Some("fn a() { 1; }\n"))], "head");

    let secret_token = "ghp_secret_token_issue63_never_leak";
    // Copy fixtures into a temp dir and add multi-page issue comments + a copy of the secret token
    // inside a comment body to prove kernel redaction scrubs it from tool output, events, and logs.
    let fx_dir = root.join("gh-fixture");
    fs::create_dir_all(&fx_dir).unwrap();
    let src_fx = fixtures_dir();
    for name in [
        "pull_request.json",
        "review_comments.json",
        "check_runs.json",
    ] {
        fs::copy(src_fx.join(name), fx_dir.join(name)).unwrap();
    }
    fs::write(
        fx_dir.join("issue_comments.page1.json"),
        format!(
            r#"[{{"id":1001,"user":{{"login":"reviewer-a"}},"created_at":"2026-12-13T10:00:00Z","body":"Please confirm symlink handling. {secret_token}"}}]"#
        ),
    )
    .unwrap();
    fs::write(
        fx_dir.join("issue_comments.page2.json"),
        r#"[{"id":1002,"user":{"login":"reviewer-c"},"created_at":"2026-12-13T10:01:00Z","body":"Page two comment."}]"#,
    )
    .unwrap();

    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-gh", "tool": "github-pr", "arguments": r#"{"section":"all","max_pages":1}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });

    let run = run_script(
        &root,
        "gh-pr",
        &script,
        &[
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head,
            "--github-fixture",
            fx_dir.to_str().unwrap(),
        ],
        None,
        &[("GITHUB_TOKEN", secret_token)],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());

    // pr-context loaded as a context-pack plugin.
    assert!(
        run.events.iter().any(|e| e["event"] == "plugin_loaded"
            && e["point"] == "context-pack"
            && e["plugin"] == "pr-context"),
        "{:?}",
        run.events
    );

    let r_gh = run.by_call("c-gh");
    assert_eq!(r_gh["status"], "ok", "{r_gh}");
    let text = r_gh["result"].as_str().unwrap();
    assert!(text.contains("Pull request #63:"), "{text}");
    assert!(
        text.contains("Adds diff, history, and PR context tools."),
        "{text}"
    );
    assert!(text.contains("Please confirm symlink handling."), "{text}");
    assert!(
        text.contains("[issue comments truncated at pagination cap]"),
        "{text}"
    );
    assert!(text.contains("src/git.rs:42"), "{text}");
    assert!(
        text.contains("harness (status=completed, conclusion=success)"),
        "{text}"
    );

    // Token must NEVER appear in tool output, event log, stdout, or stderr!
    let all_events = serde_json::to_string(&run.events).unwrap();
    let stdout = String::from_utf8_lossy(&run.output.stdout);
    let stderr = run.stderr();
    assert!(!text.contains(secret_token), "{text}");
    assert!(text.contains("[REDACTED]"), "{text}");
    assert!(!all_events.contains(secret_token), "{all_events}");
    assert!(!stdout.contains(secret_token), "{stdout}");
    assert!(!stderr.contains(secret_token), "{stderr}");
}

#[test]
fn github_cli_flags_validate_combinations_and_origin() {
    for (args, want) in [
        (&["--pr", "63"][..], "`--pr` needs `--github-repo`"),
        (
            &["--github-repo", "a/b"][..],
            "`--github-repo` needs `--pr`",
        ),
        (
            &["--github-api-url", "https://api.github.com"][..],
            "`--github-api-url` needs `--pr` and `--github-repo`",
        ),
        (
            &["--pr", "0", "--github-repo", "a/b"][..],
            "`--pr` must be a positive integer",
        ),
        (
            &["--pr", "63", "--github-repo", "../evil"][..],
            "`--github-repo`:",
        ),
        (
            &[
                "--pr",
                "63",
                "--github-repo",
                "a/b",
                "--github-api-url",
                "http://api.github.com",
            ][..],
            "`--github-api-url`:",
        ),
    ] {
        let output = Command::new(BIN)
            .args(["--out-dir", "x", "--provider", "fake"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(want), "{args:?}: `{want}` not in {stderr}");
    }
}

#[test]
fn a_read_cut_that_redaction_shrinks_below_the_bound_still_says_it_is_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    // Two copies of a held secret and plain filler pass the 16 KiB bound plus the 4 KiB read
    // headroom, so git stops at the cap inside the filler. Redaction then leaves less than the
    // bound, so the kernel cuts nothing. The redacted result also fits the 4 KiB cut of an
    // event text field, so the test sees its end.
    let key = format!("planted-{}", "Q".repeat(9_000));
    let base = commit(&repo, &[("a.txt", Some("old\n"))], "base");
    for i in 0..4 {
        let subject = format!("filler {i} {}", "f".repeat(1_000));
        commit(&repo, &[("f.txt", Some(&subject))], &subject);
    }
    let filler = format!("{}\n", "f".repeat(79)).repeat(40);
    let lines = format!("{key}\n{key}\n{filler}");
    commit(&repo, &[("a.txt", Some(&lines))], &key);
    let head = commit(&repo, &[("b.txt", Some("b\n"))], &key);

    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-diff", "tool": "diff", "arguments": r#"{"path":"a.txt"}"#},
                    {"id": "c-log", "tool": "git-log", "arguments": r#"{"max_count":10}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let run = run_script(
        &root,
        "redacted-cut",
        &script,
        &[
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head,
        ],
        None,
        &[("BYTEMARK_FAKE_PROVIDER_KEY", &key)],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());

    for (call, notice) in [
        (
            "c-diff",
            "[diff output truncated at the read cap; later changes are missing]",
        ),
        (
            "c-log",
            "[git-log output truncated at the read cap; older commits are missing]",
        ),
    ] {
        let result = run.by_call(call);
        assert_eq!(result["status"], "ok", "{result}");
        let text = result["result"].as_str().unwrap();
        assert!(!text.contains(&key), "{call}");
        assert!(text.contains("[REDACTED]"), "{call}: {text}");
        // The kernel cut nothing, so only the tool's notice tells the model the result is partial.
        assert_eq!(result["bytes_cut"], 0, "{call}: {result}");
        assert!(text.ends_with(notice), "{call}: {text}");
    }
}

#[test]
fn each_registered_tool_takes_the_shared_ceiling_and_rejects_one_more() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    // One change in the middle of 61 lines, so the hunk header shows how much context the kernel
    // returned.
    let lines = |middle: &str| {
        (1..=61)
            .map(|i| {
                if i == 31 {
                    middle.to_string()
                } else {
                    format!("line {i}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };
    let base = commit(&repo, &[("a.txt", Some(&lines("old")))], "base");
    let head = commit(&repo, &[("a.txt", Some(&lines("new")))], "head");

    let max_context = plugin_api::MAX_DIFF_CONTEXT_LINES;
    let max_count = plugin_api::MAX_LOG_COUNT;
    let max_pages = plugin_api::MAX_GITHUB_PAGES;
    let calls = [
        ("diff", format!(r#"{{"context":{max_context}}}"#), "ok"),
        (
            "diff",
            format!(r#"{{"context":{}}}"#, max_context + 1),
            "error",
        ),
        ("git-log", format!(r#"{{"max_count":{max_count}}}"#), "ok"),
        (
            "git-log",
            format!(r#"{{"max_count":{}}}"#, max_count + 1),
            "error",
        ),
        (
            "github-pr",
            format!(r#"{{"section":"comments","max_pages":{max_pages}}}"#),
            "ok",
        ),
        (
            "github-pr",
            format!(r#"{{"section":"comments","max_pages":{}}}"#, max_pages + 1),
            "error",
        ),
    ];
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (tool, arguments, _))| json!({"id": format!("c{i}"), "tool": tool, "arguments": arguments}))
        .collect();
    let script = json!({"turns": [{"tool_calls": tool_calls}, {"text": FINAL_ANSWER}]});
    let run = run_script(
        &root,
        "ceilings",
        &script,
        &[
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head,
            "--github-fixture",
            fixtures_dir().to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    for (i, (tool, arguments, status)) in calls.iter().enumerate() {
        let result = run.by_call(&format!("c{i}"));
        assert_eq!(result["status"], *status, "{tool} {arguments}: {result}");
    }
    // The kernel returned all 20 context lines on each side of line 31.
    let diff = run.by_call("c0")["result"].as_str().unwrap();
    assert!(diff.contains("@@ -11,41 +11,41 @@"), "{diff}");
}
