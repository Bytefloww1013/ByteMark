//! End-to-end regressions for #130: bundled `docs-drift-review` references, dynamic
//! `docs-refuter` attachment, zero-candidate skip, rationale stripping, candidate marking,
//! reconciliation, primary filters, and base-commit bundle references.

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use git_fixture::{commit, init};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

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

fn write_route(root: &Path) -> PathBuf {
    let route_file = root.join("route.json");
    fs::write(
        &route_file,
        json!({
            "skip": false,
            "primary_workflow": "docs",
            "door": "two-way-door",
            "model_tier": "light",
        })
        .to_string(),
    )
    .unwrap();
    route_file
}

struct RunOutcome {
    output: std::process::Output,
    out_dir: PathBuf,
    requests: PathBuf,
    events: PathBuf,
    stderr: String,
}

fn run_review_with_args(
    root: &Path,
    script: &Path,
    name: &str,
    extra_args: &[&std::ffi::OsStr],
) -> RunOutcome {
    let out_dir = root.join(format!("out-{name}"));
    let events = root.join(format!("events-{name}.jsonl"));
    let requests = root.join(format!("requests-{name}.jsonl"));
    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-script"])
        .arg(script)
        .arg("--fake-events")
        .arg(&events)
        .arg("--fake-requests")
        .arg(&requests)
        .arg("--route")
        .arg(root.join("route.json"));
    if !extra_args
        .iter()
        .any(|arg| *arg == std::ffi::OsStr::new("--bundle-dir"))
    {
        cmd.arg("--bundle-dir").arg(repo_root());
    }
    cmd.args(extra_args);
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    RunOutcome {
        output,
        out_dir,
        requests,
        events,
        stderr,
    }
}

fn run_review(root: &Path, script: &Path, name: &str) -> RunOutcome {
    run_review_with_args(root, script, name, &[])
}

fn write_script(root: &Path, turns: Vec<Value>) -> PathBuf {
    let script = root.join("script.json");
    fs::write(&script, json!({"turns": turns}).to_string()).unwrap();
    script
}

fn read_result(out_dir: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(out_dir.join("result.json")).unwrap()).unwrap()
}

fn dropped_map(events: &Path) -> Value {
    read_jsonl(events)
        .into_iter()
        .find(|event| event["event"] == "run_finished")
        .expect("run_finished event")
        .get("findings_dropped")
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn docs_route_skips_docs_refuter_when_primary_has_zero_doc_findings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    write_route(&root);
    let clean_answer = "## Summary\nClean.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"max_severity\": \"none\", \"verdict\": \"CLEAN\", \"findings\": []}\n```\n";
    let script = write_script(&root, vec![json!({"text": clean_answer})]);

    let run = run_review(&root, &script, "skip");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    let reqs = read_jsonl(&run.requests);
    assert_eq!(
        reqs.len(),
        1,
        "docs-refuter must not run on zero candidates"
    );
    let result = read_result(&run.out_dir);
    assert_eq!(result["findings"].as_array().unwrap().len(), 0, "{result}");
}

