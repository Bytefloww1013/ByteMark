//! Merges the layers into one [`Config`] and keeps the source of every value.
//!
//! - Maps merge key by key. A later layer replaces a scalar or an ordered list.
//! - `enable`, `disable` and `require` are sets that every layer adds to. A disable wins over any
//!   enable, and a disable of a required plugin is an error.
//! - The operator layer may raise or lower a retry or budget limit; the repo layer may only lower
//!   one. A `settings` output bound may only lower the kernel bound.
//! - `providers`, `grants`, `require` and `repo-config-source` are errors in repo config.

use std::collections::BTreeMap;
use std::fmt::Display;

use super::types::{
    BudgetFile, Duration, EnvName, GrantsFile, LoadEntry, ModelId, ModelsFile, PluginId,
    PluginKind, ProviderEntry, RepoConfigSource, RetryFile, ReviewFile, SettingsFile, Tier,
};
use super::{ConfigError, DEFAULT_OUTPUT_BOUND, Source};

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

/// The merged config.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub version: Sourced<u32>,
    pub plugins: BTreeMap<PluginKind, KindSets>,
    pub load: Vec<Sourced<LoadEntry>>,
    pub run_time: Sourced<Duration>,
    pub output_bounds: BTreeMap<PluginId, Sourced<u64>>,
    pub chains: BTreeMap<Tier, Sourced<Vec<ModelId>>>,
    pub retry: Retry,
    pub providers: Sourced<Vec<ProviderEntry>>,
    pub env_allowlist: Sourced<Vec<EnvName>>,
    pub granted_output_bounds: BTreeMap<PluginId, Sourced<u64>>,
    pub repo_config_source: Sourced<RepoConfigSource>,
}

/// The plugins that the built-in defaults turn on: every v1 plugin of a kind that the `plugins`
/// block controls, from the spec's "Every v1 plugin" table. An id with no plugin in the registry
/// yet does nothing.
const DEFAULT_ENABLED: &[(PluginKind, &[&str])] = &[
    (
        PluginKind::Tools,
        &[
            "read",
            "grep",
            "find",
            "diff",
            "git-log",
            "git-blame",
            "github-pr",
            "jq",
            "shell",
        ],
    ),
    (PluginKind::ContextPacks, &["pr-context"]),
    (PluginKind::Guards, &["budget"]),
    (PluginKind::Filters, &["schema", "in-diff"]),
    (PluginKind::Sinks, &["json-file"]),
    (PluginKind::Observers, &["usage-log"]),
];

/// The plugins that the built-in defaults require. Nothing can disable them.
pub(crate) const DEFAULT_REQUIRED: &[(PluginKind, &str)] = &[
    (PluginKind::Guards, "budget"),
    (PluginKind::Filters, "schema"),
];

fn id(text: &str) -> PluginId {
    PluginId::try_from(text.to_string()).expect("a built-in plugin id is valid")
}

impl Default for Config {
    /// The built-in defaults, with the #45 numbers.
    fn default() -> Self {
        let mut plugins: BTreeMap<PluginKind, KindSets> = PluginKind::ALL
            .iter()
            .map(|&k| (k, KindSets::default()))
            .collect();
        for (kind, ids) in DEFAULT_ENABLED {
            let sets = plugins.get_mut(kind).expect("every kind has sets");
            for name in *ids {
                sets.enable.insert(id(name), Source::Defaults);
            }
        }
        for (kind, name) in DEFAULT_REQUIRED {
            let sets = plugins.get_mut(kind).expect("every kind has sets");
            sets.require.insert(id(name), Source::Defaults);
        }
        Config {
            version: Sourced::default(1),
            plugins,
            load: Vec::new(),
            run_time: Sourced::default(Duration::from_secs(30 * 60)),
            output_bounds: BTreeMap::new(),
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

    /// One warning for each active grant that raises a kernel bound.
    pub fn warnings(&self) -> Vec<String> {
        self.granted_output_bounds
            .iter()
            .filter(|(_, g)| g.value > DEFAULT_OUTPUT_BOUND)
            .map(|(id, g)| {
                format!(
                    "grants.output-bounds.{id} raises the output bound of `{id}` from {DEFAULT_OUTPUT_BOUND} to {} bytes, set by {}",
                    g.value, g.source
                )
            })
            .collect()
    }
}

/// Merges the files over the built-in defaults, in the order given.
pub(crate) fn merge(files: Vec<(Source, ReviewFile)>) -> Result<Config, ConfigError> {
    let mut config = Config::default();
    for (source, file) in files {
        apply(&mut config, file, &source)?;
    }
    check_required(&config)?;
    check_output_bounds(&config)?;
    Ok(config)
}

fn apply(config: &mut Config, file: ReviewFile, source: &Source) -> Result<(), ConfigError> {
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
            for (list, into) in [
                (&sets.enable, &mut merged.enable),
                (&sets.disable, &mut merged.disable),
                (&sets.require, &mut merged.require),
            ] {
                for id in list.iter().flatten() {
                    into.entry(id.clone()).or_insert_with(|| source.clone());
                }
            }
        }
        // Each layer adds its own declarations; a path resolves against that layer's root.
        for entry in plugins.load.into_iter().flatten() {
            config.load.push(Sourced::new(entry, source));
        }
    }
    if let Some(SettingsFile {
        budget,
        output_bounds,
    }) = file.settings
    {
        if let Some(BudgetFile { run_time }) = budget {
            set_limit(
                &mut config.run_time,
                run_time,
                source,
                "settings.budget.run-time",
            )?;
        }
        for (id, bound) in output_bounds.into_iter().flatten() {
            let path = format!("settings.output-bounds.{id}");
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

/// The keys that only the operator layer may set.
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
    if let Some(plugins) = &file.plugins {
        for kind in PluginKind::ALL {
            if plugins.sets(kind).is_some_and(|s| s.require.is_some()) {
                return Err(operator_only(&format!("plugins.{}.require", kind.key())));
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
