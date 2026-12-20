//! End-to-end checks for #207: the opt-in `refuter` pass that checks the findings of every
//! review profile. Off by default; the operator turns it on with `settings.refuter: true`.

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

const OPERATOR_ON: &str = "version: 1\nsettings:\n  refuter: true\n";

const PRIMARY: &str = "## Summary\nBODY_OF_PRIMARY\n\n```opencode-review-result\n{\"merge_risk\": 4, \"max_severity\": \"high\", \"verdict\": \"FIX_BEFORE_MERGE\", \"findings\": [{\"id\": \"F1\", \"file\": \"src/a.rs\", \"line\": 3, \"severity\": \"high\", \"title\": \"UPHELD_TITLE\", \"summary\": \"UPHELD_SUMMARY\"}, {\"id\": \"F2\", \"file\": \"src/b.rs\", \"line\": 7, \"severity\": \"medium\", \"title\": \"REFUTED_TITLE\", \"summary\": \"REFUTED_SUMMARY\"}]}\n```\n";

/// Upholds F1 at its location and omits F2.
const REFUTER: &str = "## Summary\nBODY_OF_REFUTER\n\n```opencode-review-result\n{\"merge_risk\": 4, \"max_severity\": \"high\", \"verdict\": \"FIX_BEFORE_MERGE\", \"findings\": [{\"id\": \"F1\", \"file\": \"src/a.rs\", \"line\": 3, \"severity\": \"high\", \"title\": \"UPHELD_TITLE\", \"summary\": \"Confirmed.\"}]}\n```\n";

/// A critical F1 and a medium F2 at Merge Risk 4.
const PRIMARY_CRITICAL: &str = "## Summary\nBODY_OF_PRIMARY\n\n```opencode-review-result\n{\"merge_risk\": 4, \"max_severity\": \"critical\", \"verdict\": \"BLOCK\", \"findings\": [{\"id\": \"F1\", \"file\": \"src/a.rs\", \"line\": 3, \"severity\": \"critical\", \"title\": \"T\", \"summary\": \"S\"}, {\"id\": \"F2\", \"file\": \"src/b.rs\", \"line\": 7, \"severity\": \"medium\", \"title\": \"T\", \"summary\": \"S\"}]}\n```\n";

/// A doc-drift candidate on `README.md`, which the `docs` profile's `docs-refuter` pass checks.
const DOCS_PRIMARY: &str = "## Summary\nDocs.\n\n```opencode-review-result\n{\"merge_risk\": 3, \"max_severity\": \"medium\", \"verdict\": \"MERGE_WITH_CAUTION\", \"findings\": [{\"id\": \"D1\", \"file\": \"README.md\", \"line\": 12, \"severity\": \"medium\", \"title\": \"T\", \"summary\": \"S\", \"evidence\": [\"README.md:12: old flag\", \"src/flags.rs:5: new flag\"]}]}\n```\n";

/// An operator layer with a one-model chain, which the ByteMark Action uses, and the refuter on.
const CHAIN_OPERATOR_ON: &str = "version: 1\nproviders:\n  - id: opencode\n    origin: https://opencode.ai/inference\n    credential-env: OPENCODE_API_KEY\nmodels:\n  chains:\n    default: [opencode/glm-5.3]\nsettings:\n  refuter: true\n";

const CLEAN: &str = "## Summary\nClean.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"max_severity\": \"none\", \"verdict\": \"CLEAN\", \"findings\": []}\n```\n";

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
    requests: Vec<Value>,
    events: Vec<Value>,
    stderr: String,
}

impl Run {
    fn result(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.out_dir.join("result.json")).unwrap())
            .unwrap()
    }

    fn body(&self) -> String {
        fs::read_to_string(self.out_dir.join("review-body.md")).unwrap()
    }

    fn finding_ids(&self) -> Vec<String> {
        self.result()["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|finding| finding["id"].as_str().unwrap().to_string())
            .collect()
    }

    fn events_named(&self, name: &str) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|event| event["event"] == name)
            .collect()
    }

    fn run_finished(&self) -> &Value {
        self.events_named("run_finished")
            .pop()
            .expect("run_finished event")
    }
}

