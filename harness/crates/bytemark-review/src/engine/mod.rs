//! The review-engine seam owned by the composition root.
//!
//! The ByteMark Action supports two review engines: OpenCode and the Rust harness. This module
//! owns the pure engine policies that used to be spread across Python and `action.yml`: strict
//! engine parsing, input classification and warnings, the one model-tier fallback order table,
//! repo-config source policy, result-line policy and finalization descriptions. Each engine is an
//! adapter behind [`ReviewEngine`].
//!
//! Prompt rules that both engines share live in `plugin-markdown` (door guidance, shell-denied
//! floor text, the result block, and the required-process, writing-style and output-format
//! sections). The OpenCode adapter owns the OpenCode prompt sections; the harness prompt stays in
//! `plugin-markdown`.

mod command;
mod harness;
mod opencode;

pub use command::{EngineCommand, parse_engine_command};
pub use harness::HarnessEngine;
pub use opencode::{OpenCodeEngine, OpenCodePromptRequest};

use std::collections::BTreeMap;
use std::fmt;

/// Engines the Action accepts.
const VALID_ENGINES: [&str; 2] = ["opencode", "harness"];

/// The fallback for a direct caller that gives no `ENGINE`, matching `bytemark/harness.py`.
pub const DEFAULT_ENGINE: EngineKind = EngineKind::OpenCode;

/// OpenCode's free last-fallback model, used only when the OpenCode last-fallback input is empty.
pub const OPENCODE_LAST_FALLBACK_MODEL_VALUE: &str = "opencode/deepseek-v4.1-flash-free#max";

/// Built-in Action model defaults (kept in step with `action.yml`).
pub const DEFAULT_MODEL_VALUE: &str = "anthropic/claude-sonnet-5-5#high";
pub const CRITICAL_MODEL_VALUE: &str = "anthropic/claude-opus-5-5#high";
pub const LIGHT_MODEL_VALUE: &str = "opencode-go/deepseek-v4.1-flash#max";
pub const DEFAULT_FALLBACK_MODEL_VALUE: &str = "opencode-go/deepseek-v4.1-flash#max";
pub const CRITICAL_FALLBACK_MODEL_VALUE: &str = "opencode-go/deepseek-v4.1-flash#max";

/// Saved-diff suffixes for the OpenCode checkout-line policy.
pub const HEAD_DIFF_SUFFIX: &str = ".head";
pub const LINE_MAP_SUFFIX: &str = ".lines";

/// The two review engines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineKind {
    OpenCode,
    Harness,
}

impl EngineKind {
    /// The canonical engine name used by the `engine` input.
    pub fn name(self) -> &'static str {
        match self {
            EngineKind::OpenCode => "opencode",
            EngineKind::Harness => "harness",
        }
    }

    /// Parses one engine name strictly. An unset value is handled by [`validate_engine`].
    pub fn parse(raw: &str) -> Result<Self, EngineError> {
        match raw {
            "opencode" => Ok(EngineKind::OpenCode),
            "harness" => Ok(EngineKind::Harness),
            _ => Err(EngineError::InvalidEngine(format!(
                "Invalid engine '{raw}'. Expected one of: {}.",
                VALID_ENGINES.join(", ")
            ))),
        }
    }

    /// The adapter for this engine.
    pub fn adapter(self) -> &'static dyn ReviewEngine {
        match self {
            EngineKind::OpenCode => &OpenCodeEngine,
            EngineKind::Harness => &HarnessEngine,
        }
    }

    /// The other engine.
    pub fn other(self) -> EngineKind {
        match self {
            EngineKind::OpenCode => EngineKind::Harness,
            EngineKind::Harness => EngineKind::OpenCode,
        }
    }
}

/// Strict engine validation: `None` (unset `ENGINE`) defaults to OpenCode, while an explicit
/// empty or padded value fails.
pub fn validate_engine(raw: Option<&str>) -> Result<EngineKind, EngineError> {
    match raw {
        None => Ok(DEFAULT_ENGINE),
        Some(value) => EngineKind::parse(value),
    }
}

/// Reads and validates `ENGINE` from `env`.
pub fn engine_from_env(env: &BTreeMap<String, String>) -> Result<EngineKind, EngineError> {
    validate_engine(env.get("ENGINE").map(String::as_str))
}

