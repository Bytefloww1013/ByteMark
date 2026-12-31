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

    let patch_dir = tempfile::tempdir().unwrap();
    let patch_file = patch_dir.path().join("shared-pr.diff");
    fs::write(&patch_file, "diff --git a/a b/a\n").unwrap();
    let patch_path = patch_file.to_str().unwrap();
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
            patch_path,
        ],
        &[],
    );
    let patch_prompt = text_output(&output);
    assert!(
        patch_prompt.contains(&format!(
            "Read the PR patch at `{patch_path}` with the read tool"
        )),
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
            prompt.contains(
                "## Door classification: ONE-WAY-DOOR (irreversible or hard to roll back)"
            )
        );
        assert!(prompt.contains("Treat this PR as high-consequence."));
    }
    assert!(
        harness_prompt.contains(&shared_result),
        "missing harness result block"
    );
    assert!(opencode_prompt.contains("matching this schema:\n\n```opencode-review-result\n"));
    assert!(!opencode_prompt.contains("shared result-block schema"));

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
    assert_eq!(plugin_markdown::DENIED_PROOF_STEP_CEILING as u32, 3);
}

const GOLDEN_SKILLS_DIR: &str =
    "/tmp/bytemark-engine-prompt-golden/isolated/.config/opencode/skills";

fn fixture_dir() -> PathBuf {
    repo_root().join("harness/crates/bytemark-review/tests/fixtures/engine")
}

fn read_fixture_text(name: &str) -> String {
    fs::read_to_string(fixture_dir().join(name))
        .unwrap_or_else(|e| panic!("read fixture {name}: {e}"))
}

#[test]
fn opencode_initial_prompt_matches_python_golden() {
    let route = fixture_dir().join("opencode-initial.route.json");
    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route.to_str().unwrap(),
            "--skills-dir",
            GOLDEN_SKILLS_DIR,
        ],
        &[],
    );
    assert_eq!(
        text_output(&output),
        read_fixture_text("opencode-initial.golden.txt")
    );
}

#[test]
fn opencode_bash_denied_prompt_with_shared_patch_matches_python_golden() {
    let patch_path = PathBuf::from(GOLDEN_SKILLS_DIR)
        .join("bytemark-review-patch")
        .join("pr.diff");
    fs::create_dir_all(patch_path.parent().unwrap()).unwrap();
    fs::write(&patch_path, "diff --git a/a b/a\n").unwrap();
    let route = fixture_dir().join("opencode-initial.route.json");
    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route.to_str().unwrap(),
            "--skills-dir",
            GOLDEN_SKILLS_DIR,
            "--bash-denied",
        ],
        &[],
    );
    let _ = fs::remove_dir_all("/tmp/bytemark-engine-prompt-golden");
    assert_eq!(
        text_output(&output),
        read_fixture_text("opencode-denied.golden.txt")
    );
}

#[test]
fn opencode_rereview_prompt_with_prior_state_and_scan_section_matches_python_golden() {
    let route = fixture_dir().join("opencode-rereview.route.json");
    let scan_section = fixture_dir().join("opencode-rereview.scan-section.txt");
    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route.to_str().unwrap(),
            "--skills-dir",
            GOLDEN_SKILLS_DIR,
            "--scan-section",
            scan_section.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(
        text_output(&output),
        read_fixture_text("opencode-rereview.golden.txt")
    );
}

#[test]
fn engine_prompt_reads_custom_prompt_file_and_scan_section() {
    let tmp = tempfile::tempdir().unwrap();
    let route = write_route(tmp.path());
    let prompts = tmp.path().join("prompts");
    fs::create_dir_all(&prompts).unwrap();
    let custom_file = prompts.join("custom.md");
    fs::write(&custom_file, "File instructions.").unwrap();
    let scan_file = tmp.path().join("scan-section.txt");
    fs::write(&scan_file, "## Scan results\n- demo/check: complete.\n").unwrap();
    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route.to_str().unwrap(),
            "--skills-dir",
            "/tmp/isolated/.config/opencode/skills",
            "--repo-root",
            tmp.path().to_str().unwrap(),
            "--custom-prompt",
            "Inline instructions.",
            "--custom-prompt-file",
            "prompts/custom.md",
            "--scan-section",
            scan_file.to_str().unwrap(),
        ],
        &[],
    );
    let prompt = text_output(&output);
    assert!(prompt.contains(
        "## Additional repository instructions\nInline instructions.\n\nFile instructions.\n"
    ));
    assert!(prompt.contains("## Scan results\n- demo/check: complete.\n\n## Required process\n"));
}

