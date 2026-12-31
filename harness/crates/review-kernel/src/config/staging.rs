//! Resolves, validates and stages the operator's `review.yaml` and its companions.
//!
//! Repository-relative paths, and absolute paths inside the checkout, are read strictly from the
//! pinned full base commit OID through [`crate::git`]. Absolute paths outside the checkout are
//! validated component by component, read from a checked descriptor, and snapshotted. Staged files
//! go into a fresh private `0700` directory outside the checkout and are written exclusively at
//! `0600`, so a later edit to an external source cannot change the staged bytes.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::yaml;
use super::{LoadEntry, MAX_DECLARATIVE_BYTES, MAX_FILE_BYTES, ReviewFile, Source};
use crate::git::{Git, ReadError, Repo, RepoPath};
use crate::path::MAX_SYMLINK_HOPS;

/// The most `plugins.load` entries one operator config may declare.
pub const MAX_OPERATOR_COMPANIONS: usize = 32;

/// The most leading `..` components an external relative companion may traverse.
pub const MAX_EXTERNAL_COMPANION_UP_DEPTH: usize = 8;

/// The error from operator-config resolution and staging. Every message names
/// `operator-config-file` and the raw path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorConfigError {
    message: String,
}

impl OperatorConfigError {
    fn new(message: impl Into<String>) -> Self {
        OperatorConfigError {
            message: message.into(),
        }
    }

    fn invalid(raw_path: &str, detail: impl fmt::Display) -> Self {
        Self::new(format!(
            "Invalid operator-config-file '{raw_path}': {detail}"
        ))
    }

    fn missing(raw_path: &str, detail: impl fmt::Display) -> Self {
        Self::new(format!(
            "Missing operator-config-file '{raw_path}': {detail}"
        ))
    }

    fn unreadable(raw_path: &str, detail: impl fmt::Display) -> Self {
        Self::new(format!(
            "Unreadable operator-config-file '{raw_path}': {detail}"
        ))
    }

    fn invalid_or_unreadable(raw_path: &str, detail: impl fmt::Display) -> Self {
        Self::new(format!(
            "Invalid or unreadable operator-config-file '{raw_path}': {detail}"
        ))
    }

    fn failed(raw_path: &str, detail: impl fmt::Display) -> Self {
        Self::new(format!(
            "Failed to read operator-config-file '{raw_path}': {detail}"
        ))
    }

    fn unsafe_path(label: &str, raw_path: &str, detail: impl fmt::Display) -> Self {
        Self::new(format!(
            "Unsafe {label} for operator-config-file '{raw_path}': {detail}"
        ))
    }

    /// The message for people.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for OperatorConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OperatorConfigError {}

/// The repository workspace that every resolved path must stay outside.
struct RepoBounds {
    abs: String,
    real: String,
    workspace: String,
}

impl RepoBounds {
    fn new(repo_root: &Path, raw_path: &str) -> Result<Self, OperatorConfigError> {
        let workspace = repo_root
            .to_str()
            .ok_or_else(|| {
                OperatorConfigError::invalid(raw_path, "repository path is not valid UTF-8.")
            })?
            .to_string();
        let abs_path = if repo_root.is_absolute() {
            repo_root.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| {
                    OperatorConfigError::invalid(
                        raw_path,
                        format!("cannot read current directory: {e}"),
                    )
                })?
                .join(repo_root)
        };
        let abs_text = abs_path.to_str().ok_or_else(|| {
            OperatorConfigError::invalid(raw_path, "repository path is not valid UTF-8.")
        })?;
        let abs = posix_normpath(abs_text);
        let real = match fs::canonicalize(&abs_path) {
            Ok(canonical) => {
                let text = canonical.to_str().ok_or_else(|| {
                    OperatorConfigError::invalid(raw_path, "repository path is not valid UTF-8.")
                })?;
                posix_normpath(text)
            }
            Err(_) => abs.clone(),
        };
        Ok(RepoBounds {
            abs,
            real,
            workspace,
        })
    }

    fn reject_inside(
        &self,
        candidate: &str,
        label: &str,
        raw_path: &str,
    ) -> Result<(), OperatorConfigError> {
        if path_within(candidate, &self.real).is_some()
            || path_within(candidate, &self.abs).is_some()
        {
            return Err(OperatorConfigError::unsafe_path(
                label,
                raw_path,
                format!(
                    "'{candidate}' resolves inside repository workspace '{}'.",
                    self.workspace
                ),
            ));
        }
        Ok(())
    }
}

/// Resolves, validates and stages the operator config named by `raw_path`.
///
/// Returns `None` when `raw_path` is empty. A repository-relative path, or an absolute path inside
/// `repo_root`, is read from the exact full commit OID `base_sha` through the hardened git service;
/// any other absolute path is validated, read from a checked descriptor and snapshotted. Stage
/// files are written under a fresh private directory inside `stage_dir`, which must resolve
/// outside `repo_root`.
pub fn resolve_operator_config(
    raw_path: &str,
    repo_root: &Path,
    base_sha: &str,
    stage_dir: &Path,
) -> Result<Option<PathBuf>, OperatorConfigError> {
    if raw_path.is_empty() {
        return Ok(None);
    }
    if raw_path.contains('\0') || raw_path.trim().is_empty() {
        return Err(OperatorConfigError::invalid(
            raw_path,
            "path must be a non-empty file path.",
        ));
    }
    let bounds = RepoBounds::new(repo_root, raw_path)?;
    let stage_text = stage_dir.to_str().ok_or_else(|| {
        OperatorConfigError::invalid(raw_path, "staging directory path is not valid UTF-8.")
    })?;
    if !raw_path.starts_with('/') {
        return stage_from_base(raw_path, raw_path, repo_root, base_sha, stage_text, &bounds)
            .map(Some);
    }
    let norm_abs = posix_normpath(raw_path);
    let rel_in_repo =
        path_within(&norm_abs, &bounds.real).or_else(|| path_within(&norm_abs, &bounds.abs));
    if let Some(rel) = rel_in_repo {
        return stage_from_base(raw_path, &rel, repo_root, base_sha, stage_text, &bounds).map(Some);
    }
    stage_external(raw_path, stage_text, &bounds).map(Some)
}