/// #217: the harness runs `docs-refuter` as its own pass, so the reviewer pass must not tell the
/// model to call a `docs-refuter` tool or to refute candidates itself. It must tell the model to
/// keep each candidate with its `evidence` for that pass.
#[test]
fn docs_reviewer_pass_leaves_the_refuter_pass_to_the_harness() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    write_route(&root);
    let clean_answer = "## Summary\nClean.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"max_severity\": \"none\", \"verdict\": \"CLEAN\", \"findings\": []}\n```\n";
    let script = write_script(&root, vec![json!({"text": clean_answer})]);

    let run = run_review(&root, &script, "reviewer-pass");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    let reqs = read_jsonl(&run.requests);
    let primary = &reqs[0];
    let system_prompt = primary["system_prompt"].as_str().unwrap();
    let prompt = primary["prompt"].as_str().unwrap();
    let skills = primary["skills"].as_array().unwrap();
    assert!(
        skills
            .iter()
            .any(|skill| skill["name"] == "docs-drift-review"),
        "docs-drift-review must be active on the docs reviewer pass: {skills:?}"
    );
    let skill_text = skills
        .iter()
        .find(|skill| skill["name"] == "docs-drift-review")
        .and_then(|skill| skill["text"].as_str())
        .unwrap();

    // Everything the model reads on the reviewer pass: the reviewer body, each skill, the prompt.
    let mut sent = vec![system_prompt.to_string(), prompt.to_string()];
    sent.extend(
        skills
            .iter()
            .map(|skill| skill["text"].as_str().unwrap().to_string()),
    );
    let sent = sent.join("\n\n");
    let lowered = sent.to_lowercase();
    for forbidden in [
        "delegat",
        "`docs-refuter` subagent",
        "second pass",
        "references/refuter.md",
        "an independent refuter pass",
    ] {
        assert!(
            !lowered.contains(forbidden),
            "the reviewer pass must not tell the model to call `docs-refuter` or to refute candidates itself; found `{forbidden}`. If skills/docs-drift-review/SKILL.md or agents/docs-reviewer.md changed, update DOCS_DRIFT_HARNESS_REFUTER_TEXT in harness/crates/plugins/markdown/src/lib.rs. Keep the `focus` in workflows/docs.json true for both engines:\n{sent}"
        );
    }

    let keep = "Keep each candidate that survives `quote_check.py` as a finding with its `evidence` entries.";
    assert!(
        prompt.contains(keep),
        "the reviewer prompt must tell the model to keep each candidate's evidence:\n{prompt}"
    );
    assert!(
        prompt.contains("the harness runs the independent `docs-refuter` pass after this review"),
        "the reviewer prompt must say the harness runs the refuter pass:\n{prompt}"
    );
    assert!(
        skill_text.contains(keep),
        "the docs-drift-review skill text must carry the harness refuter step:\n{skill_text}"
    );
    assert!(
        system_prompt
            .contains("keep each surviving candidate as a finding with its `evidence` entries"),
        "the docs-reviewer body must carry the harness refuter wording:\n{system_prompt}"
    );
}

