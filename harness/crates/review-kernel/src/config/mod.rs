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
mod rules;
mod staging;
mod types;
mod yaml;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use plugin_api::{CatalogRow, WireFormat};

use crate::git::{ReadError, Repo, RepoPath};

pub use catalog::PluginIds;
pub use merge::{
    Config, GITHUB_TOKEN_ENVS, KindSets, RUNNER_TOKEN_ENVS, Retry, ShellSettings, Sourced,
    TelemetryLogSettings,
};
pub use rules::{
    LoadedRulesResult, MAX_CHECK_BYTES, MAX_CHECKS_PER_FILE, MAX_FILTERS_PER_FILE, MAX_GLOB_BYTES,
    MAX_GLOBS_PER_RULE, MAX_ID_BYTES, MAX_RULES_FILES,
};
pub use staging::{
    MAX_EXTERNAL_COMPANION_UP_DEPTH, MAX_OPERATOR_COMPANIONS, OperatorConfigError,
    resolve_operator_config,
};
pub use types::{
    Chain, Duration, EnvName, FilterSets, LoadEntry, ModelId, Origin, PluginId, PluginKind,
    PluginSets, PluginsFile, ProviderEntry, RepoConfigSource, ReviewFile, ShellFile,
    TelemetryLogFile, Tier, TraceLevel,
};
pub use yaml::{BUDGET_MAX_ALIASES, BUDGET_MAX_DEPTH, BUDGET_MAX_EVENTS, BUDGET_MAX_NODES};

/// The `review.yaml` versions that this harness reads.
pub const SUPPORTED_VERSIONS: &[u32] = &[1];

/// The largest `review.yaml` the loader reads, in bytes. About ten times the full example config.
pub const MAX_FILE_BYTES: u64 = 16 * 1024;

/// The largest declarative profile, prompt, or skill file the loader reads, in bytes.
pub const MAX_DECLARATIVE_BYTES: u64 = 128 * 1024;

/// The kernel's output bound for a tool, in bytes, when no operator grant changes it (50 KiB,
/// aligned with the OpenCode tool output limit).
///
/// It bounds one tool's output. It is not the provisional 4 KiB cut of a run-event text field
/// that #58 adds, and it is not [`MAX_FILE_BYTES`]. The `settings` bounds may only lower it, and
/// only an operator `grants.output-bounds` entry raises it.
pub const DEFAULT_OUTPUT_BOUND: u64 = 50 * 1024;

/// Default time limit for one shell command (`120s`).
pub const DEFAULT_SHELL_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum time limit that a shell command may request (`600s`).
pub const DEFAULT_SHELL_MAX_COMMAND_TIMEOUT: Duration = Duration::from_secs(600);

/// The default cap of the `telemetry-log` trace file (20 MiB). It equals the cap of the copy that
/// `collect-logs` uploads, so that copy keeps the whole trace.
pub const DEFAULT_TRACE_MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;

/// The smallest `settings.telemetry-log.max-file-bytes` (64 KiB). It leaves room for the
/// `run_finished` line and the drop count after the trace fills.
pub const MIN_TRACE_MAX_FILE_BYTES: u64 = 64 * 1024;

/// The default `settings.spin-loop.max-identical-calls`. In 101 model passes with 1,431 tool
/// calls, 15 calls were made twice, none three times, and all 15 repeats returned the same result.
/// So 3 is above anything a real run did, and it still leaves room for two retries.
pub const DEFAULT_SPIN_LOOP_MAX_IDENTICAL_CALLS: u32 = 3;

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

/// What went wrong, for a caller that handles a failure by kind. `message` is the text for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigErrorKind {
    /// No loaded catalog lists the model at `models.chains.<tier>[<index>]`. The tier is boxed to
    /// keep [`ConfigError`] small.
    UnknownModel {
        tier: Box<Tier>,
        index: usize,
    },
    Other,
}

