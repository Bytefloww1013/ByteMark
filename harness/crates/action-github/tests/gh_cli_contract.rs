use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use action_github::json::decode_json_stream;
use action_github::policy::{fetch_linked_issues, fetch_prior_reviews, set_commit_status};
use action_github::redact::{REDACTED, redact_text};
use action_github::types::{
    ActionEnv, ActionMessage, CommitStatus, CommitStatusResult, GhErrorKind, ReviewPayload,
};
use action_github::{CLOSING_ISSUES_QUERY, GhCli, GitHubAccess};
use serde_json::{Value, json};
use tempfile::TempDir;

const BOT: &str = "github-actions[bot]";
const TOKEN: &str = "tok-value-for-tests-1234567890";

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\"'\"'"))
}

fn write_executable(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
    assert!(
        child.wait().unwrap().success(),
        "failed to write {}",
        path.display()
    );
}

struct FakeGh {
    dir: TempDir,
    script: PathBuf,
    args: PathBuf,
    stdin: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
    status: PathBuf,
    env_dump: PathBuf,
}

impl FakeGh {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("gh");
        let args = dir.path().join("args");
        let stdin = dir.path().join("stdin");
        let stdout = dir.path().join("stdout");
        let stderr = dir.path().join("stderr");
        let status = dir.path().join("status");
        let env_dump = dir.path().join("env");
        fs::write(&args, "").unwrap();
        fs::write(&stdin, "").unwrap();
        fs::write(&stdout, "").unwrap();
        fs::write(&stderr, "").unwrap();
        fs::write(&status, "0").unwrap();
        fs::write(&env_dump, "").unwrap();
        let contents = format!(
            "#!/bin/sh\n\
             : > {args}\n\
             for a in \"$@\"; do printf '%s\\n' \"$a\" >> {args}; done\n\
             cat > {stdin}\n\
             env > {env}\n\
             cat {stdout} 2>/dev/null\n\
             cat {stderr} >&2 2>/dev/null\n\
             exit \"$(cat {status} 2>/dev/null || printf '0')\"\n",
            args = shell_quote(&args),
            stdin = shell_quote(&stdin),
            env = shell_quote(&env_dump),
            stdout = shell_quote(&stdout),
            stderr = shell_quote(&stderr),
            status = shell_quote(&status),
        );
        write_executable(&script, &contents);
        Self {
            dir,
            script,
            args,
            stdin,
            stdout,
            stderr,
            status,
            env_dump,
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn set_stdout(&self, bytes: impl AsRef<[u8]>) {
        fs::write(&self.stdout, bytes).unwrap();
    }

    fn set_stderr(&self, bytes: impl AsRef<[u8]>) {
        fs::write(&self.stderr, bytes).unwrap();
    }

    fn set_status(&self, code: i32) {
        fs::write(&self.status, code.to_string()).unwrap();
    }

    fn reset_capture(&self) {
        fs::write(&self.args, "").unwrap();
        fs::write(&self.stdin, "").unwrap();
        fs::write(&self.env_dump, "").unwrap();
    }

    fn args(&self) -> Vec<String> {
        fs::read_to_string(&self.args)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn stdin(&self) -> String {
        fs::read_to_string(&self.stdin).unwrap()
    }

    fn child_env(&self) -> String {
        fs::read_to_string(&self.env_dump).unwrap()
    }

    fn cli(&self, env: ActionEnv) -> GhCli {
        GhCli::new(env).with_program(self.script.to_string_lossy().to_string())
    }
}

fn path_env() -> ActionEnv {
    ActionEnv::from_pairs([(
        "PATH",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
    )])
}

fn state_line(merge_risk: i64, name: &str) -> String {
    let state = json!({
        "version": 1,
        "reviewed_sha": "aaaa",
        "workflow": "feature",
        "matched_workflows": ["feature"],
        "door": "two-way-door",
        "review_mode": "initial",
        "model": "opencode/test",
        "merge_risk": merge_risk,
        "max_severity": "low",
        "verdict": "comment",
        "blast_radius_proven": true,
        "open_findings": [],
    });
    format!("<!-- {name}-state: {state} -->")
}

#[test]
fn linked_issues_sends_exact_graphql_request_and_normalizes_nodes() {
    let fake = FakeGh::new();
    let long_body = format!("{}\r{}", "x".repeat(1499), "y".repeat(100));
    fake.set_stdout(
        json!({
            "data": {"repository": {"pullRequest": {"closingIssuesReferences": {"nodes": [
                {"number": 12, "title": "Fix", "body": long_body, "labels": {"nodes": [{"name": "bug"}, {"name": "triage"}]}},
                {"number": 13, "title": null, "body": null, "labels": {"nodes": []}}
            ]}}}}
        })
        .to_string(),
    );
    let cli = fake.cli(
        path_env()
            .with("GH_TOKEN", TOKEN)
            .with("GITHUB_TOKEN", "second"),
    );
    let issues = cli.linked_issues("o/r", 9).unwrap();

    assert_eq!(fake.args(), vec!["api", "graphql", "--input", "-"]);
    let stdin: Value = serde_json::from_str(&fake.stdin()).unwrap();
    assert_eq!(stdin["query"], CLOSING_ISSUES_QUERY);
    assert_eq!(
        stdin["variables"],
        json!({"owner": "o", "name": "r", "number": 9})
    );
    assert!(fake.child_env().contains(&format!("GH_TOKEN={TOKEN}")));

    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].number, Some(12));
    assert_eq!(issues[0].title, "Fix");
    assert_eq!(issues[0].labels, vec!["bug", "triage"]);
    assert_eq!(issues[0].body.chars().count(), 1500);
    assert!(!issues[0].body.contains('\r'));
    assert!(issues[0].body.ends_with('y'));
    assert_eq!(issues[1].number, Some(13));
    assert_eq!(issues[1].title, "");
    assert_eq!(issues[1].body, "");
    assert!(issues[1].labels.is_empty());
}