fn stage_from_base(
    raw_path: &str,
    rel_path: &str,
    repo_root: &Path,
    base_sha: &str,
    stage_dir: &str,
    bounds: &RepoBounds,
) -> Result<PathBuf, OperatorConfigError> {
    validate_stage_parent_outside_repo(stage_dir, raw_path, bounds)?;
    let normalized = sanitize_git_rel_path(rel_path).ok_or_else(|| {
        OperatorConfigError::invalid(
            raw_path,
            format!(
                "{rel_path}: path '{rel_path}' must be a relative file inside the repository without '..', leading '-', or leading ':'."
            ),
        )
    })?;
    if base_sha.is_empty() || base_sha.starts_with('-') {
        return Err(OperatorConfigError::failed(
            raw_path,
            format!("{rel_path}: base commit SHA or git repository is unavailable."),
        ));
    }
    let git = Git::open(repo_root).map_err(|_| {
        OperatorConfigError::failed(
            raw_path,
            format!("{rel_path}: base commit SHA or git repository is unavailable."),
        )
    })?;
    if !is_full_commit_oid(base_sha) {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!(
                "{rel_path}: base commit '{base_sha}' must be a full 40- or 64-character hex commit SHA, not a mutable ref."
            ),
        ));
    }
    let pinned = base_sha.to_ascii_lowercase();
    let repo = Repo::resolve(git, &pinned, &pinned).map_err(|_| {
        OperatorConfigError::failed(
            raw_path,
            format!("{rel_path}: base commit '{base_sha}' is not available in git."),
        )
    })?;
    if !repo.base().as_str().eq_ignore_ascii_case(&pinned) {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!(
                "{rel_path}: base commit '{base_sha}' resolved to commit '{}' rather than matching the exact commit OID.",
                repo.base()
            ),
        ));
    }
    let main = match read_pinned(&repo, &normalized, MAX_FILE_BYTES, raw_path, rel_path)? {
        PinnedRead::Blob(bytes) => BaseBlob {
            path: normalized,
            bytes,
        },
        PinnedRead::Missing => {
            return Err(OperatorConfigError::missing(
                raw_path,
                format!(
                    "{rel_path}: file not found at base commit '{}'.",
                    repo.base()
                ),
            ));
        }
        PinnedRead::Directory => {
            return Err(OperatorConfigError::invalid(
                raw_path,
                format!(
                    "{rel_path}: expected a regular file at base commit '{}', found a directory.",
                    repo.base()
                ),
            ));
        }
    };

    let mut companions: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    seen_paths.insert(main.path.clone());
    let base_dir = posix_dirname(&main.path).to_string();

    for entry in extract_plugins_load_paths(&main.bytes, raw_path)? {
        let kind = entry.kind();
        let comp_raw = entry.path().to_string();
        if comp_raw.contains('\0') {
            return Err(OperatorConfigError::invalid(
                raw_path,
                format!("companion path '{comp_raw}' contains NUL byte."),
            ));
        }
        if comp_raw.starts_with('/') {
            validate_external_absolute_companion(kind, &comp_raw, raw_path, bounds)?;
            continue;
        }
        let comp_posix = comp_raw.replace('\\', "/");
        let joined = if base_dir.is_empty() {
            comp_posix
        } else {
            posix_join(&base_dir, &comp_posix)
        };
        let mut normed = posix_normpath(&joined);
        if kind == "skill" && normed == "." {
            normed = "SKILL.md".to_string();
        }
        if normed == "." || normed == ".." || normed.starts_with("../") || normed.starts_with('/') {
            return Err(OperatorConfigError::invalid(
                raw_path,
                format!(
                    "relative plugins.load companion '{comp_raw}' escapes the repository root."
                ),
            ));
        }
        let label = format!("plugins.load {kind} '{comp_raw}'");
        let Some(comp_blob) = read_base_companion_blob(&repo, &normed, kind, raw_path, &label)?
        else {
            continue;
        };
        if seen_paths.insert(comp_blob.path.clone()) {
            companions.push((comp_blob.path.clone(), comp_blob.bytes.clone()));
        }
        if kind != "profile" {
            continue;
        }
        let Some(prompt_raw) =
            extract_profile_prompt_path(&comp_blob.bytes, &comp_blob.path, raw_path)?
        else {
            continue;
        };
        if prompt_raw.contains('\0') {
            return Err(OperatorConfigError::invalid(
                raw_path,
                format!("profile '{comp_raw}' prompt path contains NUL byte."),
            ));
        }
        let prompt_label = format!("profile '{comp_raw}' prompt '{prompt_raw}'");
        if prompt_raw.starts_with('/') {
            read_bounded_regular_file(
                &prompt_raw,
                raw_path,
                &prompt_label,
                bounds,
                MAX_DECLARATIVE_BYTES,
                true,
            )?;
            continue;
        }
        let profile_dir = posix_dirname(&comp_blob.path);
        let prompt_posix = prompt_raw.replace('\\', "/");
        let prompt_joined = if profile_dir.is_empty() {
            prompt_posix
        } else {
            posix_join(profile_dir, &prompt_posix)
        };
        let prompt_normed = posix_normpath(&prompt_joined);
        if prompt_normed == "."
            || prompt_normed == ".."
            || prompt_normed.starts_with("../")
            || prompt_normed.starts_with('/')
        {
            return Err(OperatorConfigError::invalid(
                raw_path,
                format!("profile '{comp_raw}' prompt '{prompt_raw}' escapes the repository root."),
            ));
        }
        if seen_paths.contains(&prompt_normed) {
            continue;
        }
        match read_pinned(
            &repo,
            &prompt_normed,
            MAX_DECLARATIVE_BYTES,
            raw_path,
            &prompt_label,
        )? {
            PinnedRead::Blob(bytes) => {
                seen_paths.insert(prompt_normed.clone());
                companions.push((prompt_normed, bytes));
            }
            PinnedRead::Missing => {}
            PinnedRead::Directory => {
                return Err(OperatorConfigError::invalid(
                    raw_path,
                    format!(
                        "{prompt_label}: expected a regular file at base commit '{}', found a directory.",
                        repo.base()
                    ),
                ));
            }
        }
    }

    let private_dir = create_private_stage_dir(stage_dir, raw_path, bounds)?;
    let staged_main = write_staged_file_exclusive(&private_dir, &main.path, &main.bytes, raw_path)?;
    for (rel_posix, bytes) in companions {
        write_staged_file_exclusive(&private_dir, &rel_posix, &bytes, raw_path)?;
    }
    Ok(staged_main)
}

