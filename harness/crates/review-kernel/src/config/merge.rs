//! Merges the layers into one [`Config`] and keeps the source of every value.
//!
//! - Maps merge key by key. A later layer replaces a scalar or an ordered list, such as
//!   `plugins.load` or `plugins.filters.order`, even with an empty list.
//! - `enable`, `disable` and `require` are sets that every layer adds to. A disable wins over any
//!   enable, and a disable of a required plugin is an error. Inside the operator layer, the
//!   operator file's `enable` or `require` list replaces the Action inputs' list; the two
//!   `disable` lists add up.
//! - Every plugin id must be one that the binary's [`PluginIds`] lists for that kind.
//! - The operator layer may raise or lower a retry or budget limit; the repo layer may only lower
//!   one. A `settings` output bound may only lower the kernel bound.
//! - `providers`, `grants`, `require`, `repo-config-source`, `plugins.load` catalog entries and
//!   enabling an opt-in plugin are errors in repo config.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::fmt::Display;

use plugin_api::CatalogRow;

use super::catalog::PluginIds;
use super::types::{
    BudgetFile, Duration, EnvName, GrantsFile, LoadEntry, ModelId, ModelsFile, PluginId,
    PluginKind, ProviderEntry, RepoConfigSource, RetryFile, ReviewFile, SettingsFile, ShellFile,
    SpinLoopFile, TelemetryLogFile, Tier, TraceLevel,
};
use super::{
    ConfigError, DEFAULT_OUTPUT_BOUND, DEFAULT_SHELL_COMMAND_TIMEOUT,
    DEFAULT_SHELL_MAX_COMMAND_TIMEOUT, DEFAULT_SPIN_LOOP_MAX_IDENTICAL_CALLS,
    DEFAULT_TRACE_MAX_FILE_BYTES, MIN_TRACE_MAX_FILE_BYTES, ModelCatalog, Source,
};
use crate::secrets::{Secrets, contains_bytes, normalize_origin};

/// A value and the source that set it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sourced<T> {
    pub value: T,
    pub source: Source,
}

impl<T> Sourced<T> {
    fn new(value: T, source: &Source) -> Self {
        Sourced {
            value,
            source: source.clone(),
        }
    }

    fn default(value: T) -> Self {
        Sourced {
            value,
            source: Source::Defaults,
        }
    }
}

/// The merged sets of one plugin kind. Each id keeps the first source that added it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KindSets {
    pub enable: BTreeMap<PluginId, Source>,
    pub disable: BTreeMap<PluginId, Source>,
    pub require: BTreeMap<PluginId, Source>,
}

impl KindSets {
    /// On when enabled or required, and not disabled. A disable always wins, and the loader has
    /// already refused a disable of a required plugin.
    pub fn is_active(&self, id: &str) -> bool {
        let on = self
            .enable
            .keys()
            .chain(self.require.keys())
            .any(|k| k.as_str() == id);
        on && !self.disable.keys().any(|k| k.as_str() == id)
    }
}

/// The merged resend limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Retry {
    pub resends_per_request: Sourced<u32>,
    pub resends_per_run: Sourced<u32>,
    pub backoff_start: Sourced<Duration>,
    pub backoff_max: Sourced<Duration>,
    pub retry_after_max: Sourced<Duration>,
}

/// The merged per-command shell timeout limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellSettings {
    pub command_timeout: Sourced<Duration>,
    pub max_command_timeout: Sourced<Duration>,
}

/// The merged level and file cap of the opt-in `telemetry-log` trace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelemetryLogSettings {
    pub level: Sourced<TraceLevel>,
    pub max_file_bytes: Sourced<u64>,
}

/// The merged config.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub version: Sourced<u32>,
    pub plugins: BTreeMap<PluginKind, KindSets>,
    /// The execution order of the filters, or `None` for the registry order.
    pub filter_order: Option<Sourced<Vec<PluginId>>>,
    /// The declarative plugins to load, or `None` when no layer sets `plugins.load`.
    pub load: Option<Sourced<Vec<LoadEntry>>>,
    pub run_time: Sourced<Duration>,
    /// The maximum number of provider turns in one model pass.
    pub max_turns: Sourced<u32>,
    /// The maximum tool-output bytes one model pass collects.
    pub max_tool_output_bytes_per_pass: Sourced<u64>,
    pub shell: ShellSettings,
    pub output_bounds: BTreeMap<PluginId, Sourced<u64>>,
    pub telemetry_log: TelemetryLogSettings,
    /// How many identical tool calls the opt-in `spin-loop` guard allows in one model pass.
    pub spin_loop_max_identical_calls: Sourced<u32>,
    pub chains: BTreeMap<Tier, Sourced<Vec<ModelId>>>,
    pub retry: Retry,
    pub providers: Sourced<Vec<ProviderEntry>>,
    pub env_allowlist: Sourced<Vec<EnvName>>,
    pub granted_output_bounds: BTreeMap<PluginId, Sourced<u64>>,
    pub repo_config_source: Sourced<RepoConfigSource>,
    /// Whether the `refuter` pass runs after the passes of every review profile.
    pub refuter: Sourced<bool>,
    /// The warnings that the choice of the repo config commit raised.
    pub repo_notes: Vec<String>,
}