#[test]
fn token_precedence_injects_github_token_only_as_gh_token() {
    let fake = FakeGh::new();
    fake.set_stdout(r#"{"data":{"viewer":{"login":"bot"}}}"#);
    let cli = fake.cli(path_env().with("GITHUB_TOKEN", "from-github-token-value"));
    assert_eq!(cli.token_login().unwrap(), "bot");
    assert_eq!(fake.args(), vec!["api", "graphql", "--input", "-"]);
    let stdin: Value = serde_json::from_str(&fake.stdin()).unwrap();
    assert_eq!(stdin, json!({"query": "query { viewer { login } }"}));
    let env = fake.child_env();
    assert!(env.contains("GH_TOKEN=from-github-token-value"));
    assert!(env.contains("GITHUB_TOKEN=from-github-token-value"));
    assert!(
        !fake
            .args()
            .iter()
            .any(|arg| arg.contains("from-github-token-value"))
    );
    assert!(!fake.stdin().contains("from-github-token-value"));

    fake.reset_capture();
    let cli = fake.cli(
        path_env()
            .with("GH_TOKEN", "first-token-value")
            .with("GITHUB_TOKEN", "second-token-value"),
    );
    assert_eq!(cli.token_login().unwrap(), "bot");
    assert!(fake.child_env().contains("GH_TOKEN=first-token-value"));
    assert!(fake.child_env().contains("GITHUB_TOKEN=second-token-value"));
}

#[test]
fn prior_reviews_decodes_concatenated_pages_and_keeps_huge_bodies_out_of_argv_env() {
    let fake = FakeGh::new();
    let huge_body = "H".repeat(300_000);
    let pages = format!(
        "{}{}{}",
        json!([
            {"id": 1, "state": "COMMENTED", "body": huge_body, "commit_id": "c", "user": {"login": BOT, "type": "Bot"}},
            {"id": 2, "body": "authorless", "user": null}
        ]),
        json!([
            {"id": 3, "body": "untrusted", "user": {"login": "stranger", "type": "User"}, "author_association": "NONE"},
            {"id": 4, "body": "member", "user": {"login": "member", "type": "User"}, "author_association": "MEMBER"}
        ]),
        json!({"id": 5, "body": "single object page"}),
    )
    .replace("][", "] [");
    let pages = format!("{pages}{}", "null");
    fake.set_stdout(pages);
    let env = path_env().with("RUNNER_TEMP", fake.path().to_string_lossy().to_string());
    let cli = fake.cli(env);
    let reviews = cli.prior_reviews("o/r", 9).unwrap();

    assert_eq!(
        fake.args(),
        vec!["api", "--paginate", "repos/o/r/pulls/9/reviews"]
    );
    assert!(fake.stdin().is_empty());
    assert!(!fake.child_env().contains("HHHHHHHHHHHH"));
    assert!(!fake.args().iter().any(|arg| arg.contains("HHHHHHHHHHHH")));
    assert_eq!(
        reviews
            .iter()
            .filter_map(|review| review.id)
            .collect::<Vec<_>>(),
        vec![1, 2, 4, 5]
    );
    assert_eq!(reviews[0].body.len(), 300_000);
}

#[test]
fn prior_reviews_reports_malformed_json_and_empty_output() {
    let fake = FakeGh::new();
    let cli = fake.cli(path_env().with("RUNNER_TEMP", fake.path().to_string_lossy().to_string()));
    fake.set_stdout("[{\"id\":1}] {bad");
    let error = cli.prior_reviews("o/r", 9).unwrap_err();
    assert_eq!(error.kind, GhErrorKind::Parse);

    fake.set_stdout("");
    assert!(cli.prior_reviews("o/r", 9).unwrap().is_empty());
}

#[test]
fn pull_head_sha_reads_the_field_and_rejects_malformed_responses() {
    let fake = FakeGh::new();
    let cli = fake.cli(path_env());
    fake.set_stdout(r#"{"head":{"sha":"abc123"}}"#);
    assert_eq!(cli.pull_head_sha("o/r", 9).unwrap(), "abc123");
    assert_eq!(fake.args(), vec!["api", "repos/o/r/pulls/9"]);

    for raw in ["", "[]", r#"{"head":{"sha":""}}"#, r#"{"head":{"sha":5}}"#] {
        fake.set_stdout(raw);
        let error = cli.pull_head_sha("o/r", 9).unwrap_err();
        assert_eq!(error.kind, GhErrorKind::InvalidResponse);
        assert_eq!(error.detail, "GitHub's response has no head.sha");
    }
}

#[test]
fn list_own_reviews_validates_pages_and_keeps_own_state_reviews() {
    let fake = FakeGh::new();
    let cli = fake.cli(path_env());
    let body = format!("Old review\n\n{}", state_line(4, "bytemark"));
    let legacy = format!("Old review\n\n{}", state_line(5, "opencode-action"));
    let pages = format!(
        "{}{}",
        json!([
            {"id": 50, "state": "CHANGES_REQUESTED", "body": body, "user": {"login": BOT, "type": "Bot"}},
            {"id": 51, "state": "APPROVED", "body": body, "user": {"login": "other", "type": "User"}}
        ]),
        json!([
            {"id": 52, "state": "APPROVED", "body": legacy, "user": {"login": BOT, "type": "Bot"}},
            {"state": "APPROVED", "body": body, "user": {"login": BOT, "type": "Bot"}}
        ])
    )
    .replace("][", "] [");
    fake.set_stdout(pages);
    let own = cli.list_own_reviews("o/r", 9, BOT).unwrap();
    assert_eq!(
        fake.args(),
        vec![
            "api",
            "--paginate",
            "repos/o/r/pulls/9/reviews?per_page=100"
        ]
    );
    assert_eq!(
        own.iter()
            .map(|review| (review.id, review.state.as_str()))
            .collect::<Vec<_>>(),
        vec![(50, "CHANGES_REQUESTED"), (52, "APPROVED")]
    );

    for raw in ["", "null", "{}", "[null]"] {
        fake.set_stdout(raw);
        let error = cli.list_own_reviews("o/r", 9, BOT).unwrap_err();
        assert_eq!(error.kind, GhErrorKind::InvalidResponse);
        assert_eq!(error.detail, "GitHub's response is not a list of reviews");
    }
}

#[test]
fn post_review_sends_payload_on_stdin_and_parses_responses() {
    let fake = FakeGh::new();
    let huge_body = format!("BODYSTART{}BODYEND", "z".repeat(300_000));
    let payload = ReviewPayload {
        commit_id: "c".repeat(40),
        event: "REQUEST_CHANGES".to_string(),
        body: huge_body,
        comments: vec![json!({"path": "src/lib.rs", "line": 3, "body": "fix"})],
    };
    fake.set_stdout(
        json!({
            "id": 100,
            "html_url": "https://github.com/o/r/pull/9#pullrequestreview-100",
            "user": {"login": BOT, "type": "Bot"}
        })
        .to_string(),
    );
    let cli = fake.cli(path_env().with("GH_TOKEN", TOKEN));
    let posted = cli.post_review("o/r", 9, &payload).unwrap();
    assert_eq!(
        fake.args(),
        vec![
            "api",
            "--method",
            "POST",
            "repos/o/r/pulls/9/reviews",
            "--input",
            "-"
        ]
    );
    let stdin: Value = serde_json::from_str(&fake.stdin()).unwrap();
    assert_eq!(stdin["commit_id"], "c".repeat(40));
    assert_eq!(stdin["event"], "REQUEST_CHANGES");
    assert_eq!(stdin["body"], payload.body);
    assert_eq!(stdin["comments"][0]["body"], "fix");
    assert!(!fake.args().iter().any(|arg| arg.contains("BODYSTART")));
    assert!(!fake.child_env().contains("BODYSTART"));
    assert_eq!(posted.id, Some(100));
    assert_eq!(
        posted.html_url.as_deref(),
        Some("https://github.com/o/r/pull/9#pullrequestreview-100")
    );
    assert_eq!(posted.author_login.as_deref(), Some(BOT));
    assert!(posted.parse_error.is_none());

    fake.set_stdout("");
    let posted = cli.post_review("o/r", 9, &payload).unwrap();
    assert_eq!(posted.raw_response, "");
    assert!(posted.id.is_none() && posted.parse_error.is_none());

    fake.set_stdout("not-json");
    let posted = cli.post_review("o/r", 9, &payload).unwrap();
    assert!(posted.parse_error.is_some());
    assert!(posted.id.is_none());

    for raw in ["[]", "null"] {
        fake.set_stdout(raw);
        let posted = cli.post_review("o/r", 9, &payload).unwrap();
        assert!(posted.parse_error.is_none());
        assert!(posted.id.is_none() && posted.html_url.is_none());
    }
}

#[test]
fn post_review_nonzero_redacts_stderr_before_the_160_char_cut() {
    let fake = FakeGh::new();
    fake.set_status(1);
    let leak = format!("{} {TOKEN} (HTTP 403)\nsecond stderr line", "x".repeat(140));
    fake.set_stderr(leak);
    let cli = fake.cli(path_env().with("GH_TOKEN", TOKEN));
    let payload = ReviewPayload {
        commit_id: "c".repeat(40),
        event: "COMMENT".to_string(),
        body: "hi".to_string(),
        comments: Vec::new(),
    };
    let error = cli.post_review("o/r", 9, &payload).unwrap_err();
    assert_eq!(error.kind, GhErrorKind::NonZero);
    assert_eq!(error.exit_code, Some(1));
    assert!(error.detail.contains(REDACTED));
    assert!(error.detail.contains("HTTP 403"));
    assert!(!error.detail.contains(TOKEN));
    assert!(!error.detail.contains("second stderr line"));
    let cut = error.detail.strip_prefix(": ").unwrap();
    assert!(cut.chars().count() <= 160);
    assert!(format!("{error}").starts_with("gh exited with code 1:"));
}

#[test]
fn token_shapes_in_stderr_are_redacted_without_env_secrets() {
    let fake = FakeGh::new();
    fake.set_status(1);
    let shaped = format!("ghp_{}", "Zq7".repeat(9));
    fake.set_stderr(format!("auth failed for {shaped}"));
    let cli = fake.cli(path_env().with("GH_TOKEN", "different-secret-value"));
    let error = cli.pull_head_sha("o/r", 9).unwrap_err();
    assert!(error.detail.contains(REDACTED));
    assert!(!error.detail.contains(&shaped));
    assert_eq!(
        redact_text(&format!("config: {shaped} done"), &path_env()),
        "config: *** done"
    );
}

#[test]
fn spawn_failure_is_a_spawn_error() {
    let cli = GhCli::new(path_env()).with_program("/nonexistent/gh-binary-for-action-github-tests");
    let error = cli.pull_head_sha("o/r", 9).unwrap_err();
    assert_eq!(error.kind, GhErrorKind::Spawn);
    assert!(format!("{error}").starts_with("could not run gh: "));
    assert!(!error.detail.is_empty());
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    write_executable(&path, body);
    path
}

#[test]
fn dismiss_review_puts_dismissal_payload_and_falls_back_to_dismissed_state() {
    let fake = FakeGh::new();
    fake.set_stdout("{}");
    let cli = fake.cli(path_env().with("GH_TOKEN", TOKEN));
    cli.dismiss_review("o/r", 9, 50, "replaced").unwrap();
    assert_eq!(
        fake.args(),
        vec![
            "api",
            "--method",
            "PUT",
            "repos/o/r/pulls/9/reviews/50/dismissals",
            "--input",
            "-"
        ]
    );
    let stdin: Value = serde_json::from_str(&fake.stdin()).unwrap();
    assert_eq!(stdin, json!({"message": "replaced", "event": "DISMISS"}));

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    fs::write(&log, "").unwrap();
    let script = write_script(
        dir.path(),
        "gh",
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> {log}\n\
             case \"$*\" in\n\
               *dismissals*) echo 'gh: Resource not accessible by integration (HTTP 403)' >&2; exit 1;;\n\
             esac\n\
             printf '%s' '{{\"state\":\"DISMISSED\"}}'\n",
            log = shell_quote(&log)
        ),
    );
    let cli = GhCli::new(path_env()).with_program(script.to_string_lossy().to_string());
    cli.dismiss_review("o/r", 9, 50, "replaced").unwrap();
    let calls = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("--method PUT repos/o/r/pulls/9/reviews/50/dismissals --input -"));
    assert_eq!(lines[1], "api repos/o/r/pulls/9/reviews/50");

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    fs::write(&log, "").unwrap();
    let script = write_script(
        dir.path(),
        "gh",
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> {log}\n\
             case \"$*\" in\n\
               *dismissals*) echo 'gh: Resource not accessible by integration (HTTP 403)' >&2; exit 1;;\n\
             esac\n\
             printf '%s' '{{\"state\":\"CHANGES_REQUESTED\"}}'\n",
            log = shell_quote(&log)
        ),
    );
    let cli = GhCli::new(path_env()).with_program(script.to_string_lossy().to_string());
    let error = cli.dismiss_review("o/r", 9, 50, "replaced").unwrap_err();
    assert_eq!(error.kind, GhErrorKind::Dismissal);
    assert!(error.detail.contains("gh exited with code 1"));
    assert!(error.detail.contains("Resource not accessible"));
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 2);
}

