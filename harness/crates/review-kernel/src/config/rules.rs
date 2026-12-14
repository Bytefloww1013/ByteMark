//! Loader and validator for Shape A declarative YAML rules files (`plugins.load[].rules`).
//!
//! Reads repo-layer rules strictly from the pinned base commit (`Repo::read_base_file`, never PR
//! head) and operator-layer rules from the local filesystem with non-blocking no-follow reads and
//! checkout-overlap protection. All YAML parsing stays inside [`super::yaml`].

use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use globset::GlobBuilder;
use plugin_api::{
    API_VERSION, FilterAction, FilterRule, LoadedRules, Severity, StructuralRule,
    render_structural_rules_block,
};
use serde::Deserialize;

use super::{Config, ConfigError, LoadEntry, MAX_FILE_BYTES, Source, resolve_catalog_path, yaml};
use crate::git::{ReadError, Repo, RepoPath};

/// Maximum number of `- rules: <path>` entries allowed in `plugins.load` (checked before I/O).
pub const MAX_RULES_FILES: usize = 8;

/// Maximum number of structural `checks` rules in one rules file.
pub const MAX_CHECKS_PER_FILE: usize = 32;

/// Maximum number of finding `filters` rules in one rules file.
pub const MAX_FILTERS_PER_FILE: usize = 32;

/// Maximum number of glob patterns in one rule's `paths` list.
pub const MAX_GLOBS_PER_RULE: usize = 16;

/// Maximum UTF-8 byte length of a single glob pattern.
pub const MAX_GLOB_BYTES: usize = 256;

/// Maximum UTF-8 byte length of an optional rule `id`.
pub const MAX_ID_BYTES: usize = 128;

/// Maximum UTF-8 byte length of one structural rule's `check` text.
pub const MAX_CHECK_BYTES: usize = 1000;

/// Maximum number of brace groups `{...}` in a single glob pattern to prevent exponential blowup.
const MAX_GLOB_BRACE_GROUPS: usize = 4;

/// Maximum number of comma-separated alternatives inside braces in a single glob pattern.
const MAX_GLOB_BRACE_COMMAS: usize = 16;

const MAX_SYMLINK_HOPS: usize = 40;