impl Config {
    /// The built-in defaults: every plugin in `plugin_ids` on except opt-in plugins, the required
    /// plugins required, and the #45 numbers.
    pub fn defaults(plugin_ids: &PluginIds) -> Self {
        let mut plugins: BTreeMap<PluginKind, KindSets> = PluginKind::ALL
            .iter()
            .map(|&k| (k, KindSets::default()))
            .collect();
        for kind in PluginKind::ALL {
            let sets = plugins.get_mut(&kind).expect("every kind has sets");
            for id in plugin_ids.ids(kind) {
                if !plugin_ids.is_opt_in(kind, id) {
                    sets.enable.insert(id.clone(), Source::Defaults);
                }
            }
        }
        for (kind, id) in plugin_ids.required() {
            let sets = plugins.get_mut(&kind).expect("every kind has sets");
            sets.require.insert(id.clone(), Source::Defaults);
        }
        Config {
            version: Sourced::default(1),
            plugins,
            filter_order: None,
            load: None,
            run_time: Sourced::default(Duration::from_secs(30 * 60)),
            max_turns: Sourced::default(review_core::MAX_TURNS),
            max_tool_output_bytes_per_pass: Sourced::default(
                review_core::MAX_TOOL_OUTPUT_BYTES_PER_PASS as u64,
            ),
            shell: ShellSettings {
                command_timeout: Sourced::default(DEFAULT_SHELL_COMMAND_TIMEOUT),
                max_command_timeout: Sourced::default(DEFAULT_SHELL_MAX_COMMAND_TIMEOUT),
            },
            output_bounds: BTreeMap::new(),
            telemetry_log: TelemetryLogSettings {
                level: Sourced::default(TraceLevel::Full),
                max_file_bytes: Sourced::default(DEFAULT_TRACE_MAX_FILE_BYTES),
            },
            spin_loop_max_identical_calls: Sourced::default(DEFAULT_SPIN_LOOP_MAX_IDENTICAL_CALLS),
            chains: BTreeMap::new(),
            retry: Retry {
                resends_per_request: Sourced::default(2),
                resends_per_run: Sourced::default(6),
                backoff_start: Sourced::default(Duration::from_secs(1)),
                backoff_max: Sourced::default(Duration::from_secs(20)),
                retry_after_max: Sourced::default(Duration::from_secs(60)),
            },
            providers: Sourced::default(Vec::new()),
            env_allowlist: Sourced::default(Vec::new()),
            granted_output_bounds: BTreeMap::new(),
            repo_config_source: Sourced::default(RepoConfigSource::Base),
            refuter: Sourced::default(false),
            repo_notes: Vec::new(),
        }
    }
}

impl Config {
    /// The merged sets of `kind`.
    pub fn sets(&self, kind: PluginKind) -> &KindSets {
        &self.plugins[&kind]
    }

    /// Whether the plugin `id` of `kind` is on after the merge.
    pub fn is_active(&self, kind: PluginKind, id: &str) -> bool {
        self.sets(kind).is_active(id)
    }

    /// The kernel output bound of the tool `id`: an operator grant, or the default.
    pub fn kernel_output_bound(&self, id: &PluginId) -> u64 {
        self.granted_output_bounds
            .get(id)
            .map_or(DEFAULT_OUTPUT_BOUND, |g| g.value)
    }

    /// The effective output bound of the tool `id`: the configured setting when set, or the kernel
    /// bound.
    pub fn output_bound(&self, id: &PluginId) -> u64 {
        self.output_bounds
            .get(id)
            .map_or_else(|| self.kernel_output_bound(id), |b| b.value)
    }

    /// The effective output bound for every tool configured via `settings.output-bounds` or
    /// `grants.output-bounds`. Tools absent from this map use [`DEFAULT_OUTPUT_BOUND`].
    pub fn effective_output_bounds(&self) -> BTreeMap<String, u64> {
        self.output_bounds
            .keys()
            .chain(self.granted_output_bounds.keys())
            .map(|id| (id.as_str().to_string(), self.output_bound(id)))
            .collect()
    }

    /// The name of each active operator grant, such as `grants.env-allowlist.RUST_LOG`, with no
    /// value. `run_started` reports them.
    pub fn grants(&self) -> Vec<String> {
        self.active_grants().map(|(name, _)| name).collect()
    }

    /// Each `grants.env-allowlist` name with its value from `lookup`, once, for the shell sandbox's
    /// environment. Call it before sandbox setup. The loader has already refused secret,
    /// credential, token and fixed sandbox names; this checks the values. A name that `lookup`
    /// does not find is unset in the harness process and is left out. Each of these is an error
    /// that names the list entry and never the value:
    ///
    /// - a value that contains a nonempty value in `secrets` (the held credentials) or the
    ///   nonempty value of a GitHub or runner token that `lookup` finds, compared byte for byte;
    /// - a value that is not UTF-8, since the sandbox passes only UTF-8 values.
    ///
    /// Nothing else receives these values.
    pub fn granted_env(
        &self,
        lookup: impl Fn(&str) -> Option<OsString>,
        secrets: &Secrets,
    ) -> Result<Vec<(String, String)>, ConfigError> {
        let allow = &self.env_allowlist;
        let tokens: Vec<OsString> = TOKEN_NAMES
            .iter()
            .filter_map(|name| lookup(name))
            .filter(|value| !value.is_empty())
            .collect();
        let mut seen = HashSet::new();
        let mut env = Vec::new();
        for (i, name) in allow.value.iter().enumerate() {
            if !seen.insert(name.as_str()) {
                continue;
            }
            let Some(value) = lookup(name.as_str()) else {
                continue;
            };
            let refuse = |reason: &str| {
                ConfigError::at(
                    &allow.source,
                    format!("grants.env-allowlist[{i}]"),
                    format!(
                        "the value of `{name}` {reason}; change the value or remove `{name}` from this list"
                    ),
                )
            };
            let bytes = value.as_encoded_bytes();
            if secrets.found_in(bytes)
                || tokens
                    .iter()
                    .any(|token| contains_bytes(bytes, token.as_encoded_bytes()))
            {
                return Err(refuse(
                    "contains a provider credential or a GitHub or runner token, and no grant passes a secret into the shell sandbox",
                ));
            }
            let value = value.into_string().map_err(|_| {
                refuse("is not valid UTF-8, and the shell sandbox passes only UTF-8 values")
            })?;
            env.push((name.as_str().to_string(), value));
        }
        Ok(env)
    }