/// A config error. It names the file and the layer, and the key path when one applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub kind: ConfigErrorKind,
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
            kind: ConfigErrorKind::Other,
            source: source.clone(),
            path: Some(path.into()),
            location: None,
            message: message.into(),
        }
    }

    pub(crate) fn unknown_model(
        source: &Source,
        tier: &Tier,
        index: usize,
        message: impl Into<String>,
    ) -> Self {
        ConfigError {
            kind: ConfigErrorKind::UnknownModel {
                tier: Box::new(tier.clone()),
                index,
            },
            ..ConfigError::at(source, format!("models.chains.{tier}[{index}]"), message)
        }
    }

    pub(crate) fn file(source: &Source, message: impl Into<String>) -> Self {
        ConfigError {
            kind: ConfigErrorKind::Other,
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

/// The model catalog rows loaded from `Catalog` plugins, together with the wire formats that the
/// binary's registered providers support.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelCatalog {
    rows: BTreeMap<String, CatalogRow>,
    supported_formats: BTreeSet<WireFormat>,
}

impl ModelCatalog {
    pub fn new(
        rows: impl IntoIterator<Item = CatalogRow>,
        supported_formats: impl IntoIterator<Item = WireFormat>,
    ) -> Self {
        let mut map = BTreeMap::new();
        for row in rows {
            map.insert(row.model.clone(), row);
        }
        ModelCatalog {
            rows: map,
            supported_formats: supported_formats.into_iter().collect(),
        }
    }

    /// A model catalog that accepts all three v1 wire formats (used when routing through a test
    /// double such as the fake provider, or in config tests).
    pub fn with_all_formats(rows: impl IntoIterator<Item = CatalogRow>) -> Self {
        Self::new(rows, WireFormat::ALL)
    }

    pub fn empty() -> Self {
        Self::default()
    }

    /// Looks up `model_id` directly, or by stripping a `#effort` suffix when no exact entry
    /// exists.
    pub fn lookup(&self, model_id: &str) -> Option<&CatalogRow> {
        if let Some(row) = self.rows.get(model_id) {
            return Some(row);
        }
        let base = model_id.split_once('#').map(|(base, _)| base)?;
        self.rows.get(base)
    }

    pub fn supports(&self, format: WireFormat) -> bool {
        self.supported_formats.contains(&format)
    }

    pub fn rows(&self) -> impl Iterator<Item = &CatalogRow> {
        self.rows.values()
    }
}

/// The file that a `plugins.load` catalog `path` names: an absolute path as it is, a relative one
/// beside the file of the layer that declares it.
pub fn resolve_catalog_path(path: &Path, layer_source: &Source) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(parent) = layer_source.file().and_then(Path::parent) {
        parent.join(path)
    } else {
        path.to_path_buf()
    }
}

/// Reads and validates an operator-layer declarative catalog file (YAML or JSON).
pub fn load_catalog_file(
    path: &Path,
    layer_source: &Source,
) -> Result<Vec<CatalogRow>, ConfigError> {
    let resolved = resolve_catalog_path(path, layer_source);
    let file_source = match layer_source {
        Source::ActionInputs(_) => Source::ActionInputs(resolved),
        Source::OperatorFile(_) => Source::OperatorFile(resolved),
        Source::Repo(_) => Source::Repo(resolved),
        Source::Defaults => Source::OperatorFile(resolved),
    };
    yaml::parse_catalog_file(&file_source)
}

/// What [`UnloadedOperator::load_catalogs`] found.
#[derive(Debug, Default)]
pub struct LoadedCatalogs {
    /// The rows of every catalog that loaded.
    pub rows: Vec<CatalogRow>,
    /// The resolved file of every declared catalog, whether it loaded or not. Each one is an
    /// operator file, so the shell sandbox must never expose it.
    pub paths: Vec<PathBuf>,
}

/// The operator layer and custom catalogs returned by [`UnloadedOperator::load_catalogs`].
#[derive(Debug)]
pub struct LoadedOperator {
    /// The operator layer after custom-catalog discovery has run.
    pub operator: Operator,
    /// The custom catalogs and resolved paths declared by the operator layer.
    pub catalogs: LoadedCatalogs,
}

/// What [`load`] found.
#[derive(Debug)]
pub struct Loaded {
    /// The credential variables that the operator layer binds, as [`Operator::credential_envs`].
    pub credential_envs: Vec<EnvName>,
    /// The merged config, or the first error.
    pub config: Result<Config, ConfigError>,
}

