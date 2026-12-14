//! The config loader: reads `review.yaml` from each layer, merges the layers and reports where
//! each value came from.
//!
//! The layers merge in this order: the built-in defaults, the operator layer and repo config.
//! Inside the operator layer, the operator file wins over the ByteMark Action's inputs, and an
//! input fills only a key that the file leaves unset. The rules come from the #48 decision; the
//! harness v1 spec lists them under "Config schema".
//!
//! Every error names the key path, the file and the layer. Only [`yaml`] names the YAML crate.

mod catalog;
mod merge;
mod render;
mod types;
mod yaml;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::git::{ReadError, Repo, RepoPath};

pub use catalog::Catalog;
pub use merge::{Config, KindSets, Retry, ShellSettings, Sourced};
pub use types::{
    Chain, Duration, EnvName, FilterSets, LoadEntry, ModelId, Origin, PluginId, PluginKind,
    PluginSets, PluginsFile, ProviderEntry, RepoConfigSource, ReviewFile, ShellFile, Tier,
};
pub use yaml::{BUDGET_MAX_ALIASES, BUDGET_MAX_DEPTH, BUDGET_MAX_EVENTS, BUDGET_MAX_NODES};

/// The `review.yaml` versions that this harness reads.
pub const SUPPORTED_VERSIONS: &[u32] = &[1];

/// The largest `review.yaml` the loader reads, in bytes. About ten times the full example config.
pub const MAX_FILE_BYTES: u64 = 16 * 1024;

/// The kernel's output bound for a tool, in bytes, when no operator grant changes it.
///
/// Provisional: no decision sets this number yet (harness v1 spec, "Further notes"), so it may
/// change before the first release. It bounds one tool's output. It is not the provisional 4 KiB
/// cut of a run-event text field that #58 adds, and it is not [`MAX_FILE_BYTES`], although both
/// are 16 KiB today. The
/// `settings` bounds may only lower it, and only an operator `grants.output-bounds` entry
/// raises it.
pub const DEFAULT_OUTPUT_BOUND: u64 = 16 * 1024;

/// Default time limit for one shell command (`120s`).
pub const DEFAULT_SHELL_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum time limit that a shell command may request (`600s`).
pub const DEFAULT_SHELL_MAX_COMMAND_TIMEOUT: Duration = Duration::from_secs(600);

/// Where a value or a file came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The defaults built into the binary.
    Defaults,
    /// The operator's own `review.yaml`.
    OperatorFile(PathBuf),
    /// The config file that the ByteMark Action writes from its workflow inputs.
    ActionInputs(PathBuf),
    /// The repo's `review.yaml`.
    Repo(PathBuf),
}

impl Source {
    /// The file this source reads, if any.
    pub fn file(&self) -> Option<&Path> {
        match self {
            Source::Defaults => None,
            Source::OperatorFile(p) | Source::ActionInputs(p) | Source::Repo(p) => Some(p),
        }
    }

    /// The layer, and inside the operator layer the source, as messages name it.
    pub fn layer(&self) -> &'static str {
        match self {
            Source::Defaults => "built-in defaults",
            Source::OperatorFile(_) => "operator layer, operator file",
            Source::ActionInputs(_) => "operator layer, Action inputs",
            Source::Repo(_) => "repo layer",
        }
    }

    pub(crate) fn is_repo(&self) -> bool {
        matches!(self, Source::Repo(_))
    }

    /// A safe source identifier used when credential discovery did not finish, so the file path
    /// cannot leak an undiscovered secret.
    pub(crate) fn redacted_path(&self) -> Self {
        match self {
            Source::OperatorFile(_) => Source::OperatorFile(PathBuf::from("<operator-config>")),
            Source::ActionInputs(_) => Source::ActionInputs(PathBuf::from("<action-inputs>")),
            other => other.clone(),
        }
    }
}

impl fmt::Display for Source {
    /// `<file> (<layer>)`, or the layer alone for the defaults.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.file() {
            Some(file) => write!(
                f,
                "{} ({})",
                escape(&file.display().to_string()),
                self.layer()
            ),
            None => f.write_str(self.layer()),
        }
    }
}