    /// One warning for each active grant: each granted environment variable, and each grant that
    /// raises a kernel bound. Then the warnings about the commit that repo config came from.
    pub fn warnings(&self) -> Vec<String> {
        self.active_grants()
            .map(|(_, warning)| warning)
            .chain(self.repo_notes.iter().cloned())
            .collect()
    }

    /// Converts the merged retry settings into `review_core::RetryLimits`.
    pub fn retry_limits(&self) -> review_core::RetryLimits {
        review_core::RetryLimits::new(
            self.retry.resends_per_request.value,
            self.retry.resends_per_run.value,
            self.retry.backoff_start.value.as_std(),
            self.retry.backoff_max.value.as_std(),
            self.retry.retry_after_max.value.as_std(),
        )
    }

    /// Resolves every effective `(origin, EnvName)` credential binding across the merged
    /// operator `providers` and `models`: an explicit `credential-env` on a provider entry wins
    /// for its origin; otherwise the one `credential_env` declared by catalog rows sharing that
    /// normalized origin becomes active.
    pub fn effective_origin_credentials(&self, models: &ModelCatalog) -> Vec<(String, EnvName)> {
        resolve_origin_credentials(&self.providers.value, models)
    }

    /// Resolves `models.chains.<tier>` into runnable [`CatalogRow`] entries, skipping any entry
    /// whose credential environment variable is unset (with a warning). Returns an error naming
    /// the key path, file and layer when `tier` is absent or when every entry in the chain was
    /// skipped.
    pub fn resolve_chain(
        &self,
        tier: &str,
        models: &ModelCatalog,
        has_env: impl Fn(&str) -> bool,
    ) -> Result<(Vec<CatalogRow>, Vec<String>), ConfigError> {
        let Some((tier_key, chain)) = self.chains.iter().find(|(t, _)| t.as_str() == tier) else {
            return Err(ConfigError::at(
                &Source::Defaults,
                format!("models.chains.{tier}"),
                format!("no model chain is configured for tier `{tier}`"),
            ));
        };
        let mut resolved = Vec::new();
        let mut warnings = Vec::new();
        for (i, model_id) in chain.value.iter().enumerate() {
            let Some(base_row) = models.lookup(model_id.as_str()) else {
                return Err(ConfigError::unknown_model(
                    &chain.source,
                    tier_key,
                    i,
                    format!("model `{model_id}` is not in any loaded model catalog"),
                ));
            };
            let cred_env = effective_credential_env(&self.providers.value, base_row);
            if let Some(env_name) = cred_env
                && !has_env(env_name)
            {
                warnings.push(format!(
                    "models.chains.{tier}[{i}] (`{model_id}`) skipped because credential environment variable `{env_name}` is not set"
                ));
                continue;
            }
            let mut row = base_row.clone();
            row.model = model_id.as_str().to_string();
            if let Some(env_name) = cred_env {
                row.credential_env = Some(env_name.to_string());
            }
            resolved.push(row);
        }
        if resolved.is_empty() {
            return Err(ConfigError::at(
                &chain.source,
                format!("models.chains.{tier}"),
                format!(
                    "every model in `models.chains.{tier}` was skipped because its credential environment variable is not set"
                ),
            ));
        }
        Ok((resolved, warnings))
    }

    /// The name and the warning of each active grant. A bound that only lowers relaxes nothing,
    /// so it is not one.
    fn active_grants(&self) -> impl Iterator<Item = (String, String)> + '_ {
        let allow = &self.env_allowlist;
        let mut seen = HashSet::new();
        let env = allow
            .value
            .iter()
            .enumerate()
            .filter(move |(_, name)| seen.insert(*name))
            .map(|(i, name)| {
                (
                    format!("grants.env-allowlist.{name}"),
                    format!(
                        "grants.env-allowlist[{i}] passes `{name}`, with its value from the harness process, into the shell sandbox; set by {}",
                        allow.source
                    ),
                )
            });
        let bounds = self
            .granted_output_bounds
            .iter()
            .filter(|(_, g)| g.value > DEFAULT_OUTPUT_BOUND)
            .map(|(id, g)| {
                (
                    format!("grants.output-bounds.{id}"),
                    format!(
                        "grants.output-bounds.{id} raises the output bound of `{id}` from {DEFAULT_OUTPUT_BOUND} to {} bytes; larger tool outputs use more model context and token budget; set by {}",
                        g.value, g.source
                    ),
                )
            });
        env.chain(bounds)
    }
}

/// Returns the explicit `credential-env` that any provider entry sets for `origin` (after
/// trailing-slash normalization). Validation refuses entries that set different names for one
/// origin, so the result does not depend on the order of the entries.
fn explicit_credential_env<'a>(
    providers: &'a [ProviderEntry],
    origin: &str,
) -> Option<&'a EnvName> {
    let origin = normalize_origin(origin);
    providers
        .iter()
        .filter(|p| normalize_origin(p.origin.as_str()) == origin)
        .find_map(|p| p.credential_env.as_ref())
}

