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

use std::fmt;
use std::path::{Path, PathBuf};

pub use catalog::Catalog;
pub use merge::{Config, KindSets, Retry, Sourced};
pub use types::{
    Chain, Duration, EnvName, FilterSets, LoadEntry, ModelId, Origin, PluginId, PluginKind,
    PluginSets, PluginsFile, ProviderEntry, RepoConfigSource, ReviewFile, Tier,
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

/// The files to read. Each is optional; with none, the run uses the built-in defaults.
#[derive(Clone, Debug, Default)]
pub struct Sources {
    pub operator_file: Option<PathBuf>,
    pub action_inputs: Option<PathBuf>,
    pub repo_file: Option<PathBuf>,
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
pub fn load(sources: &Sources, catalog: &Catalog) -> Loaded {
    let operator = read_operator(sources);
    Loaded {
        credential_envs: operator.credential_envs.clone(),
        config: operator.merge(catalog),
    }
}

/// The operator layer, read before anything else, and the repo file still to read.
#[derive(Debug)]
pub struct Operator {
    /// The credential variables that the operator file and the Action inputs bind, from each of
    /// the two that is readable YAML, even when its strict parse or a later step fails, or the
    /// operator file's `providers` replaces the inputs' list. Only these trusted sources name
    /// credentials: repo config never does. The caller reads these variables to remove their
    /// values from every line it prints.
    pub credential_envs: Vec<EnvName>,
    files: Vec<(Source, Result<ReviewFile, ConfigError>)>,
    repo_file: Option<PathBuf>,
}

/// Reads the operator layer's two files, each once, and learns their credential bindings. Repo
/// config is not opened yet.
pub fn read_operator(sources: &Sources) -> Operator {
    // The Action inputs go first, so the operator file merges over them and wins.
    let mut credential_envs = Vec::new();
    let files = [
        sources.action_inputs.clone().map(Source::ActionInputs),
        sources.operator_file.clone().map(Source::OperatorFile),
    ]
    .into_iter()
    .flatten()
    .map(|source| {
        let file = yaml::read_text(&source).and_then(|text| {
            let parsed = yaml::parse_review_file(&text, &source);
            match &parsed {
                Ok(file) => credential_envs.extend(
                    file.providers
                        .iter()
                        .flatten()
                        .filter_map(|p| p.credential_env.clone()),
                ),
                Err(_) => credential_envs.extend(yaml::credential_envs(&text)),
            }
            parsed
        });
        (source, file)
    })
    .collect();
    credential_envs.sort();
    credential_envs.dedup();
    Operator {
        credential_envs,
        files,
        repo_file: sources.repo_file.clone(),
    }
}

impl Operator {
    /// Reads repo config and merges the layers over the defaults that `catalog` gives. The first
    /// error stops the merge.
    pub fn merge(self, catalog: &Catalog) -> Result<Config, ConfigError> {
        let mut files = Vec::with_capacity(3);
        for (source, file) in self.files {
            files.push((source, file?));
        }
        if let Some(path) = self.repo_file {
            let source = Source::Repo(path);
            let file = yaml::read_file(&source)?;
            files.push((source, file));
        }
        merge::merge(files, catalog, &self.credential_envs)
    }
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