/// The operator layer's files. Each is optional; with none, the run uses the built-in defaults.
/// Repo config never comes from a local file: the kernel reads it from git, at the commit that
/// [`Operator::read_repo`] selects.
#[derive(Clone, Debug, Default)]
pub struct Sources {
    pub operator_file: Option<PathBuf>,
    pub action_inputs: Option<PathBuf>,
}

/// What the harness knows about the pull request. Only operator-side input sets it, never repo
/// config. The default is the safe one: an untrusted author on a fork.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PullRequest {
    /// The author is trusted on the base repository.
    pub trusted_author: bool,
    /// The PR head branch is in the base repository, not in a fork.
    pub same_repo: bool,
}

/// Repo config content carried in a [`RepoLayer`]. `read_repo` already parses the PR head copy
/// under `repo-config-source: head`; base-commit reads and test fixtures carry raw text until
/// [`Operator::merge`] parses them.
#[derive(Clone, Debug)]
enum RepoContent {
    Text(String),
    Parsed(Box<ReviewFile>),
}

/// The repo layer as the kernel read it: the file's text, the commit it came from, and the
/// warnings that the choice of commit raises.
#[derive(Clone, Debug)]
pub struct RepoLayer {
    side: RepoConfigSource,
    file: Option<(Source, RepoContent)>,
    /// Under `repo-config-source: head`, the parsed base commit copy to validate in a separate
    /// merge against the same operator layer and catalog without applying it.
    base_to_validate: Option<(Source, Box<ReviewFile>)>,
    notes: Vec<String>,
}

impl RepoLayer {
    /// Repo config text that the caller already holds, as if read from the base commit. Only
    /// tests may label text this way: a release build reads repo config only through
    /// [`Operator::read_repo`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_text(path: impl Into<PathBuf>, text: impl Into<String>) -> Self {
        RepoLayer {
            side: RepoConfigSource::Base,
            file: Some((Source::Repo(path.into()), RepoContent::Text(text.into()))),
            base_to_validate: None,
            notes: Vec::new(),
        }
    }

    /// The commit that repo config came from, base or head.
    pub fn side(&self) -> RepoConfigSource {
        self.side
    }

    /// Whether the selected commit holds the repo config file.
    pub fn has_file(&self) -> bool {
        self.file.is_some()
    }

    /// The warnings that the choice of commit raises, such as the keys that the PR head changes.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }
}

/// A config error. It names the file and the layer, and the key path when one applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub source: Source,
    /// The key path, such as `plugins.tools.disable`. `None` for an error about the whole file.
    pub path: Option<String>,
    /// Line and column, from 1, when the error points at a place in the file.
    pub location: Option<(u64, u64)>,
    pub message: String,
}

impl ConfigError {
    pub(crate) fn at(source: &Source, path: impl Into<String>, message: impl Into<String>) -> Self {
        ConfigError {
            source: source.clone(),
            path: Some(path.into()),
            location: None,
            message: message.into(),
        }
    }

    pub(crate) fn file(source: &Source, message: impl Into<String>) -> Self {
        ConfigError {
            source: source.clone(),
            path: None,
            location: None,
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    /// `<file>[:line:col] (<layer>): <key path>: <message>`, on one line with control characters
    /// escaped, so repo text cannot start a log line of its own.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.source.file() {
            Some(file) => f.write_str(&escape(&file.display().to_string()))?,
            None => f.write_str("built-in defaults")?,
        }
        if let Some((line, column)) = self.location {
            write!(f, ":{line}:{column}")?;
        }
        if self.source.file().is_some() {
            write!(f, " ({})", self.source.layer())?;
        }
        match &self.path {
            Some(path) if !path.is_empty() => write!(f, ": {}", escape(path))?,
            Some(_) => f.write_str(": the top level")?,
            None => {}
        }
        write!(f, ": {}", escape(&self.message))
    }
}

impl std::error::Error for ConfigError {}

/// What [`load`] found.
#[derive(Debug)]
pub struct Loaded {
    /// The credential variables that the operator layer binds, as [`Operator::credential_envs`].
    pub credential_envs: Vec<EnvName>,
    /// The merged config, or the first error.
    pub config: Result<Config, ConfigError>,
}