/// What [`read_rules_entries`] loaded: the validated rules plus every resolved operator-layer
/// rules path (which joins `harness_private_paths` so the shell sandbox never mounts it).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedRulesResult {
    pub rules: LoadedRules,
    pub operator_paths: Vec<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawRulesFile {
    #[allow(dead_code)]
    api: u32,
    #[serde(default)]
    checks: Vec<RawCheckRule>,
    #[serde(default)]
    filters: Vec<RawFilterRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawCheckRule {
    #[serde(default)]
    id: Option<String>,
    paths: Vec<String>,
    check: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawFilterRule {
    #[serde(default)]
    id: Option<String>,
    paths: Vec<String>,
    #[serde(default)]
    severities: Option<Vec<Severity>>,
    #[serde(default)]
    action: FilterAction,
}

/// Reads and validates every `- rules: <path>` entry in `config.load`.
///
/// - Enforces [`MAX_RULES_FILES`] BEFORE performing any file or git I/O.
/// - Repo-layer entries load strictly from the pinned base commit (`Repo::read_base_file`), never
///   from PR head or the working tree, even under `repo-config-source: head`.
/// - Operator-layer entries resolve relative to the operator config file, refuse symlinks and
///   non-regular files without blocking, refuse any path resolving inside `repo_dir` (checkout
///   overlap protection), and are returned in `operator_paths` for sandbox hiding.
/// - Enforces all per-file and cross-file bounds, including the 8 KiB cap on the full escaped
///   structural-rules untrusted-data block, before any prompt is sent.
pub(crate) fn read_rules_entries(
    config: &Config,
    repo: Option<&Repo>,
    repo_dir: Option<&Path>,
) -> Result<LoadedRulesResult, ConfigError> {
    let Some(load) = &config.load else {
        return Ok(LoadedRulesResult::default());
    };

    let rule_entries: Vec<(usize, &str)> = load
        .value
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| match entry {
            LoadEntry::Rules(path) => Some((i, path.as_str())),
            _ => None,
        })
        .collect();

    if rule_entries.is_empty() {
        return Ok(LoadedRulesResult::default());
    }

    // Enforce the file count cap strictly before any filesystem or git I/O.
    if rule_entries.len() > MAX_RULES_FILES {
        return Err(ConfigError::at(
            &load.source,
            "plugins.load",
            format!(
                "at most {MAX_RULES_FILES} rules files may be loaded (found {})",
                rule_entries.len()
            ),
        ));
    }

    let mut out = LoadedRulesResult::default();
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();

    for (index, raw_path) in rule_entries {
        let key_path = format!("plugins.load[{index}].rules");
        if load.source.is_repo() {
            let Some(repo) = repo else {
                return Err(ConfigError::at(
                    &load.source,
                    key_path,
                    "cannot load a repo rules file without `--repo`",
                ));
            };
            let repo_path =
                RepoPath::new(raw_path).map_err(|e| ConfigError::at(&load.source, &key_path, e))?;
            if !seen_keys.insert(repo_path.as_str().to_string()) {
                return Err(ConfigError::at(
                    &load.source,
                    key_path,
                    format!("`{raw_path}` is loaded twice"),
                ));
            }
            let short = repo.base().short();
            let bytes = match repo.read_base_file(&repo_path, MAX_FILE_BYTES) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    return Err(ConfigError::at(
                        &load.source,
                        key_path,
                        format!(
                            "`{raw_path}` is not in the base commit {short}; rules load only from the base commit"
                        ),
                    ));
                }
                Err(ReadError::TooLarge { cap }) => {
                    return Err(ConfigError::at(
                        &load.source,
                        key_path,
                        format!(
                            "the copy of `{raw_path}` in the base commit {short} is larger than the {cap}-byte cap"
                        ),
                    ));
                }
                Err(e) => {
                    return Err(ConfigError::at(
                        &load.source,
                        key_path,
                        format!("cannot read `{raw_path}` from the base commit {short}: {e}"),
                    ));
                }
            };
            let text = String::from_utf8(bytes).map_err(|_| {
                ConfigError::at(
                    &load.source,
                    &key_path,
                    format!(
                        "the copy of `{raw_path}` in the base commit {short} is not valid UTF-8"
                    ),
                )
            })?;
            let file_source = Source::Repo(PathBuf::from(repo_path.as_str()));
            let base_sha = repo.base().to_string();
            let (checks, filters) = parse_and_validate_rules_file(
                &text,
                &file_source,
                repo_path.as_str(),
                plugin_api::Source::Repo,
                Some(base_sha),
            )
            .map_err(|e| annotate_base_rules_copy(e, short))?;
            out.rules.structural.extend(checks);
            out.rules.filter.extend(filters);
        } else {
            let resolved = resolve_catalog_path(Path::new(raw_path), &load.source);
            let validated_path = resolve_and_validate_operator_path(&resolved, repo_dir)
                .map_err(|reason| ConfigError::at(&load.source, &key_path, reason))?;
            let dedup_key = validated_path.display().to_string();
            if !seen_keys.insert(dedup_key) {
                return Err(ConfigError::at(
                    &load.source,
                    key_path,
                    format!("`{raw_path}` is loaded twice"),
                ));
            }
            out.operator_paths.push(validated_path.clone());
            let file_source = match &load.source {
                Source::ActionInputs(_) => Source::ActionInputs(validated_path.clone()),
                _ => Source::OperatorFile(validated_path.clone()),
            };
            let text = read_local_rules_file(&validated_path)
                .map_err(|reason| ConfigError::file(&file_source, reason))?;
            let display_path = validated_path.display().to_string();
            let (checks, filters) = parse_and_validate_rules_file(
                &text,
                &file_source,
                &display_path,
                plugin_api::Source::Operator,
                None,
            )?;
            out.rules.structural.extend(checks);
            out.rules.filter.extend(filters);
        }
    }

    // Measure the complete rendered untrusted-data structural block (including framing, provenance,
    // repeated paths, and escaped payloads) BEFORE any provider prompt is sent.
    if let Err(reason) = render_structural_rules_block(&out.rules.structural) {
        return Err(ConfigError::at(&load.source, "plugins.load", reason));
    }

    Ok(out)
}

fn annotate_base_rules_copy(mut error: ConfigError, short_sha: &str) -> ConfigError {
    error.message = format!("{} (in the base commit {short_sha}'s copy)", error.message);
    error
}