/// Resolves the effective credential environment variable for `row` against `providers`.
/// An explicit `credential-env` on any provider entry for the row's origin wins over the catalog
/// row's default; keyless rows with no provider override return `None`.
pub(crate) fn effective_credential_env<'a>(
    providers: &'a [ProviderEntry],
    row: &'a CatalogRow,
) -> Option<&'a str> {
    explicit_credential_env(providers, &row.origin)
        .map(EnvName::as_str)
        .or(row.credential_env.as_deref())
}

/// Resolves every effective `(origin, EnvName)` binding across `providers` and `models`:
/// an explicit `credential-env` on any provider entry wins for that origin; otherwise a single
/// `credential_env` declared by catalog rows sharing that normalized origin becomes active.
pub(crate) fn resolve_origin_credentials(
    providers: &[ProviderEntry],
    models: &ModelCatalog,
) -> Vec<(String, EnvName)> {
    let mut by_origin: BTreeMap<String, EnvName> = BTreeMap::new();
    for provider in providers {
        let origin = normalize_origin(provider.origin.as_str());
        if by_origin.contains_key(&origin) {
            continue;
        }
        if let Some(env) = explicit_credential_env(providers, provider.origin.as_str()) {
            by_origin.insert(origin, env.clone());
            continue;
        }
        // Validation refuses more than one default for an origin, so only one can be bound.
        if let [env] =
            catalog_credential_envs_for_origin(provider.origin.as_str(), models).as_slice()
        {
            by_origin.insert(origin, env.clone());
        }
    }
    by_origin.into_iter().collect()
}

/// Returns every distinct valid [`EnvName`] declared as `credential_env` by catalog rows sharing
/// `origin` (after trailing-slash normalization).
pub(crate) fn catalog_credential_envs_for_origin(
    origin: &str,
    models: &ModelCatalog,
) -> Vec<EnvName> {
    let target_origin = normalize_origin(origin);
    let mut seen = BTreeSet::new();
    for row in models.rows() {
        if normalize_origin(&row.origin) == target_origin
            && let Some(raw_env) = &row.credential_env
            && let Ok(env) = EnvName::try_from(raw_env.clone())
        {
            seen.insert(env);
        }
    }
    seen.into_iter().collect()
}

/// Merges the files over the built-in defaults, in the order given: the Action inputs, the
/// operator file, then repo config. `credential_envs` holds the effective credential variables
/// that the operator sources and matched catalog rows bind, which no grant may pass to the shell.
pub(crate) fn merge(
    files: Vec<(Source, ReviewFile)>,
    plugin_ids: &PluginIds,
    models: &ModelCatalog,
    credential_envs: &[EnvName],
) -> Result<Config, ConfigError> {
    let mut config = Config::defaults(plugin_ids);
    let mut checked_operator_bounds = false;
    for (source, file) in files {
        if source.is_repo() && !checked_operator_bounds {
            check_output_bounds(&config)?;
            check_shell_timeouts(&config)?;
            checked_operator_bounds = true;
        }
        apply(&mut config, file, &source, plugin_ids)?;
    }
    check_required(&config)?;
    check_filter_order(&config)?;
    check_output_bounds(&config)?;
    check_shell_timeouts(&config)?;
    check_env_allowlist(&config, credential_envs)?;
    check_provider_credentials(&config, models)?;
    check_chains(&config, models)?;
    Ok(config)
}