/// Reads each given file and merges the layers over the defaults that `catalog` gives. The
/// first error stops the load. A caller that must know the credential bindings before it builds
/// the catalog calls [`read_operator`] and [`Operator::merge`] instead.
pub fn load(sources: &Sources, repo: Option<RepoLayer>, catalog: &Catalog) -> Loaded {
    let operator = read_operator(sources);
    Loaded {
        credential_envs: operator.credential_envs.clone(),
        config: operator.merge(catalog, repo),
    }
}

/// The operator layer, read before anything else. Repo config is not read yet.
#[derive(Debug)]
pub struct Operator {
    /// The credential variables that the operator file and the Action inputs bind, from each of
    /// the two that is readable YAML, even when its strict parse or a later step fails, or the
    /// operator file's `providers` replaces the inputs' list. Only these trusted sources name
    /// credentials: repo config never does. The caller reads these variables to remove their
    /// values from every line it prints.
    pub credential_envs: Vec<EnvName>,
    files: Vec<(Source, Result<ReviewFile, ConfigError>)>,
}

/// Reads the operator layer's two files, each once, and learns their credential bindings. Repo
/// config is not opened yet.
pub fn read_operator(sources: &Sources) -> Operator {
    // The Action inputs go first, so the operator file merges over them and wins.
    let mut credential_envs = Vec::new();
    let mut discovery_incomplete = false;
    let mut files: Vec<(Source, Result<ReviewFile, ConfigError>, bool)> = [
        sources.action_inputs.clone().map(Source::ActionInputs),
        sources.operator_file.clone().map(Source::OperatorFile),
    ]
    .into_iter()
    .flatten()
    .map(|source| match yaml::read_operator_text(&source) {
        yaml::OperatorRead::Ok(text) => {
            let parsed = yaml::parse_review_file(&text, &source);
            match &parsed {
                Ok(file) => credential_envs.extend(
                    file.providers
                        .iter()
                        .flatten()
                        .filter_map(|p| p.credential_env.clone()),
                ),
                Err(_) => {
                    let (found, complete) = yaml::credential_envs(&text);
                    credential_envs.extend(found);
                    if !complete {
                        discovery_incomplete = true;
                    }
                }
            }
            (source, parsed, false)
        }
        yaml::OperatorRead::Failed {
            prefix,
            incomplete,
            error,
        } => {
            if !prefix.is_empty() {
                let (found, _) = yaml::credential_envs(&prefix);
                credential_envs.extend(found);
            }
            if incomplete {
                discovery_incomplete = true;
            }
            (source, Err(error), incomplete)
        }
    })
    .collect();
    if discovery_incomplete {
        for (_, file, already_safe) in &mut files {
            if !*already_safe && let Err(error) = file {
                *error = ConfigError::file(
                    &error.source.redacted_path(),
                    safe_incomplete_reason(&error.message),
                );
            }
        }
    }
    credential_envs.sort();
    credential_envs.dedup();
    Operator {
        credential_envs,
        files: files
            .into_iter()
            .map(|(source, file, _)| (source, file))
            .collect(),
    }
}

fn safe_incomplete_reason(message: &str) -> &'static str {
    if message == "the file holds more than one YAML document; keep one" {
        "the file holds more than one YAML document; keep one"
    } else if message.starts_with("the file is over the loader's parse budget (") {
        "the file is over the loader's parse budget"
    } else {
        "cannot load the file; details hidden because an operator file could not be fully scanned for credentials"
    }
}

impl Operator {
    /// Returns the first read or parse error from the operator layer, if any. Call this before
    /// plugin setup or repository reads so an incomplete operator read stops before other paths
    /// can be printed.
    pub fn check(&self) -> Result<(), ConfigError> {
        if let Some((_, Err(e))) = self.files.iter().find(|(_, file)| file.is_err()) {
            return Err(e.clone());
        }
        Ok(())
    }

