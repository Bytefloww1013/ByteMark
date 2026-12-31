//! Runs the real `bytemark-review` binary on a repository: repo config from the base commit
//! (FF-0003-5) and a git service that runs no repository code (FF-0003-6).

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git_fixture::{Fixture, plain_git};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

const ANSWER: &str =
    "## Summary\nFine.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";
const HEAD_MODE: &str = "version: 1\nrepo-config-source: head\n";

struct Run {
    out: PathBuf,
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

    fn run_started(&self) -> &Value {
        let first = &self.events[0];
        assert_eq!(first["event"], "run_started", "{first}");
        first
    }

    /// Asserts that the merged config shows `line` set by the repo layer.
    fn assert_repo_value(&self, line: &str) {
        let stderr = self.stderr();
        let want = format!("  {line}  # review.yaml (repo layer)");
        assert!(
            stderr.lines().any(|l| l == want),
            "no `{want}` in:\n{stderr}"
        );
    }
}

/// Runs a review of `fixture` with `args` and an optional operator file. Each run gets its own
/// output directory and event file under `name`.
fn review(
    fixture: &Fixture,
    name: &str,
    operator: Option<&str>,
    args: &[&str],
    env: &[(&str, &OsString)],
) -> Run {
    review_in(fixture, name, operator, args, env, None)
}

/// [`review`], with the binary started in `cwd` when one is given.
fn review_in(
    fixture: &Fixture,
    name: &str,
    operator: Option<&str>,
    args: &[&str],
    env: &[(&str, &OsString)],
    cwd: Option<&Path>,
) -> Run {
    let dir = fixture.root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let answer = dir.join("answer.md");
    fs::write(&answer, ANSWER).unwrap();
    let out = dir.join("out");
    let events = dir.join("events.jsonl");
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--fake-events")
        .arg(&events)
        .arg("--repo")
        .arg(&fixture.repo)
        .args(["--repo-config", "review.yaml"])
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)));
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    if let Some(text) = operator {
        let file = dir.join("operator.yaml");
        fs::write(&file, text).unwrap();
        cmd.arg("--operator-config").arg(file);
    }
    let output = cmd.output().unwrap();
    let events = fs::read_to_string(&events)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    Run {
        out,
        output,
        events,
    }
}

const TRUSTED: [&str; 4] = ["--pr-author", "trusted", "--pr-from", "same-repo"];

