//! The `custom` Catalog plugin. Supplies operator-configured model rows for any compatible
//! provider (for example OpenAI-compatible gateways or custom Anthropic/OpenAI endpoints). The
//! kernel loads and validates the operator's catalog files and passes the rows in at load time.
//! Sync and performs no I/O in `rows()`.

use plugin_api::{API_VERSION, Catalog, CatalogRow, Manifest, Plugin};

pub const ID: &str = "custom";

/// A catalog holding rows passed in at load time from the kernel's catalog loader.
#[derive(Debug)]
pub struct CustomCatalog {
    manifest: Manifest,
    rows: Vec<CatalogRow>,
}

impl CustomCatalog {
    pub fn new(rows: Vec<CatalogRow>) -> Self {
        CustomCatalog {
            manifest: Manifest::new(ID, API_VERSION, []),
            rows,
        }
    }

    pub fn empty() -> Self {
        Self::new(Vec::new())
    }
}

impl Default for CustomCatalog {
    fn default() -> Self {
        Self::empty()
    }
}

impl Plugin for CustomCatalog {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Catalog for CustomCatalog {
    fn rows(&self) -> Vec<CatalogRow> {
        self.rows.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_api::WireFormat;

    #[test]
    fn manifest_has_id_api_version_and_no_effects() {
        let catalog = CustomCatalog::empty();
        assert_eq!(catalog.manifest().id, ID);
        assert_eq!(catalog.manifest().api, API_VERSION);
        assert!(catalog.manifest().effects.is_empty());
        assert!(catalog.rows().is_empty());
    }

    #[test]
    fn returns_the_rows_it_was_given() {
        let rows = vec![
            CatalogRow::new(
                "custom/my-model",
                WireFormat::OpenAiChat,
                "https://api.example.test/v1",
            )
            .with_credential_env("CUSTOM_API_KEY")
            .with_quota_codes(vec!["spend_limit".to_string()]),
            CatalogRow::new(
                "custom/free",
                WireFormat::OpenAiChat,
                "https://api.example.test/v1",
            ),
        ];
        let catalog = CustomCatalog::new(rows.clone());
        assert_eq!(catalog.rows(), rows);
    }
}