    /// Merges the operator layer and `repo` over the defaults that `catalog` gives. The first
    /// error stops the merge.
    pub fn merge(self, catalog: &Catalog, repo: Option<RepoLayer>) -> Result<Config, ConfigError> {
        let mut operator_files = Vec::with_capacity(self.files.len());
        for (source, file) in self.files {
            operator_files.push((source, file?));
        }
        let mut notes = Vec::new();
        let mut base_to_validate = None;
        let mut selected = None;
        if let Some(repo) = repo {
            selected = match repo.file {
                Some((source, RepoContent::Text(text))) => {
                    Some((source.clone(), yaml::parse_review_file(&text, &source)?))
                }
                Some((source, RepoContent::Parsed(file))) => Some((source, *file)),
                None => None,
            };
            base_to_validate = repo.base_to_validate;
            notes = repo.notes;
        }
        let mut files = if base_to_validate.is_some() {
            operator_files.clone()
        } else {
            std::mem::take(&mut operator_files)
        };
        if let Some(file) = selected {
            files.push(file);
        }
        let mut config = merge::merge(files, catalog, &self.credential_envs)?;
        if let Some((source, file)) = base_to_validate {
            operator_files.push((source, *file));
            let _ = merge::merge(operator_files, catalog, &self.credential_envs)
                .map_err(annotate_base_copy)?;
        }
        config.repo_notes = notes;
        Ok(config)
    }

    /// The operator's `repo-config-source`: the operator file's value, else the Action inputs'
    /// value, else `base`.
    fn repo_config_source(&self) -> RepoConfigSource {
        self.files
            .iter()
            .rev()
            .find_map(|(_, file)| file.as_ref().ok()?.repo_config_source)
            .unwrap_or(RepoConfigSource::Base)
    }

    /// Reads the repo config file at `path` from the commit that the operator layer selects.
    ///
    /// By default the file comes from the base commit. Under `repo-config-source: head`, it comes
    /// from the PR head, but only for a trusted author on a same-repo pull request, and the layer
    /// carries a warning that lists the keys that differ from the base commit. Otherwise the base
    /// copy applies, with a warning that says why. A file that a commit does not hold is no repo
    /// config. An operator file that failed to read stops the read before git runs.
    pub fn read_repo(
        &self,
        repo: &Repo,
        path: &RepoPath,
        pull_request: PullRequest,
    ) -> Result<RepoLayer, ConfigError> {
        self.check()?;
        let source = Source::Repo(PathBuf::from(path.as_str()));
        let base = read_at(repo, path, RepoConfigSource::Base, &source)?;
        let chosen = self.repo_config_source();
        let head_applies = chosen == RepoConfigSource::Head
            && pull_request.trusted_author
            && pull_request.same_repo;
        if !head_applies {
            let mut notes = Vec::new();
            if chosen == RepoConfigSource::Head {
                let reason = match (pull_request.trusted_author, pull_request.same_repo) {
                    (false, false) => {
                        "the author is not trusted and the pull request is from a fork"
                    }
                    (false, true) => "the author is not trusted",
                    _ => "the pull request is from a fork",
                };
                notes.push(format!(
                    "`repo-config-source` is `head`, but {reason}, so repo config comes from the base commit {}",
                    repo.base().short()
                ));
            }
            return Ok(RepoLayer {
                side: RepoConfigSource::Base,
                file: base.map(|text| (source, RepoContent::Text(text))),
                base_to_validate: None,
                notes,
            });
        }
        let head = read_at(repo, path, RepoConfigSource::Head, &source)?;
        let base_file = base
            .as_deref()
            .map(|text| yaml::parse_review_file(text, &source).map_err(annotate_base_copy))
            .transpose()?;
        let head_file = head
            .as_deref()
            .map(|text| {
                yaml::parse_review_file(text, &source).map_err(|mut e| {
                    e.message = format!(
                        "{} (in the PR head commit {}'s copy, which `repo-config-source: head` selects)",
                        e.message,
                        repo.head().short()
                    );
                    e
                })
            })
            .transpose()?;
        let base_keys = base_file.as_ref().map(keys).unwrap_or_default();
        let head_keys = head_file.as_ref().map(keys).unwrap_or_default();
        let mut differ: Vec<&str> = base_keys
            .keys()
            .chain(head_keys.keys())
            .filter(|key| base_keys.get(*key) != head_keys.get(*key))
            .map(String::as_str)
            .collect();
        differ.sort_unstable();
        differ.dedup();
        let differ = if differ.is_empty() {
            "no key differs from the base commit".to_string()
        } else {
            format!(
                "the keys that differ from the base commit {}: {}",
                repo.base().short(),
                differ.join(", ")
            )
        };
        let note = format!(
            "repo config comes from the PR head commit {} because the operator set `repo-config-source: head`; {differ}",
            repo.head().short()
        );
        Ok(RepoLayer {
            side: RepoConfigSource::Head,
            file: head_file.map(|file| (source.clone(), RepoContent::Parsed(Box::new(file)))),
            base_to_validate: base_file.map(|file| (source, Box::new(file))),
            notes: vec![note],
        })
    }
}