#[test]
fn ff_0003_5_the_binary_reviews_under_the_base_config() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    let commits = ["--base", "main", "--head", fixture.head.as_str()];
    let short = |sha: &str| sha[..12].to_string();

    // By default every base copy applies, even for a trusted same-repo author.
    for (name, pr) in [("default", &[][..]), ("default-trusted", &TRUSTED[..])] {
        let run = review(&fixture, name, None, &[&commits[..], pr].concat(), &[]);
        assert_eq!(run.code(), Some(0), "{name}: {}", run.stderr());
        run.assert_repo_value("models.retry.resends-per-request: 1");
        assert!(!run.stderr().contains("plugins.tools.disable"), "{name}");
        let started = run.run_started();
        assert_eq!(started["base_sha"], fixture.base.as_str(), "{started}");
        assert_eq!(started["head_sha"], fixture.head.as_str(), "{started}");
        assert_eq!(started["config_source"], "base", "{started}");
        let line = format!(
            "bytemark-review: repo config `review.yaml` comes from the base commit {}",
            fixture.base
        );
        assert!(run.stderr().contains(&line), "{}", run.stderr());
    }

    // Under `head` with a trusted same-repo author, only the config file comes from the head,
    // and the warning lists the keys that differ.
    let run = review(
        &fixture,
        "head",
        Some(HEAD_MODE),
        &[&commits[..], &TRUSTED].concat(),
        &[],
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    run.assert_repo_value("models.retry.resends-per-request: 0");
    #[cfg(feature = "shell")]
    run.assert_repo_value("plugins.tools.disable: shell");
    assert_eq!(run.run_started()["config_source"], "head");
    assert_eq!(run.run_started()["head_sha"], fixture.head.as_str());
    let warning = format!(
        "bytemark-review: warning: repo config comes from the PR head commit {} because the operator set `repo-config-source: head`; the keys that differ from the base commit {}: models.retry.resends-per-request, plugins.tools.disable",
        short(&fixture.head),
        short(&fixture.base)
    );
    assert!(
        run.stderr().lines().any(|l| l == warning),
        "{}",
        run.stderr()
    );

    // For a fork or an untrusted author under `head`, the base config applies.
    for (name, pr, reason) in [
        (
            "fork",
            ["--pr-author", "trusted", "--pr-from", "fork"],
            "the pull request is from a fork",
        ),
        (
            "untrusted",
            ["--pr-author", "untrusted", "--pr-from", "same-repo"],
            "the author is not trusted",
        ),
    ] {
        let run = review(
            &fixture,
            name,
            Some(HEAD_MODE),
            &[&commits[..], &pr].concat(),
            &[],
        );
        assert_eq!(run.code(), Some(0), "{name}: {}", run.stderr());
        run.assert_repo_value("models.retry.resends-per-request: 1");
        assert!(!run.stderr().contains("plugins.tools.disable"), "{name}");
        assert_eq!(run.run_started()["config_source"], "base", "{name}");
        assert!(run.stderr().contains(reason), "{name}: {}", run.stderr());
    }

    // A PR head config that names a process plugin fails with the key and the file, and no
    // plugin activates: the run stops before the host loads one, and writes nothing.
    let commits = ["--base", "main", "--head", "topic"];
    let run = review(
        &fixture,
        "invalid",
        Some(HEAD_MODE),
        &[&commits[..], &TRUSTED].concat(),
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(2), "{stderr}");
    let copy = format!(
        "(in the PR head commit {}'s copy, which `repo-config-source: head` selects)",
        short(&fixture.invalid)
    );
    for part in [
        "review.yaml:2:",
        " (repo layer): plugins.load[0].process: `process` names a process plugin",
        &copy,
    ] {
        assert!(stderr.contains(part), "`{part}` not in:\n{stderr}");
    }
    assert!(run.events.is_empty(), "{:?}", run.events);
    // The event recorder creates the output directory; the review writes nothing into it.
    assert!(
        !run.out.join("result.json").exists(),
        "the run wrote a result"
    );

    // FF-0003-5 profile and prompt extension (66.R12, 66.D10): a PR-head edit to a repo profile
    // or prompt file does not apply under either `base` (default) or `repo-config-source: head`.
    let prof_dir = tempfile::tempdir().unwrap();
    let prof_root = fs::canonicalize(prof_dir.path()).unwrap();
    let prof_repo = prof_root.join("prof-repo");
    git_fixture::init(&prof_repo);
    let base_sha = git_fixture::commit(
        &prof_repo,
        &[
            (
                "review.yaml",
                Some(
                    "version: 1\nmodels: {retry: {resends-per-request: 1}}\nplugins:\n  load:\n    - profile: profiles/custom.json\n",
                ),
            ),
            (
                "profiles/custom.json",
                Some(
                    r#"{"api": 1, "name": "default", "prompt": "prompts/reviewer.md", "focus": "BASE-PROFILE-FOCUS", "skills": ["correctness-review"]}"#,
                ),
            ),
            (
                "prompts/reviewer.md",
                Some("---\napi: 1\n---\nBASE-PROMPT-INSTRUCTIONS\n"),
            ),
        ],
        "base profile and prompt",
    );
    let head_sha = git_fixture::commit(
        &prof_repo,
        &[
            (
                "review.yaml",
                Some(
                    "version: 1\nmodels: {retry: {resends-per-request: 0}}\nplugins:\n  load:\n    - profile: profiles/custom.json\n",
                ),
            ),
            (
                "profiles/custom.json",
                Some(
                    r#"{"api": 1, "name": "default", "prompt": "prompts/reviewer.md", "focus": "HEAD-PROFILE-FOCUS", "skills": ["correctness-review"]}"#,
                ),
            ),
            (
                "prompts/reviewer.md",
                Some("---\napi: 1\n---\nHEAD-PROMPT-INSTRUCTIONS\n"),
            ),
        ],
        "head edits profile and prompt",
    );
    let head_only_sha = git_fixture::commit(
        &prof_repo,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - profile: profiles/head-only.json\n"),
            ),
            (
                "profiles/head-only.json",
                Some(r#"{"api": 1, "name": "default", "focus": "HEAD-ONLY-PROFILE"}"#),
            ),
        ],
        "head-only profile",
    );

    let bundle_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();
    let route_file = prof_root.join("route.json");
    fs::write(
        &route_file,
        r#"{"skip":false,"primary_workflow":"default","door":"two-way-door","model_tier":"default"}"#,
    )
    .unwrap();
    let answer_file = prof_root.join("answer.md");
    fs::write(&answer_file, ANSWER).unwrap();
    let head_op_file = prof_root.join("head-op.yaml");
    fs::write(&head_op_file, HEAD_MODE).unwrap();

    for (label, op_file, expected_resends) in [
        ("profile-base", None, "models.retry.resends-per-request: 1"),
        (
            "profile-head",
            Some(&head_op_file),
            "models.retry.resends-per-request: 0",
        ),
    ] {
        let case_dir = prof_root.join(label);
        fs::create_dir_all(&case_dir).unwrap();
        let reqs_file = case_dir.join("requests.jsonl");
        let mut cmd = Command::new(BIN);
        cmd.arg("--out-dir")
            .arg(case_dir.join("out"))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer_file)
            .arg("--fake-requests")
            .arg(&reqs_file)
            .arg("--route")
            .arg(&route_file)
            .arg("--bundle-dir")
            .arg(&bundle_dir)
            .arg("--repo")
            .arg(&prof_repo)
            .args([
                "--base",
                &base_sha,
                "--head",
                &head_sha,
                "--repo-config",
                "review.yaml",
            ])
            .args(TRUSTED);
        if let Some(op) = op_file {
            cmd.arg("--operator-config").arg(op);
        }
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{label}: {stderr}");
        assert!(stderr.contains(expected_resends), "{label}: {stderr}");

        let reqs: Vec<Value> = fs::read_to_string(&reqs_file)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(reqs.len(), 1, "{label}");
        let sys = reqs[0]["system_prompt"].as_str().unwrap();
        let prompt = reqs[0]["prompt"].as_str().unwrap();
        assert!(sys.contains("BASE-PROMPT-INSTRUCTIONS"), "{label}: {sys}");
        assert!(!sys.contains("HEAD-PROMPT-INSTRUCTIONS"), "{label}: {sys}");
        assert!(prompt.contains("BASE-PROFILE-FOCUS"), "{label}: {prompt}");
        assert!(!prompt.contains("HEAD-PROFILE-FOCUS"), "{label}: {prompt}");
    }

    // Under `repo-config-source: head`, referencing a profile file that exists only in the PR head
    // fails with exit 2 and writes no result.
    let head_only_out = prof_root.join("head-only-out");
    let out = Command::new(BIN)
        .arg("--out-dir")
        .arg(&head_only_out)
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .arg("--operator-config")
        .arg(&head_op_file)
        .arg("--route")
        .arg(&route_file)
        .arg("--bundle-dir")
        .arg(&bundle_dir)
        .arg("--repo")
        .arg(&prof_repo)
        .args([
            "--base",
            &base_sha,
            "--head",
            &head_only_sha,
            "--repo-config",
            "review.yaml",
        ])
        .args(TRUSTED)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("was not found in the base commit"),
        "{stderr}"
    );
    assert!(!head_only_out.join("result.json").exists());

    // FF-0003-5 bundle-dir overlap extension: when `--bundle-dir` resolves inside the reviewed
    // `--repo` checkout, PR-head and working-tree edits to bundled reviewers do not apply; the
    // pinned base commit supplies the bundle.
    let self_bundle_repo = prof_root.join("self-bundle-repo");
    git_fixture::init(&self_bundle_repo);
    let self_base = git_fixture::commit(
        &self_bundle_repo,
        &[
            (
                "workflows/default.json",
                Some(
                    r#"{"api": 1, "name": "default", "agent": "general-reviewer", "model_tier": "default", "skills": ["correctness-review"]}"#,
                ),
            ),
            (
                "agents/general-reviewer.md",
                Some("---\napi: 1\n---\nBASE-BUNDLE-REVIEWER\n"),
            ),
            (
                "skills/correctness-review/SKILL.md",
                Some("---\napi: 1\nname: correctness-review\n---\nCorrectness.\n"),
            ),
            (
                "skills/merge-risk/SKILL.md",
                Some("---\napi: 1\nname: merge-risk\n---\nMerge risk.\n"),
            ),
        ],
        "base bundle",
    );
    let self_head = git_fixture::commit(
        &self_bundle_repo,
        &[(
            "agents/general-reviewer.md",
            Some("---\napi: 1\n---\nHEAD-BUNDLE-MARKER\n"),
        )],
        "head edits bundled reviewer",
    );
    let self_reqs = prof_root.join("self-bundle-requests.jsonl");
    let out = Command::new(BIN)
        .arg("--out-dir")
        .arg(prof_root.join("self-bundle-out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .arg("--fake-requests")
        .arg(&self_reqs)
        .arg("--route")
        .arg(&route_file)
        .arg("--bundle-dir")
        .arg(&self_bundle_repo)
        .arg("--repo")
        .arg(&self_bundle_repo)
        .args(["--base", &self_base, "--head", &self_head])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "self-bundle: {stderr}");
    let reqs: Vec<Value> = fs::read_to_string(&self_reqs)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(reqs.len(), 1);
    let sys = reqs[0]["system_prompt"].as_str().unwrap();
    assert!(sys.contains("BASE-BUNDLE-REVIEWER"), "{sys}");
    assert!(!sys.contains("HEAD-BUNDLE-MARKER"), "{sys}");

    // Nested checkout-relative `--bundle-dir`: deleting the directory in head or replacing it
    // with a symlink to an external alternate bundle still loads the pinned base copy, and
    // ambiguous `..` paths inside the checkout are refused cleanly.
    let nested_repo = prof_root.join("nested-bundle-repo");
    git_fixture::init(&nested_repo);
    let nested_base = git_fixture::commit(
        &nested_repo,
        &[
            (
                "bundle/workflows/default.json",
                Some(
                    r#"{"api": 1, "name": "default", "agent": "general-reviewer", "model_tier": "default", "skills": ["correctness-review"]}"#,
                ),
            ),
            (
                "bundle/agents/general-reviewer.md",
                Some("---\napi: 1\n---\nNESTED-BASE-REVIEWER\n"),
            ),
            (
                "bundle/skills/correctness-review/SKILL.md",
                Some("---\napi: 1\nname: correctness-review\n---\nCorrectness.\n"),
            ),
            (
                "bundle/skills/merge-risk/SKILL.md",
                Some("---\napi: 1\nname: merge-risk\n---\nMerge risk.\n"),
            ),
        ],
        "nested base bundle",
    );
    let nested_deleted_head = git_fixture::commit(
        &nested_repo,
        &[
            ("bundle/workflows/default.json", None),
            ("bundle/agents/general-reviewer.md", None),
            ("bundle/skills/correctness-review/SKILL.md", None),
            ("bundle/skills/merge-risk/SKILL.md", None),
            ("README.md", Some("deleted bundle in head\n")),
        ],
        "delete nested bundle in head",
    );
    let nested_bundle_path = nested_repo.join("bundle");
    if nested_bundle_path.exists() {
        fs::remove_dir_all(&nested_bundle_path).unwrap();
    }
    assert!(!nested_bundle_path.exists());
    let del_reqs = prof_root.join("nested-deleted-requests.jsonl");
    let out = Command::new(BIN)
        .arg("--out-dir")
        .arg(prof_root.join("nested-deleted-out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .arg("--fake-requests")
        .arg(&del_reqs)
        .arg("--route")
        .arg(&route_file)
        .arg("--bundle-dir")
        .arg(&nested_bundle_path)
        .arg("--repo")
        .arg(&nested_repo)
        .args(["--base", &nested_base, "--head", &nested_deleted_head])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "nested-deleted: {stderr}");
    let reqs: Vec<Value> = fs::read_to_string(&del_reqs)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(reqs.len(), 1);
    assert!(
        reqs[0]["system_prompt"]
            .as_str()
            .unwrap()
            .contains("NESTED-BASE-REVIEWER")
    );

    #[cfg(unix)]
    {
        let alt_bundle = prof_root.join("alternate-bundle");
        fs::create_dir_all(alt_bundle.join("workflows")).unwrap();
        fs::create_dir_all(alt_bundle.join("agents")).unwrap();
        fs::create_dir_all(alt_bundle.join("skills/correctness-review")).unwrap();
        fs::create_dir_all(alt_bundle.join("skills/merge-risk")).unwrap();
        fs::write(
            alt_bundle.join("workflows/default.json"),
            r#"{"api": 1, "name": "default", "agent": "general-reviewer", "model_tier": "default", "skills": ["correctness-review"]}"#,
        )
        .unwrap();
        fs::write(
            alt_bundle.join("agents/general-reviewer.md"),
            "---\napi: 1\n---\nALTERNATE-EXTERNAL-REVIEWER\n",
        )
        .unwrap();
        fs::write(
            alt_bundle.join("skills/correctness-review/SKILL.md"),
            "---\napi: 1\nname: correctness-review\n---\nCorrectness.\n",
        )
        .unwrap();
        fs::write(
            alt_bundle.join("skills/merge-risk/SKILL.md"),
            "---\napi: 1\nname: merge-risk\n---\nMerge risk.\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&alt_bundle, &nested_bundle_path).unwrap();

        let sym_reqs = prof_root.join("nested-symlink-requests.jsonl");
        let out = Command::new(BIN)
            .arg("--out-dir")
            .arg(prof_root.join("nested-symlink-out"))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer_file)
            .arg("--fake-requests")
            .arg(&sym_reqs)
            .arg("--route")
            .arg(&route_file)
            .arg("--bundle-dir")
            .arg(&nested_bundle_path)
            .arg("--repo")
            .arg(&nested_repo)
            .args(["--base", &nested_base, "--head", &nested_deleted_head])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "nested-symlink: {stderr}");
        let reqs: Vec<Value> = fs::read_to_string(&sym_reqs)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let sys = reqs[0]["system_prompt"].as_str().unwrap();
        assert!(sys.contains("NESTED-BASE-REVIEWER"), "{sys}");
        assert!(!sys.contains("ALTERNATE-EXTERNAL-REVIEWER"), "{sys}");

        // Ambiguous `..` traversal out of the checkout is refused instead of falling through.
        let out = Command::new(BIN)
            .arg("--out-dir")
            .arg(prof_root.join("nested-dotdot-out"))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer_file)
            .arg("--route")
            .arg(&route_file)
            .arg("--bundle-dir")
            .arg(nested_repo.join("bundle/../alternate-bundle"))
            .arg("--repo")
            .arg(&nested_repo)
            .args(["--base", &nested_base, "--head", &nested_deleted_head])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));

        // An external symlink alias pointing at `repo/bundle` stays bound to the pinned base
        // commit even when head replaced `repo/bundle` with a symlink to `alternate-bundle`.
        let external_alias = prof_root.join("external-bundle-alias");
        std::os::unix::fs::symlink(&nested_bundle_path, &external_alias).unwrap();
        let alias_reqs = prof_root.join("external-alias-requests.jsonl");
        let out = Command::new(BIN)
            .arg("--out-dir")
            .arg(prof_root.join("external-alias-out"))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer_file)
            .arg("--fake-requests")
            .arg(&alias_reqs)
            .arg("--route")
            .arg(&route_file)
            .arg("--bundle-dir")
            .arg(&external_alias)
            .arg("--repo")
            .arg(&nested_repo)
            .args(["--base", &nested_base, "--head", &nested_deleted_head])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "external-alias: {stderr}");
        let reqs: Vec<Value> = fs::read_to_string(&alias_reqs)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let sys = reqs[0]["system_prompt"].as_str().unwrap();
        assert!(sys.contains("NESTED-BASE-REVIEWER"), "{sys}");
        assert!(!sys.contains("ALTERNATE-EXTERNAL-REVIEWER"), "{sys}");
    }

    // A bundle path that is an ancestor of the checkout is refused.
    let out = Command::new(BIN)
        .arg("--out-dir")
        .arg(prof_root.join("ancestor-bundle-out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer_file)
        .arg("--route")
        .arg(&route_file)
        .arg("--bundle-dir")
        .arg(&prof_root)
        .arg("--repo")
        .arg(&self_bundle_repo)
        .args(["--base", &self_base, "--head", &self_head])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "ancestor-bundle: {stderr}");
    assert!(
        stderr.contains("must not be an ancestor of the reviewed repository"),
        "{stderr}"
    );

    // A bundle path behind a symlink chain past the 40-hop limit is refused.
    #[cfg(unix)]
    {
        let mut target = self_bundle_repo.clone();
        for index in 0..=40 {
            let link = prof_root.join(format!("bundle-hop-{index}"));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            target = link;
        }
        let out = Command::new(BIN)
            .arg("--out-dir")
            .arg(prof_root.join("hop-bundle-out"))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer_file)
            .arg("--route")
            .arg(&route_file)
            .arg("--bundle-dir")
            .arg(&target)
            .arg("--repo")
            .arg(&self_bundle_repo)
            .args(["--base", &self_base, "--head", &self_head])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "hop-bundle: {stderr}");
        assert!(stderr.contains("exceeded symlink hop limit"), "{stderr}");
    }

    // Symlink escaping a separate `--bundle-dir` fails cleanly with exit 2.
    #[cfg(unix)]
    {
        let sep_bundle = prof_root.join("sep-bundle");
        fs::create_dir_all(sep_bundle.join("workflows")).unwrap();
        fs::create_dir_all(sep_bundle.join("agents")).unwrap();
        fs::create_dir_all(sep_bundle.join("skills/merge-risk")).unwrap();
        fs::write(
            sep_bundle.join("workflows/default.json"),
            r#"{"api": 1, "name": "default", "agent": "general-reviewer", "model_tier": "default", "skills": []}"#,
        )
        .unwrap();
        fs::write(
            sep_bundle.join("skills/merge-risk/SKILL.md"),
            "---\napi: 1\nname: merge-risk\n---\nMerge risk.\n",
        )
        .unwrap();
        let outside = prof_root.join("outside-reviewer.md");
        fs::write(&outside, "---\napi: 1\n---\nOUTSIDE-MARKER\n").unwrap();
        std::os::unix::fs::symlink(&outside, sep_bundle.join("agents/general-reviewer.md"))
            .unwrap();
        let out = Command::new(BIN)
            .arg("--out-dir")
            .arg(prof_root.join("symlink-bundle-out"))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer_file)
            .arg("--route")
            .arg(&route_file)
            .arg("--bundle-dir")
            .arg(&sep_bundle)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains("symlink"), "{stderr}");
    }

    // FF-0003-5 declarative rules extension (#66 PR 2): PR-head edits to a repo rules file do not
    // apply under either `base` or `repo-config-source: head`, while trusted same-repo head config
    // may select another existing base rules file or clear `plugins.load: []` and rejects
    // head-only rules files.
    let rules_repo = prof_root.join("rules-repo");
    git_fixture::init(&rules_repo);
    let r_base = git_fixture::commit(
        &rules_repo,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - rules: .github/rules.yaml\n"),
            ),
            (
                ".github/rules.yaml",
                Some(
                    "api: 1\nchecks:\n  - id: base-check\n    paths: [\"src/**\"]\n    check: \"BASE-RULES-CHECK\"\n",
                ),
            ),
            (
                ".github/rules-alt.yaml",
                Some(
                    "api: 1\nchecks:\n  - id: alt-check\n    paths: [\"src/**\"]\n    check: \"ALT-BASE-RULES-CHECK\"\n",
                ),
            ),
            ("src/app.rs", Some("fn a() {}\n")),
        ],
        "base rules",
    );
    let r_head_edit = git_fixture::commit(
        &rules_repo,
        &[
            (
                ".github/rules.yaml",
                Some(
                    "api: 1\nchecks:\n  - id: head-check\n    paths: [\"src/**\"]\n    check: \"HEAD-RULES-CHECK\"\nfilters:\n  - paths: [\"**\"]\n",
                ),
            ),
            ("src/app.rs", Some("fn a() {}\nfn b() {}\n")),
        ],
        "head edits rules",
    );
    let finding_answer = prof_root.join("rules-finding-answer.md");
    fs::write(
        &finding_answer,
        "## Summary\nOne note.\n\n```opencode-review-result\n{\"merge_risk\": 2, \"findings\": [{\"id\": \"F1\", \"file\": \"src/app.rs\", \"line\": 2, \"severity\": \"low\", \"title\": \"Note\", \"summary\": \"Low note.\"}]}\n```\n",
    )
    .unwrap();

    for (label, op) in [("rules-base", None), ("rules-head", Some(&head_op_file))] {
        let case_dir = prof_root.join(label);
        fs::create_dir_all(&case_dir).unwrap();
        let reqs_file = case_dir.join("requests.jsonl");
        let out_dir = case_dir.join("out");
        let mut cmd = Command::new(BIN);
        cmd.arg("--out-dir")
            .arg(&out_dir)
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&finding_answer)
            .arg("--fake-requests")
            .arg(&reqs_file)
            .arg("--route")
            .arg(&route_file)
            .arg("--bundle-dir")
            .arg(&bundle_dir)
            .arg("--repo")
            .arg(&rules_repo)
            .args([
                "--base",
                &r_base,
                "--head",
                &r_head_edit,
                "--repo-config",
                "review.yaml",
            ])
            .args(TRUSTED);
        if let Some(op) = op {
            cmd.arg("--operator-config").arg(op);
        }
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{label}: {stderr}");

        let reqs: Vec<Value> = fs::read_to_string(&reqs_file)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let prompt = reqs[0]["prompt"].as_str().unwrap();
        assert!(prompt.contains("BASE-RULES-CHECK"), "{label}: {prompt}");
        assert!(!prompt.contains("HEAD-RULES-CHECK"), "{label}: {prompt}");
        // The PR-head wildcard drop rule MUST NOT have applied: `F1` stays in `result.json`!
        let result: Value =
            serde_json::from_str(&fs::read_to_string(out_dir.join("result.json")).unwrap())
                .unwrap();
        assert_eq!(
            result["findings"].as_array().unwrap().len(),
            1,
            "{label}: head drop rule must not apply: {result}"
        );
    }

    // Trusted same-repo head config pointing at a head-only rules file fails with exit 2.
    let r_head_only = git_fixture::commit(
        &rules_repo,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - rules: .github/head-only.yaml\n"),
            ),
            (
                ".github/head-only.yaml",
                Some("api: 1\nchecks:\n  - paths: [\"**\"]\n    check: \"ONLY-AT-HEAD\"\n"),
            ),
        ],
        "head-only rules",
    );
    let out = Command::new(BIN)
        .arg("--out-dir")
        .arg(prof_root.join("rules-head-only-out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&finding_answer)
        .arg("--operator-config")
        .arg(&head_op_file)
        .arg("--repo")
        .arg(&rules_repo)
        .args([
            "--base",
            &r_base,
            "--head",
            &r_head_only,
            "--repo-config",
            "review.yaml",
        ])
        .args(TRUSTED)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("not in the base commit"), "{stderr}");
}

