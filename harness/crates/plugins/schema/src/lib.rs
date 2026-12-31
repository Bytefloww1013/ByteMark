//! The `schema` filter. It checks the final answer's result block against the shared
//! result-block schema, `schemas/review-result.schema.json`, compiled into the binary.
//!
//! The schema is checked in full. Remote references are never fetched: the validator has no HTTP
//! resolver, and its retriever refuses every URI.

use std::sync::LazyLock;

use jsonschema::{Retrieve, Uri, Validator};
use plugin_api::{
    API_VERSION, Answer, BoxFuture, FilterCtx, FindingFilter, Manifest, Plugin, PluginError,
};
use serde_json::Value;

pub const ID: &str = "schema";

/// The shared result-block schema, the same file that the ByteMark Action's prompt reads.
pub const SCHEMA_TEXT: &str = include_str!("../../../../../schemas/review-result.schema.json");

struct NoRemote;

impl Retrieve for NoRemote {
    fn retrieve(
        &self,
        uri: &Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err(format!("the result-block schema may not fetch {uri}").into())
    }
}

/// Builds the validator for a schema document, with remote retrieval refused.
pub fn build_validator(schema: &Value) -> Result<Validator, String> {
    jsonschema::draft202012::options()
        .with_retriever(NoRemote)
        .build(schema)
        .map_err(|e| e.to_string())
}

static VALIDATOR: LazyLock<Validator> = LazyLock::new(|| {
    let schema: Value =
        serde_json::from_str(SCHEMA_TEXT).expect("the shared result-block schema is valid JSON");
    build_validator(&schema).expect("the shared result-block schema compiles")
});

/// Checks one result block against the shared schema. Returns every error, with its JSON path.
pub fn validate_block(block: &Value) -> Result<(), Vec<String>> {
    let errors: Vec<String> = VALIDATOR
        .iter_errors(block)
        .map(|e| {
            let path = e.instance_path().to_string();
            let path = if path.is_empty() {
                "/".to_string()
            } else {
                path
            };
            format!("{path}: {e}")
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// The `schema` filter.
pub struct SchemaFilter {
    manifest: Manifest,
}

impl SchemaFilter {
    pub fn new() -> Self {
        SchemaFilter {
            manifest: Manifest::new(ID, API_VERSION, []),
        }
    }
}

impl Default for SchemaFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for SchemaFilter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

fn check(answer: &Answer) -> Result<(), PluginError> {
    let bad = |message: String| Err(PluginError::BadResult(message));
    let Some(block) = plugin_api::result_block(&answer.text) else {
        return bad("the final answer has no closed opencode-review-result block".to_string());
    };
    let value: Value = match serde_json::from_str(&block) {
        Ok(value) => value,
        Err(e) => return bad(format!("the result block is not valid JSON: {e}")),
    };
    if let Err(errors) = validate_block(&value) {
        return bad(format!(
            "the result block breaks the shared result-block schema: {}",
            errors.join("; ")
        ));
    }
    if answer.result.is_none() {
        return bad("the result block did not parse into a review result".to_string());
    }
    Ok(())
}

impl FindingFilter for SchemaFilter {
    fn filter<'a>(
        &'a self,
        _ctx: &'a FilterCtx,
        answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>> {
        Box::pin(async move { check(&answer).map(|()| answer) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_api::ReviewResult;

    fn answer(block: &str) -> Answer {
        let text = format!("## Summary\nOk.\n\n```opencode-review-result\n{block}\n```\n");
        let result = serde_json::from_str::<ReviewResult>(block).ok();
        Answer::new(text, result)
    }

    #[test]
    fn the_schema_example_passes() {
        let schema: Value = serde_json::from_str(SCHEMA_TEXT).unwrap();
        for example in schema["examples"].as_array().unwrap() {
            assert_eq!(validate_block(example), Ok(()));
        }
    }

    #[test]
    fn accepts_a_valid_block() {
        assert_eq!(
            check(&answer(
                r#"{"merge_risk":1,"max_severity":"none","findings":[]}"#
            )),
            Ok(())
        );
    }

    #[test]
    fn rejects_a_block_that_breaks_the_schema() {
        let err = check(&answer(r#"{"merge_risk":9}"#)).unwrap_err();
        assert_eq!(err.class(), "bad-result");
        assert!(err.message().contains("/merge_risk"), "{err}");
    }

    #[test]
    fn rejects_an_unknown_key_that_the_typed_result_would_drop() {
        let a = answer(r#"{"merge_risk":1,"extra":true}"#);
        assert!(a.result.is_some());
        assert!(check(&a).is_err());
    }

    #[test]
    fn rejects_findings_that_miss_a_required_field() {
        for field in ["id", "file", "severity", "title", "summary"] {
            let mut finding = serde_json::json!({
                "id": "F1",
                "file": "a.rs",
                "severity": "low",
                "title": "T",
                "summary": "S."
            });
            finding.as_object_mut().unwrap().remove(field);
            let block = serde_json::json!({"merge_risk": 1, "findings": [finding]});
            let errors = validate_block(&block).unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("/findings/0") && error.contains(field)),
                "missing {field}: {errors:?}"
            );
        }
    }

    #[test]
    fn rejects_unknown_root_and_finding_keys() {
        assert!(validate_block(&serde_json::json!({"merge_risk": 1, "extra": true})).is_err());
        let finding = serde_json::json!({
            "id": "F1",
            "file": "a.rs",
            "severity": "low",
            "title": "T",
            "summary": "S.",
            "extra": true
        });
        let block = serde_json::json!({"merge_risk": 1, "findings": [finding]});
        let errors = validate_block(&block).unwrap_err();
        assert!(
            errors.iter().any(|error| error.contains("/findings/0")),
            "{errors:?}"
        );
    }

    #[test]
    fn rejects_a_result_that_did_not_parse() {
        let err = check(&Answer::new("## Summary\nNo block.\n", None)).unwrap_err();
        assert!(
            err.message()
                .contains("no closed opencode-review-result block"),
            "{err}"
        );
        let err = check(&answer("{not json")).unwrap_err();
        assert!(err.message().contains("not valid JSON"), "{err}");
    }

    #[test]
    fn never_fetches_a_remote_reference() {
        let schema = serde_json::json!({"$ref": "https://example.invalid/remote.json"});
        let err = build_validator(&schema).unwrap_err();
        assert!(err.contains("may not fetch"), "{err}");
    }
}
