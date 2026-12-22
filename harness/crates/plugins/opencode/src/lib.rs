//! The `opencode` Catalog plugin. Supplies model rows for `https://opencode.ai/inference`,
//! including wire formats, the credential variable name, and the `FreeUsageLimitError` quota code
//! from #18. OpenCode serves its free models only to the OpenCode program, so they have no row here
//! (#246). Sync and performs no I/O.

use plugin_api::{API_VERSION, Catalog, CatalogRow, Manifest, Plugin, WireFormat};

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

impl Catalog for OpenCodeCatalog {
    fn rows(&self) -> Vec<CatalogRow> {
        vec![
            paid("opencode/glm-5.3", WireFormat::OpenAiChat),
            paid("opencode/claude-opus-4-5", WireFormat::AnthropicMessages),
            paid("opencode/gpt-5", WireFormat::OpenAiResponses),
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
    fn every_row_uses_the_inference_origin_and_needs_a_key() {
        let rows = OpenCodeCatalog::new().rows();
        // tests/test_check_model_catalog.py reads the same count from this file's source.
        assert_eq!(rows.len(), 3);
        for row in &rows {
            assert_eq!(row.origin, ORIGIN, "{}", row.model);
            assert_eq!(
                row.credential_env.as_deref(),
                Some(CREDENTIAL_ENV),
                "{}",
                row.model
            );
            assert!(
                row.quota_codes.iter().any(|c| c == FREE_USAGE_LIMIT_CODE),
                "{}",
                row.model
            );
        }
        let find = |id: &str| rows.iter().find(|r| r.model == id).expect(id);
        assert_eq!(find("opencode/glm-5.3").wire_format, WireFormat::OpenAiChat);
        assert_eq!(
            find("opencode/claude-opus-4-5").wire_format,
            WireFormat::AnthropicMessages
        );
        assert_eq!(
            find("opencode/gpt-5").wire_format,
            WireFormat::OpenAiResponses
        );
    }
}