/// A failure in a pure engine policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineError {
    InvalidEngine(String),
    InvalidModel(String),
    InvalidArgument(String),
    Prompt(String),
    Command(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::InvalidEngine(message)
            | EngineError::InvalidModel(message)
            | EngineError::InvalidArgument(message)
            | EngineError::Prompt(message)
            | EngineError::Command(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for EngineError {}

/// One classified engine-specific Action input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputSpec {
    pub name: &'static str,
    pub env_var: &'static str,
    pub default: &'static str,
}

/// Inputs shared by both engines (class a).
pub const SHARED_INPUTS: &[&str] = &[
    "engine",
    "model",
    "default-model",
    "critical-model",
    "light-model",
    "default-fallback-model",
    "critical-fallback-model",
    "last-fallback-model",
    "workflow",
    "repo-config-path",
    "allow-repo-config",
    "repo-config-source",
    "scan-timeout-seconds",
    "fail-on-risk",
    "fail-job-on-risk",
    "status-context",
    "bot-name",
    "bot-avatar-url",
    "review-event-mode",
    "post-pr-review",
    "post-inline-comments",
    "skip-clean-rereview",
    "force-rereview",
    "large-diff-lines",
    "large-diff-files",
    "review-drafts",
    "allow-untrusted",
    "allow-bots",
    "allow-bash",
    "upload-logs",
    "log-retention-days",
    "log-artifact-name",
    "timeout-minutes",
    "github-token",
    "github-app-id",
    "github-app-private-key",
];

/// OpenCode-only inputs (class b): input name, env var and `action.yml` default.
pub const OPENCODE_ONLY_INPUTS: &[InputSpec] = &[
    InputSpec {
        name: "opencode-version",
        env_var: "INPUT_OPENCODE_VERSION",
        default: "2.4.5",
    },
    InputSpec {
        name: "minimum-release-age",
        env_var: "INPUT_MINIMUM_RELEASE_AGE",
        default: "24h",
    },
    InputSpec {
        name: "install-method",
        env_var: "INPUT_INSTALL_METHOD",
        default: "npm",
    },
    InputSpec {
        name: "agent",
        env_var: "INPUT_AGENT",
        default: "",
    },
    InputSpec {
        name: "extra-skills",
        env_var: "INPUT_EXTRA_SKILLS",
        default: "",
    },
    InputSpec {
        name: "extra-skills-dir",
        env_var: "INPUT_EXTRA_SKILLS_DIR",
        default: "",
    },
    InputSpec {
        name: "extra-agents-dir",
        env_var: "INPUT_EXTRA_AGENTS_DIR",
        default: "",
    },
    InputSpec {
        name: "opencode-config-file",
        env_var: "INPUT_OPENCODE_CONFIG_FILE",
        default: "",
    },
    InputSpec {
        name: "custom-prompt",
        env_var: "INPUT_CUSTOM_PROMPT",
        default: "",
    },
    InputSpec {
        name: "custom-prompt-file",
        env_var: "INPUT_CUSTOM_PROMPT_FILE",
        default: "",
    },
    InputSpec {
        name: "allow-unsandboxed-bash",
        env_var: "INPUT_ALLOW_UNSANDBOXED_BASH",
        default: "false",
    },
    InputSpec {
        name: "allow-web-tools",
        env_var: "INPUT_ALLOW_WEB_TOOLS",
        default: "false",
    },
    InputSpec {
        name: "trust-pr-opencode-config",
        env_var: "INPUT_TRUST_PR_OPENCODE_CONFIG",
        default: "false",
    },
];

/// Harness-only inputs (class c): input name, env var and `action.yml` default.
pub const HARNESS_ONLY_INPUTS: &[InputSpec] = &[InputSpec {
    name: "operator-config-file",
    env_var: "INPUT_OPERATOR_CONFIG_FILE",
    default: "",
}];

/// The model inputs, their environment variables and defaults, in `action.yml` order.
pub const MODEL_INPUTS: &[(&str, &str, &str)] = &[
    ("model", "MODEL_OVERRIDE", ""),
    ("default-model", "DEFAULT_MODEL", DEFAULT_MODEL_VALUE),
    ("critical-model", "CRITICAL_MODEL", CRITICAL_MODEL_VALUE),
    ("light-model", "LIGHT_MODEL", LIGHT_MODEL_VALUE),
    (
        "default-fallback-model",
        "DEFAULT_FALLBACK_MODEL",
        DEFAULT_FALLBACK_MODEL_VALUE,
    ),
    (
        "critical-fallback-model",
        "CRITICAL_FALLBACK_MODEL",
        CRITICAL_FALLBACK_MODEL_VALUE,
    ),
    ("last-fallback-model", "LAST_FALLBACK_MODEL", ""),
];

/// The model inputs that fill each tier's chain, in order, after the `model` input.
///
/// This single table is the source of truth for both the OpenCode route chain and the harness
/// `action-inputs.yaml` chains.
pub const TIER_CHAIN_ORDER: &[(&str, &[&str])] = &[
    (
        "critical",
        &[
            "critical-model",
            "critical-fallback-model",
            "default-fallback-model",
            "last-fallback-model",
        ],
    ),
    (
        "default",
        &[
            "default-model",
            "default-fallback-model",
            "last-fallback-model",
        ],
    ),
    (
        "light",
        &[
            "light-model",
            "default-fallback-model",
            "default-model",
            "last-fallback-model",
        ],
    ),
];

/// One model tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelTier {
    Critical,
    Default,
    Light,
}

