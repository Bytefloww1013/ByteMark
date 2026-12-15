//! The `opencode-go` Catalog plugin. Supplies model rows for `https://opencode.ai/inference/go`
//! from #18. Every Go request requires a ByteMark User-Agent and a stable `x-opencode-session`
//! header, recorded as a model quirk. Sync and performs no I/O.

use plugin_api::{API_VERSION, Catalog, CatalogRow, Manifest, ModelLimits, Plugin, WireFormat};

pub const ID: &str = "opencode-go";
pub const ORIGIN: &str = "https://opencode.ai/inference/go";
pub const CREDENTIAL_ENV: &str = "OPENCODE_API_KEY";
pub const SESSION_QUIRK: &str = "requires-session-header";
pub const QUOTA_CODES: &[&str] = &[
    "FreeUsageLimitError",
    "enforced_spend_limit_reached",
    "credit_balance_exhausted",
];

pub struct OpenCodeGoCatalog {
    manifest: Manifest,
}

impl OpenCodeGoCatalog {
    pub fn new() -> Self {
        OpenCodeGoCatalog {
            manifest: Manifest::new(ID, API_VERSION, []),
        }
    }
}

impl Default for OpenCodeGoCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for OpenCodeGoCatalog {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

fn row(model: &str, wire_format: WireFormat, extra_quirks: &[&str]) -> CatalogRow {
    let mut quirks = vec![SESSION_QUIRK];
    quirks.extend_from_slice(extra_quirks);
    CatalogRow::new(model, wire_format, ORIGIN)
        .with_credential_env(CREDENTIAL_ENV)
        .with_quota_codes(QUOTA_CODES.iter().copied())
        .with_limits(ModelLimits::new().with_quirks(quirks))
}

impl Catalog for OpenCodeGoCatalog {
    fn rows(&self) -> Vec<CatalogRow> {
        vec![
            row("opencode-go/glm-5.3", WireFormat::OpenAiChat, &[]),
            row(
                "opencode-go/iceman-contributor-free",
                WireFormat::OpenAiChat,
                &[],
            ),
            row("opencode-go/beam-contributor", WireFormat::OpenAiChat, &[]),
            row(
                "opencode-go/muse-ember-1.1-free",
                WireFormat::OpenAiResponses,
                &[],
            ),
            row(
                "opencode-go/subq-savant-1.4-free",
                WireFormat::OpenAiResponses,
                &["status:beta"],
            ),
            row(
                "opencode-go/deepseek-v4.1-flash",
                WireFormat::OpenAiChat,
                &[],
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_has_id_api_version_and_no_effects() {
        let catalog = OpenCodeGoCatalog::new();
        assert_eq!(catalog.manifest().id, ID);
        assert_eq!(catalog.manifest().api, API_VERSION);
        assert!(catalog.manifest().effects.is_empty());
    }

    #[test]
    fn rows_use_go_origin_and_session_header_quirk() {
        let rows = OpenCodeGoCatalog::new().rows();
        assert!(!rows.is_empty());
        for r in &rows {
            assert_eq!(r.origin, ORIGIN);
            assert_eq!(r.credential_env.as_deref(), Some(CREDENTIAL_ENV));
            assert!(
                r.limits.quirks.iter().any(|q| q == SESSION_QUIRK),
                "{}",
                r.model
            );
        }
        let find = |id: &str| rows.iter().find(|r| r.model == id).expect(id);
        assert_eq!(
            find("opencode-go/iceman-contributor-free").wire_format,
            WireFormat::OpenAiChat
        );
        assert_eq!(
            find("opencode-go/muse-ember-1.1-free").wire_format,
            WireFormat::OpenAiResponses
        );
        assert_eq!(
            find("opencode-go/deepseek-v4.1-flash").wire_format,
            WireFormat::OpenAiChat
        );
    }
}