/// Reads each given file and merges the layers over the defaults that `plugin_ids` gives, checking
/// every `models.chains` entry against `models`. The first error stops the load. A caller that
/// must know the credential bindings before it builds the registry calls [`read_operator`],
/// [`UnloadedOperator::load_catalogs`], and [`Operator::merge`] instead.
pub fn load(
    sources: &Sources,
    repo: Option<RepoLayer>,
    plugin_ids: &PluginIds,
    models: &ModelCatalog,
) -> Loaded {
    let operator = read_operator(sources).load_catalogs().operator;
    Loaded {
        credential_envs: operator.effective_credential_envs(models),
        config: operator.merge(plugin_ids, models, repo),
    }
}

/// The operator layer immediately after reading its files, before custom catalogs have been
/// loaded.
///
/// This typestate prevents callers from checking, formatting, or merging operator errors until
/// [`UnloadedOperator::load_catalogs`] has run, so an operator error cannot expose a path or
/// diagnostic before custom-catalog credentials are discovered (issue #61, #87).
///
/// ```
/// use review_kernel::config::{self, LoadedOperator, Sources};
///
/// let loaded: LoadedOperator = config::read_operator(&Sources::default()).load_catalogs();
/// assert!(loaded.catalogs.rows.is_empty());
/// loaded.operator.check().unwrap();
/// ```
///
/// Checking or formatting operator errors before `load_catalogs` does not compile:
///
/// ```compile_fail,E0599
/// use review_kernel::config::{self, Sources};
///
/// let operator = config::read_operator(&Sources::default());
/// let _ = operator.check().map_err(|e| format!("{e}"));
/// ```
///
/// ```compile_fail,E0599
/// use review_kernel::config::{self, ModelCatalog, PluginIds, Sources};
///
/// let operator = config::read_operator(&Sources::default());
/// let _ = operator.merge(&PluginIds::default(), &ModelCatalog::empty(), None);
/// ```
///
/// ```compile_fail,E0599
/// use review_kernel::config::{self, PullRequest, Sources};
/// use review_kernel::git::{Repo, RepoPath};
///
/// fn try_read_repo(repo: &Repo, path: &RepoPath) {
///     let operator = config::read_operator(&Sources::default());
///     let _ = operator.read_repo(repo, path, PullRequest::default());
/// }
/// ```
///
/// ```compile_fail,E0277
/// use review_kernel::config::{self, Sources};
///
/// let operator = config::read_operator(&Sources::default());
/// let _ = format!("{operator}");
/// ```
pub struct UnloadedOperator {
    /// The credential variables that the operator file and the Action inputs bind explicitly,
    /// from each of the two that is readable YAML, even when its strict parse or a later step
    /// fails, or the operator file's `providers` replaces the inputs' list. Only these trusted
    /// sources name credentials: repo config never does. Call
    /// [`UnloadedOperator::effective_credential_envs`] for early built-in catalog defaults, and
    /// [`Operator::effective_credential_envs`] once custom catalogs are loaded.
    pub credential_envs: Vec<EnvName>,
    /// Operator-configured provider origins whose entry omitted `credential-env`, so catalog rows
    /// for those origins can supply default credential variables.
    provider_origins_without_env: Vec<String>,
    files: Vec<(Source, Result<ReviewFile, ConfigError>)>,
    /// The `plugins.load` catalogs that an operator file which failed its strict parse declares,
    /// recovered by a lenient scan so their credentials can still be discovered.
    failed_file_catalogs: Vec<(Source, String)>,
    /// Whether a failed operator file may declare catalogs that the lenient scan could not list.
    unlisted_catalogs: bool,
}

impl fmt::Debug for UnloadedOperator {
    // Never prints operator file paths, catalog paths, parsed contents, or errors before
    // `load_catalogs` runs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnloadedOperator")
            .field("credential_envs", &self.credential_envs)
            .finish_non_exhaustive()
    }
}

