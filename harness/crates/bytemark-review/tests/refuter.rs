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
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let route = dir.join("route.json");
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
        .arg(repo_root())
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

#[test]
fn refuter_pass_has_its_own_max_turns_limit() {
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
    assert_eq!(on.requests.len(), 2, "{}", on.stderr);
    let finished = on.run_finished();
    assert_eq!(finished["status"], "budget-spent", "{finished}");
    assert!(
        finished["error"]
            .as_str()
            .unwrap()
            .contains("turn budget exceeded"),
        "{finished}"
    );
}

/// The ByteMark Action runs a model chain, which takes the kernel's chain dispatch path.
#[test]
fn refuter_drops_and_logs_on_the_model_chain_path() {
    let (_tmp, root) = tmp_root();
    let operator = "version: 1\nproviders:\n  - id: opencode\n    origin: https://opencode.ai/inference\n    credential-env: OPENCODE_API_KEY\nmodels:\n  chains:\n    default: [opencode/glm-5.3]\nsettings:\n  refuter: true\n";
    let run = review(
        &root,
        "chain",
        vec![json!({"text": PRIMARY}), json!({"text": REFUTER})],
        Some(operator),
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
