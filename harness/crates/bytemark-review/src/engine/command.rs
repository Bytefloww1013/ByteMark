//! Executable interface for the pure engine policies and warnings.
//!
//! `bytemark-review engine <command>` exposes the seam without running a review, so tests and
//! operators can inspect the policies as a real command of the released binary.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::{
    DEFAULT_ENGINE, EngineError, EngineKind, FinalizeInput, HARNESS_ONLY_INPUTS, HarnessEngine,
    ModelInputs, ModelTier, OPENCODE_LAST_FALLBACK_MODEL_VALUE, OPENCODE_ONLY_INPUTS,
    OpenCodePromptRequest, RepoConfigContext, RepoConfigSource, SHARED_INPUTS, TIER_CHAIN_ORDER,
    finalize_description, warning_annotations, warnings_step_summary,
};

/// One `bytemark-review engine ...` command.
#[derive(Clone, Debug)]
pub enum EngineCommand {
    Parse {
        raw: Option<String>,
    },
    Warnings {
        engine: EngineKind,
    },
    Policy {
        engine: EngineKind,
    },
    Chains {
        engine: EngineKind,
        tier: Option<ModelTier>,
    },
    RepoConfig {
        engine: EngineKind,
        context: RepoConfigContext,
    },
    Finalize {
        engine: EngineKind,
        input: FinalizeInputOwned,
    },
    Prompt {
        engine: EngineKind,
        route: PathBuf,
        bundle_dir: Option<PathBuf>,
        skills_dir: String,
        bash_denied: bool,
        custom_prompt: String,
        custom_prompt_file: Option<String>,
        scan_section: Option<PathBuf>,
        patch_path: Option<String>,
        repo_root: PathBuf,
    },
}

/// Owned finalize inputs for the command.
#[derive(Clone, Debug, Default)]
pub struct FinalizeInputOwned {
    pub run_outcome: String,
    pub review_started: String,
    pub post_outcome: String,
    pub job_status: String,
}

impl FinalizeInputOwned {
    fn as_input(&self) -> FinalizeInput<'_> {
        FinalizeInput {
            run_outcome: &self.run_outcome,
            review_started: &self.review_started,
            post_outcome: &self.post_outcome,
            job_status: &self.job_status,
        }
    }
}

fn to_json(value: &Value) -> String {
    format!("{value}\n")
}

fn utf8_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(
            |(key, value)| match (key.into_string(), value.into_string()) {
                (Ok(key), Ok(value)) => Some((key, value)),
                _ => None,
            },
        )
        .collect()
}

fn read_lossy_file(path: &Path, label: &str) -> Result<String, EngineError> {
    let bytes = std::fs::read(path).map_err(|error| {
        EngineError::Command(format!("cannot read {label} {}: {error}", path.display()))
    })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn normalize_line_endings(text: String) -> String {
    if !text.contains('\r') {
        return text;
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(ch);
        }
    }
    normalized
}

fn resolve_custom_prompt_file(repo_root: &Path, rel_path: &str) -> Result<PathBuf, EngineError> {
    let not_found = || {
        EngineError::Command(format!(
            "custom-prompt-file '{rel_path}' was not found inside repository '{}'.",
            repo_root.display()
        ))
    };
    if rel_path.is_empty() || rel_path.starts_with('/') || Path::new(rel_path).is_absolute() {
        return Err(not_found());
    }
    let root_real = std::fs::canonicalize(repo_root).map_err(|_| not_found())?;
    if !root_real.is_dir() {
        return Err(not_found());
    }
    let candidate = root_real.join(rel_path);
    if !candidate.exists() {
        return Err(not_found());
    }
    let target = std::fs::canonicalize(&candidate).map_err(|_| not_found())?;
    if !target.starts_with(&root_real) || !target.is_file() {
        return Err(not_found());
    }
    Ok(target)
}