#[test]
fn docs_route_loads_references_strips_rationale_and_keeps_non_doc_findings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    write_route(&root);
    let primary = "## Summary\nMixed findings.\n\n```opencode-review-result\n{\"merge_risk\": 4, \"max_severity\": \"critical\", \"verdict\": \"BLOCK\", \"not_checked\": [\"PRIMARY_NOT_CHECKED\"], \"findings\": [{\"id\": \"D1\", \"file\": \"README.md\", \"line\": 5, \"severity\": \"medium\", \"title\": \"RATIONALE_TITLE\", \"summary\": \"RATIONALE_SUMMARY\", \"evidence\": [\"README.md:5: DOC_QUOTE\", \"src/lib.rs:3: CODE_QUOTE\"]}, {\"id\": \"D2\", \"file\": \"docs/guide.md\", \"line\": 9, \"severity\": \"low\", \"title\": \"OTHER_TITLE\", \"summary\": \"OTHER_SUMMARY\", \"evidence\": [\"docs/guide.md:9: OTHER_QUOTE\"]}, {\"id\": \"F1\", \"file\": \"src/lib.rs\", \"line\": 3, \"severity\": \"critical\", \"title\": \"CODE_FINDING\", \"summary\": \"MUST_SURVIVE\"}]}\n```\n";
    let refuter = "## Summary\nUpheld D1 and refuted D2.\n\n```opencode-review-result\n{\"merge_risk\": 2, \"max_severity\": \"medium\", \"verdict\": \"MERGE_WITH_NOTES\", \"findings\": [{\"id\": \"D1\", \"file\": \"README.md\", \"line\": 5, \"severity\": \"medium\", \"title\": \"Refuter title\", \"summary\": \"Refuter summary.\"}]}\n```\n";
    let script = write_script(
        &root,
        vec![json!({"text": primary}), json!({"text": refuter})],
    );

    let run = run_review(&root, &script, "mixed");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);

    let reqs = read_jsonl(&run.requests);
    assert_eq!(reqs.len(), 2, "primary and docs-refuter passes expected");

    let skill_text = reqs[0]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["name"] == "docs-drift-review")
        .and_then(|skill| skill["text"].as_str())
        .expect("docs-drift-review skill text");
    assert!(
        skill_text.contains("Docs drift finder brief"),
        "finder companion reference missing from skill text:\n{skill_text}"
    );
    assert!(
        !skill_text.contains("Docs drift refuter brief"),
        "finder skill text must not carry refuter.md:\n{skill_text}"
    );
    assert!(
        !skill_text.contains("<this-skill-dir>"),
        "skill directory placeholder must resolve:\n{skill_text}"
    );
    let bundle_scan_dir = repo_root()
        .join("skills")
        .join("docs-drift-review")
        .join("scan-results")
        .display()
        .to_string();
    assert!(
        skill_text.contains("docs-drift-review/scan-results/docs-manifest.ndjson"),
        "scan path must keep the relative form:\n{skill_text}"
    );
    assert!(
        !skill_text.contains(&bundle_scan_dir),
        "scan path must not resolve under the bundle:\n{skill_text}"
    );
    for req in &reqs {
        let prompt = req["prompt"].as_str().unwrap();
        assert!(
            !prompt.contains(&bundle_scan_dir),
            "prompt must not name a scan-results path under the bundle:\n{prompt}"
        );
    }
    let primary_prompt = reqs[0]["prompt"].as_str().unwrap();
    assert!(
        primary_prompt.contains("`path:line: quote` entries, doc entry first, then the code entry"),
        "finder prompt must state the evidence format:\n{primary_prompt}"
    );

    let refuter_prompt = reqs[1]["prompt"].as_str().unwrap();
    assert!(
        refuter_prompt.contains("Docs drift refuter brief"),
        "refuter companion reference missing:\n{refuter_prompt}"
    );
    assert!(
        refuter_prompt.contains("Each `evidence` entry has the form `path:line: quote`, doc entry first, then the code entry"),
        "refuter prompt must state the evidence format:\n{refuter_prompt}"
    );
    assert!(
        !refuter_prompt.contains("Docs drift finder brief"),
        "refuter prompt must not carry finder.md:\n{refuter_prompt}"
    );
    for expected in [
        "\"id\":\"D1\"",
        "\"id\":\"D2\"",
        "README.md",
        "\"line\":5",
        "README.md:5: DOC_QUOTE",
        "src/lib.rs:3: CODE_QUOTE",
        "docs/guide.md:9: OTHER_QUOTE",
    ] {
        assert!(
            refuter_prompt.contains(expected),
            "refuter prompt missing {expected}:\n{refuter_prompt}"
        );
    }
    for forbidden in [
        "RATIONALE_TITLE",
        "RATIONALE_SUMMARY",
        "OTHER_TITLE",
        "OTHER_SUMMARY",
        "CODE_FINDING",
        "MUST_SURVIVE",
    ] {
        assert!(
            !refuter_prompt.contains(forbidden),
            "refuter prompt leaked {forbidden}:\n{refuter_prompt}"
        );
    }

    let result = read_result(&run.out_dir);
    let findings = result["findings"].as_array().unwrap();
    let ids: Vec<&str> = findings
        .iter()
        .map(|finding| finding["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["D1", "F1"], "{result}");
    assert_eq!(findings[0]["title"], "RATIONALE_TITLE");
    assert_eq!(findings[1]["summary"], "MUST_SURVIVE");
    assert_eq!(result["verdict"], "BLOCK", "{result}");
    assert_eq!(result["max_severity"], "critical", "{result}");
    assert_eq!(
        result["not_checked"],
        json!(["PRIMARY_NOT_CHECKED"]),
        "{result}"
    );
    let body = fs::read_to_string(run.out_dir.join("review-body.md")).unwrap();
    assert!(
        body.contains("## Summary\nMixed findings."),
        "primary review body must survive:\n{body}"
    );
    assert!(
        body.starts_with(concat!(
            "> [!NOTE]\n",
            "> A second check (`docs-refuter`) did not uphold the findings in this list. The review text below may still list them as open.\n",
            ">\n",
            "> - `OTHER_TITLE` in `docs/guide.md:9`\n",
            "\n",
            "## Summary\nMixed findings.",
        )),
        "harness note must name refuted candidates before the primary body:\n{body}"
    );
    assert!(
        !body.contains("Upheld D1 and refuted D2."),
        "refuter prose must not replace the primary body:\n{body}"
    );
}

#[test]
fn non_drift_markdown_finding_without_evidence_skips_the_refuter() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    write_route(&root);
    let primary = "## Summary\nBODY_OF_PRIMARY\n\n```opencode-review-result\n{\"merge_risk\": 4, \"max_severity\": \"high\", \"verdict\": \"FIX_BEFORE_MERGE\", \"findings\": [{\"id\": \"S1\", \"file\": \"skills/x/SKILL.md\", \"line\": 1, \"severity\": \"high\", \"title\": \"Prompt bug\", \"summary\": \"Step 3 tells the model to skip the check.\"}]}\n```\n";
    let script = write_script(&root, vec![json!({"text": primary})]);

    let run = run_review(&root, &script, "non-drift");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    let reqs = read_jsonl(&run.requests);
    assert_eq!(
        reqs.len(),
        1,
        "a Markdown finding without drift evidence must not reach the refuter"
    );
    let result = read_result(&run.out_dir);
    let ids: Vec<&str> = result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| finding["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["S1"], "{result}");
    assert_eq!(result["verdict"], "FIX_BEFORE_MERGE", "{result}");
    assert_eq!(result["max_severity"], "high", "{result}");
    let body = fs::read_to_string(run.out_dir.join("review-body.md")).unwrap();
    assert!(body.contains("BODY_OF_PRIMARY"), "{body}");
    assert!(
        !body.contains("did not uphold"),
        "a skipped refuter adds no body line:\n{body}"
    );
}

#[test]
fn renumbered_refuter_answer_keeps_primary_candidates_and_notes_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    write_route(&root);
    let primary = "## Summary\nBODY_OF_PRIMARY\n\n```opencode-review-result\n{\"merge_risk\": 3, \"max_severity\": \"medium\", \"verdict\": \"MERGE_WITH_CAUTION\", \"findings\": [{\"id\": \"D1\", \"file\": \"README.md\", \"line\": 1, \"severity\": \"medium\", \"title\": \"Doc drift\", \"summary\": \"Doc contradicts code.\", \"evidence\": [\"README.md:1: line1 changed\", \"src/x.rs:1: code\"]}]}\n```\n";
    let refuter = "## Summary\nBODY_OF_REFUTER\n\n```opencode-review-result\n{\"merge_risk\": 3, \"max_severity\": \"medium\", \"verdict\": \"MERGE_WITH_CAUTION\", \"findings\": [{\"id\": \"1\", \"file\": \"README.md\", \"line\": 1, \"severity\": \"medium\", \"title\": \"Refuter title\", \"summary\": \"Refuter summary.\"}]}\n```\n";
    let script = write_script(
        &root,
        vec![json!({"text": primary}), json!({"text": refuter})],
    );

    let run = run_review(&root, &script, "renumbered");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    let reqs = read_jsonl(&run.requests);
    assert_eq!(reqs.len(), 2);
    let result = read_result(&run.out_dir);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{result}");
    assert_eq!(findings[0]["id"], "D1", "{result}");
    assert_eq!(findings[0]["title"], "Doc drift", "{result}");
    assert_eq!(result["verdict"], "MERGE_WITH_CAUTION", "{result}");
    assert_eq!(result["max_severity"], "medium", "{result}");
    assert_eq!(
        result["not_checked"],
        json!(["docs-refuter ids did not match"]),
        "{result}"
    );
    let body = fs::read_to_string(run.out_dir.join("review-body.md")).unwrap();
    assert!(body.contains("BODY_OF_PRIMARY"), "{body}");
    assert!(
        !body.contains("did not uphold"),
        "a fail-open answer must not add a refuted line:\n{body}"
    );
    assert!(!body.contains("BODY_OF_REFUTER"), "{body}");
}