#[test]
fn engine_prompt_normalizes_crlf_and_lone_cr_in_file_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let route = write_route(tmp.path());
    let custom_file = tmp.path().join("custom.md");
    fs::write(&custom_file, b"Line one\r\nLine two\rLine three\n").unwrap();
    let scan_file = tmp.path().join("scan-section.txt");
    fs::write(
        &scan_file,
        b"## Scan results\r\n- demo/check: complete.\r\n",
    )
    .unwrap();
    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route.to_str().unwrap(),
            "--skills-dir",
            "/tmp/isolated/.config/opencode/skills",
            "--repo-root",
            tmp.path().to_str().unwrap(),
            "--custom-prompt",
            "Inline.",
            "--custom-prompt-file",
            "custom.md",
            "--scan-section",
            scan_file.to_str().unwrap(),
        ],
        &[],
    );
    let prompt = text_output(&output);
    assert!(!prompt.contains('\r'), "{prompt:?}");
    assert!(prompt.contains(
        "## Additional repository instructions\nInline.\n\nLine one\nLine two\nLine three\n"
    ));
    assert!(prompt.contains("## Scan results\n- demo/check: complete.\n\n## Required process\n"));

    let empty_file = tmp.path().join("empty.md");
    fs::write(&empty_file, b"").unwrap();
    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route.to_str().unwrap(),
            "--skills-dir",
            "/tmp/isolated/.config/opencode/skills",
            "--repo-root",
            tmp.path().to_str().unwrap(),
            "--custom-prompt-file",
            "empty.md",
        ],
        &[],
    );
    let prompt = text_output(&output);
    assert!(!prompt.contains("## Additional repository instructions"));
}

#[test]
fn engine_prompt_rejects_invalid_custom_prompt_paths() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    let route = write_route(&root);
    let outside = base.path().join("outside.md");
    fs::write(&outside, "OUTSIDE INSTRUCTIONS").unwrap();
    let root_str = root.to_str().unwrap();

    let rejected = |path: &str| {
        let output = run_engine(
            &[
                "prompt",
                "--engine",
                "opencode",
                "--route",
                route.to_str().unwrap(),
                "--skills-dir",
                "/tmp/isolated/.config/opencode/skills",
                "--repo-root",
                root_str,
                "--custom-prompt-file",
                path,
            ],
            &[],
        );
        assert_eq!(output.status.code(), Some(2), "path={path}");
        assert!(output.stdout.is_empty(), "path={path}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("custom-prompt-file") && stderr.contains(root_str),
            "path={path}: {stderr}"
        );
    };

    rejected(outside.to_str().unwrap());
    rejected("../outside.md");
    rejected("missing.md");

    #[cfg(unix)]
    {
        let escaped = root.join("escaped.md");
        std::os::unix::fs::symlink(&outside, &escaped).unwrap();
        rejected("escaped.md");
    }
}