fn apply(
    config: &mut Config,
    file: ReviewFile,
    source: &Source,
    plugin_ids: &PluginIds,
) -> Result<(), ConfigError> {
    if source.is_repo() {
        refuse_operator_only(&file, source)?;
    }
    config.version = Sourced::new(file.version, source);
    if let Some(plugins) = file.plugins {
        for kind in PluginKind::ALL {
            let Some(sets) = plugins.sets(kind) else {
                continue;
            };
            let merged = config.plugins.get_mut(&kind).expect("every kind has sets");
            for (name, list, into, replaces_inputs) in [
                ("enable", &sets.enable, &mut merged.enable, true),
                ("disable", &sets.disable, &mut merged.disable, false),
                ("require", &sets.require, &mut merged.require, true),
            ] {
                let Some(list) = list else {
                    continue;
                };
                let is_disable = name == "disable";
                check_ids(plugin_ids, kind, name, list, source, is_disable)?;
                if source.is_repo() && name == "enable" {
                    for (i, id) in list.iter().enumerate() {
                        if plugin_ids.is_opt_in(kind, id) {
                            return Err(ConfigError::at(
                                source,
                                format!("plugins.{}.enable[{i}]", kind.key()),
                                format!(
                                    "`{id}` is an opt-in plugin; only the operator layer may enable it, and repo config may only disable it"
                                ),
                            ));
                        }
                    }
                }
                // Inside the operator layer the operator file's list wins over the Action
                // inputs' list, even when it is empty. The disable lists add up instead, so
                // `allow-bash: "false"` keeps the shell off.
                if replaces_inputs && matches!(source, Source::OperatorFile(_)) {
                    into.retain(|_, from| !matches!(from, Source::ActionInputs(_)));
                }
                for id in list {
                    if is_disable && plugin_ids.is_unavailable(kind, id) {
                        continue;
                    }
                    into.entry(id.clone()).or_insert_with(|| source.clone());
                }
            }
        }
        if let Some(order) = plugins.filters.and_then(|f| f.order) {
            check_ids(
                plugin_ids,
                PluginKind::Filters,
                "order",
                &order,
                source,
                false,
            )?;
            config.filter_order = Some(Sourced::new(order, source));
        }
        // An ordered list: a later list replaces it, even an empty one. A path resolves against
        // the root of the layer that names it.
        if let Some(load) = plugins.load {
            config.load = Some(Sourced::new(load, source));
        }
    }
    if let Some(SettingsFile {
        budget,
        shell,
        output_bounds,
        refuter,
        telemetry_log,
        spin_loop,
    }) = file.settings
    {
        if let Some(on) = refuter {
            config.refuter = Sourced::new(on, source);
        }
        if let Some(TelemetryLogFile {
            level,
            max_file_bytes,
        }) = telemetry_log
        {
            // `summary` sorts below `full`, so repo config may lower the level and never raise it.
            set_limit(
                &mut config.telemetry_log.level,
                level,
                source,
                "settings.telemetry-log.level",
            )?;
            if max_file_bytes.is_some_and(|bytes| bytes < MIN_TRACE_MAX_FILE_BYTES) {
                return Err(ConfigError::at(
                    source,
                    "settings.telemetry-log.max-file-bytes",
                    format!("the trace file cap must be at least {MIN_TRACE_MAX_FILE_BYTES} bytes"),
                ));
            }
            set_limit(
                &mut config.telemetry_log.max_file_bytes,
                max_file_bytes,
                source,
                "settings.telemetry-log.max-file-bytes",
            )?;
        }
        if let Some(SpinLoopFile {
            max_identical_calls,
        }) = spin_loop
        {
            if max_identical_calls == Some(0) {
                return Err(ConfigError::at(
                    source,
                    "settings.spin-loop.max-identical-calls",
                    "the identical-call limit must be greater than 0",
                ));
            }
            set_limit(
                &mut config.spin_loop_max_identical_calls,
                max_identical_calls,
                source,
                "settings.spin-loop.max-identical-calls",
            )?;
        }
        if let Some(BudgetFile {
            run_time,
            max_turns,
            max_tool_output_bytes_per_pass,
        }) = budget
        {
            set_limit(
                &mut config.run_time,
                run_time,
                source,
                "settings.budget.run-time",
            )?;
            if max_turns == Some(0) {
                return Err(ConfigError::at(
                    source,
                    "settings.budget.max-turns",
                    "the turn limit must be greater than 0",
                ));
            }
            set_limit(
                &mut config.max_turns,
                max_turns,
                source,
                "settings.budget.max-turns",
            )?;
            if max_tool_output_bytes_per_pass == Some(0) {
                return Err(ConfigError::at(
                    source,
                    "settings.budget.max-tool-output-bytes-per-pass",
                    "the tool-output budget must be greater than 0",
                ));
            }
            set_limit(
                &mut config.max_tool_output_bytes_per_pass,
                max_tool_output_bytes_per_pass,
                source,
                "settings.budget.max-tool-output-bytes-per-pass",
            )?;
        }
        if let Some(ShellFile {
            command_timeout,
            max_command_timeout,
        }) = shell
        {
            if let Some(timeout) = command_timeout {
                if timeout == Duration::from_millis(0) {
                    return Err(ConfigError::at(
                        source,
                        "settings.shell.command-timeout",
                        "the shell command timeout must be greater than 0",
                    ));
                }
                set_limit(
                    &mut config.shell.command_timeout,
                    Some(timeout),
                    source,
                    "settings.shell.command-timeout",
                )?;
            }
            if let Some(max_timeout) = max_command_timeout {
                if max_timeout == Duration::from_millis(0) {
                    return Err(ConfigError::at(
                        source,
                        "settings.shell.max-command-timeout",
                        "the shell max command timeout must be greater than 0",
                    ));
                }
                set_limit(
                    &mut config.shell.max_command_timeout,
                    Some(max_timeout),
                    source,
                    "settings.shell.max-command-timeout",
                )?;
            }
        }
        for (id, bound) in output_bounds.into_iter().flatten() {
            let path = format!("settings.output-bounds.{id}");
            check_tool(plugin_ids, &id, source, &path)?;
            match config.output_bounds.get_mut(&id) {
                Some(current) => set_limit(current, Some(bound), source, &path)?,
                None => {
                    config.output_bounds.insert(id, Sourced::new(bound, source));
                }
            }
        }
    }
    if let Some(ModelsFile { chains, retry }) = file.models {
        for (tier, chain) in chains.into_iter().flatten() {
            let chain = chain.0;
            if chain.is_empty() {
                return Err(ConfigError::at(
                    source,
                    format!("models.chains.{tier}"),
                    "the chain is empty; give at least one model",
                ));
            }
            config.chains.insert(tier, Sourced::new(chain, source));
        }
        if let Some(RetryFile {
            resends_per_request,
            resends_per_run,
            backoff_start,
            backoff_max,
            retry_after_max,
        }) = retry
        {
            let r = &mut config.retry;
            let p = "models.retry.";
            set_limit(
                &mut r.resends_per_request,
                resends_per_request,
                source,
                &format!("{p}resends-per-request"),
            )?;
            set_limit(
                &mut r.resends_per_run,
                resends_per_run,
                source,
                &format!("{p}resends-per-run"),
            )?;
            set_limit(
                &mut r.backoff_start,
                backoff_start,
                source,
                &format!("{p}backoff-start"),
            )?;
            set_limit(
                &mut r.backoff_max,
                backoff_max,
                source,
                &format!("{p}backoff-max"),
            )?;
            set_limit(
                &mut r.retry_after_max,
                retry_after_max,
                source,
                &format!("{p}retry-after-max"),
            )?;
        }
    }
    if let Some(providers) = file.providers {
        config.providers = Sourced::new(providers, source);
    }
    if let Some(GrantsFile {
        env_allowlist,
        output_bounds,
    }) = file.grants
    {
        if let Some(names) = env_allowlist {
            config.env_allowlist = Sourced::new(names, source);
        }
        for (id, bound) in output_bounds.into_iter().flatten() {
            check_tool(
                plugin_ids,
                &id,
                source,
                &format!("grants.output-bounds.{id}"),
            )?;
            config
                .granted_output_bounds
                .insert(id, Sourced::new(bound, source));
        }
    }
    if let Some(choice) = file.repo_config_source {
        config.repo_config_source = Sourced::new(choice, source);
    }
    Ok(())
}

