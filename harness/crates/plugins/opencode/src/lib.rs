//! The `opencode` Catalog plugin. Supplies model rows for `https://opencode.ai/inference`,
//! including wire formats, credential variable names, quirks, and the `FreeUsageLimitError` quota
//! code from #18. Sync and performs no I/O.

use plugin_api::{API_VERSION, Catalog, CatalogRow, Manifest, ModelLimits, Plugin, WireFormat};

pub const ID: &str = "opencode";
pub const ORIGIN: &str = "https://opencode.ai/inference";
pub const CREDENTIAL_ENV: &str = "OPENCODE_API_KEY";
pub const FREE_USAGE_LIMIT_CODE: &str = "FreeUsageLimitError";
pub const QUOTA_CODES: &[&str] = &[
    FREE_USAGE_LIMIT_CODE,
    "enforced_spend_limit_reached",
    "credit_balance_exhausted",
];

pub struct OpenCodeCatalog {
    manifest: Manifest,
}

impl OpenCodeCatalog {
    pub fn new() -> Self {
        OpenCodeCatalog {
            manifest: Manifest::new(ID, API_VERSION, []),
        }
    }
}

impl Default for OpenCodeCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for OpenCodeCatalog {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

fn paid(model: &str, wire_format: WireFormat) -> CatalogRow {
    CatalogRow::new(model, wire_format, ORIGIN)
        .with_credential_env(CREDENTIAL_ENV)
        .with_quota_codes(QUOTA_CODES.iter().copied())
}

fn free(model: &str, wire_format: WireFormat, quirks: &[&str]) -> CatalogRow {
    let mut row =
        CatalogRow::new(model, wire_format, ORIGIN).with_quota_codes(QUOTA_CODES.iter().copied());
    if !quirks.is_empty() {
        row = row.with_limits(ModelLimits::new().with_quirks(quirks.iter().copied()));
    }
    row
}

impl Catalog for OpenCodeCatalog {
    fn rows(&self) -> Vec<CatalogRow> {
        vec![
            // Paid models on https://opencode.ai/inference.
            paid("opencode/glm-5.3", WireFormat::OpenAiChat),
            paid("opencode/claude-sonnet-4-5", WireFormat::AnthropicMessages),
            paid("opencode/claude-opus-4-5", WireFormat::AnthropicMessages),
            paid("opencode/gpt-5", WireFormat::OpenAiResponses),
            paid("opencode/gpt-4.1", WireFormat::OpenAiChat),
            // Free models from #18: nine Chat Completions models and two Responses-only models.
            free(
                "opencode/big-pickle",
                WireFormat::OpenAiChat,
                &["reasoning-content"],
            ),
            free(
                "opencode/deepseek-v4.1-flash-free",
                WireFormat::OpenAiChat,
                &[],
            ),
            free("opencode/mimo-v2.6-flash-free", WireFormat::OpenAiChat, &[]),
            free("opencode/iceman-free", WireFormat::OpenAiChat, &[]),
            free(
                "opencode/nemotron-3.5-super-vl-free",
                WireFormat::OpenAiChat,
                &[],
            ),
            free(
                "opencode/nemotron-3.5-lightning-free",
                WireFormat::OpenAiChat,
                &[],
            ),
            free("opencode/hy4-flash-free", WireFormat::OpenAiChat, &[]),
            free("opencode/seaglass-alpha-free", WireFormat::OpenAiChat, &[]),
            free("opencode/flint-v1.1-free", WireFormat::OpenAiChat, &[]),
            free(
                "opencode/muse-ember-1.1-free",
                WireFormat::OpenAiResponses,
                &[],
            ),
            free(
                "opencode/subq-savant-1.4-free",
                WireFormat::OpenAiResponses,
                &["status:beta"],
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_has_id_api_version_and_no_effects() {
        let catalog = OpenCodeCatalog::new();
        assert_eq!(catalog.manifest().id, ID);
        assert_eq!(catalog.manifest().api, API_VERSION);
        assert!(catalog.manifest().effects.is_empty());
    }

    #[test]
    fn rows_use_inference_origin_and_exact_free_model_wire_formats() {
        let rows = OpenCodeCatalog::new().rows();
        assert!(rows.iter().all(|r| r.origin == ORIGIN));
        let find = |id: &str| rows.iter().find(|r| r.model == id).expect(id);
        assert_eq!(find("opencode/glm-5.3").wire_format, WireFormat::OpenAiChat);
        assert_eq!(
            find("opencode/glm-5.3").credential_env.as_deref(),
            Some(CREDENTIAL_ENV)
        );
        assert_eq!(
            find("opencode/muse-ember-1.1-free").wire_format,
            WireFormat::OpenAiResponses
        );
        assert_eq!(
            find("opencode/subq-savant-1.4-free").wire_format,
            WireFormat::OpenAiResponses
        );
        for free_id in [
            "opencode/big-pickle",
            "opencode/deepseek-v4.1-flash-free",
            "opencode/muse-ember-1.1-free",
            "opencode/subq-savant-1.4-free",
        ] {
            let row = find(free_id);
            assert!(
                row.quota_codes.iter().any(|c| c == FREE_USAGE_LIMIT_CODE),
                "{free_id}"
            );
        }
    }
}