fn stage_external(
    raw_path: &str,
    stage_dir: &str,
    bounds: &RepoBounds,
) -> Result<PathBuf, OperatorConfigError> {
    validate_stage_parent_outside_repo(stage_dir, raw_path, bounds)?;
    let resolved_main = resolve_outside_repo(raw_path, raw_path, "file", bounds)?;
    let main_bytes = read_bounded_regular_file(
        &resolved_main,
        raw_path,
        "file",
        bounds,
        MAX_FILE_BYTES,
        false,
    )?
    .expect("a required file read returns its bytes");
    let ext_parent = posix_dirname(&resolved_main).to_string();
    let raw_name = resolved_main.rsplit('/').next().unwrap_or("");
    let main_name = if is_valid_segment(raw_name) {
        raw_name.to_string()
    } else {
        "operator-review.yaml".to_string()
    };

    let mut pending_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen_rel: HashSet<String> = HashSet::new();
    let mut max_up = 0usize;

    for entry in extract_plugins_load_paths(&main_bytes, raw_path)? {
        let kind = entry.kind();
        let comp_raw = entry.path().to_string();
        if comp_raw.contains('\0') {
            return Err(OperatorConfigError::invalid(
                raw_path,
                format!("companion path '{comp_raw}' contains NUL byte."),
            ));
        }
        if comp_raw.starts_with('/') {
            validate_external_absolute_companion(kind, &comp_raw, raw_path, bounds)?;
            continue;
        }
        let comp_posix = posix_normpath(&comp_raw.replace('\\', "/"));
        if comp_posix.starts_with('/') {
            continue;
        }
        if (comp_posix == "." || comp_posix.is_empty()) && kind != "skill" {
            continue;
        }
        let comp_desc = format!("relative plugins.load {kind} '{comp_raw}'");
        account_rel_depth(&comp_posix, &comp_desc, raw_path, &mut max_up)?;
        let comp_src_raw = posix_join(&ext_parent, &comp_raw);
        let comp_label = format!("plugins.load {kind} '{comp_raw}'");
        let comp_resolved = resolve_outside_repo(&comp_src_raw, raw_path, &comp_label, bounds)?;
        let max_bytes = companion_max_bytes(kind);
        let mut staged_target_rel = comp_posix.clone();
        let comp_bytes = if kind == "skill" {
            match fs::symlink_metadata(&comp_resolved) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(OperatorConfigError::invalid_or_unreadable(
                        raw_path,
                        format!("{comp_label}: {e}"),
                    ));
                }
                Ok(meta) if meta.is_dir() => {
                    let skill_md = Path::new(&comp_resolved).join("SKILL.md");
                    let skill_md_text = skill_md.to_str().ok_or_else(|| {
                        OperatorConfigError::invalid(
                            raw_path,
                            format!("{comp_label}: path is not valid UTF-8."),
                        )
                    })?;
                    let skill_label = format!("{comp_label}/SKILL.md");
                    staged_target_rel = posix_normpath(&posix_join(&comp_posix, "SKILL.md"));
                    read_bounded_regular_file(
                        skill_md_text,
                        raw_path,
                        &skill_label,
                        bounds,
                        max_bytes,
                        true,
                    )?
                }
                Ok(_) => read_bounded_regular_file(
                    &comp_resolved,
                    raw_path,
                    &comp_label,
                    bounds,
                    max_bytes,
                    true,
                )?,
            }
        } else {
            read_bounded_regular_file(
                &comp_resolved,
                raw_path,
                &comp_label,
                bounds,
                max_bytes,
                true,
            )?
        };
        let Some(comp_bytes) = comp_bytes else {
            continue;
        };
        account_rel_depth(
            &staged_target_rel,
            &format!("relative plugins.load {kind} '{comp_raw}'"),
            raw_path,
            &mut max_up,
        )?;
        if seen_rel.insert(staged_target_rel.clone()) {
            pending_files.push((staged_target_rel, comp_bytes.clone()));
        }
        if kind != "profile" {
            continue;
        }
        let Some(prompt_raw) = extract_profile_prompt_path(&comp_bytes, &comp_raw, raw_path)?
        else {
            continue;
        };
        if prompt_raw.contains('\0') {
            return Err(OperatorConfigError::invalid(
                raw_path,
                format!("profile '{comp_raw}' prompt path contains NUL byte."),
            ));
        }
        let prompt_desc = format!("profile '{comp_raw}' prompt '{prompt_raw}'");
        if prompt_raw.starts_with('/') {
            read_bounded_regular_file(
                &prompt_raw,
                raw_path,
                &prompt_desc,
                bounds,
                MAX_DECLARATIVE_BYTES,
                true,
            )?;
            continue;
        }
        let profile_dir_rel = posix_dirname(&comp_posix).to_string();
        let prompt_with_slashes = prompt_raw.replace('\\', "/");
        let prompt_joined = if profile_dir_rel.is_empty() {
            prompt_with_slashes
        } else {
            posix_join(&profile_dir_rel, &prompt_with_slashes)
        };
        let prompt_posix = posix_normpath(&prompt_joined);
        account_rel_depth(&prompt_posix, &prompt_desc, raw_path, &mut max_up)?;
        let comp_parent = posix_dirname(&comp_resolved);
        let prompt_src = posix_join(comp_parent, &prompt_raw);
        let prompt_bytes = read_bounded_regular_file(
            &prompt_src,
            raw_path,
            &prompt_desc,
            bounds,
            MAX_DECLARATIVE_BYTES,
            true,
        )?;
        if let Some(prompt_bytes) = prompt_bytes {
            account_rel_depth(&prompt_posix, &prompt_desc, raw_path, &mut max_up)?;
            if seen_rel.insert(prompt_posix.clone()) {
                pending_files.push((prompt_posix, prompt_bytes));
            }
        }
    }

    let prefix_parts = vec!["d"; max_up];
    let prefix = prefix_parts.join("/");
    let main_rel = if prefix.is_empty() {
        main_name
    } else {
        posix_join(&prefix, &main_name)
    };
    let mut seen_staged: HashSet<String> = HashSet::new();
    seen_staged.insert(main_rel.clone());
    let mut staged_companions: Vec<(String, Vec<u8>)> = Vec::new();
    for (rel_posix, bytes) in pending_files {
        let joined = if prefix.is_empty() {
            rel_posix.clone()
        } else {
            posix_join(&prefix, &rel_posix)
        };
        let staged_rel = posix_normpath(&joined);
        if staged_rel == "."
            || staged_rel == ".."
            || staged_rel.starts_with("../")
            || staged_rel.starts_with('/')
        {
            return Err(OperatorConfigError::invalid(
                raw_path,
                format!("relative companion '{rel_posix}' escapes the staging root."),
            ));
        }
        if seen_staged.insert(staged_rel.clone()) {
            staged_companions.push((staged_rel, bytes));
        }
    }

    let private_dir = create_private_stage_dir(stage_dir, raw_path, bounds)?;
    let staged_main = write_staged_file_exclusive(&private_dir, &main_rel, &main_bytes, raw_path)?;
    for (rel_posix, bytes) in staged_companions {
        write_staged_file_exclusive(&private_dir, &rel_posix, &bytes, raw_path)?;
    }
    Ok(staged_main)
}