#[test]
fn engine_prompt_rejects_missing_explicit_patch_path() {
    let tmp = tempfile::tempdir().unwrap();
    let route = write_route(tmp.path());
    let missing = tmp.path().join("missing.diff");
    let missing_str = missing.to_str().unwrap();
    let output = run_engine(
        &[
            "prompt",
            "--engine",
            "opencode",
            "--route",
            route.to_str().unwrap(),
            "--skills-dir",
            "/tmp/isolated/.config/opencode/skills",
            "--bash-denied",
            "--patch-path",
            missing_str,
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--patch-path") && stderr.contains(missing_str),
        "{stderr}"
    );
}

#[test]
fn engine_prompt_derives_default_patch_path_from_skills_dir_and_uses_no_patch_without_file() {
    let tmp = tempfile::tempdir().unwrap();
    let route = write_route(tmp.path());
    let skills_dir = tmp.path().join("skills");
    let patch = skills_dir.join("bytemark-review-patch").join("pr.diff");
    let args = [
        "prompt".to_string(),
        "--engine".to_string(),
        "opencode".to_string(),
        "--route".to_string(),
        route.to_str().unwrap().to_string(),
        "--skills-dir".to_string(),
        skills_dir.to_str().unwrap().to_string(),
        "--bash-denied".to_string(),
    ];
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run_engine(&borrowed, &[]);
    let prompt = text_output(&output);
    assert!(
        prompt.contains("Bash is denied for this review and no PR patch is available."),
        "{prompt}"
    );
    assert!(!prompt.contains("Read the PR patch at"), "{prompt}");

    fs::create_dir_all(patch.parent().unwrap()).unwrap();
    fs::write(&patch, "diff --git a/a b/a\n").unwrap();
    let output = run_engine(&borrowed, &[]);
    let prompt = text_output(&output);
    assert!(
        prompt.contains(&format!(
            "Read the PR patch at `{}` with the read tool",
            patch.display()
        )),
        "{prompt}"
    );
}

#[test]
fn engine_help_documents_all_prompt_options_and_harness_bundle_requirement() {
    let output = Command::new(BIN)
        .args(["--help"])
        .env_clear()
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    for required in [
        "--skills-root",
        "--scan-metadata",
        "--bundle-dir <dir>",
        "--skills-dir <dir>",
        "--repo-root <dir>",
        "--bash-denied",
        "--custom-prompt <text>",
        "--custom-prompt-file <file>",
        "--scan-section <file>",
        "--patch-path <path>",
        "required for engine `harness`",
    ] {
        assert!(
            text.contains(required),
            "help is missing `{required}`:\n{text}"
        );
    }
}

#[cfg(unix)]
#[test]
fn engine_prompt_rejects_symlinked_route_for_both_engines() {
    let tmp = tempfile::tempdir().unwrap();
    let route = write_route(tmp.path());
    let linked = tmp.path().join("linked-route.json");
    std::os::unix::fs::symlink(&route, &linked).unwrap();
    let route_str = linked.to_str().unwrap();
    for (engine, extra) in [
        ("opencode", None),
        ("harness", Some(repo_root().to_string_lossy().into_owned())),
    ] {
        let mut args = vec![
            "prompt",
            "--engine",
            engine,
            "--route",
            route_str,
            "--skills-dir",
            "/tmp/isolated/.config/opencode/skills",
        ];
        if let Some(bundle_dir) = &extra {
            args.push("--bundle-dir");
            args.push(bundle_dir);
        }
        let output = run_engine(&args, &[]);
        assert_eq!(output.status.code(), Some(2), "engine={engine}");
        assert!(output.stdout.is_empty(), "engine={engine}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("refusing to follow symlink at route path"),
            "engine={engine}: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn engine_commands_skip_non_utf8_environment_entries() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let invalid_key = OsString::from_vec(vec![0xff, b'X']);
    let invalid_value = OsString::from_vec(vec![0xff, 0xfe]);
    let mut command = Command::new(BIN);
    command
        .args(["engine", "warnings", "--engine", "harness"])
        .env_clear()
        .env(&invalid_key, &invalid_value)
        .env("INPUT_CUSTOM_PROMPT", "be strict");
    let output = command.output().unwrap();
    let value = json_output(&output);
    assert_eq!(
        value["warnings"],
        json!([
            "Input 'custom-prompt' only applies to engine 'opencode' and is ignored when engine is 'harness'."
        ])
    );

    let output = Command::new(BIN)
        .args(["engine", "parse"])
        .env_clear()
        .env("ENGINE", &invalid_value)
        .output()
        .unwrap();
    assert_eq!(json_output(&output), json!({"engine": "opencode"}));
}