impl ModelTier {
    pub const ALL: [ModelTier; 3] = [ModelTier::Critical, ModelTier::Default, ModelTier::Light];

    pub fn name(self) -> &'static str {
        match self {
            ModelTier::Critical => "critical",
            ModelTier::Default => "default",
            ModelTier::Light => "light",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "critical" => Some(ModelTier::Critical),
            "default" => Some(ModelTier::Default),
            "light" => Some(ModelTier::Light),
            _ => None,
        }
    }
}

/// Returns the tier's chain input names from the single [`TIER_CHAIN_ORDER`] table.
pub fn tier_chain_inputs(tier: ModelTier) -> &'static [&'static str] {
    TIER_CHAIN_ORDER
        .iter()
        .find(|(name, _)| *name == tier.name())
        .map(|(_, inputs)| *inputs)
        .expect("every ModelTier has a TIER_CHAIN_ORDER row")
}

/// Model input values, keyed by Action input name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInputs {
    pub model: String,
    pub default_model: String,
    pub critical_model: String,
    pub light_model: String,
    pub default_fallback_model: String,
    pub critical_fallback_model: String,
    pub last_fallback_model: String,
}

impl Default for ModelInputs {
    fn default() -> Self {
        Self {
            model: String::new(),
            default_model: DEFAULT_MODEL_VALUE.to_string(),
            critical_model: CRITICAL_MODEL_VALUE.to_string(),
            light_model: LIGHT_MODEL_VALUE.to_string(),
            default_fallback_model: DEFAULT_FALLBACK_MODEL_VALUE.to_string(),
            critical_fallback_model: CRITICAL_FALLBACK_MODEL_VALUE.to_string(),
            last_fallback_model: String::new(),
        }
    }
}

impl ModelInputs {
    /// Reads the model inputs from environment variables, using `action.yml` defaults when unset
    /// or empty, as `common.env_str` does.
    pub fn from_env(env: &BTreeMap<String, String>) -> Self {
        let mut inputs = Self::default();
        for (name, env_var, default) in MODEL_INPUTS {
            let value = env
                .get(*env_var)
                .filter(|value| !value.is_empty())
                .map(String::as_str)
                .unwrap_or(default);
            inputs.set(name, value);
        }
        inputs
    }

    fn set(&mut self, name: &str, value: &str) {
        match name {
            "model" => self.model = value.to_string(),
            "default-model" => self.default_model = value.to_string(),
            "critical-model" => self.critical_model = value.to_string(),
            "light-model" => self.light_model = value.to_string(),
            "default-fallback-model" => self.default_fallback_model = value.to_string(),
            "critical-fallback-model" => self.critical_fallback_model = value.to_string(),
            "last-fallback-model" => self.last_fallback_model = value.to_string(),
            _ => {}
        }
    }