/// Parses the operator config as a [`ReviewFile`] and returns its `plugins.load` entries.
fn extract_plugins_load_paths(
    bytes: &[u8],
    raw_path: &str,
) -> Result<Vec<LoadEntry>, OperatorConfigError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| OperatorConfigError::invalid(raw_path, "the file is not valid UTF-8"))?;
    let source = Source::OperatorFile(PathBuf::from(raw_path));
    let file: ReviewFile = yaml::parse_review_file(text, &source).map_err(|error| {
        let detail = match error.path.as_deref() {
            Some(path) if !path.is_empty() => format!("{path}: {}", error.message),
            _ => error.message,
        };
        OperatorConfigError::invalid(raw_path, detail)
    })?;
    let load = file
        .plugins
        .and_then(|plugins| plugins.load)
        .unwrap_or_default();
    if load.len() > MAX_OPERATOR_COMPANIONS {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!(
                "'plugins.load' has {} entries, exceeding the maximum of {MAX_OPERATOR_COMPANIONS}.",
                load.len()
            ),
        ));
    }
    Ok(load)
}

/// Reads the optional `prompt` path from a `.json` or Markdown YAML-front-matter profile.
fn extract_profile_prompt_path(
    bytes: &[u8],
    profile_path: &str,
    raw_path: &str,
) -> Result<Option<String>, OperatorConfigError> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        OperatorConfigError::invalid(
            raw_path,
            format!("profile '{profile_path}' is not valid UTF-8."),
        )
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if profile_path.ends_with(".json") {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|e| {
            OperatorConfigError::invalid(
                raw_path,
                format!("profile '{profile_path}' is not valid JSON: {e}"),
            )
        })?;
        let Some(object) = value.as_object() else {
            return Err(OperatorConfigError::invalid(
                raw_path,
                format!("profile '{profile_path}' JSON root must be an object."),
            ));
        };
        return match object.get("prompt") {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(prompt)) if !prompt.is_empty() => {
                Ok(Some(prompt.clone()))
            }
            Some(_) => Err(OperatorConfigError::invalid(
                raw_path,
                format!("profile '{profile_path}' 'prompt' must be a non-empty string."),
            )),
        };
    }
    let normalized = text.replace("\r\n", "\n");
    if !normalized.starts_with("---\n") {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!("profile '{profile_path}' is missing YAML front matter."),
        ));
    }
    let mut fm_lines: Vec<&str> = Vec::new();
    let mut closed = false;
    for line in normalized[4..].split('\n') {
        if line == "---" {
            closed = true;
            break;
        }
        fm_lines.push(line);
    }
    if !closed {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!("profile '{profile_path}' has unterminated YAML front matter."),
        ));
    }
    let front_matter: Option<serde_json::Value> = yaml::parse_declarative(&fm_lines.join("\n"))
        .map_err(|error| {
            let detail = if error.path.is_empty() {
                error.message
            } else {
                format!("{}: {}", error.path, error.message)
            };
            OperatorConfigError::invalid(
                raw_path,
                format!("profile '{profile_path}' front matter error: {detail}"),
            )
        })?;
    let Some(front_matter) = front_matter else {
        return Ok(None);
    };
    let Some(object) = front_matter.as_object() else {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!("profile '{profile_path}' front matter must be a mapping."),
        ));
    };
    match object.get("prompt") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(prompt)) if !prompt.is_empty() => Ok(Some(prompt.clone())),
        Some(_) => Err(OperatorConfigError::invalid(
            raw_path,
            format!("profile '{profile_path}' front-matter 'prompt' must be a non-empty string."),
        )),
    }
}