#[test]
fn ff_0003_6_the_git_service_runs_no_repository_code() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    fixture.arm();

    // The binary reads `review.yaml`, which the filter and textconv drivers cover, at both commits.
    let commits = ["--base", "main", "--head", fixture.head.as_str()];
    for (name, operator) in [("default", None), ("head", Some(HEAD_MODE))] {
        let run = review(
            &fixture,
            name,
            operator,
            &[&commits[..], &TRUSTED].concat(),
            &[],
        );
        assert_eq!(run.code(), Some(0), "{name}: {}", run.stderr());
        assert_eq!(fixture.activity(), "", "{name}: a trap ran");
    }

    // Scripted review calling `diff`, `git-log`, and `git-blame` against the signed head commit
    // (where `review.yaml` matches the filter and textconv drivers and carries a `gpgsig` header).
    #[cfg(all(feature = "diff", feature = "git-log", feature = "git-blame"))]
    {
        let tool_dir = fixture.root.join("history-tools");
        fs::create_dir_all(&tool_dir).unwrap();
        let script_path = tool_dir.join("script.json");
        let script = serde_json::json!({
            "turns": [
                {
                    "tool_calls": [
                        {"id": "t-diff", "tool": "diff", "arguments": r#"{"path":"review.yaml","context":3}"#},
                        {"id": "t-log", "tool": "git-log", "arguments": r#"{"path":"review.yaml","max_count":5}"#},
                        {"id": "t-blame", "tool": "git-blame", "arguments": r#"{"path":"review.yaml","start_line":1,"end_line":2}"#}
                    ]
                },
                {"text": ANSWER}
            ]
        });
        fs::write(&script_path, script.to_string()).unwrap();
        let events_path = tool_dir.join("events.jsonl");
        let out = Command::new(BIN)
            .arg("--out-dir")
            .arg(tool_dir.join("out"))
            .args(["--provider", "fake", "--fake-script"])
            .arg(&script_path)
            .arg("--fake-events")
            .arg(&events_path)
            .arg("--repo")
            .arg(&fixture.repo)
            .args([
                "--base",
                "main",
                "--head",
                fixture.signed.as_str(),
                "--repo-config",
                "review.yaml",
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "history-tools: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let events: Vec<Value> = fs::read_to_string(&events_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let tool_results: Vec<&Value> = events
            .iter()
            .filter(|e| e["event"] == "tool_result")
            .collect();
        assert_eq!(tool_results.len(), 3, "{tool_results:?}");
        for res in &tool_results {
            assert_eq!(res["status"], "ok", "{res}");
        }
        assert_eq!(
            fixture.activity(),
            "",
            "history-tools: a repository trap ran during diff, git-log, or git-blame"
        );
    }

    // Positive control: plain git in the same repository runs each trap.
    let control = |args: &[&str], want: &dyn Fn(&str) -> bool, what: &str| {
        let _ = fs::remove_file(&fixture.marker);
        let _ = plain_git(&fixture.repo).args(args).output().unwrap();
        let activity = fixture.activity();
        assert!(
            activity.lines().any(want),
            "plain `git {}` ran no {what}:\n{activity}",
            args.join(" ")
        );
    };
    let record = fixture.root.join("record").display().to_string();
    control(
        &["status", "--porcelain"],
        &|line| line == format!("{record} 2") || line == format!("{record} 1"),
        "core.fsmonitor",
    );
    control(
        &[
            "cat-file",
            "--filters",
            &format!("{}:review.yaml", fixture.head),
        ],
        &|line| line == format!("{record} input"),
        "filter driver",
    );
    control(
        &["hook", "run", "post-checkout"],
        &|line| line.ends_with("/hooks/post-checkout "),
        "hook",
    );
    control(
        &[
            "diff",
            "-p",
            fixture.base.as_str(),
            fixture.signed.as_str(),
            "--",
            "review.yaml",
        ],
        &|line| line.starts_with("ext-diff "),
        "diff.external",
    );
    control(
        &[
            "diff",
            "-p",
            "--no-ext-diff",
            fixture.base.as_str(),
            fixture.signed.as_str(),
            "--",
            "review.yaml",
        ],
        &|line| line.starts_with("textconv "),
        "diff.record.textconv in diff -p",
    );
    control(
        &[
            "blame",
            "--porcelain",
            fixture.signed.as_str(),
            "--",
            "review.yaml",
        ],
        &|line| line.starts_with("textconv "),
        "diff.record.textconv in blame",
    );
    control(
        &[
            "log",
            "-p",
            "-n1",
            fixture.signed.as_str(),
            "--",
            "review.yaml",
        ],
        &|line| line.starts_with("textconv "),
        "diff.record.textconv in log -p",
    );
    control(
        &["log", "-n1", "--format=%H", fixture.signed.as_str()],
        &|line| line.starts_with("gpg "),
        "gpg.program via log.showSignature",
    );
}

/// The first `git` on the harness's `PATH`.
fn real_git() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .expect("git is on PATH")
}

#[test]
fn git_gets_no_credential_grant_or_stray_git_variable() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    // A `git` first on PATH records its environment, then runs the real git.
    let shim_dir = fixture.root.join("shim");
    fs::create_dir_all(&shim_dir).unwrap();
    let log = fixture.root.join("git-env.log");
    let shim = shim_dir.join("git");
    script(
        &shim,
        &format!(
            "env >> '{}'\necho --- >> '{}'\nexec '{}' \"$@\"",
            log.display(),
            log.display(),
            real_git().display()
        ),
    );
    let mut path = OsString::from(&shim_dir);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap());
    let planted = [
        ("BYTEMARK_TEST_GIT_CREDENTIAL", "credential-value-60"),
        ("BYTEMARK_FAKE_PROVIDER_KEY", "planted-key-60"),
        ("RUST_LOG", "granted-value-60"),
        ("GIT_DIR", "/nonexistent-git-dir-60"),
        ("GIT_CONFIG_PARAMETERS", "'core.fsmonitor=/bin/stray-60'"),
    ];
    let mut env: Vec<(&str, OsString)> = planted
        .iter()
        .map(|(k, v)| (*k, OsString::from(v)))
        .collect();
    env.push(("PATH", path));
    let env: Vec<(&str, &OsString)> = env.iter().map(|(k, v)| (*k, v)).collect();
    let operator = "version: 1\nrepo-config-source: head\nproviders:\n  - id: opencode\n    origin: https://opencode.ai/inference\n    credential-env: BYTEMARK_TEST_GIT_CREDENTIAL\ngrants:\n  env-allowlist: [RUST_LOG]\n";
    let args = [&["--base", "main", "--head", "topic~1"][..], &TRUSTED].concat();
    let run = review(&fixture, "shim", Some(operator), &args, &env);
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let seen = fs::read_to_string(&log).unwrap();
    // Open, two resolves, and a list and a read at each commit.
    assert!(seen.matches("---").count() >= 7, "{seen}");
    assert!(seen.contains("GIT_NO_REPLACE_OBJECTS=1"), "{seen}");
    for (name, value) in planted {
        assert!(!seen.contains(name), "git saw `{name}`:\n{seen}");
        assert!(
            !seen.contains(value),
            "git saw the value of `{name}`:\n{seen}"
        );
    }
}

/// Writes an executable `sh` script.
fn script(path: &Path, body: &str) {
    git_fixture::write_executable(path, &format!("#!/bin/sh\n{body}"));
}

/// `entries` joined into a `PATH`, followed by the harness's own `PATH`.
fn path_with(entries: &[&std::ffi::OsStr]) -> OsString {
    let mut path = OsString::new();
    for entry in entries {
        path.push(entry);
        path.push(":");
    }
    path.push(std::env::var_os("PATH").unwrap());
    path
}

#[test]
fn a_git_that_the_pull_request_adds_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    // A pull request adds an executable `git` at the root of the work tree.
    let planted = fixture.root.join("planted-git-ran");
    script(
        &fixture.repo.join("git"),
        &format!(
            "echo \"$PWD $*\" >> '{}'\nexec '{}' \"$@\"\n",
            planted.display(),
            real_git().display()
        ),
    );
    // Positive control: a plain `PATH` lookup from the work tree finds the planted file.
    let control = Command::new("git")
        .arg("--version")
        .current_dir(&fixture.repo)
        .env("PATH", path_with(&[".".as_ref()]))
        .output()
        .unwrap();
    assert!(control.status.success());
    assert!(planted.exists(), "the control did not run the planted git");
    fs::remove_file(&planted).unwrap();

    // `PATH` entries that a lookup resolves against the work tree, or that name it. The binary
    // starts in the work tree, as a job step that runs in its checkout does.
    let repo = fixture.repo.as_os_str();
    let cases: [(&str, OsString); 4] = [
        ("empty-first", path_with(&["".as_ref()])),
        ("dot-first", path_with(&[".".as_ref()])),
        (
            "relative-first",
            path_with(&["./".as_ref(), "x/..".as_ref()]),
        ),
        ("repo-first", path_with(&[repo])),
    ];
    let args = [
        &["--base", "main", "--head", fixture.head.as_str()][..],
        &TRUSTED,
    ]
    .concat();
    for (name, path) in &cases {
        let env = [("PATH", path)];
        let run = review_in(
            &fixture,
            name,
            Some(HEAD_MODE),
            &args,
            &env,
            Some(&fixture.repo),
        );
        assert_eq!(run.code(), Some(0), "{name}: {}", run.stderr());
        assert!(
            !planted.exists(),
            "{name}: the planted git ran:\n{}",
            fs::read_to_string(&planted).unwrap_or_default()
        );
    }

    // With no absolute entry left, the run stops before any git runs.
    let only_relative = OsString::from(".::bin");
    let run = review_in(
        &fixture,
        "only-relative",
        Some(HEAD_MODE),
        &args,
        &[("PATH", &only_relative)],
        Some(&fixture.repo),
    );
    assert_eq!(run.code(), Some(2), "{}", run.stderr());
    let want = "invalid input: `--repo`: no executable `git` is in an absolute `PATH` directory outside the repository";
    assert!(run.stderr().contains(want), "{}", run.stderr());
    assert!(!planted.exists(), "only-relative: the planted git ran");
}