#[test]
fn primary_filters_run_before_refuter_same_as_when_refuter_is_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    write_route(&root);
    let repo = root.join("repo");
    init(&repo);
    fs::write(repo.join("README.md"), "line1\nline2\n").unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/untouched.rs"), "fn keep() {}\n").unwrap();
    let base = commit(&repo, &[], "base");
    fs::write(repo.join("README.md"), "line1 changed\nline2\n").unwrap();
    let head = commit(
        &repo,
        &[("README.md", Some("line1 changed\nline2\n"))],
        "head",
    );

    let doc = json!({"id": "D1", "file": "README.md", "line": 1, "severity": "medium", "title": "Doc drift", "summary": "Doc contradicts code.", "evidence": ["README.md:1: line1 changed", "src/untouched.rs:1: fn keep() {}"]});
    let out_low = json!({"id": "F-out-low", "file": "src/untouched.rs", "line": 1, "severity": "low", "title": "Out low", "summary": "Outside the diff, low."});
    let crit = json!({"id": "F-crit", "file": "README.md.rs", "line": 1, "severity": "critical", "title": "Crit", "summary": "Critical code finding."});
    let primary_a = format!(
        "## Summary\nBODY_OF_PRIMARY\n\n```opencode-review-result\n{}\n```\n",
        json!({"merge_risk": 5, "max_severity": "critical", "verdict": "BLOCK", "not_checked": ["PRIMARY_NOT_CHECKED"], "findings": [doc, out_low, crit]})
    );
    let refuter = format!(
        "## Summary\nBODY_OF_REFUTER\n\n```opencode-review-result\n{}\n```\n",
        json!({"merge_risk": 2, "max_severity": "medium", "verdict": "MERGE_WITH_NOTES", "findings": [{"id": "D1", "file": "README.md", "line": 1, "severity": "medium", "title": "Refuter title", "summary": "Refuter summary."}]})
    );
    let script_a = write_script(
        &root,
        vec![json!({"text": primary_a}), json!({"text": refuter})],
    );
    let run_a = run_review_with_args(
        &root,
        &script_a,
        "filters-a",
        &[
            "--repo".as_ref(),
            repo.as_os_str(),
            "--base".as_ref(),
            std::ffi::OsStr::new(base.as_str()),
            "--head".as_ref(),
            std::ffi::OsStr::new(head.as_str()),
        ],
    );
    assert_eq!(run_a.output.status.code(), Some(0), "{}", run_a.stderr);
    assert_eq!(read_jsonl(&run_a.requests).len(), 2);
    let result_a = read_result(&run_a.out_dir);
    let ids_a: Vec<&str> = result_a["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| finding["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids_a, vec!["D1", "F-out-low", "F-crit"], "{result_a}");
    for id in ["F-out-low", "F-crit"] {
        let finding = result_a["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["id"] == id)
            .unwrap();
        assert!(
            finding["summary"]
                .as_str()
                .unwrap()
                .starts_with("[outside-diff] "),
            "in-diff must mark the surviving {id} finding:\n{finding}"
        );
    }
    assert_eq!(result_a["findings"][0]["summary"], "Doc contradicts code.");
    assert_eq!(result_a["verdict"], "BLOCK", "{result_a}");
    assert_eq!(result_a["max_severity"], "critical", "{result_a}");
    assert_eq!(
        result_a["not_checked"],
        json!(["PRIMARY_NOT_CHECKED"]),
        "{result_a}"
    );
    assert_eq!(dropped_map(&run_a.events)["in-diff"], 0);
    let body_a = fs::read_to_string(run_a.out_dir.join("review-body.md")).unwrap();
    assert!(body_a.contains("BODY_OF_PRIMARY"), "{body_a}");
    assert!(
        !body_a.contains("did not uphold"),
        "an all-upheld answer must not add a refuted line:\n{body_a}"
    );
    assert!(!body_a.contains("BODY_OF_REFUTER"), "{body_a}");

    let primary_b = format!(
        "## Summary\nBODY_OF_PRIMARY\n\n```opencode-review-result\n{}\n```\n",
        json!({"merge_risk": 5, "max_severity": "critical", "verdict": "BLOCK", "findings": [out_low, crit]})
    );
    let script_b = write_script(&root, vec![json!({"text": primary_b})]);
    let run_b = run_review_with_args(
        &root,
        &script_b,
        "filters-b",
        &[
            "--repo".as_ref(),
            repo.as_os_str(),
            "--base".as_ref(),
            std::ffi::OsStr::new(base.as_str()),
            "--head".as_ref(),
            std::ffi::OsStr::new(head.as_str()),
        ],
    );
    assert_eq!(run_b.output.status.code(), Some(0), "{}", run_b.stderr);
    assert_eq!(
        read_jsonl(&run_b.requests).len(),
        1,
        "no candidate means the refuter is skipped"
    );
    let result_b = read_result(&run_b.out_dir);
    assert_eq!(
        result_b["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|finding| finding["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["F-out-low", "F-crit"],
        "{result_b}"
    );
    for finding in result_b["findings"].as_array().unwrap() {
        assert!(
            finding["summary"]
                .as_str()
                .unwrap()
                .starts_with("[outside-diff] "),
            "{finding}"
        );
    }
    assert_eq!(dropped_map(&run_b.events)["in-diff"], 0);
}

#[test]
fn base_commit_bundle_loads_references_by_directory_and_skips_unloaded_skill_references() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    write_route(&root);
    let repo = root.join("repo");
    init(&repo);
    let base_files: Vec<(&str, Option<&str>)> = vec![
        (
            "workflows/docs.json",
            Some(
                r#"{"api": 1, "name": "docs", "agent": "docs-reviewer", "subagents": ["docs-refuter"], "model_tier": "light", "skills": ["docs-drift-review"]}"#,
            ),
        ),
        (
            "agents/docs-reviewer.md",
            Some("---\napi: 1\nmode: primary\n---\nReviewer body.\n"),
        ),
        (
            "agents/docs-refuter.md",
            Some("---\napi: 1\nmode: subagent\n---\nRefuter body.\n"),
        ),
        (
            "skills/docs-drift-dir/SKILL.md",
            Some(
                "---\napi: 1\nname: docs-drift-review\n---\nRun `<this-skill-dir>/scripts/quote_check.py`.\n",
            ),
        ),
        (
            "skills/docs-drift-dir/references/finder.md",
            Some("BASE_FINDER_MARKER\n"),
        ),
        (
            "skills/docs-drift-dir/references/refuter.md",
            Some("BASE_REFUTER_MARKER\n"),
        ),
        (
            "skills/orphan/references/notes.md",
            Some("ORPHAN_REFERENCE_MARKER\n"),
        ),
        (
            "skills/merge-risk/SKILL.md",
            Some("---\napi: 1\nname: merge-risk\n---\nRisk rules.\n"),
        ),
    ];
    let base = commit(&repo, &base_files, "base bundle");
    fs::write(repo.join("README.md"), "head change\n").unwrap();
    fs::write(
        repo.join("skills/docs-drift-dir/references/finder.md"),
        "HEAD_FINDER_MARKER\n",
    )
    .unwrap();
    let head = commit(
        &repo,
        &[
            ("README.md", Some("head change\n")),
            (
                "skills/docs-drift-dir/references/finder.md",
                Some("HEAD_FINDER_MARKER\n"),
            ),
        ],
        "head",
    );

    let clean = "## Summary\nClean.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"max_severity\": \"none\", \"verdict\": \"CLEAN\", \"findings\": []}\n```\n";
    let script = write_script(&root, vec![json!({"text": clean})]);
    let run = run_review_with_args(
        &root,
        &script,
        "base-bundle",
        &[
            "--bundle-dir".as_ref(),
            repo.as_os_str(),
            "--repo".as_ref(),
            repo.as_os_str(),
            "--base".as_ref(),
            std::ffi::OsStr::new(base.as_str()),
            "--head".as_ref(),
            std::ffi::OsStr::new(head.as_str()),
        ],
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr);
    assert!(
        run.stderr.contains("skills/orphan/references/notes.md")
            && run
                .stderr
                .contains("no skill loaded from directory `orphan`; skipping"),
        "orphan reference file must warn and skip:\n{}",
        run.stderr
    );
    let reqs = read_jsonl(&run.requests);
    assert_eq!(reqs.len(), 1);
    let skill_text = reqs[0]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["name"] == "docs-drift-review")
        .and_then(|skill| skill["text"].as_str())
        .expect("docs-drift-review skill text");
    assert!(
        skill_text.contains("BASE_FINDER_MARKER"),
        "reference text must come from the base commit:\n{skill_text}"
    );
    assert!(
        !skill_text.contains("HEAD_FINDER_MARKER"),
        "PR-head reference text must not apply:\n{skill_text}"
    );
    assert!(
        !skill_text.contains("BASE_REFUTER_MARKER"),
        "finder skill text must not carry refuter.md:\n{skill_text}"
    );
    assert!(
        skill_text.contains("<this-skill-dir>"),
        "base-commit bundle has no on-disk skills root:\n{skill_text}"
    );
}
