//! `RepoLayer::from_text` labels any text as the base commit's repo config, so only tests may
//! call it: it exists under `cfg(test)` or the kernel's `test-support` feature, and only a
//! dev-dependency turns that feature on: the kernel's own, and the binary crate's for its
//! in-process FF-0003-11 case. Cargo never builds a dev-dependency's features into a default
//! build, and CI checks the binary's feature tree for `test-support`. A release build of the
//! binary has no route around the commit that `Operator::read_repo` selects.
//!
//! The recorded GitHub PR fixture follows the same boundary: it exists under `cfg(test)` or the
//! kernel's `github-fixture` feature, which only `test-support` and the binary's `test-provider`
//! mode turn on. The host exposes no caller-supplied `GitHubPrReader` override.

use std::fs;
use std::path::{Path, PathBuf};

fn manifests(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                manifests(&path, out);
            }
        } else if name == "Cargo.toml" {
            out.push(path);
        }
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

/// The `[section]` headers of `text`, each with the lines under it.
fn sections(text: &str) -> Vec<(&str, Vec<&str>)> {
    let mut out: Vec<(&str, Vec<&str>)> = vec![("", Vec::new())];
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            out.push((line, Vec::new()));
        } else if !line.starts_with('#') {
            out.last_mut().unwrap().1.push(line);
        }
    }
    out
}

#[test]
fn from_text_exists_only_for_tests() {
    let kernel = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let source = fs::read_to_string(kernel.join("src/config/mod.rs")).unwrap();
    let lines: Vec<&str> = source.lines().map(str::trim).collect();
    let at = lines
        .iter()
        .position(|line| line.starts_with("pub fn from_text("))
        .expect("RepoLayer::from_text is defined in config/mod.rs");
    let attributes: Vec<&str> = lines[..at]
        .iter()
        .rev()
        .take_while(|line| line.starts_with("#[") || line.starts_with("///"))
        .copied()
        .collect();
    assert!(
        attributes.contains(&r#"#[cfg(any(test, feature = "test-support"))]"#),
        "RepoLayer::from_text is not gated to tests: {attributes:?}"
    );
}

#[test]
fn github_loopback_tcp_exists_only_for_tests() {
    let kernel = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let source = fs::read_to_string(kernel.join("src/github.rs")).unwrap();
    let lines: Vec<&str> = source.lines().map(str::trim).collect();
    let at = lines
        .iter()
        .position(|line| line.starts_with("pub fn with_loopback_tcp("))
        .expect("GitHubPrConfig::with_loopback_tcp is defined in github.rs");
    let attributes: Vec<&str> = lines[..at]
        .iter()
        .rev()
        .take_while(|line| line.starts_with("#[") || line.starts_with("///"))
        .copied()
        .collect();
    assert!(
        attributes.contains(&r#"#[cfg(any(test, feature = "test-support"))]"#),
        "GitHubPrConfig::with_loopback_tcp is not gated to tests: {attributes:?}"
    );
}

#[test]
fn only_a_dev_dependency_turns_on_test_support() {
    let kernel = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    let harness = kernel.join("../..").canonicalize().unwrap();
    let binary = harness.join("crates/bytemark-review/Cargo.toml");
    let mut all = Vec::new();
    manifests(&harness, &mut all);
    let mut offenders = Vec::new();
    for path in all {
        let text = fs::read_to_string(&path).unwrap();
        for (header, lines) in sections(&text) {
            if !lines.iter().any(|line| line.contains("test-support")) {
                continue;
            }
            let allowed = (path == kernel.join("Cargo.toml")
                && (header == "[features]" || header == "[dev-dependencies]"))
                || (path == binary && header == "[dev-dependencies]");
            if !allowed {
                offenders.push(format!("{} {header}", path.display()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "these manifest sections name test-support: {offenders:?}"
    );
}

#[test]
fn github_fixture_is_gated_and_no_reader_override_exists() {
    let kernel = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    let source = fs::read_to_string(kernel.join("src/lib.rs")).unwrap();
    let lines: Vec<&str> = source.lines().map(str::trim).collect();
    let at = lines
        .iter()
        .position(|line| *line == "mod github_fixture;")
        .expect("review-kernel declares the github_fixture module");
    let attributes: Vec<&str> = lines[..at]
        .iter()
        .rev()
        .take_while(|line| line.starts_with("#[") || line.starts_with("///"))
        .copied()
        .collect();
    assert!(
        attributes.contains(&r#"#[cfg(any(test, feature = "github-fixture"))]"#),
        "github_fixture is not gated to the fixture feature: {attributes:?}"
    );
    // Any module of the crate can hold an `impl Host` block, so read them all.
    let mut sources = Vec::new();
    rust_files(&kernel.join("src"), &mut sources);
    assert!(sources.contains(&kernel.join("src/subagent.rs")));
    for path in sources {
        let source = fs::read_to_string(&path).unwrap();
        assert!(
            !source.contains("fn with_github_pr_reader("),
            "Host must not expose a caller-supplied GitHubPrReader override: {}",
            path.display()
        );
        assert!(
            !source.contains("GitHubPrSource::Reader"),
            "Host must not store a caller-supplied GitHubPrReader: {}",
            path.display()
        );
    }
}