#[test]
fn git_never_starts_in_the_work_tree() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    // A `git` first on PATH records the directory that each git command starts in.
    let shim_dir = fixture.root.join("shim");
    fs::create_dir_all(&shim_dir).unwrap();
    let log = fixture.root.join("git-cwd.log");
    script(
        &shim_dir.join("git"),
        &format!(
            "pwd -P >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real_git().display()
        ),
    );
    let path = path_with(&[shim_dir.as_os_str()]);
    let args = [
        &["--base", "main", "--head", fixture.head.as_str()][..],
        &TRUSTED,
    ]
    .concat();
    let run = review_in(
        &fixture,
        "cwd",
        Some(HEAD_MODE),
        &args,
        &[("PATH", &path)],
        Some(&fixture.repo),
    );
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let seen = fs::read_to_string(&log).unwrap();
    // Open, two resolves, and a list and a read at each commit.
    assert!(seen.lines().count() >= 7, "{seen}");
    // Open starts in the file system root; every later command starts in the git directory.
    let git_dir = fixture.repo.join(".git").display().to_string();
    for line in seen.lines() {
        assert!(
            line == "/" || line == git_dir,
            "a git command started in `{line}`:\n{seen}"
        );
    }
}

#[test]
fn a_checkout_that_another_user_owns_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    // Git's own test switch makes the checkout look owned by another user. A global
    // `safe.directory = *`, as actions/checkout writes one, sits in `HOME`, which git never sees.
    let home = fixture.root.join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".gitconfig"), "[safe]\n\tdirectory = *\n").unwrap();
    let shim_dir = fixture.root.join("shim");
    fs::create_dir_all(&shim_dir).unwrap();
    script(
        &shim_dir.join("git"),
        &format!(
            "GIT_TEST_ASSUME_DIFFERENT_OWNER=1 exec '{}' \"$@\"\n",
            real_git().display()
        ),
    );
    let path = path_with(&[shim_dir.as_os_str()]);
    let home = home.into_os_string();
    let env = [("PATH", &path), ("HOME", &home)];
    let run = review(
        &fixture,
        "owner",
        None,
        &["--base", "main", "--head", "topic"],
        &env,
    );
    assert_eq!(run.code(), Some(2), "{}", run.stderr());
    let want = "invalid input: `--repo`: git cannot open the directory as a repository";
    assert!(run.stderr().contains(want), "{}", run.stderr());
    assert!(run.events.is_empty());
}

