//! Only the config loader and `Repo`'s `RepoFiles` implementation may call `read_head_file`.
//! Repo config, profiles, prompts and repo plugins load from the base commit via
//! `Repo::read_base_file`; code-inspection tools reach the PR head tree only through `ToolCtx`'s
//! read-only `RepoFiles` handle.

use std::fs;
use std::path::{Path, PathBuf};

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                rs_files(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

#[test]
fn only_config_loading_and_repo_files_handle_call_read_head_file() {
    let harness = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let harness = harness.canonicalize().unwrap();
    let allowed = [
        "crates/review-kernel/src/git.rs",
        "crates/review-kernel/src/config/mod.rs",
        // This test names the method to look for it.
        "crates/review-kernel/tests/head_read_boundary.rs",
    ];
    let mut all = Vec::new();
    rs_files(&harness, &mut all);
    let mut offenders = Vec::new();
    for path in all {
        let text = fs::read_to_string(&path).unwrap();
        if text.contains("read_head_file") {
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
        "these files name read_head_file: {offenders:?}"
    );
}