/// The operator layer after [`UnloadedOperator::load_catalogs`] has run. Repo config is not read
/// yet.
#[derive(Debug)]
pub struct Operator {
    /// The credential variables that the operator file and the Action inputs bind explicitly,
    /// from each of the two that is readable YAML, even when its strict parse or a later step
    /// fails, or the operator file's `providers` replaces the inputs' list. Only these trusted
    /// sources name credentials: repo config never does. Call [`Operator::effective_credential_envs`]
    /// to include catalog-default credentials for providers that omit `credential-env`.
    pub credential_envs: Vec<EnvName>,
    /// Operator-configured provider origins whose entry omitted `credential-env`, so catalog rows
    /// for those origins can supply default credential variables.
    provider_origins_without_env: Vec<String>,
    files: Vec<(Source, Result<ReviewFile, ConfigError>)>,
    /// The first catalog that [`UnloadedOperator::load_catalogs`] could not load, with its path
    /// and raw diagnostic hidden.
    catalog_error: Option<ConfigError>,
}

/// Reads the operator layer's two files, each once, and learns their credential bindings. Repo
/// config is not opened yet.
///
/// Returns an [`UnloadedOperator`]; call [`UnloadedOperator::load_catalogs`] before inspecting
/// errors, reading repo config, or merging.
#[must_use]
pub fn read_operator(sources: &Sources) -> UnloadedOperator {
    // The Action inputs go first, so the operator file merges over them and wins.
    let mut credential_envs = Vec::new();
    let mut provider_origins_without_env = Vec::new();
    let mut discovery_incomplete = false;
    let mut failed_file_catalogs = Vec::new();
    let mut unlisted_catalogs = false;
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
                Ok(file) => {
                    for p in file.providers.iter().flatten() {
                        match &p.credential_env {
                            Some(env) => credential_envs.push(env.clone()),
                            None => {
                                provider_origins_without_env.push(p.origin.as_str().to_string())
                            }
                        }
                    }
                }
                Err(_) => {
                    let (found, origins, complete) = yaml::scan_provider_bindings(&text);
                    credential_envs.extend(found);
                    provider_origins_without_env.extend(origins);
                    if !complete {
                        discovery_incomplete = true;
                    }
                    // A scan that cannot list the file's catalogs leaves discovery incomplete,
                    // never empty.
                    match yaml::scan_catalog_paths(&text) {
                        Some(paths) => failed_file_catalogs
                            .extend(paths.into_iter().map(|path| (source.clone(), path))),
                        None => unlisted_catalogs = true,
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
                let (found, origins, _) = yaml::scan_provider_bindings(&prefix);
                credential_envs.extend(found);
                provider_origins_without_env.extend(origins);
            }
            if incomplete {
                discovery_incomplete = true;
                unlisted_catalogs = true;
            }
            (source, Err(error), incomplete)
        }
    })
    .collect();
    if discovery_incomplete {
        for (_, file, already_safe) in &mut files {
            if !*already_safe && let Err(error) = file {
                *error = hidden_error(error, HIDDEN_UNSCANNED);
            }
        }
    }
    credential_envs.sort();
    credential_envs.dedup();
    provider_origins_without_env.sort();
    provider_origins_without_env.dedup();
    UnloadedOperator {
        credential_envs,
        provider_origins_without_env,
        files: files
            .into_iter()
            .map(|(source, file, _)| (source, file))
            .collect(),
        failed_file_catalogs,
        unlisted_catalogs,
    }
}

/// The reason an operator-layer error shows when an operator file could not be fully scanned.
const HIDDEN_UNSCANNED: &str = "cannot load the file; details hidden because an operator file could not be fully scanned for credentials";
/// The reason an operator-layer error shows when a declared catalog's credentials are unknown.
const HIDDEN_CATALOGS: &str = "cannot load the file; details are hidden because not every catalog's credentials could be read";
/// The reason a catalog error shows: the catalog may name a credential that is not registered.
const HIDDEN_CATALOG: &str =
    "cannot load the catalog file; details are hidden because its credentials could not be read";