fn validate_external_absolute_companion(
    kind: &str,
    comp_raw: &str,
    raw_path: &str,
    bounds: &RepoBounds,
) -> Result<(), OperatorConfigError> {
    let label = format!("plugins.load {kind} '{comp_raw}'");
    let resolved = resolve_outside_repo(comp_raw, raw_path, &label, bounds)?;
    let max_bytes = companion_max_bytes(kind);
    if kind == "skill" {
        match fs::symlink_metadata(&resolved) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(OperatorConfigError::invalid_or_unreadable(
                    raw_path,
                    format!("{label}: {e}"),
                ));
            }
            Ok(meta) if meta.is_dir() => {
                let skill_md = Path::new(&resolved).join("SKILL.md");
                let skill_md_text = skill_md.to_str().ok_or_else(|| {
                    OperatorConfigError::invalid(
                        raw_path,
                        format!("{label}: path is not valid UTF-8."),
                    )
                })?;
                let skill_label = format!("{label}/SKILL.md");
                read_bounded_regular_file(
                    skill_md_text,
                    raw_path,
                    &skill_label,
                    bounds,
                    max_bytes,
                    true,
                )?;
                return Ok(());
            }
            Ok(_) => {}
        }
    }
    let data = read_bounded_regular_file(&resolved, raw_path, &label, bounds, max_bytes, true)?;
    if kind != "profile" {
        return Ok(());
    }
    let Some(data) = data else {
        return Ok(());
    };
    let Some(prompt_raw) = extract_profile_prompt_path(&data, comp_raw, raw_path)? else {
        return Ok(());
    };
    if prompt_raw.contains('\0') {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!("profile '{comp_raw}' prompt path contains NUL byte."),
        ));
    }
    let prompt_label = format!("profile '{comp_raw}' prompt '{prompt_raw}'");
    let prompt_target = if prompt_raw.starts_with('/') {
        prompt_raw
    } else {
        let parent = Path::new(&resolved).parent().unwrap_or(Path::new("/"));
        let target = parent.join(&prompt_raw);
        target
            .to_str()
            .ok_or_else(|| {
                OperatorConfigError::invalid(
                    raw_path,
                    format!("{prompt_label}: path is not valid UTF-8."),
                )
            })?
            .to_string()
    };
    read_bounded_regular_file(
        &prompt_target,
        raw_path,
        &prompt_label,
        bounds,
        MAX_DECLARATIVE_BYTES,
        true,
    )?;
    Ok(())
}

fn companion_max_bytes(kind: &str) -> u64 {
    if kind == "profile" || kind == "skill" {
        MAX_DECLARATIVE_BYTES
    } else {
        MAX_FILE_BYTES
    }
}

struct BaseBlob {
    path: String,
    bytes: Vec<u8>,
}

enum PinnedRead {
    Blob(Vec<u8>),
    Missing,
    Directory,
}