/// Refuses an id that `plugin_ids` does not list under `kind`, so a typo such as `shel` cannot
/// leave the shell on in silence. When `allow_unavailable` is true (`plugins.<kind>.disable`),
/// known optional plugins compiled out of this binary pass as a no-op.
fn check_ids(
    plugin_ids: &PluginIds,
    kind: PluginKind,
    list: &str,
    ids: &[PluginId],
    source: &Source,
    allow_unavailable: bool,
) -> Result<(), ConfigError> {
    for (i, id) in ids.iter().enumerate() {
        if allow_unavailable && plugin_ids.is_unavailable(kind, id) {
            continue;
        }
        if let Some(refusal) = plugin_ids.refusal(kind, id) {
            return Err(ConfigError::at(
                source,
                format!("plugins.{}.{list}[{i}]", kind.key()),
                refusal,
            ));
        }
    }
    Ok(())
}

fn check_tool(
    plugin_ids: &PluginIds,
    id: &PluginId,
    source: &Source,
    path: &str,
) -> Result<(), ConfigError> {
    match plugin_ids.refusal(PluginKind::Tools, id) {
        Some(refusal) => Err(ConfigError::at(source, path, refusal)),
        None => Ok(()),
    }
}

/// Sets a limit. The operator layer may raise or lower it; the repo layer may only lower it.
fn set_limit<T: PartialOrd + Display>(
    current: &mut Sourced<T>,
    new: Option<T>,
    source: &Source,
    path: &str,
) -> Result<(), ConfigError> {
    let Some(new) = new else {
        return Ok(());
    };
    if source.is_repo() && new > current.value {
        return Err(ConfigError::at(
            source,
            path,
            format!(
                "repo config may only lower this limit; it is {} from the {}, and this file sets {new}",
                current.value,
                current.source.layer()
            ),
        ));
    }
    *current = Sourced::new(new, source);
    Ok(())
}

