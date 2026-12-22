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
    requests: Vec<Value>,
    out_dir: PathBuf,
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
    let requests = fs::read_to_string(&requests_path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    Run {
        output,
        events,
        requests,
        out_dir: out,
    }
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

    // Large file to exceed the default 50 KiB output bound in diff.
    let big_body = (1..=700)
        .map(|i| format!("pub const ITEM_{i:03}: &str = \"{}\";", "a".repeat(55)))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(big_body.len() > 60_000);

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
                    {"id": "c-diff-page1", "tool": "diff", "arguments": r#"{"path":"src/big.rs","offset":1,"limit":5}"#},
                    {"id": "c-diff-page2", "tool": "diff", "arguments": r#"{"path":"src/big.rs","offset":6,"limit":5}"#},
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

    // Big diff paginates under the default 50 KiB bound without a kernel cut. The event text
    // is cut to 4 KiB, so inspect the full bounded size through the event byte counts.
    let r_big = run.by_call("c-diff-big");
    assert_eq!(r_big["status"], "ok");
    assert_eq!(r_big["bytes_cut"], 0, "{r_big}");
    let big_bytes = r_big["bytes"].as_u64().unwrap();
    assert!(
        big_bytes > 40_000 && big_bytes <= 51_200,
        "default bound page size: {r_big}"
    );

    let page1 = run.by_call("c-diff-page1");
    assert_eq!(page1["status"], "ok");
    let page1_text = page1["result"].as_str().unwrap();
    assert!(page1_text.contains("+++ b/src/big.rs"), "{page1_text}");
    assert!(page1_text.ends_with("next offset: 6]"), "{page1_text}");

    let page2 = run.by_call("c-diff-page2");
    assert_eq!(page2["status"], "ok");
    let page2_text = page2["result"].as_str().unwrap();
    assert!(page2_text.contains("@@ -0,0 +1,700 @@"), "{page2_text}");
    assert!(page2_text.contains("+pub const ITEM_001:"), "{page2_text}");
    assert!(page2_text.ends_with("next offset: 11]"), "{page2_text}");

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

    // Lowered 200-byte bound keeps the page within the bound and states the next offset.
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
    assert_eq!(r_small["bytes_cut"], 0, "{r_small}");
    let small_text = r_small["result"].as_str().unwrap();
    assert!(small_text.len() <= 200, "{}", small_text.len());
    assert!(small_text.contains("next offset:"), "{small_text}");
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

/// The prompt of a review whose pull request has `body`, while the harness holds `secret`.
fn prompt_for_pr_body(root: &Path, name: &str, body: &str, secret: &str) -> String {
    let fixture = root.join(format!("{name}-fixture"));
    fs::create_dir_all(&fixture).unwrap();
    let recorded = fs::read_to_string(fixtures_dir().join("pull_request.json")).unwrap();
    let mut pull_request: Value = serde_json::from_str(&recorded).unwrap();
    pull_request["body"] = json!(body);
    fs::write(fixture.join("pull_request.json"), pull_request.to_string()).unwrap();
    let run = run_script(
        root,
        name,
        &json!({"turns": [{"text": FINAL_ANSWER}]}),
        &["--github-fixture", fixture.to_str().unwrap()],
        None,
        &[("BYTEMARK_FAKE_PROVIDER_KEY", secret)],
    );
    assert_eq!(run.code(), Some(0), "{name}: {}", run.stderr());
    let prompt = run.requests[0]["prompt"].as_str().unwrap().to_string();
    assert!(
        prompt.contains("pull_request: #63 Give the model diff")
            && prompt.contains("labels: harness, enhancement"),
        "{name}: {prompt}"
    );
    prompt
}

/// Issue #262: `pr-context` cuts a long description at 4 KiB, and cuts it again when its escaped
/// form is too long. A held secret across either cut leaves no part in the prompt.
#[test]
fn a_held_secret_across_a_pr_body_cut_leaves_no_part_in_the_prompt() {
    const NOTICE: &str = "[PR body truncated]";
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    // Each place in the value is different, so any part of it is easy to find.
    let secret: String = (0..20).map(|i| format!("Hk{:03}", i * 37 % 1000)).collect();
    let tail = " tail".repeat(40);
    // One control character is 1 byte in the description and 6 bytes in its escaped form.
    let escaped = "\u{1}".repeat(1_360);
    let mut failures = Vec::new();
    for (name, body, truncated) in [
        // Ten bytes of the secret come before byte 4,096.
        (
            "raw-cut",
            format!("{}{secret}{tail}", "x".repeat(4_086)),
            true,
        ),
        // The whole text is far below 4 KiB, but its escaped form passes 8 KiB inside the secret.
        ("escaped-cut", format!("{escaped}{secret}{tail}"), true),
        // With the marker in place of the secret, the description is exactly 4 KiB.
        (
            "fits-after-redaction",
            format!("{}{secret}", "x".repeat(4_086)),
            false,
        ),
    ] {
        let prompt = prompt_for_pr_body(&root, name, &body, &secret);
        let left: Vec<&str> = (0..=secret.len() - 5)
            .map(|at| &secret[at..at + 5])
            .filter(|part| prompt.contains(part))
            .collect();
        if !left.is_empty() {
            failures.push(format!("{name}: the prompt holds {left:?}"));
        }
        if !prompt.contains("[REDACTED]") {
            failures.push(format!("{name}: the prompt has no marker"));
        }
        if prompt.contains(NOTICE) != truncated {
            failures.push(format!("{name}: `{NOTICE}` is there: {}", !truncated));
        }
        let block = prompt
            .split("pull_request_body (untrusted data):\n")
            .nth(1)
            .and_then(|rest| rest.split_inclusive("\n```").next())
            .unwrap();
        let text: String = serde_json::from_str(block.lines().nth(1).unwrap()).unwrap();
        if text.len() > 4_096 || block.len() > 8_192 {
            failures.push(format!("{name}: {} and {} bytes", text.len(), block.len()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The description is escaped for the prompt. A held secret with characters that change in the
/// escaped form is still found and removed.
#[test]
fn a_held_secret_that_the_prompt_escapes_is_redacted_in_a_pr_body() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    for (name, middle) in [
        ("quote", "\""),
        ("backslash", "\\"),
        ("close-tag", "</"),
        ("fence", "```"),
        ("control", "\u{1}"),
        ("bidi", "\u{202e}"),
        ("line-break", "\n"),
    ] {
        let secret = format!("HeldLeft0123{middle}HeldRight4567");
        let prompt = prompt_for_pr_body(&root, name, &format!("before {secret} after"), &secret);
        assert!(
            prompt.contains("before [REDACTED] after"),
            "{name}: {prompt}"
        );
        assert!(
            !prompt.contains("HeldLeft") && !prompt.contains("HeldRight"),
            "{name}: {prompt}"
        );
    }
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
    // Several copies of a held secret and plain filler pass the 50 KiB bound plus the 4 KiB read
    // headroom, so git stops at the cap inside the filler. Redaction then leaves less than the
    // bound, so the kernel cuts nothing. The redacted result also fits the 4 KiB cut of an
    // event text field, so the test sees its end.
    let key = format!("planted-{}", "Q".repeat(9_000));
    let base = commit(&repo, &[("a.txt", Some("old\n"))], "base");
    for i in 0..629 {
        let subject = format!("filler {i} {}", "f".repeat(1_000));
        commit(&repo, &[("f.txt", Some(&subject))], &subject);
    }
    for i in 0..629 {
        let name = format!("key_{i}.txt");
        commit(&repo, &[(&name, Some("key\n"))], &key);
    }
    let filler = format!("{}\n", "f".repeat(79)).repeat(40);
    let lines = format!("{}{filler}", format!("{key}\n").repeat(7));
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

    let diff_result = run.by_call("c-diff");
    assert_eq!(diff_result["status"], "ok", "{diff_result}");
    let diff_text = diff_result["result"].as_str().unwrap();
    assert!(!diff_text.contains(&key), "{diff_text}");
    assert!(diff_text.contains("[REDACTED]"), "{diff_text}");
    // The kernel cut nothing, so only the tool's notice tells the model the result is partial.
    assert_eq!(diff_result["bytes_cut"], 0, "{diff_result}");
    assert!(
        diff_text.contains("diff output truncated at the read cap"),
        "{diff_text}"
    );
    assert!(diff_text.contains("next offset:"), "{diff_text}");

    let log_result = run.by_call("c-log");
    assert_eq!(log_result["status"], "ok", "{log_result}");
    let log_text = log_result["result"].as_str().unwrap();
    assert!(!log_text.contains(&key), "{log_text}");
    assert!(log_text.contains("[REDACTED]"), "{log_text}");
    assert_eq!(log_result["bytes_cut"], 0, "{log_result}");
    assert!(
        log_text.ends_with("[git-log output truncated at the read cap; older commits are missing]"),
        "{log_text}"
    );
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

#[cfg(all(feature = "read", feature = "grep", feature = "jq"))]
#[test]
fn issue_83_secret_prefixes_cut_by_read_cap_are_redacted() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);

    // 7,008-byte dummy secret (`PLANTED-` + 7,000 `Q`s), matching issue #83 and H2's `\u0050`.
    let big_key = format!("PLANTED-{}", "Q".repeat(7_000));
    let big_prefix = "PLANTED-Q";
    // Long filename-safe secret (171 bytes) so `zzz_{path_key}.txt` straddles `pr-context`'s real
    // ~50 KiB stats cap cleanly.
    let path_key = format!("pathsecret-{}", "Z".repeat(160));
    let path_prefix = "pathsecret-ZZZ";
    // Multi-line secret to verify H4 (`git diff`) and M1a (`read`/`grep` line boundaries).
    let multiline_key = "FIRST_TOKEN_123\nSECOND_TOKEN_456";
    let multiline_first = "FIRST_TOKEN_123";
    let multiline_second = "SECOND_TOKEN_456";

    let base = commit(
        &repo,
        &[
            ("diff_target.txt", Some("base\n")),
            ("blame_target.txt", Some("base\n")),
            ("read_target.txt", Some("base\n")),
        ],
        "base",
    );

    // `git log` lists newest commits first. Put several 7,008-byte copies and ~2,500 bytes of
    // filler ahead of another copy so one copy straddles `git-log`'s 55,296-byte read cap
    // (`51,200 + 4,096`). After redaction, the whole output is ~1 KiB, which fits inside the
    // 4,096-byte event text limit so we can inspect the entire output including the cut tail.
    commit(
        &repo,
        &[("log_1.txt", Some("1\n"))],
        &format!("{big_key} {big_key} {big_key} {big_key}"),
    );
    commit(
        &repo,
        &[("log_2.txt", Some("2\n"))],
        &format!("middle-{}", "m".repeat(2_500)),
    );
    commit(
        &repo,
        &[("log_3.txt", Some("3\n"))],
        &format!("{big_key} {big_key}"),
    );
    commit(
        &repo,
        &[("log_4.txt", Some("4\n"))],
        &format!("{big_key} {big_key}"),
    );

    // `diff_target.txt`: eight 7,008-byte copies plus ~2,500 bytes of filler so a copy straddles
    // `diff`'s 55,296-byte read cap; redaction shrinks the output to ~3 KiB so the full output
    // including the cut tail is visible in events.
    let diff_pad = format!("{}\n", "d".repeat(99)).repeat(25); // 2,500 bytes
    let diff_body = format!("{}{diff_pad}{big_key}\n", format!("{big_key}\n").repeat(7));

    // `blame_target.txt`: 60 lines of `big_key` (~7,058 porcelain bytes per line) so a line
    // straddles `git-blame`'s real porcelain cap (`8 * 51_200 = 409_600` bytes), while
    // post-redaction formatted output (~1 KiB) fits cleanly inside tool and event bounds.
    let blame_body = format!("{big_key}\n").repeat(60);

    // `read_target.txt`: multiline secret on lines 1-2, `REAL_LINE_3` on line 3, `big_key` on line 4.
    let read_body = format!("{multiline_key}\nREAL_LINE_3\n{big_key}\n");

    // JSON files for H2 (`\u0050`-escaped, literal, and jq-synthesized `.a + .b`).
    let escaped_json = format!(r#"{{"key":"\u0050{}"}}"#, &big_key[1..]);
    let literal_json = format!(r#"{{"key":"{big_key}"}}"#);
    let parts_json = format!(r#"{{"a":"PLANTED-","b":"{}"}}"#, "Q".repeat(7_000));

    // Calibrate filler filenames for `pr-context` (`stats_cap` ≈ `51_200 - header_bytes`,
    // including the bounded PR body) so `zzz_{path_key}.txt` genuinely straddles the real
    // `diff --numstat` cap.
    let mut pr_files: Vec<(String, String)> = Vec::new();
    for i in 0..629 {
        pr_files.push((
            format!("dir_{i:03}_{}/file.txt", "p".repeat(58)),
            format!("v{i}\n"),
        ));
    }
    pr_files.push((format!("zzz_{path_key}.txt"), "secret-name\n".to_string()));

    let mut head_entries: Vec<(&str, Option<&str>)> = vec![
        ("diff_target.txt", Some(&diff_body)),
        ("blame_target.txt", Some(&blame_body)),
        ("read_target.txt", Some(&read_body)),
        ("key.json", Some(&escaped_json)),
        ("literal.json", Some(&literal_json)),
        ("parts.json", Some(&parts_json)),
    ];
    for (name, content) in &pr_files {
        head_entries.push((name.as_str(), Some(content.as_str())));
    }
    let head = commit(&repo, &head_entries, "head with planted secrets");

    // M3 calibration assertions: verify from raw git outputs that secrets actually straddle the
    // real kernel read caps of `diff` (55,296), `git-log` (55,296), and `git-blame` (409,600).
    let assert_straddles = |reader: &str, raw: &str, needle: &str, cap: usize| {
        let mut from = 0;
        let mut crossed = false;
        while let Some(found) = raw[from..].find(needle) {
            let start = from + found;
            let end = start + needle.len();
            if start < cap && end > cap {
                crossed = true;
                break;
            }
            from = start + 1;
        }
        assert!(
            crossed,
            "{reader} fixture did not straddle real cap {cap} (raw len={})",
            raw.len()
        );
    };

    let raw_diff = git(
        &repo,
        &["diff", "-p", "-U3", &base, &head, "--", "diff_target.txt"],
    );
    assert_straddles("diff", &raw_diff, &big_key, 51_200 + 4_096);

    let raw_log = git(
        &repo,
        &["log", "-n", "10", "--format=%H %aI %an | %s", &head],
    );
    assert_straddles("git-log", &raw_log, &big_key, 51_200 + 4_096);

    let raw_blame = git(
        &repo,
        &["blame", "--porcelain", &head, "--", "blame_target.txt"],
    );
    assert_straddles("git-blame", &raw_blame, &big_key, 51_200 * 8);

    let raw_numstat = git(&repo, &["diff", "--numstat", &base, &head]);

    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-diff", "tool": "diff", "arguments": r#"{"path":"diff_target.txt"}"#},
                    {"id": "c-diff-multi", "tool": "diff", "arguments": r#"{"path":"read_target.txt"}"#},
                    {"id": "c-log", "tool": "git-log", "arguments": r#"{"max_count":10}"#},
                    {"id": "c-blame", "tool": "git-blame", "arguments": r#"{"path":"blame_target.txt"}"#},
                    {"id": "c-read-line2", "tool": "read", "arguments": r#"{"path":"read_target.txt","offset":2,"limit":1}"#},
                    {"id": "c-read-line3", "tool": "read", "arguments": r#"{"path":"read_target.txt","offset":3,"limit":1}"#},
                    {"id": "c-grep", "tool": "grep", "arguments": r#"{"pattern":"REAL_LINE_3","path":"read_target.txt"}"#},
                    {"id": "c-jq-escaped", "tool": "jq", "arguments": r#"{"path":"key.json","filter":".key"}"#},
                    {"id": "c-jq-literal", "tool": "jq", "arguments": r#"{"path":"literal.json","filter":".key"}"#},
                    {"id": "c-jq-synth", "tool": "jq", "arguments": r#"{"path":"parts.json","filter":".a + .b"}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });

    let operator_yaml = "version: 1\nsettings:\n  output-bounds:\n    jq: 128\n";

    let run = run_script(
        &root,
        "issue-83-redaction-cap",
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
        Some(operator_yaml),
        &[
            ("BYTEMARK_FAKE_PROVIDER_KEY", &big_key),
            ("GH_TOKEN", &path_key),
            ("GITHUB_TOKEN", multiline_key),
        ],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());

    // Confirm `pr-context`'s real `stats_cap` was genuinely straddled by `path_key` and inspect
    // the packed prompt itself in recorded turn-1 request.
    assert!(
        run.requests.len() >= 2,
        "expected prompt + tool-result requests: {:?}",
        run.requests
    );
    let packed_prompt = run.requests[0]["prompt"].as_str().unwrap();
    let header_end = packed_prompt
        .find("diff_stats:")
        .expect("packed prompt must contain pr-context diff_stats");
    let header_block = &packed_prompt[..header_end];
    let header_bytes: usize = header_block
        .lines()
        .map(|l| l.len() + 1)
        .sum::<usize>()
        .saturating_add(64);
    let actual_stats_cap = 51_200usize.saturating_sub(header_bytes).max(256);
    assert_straddles("pr-context", &raw_numstat, &path_key, actual_stats_cap);
    assert!(
        packed_prompt.contains("[diff_stats truncated at kernel cap]"),
        "expected pr-context truncation marker in packed prompt"
    );
    assert!(
        packed_prompt.contains("[REDACTED]") || packed_prompt.contains("[RE"),
        "expected redacted stats tail in packed prompt"
    );

    // Medium 3: positively assert every expected tool call_id appears in the recorded provider
    // `tool_results` before asserting zero secret prefixes across events and provider requests.
    let expected_calls = [
        "c-diff",
        "c-diff-multi",
        "c-log",
        "c-blame",
        "c-read-line2",
        "c-read-line3",
        "c-grep",
        "c-jq-escaped",
        "c-jq-literal",
        "c-jq-synth",
    ];
    let provider_tool_results: Vec<&Value> = run
        .requests
        .iter()
        .filter_map(|req| req.get("tool_results").and_then(Value::as_array))
        .flatten()
        .collect();
    for call in expected_calls {
        assert!(
            provider_tool_results
                .iter()
                .any(|item| item["call"].as_str() == Some(call)),
            "provider tool_results must record call `{call}`: {provider_tool_results:?}"
        );
    }

    // Every serialized event AND every recorded provider request (packed prompt + tool outcomes)
    // must contain NO prefix of any planted secret.
    let forbidden = [big_prefix, path_prefix, multiline_first, multiline_second];
    for event in &run.events {
        let serialized = event.to_string();
        for prefix in forbidden {
            assert!(
                !serialized.contains(prefix),
                "leaked secret prefix `{prefix}` in event: {serialized}"
            );
        }
    }
    for req in &run.requests {
        let serialized = req.to_string();
        for prefix in forbidden {
            assert!(
                !serialized.contains(prefix),
                "leaked secret prefix `{prefix}` in request: {serialized}"
            );
        }
    }

    // Positive assertions across every reader including `git-blame`, multiline `diff`, `read`,
    // `grep`, and `jq` (escaped, literal, synthesized).
    for call in [
        "c-diff",
        "c-diff-multi",
        "c-log",
        "c-blame",
        "c-read-line2",
        "c-jq-escaped",
        "c-jq-literal",
        "c-jq-synth",
    ] {
        let result = run.by_call(call);
        assert_eq!(result["status"], "ok", "{call}: {result}");
        let text = result["result"].as_str().unwrap();
        assert!(text.contains("[REDACTED]"), "{call}: {text}");
    }

    // `git-blame` hit the real porcelain cap and returned redacted lines with truncation marker.
    let blame_text = run.by_call("c-blame")["result"].as_str().unwrap();
    assert!(
        blame_text.contains("[git-blame output truncated at kernel cap]"),
        "c-blame: {blame_text}"
    );

    // H4: multiline secret in `diff` redacted both `+` lines cleanly.
    let diff_multi = run.by_call("c-diff-multi")["result"].as_str().unwrap();
    assert!(
        diff_multi.contains("+[REDACTED]\n+[REDACTED]\n+REAL_LINE_3"),
        "c-diff-multi: {diff_multi}"
    );

    // M1a: line numbers preserved in `read` and `grep`.
    assert_eq!(
        run.by_call("c-read-line2")["result"].as_str().unwrap(),
        "2: [REDACTED]\n[showing lines 2-2 of 4; next offset: 3]"
    );
    assert_eq!(
        run.by_call("c-read-line3")["result"].as_str().unwrap(),
        "3: REAL_LINE_3\n[showing lines 3-3 of 4; next offset: 4]"
    );
    assert_eq!(
        run.by_call("c-grep")["result"].as_str().unwrap(),
        "read_target.txt:3: REAL_LINE_3"
    );

    // H2: `jq` at 128-byte bound returned exact redacted output, never truncated secret prefixes.
    for call in ["c-jq-escaped", "c-jq-literal"] {
        assert_eq!(
            run.by_call(call)["result"].as_str().unwrap(),
            "\"[REDACTED]\"",
            "{call}"
        );
    }
    // Synthesized `.a + .b` (7,008 raw bytes) is redacted through `OutputRedactor`
    // before serialization, yielding a complete redacted JSON string without truncation.
    assert_eq!(
        run.by_call("c-jq-synth")["result"].as_str().unwrap(),
        "\"[REDACTED]\""
    );
}

#[cfg(all(feature = "in-diff", feature = "jq"))]
#[test]
fn issue_83_in_diff_and_jq_preserve_contracts_when_tokens_match_paths_or_json() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);

    let base = commit(&repo, &[("base.txt", Some("base\n"))], "base");
    let head = commit(
        &repo,
        &[
            ("123456.txt", Some("new line\n")),
            ("data.json", Some(r#"{"key":123456,"ok":true}"#)),
        ],
        "head",
    );

    let answer_with_finding = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": [{\"id\": \"F1\", \"file\": \"123456.txt\", \"line\": 1, \"severity\": \"low\", \"title\": \"In diff\", \"summary\": \"On changed line.\"}]}\n```\n";
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-diff", "tool": "diff", "arguments": r#"{"path":"123456.txt"}"#},
                    {"id": "c-jq-ok", "tool": "jq", "arguments": r#"{"path":"data.json","filter":".ok"}"#},
                    {"id": "c-jq-key", "tool": "jq", "arguments": r#"{"path":"data.json","filter":".key"}"#}
                ]
            },
            {"text": answer_with_finding}
        ]
    });

    let fixtures = fixtures_dir();
    let args = [
        "--repo",
        repo.to_str().unwrap(),
        "--base",
        &base,
        "--head",
        &head,
        "--github-fixture",
        fixtures.to_str().unwrap(),
    ];

    let matching = run_script(
        &root,
        "matching-token",
        &script,
        &args,
        None,
        &[("GITHUB_TOKEN", "123456")],
    );
    assert_eq!(matching.code(), Some(0), "{}", matching.stderr());

    let control = run_script(
        &root,
        "control-token",
        &script,
        &args,
        None,
        &[("GITHUB_TOKEN", "unrelated-control-token")],
    );
    assert_eq!(control.code(), Some(0), "{}", control.stderr());

    // H1 + #89: `in-diff` keeps the finding on `123456.txt` line 1 with and without a matching
    // credential, while #89's sink redaction masks `finding.file` in the persisted result.
    let matching_result: Value =
        serde_json::from_str(&fs::read_to_string(matching.out_dir.join("result.json")).unwrap())
            .unwrap();
    let control_result: Value =
        serde_json::from_str(&fs::read_to_string(control.out_dir.join("result.json")).unwrap())
            .unwrap();
    assert_eq!(
        matching_result["findings"].as_array().unwrap().len(),
        1,
        "H1 regression: matching token dropped in-diff finding"
    );
    assert_eq!(control_result["findings"].as_array().unwrap().len(), 1);
    assert_eq!(
        matching_result["findings"][0]["id"],
        control_result["findings"][0]["id"]
    );
    assert_eq!(
        matching_result["findings"][0]["line"],
        control_result["findings"][0]["line"]
    );
    assert_eq!(matching_result["findings"][0]["file"], "[REDACTED].txt");
    assert_eq!(control_result["findings"][0]["file"], "123456.txt");

    // Display outputs (`diff`, `pr-context` in packed prompt) still redact `123456`.
    let diff_out = matching.by_call("c-diff")["result"].as_str().unwrap();
    assert!(
        !diff_out.contains("123456"),
        "diff leaked token: {diff_out}"
    );
    assert!(diff_out.contains("[REDACTED]"), "diff: {diff_out}");
    let prompt = matching.requests[0]["prompt"].as_str().unwrap();
    assert!(
        !prompt.contains("123456"),
        "packed prompt leaked token: {prompt}"
    );
    assert!(prompt.contains("[REDACTED]"), "prompt: {prompt}");

    // M1c: `jq` querying `.ok` succeeds on `{"key":123456,"ok":true}` while `.key` is redacted.
    assert_eq!(matching.by_call("c-jq-ok")["status"], "ok");
    assert_eq!(matching.by_call("c-jq-ok")["result"], "true");
    assert_eq!(matching.by_call("c-jq-key")["status"], "ok");
    assert_eq!(matching.by_call("c-jq-key")["result"], "\"[REDACTED]\"");
    assert_eq!(control.by_call("c-jq-ok")["result"], "true");
}

#[cfg(all(feature = "read", feature = "grep", feature = "jq"))]
#[test]
fn issue_83_jq_synthesized_escapes_multiline_short_lines_and_json_key_collisions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);

    // High 1: 7,008-byte key with embedded quote (`"`), backslash (`\`), newline (`\n`), and
    // control char (`\u{0001}`) past byte 5,000, split across JSON fields so `jq` synthesizes it.
    let mut quoted_secret = format!("PLANTED-{}", "Q".repeat(7_000));
    quoted_secret.replace_range(5_100..5_104, "\"\\\n\u{0001}");
    assert_eq!(quoted_secret.len(), 7_008);
    let quoted_prefix = "PLANTED-QQQQQQQQ";

    // Medium 1: multiline secret whose first line `"E"` is short and collides with `[REDACTED]`.
    let short_multi_secret = "E\n\nSECOND_TOKEN_456";

    let nest_json = json!([
        { quoted_secret.clone(): [quoted_secret.clone()] },
        { "a": &quoted_secret[..100], "b": &quoted_secret[100..] }
    ])
    .to_string()
    .replace("PLANTED-", r"\u0050LANTED-");

    // Medium 2: colliding JSON keys in both key orders + nested object collisions.
    let collision_a = r#"{"[REDACTED]":"safe","xyzxyz":"other","ok":true,"nested":{"[REDACTED]":"inner-safe","xyzxyz":"inner-other"}}"#;
    let collision_b = r#"{"xyzxyz":"other","[REDACTED]":"safe","ok":true,"nested":{"xyzxyz":"inner-other","[REDACTED]":"inner-safe"}}"#;

    let base = commit(&repo, &[("base.txt", Some("base\n"))], "base");
    let head = commit(
        &repo,
        &[
            ("nest.json", Some(&nest_json)),
            ("collision_a.json", Some(collision_a)),
            ("collision_b.json", Some(collision_b)),
            ("unrelated.txt", Some("REAL_LINE_3\n")),
            ("multi.txt", Some("E\n\nSECOND_TOKEN_456\nREAL_LINE_4\n")),
        ],
        "head",
    );

    let op_config = root.join("operator-config.yaml");
    fs::write(
        &op_config,
        "version: 1\nsettings:\n  output-bounds:\n    jq: 128\n    read: 64\n    grep: 64\n",
    )
    .unwrap();

    let answer = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": [{\"id\": \"F1\", \"file\": \"unrelated.txt\", \"line\": 1, \"severity\": \"low\", \"title\": \"Keep unrelated\", \"summary\": \"Unrelated line stays intact.\"}]}\n```\n";
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-jq-0", "tool": "jq", "arguments": r#"{"path":"nest.json","filter":".[0]"}"#},
                    {"id": "c-jq-concat", "tool": "jq", "arguments": r#"{"path":"nest.json","filter":".[1].a + .[1].b"}"#},
                    {"id": "c-jq-nested-val", "tool": "jq", "arguments": r#"{"path":"nest.json","filter":"[{val: (.[1].a + .[1].b)}]"}"#},
                    {"id": "c-jq-nested-key", "tool": "jq", "arguments": r#"{"path":"nest.json","filter":"{((.[1].a + .[1].b)): \"v\"}"}"#},
                    {"id": "c-jq-col-a", "tool": "jq", "arguments": r#"{"path":"collision_a.json","filter":"."}"#},
                    {"id": "c-jq-col-b", "tool": "jq", "arguments": r#"{"path":"collision_b.json","filter":"."}"#},
                    {"id": "c-read-unrel", "tool": "read", "arguments": r#"{"path":"unrelated.txt"}"#},
                    {"id": "c-grep-unrel", "tool": "grep", "arguments": r#"{"path":"unrelated.txt","pattern":"REAL_LINE"}"#},
                    {"id": "c-diff-unrel", "tool": "diff", "arguments": r#"{"path":"unrelated.txt"}"#},
                    {"id": "c-read-multi", "tool": "read", "arguments": r#"{"path":"multi.txt"}"#},
                    {"id": "c-diff-multi", "tool": "diff", "arguments": r#"{"path":"multi.txt"}"#}
                ]
            },
            {"text": answer}
        ]
    });

    let fixtures = fixtures_dir();
    let run = run_script(
        &root,
        "jq-escapes-multiline-collision",
        &script,
        &[
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head,
            "--github-fixture",
            fixtures.to_str().unwrap(),
            "--operator-config",
            op_config.to_str().unwrap(),
        ],
        None,
        &[
            ("BYTEMARK_FAKE_PROVIDER_KEY", &quoted_secret),
            ("GH_TOKEN", short_multi_secret),
            ("GITHUB_TOKEN", "xyzxyz"),
        ],
    );
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());

    let expected_calls = [
        "c-jq-0",
        "c-jq-concat",
        "c-jq-nested-val",
        "c-jq-nested-key",
        "c-jq-col-a",
        "c-jq-col-b",
        "c-read-unrel",
        "c-grep-unrel",
        "c-diff-unrel",
        "c-read-multi",
        "c-diff-multi",
    ];
    let provider_tool_results: Vec<&Value> = run
        .requests
        .iter()
        .filter_map(|req| req.get("tool_results").and_then(Value::as_array))
        .flatten()
        .collect();
    for call in expected_calls {
        assert!(
            provider_tool_results
                .iter()
                .any(|item| item["call"].as_str() == Some(call)),
            "provider tool_results must record call `{call}`: {provider_tool_results:?}"
        );
    }

    // High 1: zero leaked prefixes in BOTH events.jsonl AND recorded provider tool_results.
    let forbidden = [quoted_prefix, "SECOND_TOKEN_456", "xyzxyz"];
    for event in &run.events {
        let s = event.to_string();
        for prefix in forbidden {
            assert!(!s.contains(prefix), "leaked `{prefix}` in event: {s}");
        }
    }
    for req in &run.requests {
        let s = req.to_string();
        for prefix in forbidden {
            assert!(!s.contains(prefix), "leaked `{prefix}` in request: {s}");
        }
    }
    for call in [
        "c-jq-0",
        "c-jq-concat",
        "c-jq-nested-val",
        "c-jq-nested-key",
    ] {
        let res = run.by_call(call);
        assert_eq!(res["status"], "ok", "{call}: {res}");
        assert!(
            res["result"].as_str().unwrap().contains("[REDACTED]"),
            "{call}: {res}"
        );
    }

    // Medium 1: unrelated file stays intact across read, grep, diff, and in-diff.
    assert_eq!(
        run.by_call("c-read-unrel")["result"].as_str().unwrap(),
        "1: REAL_LINE_3"
    );
    assert_eq!(
        run.by_call("c-grep-unrel")["result"].as_str().unwrap(),
        "unrelated.txt:1: REAL_LINE_3"
    );
    assert!(
        run.by_call("c-diff-unrel")["result"]
            .as_str()
            .unwrap()
            .contains("+REAL_LINE_3"),
        "c-diff-unrel: {}",
        run.by_call("c-diff-unrel")
    );
    let result_json: Value =
        serde_json::from_str(&fs::read_to_string(run.out_dir.join("result.json")).unwrap())
            .unwrap();
    assert_eq!(result_json["findings"].as_array().unwrap().len(), 1);
    assert_eq!(result_json["findings"][0]["file"], "unrelated.txt");

    // Medium 1: real multiline match (`E\n\nSECOND_TOKEN_456`) is redacted in both read and diff
    // while keeping `REAL_LINE_4` intact.
    let read_multi = run.by_call("c-read-multi")["result"].as_str().unwrap();
    assert!(
        read_multi.contains("1: [REDACTED]"),
        "read_multi: {read_multi}"
    );
    assert!(
        read_multi.contains("3: [REDACTED]"),
        "read_multi: {read_multi}"
    );
    assert!(
        read_multi.contains("4: REAL_LINE_4"),
        "read_multi: {read_multi}"
    );
    let diff_multi = run.by_call("c-diff-multi")["result"].as_str().unwrap();
    assert!(
        diff_multi.contains("+[REDACTED]\n+\n+[REDACTED]\n+REAL_LINE_4"),
        "diff_multi: {diff_multi}"
    );

    // Medium 2: colliding JSON keys in both orders + nested object preserve every entry.
    for call in ["c-jq-col-a", "c-jq-col-b"] {
        let parsed: Value =
            serde_json::from_str(run.by_call(call)["result"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["[REDACTED]"], "safe", "{call}: {parsed}");
        assert_eq!(parsed["[REDACTED]#2"], "other", "{call}: {parsed}");
        assert_eq!(parsed["ok"], true, "{call}: {parsed}");
        assert_eq!(
            parsed["nested"]["[REDACTED]"], "inner-safe",
            "{call}: {parsed}"
        );
        assert_eq!(
            parsed["nested"]["[REDACTED]#2"], "inner-other",
            "{call}: {parsed}"
        );
    }
}

#[test]
fn cli_redacts_unicode_escaped_diff_and_porcelain_blame_and_preserves_large_jq_integers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);

    let big_secret = format!("PLANTED-{}", "Q".repeat(7_000));
    let encoded_line = format!("{}{}\n", &big_secret[..1_008], r"\u0051".repeat(6_000));
    let blame_secret = "BRAVO77\n\nSECOND_TOKEN_456";

    let base = commit(&repo, &[("base.txt", Some("base\n"))], "base");
    commit(
        &repo,
        &[("blame.txt", Some("BRAVO77\n\n"))],
        "commit first part",
    );
    let head = commit(
        &repo,
        &[
            ("encoded.txt", Some(&encoded_line)),
            (
                "blame.txt",
                Some("BRAVO77\n\nSECOND_TOKEN_456\nREAL_LINE_3\n"),
            ),
            (
                "blame_padded.txt",
                Some(&format!(
                    "{}\nBRAVO77\n\nSECOND_TOKEN_456\nREAL_LINE_3\n",
                    "X".repeat(150_000)
                )),
            ),
            (
                "blame_padded_unrelated.txt",
                Some(&format!("{}\nBRAVO77\nREAL_LINE_2\n", "X".repeat(150_000))),
            ),
            ("unrelated.txt", Some("BRAVO77\nREAL_LINE_2\n")),
            (
                "number.json",
                Some(r#"{"id":123456789012345678901234567890,"secret":"xyzxyz"}"#),
            ),
        ],
        "head",
    );

    let op_config = root.join("operator-config.yaml");
    fs::write(
        &op_config,
        "version: 1\nsettings:\n  output-bounds:\n    git-blame: 42\n    jq: 128\n    read: 128\n",
    )
    .unwrap();

    let answer = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-diff-enc", "tool": "diff", "arguments": r#"{"path":"encoded.txt"}"#},
                    {"id": "c-read-enc", "tool": "read", "arguments": r#"{"path":"encoded.txt"}"#},
                    {"id": "c-blame-capped", "tool": "git-blame", "arguments": r#"{"path":"blame.txt"}"#},
                    {"id": "c-blame-range", "tool": "git-blame", "arguments": r#"{"path":"blame.txt","start_line":1,"end_line":1}"#},
                    {"id": "c-blame-padded", "tool": "git-blame", "arguments": r#"{"path":"blame_padded.txt","start_line":2,"end_line":2}"#},
                    {"id": "c-blame-padded-unrel", "tool": "git-blame", "arguments": r#"{"path":"blame_padded_unrelated.txt","start_line":2,"end_line":2}"#},
                    {"id": "c-blame-unrel", "tool": "git-blame", "arguments": r#"{"path":"unrelated.txt","start_line":1,"end_line":2}"#},
                    {"id": "c-jq-id", "tool": "jq", "arguments": r#"{"path":"number.json","filter":".id"}"#},
                    {"id": "c-jq-id-str", "tool": "jq", "arguments": r#"{"path":"number.json","filter":".id | tostring"}"#},
                    {"id": "c-jq-id-inc", "tool": "jq", "arguments": r#"{"path":"number.json","filter":".id + 1"}"#},
                    {"id": "c-jq-sec", "tool": "jq", "arguments": r#"{"path":"number.json","filter":".secret"}"#}
                ]
            },
            {"text": answer}
        ]
    });

    let fixtures = fixtures_dir();
    let run = run_script(
        &root,
        "encoded-diff-blame-bigint",
        &script,
        &[
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head,
            "--github-fixture",
            fixtures.to_str().unwrap(),
            "--operator-config",
            op_config.to_str().unwrap(),
        ],
        None,
        &[
            ("BYTEMARK_FAKE_PROVIDER_KEY", &big_secret),
            ("GH_TOKEN", blame_secret),
            ("GITHUB_TOKEN", "xyzxyz"),
        ],
    );
    assert_eq!(run.code(), Some(0), "stderr: {}", run.stderr());

    let expected_calls = [
        "c-diff-enc",
        "c-read-enc",
        "c-blame-capped",
        "c-blame-range",
        "c-blame-padded",
        "c-blame-padded-unrel",
        "c-blame-unrel",
        "c-jq-id",
        "c-jq-id-str",
        "c-jq-id-inc",
        "c-jq-sec",
    ];
    let provider_tool_results: Vec<&Value> = run
        .requests
        .iter()
        .filter_map(|req| req.get("tool_results").and_then(Value::as_array))
        .flatten()
        .collect();
    for call in expected_calls {
        assert!(
            provider_tool_results
                .iter()
                .any(|item| item["call"].as_str() == Some(call)),
            "provider tool_results must record call `{call}`: {provider_tool_results:?}"
        );
    }

    // Check BOTH events.jsonl AND provider tool_results for zero leaked prefixes on the encoded
    // diff and blame calls (including ranged blame after a 150 KiB preceding line).
    for (call, forbidden) in [
        ("c-diff-enc", &["PLANTED-", "QQQQQQQQ"][..]),
        ("c-read-enc", &["PLANTED-", "QQQQQQQQ"][..]),
        ("c-blame-capped", &["BRAVO", "SECOND_TOKEN_456"][..]),
        ("c-blame-range", &["BRAVO", "SECOND_TOKEN_456"][..]),
        ("c-blame-padded", &["BRAVO", "SECOND_TOKEN_456"][..]),
        ("c-jq-sec", &["xyzxyz"][..]),
    ] {
        let ev = run.by_call(call);
        let ev_text = ev["result"].as_str().unwrap();
        let prov = provider_tool_results
            .iter()
            .find(|item| item["call"].as_str() == Some(call))
            .unwrap();
        let prov_text = prov["output"].as_str().unwrap();
        for needle in forbidden {
            assert!(
                !ev_text.contains(needle),
                "event {call} leaked `{needle}`: {ev_text}"
            );
            assert!(
                !prov_text.contains(needle),
                "provider {call} leaked `{needle}`: {prov_text}"
            );
        }
    }

    assert!(
        run.by_call("c-diff-enc")["result"]
            .as_str()
            .unwrap()
            .contains("[REDACTED]")
    );
    assert_eq!(
        run.by_call("c-read-enc")["result"].as_str().unwrap(),
        "1: [REDACTED]"
    );
    assert!(
        run.by_call("c-blame-capped")["result"]
            .as_str()
            .unwrap()
            .contains("L1: [RE")
    );
    assert!(
        run.by_call("c-blame-range")["result"]
            .as_str()
            .unwrap()
            .contains("L1: [RE")
    );
    assert!(
        run.by_call("c-blame-padded")["result"]
            .as_str()
            .unwrap()
            .contains("L2: [RE")
    );
    assert!(
        run.by_call("c-blame-padded-unrel")["result"]
            .as_str()
            .unwrap()
            .contains("L2: BRAVO")
    );
    assert!(
        run.by_call("c-blame-unrel")["result"]
            .as_str()
            .unwrap()
            .contains("L1: BRAVO")
    );

    // Exact >u64 integer preserved across jq `.id`, `.id | tostring`, and `.id + 1`.
    assert_eq!(
        run.by_call("c-jq-id")["result"].as_str().unwrap(),
        "123456789012345678901234567890"
    );
    assert_eq!(
        run.by_call("c-jq-id-str")["result"].as_str().unwrap(),
        "\"123456789012345678901234567890\""
    );
    assert_eq!(
        run.by_call("c-jq-id-inc")["result"].as_str().unwrap(),
        "123456789012345678901234567891"
    );
    assert_eq!(
        run.by_call("c-jq-sec")["result"].as_str().unwrap(),
        "\"[REDACTED]\""
    );
}

#[test]
fn cli_blame_preserves_terminal_newline_semantics_across_bounds_and_padding() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);

    let eof_secret = "BRAVO77\n\nSECOND_TOKEN_456\n";
    let short_eof_secret = "BRAVO77\nE\n";
    let padded_with_nl = format!("{}\nBRAVO77\n\nSECOND_TOKEN_456\n", "X".repeat(150_000));
    let padded_without_nl = format!("{}\nBRAVO77\n\nSECOND_TOKEN_456", "X".repeat(150_000));

    let base = commit(&repo, &[("base.txt", Some("base\n"))], "base");
    let head = commit(
        &repo,
        &[
            ("eof_nl.txt", Some("BRAVO77\n\nSECOND_TOKEN_456\n")),
            ("eof_no_nl.txt", Some("BRAVO77\n\nSECOND_TOKEN_456")),
            ("padded_nl.txt", Some(&padded_with_nl)),
            ("padded_no_nl.txt", Some(&padded_without_nl)),
            ("short_nl.txt", Some("BRAVO77\nE\n")),
            ("short_no_nl.txt", Some("BRAVO77\nE")),
        ],
        "head",
    );

    let answer = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c-eof-nl-full", "tool": "git-blame", "arguments": r#"{"path":"eof_nl.txt"}"#},
                    {"id": "c-eof-nl-l1", "tool": "git-blame", "arguments": r#"{"path":"eof_nl.txt","start_line":1,"end_line":1}"#},
                    {"id": "c-padded-nl-l2", "tool": "git-blame", "arguments": r#"{"path":"padded_nl.txt","start_line":2,"end_line":2}"#},
                    {"id": "c-short-nl-full", "tool": "git-blame", "arguments": r#"{"path":"short_nl.txt"}"#},
                    {"id": "c-short-nl-l1", "tool": "git-blame", "arguments": r#"{"path":"short_nl.txt","start_line":1,"end_line":1}"#},
                    {"id": "c-eof-no-nl-l1", "tool": "git-blame", "arguments": r#"{"path":"eof_no_nl.txt","start_line":1,"end_line":1}"#},
                    {"id": "c-padded-no-nl-l2", "tool": "git-blame", "arguments": r#"{"path":"padded_no_nl.txt","start_line":2,"end_line":2}"#},
                    {"id": "c-short-no-nl-l1", "tool": "git-blame", "arguments": r#"{"path":"short_no_nl.txt","start_line":1,"end_line":1}"#}
                ]
            },
            {"text": answer}
        ]
    });

    let fixtures = fixtures_dir();
    for bound in [128u64, 42u64] {
        let op_config = root.join(format!("op-{bound}.yaml"));
        fs::write(
            &op_config,
            format!("version: 1\nsettings:\n  output-bounds:\n    git-blame: {bound}\n"),
        )
        .unwrap();

        let run = run_script(
            &root,
            &format!("blame-eof-{bound}"),
            &script,
            &[
                "--repo",
                repo.to_str().unwrap(),
                "--base",
                &base,
                "--head",
                &head,
                "--github-fixture",
                fixtures.to_str().unwrap(),
                "--operator-config",
                op_config.to_str().unwrap(),
            ],
            None,
            &[("GH_TOKEN", eof_secret), ("GITHUB_TOKEN", short_eof_secret)],
        );
        assert_eq!(
            run.code(),
            Some(0),
            "bound={bound} stderr: {}",
            run.stderr()
        );

        let provider_tool_results: Vec<&Value> = run
            .requests
            .iter()
            .filter_map(|req| req.get("tool_results").and_then(Value::as_array))
            .flatten()
            .collect();

        for call in [
            "c-eof-nl-full",
            "c-eof-nl-l1",
            "c-padded-nl-l2",
            "c-short-nl-full",
            "c-short-nl-l1",
        ] {
            let ev_text = run.by_call(call)["result"].as_str().unwrap();
            let prov_text = provider_tool_results
                .iter()
                .find(|item| item["call"].as_str() == Some(call))
                .expect("provider tool_results must record call")["output"]
                .as_str()
                .unwrap();
            assert!(
                !ev_text.contains("BRAVO"),
                "bound={bound} event {call} leaked BRAVO: {ev_text}"
            );
            assert!(
                !prov_text.contains("BRAVO"),
                "bound={bound} provider {call} leaked BRAVO: {prov_text}"
            );
            assert!(
                ev_text.contains("[RE"),
                "bound={bound} event {call} missing redaction marker: {ev_text}"
            );
        }

        // Without the required terminal newline, none of the three non-matching files is redacted.
        for call in ["c-eof-no-nl-l1", "c-padded-no-nl-l2", "c-short-no-nl-l1"] {
            let ev_text = run.by_call(call)["result"].as_str().unwrap();
            let prov_text = provider_tool_results
                .iter()
                .find(|item| item["call"].as_str() == Some(call))
                .expect("provider tool_results must record call")["output"]
                .as_str()
                .unwrap();
            assert!(
                ev_text.contains("BRAVO"),
                "bound={bound} event {call} should preserve non-matching text: {ev_text}"
            );
            assert!(
                prov_text.contains("BRAVO"),
                "bound={bound} provider {call} should preserve non-matching text: {prov_text}"
            );
        }
    }
}