/// Parses the arguments after `engine`.
pub fn parse_engine_command(args: &[OsString]) -> Result<EngineCommand, String> {
    let args: Vec<String> = args
        .iter()
        .enumerate()
        .map(|(index, arg)| {
            arg.clone()
                .into_string()
                .map_err(|_| format!("engine argument {} is not valid UTF-8", index + 1))
        })
        .collect::<Result<_, _>>()?;
    let Some((command, rest)) = args.split_first() else {
        return Err("`engine` needs a command".to_string());
    };
    match command.as_str() {
        "parse" => parse_parse_command(rest),
        "warnings" => parse_warnings_command(rest),
        "policy" => parse_policy_command(rest),
        "chains" => parse_chains_command(rest),
        "repo-config" => parse_repo_config_command(rest),
        "finalize" => parse_finalize_command(rest),
        "prompt" => parse_prompt_command(rest),
        other => Err(format!("unknown engine command `{other}`")),
    }
}

fn parse_parse_command(args: &[String]) -> Result<EngineCommand, String> {
    let mut raw = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--engine" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "`--engine` needs a value".to_string())?;
                if raw.replace(value.clone()).is_some() {
                    return Err("`--engine` is given twice".to_string());
                }
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        index += 1;
    }
    Ok(EngineCommand::Parse { raw })
}

fn required_engine(args: &[String]) -> Result<(EngineKind, Vec<String>), String> {
    // Parse `--engine` from the argument list and return the remaining flags.
    let mut engine = None;
    let mut rest = Vec::new();
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--engine" {
            index += 1;
            let value = args
                .get(index)
                .ok_or_else(|| "`--engine` needs a value".to_string())?;
            if engine
                .replace(EngineKind::parse(value).map_err(|e| e.to_string())?)
                .is_some()
            {
                return Err("`--engine` is given twice".to_string());
            }
        } else {
            rest.push(args[index].clone());
        }
        index += 1;
    }
    let engine = engine.ok_or_else(|| "`--engine` is required".to_string())?;
    Ok((engine, rest))
}

fn parse_warnings_command(args: &[String]) -> Result<EngineCommand, String> {
    let (engine, rest) = required_engine(args)?;
    if !rest.is_empty() {
        return Err(format!("unknown argument `{}`", rest[0]));
    }
    Ok(EngineCommand::Warnings { engine })
}

fn parse_policy_command(args: &[String]) -> Result<EngineCommand, String> {
    let (engine, rest) = required_engine(args)?;
    if !rest.is_empty() {
        return Err(format!("unknown argument `{}`", rest[0]));
    }
    Ok(EngineCommand::Policy { engine })
}

fn parse_chains_command(args: &[String]) -> Result<EngineCommand, String> {
    let (engine, rest) = required_engine(args)?;
    let mut tier = None;
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--tier" => {
                index += 1;
                let value = rest
                    .get(index)
                    .ok_or_else(|| "`--tier` needs a value".to_string())?;
                let parsed = ModelTier::parse(value).ok_or_else(|| {
                    format!("unknown tier `{value}` (expected critical, default or light)")
                })?;
                if tier.replace(parsed).is_some() {
                    return Err("`--tier` is given twice".to_string());
                }
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        index += 1;
    }
    Ok(EngineCommand::Chains { engine, tier })
}

fn take_value(rest: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    rest.get(*index)
        .cloned()
        .ok_or_else(|| format!("`{flag}` needs a value"))
}

fn parse_repo_config_command(args: &[String]) -> Result<EngineCommand, String> {
    let (engine, rest) = required_engine(args)?;
    let mut source = None;
    let mut base_sha_override = false;
    let mut pr_author = None;
    let mut pr_from = None;
    let mut assoc = None;
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--source" => {
                let value = take_value(&rest, &mut index, "--source")?;
                if source.replace(value).is_some() {
                    return Err("`--source` is given twice".to_string());
                }
            }
            "--base-sha-override" => {
                if base_sha_override {
                    return Err("`--base-sha-override` is given twice".to_string());
                }
                base_sha_override = true;
            }
            "--pr-author" => {
                let value = take_value(&rest, &mut index, "--pr-author")?;
                if pr_author.replace(value).is_some() {
                    return Err("`--pr-author` is given twice".to_string());
                }
            }
            "--pr-from" => {
                let value = take_value(&rest, &mut index, "--pr-from")?;
                if pr_from.replace(value).is_some() {
                    return Err("`--pr-from` is given twice".to_string());
                }
            }
            "--assoc" => {
                let value = take_value(&rest, &mut index, "--assoc")?;
                if assoc.replace(value).is_some() {
                    return Err("`--assoc` is given twice".to_string());
                }
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        index += 1;
    }
    let config_source = RepoConfigSource::parse(source.as_deref()).map_err(|e| e.to_string())?;
    Ok(EngineCommand::RepoConfig {
        engine,
        context: RepoConfigContext {
            config_source,
            base_sha_override,
            pr_author: pr_author.unwrap_or_else(|| "untrusted".to_string()),
            pr_from: pr_from.unwrap_or_else(|| "fork".to_string()),
            assoc: assoc.unwrap_or_default(),
        },
    })
}