fn annotate_base_copy(mut error: ConfigError) -> ConfigError {
    error.message = format!(
        "{} (in the base commit's copy, which `repo-config-source: head` compares with the PR head)",
        error.message
    );
    error
}

/// Reads the repo config file at the base or the head commit, as text.
fn read_at(
    repo: &Repo,
    path: &RepoPath,
    side: RepoConfigSource,
    source: &Source,
) -> Result<Option<String>, ConfigError> {
    let (bytes, commit) = match side {
        RepoConfigSource::Base => (repo.read_base_file(path, MAX_FILE_BYTES), repo.base()),
        RepoConfigSource::Head => (repo.read_head_file(path, MAX_FILE_BYTES), repo.head()),
    };
    let where_ = match side {
        RepoConfigSource::Base => "base",
        RepoConfigSource::Head => "PR head",
    };
    let short = commit.short();
    let bytes = bytes.map_err(|e| match e {
        ReadError::TooLarge { cap } => ConfigError::file(
            source,
            format!("the copy in the {where_} commit {short} is larger than the {cap}-byte cap"),
        ),
        e => ConfigError::file(
            source,
            format!("cannot read the file from the {where_} commit {short}: {e}"),
        ),
    })?;
    bytes
        .map(|bytes| {
            String::from_utf8(bytes).map_err(|_| {
                ConfigError::file(
                    source,
                    format!("the copy in the {where_} commit {short} is not valid UTF-8"),
                )
            })
        })
        .transpose()
}

/// Every key path in `file`, with its value. A populated map's keys count one by one; an empty
/// map, a list or a scalar is one value.
fn keys(file: &ReviewFile) -> BTreeMap<String, serde_json::Value> {
    fn walk(prefix: &str, value: serde_json::Value, out: &mut BTreeMap<String, serde_json::Value>) {
        match value {
            serde_json::Value::Object(map) => {
                if map.is_empty() {
                    if !prefix.is_empty() {
                        out.insert(prefix.to_string(), serde_json::Value::Object(map));
                    }
                    return;
                }
                for (key, value) in map {
                    let path = if prefix.is_empty() {
                        key
                    } else {
                        format!("{prefix}.{key}")
                    };
                    walk(&path, value, out);
                }
            }
            value => {
                out.insert(prefix.to_string(), value);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(
        "",
        serde_json::to_value(file).expect("a parsed review file serializes"),
        &mut out,
    );
    out
}

/// Parses one `review.yaml` text. `source` only labels the errors.
pub fn parse(text: &str, source: &Source) -> Result<ReviewFile, ConfigError> {
    yaml::parse_review_file(text, source)
}

/// The JSON Schema for `review.yaml`, generated from [`ReviewFile`], as pretty JSON with a final
/// newline. FF-0003-8 compares it with `harness/schemas/review.schema.json`.
pub fn schema_json() -> String {
    let schema = schemars::generate::SchemaSettings::draft2020_12()
        .for_deserialize()
        .into_generator()
        .into_root_schema_for::<ReviewFile>();
    // Go through `Value`, whose maps are sorted unless a dependency turns on `preserve_order`,
    // and sort again by hand so the output never depends on that feature.
    let value = sort_keys(serde_json::to_value(&schema).expect("a schema is valid JSON"));
    let mut text = serde_json::to_string_pretty(&value).expect("a schema serializes");
    text.push('\n');
    text
}

fn sort_keys(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, sort_keys(v)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sort_keys).collect()),
        other => other,
    }
}

/// Escapes control characters, so a value from a file stays on one log line.
pub fn escape(text: &str) -> String {
    if !text.chars().any(char::is_control) {
        return text.to_string();
    }
    text.chars()
        .map(|c| {
            if c.is_control() {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}