    /// The value of one model input by Action input name.
    pub fn get(&self, name: &str) -> &str {
        match name {
            "model" => &self.model,
            "default-model" => &self.default_model,
            "critical-model" => &self.critical_model,
            "light-model" => &self.light_model,
            "default-fallback-model" => &self.default_fallback_model,
            "critical-fallback-model" => &self.critical_fallback_model,
            "last-fallback-model" => &self.last_fallback_model,
            _ => "",
        }
    }
}

/// Where repo config is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoConfigSource {
    Base,
    Head,
}

impl RepoConfigSource {
    /// Reads and strictly validates `repo-config-source`. Unset or empty defaults to `base`.
    pub fn parse(raw: Option<&str>) -> Result<Self, EngineError> {
        match raw {
            None | Some("") | Some("base") => Ok(RepoConfigSource::Base),
            Some("head") => Ok(RepoConfigSource::Head),
            Some(value) => Err(EngineError::InvalidArgument(format!(
                "Invalid repo-config-source '{value}'. Expected one of: base, head."
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RepoConfigSource::Base => "base",
            RepoConfigSource::Head => "head",
        }
    }
}

/// The inputs the repo-config source policy depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoConfigContext {
    pub config_source: RepoConfigSource,
    pub base_sha_override: bool,
    pub pr_author: String,
    pub pr_from: String,
    pub assoc: String,
}

impl Default for RepoConfigContext {
    fn default() -> Self {
        Self {
            config_source: RepoConfigSource::Base,
            base_sha_override: false,
            pr_author: "untrusted".to_string(),
            pr_from: "fork".to_string(),
            assoc: String::new(),
        }
    }
}

/// Which commit repo config is read from, and any warnings to emit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoConfigDecision {
    pub side: RepoConfigSource,
    pub warnings: Vec<String>,
}

/// Where review findings' line numbers point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultLinePolicy {
    /// OpenCode findings use the checked-out files' lines; post moves them to the PR head through
    /// the saved `.head` diff and `.lines` line map.
    CheckoutLines,
    /// Harness findings already use PR-head lines; post matches the single saved head diff.
    HeadLines,
}

impl ResultLinePolicy {
    pub fn findings_are_checkout_lines(self) -> bool {
        matches!(self, ResultLinePolicy::CheckoutLines)
    }

    pub fn needs_head_diff(self) -> bool {
        matches!(self, ResultLinePolicy::CheckoutLines)
    }

    pub fn needs_line_map(self) -> bool {
        matches!(self, ResultLinePolicy::CheckoutLines)
    }
}

/// Inputs to finalization status selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FinalizeInput<'a> {
    pub run_outcome: &'a str,
    pub review_started: &'a str,
    pub post_outcome: &'a str,
    pub job_status: &'a str,
}

/// The pure engine policies shared by both adapters.
pub trait ReviewEngine: Sync {
    fn kind(&self) -> EngineKind;

    /// Inputs that belong to the other engine and that this engine ignores.
    fn ignored_inputs(&self) -> &'static [InputSpec];

    /// Warnings for every non-default input of the other engine that this engine ignores.
    fn input_warnings(&self, env: &BTreeMap<String, String>) -> Vec<String> {
        let other = self.kind().other().name();
        let selected = self.kind().name();
        let mut warnings = Vec::new();
        for spec in self.ignored_inputs() {
            if let Some(actual) = env.get(spec.env_var)
                && actual != spec.default
            {
                warnings.push(format!(
                    "Input '{}' only applies to engine '{}' and is ignored when engine is '{}'.",
                    spec.name, other, selected
                ));
            }
        }
        warnings
    }

    /// The last-fallback model for this engine when the input is empty.
    fn resolve_last_fallback(&self, configured: &str) -> Option<String>;

