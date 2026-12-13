//! Only the config loader names the YAML crate (#44): `config/yaml.rs` in its code, and the
//! kernel's and the workspace's manifests in Cargo.

use std::fs;
use std::path::{Path, PathBuf};

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                files(&path, out);
            }
        } else if name.ends_with(".rs") || name == "Cargo.toml" {
            out.push(path);
        }
    }
}

#[test]
fn only_the_config_loader_names_serde_saphyr() {
    let harness = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let harness = harness.canonicalize().unwrap();
    let allowed = [
        "Cargo.toml",
        "crates/review-kernel/Cargo.toml",
        "crates/review-kernel/src/config/yaml.rs",
        // This test names the crate to look for it.
        "crates/review-kernel/tests/yaml_crate_boundary.rs",
    ];
    let mut all = Vec::new();
    files(&harness, &mut all);
    let mut offenders = Vec::new();
    for path in all {
        let text = fs::read_to_string(&path).unwrap();
        if text.contains("serde_saphyr") || text.contains("serde-saphyr") {
            let rel = path
                .strip_prefix(&harness)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if !allowed.contains(&rel.as_str()) {
                offenders.push(rel);
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "these files name serde-saphyr: {offenders:?}"
    );
}