fn parse_and_validate_rules_file(
    text: &str,
    file_source: &Source,
    display_path: &str,
    api_source: plugin_api::Source,
    sha: Option<String>,
) -> Result<(Vec<StructuralRule>, Vec<FilterRule>), ConfigError> {
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(ConfigError::file(
            file_source,
            format!("the file is larger than the {MAX_FILE_BYTES}-byte cap"),
        ));
    }

    let declared_api = yaml::probe_rules_api(text).map_err(|e| e.into_config_error(file_source))?;
    match declared_api {
        None => {
            return Err(ConfigError::at(
                file_source,
                "api",
                format!(
                    "missing; a rules file must declare `api: {API_VERSION}` (this harness reads declarative api {API_VERSION})"
                ),
            ));
        }
        Some(v) if v != u64::from(API_VERSION) => {
            return Err(ConfigError::at(
                file_source,
                "api",
                format!(
                    "the file declares api {v}, but this harness reads declarative api {API_VERSION}"
                ),
            ));
        }
        Some(_) => {}
    }

    let raw: RawRulesFile =
        yaml::parse_rules_yaml(text).map_err(|e| e.into_config_error(file_source))?;

    if raw.checks.is_empty() && raw.filters.is_empty() {
        return Err(ConfigError::file(
            file_source,
            "a rules file must define at least one `checks` or `filters` rule",
        ));
    }
    if raw.checks.len() > MAX_CHECKS_PER_FILE {
        return Err(ConfigError::at(
            file_source,
            "checks",
            format!(
                "at most {MAX_CHECKS_PER_FILE} structural checks per file (found {})",
                raw.checks.len()
            ),
        ));
    }
    if raw.filters.len() > MAX_FILTERS_PER_FILE {
        return Err(ConfigError::at(
            file_source,
            "filters",
            format!(
                "at most {MAX_FILTERS_PER_FILE} filter rules per file (found {})",
                raw.filters.len()
            ),
        ));
    }

    let mut checks = Vec::with_capacity(raw.checks.len());
    for (i, item) in raw.checks.into_iter().enumerate() {
        if let Some(id) = &item.id {
            validate_id(id, file_source, &format!("checks[{i}].id"))?;
        }
        validate_paths(&item.paths, file_source, &format!("checks[{i}].paths"))?;
        validate_check_text(&item.check, file_source, &format!("checks[{i}].check"))?;
        let mut rule = StructuralRule::new(item.paths, item.check, display_path, i, api_source);
        if let Some(id) = item.id {
            rule = rule.with_id(id);
        }
        if let Some(sha) = &sha {
            rule = rule.with_sha(sha.clone());
        }
        checks.push(rule);
    }

    let mut filters = Vec::with_capacity(raw.filters.len());
    for (i, item) in raw.filters.into_iter().enumerate() {
        if let Some(id) = &item.id {
            validate_id(id, file_source, &format!("filters[{i}].id"))?;
        }
        validate_paths(&item.paths, file_source, &format!("filters[{i}].paths"))?;
        if let Some(severities) = &item.severities {
            if severities.is_empty() {
                return Err(ConfigError::at(
                    file_source,
                    format!("filters[{i}].severities"),
                    "must not be empty when set; omit `severities` to match `low` and `medium`",
                ));
            }
            for (j, &sev) in severities.iter().enumerate() {
                if sev.is_protected() {
                    return Err(ConfigError::at(
                        file_source,
                        format!("filters[{i}].severities[{j}]"),
                        format!(
                            "a declarative drop rule cannot list `{sev}`; only `low` and `medium` findings may be dropped"
                        ),
                    ));
                }
            }
        }
        let mut rule =
            FilterRule::new(item.paths, display_path, i, api_source).with_action(item.action);
        if let Some(id) = item.id {
            rule = rule.with_id(id);
        }
        if let Some(severities) = item.severities {
            rule = rule.with_severities(severities);
        }
        if let Some(sha) = &sha {
            rule = rule.with_sha(sha.clone());
        }
        filters.push(rule);
    }

    Ok((checks, filters))
}

