//! Tests for the review-engine seam and its executable `bytemark-review engine` interface.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("resolve ByteMark repository root")
}

fn run_engine(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(BIN);
    command.arg("engine").args(args).env_clear();
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run bytemark-review engine")
}

fn json_output(output: &Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("engine command prints JSON")
}

fn text_output(output: &Output) -> String {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8")
}

fn write_route(dir: &std::path::Path) -> PathBuf {
    let route = dir.join("route.json");
    fs::write(
        &route,
        json!({
            "skip": false,
            "primary_workflow": "default",
            "door": "one-way-door",
            "model_tier": "default",
            "pr_number": 7,
            "pr_title": "Fix the shared review rules",
            "base_ref": "main",
            "head_sha": "abc123",
            "labels": ["feature", "one-way-door"],
            "skills": ["merge-risk", "blast-radius"],
            "matched_workflows": ["default"],
            "prompt_focus": "Focus on the shared review rules.",
            "review_mode": "initial",
            "linked_issues": [{
                "number": 303,
                "title": "One engine seam",
                "body": "Put engine policy behind one Rust seam.",
                "labels": ["one-way-door"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    route
}

#[test]
fn engine_parse_is_strict_and_defaults_to_opencode() {
    let output = run_engine(&["parse"], &[]);
    assert_eq!(json_output(&output), json!({"engine": "opencode"}));

    let output = run_engine(&["parse"], &[("ENGINE", "harness")]);
    assert_eq!(json_output(&output), json!({"engine": "harness"}));

    let output = run_engine(&["parse", "--engine", "harness"], &[]);
    assert_eq!(json_output(&output), json!({"engine": "harness"}));

    for bad in ["bogus", " harness ", "opencode ", " ", ""] {
        let output = run_engine(&["parse", "--engine", bad], &[]);
        assert_eq!(output.status.code(), Some(2), "{bad:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Invalid engine"), "{stderr}");
        assert!(stderr.contains("opencode, harness"), "{stderr}");
    }

    let output = run_engine(&["parse"], &[("ENGINE", "")]);
    assert_eq!(output.status.code(), Some(2), "explicit empty ENGINE fails");
}

#[test]
fn engine_warnings_expose_classification_and_summary_for_both_engines() {
    let output = run_engine(
        &["warnings", "--engine", "harness"],
        &[
            ("INPUT_ALLOW_UNSANDBOXED_BASH", "true"),
            ("INPUT_OPENCODE_VERSION", "2.4.5"),
            ("INPUT_CUSTOM_PROMPT", "be strict"),
            ("INPUT_OPERATOR_CONFIG_FILE", "operator.yaml"),
        ],
    );
    let value = json_output(&output);
    assert_eq!(value["engine"], "harness");
    assert_eq!(
        value["warnings"],
        json!([
            "Input 'custom-prompt' only applies to engine 'opencode' and is ignored when engine is 'harness'.",
            "Input 'allow-unsandboxed-bash' only applies to engine 'opencode' and is ignored when engine is 'harness'."
        ])
    );
    assert_eq!(
        value["annotations"][0],
        "::warning::Input 'custom-prompt' only applies to engine 'opencode' and is ignored when engine is 'harness'."
    );
    assert_eq!(
        value["summary"],
        "### ByteMark engine warnings (`engine: harness`)\n\n- Input 'custom-prompt' only applies to engine 'opencode' and is ignored when engine is 'harness'.\n- Input 'allow-unsandboxed-bash' only applies to engine 'opencode' and is ignored when engine is 'harness'.\n\n"
    );

    let output = run_engine(
        &["warnings", "--engine", "opencode"],
        &[("INPUT_OPERATOR_CONFIG_FILE", "operator.yaml")],
    );
    let value = json_output(&output);
    assert_eq!(
        value["warnings"],
        json!([
            "Input 'operator-config-file' only applies to engine 'harness' and is ignored when engine is 'opencode'."
        ])
    );
    assert_eq!(
        value["summary"],
        "### ByteMark engine warnings (`engine: opencode`)\n\n- Input 'operator-config-file' only applies to engine 'harness' and is ignored when engine is 'opencode'.\n\n"
    );

    let output = run_engine(
        &["warnings", "--engine", "opencode"],
        &[("INPUT_OPERATOR_CONFIG_FILE", "")],
    );
    let value = json_output(&output);
    assert_eq!(value["warnings"], json!([]));
    assert_eq!(value["summary"], Value::Null);
}

#[test]
fn engine_policy_exposes_classification_tier_order_and_result_line_policy() {
    for (engine, lines, needs_head_diff, needs_line_map, fallback) in [
        (
            "opencode",
            "checkout",
            true,
            true,
            json!("opencode/deepseek-v4.1-flash-free#max"),
        ),
        ("harness", "head", false, false, Value::Null),
    ] {
        let output = run_engine(&["policy", "--engine", engine], &[]);
        let value = json_output(&output);
        assert_eq!(value["engine"], engine);
        assert_eq!(value["default_engine"], "opencode");
        assert_eq!(value["shared_inputs"].as_array().unwrap().len(), 36);
        assert_eq!(value["opencode_only_inputs"].as_array().unwrap().len(), 13);
        assert_eq!(value["harness_only_inputs"].as_array().unwrap().len(), 1);
        assert_eq!(
            value["tier_chain_inputs"]["critical"],
            json!([
                "critical-model",
                "critical-fallback-model",
                "default-fallback-model",
                "last-fallback-model"
            ])
        );
        assert_eq!(
            value["tier_chain_inputs"]["default"],
            json!([
                "default-model",
                "default-fallback-model",
                "last-fallback-model"
            ])
        );
        assert_eq!(
            value["tier_chain_inputs"]["light"],
            json!([
                "light-model",
                "default-fallback-model",
                "default-model",
                "last-fallback-model"
            ])
        );
        assert_eq!(value["result_lines"], lines);
        assert_eq!(value["needs_head_diff"], needs_head_diff);
        assert_eq!(value["needs_line_map"], needs_line_map);
        assert_eq!(value["head_diff_suffix"], ".head");
        assert_eq!(value["line_map_suffix"], ".lines");
        assert_eq!(value["last_fallback_when_empty"], fallback);
    }
}

#[test]
fn engine_chains_use_one_tier_order_and_opencode_only_last_fallback() {
    let output = run_engine(
        &["chains", "--engine", "opencode"],
        &[("ANTHROPIC_API_KEY", "a"), ("OPENCODE_API_KEY", "o")],
    );
    let value = json_output(&output);
    assert_eq!(
        value["chains"]["critical"],
        json!([
            "anthropic/claude-opus-5-5#high",
            "opencode-go/deepseek-v4.1-flash#max",
            "opencode/deepseek-v4.1-flash-free#max"
        ])
    );
    assert_eq!(
        value["chains"]["default"],
        json!([
            "anthropic/claude-sonnet-5-5#high",
            "opencode-go/deepseek-v4.1-flash#max",
            "opencode/deepseek-v4.1-flash-free#max"
        ])
    );
    assert_eq!(
        value["chains"]["light"],
        json!([
            "opencode-go/deepseek-v4.1-flash#max",
            "anthropic/claude-sonnet-5-5#high",
            "opencode/deepseek-v4.1-flash-free#max"
        ])
    );

    let output = run_engine(&["chains", "--engine", "harness"], &[]);
    let value = json_output(&output);
    assert_eq!(
        value["chains"]["critical"],
        json!([
            "anthropic/claude-opus-5-5#high",
            "opencode-go/deepseek-v4.1-flash#max"
        ])
    );
    assert_eq!(
        value["chains"]["default"],
        json!([
            "anthropic/claude-sonnet-5-5#high",
            "opencode-go/deepseek-v4.1-flash#max"
        ])
    );
    assert_eq!(
        value["chains"]["light"],
        json!([
            "opencode-go/deepseek-v4.1-flash#max",
            "anthropic/claude-sonnet-5-5#high"
        ])
    );

    let output = run_engine(
        &["chains", "--engine", "opencode"],
        &[
            ("ANTHROPIC_API_KEY", "a"),
            ("OPENCODE_API_KEY", "o"),
            ("LAST_FALLBACK_MODEL", "opencode/gpt-5#high"),
            ("DEFAULT_FALLBACK_MODEL", "opencode-go/glm-5.3#max"),
        ],
    );
    let value = json_output(&output);
    assert_eq!(
        value["chains"]["default"],
        json!([
            "anthropic/claude-sonnet-5-5#high",
            "opencode-go/glm-5.3#max",
            "opencode/gpt-5#high"
        ])
    );

    let output = run_engine(
        &["chains", "--engine", "harness"],
        &[("LAST_FALLBACK_MODEL", "opencode/gpt-5#high")],
    );
    let value = json_output(&output);
    assert_eq!(
        value["chains"]["default"],
        json!([
            "anthropic/claude-sonnet-5-5#high",
            "opencode-go/deepseek-v4.1-flash#max",
            "opencode/gpt-5#high"
        ])
    );

    let output = run_engine(
        &["chains", "--engine", "harness", "--tier", "default"],
        &[("DEFAULT_MODEL", "bad model")],
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Invalid model identifier 'bad model' in Action inputs."),
        "{stderr}"
    );
}

#[test]
fn engine_repo_config_policy_and_warnings() {
    let output = run_engine(
        &[
            "repo-config",
            "--engine",
            "harness",
            "--source",
            "head",
            "--pr-author",
            "trusted",
            "--pr-from",
            "same-repo",
            "--assoc",
            "OWNER",
        ],
        &[],
    );
    let value = json_output(&output);
    assert_eq!(value["side"], "base");
    assert_eq!(
        value["warnings"],
        json!([
            "Input 'repo-config-source: head' has no effect when engine is 'harness'. ByteMark reads repo-config-path from the base commit. The Action does not pass this input to the harness, whose own repo-config-source key is set in operator-config-file."
        ])
    );

    let output = run_engine(
        &["repo-config", "--engine", "harness", "--source", "base"],
        &[],
    );
    assert_eq!(json_output(&output)["warnings"], json!([]));
    assert_eq!(json_output(&output)["side"], "base");

    let output = run_engine(
        &[
            "repo-config",
            "--engine",
            "opencode",
            "--source",
            "head",
            "--pr-author",
            "trusted",
            "--pr-from",
            "same-repo",
            "--assoc",
            "OWNER",
        ],
        &[],
    );
    let value = json_output(&output);
    assert_eq!(value["side"], "head");
    assert_eq!(value["warnings"], json!([]));

    let output = run_engine(
        &[
            "repo-config",
            "--engine",
            "opencode",
            "--source",
            "head",
            "--base-sha-override",
            "--pr-author",
            "trusted",
            "--pr-from",
            "same-repo",
            "--assoc",
            "OWNER",
        ],
        &[],
    );
    let value = json_output(&output);
    assert_eq!(value["side"], "base");
    assert_eq!(value["warnings"], json!([]));

    let output = run_engine(
        &[
            "repo-config",
            "--engine",
            "opencode",
            "--source",
            "head",
            "--pr-author",
            "untrusted",
            "--pr-from",
            "fork",
            "--assoc",
            "",
        ],
        &[],
    );
    let value = json_output(&output);
    assert_eq!(value["side"], "base");
    assert_eq!(
        value["warnings"],
        json!([
            "Input 'repo-config-source' is 'head', but the PR author is not trusted (author association NONE) and the pull request is from a fork, so ByteMark reads repo config from the base commit."
        ])
    );
}

#[test]
fn engine_finalize_descriptions_cover_engine_and_outcome_cases() {
    let output = run_engine(
        &[
            "finalize",
            "--engine",
            "harness",
            "--run-outcome",
            "failure",
            "--review-started",
            "unknown",
        ],
        &[],
    );
    assert_eq!(
        json_output(&output)["description"],
        "ByteMark review engine stopped before it recorded a model attempt. See the job log."
    );

    let output = run_engine(
        &[
            "finalize",
            "--engine",
            "harness",
            "--run-outcome",
            "failure",
            "--review-started",
            "false",
        ],
        &[],
    );
    assert_eq!(
        json_output(&output)["description"],
        "ByteMark review engine could not start. See the job log."
    );

    let output = run_engine(
        &[
            "finalize",
            "--engine",
            "opencode",
            "--run-outcome",
            "failure",
            "--review-started",
            "unknown",
        ],
        &[],
    );
    assert_eq!(
        json_output(&output)["description"],
        "ByteMark review failed across all model tiers."
    );

    let output = run_engine(
        &[
            "finalize",
            "--engine",
            "harness",
            "--post-outcome",
            "failure",
        ],
        &[],
    );
    assert_eq!(
        json_output(&output)["description"],
        "ByteMark review finished but failed while posting the review."
    );

    let output = run_engine(
        &[
            "finalize",
            "--engine",
            "harness",
            "--job-status",
            "cancelled",
        ],
        &[],
    );
    assert_eq!(
        json_output(&output)["description"],
        "ByteMark review was cancelled before completion."
    );
}

#[test]
fn engine_prompt_exposes_shared_rules_and_engine_specific_sections() {
    let tmp = tempfile::tempdir().unwrap();
    let route = write_route(tmp.path());
    let route_str = route.to_str().unwrap();
    let schema = plugin_schema::SCHEMA_TEXT;
    let shared_result = plugin_markdown::render_result_block_section(schema).unwrap();

    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route_str,
            "--skills-dir",
            "/tmp/isolated/.config/opencode/skills",
        ],
        &[],
    );
    let opencode_prompt = text_output(&output);
    assert!(
        opencode_prompt.contains("## Pull request context"),
        "{opencode_prompt}"
    );
    assert!(
        opencode_prompt.contains("- PR: #7 (Fix the shared review rules)"),
        "{opencode_prompt}"
    );
    assert!(
        opencode_prompt.contains("Inspect the PR diff using local git commands"),
        "{opencode_prompt}"
    );
    assert!(
        opencode_prompt.contains("## Workflow focus\nFocus on the shared review rules."),
        "{opencode_prompt}"
    );
    assert!(
        opencode_prompt.contains("### Issue #303: One engine seam"),
        "{opencode_prompt}"
    );
    assert!(
        !opencode_prompt.contains("## Review profile"),
        "{opencode_prompt}"
    );

    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route_str,
            "--skills-dir",
            "/tmp/isolated/.config/opencode/skills",
            "--bash-denied",
            "--custom-prompt",
            "Keep it short.",
        ],
        &[],
    );
    let denied_prompt = text_output(&output);
    assert!(
        denied_prompt.contains(plugin_markdown::shell_denied_floor_text().as_str()),
        "{denied_prompt}"
    );
    assert!(
        denied_prompt.contains("Bash is denied for this review and no PR patch is available."),
        "{denied_prompt}"
    );
    assert!(
        denied_prompt.contains("## Additional repository instructions\nKeep it short."),
        "{denied_prompt}"
    );
    assert!(
        !denied_prompt.contains("Inspect the PR diff using local git commands"),
        "{denied_prompt}"
    );

    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route_str,
            "--skills-dir",
            "/tmp/isolated/.config/opencode/skills",
            "--bash-denied",
            "--patch-path",
            "/tmp/pr.diff",
        ],
        &[],
    );
    let patch_prompt = text_output(&output);
    assert!(
        patch_prompt.contains("Read the PR patch at `/tmp/pr.diff` with the read tool"),
        "{patch_prompt}"
    );
    assert!(patch_prompt.contains("cut at 512 KiB"), "{patch_prompt}");

    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "harness",
            "--route",
            route_str,
            "--bundle-dir",
            repo_root().to_str().unwrap(),
        ],
        &[],
    );
    let harness_prompt = text_output(&output);
    assert!(
        harness_prompt.contains("## Review profile"),
        "{harness_prompt}"
    );
    assert!(
        harness_prompt.contains(
            "1. Inspect the PR diff and changed files using the available read-only tools. Never modify files."
        ),
        "{harness_prompt}"
    );
    assert!(
        harness_prompt.contains("2. Follow EVERY active skill loaded for this pass."),
        "{harness_prompt}"
    );
    assert!(
        !harness_prompt.contains("## Pull request context"),
        "{harness_prompt}"
    );
    assert!(
        !harness_prompt.contains("local git commands"),
        "{harness_prompt}"
    );

    for prompt in [&opencode_prompt, &harness_prompt] {
        assert!(
            prompt.contains(plugin_markdown::WRITING_STYLE_SECTION),
            "missing writing style"
        );
        assert!(
            prompt.contains(plugin_markdown::OUTPUT_FORMAT_SECTION),
            "missing output format"
        );
        assert!(
            prompt.contains(plugin_markdown::REQUIRED_PROCESS_SHARED_RULES),
            "missing shared steps"
        );
        assert!(
            prompt.contains(&shared_result),
            "missing shared result block"
        );
        assert!(
            prompt.contains(
                "## Door classification: ONE-WAY-DOOR (irreversible or hard to roll back)"
            )
        );
        assert!(prompt.contains("Treat this PR as high-consequence."));
    }

    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route_str,
            "--skills-dir",
            "/tmp/isolated/.config/opencode/skills",
        ],
        &[],
    );
    let opencode_prompt = text_output(&output);
    assert!(opencode_prompt.contains(plugin_markdown::shell_on_floor_text().as_str()));
    assert!(harness_prompt.contains("at least 4 when the shell is on"));
    assert!(harness_prompt.contains("at least 3 when the shell is denied for any reason"));
    assert_eq!(plugin_markdown::ONE_WAY_DOOR_FLOOR as u32, 4);
    assert_eq!(plugin_markdown::DENIED_ONE_WAY_DOOR_FLOOR as u32, 3);
}
