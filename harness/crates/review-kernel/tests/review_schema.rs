//! FF-0003-8: the committed `harness/schemas/review.schema.json` matches the schema generated
//! from the Rust config types.
//!
//! To regenerate the file after a change to the config types, run:
//! `BYTEMARK_UPDATE_SCHEMA=1 cargo test -p review-kernel --test review_schema`

use std::path::PathBuf;

use review_kernel::config::{self, Source};
use serde_json::{Value, json};

fn committed_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schemas/review.schema.json")
}

#[test]
fn ff_0003_8_the_committed_schema_matches_the_config_types() {
    let generated = config::schema_json();
    let path = committed_path();
    if std::env::var_os("BYTEMARK_UPDATE_SCHEMA").is_some() {
        std::fs::write(&path, &generated).unwrap();
    }
    let committed = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    assert!(
        committed == generated,
        "FF-0003-8: harness/schemas/review.schema.json differs from the schema of the config types. \
         Regenerate it with `BYTEMARK_UPDATE_SCHEMA=1 cargo test -p review-kernel --test review_schema` \
         and commit the result."
    );
}

fn validator() -> jsonschema::Validator {
    let schema: Value = serde_json::from_str(&config::schema_json()).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

#[test]
fn the_full_example_passes_the_schema() {
    let source = Source::Defaults;
    let file = config::parse(include_str!("fixtures/full-operator.yaml"), &source).unwrap();
    let value = serde_json::to_value(&file).unwrap();
    let errors: Vec<String> = validator()
        .iter_errors(&value)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:#?}");
}

#[test]
fn the_schema_refuses_what_the_loader_refuses() {
    let validator = validator();
    for bad in [
        json!({}),
        json!({"version": 2}),
        json!({"version": 0}),
        json!({"version": 1, "plugins": {"tools": {"enabel": ["shell"]}}}),
        json!({"version": 1, "surprise": true}),
        json!({"version": 1, "plugins": {"load": [{"process": "./x"}]}}),
        json!({"version": 1, "plugins": {"tools": {"enable": ["Shell"]}}}),
        json!({"version": 1, "settings": {"budget": {"run-time": "30 minutes"}}}),
        json!({"version": 1, "settings": {"budget": {"max-turns": 0}}}),
        json!({"version": 1, "settings": {"budget": {"max-turns": "many"}}}),
        json!({"version": 1, "settings": {"budget": {"max-tool-output-bytes-per-pass": 0}}}),
        json!({"version": 1, "settings": {"budget": {"max-tool-output-bytes-per-pass": -1}}}),
        json!({"version": 1, "settings": {"budget": {"max-tool-output-bytes-per-pass": "many"}}}),
        json!({"version": 1, "settings": {"spin-loop": {"max-identical-calls": 0}}}),
        json!({"version": 1, "settings": {"spin-loop": {"max-identical-calls": -1}}}),
        json!({"version": 1, "settings": {"spin-loop": {"max-identical-calls": 2.5}}}),
        json!({"version": 1, "settings": {"spin-loop": {"max-identical-calls": "3"}}}),
        json!({"version": 1, "settings": {"spin-loop": {"max-identical-calls": 4_294_967_296_u64}}}),
        json!({"version": 1, "settings": {"spin-loop": {"max-calls": 3}}}),
        json!({"version": 1, "providers": [{"id": "x", "origin": "https://u:p@host"}]}),
        json!({"version": 1, "providers": [{"id": "x", "origin": "https://host:65536"}]}),
        json!({"version": 1, "providers": [{"id": "x", "origin": "https://host:065536"}]}),
        json!({"version": 1, "providers": [{"id": "x", "origin": "https://host:99999"}]}),
        json!({"version": 1, "repo-config-source": "tip"}),
        json!({"version": 1, "models": {"retry": {"resends-per-run": -1}}}),
        json!({"version": 1, "models": {"chains": {"default": []}}}),
        json!({"version": 1, "plugins": {"load": [{"profile": ""}]}}),
        json!({"version": 1, "providers": null}),
        json!({"version": 1, "grants": null}),
        json!({"version": 1, "grants": {"env-allowlist": null}}),
        json!({"version": 1, "grants": {"output-bounds": null}}),
        json!({"version": 1, "repo-config-source": null}),
        json!({"version": 1, "plugins": {"guards": {"require": null}}}),
        json!({"version": 1, "plugins": {"filters": {"require": null}}}),
        json!({"version": 1, "plugins": {"tools": {"order": ["shell"]}}}),
    ] {
        assert!(!validator.is_valid(&bad), "the schema accepts {bad}");
    }
    assert!(
        validator.is_valid(&json!({"version": 1, "plugins": {"tools": {"disable": ["shell"]}}}))
    );
    assert!(validator.is_valid(&json!({"version": 1, "settings": {"budget": {"max-turns": 30}}})));
    for limit in [1, 3, u32::MAX] {
        assert!(validator.is_valid(
            &json!({"version": 1, "settings": {"spin-loop": {"max-identical-calls": limit}}})
        ));
    }
    assert!(validator.is_valid(
        &json!({"version": 1, "settings": {"budget": {"max-tool-output-bytes-per-pass": 262144}}})
    ));
    assert!(validator.is_valid(
        &json!({"version": 1, "plugins": {"filters": {"order": ["schema", "in-diff"]}}})
    ));
    assert!(validator.is_valid(
        &json!({"version": 1, "providers": [{"id": "x", "origin": "https://host:65535/v1"}]})
    ));
    assert!(
        validator.is_valid(
            &json!({"version": 1, "providers": [{"id": "x", "origin": "https://host:01"}]})
        )
    );
    assert!(validator.is_valid(
        &json!({"version": 1, "providers": [{"id": "x", "origin": "https://host:08443"}]})
    ));
    assert!(
        validator.is_valid(
            &json!({"version": 1, "providers": [{"id": "x", "origin": "https://host:0"}]})
        )
    );
}