fn validate_id(id: &str, source: &Source, key_path: &str) -> Result<(), ConfigError> {
    if id.trim().is_empty() {
        return Err(ConfigError::at(source, key_path, "must not be empty"));
    }
    if id.len() > MAX_ID_BYTES {
        return Err(ConfigError::at(
            source,
            key_path,
            format!("longer than the {MAX_ID_BYTES}-byte cap"),
        ));
    }
    if id.chars().any(char::is_control) {
        return Err(ConfigError::at(
            source,
            key_path,
            "must not contain control characters",
        ));
    }
    Ok(())
}

fn validate_check_text(check: &str, source: &Source, key_path: &str) -> Result<(), ConfigError> {
    if check.trim().is_empty() {
        return Err(ConfigError::at(source, key_path, "must not be empty"));
    }
    if check.len() > MAX_CHECK_BYTES {
        return Err(ConfigError::at(
            source,
            key_path,
            format!("longer than the {MAX_CHECK_BYTES}-byte cap"),
        ));
    }
    if check.chars().any(|c| c.is_control() && c != '\n') {
        return Err(ConfigError::at(
            source,
            key_path,
            "must not contain control characters other than newline",
        ));
    }
    Ok(())
}

fn validate_paths(paths: &[String], source: &Source, key_path: &str) -> Result<(), ConfigError> {
    if paths.is_empty() {
        return Err(ConfigError::at(
            source,
            key_path,
            "must contain at least one glob pattern",
        ));
    }
    if paths.len() > MAX_GLOBS_PER_RULE {
        return Err(ConfigError::at(
            source,
            key_path,
            format!(
                "at most {MAX_GLOBS_PER_RULE} glob patterns per rule (found {})",
                paths.len()
            ),
        ));
    }
    for (j, pattern) in paths.iter().enumerate() {
        let item_path = format!("{key_path}[{j}]");
        if pattern.trim().is_empty() {
            return Err(ConfigError::at(
                source,
                &item_path,
                "glob pattern must not be empty",
            ));
        }
        if pattern.len() > MAX_GLOB_BYTES {
            return Err(ConfigError::at(
                source,
                &item_path,
                format!("glob pattern is longer than the {MAX_GLOB_BYTES}-byte cap"),
            ));
        }
        if pattern.chars().any(char::is_control) {
            return Err(ConfigError::at(
                source,
                &item_path,
                "glob pattern must not contain control characters",
            ));
        }
        let open_braces = pattern.bytes().filter(|&b| b == b'{').count();
        let commas = pattern.bytes().filter(|&b| b == b',').count();
        if open_braces > MAX_GLOB_BRACE_GROUPS || commas > MAX_GLOB_BRACE_COMMAS {
            return Err(ConfigError::at(
                source,
                &item_path,
                "glob brace expansion exceeds complexity limit",
            ));
        }
        if let Err(err) = GlobBuilder::new(pattern).literal_separator(true).build() {
            return Err(ConfigError::at(
                source,
                &item_path,
                format!("invalid glob pattern: {err}"),
            ));
        }
    }
    Ok(())
}

fn absolutize_raw(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| format!("cannot read current directory: {e}"))
    }
}