/// The keys that only the operator layer may set. The parser has already refused a `null` or
/// empty value for each, so a repo file cannot name one and pass.
fn refuse_operator_only(file: &ReviewFile, source: &Source) -> Result<(), ConfigError> {
    let operator_only = |path: &str| {
        ConfigError::at(
            source,
            path,
            "only the operator layer may set this key; remove it from repo config",
        )
    };
    if file.providers.is_some() {
        return Err(operator_only("providers"));
    }
    if file.grants.is_some() {
        return Err(operator_only("grants"));
    }
    if file.repo_config_source.is_some() {
        return Err(operator_only("repo-config-source"));
    }
    if file
        .settings
        .as_ref()
        .is_some_and(|settings| settings.refuter.is_some())
    {
        return Err(operator_only("settings.refuter"));
    }
    if let Some(plugins) = &file.plugins {
        for kind in PluginKind::ALL {
            if plugins.sets(kind).is_some_and(|s| s.require.is_some()) {
                return Err(operator_only(&format!("plugins.{}.require", kind.key())));
            }
        }
        if let Some(load) = &plugins.load {
            for (i, entry) in load.iter().enumerate() {
                if matches!(entry, LoadEntry::Catalog(_)) {
                    return Err(ConfigError::at(
                        source,
                        format!("plugins.load[{i}].catalog"),
                        "only the operator layer may load a model catalog or add a provider origin; remove this entry from repo config",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Checks that every operator-configured normalized origin resolves to at most one effective
/// credential variable, so chain resolution and origin binding select the same credential.
/// Catalog rows sharing an origin may declare one default variable, or mix keyless rows with one
/// variable. An explicit `credential-env` on the provider entry overrides every catalog default
/// for that origin. Provider entries that repeat an origin must resolve to the same variable.
fn check_provider_credentials(config: &Config, models: &ModelCatalog) -> Result<(), ConfigError> {
    let mut by_origin: BTreeMap<String, (usize, Option<EnvName>)> = BTreeMap::new();
    for (i, provider) in config.providers.value.iter().enumerate() {
        let effective = match &provider.credential_env {
            Some(env) => Some(env.clone()),
            None => {
                let defaults = catalog_credential_envs_for_origin(provider.origin.as_str(), models);
                if defaults.len() > 1 {
                    let names = defaults
                        .iter()
                        .map(|e| format!("`{e}`"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(ConfigError::at(
                        &config.providers.source,
                        format!("providers[{i}]"),
                        format!(
                            "the loaded catalogs give origin `{}` more than one default credential ({names}); set `credential-env` on this provider entry, or give the catalog rows one credential",
                            provider.origin
                        ),
                    ));
                }
                defaults.into_iter().next()
            }
        };
        let origin = normalize_origin(provider.origin.as_str());
        match by_origin.get(&origin) {
            Some((first, first_env)) if *first_env != effective => {
                return Err(ConfigError::at(
                    &config.providers.source,
                    format!("providers[{i}]"),
                    format!(
                        "origin `{}` resolves to a different credential than `providers[{first}]`; use one credential for each origin",
                        provider.origin
                    ),
                ));
            }
            Some(_) => {}
            None => {
                by_origin.insert(origin, (i, effective));
            }
        }
    }
    Ok(())
}

/// Checks every `models.chains.<tier>[i]` entry against the loaded model catalog, the operator's
/// configured provider origins, and the wire formats supported by this binary.
fn check_chains(config: &Config, models: &ModelCatalog) -> Result<(), ConfigError> {
    for (tier, chain) in &config.chains {
        for (i, model_id) in chain.value.iter().enumerate() {
            let path = format!("models.chains.{tier}[{i}]");
            let Some(row) = models.lookup(model_id.as_str()) else {
                return Err(ConfigError::unknown_model(
                    &chain.source,
                    tier,
                    i,
                    format!(
                        "model `{model_id}` is not in any loaded model catalog; check the spelling or load a catalog that defines it"
                    ),
                ));
            };
            let row_origin = normalize_origin(&row.origin);
            let origin_configured = config
                .providers
                .value
                .iter()
                .any(|p| normalize_origin(p.origin.as_str()) == row_origin);
            if !origin_configured {
                return Err(ConfigError::at(
                    &chain.source,
                    path,
                    format!(
                        "model `{model_id}` uses origin `{}`, which the operator has not configured under `providers`",
                        row.origin
                    ),
                ));
            }
            if !models.supports(row.wire_format) {
                return Err(ConfigError::at(
                    &chain.source,
                    path,
                    format!(
                        "model `{model_id}` uses wire format `{}`, which this binary does not support",
                        row.wire_format
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// A disable of a required plugin is an error in the layer that wrote the disable.
fn check_required(config: &Config) -> Result<(), ConfigError> {
    for (kind, sets) in &config.plugins {
        for (id, disabled_by) in &sets.disable {
            if let Some(required_by) = sets.require.get(id) {
                return Err(ConfigError::at(
                    disabled_by,
                    format!("plugins.{}.disable", kind.key()),
                    format!(
                        "`{id}` is required by the {}, and a required plugin cannot be disabled; remove `{id}` from this list",
                        required_by.layer()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// `plugins.filters.order` names each enabled filter once and no other filter. The error names
/// the layer that set the order, and the layer of a disable that clashes with it.
fn check_filter_order(config: &Config) -> Result<(), ConfigError> {
    let Some(order) = &config.filter_order else {
        return Ok(());
    };
    let sets = config.sets(PluginKind::Filters);
    let mut seen = BTreeMap::new();
    for (i, id) in order.value.iter().enumerate() {
        let path = format!("plugins.filters.order[{i}]");
        if let Some(first) = seen.insert(id, i) {
            return Err(ConfigError::at(
                &order.source,
                path,
                format!("`{id}` is already at position {first}; name each filter once"),
            ));
        }
        if let Some(disabled_by) = sets.disable.get(id) {
            return Err(ConfigError::at(
                &order.source,
                path,
                format!(
                    "`{id}` is disabled by {disabled_by}, so the order cannot name it; remove it from this list or from that disable"
                ),
            ));
        }
    }
    let enabled = sets.enable.keys().chain(sets.require.keys());
    if let Some(missing) = enabled
        .into_iter()
        .find(|id| sets.is_active(id.as_str()) && !seen.contains_key(id))
    {
        return Err(ConfigError::at(
            &order.source,
            "plugins.filters.order",
            format!(
                "the enabled filter `{missing}` is missing; name every enabled filter once, in the order they run"
            ),
        ));
    }
    Ok(())
}

/// A `settings` output bound may only lower the kernel bound.
fn check_output_bounds(config: &Config) -> Result<(), ConfigError> {
    for (id, bound) in &config.output_bounds {
        let kernel = config.kernel_output_bound(id);
        if bound.value > kernel {
            return Err(ConfigError::at(
                &bound.source,
                format!("settings.output-bounds.{id}"),
                format!(
                    "an output bound may only lower the kernel bound of {kernel} bytes, and this file sets {}; only an operator `grants.output-bounds` entry raises it",
                    bound.value
                ),
            ));
        }
    }
    Ok(())
}

/// The default shell command timeout may not exceed the maximum shell command timeout.
fn check_shell_timeouts(config: &Config) -> Result<(), ConfigError> {
    let cmd = &config.shell.command_timeout;
    let max = &config.shell.max_command_timeout;
    if cmd.value <= max.value {
        return Ok(());
    }
    let blame_max =
        matches!(cmd.source, Source::Defaults) || (max.source.is_repo() && !cmd.source.is_repo());
    if blame_max {
        Err(ConfigError::at(
            &max.source,
            "settings.shell.max-command-timeout",
            format!(
                "max-command-timeout ({}) is lower than command-timeout ({}) from the {}; lower both or raise max-command-timeout",
                max.value,
                cmd.value,
                cmd.source.layer()
            ),
        ))
    } else {
        Err(ConfigError::at(
            &cmd.source,
            "settings.shell.command-timeout",
            format!(
                "command-timeout ({}) exceeds max-command-timeout ({}) from the {}",
                cmd.value,
                max.value,
                max.source.layer()
            ),
        ))
    }
}

/// The words of the repo's secret-name rule, `SECRET_ENV_VAR_PATTERN` in `bytemark/common.py`.
pub(crate) const SECRET_NAME_WORDS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PAT",
    "CREDENTIAL",
    "CREDENTIALS",
    "AUTH",
];

/// The GitHub token variable names, in the order the GitHub reader prefers them.
pub const GITHUB_TOKEN_ENVS: &[&str] = &["GH_TOKEN", "GITHUB_TOKEN"];

/// The GitHub Actions runner token variable names, from the variables `bytemark/run_opencode.py`
/// strips.
pub const RUNNER_TOKEN_ENVS: &[&str] = &[
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
];

/// Every GitHub and runner token name withheld from sandbox grants and redacted from review
/// outputs. Derived from [`GITHUB_TOKEN_ENVS`] and [`RUNNER_TOKEN_ENVS`].
pub(crate) const TOKEN_NAMES: &[&str] = &[
    GITHUB_TOKEN_ENVS[0],
    GITHUB_TOKEN_ENVS[1],
    RUNNER_TOKEN_ENVS[0],
    RUNNER_TOKEN_ENVS[1],
    RUNNER_TOKEN_ENVS[2],
];

/// The repo's secret-name rule for a name that [`EnvName`] already limits to `A-Z`, `0-9` and
/// `_`: one `_`-separated part is a secret word, or the name ends in `_KEY` or `_KEY_ID`.
pub(crate) fn is_secret_name(name: &str) -> bool {
    name.split('_')
        .any(|part| SECRET_NAME_WORDS.contains(&part))
        || name.ends_with("_KEY")
        || name.ends_with("_KEY_ID")
}

/// The keys that the shell sandbox sets itself, after the granted variables, in
/// `sandbox::build_shell_env`. A grant of one would never reach the sandbox.
pub(crate) const SANDBOX_FIXED_ENV: &[&str] =
    &["PATH", "HOME", "TMPDIR", "USER", "GIT_CONFIG_NOSYSTEM"];

/// `grants.env-allowlist` may not name a credential binding, a GitHub or runner token, a name
/// that the secret-name rule matches, or a key that the sandbox sets itself. v1 has no override.
fn check_env_allowlist(config: &Config, credential_envs: &[EnvName]) -> Result<(), ConfigError> {
    const NO_SECRET: &str = "and no grant passes a secret into the shell sandbox";
    let allow = &config.env_allowlist;
    for (i, name) in allow.value.iter().enumerate() {
        let reason = if credential_envs.contains(name) {
            format!("is the `credential-env` of a provider in the operator layer, {NO_SECRET}")
        } else if TOKEN_NAMES.contains(&name.as_str()) {
            format!("is a GitHub or runner token, {NO_SECRET}")
        } else if is_secret_name(name.as_str()) {
            format!("matches the secret-name rule, {NO_SECRET}")
        } else if SANDBOX_FIXED_ENV.contains(&name.as_str()) {
            "is a key that the shell sandbox sets itself, so its value would never reach the sandbox"
                .to_string()
        } else {
            continue;
        };
        return Err(ConfigError::at(
            &allow.source,
            format!("grants.env-allowlist[{i}]"),
            format!("`{name}` {reason}; remove it from this list"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule must match the repo's: if `bytemark/common.py` changes its pattern, change
    /// `SECRET_NAME_WORDS` and `is_secret_name` with it, then this literal.
    #[test]
    fn the_secret_name_rule_matches_the_python_pattern() {
        let common = include_str!("../../../../../bytemark/common.py");
        let pattern = r#"SECRET_ENV_VAR_PATTERN = r"(?:^|_)(?:TOKEN|SECRET|PASSWORD|PASSWD|PAT|CREDENTIALS?|AUTH)(?:_|$)|_KEY(?:_ID)?$""#;
        assert!(
            common.contains(pattern),
            "bytemark/common.py changed SECRET_ENV_VAR_PATTERN"
        );
        for name in [
            "GITHUB_TOKEN",
            "TOKEN",
            "MY_SECRET_VALUE",
            "PAT",
            "DB_CREDENTIAL",
            "DB_CREDENTIALS",
            "AUTH_HEADER",
            "OPENCODE_API_KEY",
            "AWS_ACCESS_KEY_ID",
            "_KEY",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in [
            "RUST_LOG", "KEY", "KEYS", "MONKEY", "TOKENS", "PATH", "AUTHOR", "KEY_ID",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
        for name in TOKEN_NAMES {
            assert!(EnvName::try_from(name.to_string()).is_ok(), "{name}");
        }
    }

    /// The fixed keys must be the keys that the sandbox sets after the granted variables, even
    /// with a grant of each one and an empty host environment.
    #[test]
    fn the_fixed_sandbox_keys_match_the_sandbox_environment() {
        let grants: Vec<(String, String)> = SANDBOX_FIXED_ENV
            .iter()
            .map(|key| (key.to_string(), "granted".to_string()))
            .collect();
        let env =
            crate::sandbox::build_shell_env(&BTreeMap::<String, String>::new(), &[], &grants, &[]);
        let set: Vec<&str> = env.keys().map(String::as_str).collect();
        let mut fixed = SANDBOX_FIXED_ENV.to_vec();
        fixed.sort_unstable();
        assert_eq!(set, fixed);
        assert!(env.values().all(|value| value != "granted"), "{env:?}");
    }
}