/// The reason to show for `error` while credential discovery is incomplete: a fixed message that
/// holds no file text, or `hidden`.
fn safe_reason<'a>(error: &'a ConfigError, hidden: &'static str) -> &'a str {
    if error.path.is_none()
        && (error.message.starts_with("cannot open the file: ")
            || error.message.starts_with("cannot read the file: ")
            || error.message.starts_with("the file is larger than the ")
            || error.message == "the file is not valid UTF-8")
    {
        error.message.as_str()
    } else if error.message == "the file holds more than one YAML document; keep one" {
        "the file holds more than one YAML document; keep one"
    } else if error
        .message
        .starts_with("the file is over the loader's parse budget (")
    {
        "the file is over the loader's parse budget"
    } else {
        hidden
    }
}

/// `error` with its path replaced by a placeholder and its raw diagnostic hidden.
fn hidden_error(error: &ConfigError, hidden: &'static str) -> ConfigError {
    ConfigError::file(&error.source.redacted_path(), safe_reason(error, hidden))
}

/// A catalog load error for the operator-layer file at `layer_source`, without the catalog's path
/// or raw diagnostic: a catalog that failed to load may bind a credential that is not registered.
fn hidden_catalog_error(layer_source: &Source, error: &ConfigError) -> ConfigError {
    let placeholder = PathBuf::from("<catalog>");
    let source = match layer_source {
        Source::ActionInputs(_) => Source::ActionInputs(placeholder),
        Source::Repo(_) => Source::Repo(placeholder),
        Source::OperatorFile(_) | Source::Defaults => Source::OperatorFile(placeholder),
    };
    ConfigError::file(&source, safe_reason(error, HIDDEN_CATALOG))
}

fn effective_credential_envs_for(
    credential_envs: &[EnvName],
    provider_origins_without_env: &[String],
    models: &ModelCatalog,
) -> Vec<EnvName> {
    let mut envs = credential_envs.to_vec();
    for origin in provider_origins_without_env {
        envs.extend(merge::catalog_credential_envs_for_origin(origin, models));
    }
    envs.sort();
    envs.dedup();
    envs
}

impl UnloadedOperator {
    /// Returns every effective credential environment variable bound by the operator layer and
    /// matched catalog rows in `models`: explicit `providers[].credential-env` bindings plus any
    /// catalog-default `credential_env` for an operator provider origin that omitted
    /// `credential-env`.
    ///
    /// Call this with the built-in catalog before [`UnloadedOperator::load_catalogs`] to seed
    /// early redaction; call [`Operator::effective_credential_envs`] again once custom catalogs
    /// are loaded.
    pub fn effective_credential_envs(&self, models: &ModelCatalog) -> Vec<EnvName> {
        effective_credential_envs_for(
            &self.credential_envs,
            &self.provider_origins_without_env,
            models,
        )
    }

    /// Loads every custom catalog that the operator layer declares, so that their credentials are
    /// known before any operator or catalog error is printed: the effective `plugins.load` list,
    /// plus the catalogs that an operator file which failed its strict parse declares. Rows from a
    /// failed file only serve credential discovery, since [`Operator::check`] then fails.
    ///
    /// Discovery is incomplete when a catalog fails to load or a failed operator file's catalog
    /// list cannot be read. Every operator-layer error then hides its path and raw diagnostic, the
    /// same way a catalog error always does.
    #[must_use]
    pub fn load_catalogs(mut self) -> LoadedOperator {
        let mut loaded = LoadedCatalogs::default();
        let mut complete = !self.unlisted_catalogs;
        let mut catalog_error = None;
        let paths: Vec<(Source, String)> = self
            .catalog_load_paths()
            .into_iter()
            .chain(self.failed_file_catalogs)
            .collect();
        for (source, path) in paths {
            let resolved = resolve_catalog_path(Path::new(&path), &source);
            if !loaded.paths.contains(&resolved) {
                loaded.paths.push(resolved);
            }
            match load_catalog_file(Path::new(&path), &source) {
                Ok(found) => loaded.rows.extend(found),
                Err(error) => {
                    complete = false;
                    if catalog_error.is_none() {
                        catalog_error = Some(hidden_catalog_error(&source, &error));
                    }
                }
            }
        }
        if !complete {
            for (_, file) in &mut self.files {
                // An error whose source is already a placeholder was hidden when the file was read.
                if let Err(error) = file
                    && error.source != error.source.redacted_path()
                {
                    *error = hidden_error(error, HIDDEN_CATALOGS);
                }
            }
        }
        let operator = Operator {
            credential_envs: self.credential_envs,
            provider_origins_without_env: self.provider_origins_without_env,
            files: self.files,
            catalog_error,
        };
        LoadedOperator {
            operator,
            catalogs: loaded,
        }
    }