/// Runs the binary on the `default` review profile with a scripted fake provider. `operator`
/// is the operator config text, if any.
fn review(root: &Path, name: &str, turns: Vec<Value>, operator: Option<&str>) -> Run {
    review_profile(
        root,
        name,
        &repo_root(),
        "default",
        "default",
        turns,
        operator,
    )
}

/// Runs the binary with bundle directory `bundle` on review profile `workflow` at model tier
/// `tier`, as [`review`] does.
fn review_profile(
    root: &Path,
    name: &str,
    bundle: &Path,
    workflow: &str,
    tier: &str,
    turns: Vec<Value>,
    operator: Option<&str>,
) -> Run {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let route = dir.join("route.json");
    fs::write(
        &route,
        json!({
            "skip": false,
            "primary_workflow": workflow,
            "door": "two-way-door",
            "model_tier": tier,
        })
        .to_string(),
    )
    .unwrap();
    let script = dir.join("script.json");
    fs::write(&script, json!({ "turns": turns }).to_string()).unwrap();
    let out_dir = dir.join("out");
    let events = dir.join("events.jsonl");
    let requests = dir.join("requests.jsonl");
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script)
        .arg("--fake-events")
        .arg(&events)
        .arg("--fake-requests")
        .arg(&requests)
        .arg("--route")
        .arg(&route)
        .arg("--bundle-dir")
        .arg(bundle)
        .env("OPENCODE_API_KEY", "refuter-test-key");
    if let Some(text) = operator {
        let file = dir.join("operator.yaml");
        fs::write(&file, text).unwrap();
        cmd.arg("--operator-config").arg(file);
    }
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Run {
        output,
        out_dir,
        requests: read_jsonl(&requests),
        events: read_jsonl(&events),
        stderr,
    }
}

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), &to).unwrap();
        }
    }
}

/// A copy of the shipped bundle whose `default` profile lists its own subagent named `refuter`.
fn bundle_with_own_refuter(root: &Path) -> PathBuf {
    let bundle = root.join("bundle");
    for dir in ["workflows", "agents", "skills"] {
        copy_dir(&repo_root().join(dir), &bundle.join(dir));
    }
    let path = bundle.join("workflows/default.json");
    let mut profile: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    profile["subagents"] = json!(["refuter"]);
    fs::write(&path, serde_json::to_string_pretty(&profile).unwrap()).unwrap();
    fs::write(
        bundle.join("agents/refuter.md"),
        "---\napi: 1\ndescription: A bundle subagent with the name of the harness pass.\nmode: subagent\n---\n\nBUNDLE_REFUTER_BODY\n",
    )
    .unwrap();
    bundle
}

fn tmp_root() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    (tmp, root)
}

#[test]
fn refuter_is_off_by_default_and_leaves_the_review_unchanged() {
    let (_tmp, root) = tmp_root();
    let unset = review(&root, "unset", vec![json!({"text": PRIMARY})], None);
    let off = review(
        &root,
        "off",
        vec![json!({"text": PRIMARY})],
        Some("version: 1\nsettings:\n  refuter: false\n"),
    );
    for run in [&unset, &off] {
        assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
        assert_eq!(
            run.requests.len(),
            1,
            "no refuter pass may run when it is off"
        );
        assert_eq!(run.finding_ids(), ["F1", "F2"]);
        assert!(run.events_named("finding_dropped").is_empty());
        assert!(
            run.run_finished()["findings_dropped"]
                .get("refuter")
                .is_none()
        );
        assert!(
            !run.body().contains("refuted candidate ids"),
            "{}",
            run.body()
        );
    }
    assert_eq!(unset.result(), off.result());
    assert_eq!(unset.body(), off.body());

    // The switch never touches the reviewer's request: with the refuter on, the first request is
    // byte-identical to the only request of a run with it off or unset.
    let on = review(
        &root,
        "on",
        vec![json!({"text": PRIMARY}), json!({"text": REFUTER})],
        Some(OPERATOR_ON),
    );
    assert_eq!(on.output.status.code(), Some(0), "{}", on.stderr);
    assert_eq!(unset.requests[0], off.requests[0]);
    assert_eq!(unset.requests[0], on.requests[0]);
}