fn is_full_commit_oid(rev: &str) -> bool {
    (rev.len() == 40 || rev.len() == 64) && rev.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn read_pinned(
    repo: &Repo,
    rel_path: &str,
    max_bytes: u64,
    raw_path: &str,
    label: &str,
) -> Result<PinnedRead, OperatorConfigError> {
    let repo_path = RepoPath::new(rel_path).map_err(|_| {
        OperatorConfigError::invalid(
            raw_path,
            format!(
                "{label}: path '{rel_path}' must be a relative file inside the repository without '..', leading '-', or leading ':'."
            ),
        )
    })?;
    match repo.read_base_file(&repo_path, max_bytes) {
        Ok(Some(bytes)) => Ok(PinnedRead::Blob(bytes)),
        Ok(None) => Ok(PinnedRead::Missing),
        Err(ReadError::TooLarge { cap }) => Err(OperatorConfigError::invalid(
            raw_path,
            format!("{label}: file exceeds {cap} bytes."),
        )),
        Err(ReadError::NotAFile("a directory")) => Ok(PinnedRead::Directory),
        Err(ReadError::NotAFile(what)) => Err(OperatorConfigError::invalid(
            raw_path,
            format!(
                "{label}: expected a regular file at base commit '{}', found {what}.",
                repo.base()
            ),
        )),
        Err(ReadError::Git(error)) => Err(OperatorConfigError::failed(
            raw_path,
            format!(
                "{label}: cannot read '{rel_path}' at base commit '{}': {error}",
                repo.base()
            ),
        )),
    }
}

fn read_base_companion_blob(
    repo: &Repo,
    normed: &str,
    kind: &str,
    raw_path: &str,
    label: &str,
) -> Result<Option<BaseBlob>, OperatorConfigError> {
    let max_bytes = companion_max_bytes(kind);
    match read_pinned(repo, normed, max_bytes, raw_path, label)? {
        PinnedRead::Blob(bytes) => Ok(Some(BaseBlob {
            path: normed.to_string(),
            bytes,
        })),
        PinnedRead::Missing => Ok(None),
        PinnedRead::Directory if kind == "skill" => {
            let skill_md = format!("{}/SKILL.md", normed.trim_end_matches('/'));
            let skill_label = format!("{label}/SKILL.md");
            match read_pinned(
                repo,
                &skill_md,
                MAX_DECLARATIVE_BYTES,
                raw_path,
                &skill_label,
            )? {
                PinnedRead::Blob(bytes) => Ok(Some(BaseBlob {
                    path: skill_md,
                    bytes,
                })),
                PinnedRead::Missing => Ok(None),
                PinnedRead::Directory => Err(OperatorConfigError::invalid(
                    raw_path,
                    format!(
                        "{skill_label}: expected a regular file at base commit '{}', found a directory.",
                        repo.base()
                    ),
                )),
            }
        }
        PinnedRead::Directory => Err(OperatorConfigError::invalid(
            raw_path,
            format!(
                "{label}: expected a regular file at base commit '{}', found a directory.",
                repo.base()
            ),
        )),
    }
}

fn validate_stage_parent_outside_repo(
    candidate: &str,
    raw_path: &str,
    bounds: &RepoBounds,
) -> Result<String, OperatorConfigError> {
    resolve_outside_repo(candidate, raw_path, "staging directory", bounds)
}

/// Walks `candidate` in POSIX component order, resolving symlinks before `..`, and rejects any
/// step inside the repository workspace.
fn resolve_outside_repo(
    candidate: &str,
    raw_path: &str,
    label: &str,
    bounds: &RepoBounds,
) -> Result<String, OperatorConfigError> {
    if candidate.is_empty() || candidate.contains('\0') {
        return Err(OperatorConfigError::unsafe_path(
            label,
            raw_path,
            format!("path '{candidate}' is empty or contains NUL."),
        ));
    }
    let mut cur;
    let mut queue: VecDeque<String> = candidate
        .split('/')
        .filter(|part| !part.is_empty())
        .map(String::from)
        .collect();
    if candidate.starts_with('/') {
        cur = "/".to_string();
    } else {
        let cwd = std::env::current_dir().map_err(|e| {
            OperatorConfigError::unsafe_path(
                label,
                raw_path,
                format!("cannot read current directory: {e}"),
            )
        })?;
        let real = fs::canonicalize(&cwd).map_err(|e| {
            OperatorConfigError::unsafe_path(
                label,
                raw_path,
                format!("cannot resolve current directory: {e}"),
            )
        })?;
        cur = real
            .to_str()
            .ok_or_else(|| {
                OperatorConfigError::unsafe_path(
                    label,
                    raw_path,
                    "current directory is not valid UTF-8.",
                )
            })?
            .to_string();
        bounds.reject_inside(&cur, label, raw_path)?;
    }
    bounds.reject_inside(&cur, label, raw_path)?;
    let mut missing_started = false;
    let mut hops = 0usize;
    while let Some(part) = queue.pop_front() {
        if part == "." {
            if !missing_started && !queue.is_empty() {
                let meta = fs::symlink_metadata(&cur).map_err(|e| {
                    OperatorConfigError::unsafe_path(
                        label,
                        raw_path,
                        format!("could not inspect '{cur}': {e}"),
                    )
                })?;
                if !meta.is_dir() {
                    return Err(OperatorConfigError::unsafe_path(
                        label,
                        raw_path,
                        format!("'{cur}' is not a directory."),
                    ));
                }
            }
            continue;
        }
        if part == ".." {
            if missing_started {
                return Err(OperatorConfigError::unsafe_path(
                    label,
                    raw_path,
                    format!("'{candidate}' traverses '..' through non-existent path '{cur}'."),
                ));
            }
            let meta = fs::symlink_metadata(&cur).map_err(|e| {
                OperatorConfigError::unsafe_path(
                    label,
                    raw_path,
                    format!("could not inspect '{cur}': {e}"),
                )
            })?;
            if !meta.is_dir() {
                return Err(OperatorConfigError::unsafe_path(
                    label,
                    raw_path,
                    format!("'{candidate}' traverses '..' through non-directory '{cur}'."),
                ));
            }
            cur = posix_dirname(&cur).to_string();
            if cur.is_empty() {
                cur = "/".to_string();
            }
            bounds.reject_inside(&cur, label, raw_path)?;
            continue;
        }
        if missing_started {
            cur = join_component(&cur, &part);
            bounds.reject_inside(&cur, label, raw_path)?;
            continue;
        }
        let parent_meta = fs::symlink_metadata(&cur).map_err(|e| {
            OperatorConfigError::unsafe_path(
                label,
                raw_path,
                format!("could not inspect '{cur}': {e}"),
            )
        })?;
        if !parent_meta.is_dir() {
            return Err(OperatorConfigError::unsafe_path(
                label,
                raw_path,
                format!("intermediate component '{cur}' is not a directory."),
            ));
        }
        let next_path = join_component(&cur, &part);
        let meta = match fs::symlink_metadata(&next_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing_started = true;
                cur = next_path;
                bounds.reject_inside(&cur, label, raw_path)?;
                continue;
            }
            Err(e) => {
                return Err(OperatorConfigError::unsafe_path(
                    label,
                    raw_path,
                    format!("could not inspect '{next_path}': {e}"),
                ));
            }
        };
        if meta.file_type().is_symlink() {
            if queue.is_empty() {
                return Err(OperatorConfigError::unsafe_path(
                    label,
                    raw_path,
                    format!("'{candidate}' must not be a symlink."),
                ));
            }
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                return Err(OperatorConfigError::unsafe_path(
                    label,
                    raw_path,
                    format!("'{candidate}' exceeded maximum symlink depth ({MAX_SYMLINK_HOPS})."),
                ));
            }
            let target = fs::read_link(&next_path).map_err(|e| {
                OperatorConfigError::unsafe_path(
                    label,
                    raw_path,
                    format!("could not read symlink '{next_path}': {e}"),
                )
            })?;
            let target_text = target.to_str().ok_or_else(|| {
                OperatorConfigError::unsafe_path(
                    label,
                    raw_path,
                    "symlink target is not valid UTF-8.",
                )
            })?;
            let target_parts: Vec<String> = target_text
                .split('/')
                .filter(|seg| !seg.is_empty())
                .map(String::from)
                .collect();
            if target_text.starts_with('/') {
                cur = "/".to_string();
            }
            for seg in target_parts.into_iter().rev() {
                queue.push_front(seg);
            }
            bounds.reject_inside(&cur, label, raw_path)?;
            continue;
        }
        cur = next_path;
        bounds.reject_inside(&cur, label, raw_path)?;
        if !queue.is_empty() && !meta.is_dir() {
            return Err(OperatorConfigError::unsafe_path(
                label,
                raw_path,
                format!("intermediate component '{cur}' is not a directory."),
            ));
        }
    }
    bounds.reject_inside(&cur, label, raw_path)?;
    Ok(cur)
}