    /// One tier's ordered, deduplicated, engine-filtered model chain.
    fn chain_for_tier(
        &self,
        tier: ModelTier,
        inputs: &ModelInputs,
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<String>, EngineError>;

    /// All non-empty tier chains in critical, default, light order.
    fn model_chains(
        &self,
        inputs: &ModelInputs,
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<(ModelTier, Vec<String>)>, EngineError> {
        let mut chains = Vec::new();
        for tier in ModelTier::ALL {
            let chain = self.chain_for_tier(tier, inputs, env)?;
            if !chain.is_empty() {
                chains.push((tier, chain));
            }
        }
        Ok(chains)
    }

    /// Repo-config source policy and any warning it emits.
    fn repo_config_decision(&self, context: &RepoConfigContext) -> RepoConfigDecision;

    /// Whether findings use checkout lines or head lines.
    fn result_line_policy(&self) -> ResultLinePolicy;

    /// The failure description finalization needs for this engine.
    fn finalize_failure_description(&self, review_started: &str) -> &'static str;
}

/// Renders `::warning::` annotations for `warnings`.
pub fn warning_annotations(warnings: &[String]) -> Vec<String> {
    warnings
        .iter()
        .map(|warning| format!("::warning::{}", escape_annotation(warning)))
        .collect()
}

/// Escapes percent signs and line breaks for GitHub Actions workflow commands.
pub fn escape_annotation(message: &str) -> String {
    message
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// The step-summary section for `warnings`, or `None` when there are none.
pub fn warnings_step_summary(engine: EngineKind, warnings: &[String]) -> Option<String> {
    if warnings.is_empty() {
        return None;
    }
    let mut summary = format!(
        "### ByteMark engine warnings (`engine: {}`)\n\n",
        engine.name()
    );
    for warning in warnings {
        summary.push_str(&format!("- {warning}\n"));
    }
    summary.push('\n');
    Some(summary)
}

/// The finalization error description for the given engine and step outcomes.
pub fn finalize_description(engine: &dyn ReviewEngine, input: &FinalizeInput<'_>) -> &'static str {
    if input.run_outcome == "failure" {
        engine.finalize_failure_description(input.review_started)
    } else if input.post_outcome == "failure" {
        "ByteMark review finished but failed while posting the review."
    } else if input.post_outcome == "success" {
        "ByteMark review finished, but setting the final commit status failed."
    } else if input.job_status == "cancelled"
        || input.run_outcome == "cancelled"
        || input.post_outcome == "cancelled"
    {
        "ByteMark review was cancelled before completion."
    } else {
        "ByteMark review failed before posting a result."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn strict_engine_validation_matches_the_action_contract() {
        assert_eq!(validate_engine(None), Ok(EngineKind::OpenCode));
        assert_eq!(validate_engine(Some("opencode")), Ok(EngineKind::OpenCode));
        assert_eq!(validate_engine(Some("harness")), Ok(EngineKind::Harness));
        for bad in ["bogus", " harness ", "opencode ", " ", "", "Harness"] {
            let error = validate_engine(Some(bad)).expect_err("invalid engine must fail");
            assert!(
                matches!(error, EngineError::InvalidEngine(ref message) if message.contains("Invalid engine") && message.contains("opencode, harness")),
                "{error}"
            );
        }
        assert_eq!(
            validate_engine(Some("")).unwrap_err().to_string(),
            "Invalid engine ''. Expected one of: opencode, harness."
        );
        assert_eq!(engine_from_env(&BTreeMap::new()), Ok(EngineKind::OpenCode));
        assert_eq!(
            engine_from_env(&env_map(&[("ENGINE", "harness")])),
            Ok(EngineKind::Harness)
        );
        assert!(engine_from_env(&env_map(&[("ENGINE", "")])).is_err());
    }

    #[test]
    fn input_classification_is_disjoint_and_covers_action_inputs() {
        let mut all = SHARED_INPUTS.to_vec();
        all.extend(OPENCODE_ONLY_INPUTS.iter().map(|spec| spec.name));
        all.extend(HARNESS_ONLY_INPUTS.iter().map(|spec| spec.name));
        let unique: std::collections::BTreeSet<_> = all.iter().copied().collect();
        assert_eq!(unique.len(), all.len(), "input classes must be disjoint");
        assert_eq!(all.len(), 50);
        assert!(
            HARNESS_ONLY_INPUTS
                .iter()
                .any(|spec| spec.name == "operator-config-file")
        );
        for (name, _, _) in MODEL_INPUTS {
            assert!(SHARED_INPUTS.contains(name), "{name} must be shared");
        }
        for spec in OPENCODE_ONLY_INPUTS {
            assert!(!SHARED_INPUTS.contains(&spec.name));
        }
        for spec in HARNESS_ONLY_INPUTS {
            assert!(!SHARED_INPUTS.contains(&spec.name));
        }
    }

    #[test]
    fn input_warnings_use_the_exact_text_order_and_defaults() {
        let harness = EngineKind::Harness.adapter();
        let env = env_map(&[
            ("INPUT_ALLOW_UNSANDBOXED_BASH", "true"),
            ("INPUT_OPENCODE_VERSION", "2.4.5"),
            ("INPUT_CUSTOM_PROMPT", "be strict"),
            ("INPUT_OPERATOR_CONFIG_FILE", "operator.yaml"),
        ]);
        let warnings = harness.input_warnings(&env);
        assert_eq!(
            warnings,
            vec![
                "Input 'custom-prompt' only applies to engine 'opencode' and is ignored when engine is 'harness'.".to_string(),
                "Input 'allow-unsandboxed-bash' only applies to engine 'opencode' and is ignored when engine is 'harness'.".to_string(),
            ]
        );
        let summary = warnings_step_summary(EngineKind::Harness, &warnings).unwrap();
        assert_eq!(
            summary,
            "### ByteMark engine warnings (`engine: harness`)\n\n- Input 'custom-prompt' only applies to engine 'opencode' and is ignored when engine is 'harness'.\n- Input 'allow-unsandboxed-bash' only applies to engine 'opencode' and is ignored when engine is 'harness'.\n\n"
        );
        assert_eq!(
            warning_annotations(&warnings)[0],
            "::warning::Input 'custom-prompt' only applies to engine 'opencode' and is ignored when engine is 'harness'."
        );
        assert_eq!(warnings_step_summary(EngineKind::Harness, &[]), None);

        let opencode = EngineKind::OpenCode.adapter();
        let warnings =
            opencode.input_warnings(&env_map(&[("INPUT_OPERATOR_CONFIG_FILE", "operator.yaml")]));
        assert_eq!(
            warnings,
            vec![
                "Input 'operator-config-file' only applies to engine 'harness' and is ignored when engine is 'opencode'.".to_string()
            ]
        );
        assert!(
            opencode
                .input_warnings(&env_map(&[("INPUT_OPERATOR_CONFIG_FILE", "")]))
                .is_empty()
        );
        assert!(
            harness
                .input_warnings(&env_map(&[("INPUT_ALLOW_UNSANDBOXED_BASH", "false")]))
                .is_empty()
        );
    }

    #[test]
    fn tier_order_table_is_single_and_used_by_both_adapters() {
        assert_eq!(
            tier_chain_inputs(ModelTier::Critical),
            [
                "critical-model",
                "critical-fallback-model",
                "default-fallback-model",
                "last-fallback-model"
            ]
        );
        assert_eq!(
            tier_chain_inputs(ModelTier::Default),
            [
                "default-model",
                "default-fallback-model",
                "last-fallback-model"
            ]
        );
        assert_eq!(
            tier_chain_inputs(ModelTier::Light),
            [
                "light-model",
                "default-fallback-model",
                "default-model",
                "last-fallback-model"
            ]
        );
        assert_eq!(TIER_CHAIN_ORDER.len(), 3);
        for (name, inputs) in TIER_CHAIN_ORDER {
            let tier = ModelTier::parse(name).expect("known tier name");
            assert_eq!(tier_chain_inputs(tier), *inputs);
        }
    }

    #[test]
    fn opencode_chain_keeps_free_last_fallback_while_harness_has_none() {
        let inputs = ModelInputs::default();
        let env = env_map(&[("ANTHROPIC_API_KEY", "a"), ("OPENCODE_API_KEY", "o")]);
        let chain = EngineKind::OpenCode
            .adapter()
            .chain_for_tier(ModelTier::Default, &inputs, &env)
            .unwrap();
        assert_eq!(
            chain,
            [
                DEFAULT_MODEL_VALUE,
                DEFAULT_FALLBACK_MODEL_VALUE,
                OPENCODE_LAST_FALLBACK_MODEL_VALUE
            ]
        );
        assert_eq!(
            EngineKind::OpenCode.adapter().resolve_last_fallback(""),
            Some(OPENCODE_LAST_FALLBACK_MODEL_VALUE.to_string())
        );
        assert_eq!(
            EngineKind::OpenCode
                .adapter()
                .resolve_last_fallback("opencode/gpt-5#high"),
            Some("opencode/gpt-5#high".to_string())
        );
        let harness_chain = EngineKind::Harness
            .adapter()
            .chain_for_tier(ModelTier::Default, &inputs, &env)
            .unwrap();
        assert_eq!(
            harness_chain,
            [DEFAULT_MODEL_VALUE, DEFAULT_FALLBACK_MODEL_VALUE]
        );
        assert_eq!(
            EngineKind::Harness.adapter().resolve_last_fallback(""),
            None
        );
        assert_eq!(
            EngineKind::Harness
                .adapter()
                .resolve_last_fallback("openai/gpt"),
            Some("openai/gpt".to_string())
        );
    }

    #[test]
    fn opencode_chain_filters_missing_credentials_and_harness_validates_models() {
        let inputs = ModelInputs {
            model: "custom/one".to_string(),
            default_model: "anthropic/primary".to_string(),
            default_fallback_model: "openai/fallback".to_string(),
            last_fallback_model: "openai/last".to_string(),
            ..ModelInputs::default()
        };
        let env = env_map(&[("ANTHROPIC_API_KEY", "a")]);
        let chain = EngineKind::OpenCode
            .adapter()
            .chain_for_tier(ModelTier::Default, &inputs, &env)
            .unwrap();
        assert_eq!(chain, ["custom/one", "anthropic/primary"]);

        let mut gemini_env = env_map(&[]);
        let gemini_inputs = ModelInputs {
            model: String::new(),
            default_model: "gemini/g".to_string(),
            default_fallback_model: String::new(),
            last_fallback_model: String::new(),
            ..ModelInputs::default()
        };
        assert!(
            EngineKind::OpenCode
                .adapter()
                .chain_for_tier(ModelTier::Default, &gemini_inputs, &env)
                .unwrap()
                .is_empty()
        );
        gemini_env.insert("GOOGLE_GENERATIVE_AI_API_KEY".to_string(), "g".to_string());
        assert_eq!(
            EngineKind::OpenCode
                .adapter()
                .chain_for_tier(ModelTier::Default, &gemini_inputs, &gemini_env)
                .unwrap(),
            ["gemini/g"]
        );

        let bad = ModelInputs {
            default_model: "bad model".to_string(),
            ..ModelInputs::default()
        };
        let error = EngineKind::Harness
            .adapter()
            .chain_for_tier(ModelTier::Default, &bad, &env_map(&[]))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid model identifier 'bad model' in Action inputs."
        );
    }

    #[test]
    fn repo_config_source_policy_matches_both_engines() {
        let harness = EngineKind::Harness.adapter();
        let base = RepoConfigContext::default();
        let decision = harness.repo_config_decision(&base);
        assert_eq!(decision.side, RepoConfigSource::Base);
        assert!(decision.warnings.is_empty());

        let head = RepoConfigContext {
            config_source: RepoConfigSource::Head,
            ..RepoConfigContext::default()
        };
        let decision = harness.repo_config_decision(&head);
        assert_eq!(decision.side, RepoConfigSource::Base);
        assert_eq!(
            decision.warnings,
            [
                "Input 'repo-config-source: head' has no effect when engine is 'harness'. ByteMark reads repo-config-path from the base commit. The Action does not pass this input to the harness, whose own repo-config-source key is set in operator-config-file."
            ]
        );

        let opencode = EngineKind::OpenCode.adapter();
        for context in [
            RepoConfigContext {
                config_source: RepoConfigSource::Head,
                ..RepoConfigContext::default()
            },
            RepoConfigContext {
                config_source: RepoConfigSource::Head,
                base_sha_override: true,
                pr_author: "trusted".to_string(),
                pr_from: "same-repo".to_string(),
                assoc: "OWNER".to_string(),
            },
        ] {
            let decision = opencode.repo_config_decision(&context);
            assert_eq!(decision.side, RepoConfigSource::Base);
        }
        let trusted = RepoConfigContext {
            config_source: RepoConfigSource::Head,
            pr_author: "trusted".to_string(),
            pr_from: "same-repo".to_string(),
            assoc: "OWNER".to_string(),
            ..RepoConfigContext::default()
        };
        let decision = opencode.repo_config_decision(&trusted);
        assert_eq!(decision.side, RepoConfigSource::Head);
        assert!(decision.warnings.is_empty());

        let untrusted = RepoConfigContext {
            config_source: RepoConfigSource::Head,
            pr_author: "untrusted".to_string(),
            pr_from: "fork".to_string(),
            assoc: String::new(),
            ..RepoConfigContext::default()
        };
        let decision = opencode.repo_config_decision(&untrusted);
        assert_eq!(decision.side, RepoConfigSource::Base);
        assert_eq!(
            decision.warnings,
            [
                "Input 'repo-config-source' is 'head', but the PR author is not trusted (author association NONE) and the pull request is from a fork, so ByteMark reads repo config from the base commit."
            ]
        );
        assert_eq!(
            RepoConfigSource::parse(None).unwrap(),
            RepoConfigSource::Base
        );
        assert_eq!(
            RepoConfigSource::parse(Some("")).unwrap(),
            RepoConfigSource::Base
        );
        assert!(RepoConfigSource::parse(Some(" head")).is_err());
    }

    #[test]
    fn result_line_policy_differs_by_engine() {
        assert_eq!(
            EngineKind::OpenCode.adapter().result_line_policy(),
            ResultLinePolicy::CheckoutLines
        );
        assert_eq!(
            EngineKind::Harness.adapter().result_line_policy(),
            ResultLinePolicy::HeadLines
        );
        assert!(ResultLinePolicy::CheckoutLines.findings_are_checkout_lines());
        assert!(ResultLinePolicy::CheckoutLines.needs_head_diff());
        assert!(ResultLinePolicy::CheckoutLines.needs_line_map());
        assert!(!ResultLinePolicy::HeadLines.findings_are_checkout_lines());
        assert!(!ResultLinePolicy::HeadLines.needs_head_diff());
        assert!(!ResultLinePolicy::HeadLines.needs_line_map());
        assert_eq!(HEAD_DIFF_SUFFIX, ".head");
        assert_eq!(LINE_MAP_SUFFIX, ".lines");
    }

    #[test]
    fn finalize_descriptions_follow_engine_and_outcomes() {
        let harness = EngineKind::Harness.adapter();
        let opencode = EngineKind::OpenCode.adapter();
        let description =
            |engine: &dyn ReviewEngine, input: FinalizeInput| finalize_description(engine, &input);
        assert_eq!(
            description(
                harness,
                FinalizeInput {
                    run_outcome: "failure",
                    review_started: "unknown",
                    ..FinalizeInput::default()
                }
            ),
            "ByteMark review engine stopped before it recorded a model attempt. See the job log."
        );
        assert_eq!(
            description(
                harness,
                FinalizeInput {
                    run_outcome: "failure",
                    review_started: "",
                    ..FinalizeInput::default()
                }
            ),
            "ByteMark review engine could not start. See the job log."
        );
        assert_eq!(
            description(
                harness,
                FinalizeInput {
                    run_outcome: "failure",
                    review_started: "true",
                    ..FinalizeInput::default()
                }
            ),
            "ByteMark review failed across all model tiers."
        );
        assert_eq!(
            description(
                opencode,
                FinalizeInput {
                    run_outcome: "failure",
                    review_started: "unknown",
                    ..FinalizeInput::default()
                }
            ),
            "ByteMark review failed across all model tiers."
        );
        assert_eq!(
            description(
                opencode,
                FinalizeInput {
                    post_outcome: "failure",
                    ..FinalizeInput::default()
                }
            ),
            "ByteMark review finished but failed while posting the review."
        );
        assert_eq!(
            description(
                opencode,
                FinalizeInput {
                    post_outcome: "success",
                    ..FinalizeInput::default()
                }
            ),
            "ByteMark review finished, but setting the final commit status failed."
        );
        assert_eq!(
            description(
                opencode,
                FinalizeInput {
                    job_status: "cancelled",
                    ..FinalizeInput::default()
                }
            ),
            "ByteMark review was cancelled before completion."
        );
        assert_eq!(
            description(harness, FinalizeInput::default()),
            "ByteMark review failed before posting a result."
        );
    }

    #[test]
    fn warning_annotations_escape_line_breaks_and_percent() {
        assert_eq!(escape_annotation("100%\nline\rend"), "100%25%0Aline%0Dend");
    }
}