#[test]
fn repository_options_need_each_other_and_valid_values() {
    for (args, want) in [
        (
            &["--repo-config", "review.yaml"][..],
            "`--repo-config` needs `--repo`",
        ),
        (&["--base", "main"][..], "`--base` needs `--repo`"),
        (
            &["--pr-author", "trusted"][..],
            "`--pr-author` needs `--repo`",
        ),
        (
            &["--repo", "r", "--head", "h"][..],
            "`--repo` needs `--base`",
        ),
        (
            &["--repo", "r", "--base", "b"][..],
            "`--repo` needs `--head`",
        ),
        (
            &[
                "--repo",
                "r",
                "--base",
                "b",
                "--head",
                "h",
                "--pr-author",
                "maybe",
            ][..],
            "`--pr-author` takes trusted or untrusted",
        ),
        (
            &[
                "--repo",
                "r",
                "--base",
                "b",
                "--head",
                "h",
                "--pr-from",
                "elsewhere",
            ][..],
            "`--pr-from` takes same-repo or fork",
        ),
        (
            &[
                "--repo",
                "r",
                "--base",
                "b",
                "--head",
                "h",
                "--repo-config",
                "../review.yaml",
            ][..],
            "`--repo-config`: the repo path must name plain names",
        ),
        (
            &[
                "--repo",
                "r",
                "--base",
                "b",
                "--head",
                "h",
                "--repo-config",
                "/etc/review.yaml",
            ][..],
            "`--repo-config`: the repo path must be relative",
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
fn a_commit_or_repository_that_git_cannot_pin_exits_2_and_writes_no_review() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    for (name, args, want, startup_error) in [
        (
            "no-base",
            &["--base", "no-such-branch", "--head", "topic"][..],
            "invalid input: the base revision does not name a commit",
            Some(json!({"version": 1, "name": "missing-base-commit"})),
        ),
        (
            "no-head",
            &["--base", "main", "--head", "main:review.yaml"][..],
            "invalid input: the head revision does not name a commit",
            None,
        ),
    ] {
        let run = review(&fixture, name, None, args, &[]);
        assert_eq!(run.code(), Some(2), "{name}: {}", run.stderr());
        assert!(run.stderr().contains(want), "{name}: {}", run.stderr());
        assert!(run.events.is_empty(), "{name}");
        assert!(!run.out.join("result.json").exists(), "{name}");
        // The Action reads this file to tell the user to fetch the base commit.
        let written: Option<Value> = fs::read_to_string(run.out.join("startup-error.json"))
            .ok()
            .map(|text| serde_json::from_str(&text).unwrap());
        assert_eq!(written, startup_error, "{name}");
    }
    let output = Command::new(BIN)
        .args(["--out-dir", "x", "--provider", "fake", "--repo"])
        .arg(fixture.root.join("missing"))
        .args(["--base", "main", "--head", "main"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("invalid input: `--repo`:"), "{stderr}");
}

/// The Action's advice names a workflow setting, and the repository's own config is not one.
#[test]
fn an_unknown_chain_model_in_repo_config_writes_no_startup_error_file() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    git_fixture::init(&repo);
    let config = "version: 1\nmodels:\n  chains:\n    default: [opencode/no-such-model]\n";
    git_fixture::commit(&repo, &[("review.yaml", Some(config))], "repo chain");
    let out = dir.path().join("out");
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--tier", "default", "--repo"])
        .arg(&repo)
        .args(["--base", "HEAD", "--head", "HEAD"])
        .args(["--repo-config", "review.yaml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("opencode/no-such-model"), "{stderr}");
    assert!(!out.join("startup-error.json").exists(), "{stderr}");
}

#[test]
fn a_bound_credential_in_a_repo_path_is_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    let secret = "credential-in-path-60";
    let operator = "version: 1\nproviders:\n  - id: opencode\n    origin: https://opencode.ai/inference\n    credential-env: BYTEMARK_TEST_PATH_CREDENTIAL\n";
    let file = fixture.root.join("operator.yaml");
    fs::write(&file, operator).unwrap();
    let answer = fixture.root.join("answer.md");
    fs::write(&answer, ANSWER).unwrap();
    for (name, config_path, code) in [
        ("missing", format!("{secret}.yaml"), 0),
        ("directory", secret.to_string(), 2),
    ] {
        if code == 2 {
            git_fixture::commit(
                &fixture.repo,
                &[(&format!("{secret}/x.md"), Some("x\n"))],
                "directory",
            );
        }
        let output = Command::new(BIN)
            .arg("--out-dir")
            .arg(fixture.root.join(name))
            .args(["--provider", "fake", "--fake-answer"])
            .arg(&answer)
            .arg("--operator-config")
            .arg(&file)
            .arg("--repo")
            .arg(&fixture.repo)
            .args([
                "--base",
                "HEAD",
                "--head",
                "HEAD",
                "--repo-config",
                &config_path,
            ])
            .env("BYTEMARK_TEST_PATH_CREDENTIAL", secret)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{name}: {stderr}");
        assert!(!stderr.contains(secret), "{name}: {stderr}");
        assert!(stderr.contains("[REDACTED]"), "{name}: {stderr}");
    }
}

#[test]
fn a_review_with_no_repository_names_no_commit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let answer = root.join("answer.md");
    fs::write(&answer, ANSWER).unwrap();
    let events = root.join("events.jsonl");
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(root.join("out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--fake-events")
        .arg(&events)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let text = fs::read_to_string(&events).unwrap();
    let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["event"], "run_started");
    for key in ["base_sha", "head_sha", "config_source"] {
        assert!(first.get(key).is_none(), "{first}");
    }
    assert!(root.join("out/result.json").is_file());
}