    /// Any `plugins.load` catalog paths declared in the effective operator layer (the operator
    /// file's `plugins.load` replaces the Action inputs' list when set).
    fn catalog_load_paths(&self) -> Vec<(Source, String)> {
        let mut effective: Vec<(Source, String)> = Vec::new();
        for (source, file) in &self.files {
            if let Ok(file) = file
                && let Some(load) = file.plugins.as_ref().and_then(|p| p.load.as_ref())
            {
                effective = load
                    .iter()
                    .filter_map(|entry| match entry {
                        LoadEntry::Catalog(path) => Some((source.clone(), path.clone())),
                        _ => None,
                    })
                    .collect();
            }
        }
        effective
    }
}

impl Operator {
    /// Returns the first read or parse error from the operator layer, if any. Call this before
    /// plugin setup or repository reads so an incomplete operator read stops before other paths
    /// can be printed.
    ///
    /// A catalog that [`UnloadedOperator::load_catalogs`] could not load is an error too, reported
    /// after any operator file error. While discovery is incomplete both hide their paths and raw
    /// diagnostics.
    pub fn check(&self) -> Result<(), ConfigError> {
        if let Some((_, Err(e))) = self.files.iter().find(|(_, file)| file.is_err()) {
            return Err(e.clone());
        }
        if let Some(e) = &self.catalog_error {
            return Err(e.clone());
        }
        Ok(())
    }

    /// Returns every effective credential environment variable bound by the operator layer and
    /// matched catalog rows in `models`: explicit `providers[].credential-env` bindings plus any
    /// catalog-default `credential_env` for an operator provider origin that omitted
    /// `credential-env`.
    pub fn effective_credential_envs(&self, models: &ModelCatalog) -> Vec<EnvName> {
        effective_credential_envs_for(
            &self.credential_envs,
            &self.provider_origins_without_env,
            models,
        )
    }