fn open_read_nofollow(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Validates and reads a regular file outside the checkout directly from its checked descriptor.
fn read_bounded_regular_file(
    candidate: &str,
    raw_path: &str,
    label: &str,
    bounds: &RepoBounds,
    max_bytes: u64,
    allow_missing: bool,
) -> Result<Option<Vec<u8>>, OperatorConfigError> {
    let resolved = resolve_outside_repo(candidate, raw_path, label, bounds)?;
    let file = match open_read_nofollow(Path::new(&resolved)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if allow_missing {
                return Ok(None);
            }
            return Err(OperatorConfigError::missing(
                raw_path,
                format!("{label} does not exist."),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(OperatorConfigError::unreadable(
                raw_path,
                format!("{label}: {e}"),
            ));
        }
        Err(e) => {
            return Err(OperatorConfigError::invalid_or_unreadable(
                raw_path,
                format!("{label}: {e}"),
            ));
        }
    };
    let meta = file.metadata().map_err(|e| {
        OperatorConfigError::invalid_or_unreadable(raw_path, format!("{label}: {e}"))
    })?;
    if !meta.is_file() {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!("{label} must be a regular file."),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        if root && (meta.mode() & 0o444) == 0 {
            return Err(OperatorConfigError::unreadable(
                raw_path,
                format!("{label} has no read permissions."),
            ));
        }
    }
    if meta.len() > max_bytes {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!("{label} exceeds {max_bytes} bytes."),
        ));
    }
    let mut bytes = Vec::new();
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut bytes).map_err(|e| {
        OperatorConfigError::invalid_or_unreadable(raw_path, format!("{label}: {e}"))
    })?;
    if bytes.len() as u64 > max_bytes {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!("{label} exceeds {max_bytes} bytes."),
        ));
    }
    Ok(Some(bytes))
}

fn account_rel_depth(
    rel_posix: &str,
    desc: &str,
    raw_path: &str,
    max_up: &mut usize,
) -> Result<(), OperatorConfigError> {
    let up = rel_posix
        .split('/')
        .take_while(|part| *part == "..")
        .count();
    if up > MAX_EXTERNAL_COMPANION_UP_DEPTH {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!(
                "{desc} traverses more than {MAX_EXTERNAL_COMPANION_UP_DEPTH} parent directories."
            ),
        ));
    }
    *max_up = (*max_up).max(up);
    Ok(())
}