fn parse_finalize_command(args: &[String]) -> Result<EngineCommand, String> {
    let (engine, rest) = required_engine(args)?;
    let mut input = FinalizeInputOwned::default();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--run-outcome" => {
                input.run_outcome = take_value(&rest, &mut index, "--run-outcome")?;
            }
            "--review-started" => {
                input.review_started = take_value(&rest, &mut index, "--review-started")?;
            }
            "--post-outcome" => {
                input.post_outcome = take_value(&rest, &mut index, "--post-outcome")?;
            }
            "--job-status" => {
                input.job_status = take_value(&rest, &mut index, "--job-status")?;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        index += 1;
    }
    Ok(EngineCommand::Finalize { engine, input })
}

fn parse_prompt_command(args: &[String]) -> Result<EngineCommand, String> {
    let (engine, rest) = required_engine(args)?;
    let mut route = None;
    let mut bundle_dir = None;
    let mut skills_dir = None;
    let mut bash_denied = false;
    let mut custom_prompt = None;
    let mut custom_prompt_file = None;
    let mut scan_section = None;
    let mut patch_path = None;
    let mut repo_root = None;
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--route" => {
                let value = take_value(&rest, &mut index, "--route")?;
                if route.replace(PathBuf::from(value)).is_some() {
                    return Err("`--route` is given twice".to_string());
                }
            }
            "--bundle-dir" => {
                let value = take_value(&rest, &mut index, "--bundle-dir")?;
                if bundle_dir.replace(PathBuf::from(value)).is_some() {
                    return Err("`--bundle-dir` is given twice".to_string());
                }
            }
            "--skills-dir" => {
                let value = take_value(&rest, &mut index, "--skills-dir")?;
                if skills_dir.replace(value).is_some() {
                    return Err("`--skills-dir` is given twice".to_string());
                }
            }
            "--repo-root" => {
                let value = take_value(&rest, &mut index, "--repo-root")?;
                if repo_root.replace(PathBuf::from(value)).is_some() {
                    return Err("`--repo-root` is given twice".to_string());
                }
            }
            "--bash-denied" => {
                if bash_denied {
                    return Err("`--bash-denied` is given twice".to_string());
                }
                bash_denied = true;
            }
            "--custom-prompt" => {
                let value = take_value(&rest, &mut index, "--custom-prompt")?;
                if custom_prompt.replace(value).is_some() {
                    return Err("`--custom-prompt` is given twice".to_string());
                }
            }
            "--custom-prompt-file" => {
                let value = take_value(&rest, &mut index, "--custom-prompt-file")?;
                if custom_prompt_file.replace(value).is_some() {
                    return Err("`--custom-prompt-file` is given twice".to_string());
                }
            }
            "--scan-section" => {
                let value = take_value(&rest, &mut index, "--scan-section")?;
                if scan_section.replace(PathBuf::from(value)).is_some() {
                    return Err("`--scan-section` is given twice".to_string());
                }
            }
            "--patch-path" => {
                let value = take_value(&rest, &mut index, "--patch-path")?;
                if patch_path.replace(value).is_some() {
                    return Err("`--patch-path` is given twice".to_string());
                }
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        index += 1;
    }
    let route = route.ok_or_else(|| "`--route` is required".to_string())?;
    let skills_dir = skills_dir.unwrap_or_else(default_skills_dir);
    Ok(EngineCommand::Prompt {
        engine,
        route,
        bundle_dir,
        skills_dir,
        repo_root: repo_root.unwrap_or_else(|| PathBuf::from(".")),
        bash_denied,
        custom_prompt: custom_prompt.unwrap_or_default(),
        custom_prompt_file,
        scan_section,
        patch_path,
    })
}

