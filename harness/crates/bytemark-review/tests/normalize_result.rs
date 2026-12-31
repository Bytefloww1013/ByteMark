use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_bytemark-review")
}

fn repo_fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tests/fixtures")
        .join(path)
}

#[test]
fn harness_fixture_writes_compact_normalized_json() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("result.json");
    let result = Command::new(binary())
        .args([
            "--normalize-result",
            "--result-kind",
            "harness",
            "--door",
            "one-way-door",
            "--input",
        ])
        .arg(repo_fixture("harness/result.json"))
        .arg("--output")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let text = fs::read_to_string(&output).unwrap();
    assert!(text.ends_with('\n'));
    let body = text.trim_end();
    assert_eq!(body.lines().count(), 1, "{text}");
    assert!(!body.contains(": "), "{text}");
    let normalized: Value = serde_json::from_str(body).unwrap();
    assert_eq!(normalized["merge_risk"], 4);
    assert_eq!(normalized["verdict"], "FIX_BEFORE_MERGE");
    assert_eq!(
        normalized["guardrail_notes"],
        serde_json::json!([
            "Raised Merge Risk to 4 because this one-way-door change has an unproven Blast Radius safety fact."
        ])
    );
    assert!(normalized.get("schema_version").is_none());
    assert!(normalized.get("shell").is_none());
}

#[test]
fn opencode_result_normalizes_and_invalid_inputs_fail() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.json");
    let output = dir.path().join("out/result.json");
    fs::write(
        &input,
        r#"{"merge_risk":1,"blast_radius":{"proof_step":5,"proven":true},"findings":[]}"#,
    )
    .unwrap();
    let result = Command::new(binary())
        .args([
            "--normalize-result",
            "--result-kind",
            "opencode",
            "--door",
            "one-way-door",
            "--shell",
            "denied:sandbox",
            "--input",
        ])
        .arg(&input)
        .arg("--output")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let normalized: Value = serde_json::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
    assert_eq!(normalized["merge_risk"], 3);
    assert_eq!(normalized["blast_radius"]["proof_step"], 3);
    assert_eq!(normalized["verdict"], "MERGE_WITH_CAUTION");

    let invalid = dir.path().join("invalid.json");
    let bad_output = dir.path().join("bad.json");
    fs::write(
        &invalid,
        r#"{"merge_risk":1,"findings":[{"id":"F1","file":"a.rs","severity":"low","title":"T"}]}"#,
    )
    .unwrap();
    let result = Command::new(binary())
        .args([
            "--normalize-result",
            "--result-kind",
            "opencode",
            "--door",
            "unspecified",
            "--shell",
            "on",
            "--input",
        ])
        .arg(&invalid)
        .arg("--output")
        .arg(&bad_output)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!bad_output.exists());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("schema"), "{stderr}");
}

#[test]
fn harness_envelope_errors_return_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.json");
    let output = dir.path().join("out.json");
    for raw in [
        r#"{"schema_version":true,"shell":{"state":"on"},"merge_risk":1}"#,
        r#"{"schema_version":1.0,"shell":{"state":"on"},"merge_risk":1}"#,
        r#"{"schema_version":1,"merge_risk":1}"#,
        r#"{"schema_version":1,"shell":{"state":"denied","reason":"manual"},"merge_risk":1}"#,
    ] {
        fs::write(&input, raw).unwrap();
        let result = Command::new(binary())
            .args([
                "--normalize-result",
                "--result-kind",
                "harness",
                "--door",
                "unspecified",
                "--input",
            ])
            .arg(&input)
            .arg("--output")
            .arg(&output)
            .output()
            .unwrap();
        assert!(!result.status.success(), "{raw}");
        assert!(!output.exists(), "{raw}");
    }
}

#[test]
fn guardrail_inputs_are_required_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.json");
    let output = dir.path().join("out.json");
    fs::write(&input, r#"{"merge_risk":1,"findings":[]}"#).unwrap();

    for (args, expected) in [
        (
            vec![
                "--normalize-result",
                "--result-kind",
                "opencode",
                "--shell",
                "on",
            ],
            "--door",
        ),
        (
            vec!["--normalize-result", "--result-kind", "harness"],
            "--door",
        ),
        (
            vec![
                "--normalize-result",
                "--result-kind",
                "opencode",
                "--door",
                "unspecified",
            ],
            "--shell",
        ),
        (
            vec![
                "--normalize-result",
                "--result-kind",
                "harness",
                "--door",
                "unspecified",
                "--shell",
                "denied:operator",
            ],
            "`--shell` applies only to `--result-kind opencode`",
        ),
    ] {
        let result = Command::new(binary())
            .args(&args)
            .arg("--input")
            .arg(&input)
            .arg("--output")
            .arg(&output)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2), "{args:?}");
        assert!(!output.exists(), "{args:?}");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }
}