#[test]
fn set_commit_status_posts_truncated_payload_and_handles_dry_run_and_missing_config() {
    let fake = FakeGh::new();
    let cli = fake.cli(
        path_env()
            .with("GH_TOKEN", TOKEN)
            .with("GITHUB_REPOSITORY", "o/r")
            .with("PR_HEAD_SHA", "abc123"),
    );
    let status = CommitStatus::new("pending", "x".repeat(200), "bytemark/review")
        .with_target_url("https://example.com/r");
    let result = cli.set_commit_status(&status).unwrap();
    assert_eq!(
        result,
        CommitStatusResult {
            recorded: true,
            dry_run: false,
            dry_run_message: None
        }
    );
    assert_eq!(
        fake.args(),
        vec![
            "api",
            "--method",
            "POST",
            "repos/o/r/statuses/abc123",
            "--input",
            "-"
        ]
    );
    let stdin: Value = serde_json::from_str(&fake.stdin()).unwrap();
    assert_eq!(stdin["state"], "pending");
    assert_eq!(stdin["context"], "bytemark/review");
    assert_eq!(stdin["target_url"], "https://example.com/r");
    assert_eq!(stdin["description"].as_str().unwrap().chars().count(), 140);
    assert!(!fake.stdin().contains(TOKEN));

    fake.reset_capture();
    let dry = fake.cli(path_env().with("OA_DRY_RUN", "true"));
    let mut messages = Vec::new();
    let ok = set_commit_status(
        &dry,
        &CommitStatus::new("success", "ok", "ctx")
            .with_sha("111")
            .with_repo("o/r"),
        &mut messages,
    );
    assert!(ok);
    assert!(fake.args().is_empty());
    assert_eq!(
        messages,
        vec![ActionMessage::plain(
            "[dry-run] status success (ctx) on o/r@111: ok"
        )]
    );

    let missing = fake.cli(path_env());
    let mut messages = Vec::new();
    let ok = set_commit_status(
        &missing,
        &CommitStatus::new("success", "ok", "ctx")
            .with_sha("111")
            .with_repo("o/r"),
        &mut messages,
    );
    assert!(!ok);
    assert!(messages.is_empty());
    assert!(fake.args().is_empty());
}