#[test]
fn bundle_subagent_named_refuter_keeps_its_prompt_and_clashes_only_when_on() {
    let (_tmp, root) = tmp_root();
    let bundle = bundle_with_own_refuter(&root);
    let check = Command::new(BIN)
        .arg("--check-bundle")
        .arg("--bundle-dir")
        .arg(&bundle)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert_eq!(
        check.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(
        stdout.contains("bundle ok: 7 profiles, 9 reviewers"),
        "{stdout}"
    );

    let turns = vec![json!({"text": PRIMARY}), json!({"text": REFUTER})];
    let off = review_profile(
        &root,
        "own-off",
        &bundle,
        "default",
        "default",
        turns.clone(),
        None,
    );
    assert_eq!(off.output.status.code(), Some(0), "{}", off.stderr);
    assert_eq!(off.requests.len(), 2);
    let own = &off.requests[1];
    assert!(
        own["system_prompt"]
            .as_str()
            .unwrap()
            .contains("BUNDLE_REFUTER_BODY"),
        "{own}"
    );
    let prompt = own["prompt"].as_str().unwrap();
    assert!(
        prompt.contains("1. Inspect every candidate finding in the prior pass output")
            && !prompt.contains("`line` unchanged"),
        "the bundle's own `refuter` gets the generic process text:\n{prompt}"
    );

    let on = review_profile(
        &root,
        "own-on",
        &bundle,
        "default",
        "default",
        turns,
        Some(OPERATOR_ON),
    );
    assert_eq!(on.output.status.code(), Some(2), "{}", on.stderr);
    assert!(
        on.stderr.contains("clashes with the `refuter` pass"),
        "{}",
        on.stderr
    );
    assert!(on.requests.is_empty());
}

#[test]
fn refuter_removes_and_logs_a_refuted_finding_and_keeps_an_upheld_one() {
    let (_tmp, root) = tmp_root();
    let run = review(
        &root,
        "on",
        vec![json!({"text": PRIMARY}), json!({"text": REFUTER})],
        Some(OPERATOR_ON),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    assert_eq!(
        run.requests.len(),
        2,
        "the refuter pass runs after the reviewer"
    );

    let refuter = &run.requests[1];
    assert!(
        refuter["system_prompt"]
            .as_str()
            .unwrap()
            .starts_with("You are an independent refuter verifying candidate findings"),
        "{refuter}"
    );
    let prompt = refuter["prompt"].as_str().unwrap();
    for expected in [
        "- Subagent: refuter",
        "\"id\":\"F1\"",
        "\"id\":\"F2\"",
        "\"file\":\"src/b.rs\"",
        "\"line\":7",
        "\"severity\":\"medium\"",
        "REFUTED_TITLE",
        "REFUTED_SUMMARY",
        "UPHELD_TITLE",
    ] {
        assert!(
            prompt.contains(expected),
            "refuter prompt lacks {expected}:\n{prompt}"
        );
    }
    assert!(
        !prompt.contains("BODY_OF_PRIMARY"),
        "the refuter sees the candidates, not the reviewer's prose:\n{prompt}"
    );

    assert_eq!(run.finding_ids(), ["F1"]);
    let result = run.result();
    assert_eq!(
        result["findings"][0]["summary"], "UPHELD_SUMMARY",
        "{result}"
    );
    let body = run.body();
    assert!(body.contains("BODY_OF_PRIMARY"), "{body}");
    assert!(!body.contains("BODY_OF_REFUTER"), "{body}");
    assert!(
        body.contains("refuter refuted candidate ids: F2."),
        "{body}"
    );

    let dropped = run.events_named("finding_dropped");
    assert_eq!(dropped.len(), 1, "{:?}", run.events);
    assert_eq!(dropped[0]["filter"], "refuter");
    assert_eq!(dropped[0]["finding"], "F2");
    assert_eq!(dropped[0]["file"], "src/b.rs");
    assert_eq!(dropped[0]["line"], 7);
    assert_eq!(dropped[0]["severity"], "medium");
    let produced: Vec<&Value> = run
        .events_named("finding_produced")
        .into_iter()
        .map(|event| &event["finding"])
        .collect();
    assert_eq!(produced, [&json!("F1")]);
    let position = |name: &str| {
        run.events
            .iter()
            .position(|event| event["event"] == name)
            .unwrap()
    };
    assert!(
        position("finding_dropped") < position("finding_produced"),
        "a dropped finding is logged before the kept ones"
    );
    let finished = run.run_finished();
    assert_eq!(finished["findings_dropped"]["refuter"], 1, "{finished}");
    assert_eq!(finished["findings_kept"], 1, "{finished}");
    assert!(
        run.stderr.contains("refuter=1"),
        "the drop summary names the refuter:\n{}",
        run.stderr
    );
}

#[test]
fn refuter_tokens_add_to_the_run_token_totals() {
    let (_tmp, root) = tmp_root();
    let run = review(
        &root,
        "usage",
        vec![
            json!({"text": PRIMARY, "usage": {"input_tokens": 100, "output_tokens": 20}}),
            json!({"text": REFUTER, "usage": {"input_tokens": 40, "output_tokens": 5}}),
        ],
        Some(OPERATOR_ON),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    assert_eq!(run.events_named("request_sent").len(), 2);
    let finished = run.run_finished();
    assert_eq!(finished["input_tokens"], 140, "{finished}");
    assert_eq!(finished["output_tokens"], 25, "{finished}");
}

#[test]
fn refuter_does_not_run_on_a_review_without_findings() {
    let (_tmp, root) = tmp_root();
    let run = review(
        &root,
        "clean",
        vec![json!({"text": CLEAN})],
        Some(OPERATOR_ON),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    assert_eq!(run.requests.len(), 1);
    assert!(run.finding_ids().is_empty());
}

#[test]
fn refuter_key_needs_a_value() {
    let (_tmp, root) = tmp_root();
    let run = review(
        &root,
        "null",
        vec![json!({"text": PRIMARY})],
        Some("version: 1\nsettings:\n  refuter:\n"),
    );
    assert_eq!(run.output.status.code(), Some(2), "{}", run.stderr);
    assert!(run.stderr.contains("settings.refuter"), "{}", run.stderr);
    assert!(run.requests.is_empty());
}

#[cfg(unix)]
#[test]
fn repo_config_cannot_turn_on_the_refuter() {
    let (_tmp, root) = tmp_root();
    let repo = root.join("repo");
    git_fixture::init(&repo);
    let base = git_fixture::commit(
        &repo,
        &[
            ("src/lib.rs", Some("fn a() {}\n")),
            ("review.yaml", Some(OPERATOR_ON)),
        ],
        "base",
    );
    let head = git_fixture::commit(
        &repo,
        &[("src/lib.rs", Some("fn a() {}\nfn b() {}\n"))],
        "head",
    );
    let answer = root.join("answer.md");
    fs::write(&answer, PRIMARY).unwrap();
    let output = Command::new(BIN)
        .arg("--out-dir")
        .arg(root.join("out"))
        .args(["--provider", "fake", "--fake-answer"])
        .arg(&answer)
        .arg("--repo")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .args(["--repo-config", "review.yaml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("settings.refuter"), "{stderr}");
    assert!(stderr.contains("only the operator layer"), "{stderr}");
}

/// Asserts that `run` kept the primary review because the refuter pass did not finish.
fn assert_kept_primary_after_refuter_stop(run: &Run) {
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    assert_eq!(run.finding_ids(), ["F1", "F2"]);
    let result = run.result();
    assert_eq!(result["merge_risk"], 4, "{result}");
    assert_eq!(result["verdict"], "FIX_BEFORE_MERGE", "{result}");
    assert_eq!(
        result["not_checked"],
        json!(["refuter did not finish"]),
        "{result}"
    );
    assert!(run.events_named("finding_dropped").is_empty());
    let finished = run.run_finished();
    assert_eq!(finished["status"], "ok", "{finished}");
    assert!(
        finished["findings_dropped"].get("refuter").is_none(),
        "{finished}"
    );
    let body = run.body();
    assert!(body.contains("BODY_OF_PRIMARY"), "{body}");
    assert!(!body.contains("refuted candidate ids"), "{body}");
}

#[test]
fn refuter_that_hits_its_turn_limit_keeps_the_primary_review() {
    let (_tmp, root) = tmp_root();
    let turns = vec![
        json!({"text": PRIMARY}),
        json!({"text": "", "tool_calls": [{"id": "c1", "tool": "read", "arguments": "{\"path\": \"README.md\"}"}]}),
        json!({"text": REFUTER}),
    ];
    let one_turn = "version: 1\nsettings:\n  budget:\n    max-turns: 1\n";
    let off = review(&root, "turns-off", turns.clone(), Some(one_turn));
    assert_eq!(off.output.status.code(), Some(0), "{}", off.stderr);
    assert_eq!(off.requests.len(), 1);

    let on = review(
        &root,
        "turns-on",
        turns,
        Some(&format!("{one_turn}  refuter: true\n")),
    );
    assert!(
        on.stderr.contains("settings.refuter: true"),
        "the printed config names the switch:\n{}",
        on.stderr
    );
    assert_eq!(
        on.requests.len(),
        2,
        "the refuter pass has its own max-turns limit, so it starts and stops on its second turn:\n{}",
        on.stderr
    );
    assert_kept_primary_after_refuter_stop(&on);
}

#[test]
fn refuter_whose_provider_fails_keeps_the_primary_review() {
    let (_tmp, root) = tmp_root();
    let turns = vec![
        json!({"text": PRIMARY}),
        json!({"error": {"class": "auth", "message": "REFUTER_PROVIDER_DOWN", "status": 401}}),
    ];
    let single = review(&root, "provider-single", turns.clone(), Some(OPERATOR_ON));
    assert_eq!(single.requests.len(), 2, "{}", single.stderr);
    assert_kept_primary_after_refuter_stop(&single);

    let chain = review(&root, "provider-chain", turns, Some(CHAIN_OPERATOR_ON));
    assert_eq!(
        chain.events_named("request_sent").len(),
        2,
        "{}",
        chain.stderr
    );
    assert_kept_primary_after_refuter_stop(&chain);
}

#[test]
fn failed_docs_refuter_pass_still_fails_the_run() {
    let (_tmp, root) = tmp_root();
    let turns = vec![
        json!({"text": DOCS_PRIMARY}),
        json!({"text": "", "tool_calls": [{"id": "c1", "tool": "read", "arguments": "{\"path\": \"README.md\"}"}]}),
        json!({"text": DOCS_PRIMARY}),
    ];
    let one_turn = "version: 1\nsettings:\n  budget:\n    max-turns: 1\n";
    for (name, operator) in [
        ("docs-off", one_turn.to_string()),
        ("docs-on", format!("{one_turn}  refuter: true\n")),
    ] {
        let run = review_profile(
            &root,
            name,
            &repo_root(),
            "docs",
            "light",
            turns.clone(),
            Some(&operator),
        );
        assert_eq!(run.output.status.code(), Some(1), "{name}: {}", run.stderr);
        assert_eq!(run.requests.len(), 2, "{name}: {}", run.stderr);
        assert!(!run.out_dir.join("result.json").exists(), "{name}");
        let finished = run.run_finished();
        assert_eq!(finished["status"], "budget-spent", "{name}: {finished}");
    }
}

#[test]
fn refuter_answer_without_a_findings_key_keeps_every_finding() {
    let (_tmp, root) = tmp_root();
    let no_key =
        "## Summary\nBODY_OF_REFUTER\n\n```opencode-review-result\n{\"merge_risk\": 1}\n```\n";
    let run = review(
        &root,
        "no-key",
        vec![json!({"text": PRIMARY}), json!({"text": no_key})],
        Some(OPERATOR_ON),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    assert_eq!(run.requests.len(), 2);
    assert_eq!(run.finding_ids(), ["F1", "F2"]);
    let result = run.result();
    assert_eq!(result["merge_risk"], 4, "{result}");
    assert_eq!(result["verdict"], "FIX_BEFORE_MERGE", "{result}");
    assert_eq!(
        result["not_checked"],
        json!(["refuter returned no findings key"]),
        "{result}"
    );
    assert!(run.events_named("finding_dropped").is_empty());
    assert_eq!(run.run_finished()["findings_dropped"]["refuter"], 0);
    assert!(!run.body().contains("refuted candidate ids"));
}

#[test]
fn refuter_answer_with_an_empty_findings_list_refutes_every_finding() {
    let (_tmp, root) = tmp_root();
    let empty = "## Summary\nBODY_OF_REFUTER\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";
    let run = review(
        &root,
        "empty-list",
        vec![json!({"text": PRIMARY}), json!({"text": empty})],
        Some(OPERATOR_ON),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    assert!(run.finding_ids().is_empty());
    let result = run.result();
    assert_eq!(result["merge_risk"], 1, "{result}");
    assert_eq!(result["max_severity"], "none", "{result}");
    assert_eq!(result["verdict"], "CLEAN", "{result}");
    assert!(
        result.get("not_checked").is_none_or(Value::is_null),
        "{result}"
    );
    let dropped: Vec<&Value> = run
        .events_named("finding_dropped")
        .into_iter()
        .map(|event| &event["finding"])
        .collect();
    assert_eq!(dropped, [&json!("F1"), &json!("F2")]);
    assert_eq!(run.run_finished()["findings_dropped"]["refuter"], 2);
    assert!(
        run.body()
            .contains("refuter refuted candidate ids: F1, F2."),
        "{}",
        run.body()
    );
}

#[test]
fn refuter_merge_risk_counts_only_when_it_refutes_a_finding() {
    let (_tmp, root) = tmp_root();
    let answer = |merge_risk: u8, findings: &[(&str, &str, u32, &str)]| -> String {
        let findings: Vec<Value> = findings
            .iter()
            .map(|(id, file, line, severity)| {
                json!({"id": id, "file": file, "line": line, "severity": severity, "title": "T", "summary": "S"})
            })
            .collect();
        let result = json!({"merge_risk": merge_risk, "findings": findings});
        format!("## Summary\nBODY_OF_REFUTER\n\n```opencode-review-result\n{result}\n```\n")
    };
    let f1 = ("F1", "src/a.rs", 3, "critical");
    let f2 = ("F2", "src/b.rs", 7, "medium");
    let cases = [
        // Drops the critical F1 and answers 2: the verdict follows the lower risk.
        (
            "drop-critical",
            answer(2, &[f2]),
            json!(["F2"]),
            2,
            "medium",
            "MERGE_WITH_NOTES",
        ),
        // Drops F2 and answers 2: the critical F1 still floors the verdict.
        (
            "keep-critical",
            answer(2, &[f1]),
            json!(["F1"]),
            2,
            "critical",
            "BLOCK",
        ),
        // Upholds both and answers 1: nothing refuted, so the reviewer's risk stays.
        (
            "uphold-all",
            answer(1, &[f1, f2]),
            json!(["F1", "F2"]),
            4,
            "critical",
            "BLOCK",
        ),
    ];
    for (name, refuter, ids, merge_risk, max_severity, verdict) in cases {
        let run = review(
            &root,
            name,
            vec![json!({"text": PRIMARY_CRITICAL}), json!({"text": refuter})],
            Some(OPERATOR_ON),
        );
        assert_eq!(run.output.status.code(), Some(0), "{name}: {}", run.stderr);
        let result = run.result();
        let kept: Vec<Value> = result["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|finding| finding["id"].clone())
            .collect();
        assert_eq!(Value::from(kept), ids, "{name}: {result}");
        assert_eq!(result["merge_risk"], merge_risk, "{name}: {result}");
        assert_eq!(result["max_severity"], max_severity, "{name}: {result}");
        assert_eq!(result["verdict"], verdict, "{name}: {result}");
    }
}

/// The ByteMark Action runs a model chain, which takes the kernel's chain dispatch path.
#[test]
fn refuter_drops_and_logs_on_the_model_chain_path() {
    let (_tmp, root) = tmp_root();
    let run = review(
        &root,
        "chain",
        vec![json!({"text": PRIMARY}), json!({"text": REFUTER})],
        Some(CHAIN_OPERATOR_ON),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    let models: Vec<&Value> = run
        .events_named("request_sent")
        .into_iter()
        .map(|event| &event["model"])
        .collect();
    assert_eq!(
        models,
        [&json!("opencode/glm-5.3"), &json!("opencode/glm-5.3")],
        "both passes must run on the chain"
    );
    assert_eq!(run.finding_ids(), ["F1"]);
    let dropped = run.events_named("finding_dropped");
    assert_eq!(dropped.len(), 1, "{:?}", run.events);
    assert_eq!(dropped[0]["filter"], "refuter");
    assert_eq!(dropped[0]["finding"], "F2");
    assert_eq!(run.run_finished()["findings_dropped"]["refuter"], 1);
}