    /// Merges the operator layer and `repo` over the defaults that `plugin_ids` gives, validating
    /// `models.chains` against `models`. The first error stops the merge.
    pub fn merge(
        self,
        plugin_ids: &PluginIds,
        models: &ModelCatalog,
        repo: Option<RepoLayer>,
    ) -> Result<Config, ConfigError> {
        let effective_creds = self.effective_credential_envs(models);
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
        let mut config = merge::merge(files, plugin_ids, models, &effective_creds)?;
        if let Some((source, file)) = base_to_validate {
            operator_files.push((source, *file));
            let _ = merge::merge(operator_files, plugin_ids, models, &effective_creds)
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

/// Which kind of declarative plugin entry [`Config::read_declarative_entries`] loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclarativeKind {
    Profile,
    Skill,
}

/// One declarative profile or skill file read from the operator layer or the pinned base commit,
/// ready to pass to a `Profile` plugin such as `plugin-markdown`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedDeclarative {
    pub kind: DeclarativeKind,
    /// Display or repository-relative path of the file that was read.
    pub path: String,
    /// Where the entry came from (`Operator` or `Repo`).
    pub source: plugin_api::Source,
    /// Resolved base commit SHA for `Repo` entries; `None` for operator entries.
    pub sha: Option<String>,
    /// Resolved local filesystem path for operator entries; `None` for `Repo` entries.
    pub local_path: Option<PathBuf>,
    /// Raw UTF-8 text of the file.
    pub text: String,
}

impl Config {
    /// Reads every declarative `profile` and `skill` entry in the merged `plugins.load` list.
    ///
    /// - Repo-layer entries load ONLY from the pinned base commit through [`Repo::read_base_file`],
    ///   never from the PR head or the local working tree, even under `repo-config-source: head`.
    /// - Operator-layer entries resolve relative to the operator config file that declared them.
    /// - `LoadEntry::Rules` entries are skipped here and loaded by [`Config::read_rules_entries`].
    /// - `LoadEntry::Catalog` entries are skipped here because [`UnloadedOperator::load_catalogs`]
    ///   loads them before config merge (and repo config forbids them).
    pub fn read_declarative_entries(
        &self,
        repo: Option<&Repo>,
    ) -> Result<Vec<LoadedDeclarative>, ConfigError> {
        let Some(load) = &self.load else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (i, entry) in load.value.iter().enumerate() {
            let key_path = format!("plugins.load[{i}].{}", entry.kind());
            let kind = match entry {
                LoadEntry::Catalog(_) | LoadEntry::Rules(_) => continue,
                LoadEntry::Profile(_) => DeclarativeKind::Profile,
                LoadEntry::Skill(_) => DeclarativeKind::Skill,
            };
            let raw_path = entry.path();
            if load.source.is_repo() {
                let Some(repo) = repo else {
                    return Err(ConfigError::at(
                        &load.source,
                        key_path,
                        "cannot load a repo declarative file without `--repo`",
                    ));
                };
                let (resolved_path, text) =
                    read_base_declarative(repo, raw_path, kind, &load.source, &key_path)?;
                out.push(LoadedDeclarative {
                    kind,
                    path: resolved_path,
                    source: plugin_api::Source::Repo,
                    sha: Some(repo.base().to_string()),
                    local_path: None,
                    text,
                });
            } else {
                let mut resolved = resolve_catalog_path(Path::new(raw_path), &load.source);
                if kind == DeclarativeKind::Skill && resolved.is_dir() {
                    resolved = resolved.join("SKILL.md");
                }
                let text = read_local_declarative(&resolved)
                    .map_err(|reason| ConfigError::at(&load.source, &key_path, reason))?;
                out.push(LoadedDeclarative {
                    kind,
                    path: resolved.display().to_string(),
                    source: plugin_api::Source::Operator,
                    sha: None,
                    local_path: Some(resolved),
                    text,
                });
            }
        }
        Ok(out)
    }

    /// Reads and validates every `- rules: <path>` entry in the merged `plugins.load` list.
    ///
    /// Repo-layer rules load strictly from the pinned base commit (`Repo::read_base_file`, never
    /// PR head). Operator-layer rules resolve from the operator file's directory with non-blocking
    /// no-follow checks and checkout-overlap protection against `repo_dir`.
    pub fn read_rules_entries(
        &self,
        repo: Option<&Repo>,
        repo_dir: Option<&Path>,
    ) -> Result<LoadedRulesResult, ConfigError> {
        rules::read_rules_entries(self, repo, repo_dir)
    }
}

/// Resolves the local filesystem path for an operator-supplied declarative companion file (such as
/// a `prompt` path). Returns `None` for repo-sourced entries, which are read from the base commit.
pub fn resolve_declarative_companion_local_path(
    entry: &LoadedDeclarative,
    rel_path: &str,
) -> Option<PathBuf> {
    if entry.source == plugin_api::Source::Repo {
        return None;
    }
    let target = if Path::new(rel_path).is_absolute() {
        PathBuf::from(rel_path)
    } else if let Some(parent) = entry.local_path.as_deref().and_then(Path::parent) {
        parent.join(rel_path)
    } else {
        PathBuf::from(rel_path)
    };
    Some(target)
}

/// Reads a companion file (such as a `prompt` path referenced by a declarative profile) from the
/// same trusted source as `entry`: the pinned base commit for repo entries, or relative to the
/// operator file for operator entries.
pub fn read_declarative_companion(
    entry: &LoadedDeclarative,
    rel_path: &str,
    repo: Option<&Repo>,
) -> Result<Option<String>, String> {
    if entry.source == plugin_api::Source::Repo {
        let repo =
            repo.ok_or_else(|| "cannot read repo prompt file without `--repo`".to_string())?;
        let repo_path = RepoPath::new(rel_path)?;
        let bytes = repo
            .read_base_file(&repo_path, MAX_DECLARATIVE_BYTES)
            .map_err(|e| format!("base commit {}: {e}", repo.base().short()))?;
        bytes
            .map(|b| {
                String::from_utf8(b).map_err(|_| {
                    format!(
                        "the copy in the base commit {} is not valid UTF-8",
                        repo.base().short()
                    )
                })
            })
            .transpose()
    } else {
        let target = resolve_declarative_companion_local_path(entry, rel_path)
            .expect("operator entry always resolves a local path");
        match std::fs::symlink_metadata(&target) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot inspect `{}`: {e}", target.display())),
            Ok(_) => {}
        }
        read_local_declarative(&target).map(Some)
    }
}