/// Resolves an operator rules path in true POSIX component order (resolving each intermediate
/// symlink BEFORE applying any subsequent `..` component), refuses any intermediate or final
/// resolution that enters or equals the canonicalized checkout directory, fails closed if checkout
/// canonicalization fails, and refuses a symlink at the final component.
///
/// Returns the validated resolved path so the subsequent open/read is bound to the exact same path.
fn resolve_and_validate_operator_path(
    resolved: &Path,
    checkout_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let canon_checkout = match checkout_dir {
        Some(dir) => Some(fs::canonicalize(dir).map_err(|e| {
            format!(
                "cannot resolve repository checkout `{}`: {e}",
                dir.display()
            )
        })?),
        None => None,
    };

    let raw_bytes = resolved.as_os_str().as_encoded_bytes();
    if raw_bytes.is_empty()
        || raw_bytes == b"."
        || raw_bytes == b".."
        || raw_bytes.ends_with(b"/")
        || raw_bytes.ends_with(b"/.")
        || raw_bytes.ends_with(b"/..")
        || matches!(
            resolved.components().next_back(),
            None | Some(
                Component::CurDir
                    | Component::ParentDir
                    | Component::RootDir
                    | Component::Prefix(_)
            )
        )
    {
        return Err(format!(
            "operator rules path `{}` must name a regular file, not a directory",
            resolved.display()
        ));
    }

    let abs_raw = absolutize_raw(resolved)?;

    enum Step {
        Root(OsString),
        Parent,
        Normal(OsString),
    }

    let push_front = |queue: &mut VecDeque<Step>, path: &Path| {
        let steps: Vec<Step> = path
            .components()
            .filter_map(|c| match c {
                Component::Prefix(p) => Some(Step::Root(p.as_os_str().to_os_string())),
                Component::RootDir => Some(Step::Root(c.as_os_str().to_os_string())),
                Component::CurDir => None,
                Component::ParentDir => Some(Step::Parent),
                Component::Normal(n) => Some(Step::Normal(n.to_os_string())),
            })
            .collect();
        for step in steps.into_iter().rev() {
            queue.push_front(step);
        }
    };

    let mut queue = VecDeque::new();
    push_front(&mut queue, &abs_raw);
    let mut cur = PathBuf::new();
    let mut hops = 0usize;

    let check_checkout = |cur: &Path| -> Result<(), String> {
        if let Some(canon) = canon_checkout.as_ref()
            && (cur == canon || cur.starts_with(canon))
        {
            return Err(format!(
                "operator rules path `{}` resolves inside the reviewed repository checkout; operator rules must live outside the checkout",
                resolved.display()
            ));
        }
        Ok(())
    };

    while let Some(step) = queue.pop_front() {
        match step {
            Step::Root(root) => {
                cur.push(root);
                check_checkout(&cur)?;
            }
            Step::Parent => {
                cur.pop();
                check_checkout(&cur)?;
            }
            Step::Normal(seg) => {
                cur.push(&seg);
                check_checkout(&cur)?;

                let is_final = queue.is_empty();
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if is_final {
                            return Err(format!(
                                "refusing to follow symlink at operator rules path `{}`",
                                resolved.display()
                            ));
                        }
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return Err(format!(
                                "operator rules path `{}` exceeded symlink hop limit",
                                resolved.display()
                            ));
                        }
                        let target = fs::read_link(&cur).map_err(|e| {
                            format!(
                                "cannot read symlink in operator rules path `{}`: {e}",
                                resolved.display()
                            )
                        })?;
                        if target.is_absolute() {
                            cur.clear();
                        } else {
                            cur.pop();
                        }
                        push_front(&mut queue, &target);
                    }
                    Ok(meta) if !is_final && !meta.is_dir() => {
                        return Err(format!(
                            "operator rules path `{}` traverses non-directory component `{}`",
                            resolved.display(),
                            cur.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(_) if is_final => {
                        // Let `read_local_rules_file` report the standard missing/unreadable error
                        // (after duplicate-load checks complete).
                    }
                    Err(e) => {
                        return Err(format!(
                            "cannot inspect operator rules path `{}`: {}",
                            resolved.display(),
                            e.kind()
                        ));
                    }
                }
            }
        }
    }

    check_checkout(&cur)?;
    Ok(cur)
}

/// Reads a local operator rules file safely: refuses symlinks and non-regular files (including
/// FIFOs via `O_NOFOLLOW | O_NONBLOCK`), and enforces [`MAX_FILE_BYTES`] during I/O.
fn read_local_rules_file(path: &Path) -> Result<String, String> {
    let pre_meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect rules file: {}", e.kind()))?;
    if pre_meta.file_type().is_symlink() {
        return Err("refusing to follow symlink at operator rules path".to_string());
    }
    if !pre_meta.is_file() {
        return Err("operator rules path is not a regular file".to_string());
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return "refusing to follow symlink at operator rules path".to_string();
        }
        format!("cannot open rules file: {}", e.kind())
    })?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect rules file: {}", e.kind()))?;
    if !meta.is_file() {
        return Err("operator rules path is not a regular file".to_string());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "the file is larger than the {MAX_FILE_BYTES}-byte cap"
        ));
    }
    let mut buf = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read rules file: {}", e.kind()))?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "the file is larger than the {MAX_FILE_BYTES}-byte cap"
        ));
    }
    String::from_utf8(buf).map_err(|_| "the file is not valid UTF-8".to_string())
}
