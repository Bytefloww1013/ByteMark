//! End-to-end regressions for #130: bundled `docs-drift-review` references, dynamic
//! `docs-refuter` attachment, zero-candidate skip, rationale stripping, and preserving primary
//! non-document findings.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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

fn run_review(root: &Path, script: &Path, name: &str) -> (std::process::Output, PathBuf, PathBuf) {
    let out_dir = root.join(format!("out-{name}"));
    let events = root.join(format!("events-{name}.jsonl"));
    let requests = root.join(format!("requests-{name}.jsonl"));
    let out = Command::new(BIN)
        .arg("--out-dir")
        .arg(&out_dir)
        .args(["--provider", "fake", "--fake-script"])
        .arg(script)
        .arg("--fake-events")
        .arg(&events)
        .arg("--fake-requests")
        .arg(&requests)
        .arg("--route")
        .arg(root.join("route.json"))
        .arg("--bundle-dir")
        .arg(repo_root())
        .output()
        .unwrap();
    (out, out_dir, requests)
}

#[test]
fn docs_route_skips_docs_refuter_when_primary_has_zero_doc_findings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    write_route(&root);
    let clean_answer = "## Summary\nClean.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"max_severity\": \"none\", \"verdict\": \"CLEAN\", \"findings\": []}\n```\n";
    let script = root.join("script.json");
    fs::write(
        &script,
        json!({"turns": [{"text": clean_answer}]}).to_string(),
    )
    .unwrap();

    let (out, out_dir, requests) = run_review(&root, &script, "skip");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let reqs = read_jsonl(&requests);
    assert_eq!(
        reqs.len(),
        1,
        "docs-refuter must not run on zero candidates"
    );
    let result: Value =
        serde_json::from_str(&fs::read_to_string(out_dir.join("result.json")).unwrap()).unwrap();
    assert_eq!(result["findings"].as_array().unwrap().len(), 0, "{result}");
}

#[test]
fn docs_route_loads_references_strips_rationale_and_keeps_non_doc_findings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    write_route(&root);
    let primary = "## Summary\nMixed findings.\n\n```opencode-review-result\n{\"merge_risk\": 4, \"max_severity\": \"critical\", \"verdict\": \"BLOCK\", \"findings\": [{\"id\": \"D1\", \"file\": \"README.md\", \"line\": 5, \"severity\": \"medium\", \"title\": \"RATIONALE_TITLE\", \"summary\": \"RATIONALE_SUMMARY\", \"evidence\": [\"DOC_QUOTE\", \"CODE_QUOTE\"]}, {\"id\": \"D2\", \"file\": \"docs/guide.md\", \"line\": 9, \"severity\": \"low\", \"title\": \"OTHER_TITLE\", \"summary\": \"OTHER_SUMMARY\", \"evidence\": [\"OTHER_QUOTE\"]}, {\"id\": \"F1\", \"file\": \"src/lib.rs\", \"line\": 3, \"severity\": \"critical\", \"title\": \"CODE_FINDING\", \"summary\": \"MUST_SURVIVE\"}]}\n```\n";
    let refuter = "## Summary\nUpheld D1 and refuted D2.\n\n```opencode-review-result\n{\"merge_risk\": 2, \"max_severity\": \"medium\", \"verdict\": \"MERGE_WITH_NOTES\", \"findings\": [{\"id\": \"D1\", \"file\": \"README.md\", \"line\": 5, \"severity\": \"medium\", \"title\": \"Refuter title\", \"summary\": \"Refuter summary.\"}]}\n```\n";
    let script = root.join("script.json");
    fs::write(
        &script,
        json!({"turns": [{"text": primary}, {"text": refuter}]}).to_string(),
    )
    .unwrap();

    let (out, out_dir, requests) = run_review(&root, &script, "mixed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    let reqs = read_jsonl(&requests);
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
        !skill_text.contains("<this-skill-dir>"),
        "skill directory placeholder must resolve:\n{skill_text}"
    );

    let refuter_prompt = reqs[1]["prompt"].as_str().unwrap();
    assert!(
        refuter_prompt.contains("Docs drift refuter brief"),
        "refuter companion reference missing:\n{refuter_prompt}"
    );
    for expected in [
        "\"id\":\"D1\"",
        "\"id\":\"D2\"",
        "README.md",
        "\"line\":5",
        "DOC_QUOTE",
        "CODE_QUOTE",
        "OTHER_QUOTE",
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

    let result: Value =
        serde_json::from_str(&fs::read_to_string(out_dir.join("result.json")).unwrap()).unwrap();
    let findings = result["findings"].as_array().unwrap();
    let ids: Vec<&str> = findings
        .iter()
        .map(|finding| finding["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["D1", "F1"], "{result}");
    assert_eq!(findings[0]["title"], "RATIONALE_TITLE");
    assert_eq!(findings[1]["summary"], "MUST_SURVIVE");
}