#[test]
fn route_and_status_warnings_redact_stderr_before_truncating() {
    let fake = FakeGh::new();
    let leak = format!("{} {TOKEN} (HTTP 403)\nsecond line", "x".repeat(140));
    fake.set_status(1);
    fake.set_stderr(&leak);
    let env = path_env()
        .with("GH_TOKEN", TOKEN)
        .with("GITHUB_REPOSITORY", "o/r")
        .with("PR_HEAD_SHA", "abc123")
        .with("RUNNER_TEMP", fake.path().to_string_lossy().to_string());
    let cli = fake.cli(env);

    let mut messages = Vec::new();
    let ok = set_commit_status(
        &cli,
        &CommitStatus::new("success", "ok", "bytemark/review"),
        &mut messages,
    );
    assert!(!ok);
    assert_eq!(messages.len(), 1);
    let rendered = messages[0].render();
    assert!(rendered.contains("***"));
    assert!(rendered.contains("HTTP 403"));
    assert!(rendered.contains("statuses: write"));
    assert!(!rendered.contains(TOKEN));
    assert!(!rendered.contains("second line"));

    let mut messages = Vec::new();
    let issues = fetch_linked_issues(&cli, "o/r", 9, &mut messages);
    assert!(issues.is_empty());
    let rendered = messages[0].render();
    assert!(rendered.contains("Could not query closingIssuesReferences for o/r#9"));
    assert!(rendered.contains("***"));
    assert!(!rendered.contains(TOKEN));
    assert!(!rendered.contains("second line"));

    let mut messages = Vec::new();
    let reviews = fetch_prior_reviews(&cli, "o/r", 9, &mut messages);
    assert!(reviews.is_empty());
    let rendered = messages[0].render();
    assert!(rendered.contains("Could not fetch prior PR reviews for o/r#9"));
    assert!(rendered.contains("***"));
    assert!(!rendered.contains(TOKEN));
    assert!(!rendered.contains("second line"));
}

#[test]
fn concatenated_json_decodes_back_to_back_values() {
    let values = decode_json_stream("[1][2]\n{\"a\":3}").unwrap();
    assert_eq!(values, vec![json!([1]), json!([2]), json!({"a": 3})]);
}