fn read_base_declarative(
    repo: &Repo,
    raw_path: &str,
    kind: DeclarativeKind,
    source: &Source,
    key_path: &str,
) -> Result<(String, String), ConfigError> {
    let repo_path = RepoPath::new(raw_path).map_err(|e| ConfigError::at(source, key_path, e))?;
    let short = repo.base().short();
    let (actual_path, bytes) = match repo.read_base_file(&repo_path, MAX_DECLARATIVE_BYTES) {
        Ok(Some(bytes)) => (repo_path.as_str().to_string(), bytes),
        Ok(None) => {
            return Err(ConfigError::at(
                source,
                key_path,
                format!("file `{raw_path}` was not found in the base commit {short}"),
            ));
        }
        Err(ReadError::NotAFile("a directory")) if kind == DeclarativeKind::Skill => {
            let nested = format!("{}/SKILL.md", raw_path.trim_end_matches('/'));
            let nested_path =
                RepoPath::new(&nested).map_err(|e| ConfigError::at(source, key_path, e))?;
            match repo.read_base_file(&nested_path, MAX_DECLARATIVE_BYTES) {
                Ok(Some(bytes)) => (nested, bytes),
                Ok(None) => {
                    return Err(ConfigError::at(
                        source,
                        key_path,
                        format!("file `{nested}` was not found in the base commit {short}"),
                    ));
                }
                Err(e) => {
                    return Err(ConfigError::at(
                        source,
                        key_path,
                        format!("cannot read `{nested}` from the base commit {short}: {e}"),
                    ));
                }
            }
        }
        Err(ReadError::TooLarge { cap }) => {
            return Err(ConfigError::at(
                source,
                key_path,
                format!(
                    "the copy of `{raw_path}` in the base commit {short} is larger than the {cap}-byte cap"
                ),
            ));
        }
        Err(e) => {
            return Err(ConfigError::at(
                source,
                key_path,
                format!("cannot read `{raw_path}` from the base commit {short}: {e}"),
            ));
        }
    };
    let text = String::from_utf8(bytes).map_err(|_| {
        ConfigError::at(
            source,
            key_path,
            format!("the copy of `{actual_path}` in the base commit {short} is not valid UTF-8"),
        )
    })?;
    Ok((actual_path, text))
}

fn read_local_declarative(path: &Path) -> Result<String, String> {
    use std::fs::OpenOptions;
    use std::io::Read;

    let pre_meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect `{}`: {e}", path.display()))?;
    if pre_meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to follow symlink at `{}`",
            path.display()
        ));
    }
    if !pre_meta.is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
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
            return format!("refusing to follow symlink at `{}`", path.display());
        }
        format!("cannot open `{}`: {e}", path.display())
    })?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect `{}`: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    if meta.len() > MAX_DECLARATIVE_BYTES {
        return Err(format!(
            "`{}` is larger than the {MAX_DECLARATIVE_BYTES}-byte cap",
            path.display()
        ));
    }
    let mut buf = Vec::new();
    file.take(MAX_DECLARATIVE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if buf.len() as u64 > MAX_DECLARATIVE_BYTES {
        return Err(format!(
            "`{}` is larger than the {MAX_DECLARATIVE_BYTES}-byte cap",
            path.display()
        ));
    }
    String::from_utf8(buf).map_err(|_| format!("`{}` is not valid UTF-8", path.display()))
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
