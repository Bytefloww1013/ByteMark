//! Harness engine adapter.
//!
//! The harness review prompt stays in `plugin-markdown`; this adapter loads the bundle and builds
//! the profile pass through its public entry point, and answers the harness side of
//! [`ReviewEngine`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use plugin_api::{Profile, RouteInput};

use super::{
    EngineError, EngineKind, InputSpec, ModelInputs, ModelTier, OPENCODE_ONLY_INPUTS,
    RepoConfigContext, RepoConfigDecision, RepoConfigSource, ResultLinePolicy, ReviewEngine,
    tier_chain_inputs,
};

const HARNESS_IGNORED_HEAD_WARNING: &str = "Input 'repo-config-source: head' has no effect when engine is 'harness'. ByteMark reads repo-config-path from the base commit. The Action does not pass this input to the harness, whose own repo-config-source key is set in operator-config-file.";

/// The harness engine adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct HarnessEngine;

impl HarnessEngine {
    /// Renders the harness review prompt for `route` from the bundle at `bundle_dir`.
    pub fn render_prompt(
        &self,
        bundle_dir: &Path,
        route: &RouteInput,
        schema_text: &str,
    ) -> Result<String, EngineError> {
        let bundle = plugin_markdown::load_all_bundled(bundle_dir)
            .map_err(|error| EngineError::Prompt(format!("invalid bundle: {error}")))?;
        self.render_prompt_with_bundle(&bundle, route, schema_text)
    }

    /// Renders the harness review prompt for `route` from an already loaded bundle.
    pub fn render_prompt_with_bundle(
        &self,
        bundle: &plugin_markdown::Bundle,
        route: &RouteInput,
        schema_text: &str,
    ) -> Result<String, EngineError> {
        let plugin = plugin_markdown::MarkdownProfile::new(bundle.clone(), schema_text)
            .map_err(|error| EngineError::Prompt(error.to_string()))?;
        let pass = plugin
            .pass(route)
            .map_err(|error| EngineError::Prompt(error.to_string()))?;
        Ok(pass.prompt)
    }
}

fn valid_model_id(model: &str) -> bool {
    let mut chars = model.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '/' | '#' | '-'))
}

impl ReviewEngine for HarnessEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Harness
    }

    fn ignored_inputs(&self) -> &'static [InputSpec] {
        OPENCODE_ONLY_INPUTS
    }

    fn resolve_last_fallback(&self, configured: &str) -> Option<String> {
        let trimmed = configured.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    fn chain_for_tier(
        &self,
        tier: ModelTier,
        inputs: &ModelInputs,
        _env: &BTreeMap<String, String>,
    ) -> Result<Vec<String>, EngineError> {
        let mut candidates = vec![inputs.model.clone()];
        for name in tier_chain_inputs(tier) {
            if *name == "last-fallback-model" {
                if let Some(value) = self.resolve_last_fallback(inputs.get(name)) {
                    candidates.push(value);
                }
            } else {
                candidates.push(inputs.get(name).to_string());
            }
        }
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for item in candidates {
            let cleaned = item.trim();
            if cleaned.is_empty() || seen.contains(cleaned) {
                continue;
            }
            if !valid_model_id(cleaned) {
                return Err(EngineError::InvalidModel(format!(
                    "Invalid model identifier '{cleaned}' in Action inputs."
                )));
            }
            seen.insert(cleaned.to_string());
            out.push(cleaned.to_string());
        }
        Ok(out)
    }

    fn repo_config_decision(&self, context: &RepoConfigContext) -> RepoConfigDecision {
        let warnings = if context.config_source == RepoConfigSource::Head {
            vec![HARNESS_IGNORED_HEAD_WARNING.to_string()]
        } else {
            Vec::new()
        };
        RepoConfigDecision {
            side: RepoConfigSource::Base,
            warnings,
        }
    }

    fn result_line_policy(&self) -> ResultLinePolicy {
        ResultLinePolicy::HeadLines
    }

    fn finalize_failure_description(&self, review_started: &str) -> &'static str {
        if review_started == "unknown" {
            "ByteMark review engine stopped before it recorded a model attempt. See the job log."
        } else if review_started != "true" {
            "ByteMark review engine could not start. See the job log."
        } else {
            "ByteMark review failed across all model tiers."
        }
    }
}