fn create_private_stage_dir(
    stage_dir: &str,
    raw_path: &str,
    bounds: &RepoBounds,
) -> Result<PathBuf, OperatorConfigError> {
    let validated = validate_stage_parent_outside_repo(stage_dir, raw_path, bounds)?;
    fs::create_dir_all(&validated).map_err(|e| {
        OperatorConfigError::new(format!(
            "Cannot create staging directory for operator-config-file '{raw_path}': {e}"
        ))
    })?;
    let validated = validate_stage_parent_outside_repo(&validated, raw_path, bounds)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("bytemark-opcfg-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir_in(&validated).map_err(|e| {
        OperatorConfigError::new(format!(
            "Cannot create staging directory for operator-config-file '{raw_path}': {e}"
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).map_err(|e| {
            OperatorConfigError::new(format!(
                "Cannot create staging directory for operator-config-file '{raw_path}': {e}"
            ))
        })?;
    }
    let private = dir.keep();
    let private_text = private.to_str().ok_or_else(|| {
        OperatorConfigError::new(format!(
            "Cannot create staging directory for operator-config-file '{raw_path}': path is not valid UTF-8"
        ))
    })?;
    let checked = validate_stage_parent_outside_repo(private_text, raw_path, bounds)?;
    Ok(PathBuf::from(checked))
}

fn write_staged_file_exclusive(
    private_dir: &Path,
    rel_posix: &str,
    data: &[u8],
    raw_path: &str,
) -> Result<PathBuf, OperatorConfigError> {
    let segments: Vec<&str> = rel_posix
        .split('/')
        .filter(|segment| *segment != ".")
        .collect();
    if segments.is_empty()
        || segments
            .iter()
            .any(|segment| segment.is_empty() || *segment == "..")
    {
        return Err(OperatorConfigError::invalid(
            raw_path,
            format!("staged target '{rel_posix}' is not a valid relative path."),
        ));
    }
    let mut cur = private_dir.to_path_buf();
    for segment in &segments[..segments.len() - 1] {
        cur.push(segment);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(OperatorConfigError::unsafe_path(
                    "staging directory",
                    raw_path,
                    format!("staged target '{}' is a symlink.", cur.display()),
                ));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(OperatorConfigError::invalid(
                    raw_path,
                    format!("staged target '{}' is not a directory.", cur.display()),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|e| {
                    OperatorConfigError::failed(
                        raw_path,
                        format!("cannot create staged directory '{}': {e}", cur.display()),
                    )
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&cur, fs::Permissions::from_mode(0o700)).map_err(|e| {
                        OperatorConfigError::failed(
                            raw_path,
                            format!(
                                "cannot set staged directory permissions '{}': {e}",
                                cur.display()
                            ),
                        )
                    })?;
                }
            }
            Err(e) => {
                return Err(OperatorConfigError::failed(
                    raw_path,
                    format!("cannot inspect staged directory '{}': {e}", cur.display()),
                ));
            }
        }
    }
    let target = cur.join(segments[segments.len() - 1]);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    let mut file = options.open(&target).map_err(|e| {
        OperatorConfigError::failed(
            raw_path,
            format!("cannot create staged file '{}': {e}", target.display()),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| {
                OperatorConfigError::failed(
                    raw_path,
                    format!(
                        "cannot set staged file permissions '{}': {e}",
                        target.display()
                    ),
                )
            })?;
    }
    file.write_all(data).map_err(|e| {
        OperatorConfigError::failed(
            raw_path,
            format!("cannot write staged file '{}': {e}", target.display()),
        )
    })?;
    Ok(target)
}

fn sanitize_git_rel_path(rel_path: &str) -> Option<String> {
    if rel_path.is_empty()
        || rel_path.contains('\0')
        || rel_path.starts_with('/')
        || rel_path.starts_with('-')
        || rel_path.starts_with(':')
        || Path::new(rel_path).is_absolute()
    {
        return None;
    }
    let posix = rel_path.replace('\\', "/");
    let parts: Vec<&str> = posix.split('/').filter(|segment| *segment != ".").collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|segment| segment.is_empty() || *segment == "..")
    {
        return None;
    }
    Some(parts.join("/"))
}

fn is_valid_segment(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 || name == "." || name == ".." {
        return false;
    }
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && bytes.all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'_' || byte == b'-'
        })
}

fn join_component(directory: &str, part: &str) -> String {
    if directory.ends_with('/') {
        format!("{directory}{part}")
    } else {
        format!("{directory}/{part}")
    }
}

fn posix_join(directory: &str, part: &str) -> String {
    if part.starts_with('/') {
        return part.to_string();
    }
    if directory.is_empty() {
        return part.to_string();
    }
    join_component(directory, part)
}

fn posix_split(path: &str) -> (&str, &str) {
    let index = path.rfind('/').map_or(0, |at| at + 1);
    let head = &path[..index];
    let tail = &path[index..];
    let head = if !head.is_empty() && head.bytes().all(|byte| byte == b'/') {
        head
    } else {
        head.trim_end_matches('/')
    };
    (head, tail)
}

fn posix_dirname(path: &str) -> &str {
    posix_split(path).0
}

fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part != ".." || (initial_slashes == 0 && parts.is_empty()) || parts.last() == Some(&"..")
        {
            parts.push(part);
        } else if !parts.is_empty() {
            parts.pop();
        }
    }
    let mut result = parts.join("/");
    if initial_slashes > 0 {
        result = format!("{}{}", "/".repeat(initial_slashes), result);
    }
    if result.is_empty() {
        ".".to_string()
    } else {
        result
    }
}

fn path_within(candidate: &str, root: &str) -> Option<String> {
    if candidate == root {
        return Some(".".to_string());
    }
    let prefix = if root.ends_with('/') {
        root.to_string()
    } else {
        format!("{root}/")
    };
    candidate.strip_prefix(&prefix).map(|rest| rest.to_string())
}