fn default_skills_dir() -> String {
    match std::env::var_os("ISOLATED_HOME").and_then(|value| value.into_string().ok()) {
        Some(isolated) if !isolated.is_empty() => {
            format!("{isolated}/.config/opencode/skills")
        }
        _ => ".config/opencode/skills".to_string(),
    }
}

impl EngineCommand {
    /// Runs the command and returns its stdout text.
    pub fn execute(self) -> Result<String, EngineError> {
        match self {
            EngineCommand::Parse { raw } => {
                let engine = match raw {
                    None => super::engine_from_env(&utf8_env())?,
                    Some(value) => EngineKind::parse(&value)?,
                };
                Ok(to_json(&json!({ "engine": engine.name() })))
            }
            EngineCommand::Warnings { engine } => {
                let env = utf8_env();
                let warnings = engine.adapter().input_warnings(&env);
                let annotations = warning_annotations(&warnings);
                let summary = warnings_step_summary(engine, &warnings);
                Ok(to_json(&json!({
                    "engine": engine.name(),
                    "warnings": warnings,
                    "annotations": annotations,
                    "summary": summary,
                })))
            }
            EngineCommand::Policy { engine } => {
                let adapter = engine.adapter();
                let tier_chains = TIER_CHAIN_ORDER
                    .iter()
                    .map(|(tier, inputs)| (tier.to_string(), json!(inputs)))
                    .collect::<Map<String, Value>>();
                let opencode_only = OPENCODE_ONLY_INPUTS
                    .iter()
                    .map(|spec| {
                        json!({
                            "name": spec.name,
                            "env": spec.env_var,
                            "default": spec.default,
                        })
                    })
                    .collect::<Vec<_>>();
                let harness_only = HARNESS_ONLY_INPUTS
                    .iter()
                    .map(|spec| {
                        json!({
                            "name": spec.name,
                            "env": spec.env_var,
                            "default": spec.default,
                        })
                    })
                    .collect::<Vec<_>>();
                let policy = adapter.result_line_policy();
                Ok(to_json(&json!({
                    "engine": engine.name(),
                    "default_engine": DEFAULT_ENGINE.name(),
                    "shared_inputs": SHARED_INPUTS,
                    "opencode_only_inputs": opencode_only,
                    "harness_only_inputs": harness_only,
                    "tier_chain_inputs": tier_chains,
                    "last_fallback_when_empty": adapter.resolve_last_fallback(""),
                    "opencode_last_fallback_model": OPENCODE_LAST_FALLBACK_MODEL_VALUE,
                    "result_lines": if policy.findings_are_checkout_lines() { "checkout" } else { "head" },
                    "needs_head_diff": policy.needs_head_diff(),
                    "needs_line_map": policy.needs_line_map(),
                    "head_diff_suffix": super::HEAD_DIFF_SUFFIX,
                    "line_map_suffix": super::LINE_MAP_SUFFIX,
                })))
            }
            EngineCommand::Chains { engine, tier } => {
                let env = utf8_env();
                let inputs = ModelInputs::from_env(&env);
                let adapter = engine.adapter();
                if let Some(tier) = tier {
                    let chain = adapter.chain_for_tier(tier, &inputs, &env)?;
                    Ok(to_json(&json!({
                        "engine": engine.name(),
                        "tier": tier.name(),
                        "chain": chain,
                    })))
                } else {
                    let chains = adapter.model_chains(&inputs, &env)?;
                    let mut map = Map::new();
                    for (tier, chain) in chains {
                        map.insert(tier.name().to_string(), json!(chain));
                    }
                    Ok(to_json(&json!({
                        "engine": engine.name(),
                        "chains": map,
                    })))
                }
            }
            EngineCommand::RepoConfig { engine, context } => {
                let decision = engine.adapter().repo_config_decision(&context);
                Ok(to_json(&json!({
                    "engine": engine.name(),
                    "side": decision.side.as_str(),
                    "warnings": decision.warnings,
                    "annotations": warning_annotations(&decision.warnings),
                })))
            }
            EngineCommand::Finalize { engine, input } => {
                let description = finalize_description(engine.adapter(), &input.as_input());
                Ok(to_json(&json!({
                    "engine": engine.name(),
                    "description": description,
                })))
            }
            EngineCommand::Prompt {
                engine,
                route,
                bundle_dir,
                skills_dir,
                repo_root,
                bash_denied,
                custom_prompt,
                custom_prompt_file,
                scan_section,
                patch_path,
            } => match engine {
                EngineKind::Harness => {
                    let bundle_dir = bundle_dir.ok_or_else(|| {
                        EngineError::Command(
                            "`--bundle-dir` is required for engine `harness`".to_string(),
                        )
                    })?;
                    let (route_input, _warnings) =
                        crate::read_route_file(&route).map_err(EngineError::Command)?;
                    HarnessEngine.render_prompt(
                        &bundle_dir,
                        &route_input,
                        plugin_schema::SCHEMA_TEXT,
                    )
                }
                EngineKind::OpenCode => {
                    let (route_input, _warnings) =
                        crate::read_route_file(&route).map_err(EngineError::Command)?;
                    let text = std::fs::read_to_string(&route).map_err(|error| {
                        EngineError::Command(format!(
                            "cannot read route file {}: {error}",
                            route.display()
                        ))
                    })?;
                    let raw: Value = serde_json::from_str(&text).map_err(|error| {
                        EngineError::Command(format!(
                            "route file {} is not valid JSON: {error}",
                            route.display()
                        ))
                    })?;
                    let object = raw.as_object().cloned().unwrap_or_default();
                    let field = |name: &str| {
                        object
                            .get(name)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string()
                    };
                    let labels = object
                        .get("labels")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut custom_parts = Vec::new();
                    if !custom_prompt.is_empty() {
                        custom_parts.push(custom_prompt);
                    }
                    if let Some(rel_path) = &custom_prompt_file {
                        let file = resolve_custom_prompt_file(&repo_root, rel_path)?;
                        let text =
                            normalize_line_endings(read_lossy_file(&file, "custom prompt file")?);
                        if !text.is_empty() {
                            custom_parts.push(text);
                        }
                    }
                    let custom_prompt = custom_parts.join("\n\n");
                    let scan_section = match &scan_section {
                        Some(file) => {
                            normalize_line_endings(read_lossy_file(file, "scan section file")?)
                        }
                        None => String::new(),
                    };
                    let patch_path = match patch_path {
                        Some(path) => {
                            if !Path::new(&path).is_file() {
                                return Err(EngineError::Command(format!(
                                    "--patch-path '{path}' is not a file"
                                )));
                            }
                            Some(path)
                        }
                        None if bash_denied => {
                            let candidate = Path::new(&skills_dir)
                                .join("bytemark-review-patch")
                                .join("pr.diff");
                            candidate
                                .is_file()
                                .then(|| candidate.to_string_lossy().into_owned())
                        }
                        None => None,
                    };
                    let request = OpenCodePromptRequest {
                        schema_text: plugin_schema::SCHEMA_TEXT.to_string(),
                        pr_number: object.get("pr_number").and_then(Value::as_u64),
                        pr_title: field("pr_title"),
                        base_ref: field("base_ref"),
                        head_sha: field("head_sha"),
                        linked_issues: route_input.linked_issues,
                        labels,
                        primary_workflow: route_input.primary_workflow,
                        matched_workflows: route_input.matched_workflows,
                        skills: route_input.skills,
                        skills_dir,
                        prompt_focus: route_input.prompt_focus,
                        door: route_input.door,
                        review_mode: route_input.review_mode,
                        prior_state: route_input.prior_state,
                        custom_prompt,
                        scan_section,
                        bash_denied,
                        patch_path,
                        ..OpenCodePromptRequest::default()
                    };
                    super::OpenCodeEngine.render_prompt(&request)
                }
            },
        }
    }
}
