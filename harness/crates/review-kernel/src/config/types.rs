//! The shape of one `review.yaml`. Every layer's file has this shape, and the JSON Schema comes
//! from it. Each key but `version` is optional, so the merge can tell a key a file leaves unset.
//!
//! Every struct rejects an unknown key. Key names are stable API under `version: 1`: a new
//! optional key keeps the version, and a removed or renamed key, or a changed meaning, raises it.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

/// One `review.yaml`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
#[schemars(
    title = "review.yaml",
    description = "The ByteMark harness config for one layer."
)]
pub struct ReviewFile {
    /// The config version. This harness reads version 1.
    // Keep the range in step with `SUPPORTED_VERSIONS`.
    #[schemars(range(min = 1, max = 1))]
    pub version: u32,
    /// Which plugins are on, and the declarative plugins to load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins: Option<PluginsFile>,
    /// Limits for the run and for each tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<SettingsFile>,
    /// The model chains and the retry limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<ModelsFile>,
    /// Operator layer only: the provider origins and their credential bindings. The key needs a
    /// value: `null` or no value at all is an error, so a repo file cannot hide the key.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<ProviderEntry>")]
    pub providers: Option<Vec<ProviderEntry>>,
    /// Operator layer only: the grants that relax a kernel safety rule. The key needs a value:
    /// `null` or no value at all is an error.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "GrantsFile")]
    pub grants: Option<GrantsFile>,
    /// Operator layer only: where repo config comes from, `base` (the default) or `head`. The key
    /// needs a value: `null` or no value at all is an error.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "RepoConfigSource")]
    pub repo_config_source: Option<RepoConfigSource>,
}

/// The plugin sets for each plugin kind, and the declarative plugins to load.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct PluginsFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<PluginSets>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_packs: Option<PluginSets>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guards: Option<PluginSets>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<FilterSets>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sinks: Option<PluginSets>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observers: Option<PluginSets>,
    /// Declarative plugins, each named by a path. Config is data only, so no entry may name a
    /// process plugin, a dynamic library or a command. An ordered list: a later layer's list,
    /// even an empty one, replaces it, and inside the operator layer the operator file's list
    /// replaces the Action inputs' list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<Vec<LoadEntry>>,
}

impl PluginsFile {
    pub(crate) fn sets(&self, kind: PluginKind) -> Option<PluginSets> {
        match kind {
            PluginKind::Tools => self.tools.clone(),
            PluginKind::ContextPacks => self.context_packs.clone(),
            PluginKind::Guards => self.guards.clone(),
            PluginKind::Filters => self.filters.as_ref().map(FilterSets::sets),
            PluginKind::Sinks => self.sinks.clone(),
            PluginKind::Observers => self.observers.clone(),
        }
    }
}

/// The `enable`, `disable` and `require` sets of one plugin kind. Every layer adds to them, and a
/// disable from any layer wins over an enable. Inside the operator layer, the operator file's
/// `enable` or `require` list replaces the Action inputs' list, and the two `disable` lists add
/// up.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct PluginSets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable: Option<Vec<PluginId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable: Option<Vec<PluginId>>,
    /// Operator layer only. Nothing can disable a required plugin. The key needs a value: `null`
    /// or no value at all is an error, and `[]` is a value.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<PluginId>")]
    pub require: Option<Vec<PluginId>>,
}

/// The filter sets, and the order in which the filters run.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct FilterSets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable: Option<Vec<PluginId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable: Option<Vec<PluginId>>,
    /// Operator layer only. Nothing can disable a required plugin. The key needs a value: `null`
    /// or no value at all is an error, and `[]` is a value.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<PluginId>")]
    pub require: Option<Vec<PluginId>>,
    /// The execution order of the filters, first filter first. It names every enabled filter once
    /// and no other filter. A later layer's list replaces it, and inside the operator layer the
    /// operator file's list replaces the Action inputs' list. With no list, the filters run in
    /// the binary's registry order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<PluginId>>,
}

impl FilterSets {
    fn sets(&self) -> PluginSets {
        PluginSets {
            enable: self.enable.clone(),
            disable: self.disable.clone(),
            require: self.require.clone(),
        }
    }
}

/// Reads a key that the file names. `null`, or a key with no value at all, is an error, so a file
/// cannot name a key and still read as if it left the key out. An empty list is a value. A missing key stays `None` through
/// `#[serde(default)]`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    match Option::<T>::deserialize(deserializer)? {
        Some(value) => Ok(Some(value)),
        None => Err(de::Error::custom(
            "this key has no value; leave the key out or give it a value",
        )),
    }
}

/// A plugin kind that the `plugins` block turns on and off. Providers are not a kind here: the
/// run picks its provider from `providers` and the model chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PluginKind {
    Tools,
    ContextPacks,
    Guards,
    Filters,
    Sinks,
    Observers,
}

impl PluginKind {
    pub const ALL: [PluginKind; 6] = [
        PluginKind::Tools,
        PluginKind::ContextPacks,
        PluginKind::Guards,
        PluginKind::Filters,
        PluginKind::Sinks,
        PluginKind::Observers,
    ];

    /// One plugin of the kind, as messages name it.
    pub fn noun(self) -> &'static str {
        match self {
            PluginKind::Tools => "tool",
            PluginKind::ContextPacks => "context pack",
            PluginKind::Guards => "guard",
            PluginKind::Filters => "filter",
            PluginKind::Sinks => "sink",
            PluginKind::Observers => "observer",
        }
    }

    /// The kind's key under `plugins`.
    pub fn key(self) -> &'static str {
        match self {
            PluginKind::Tools => "tools",
            PluginKind::ContextPacks => "context-packs",
            PluginKind::Guards => "guards",
            PluginKind::Filters => "filters",
            PluginKind::Sinks => "sinks",
            PluginKind::Observers => "observers",
        }
    }
}

/// A declarative plugin, named by a path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum LoadEntry {
    /// A review profile.
    Profile(#[schemars(length(min = 1))] String),
    /// A skill.
    Skill(#[schemars(length(min = 1))] String),
    /// A rules file.
    Rules(#[schemars(length(min = 1))] String),
    /// Catalog rows.
    Catalog(#[schemars(length(min = 1))] String),
}

impl LoadEntry {
    const KINDS: &'static [&'static str] = &["profile", "skill", "rules", "catalog"];

    pub fn kind(&self) -> &'static str {
        match self {
            LoadEntry::Profile(_) => "profile",
            LoadEntry::Skill(_) => "skill",
            LoadEntry::Rules(_) => "rules",
            LoadEntry::Catalog(_) => "catalog",
        }
    }

    pub fn path(&self) -> &str {
        match self {
            LoadEntry::Profile(p)
            | LoadEntry::Skill(p)
            | LoadEntry::Rules(p)
            | LoadEntry::Catalog(p) => p,
        }
    }
}

/// Keys that would load code. Config is data only, so each is refused with its own message.
pub(crate) fn code_kind(key: &str) -> Option<&'static str> {
    match key {
        "process" => Some("names a process plugin"),
        "library" => Some("names a dynamic library"),
        "command" => Some("registers or runs a command"),
        _ => None,
    }
}

/// Why a load entry key is refused, or `None` for a declarative kind.
fn load_key_refusal(key: &str) -> Option<String> {
    if let Some(what) = code_kind(key) {
        return Some(format!(
            "`{key}` {what}; config is data only, so it can load only a profile, a skill, rules or catalog rows"
        ));
    }
    if LoadEntry::KINDS.contains(&key) {
        return None;
    }
    Some(format!(
        "unknown load kind `{key}`; expected one of {}",
        LoadEntry::KINDS.join(", ")
    ))
}

/// Fails as it reads a map value, so the error path ends in that value's key, such as
/// `plugins.load[0].command`.
struct Refuse(String);

impl<'de> de::DeserializeSeed<'de> for Refuse {
    type Value = std::convert::Infallible;

    fn deserialize<D: Deserializer<'de>>(self, _: D) -> Result<Self::Value, D::Error> {
        Err(de::Error::custom(self.0))
    }
}

impl<'de> Deserialize<'de> for LoadEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor;

        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = LoadEntry;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map with one key: profile, skill, rules or catalog")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<LoadEntry, A::Error> {
                let Some(key) = map.next_key::<String>()? else {
                    return Err(de::Error::custom(
                        "a load entry needs one key: profile, skill, rules or catalog",
                    ));
                };
                if let Some(refusal) = load_key_refusal(&key) {
                    match map.next_value_seed(Refuse(refusal))? {}
                }
                let path: String = map.next_value()?;
                let entry = match key.as_str() {
                    "profile" => LoadEntry::Profile(path),
                    "skill" => LoadEntry::Skill(path),
                    "rules" => LoadEntry::Rules(path),
                    _ => LoadEntry::Catalog(path),
                };
                if entry.path().is_empty() {
                    return Err(de::Error::custom("the path is empty"));
                }
                // A second key is refused too, and a code key with its own message, so the
                // error names the key to remove.
                if let Some(second) = map.next_key::<String>()? {
                    let refusal = match code_kind(&second) {
                        Some(_) => load_key_refusal(&second).unwrap_or_default(),
                        None => "a load entry has exactly one key; give each plugin its own entry"
                            .to_string(),
                    };
                    match map.next_value_seed(Refuse(refusal))? {}
                }
                Ok(entry)
            }
        }

        deserializer.deserialize_map(EntryVisitor)
    }
}

/// Limits for the run and for each tool, and the opt-in `refuter` pass.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct SettingsFile {
    /// The run budget. The repo layer may only lower it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetFile>,
    /// Per-command time limits for the built-in `shell` tool. The repo layer may only lower them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<ShellFile>,
    /// The output bound of each tool, in bytes, keyed by plugin id. It may only lower the
    /// kernel's bound, and the repo layer may only lower it further.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_bounds: Option<BTreeMap<PluginId, u64>>,
    /// Operator layer only: `true` runs the `refuter` pass after the passes of every review
    /// profile. It removes each finding that it does not uphold. Default `false`. The key needs a
    /// value: `null` or no value at all is an error.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub refuter: Option<bool>,
    /// The level and the file cap of the opt-in `telemetry-log` trace. The repo layer may only
    /// lower them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_log: Option<TelemetryLogFile>,
    /// The limit of the opt-in `spin-loop` guard. The repo layer may only lower it. Setting it does
    /// not turn the guard on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spin_loop: Option<SpinLoopFile>,
}

/// The limit of the opt-in `spin-loop` guard.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct SpinLoopFile {
    /// How many calls with the same tool name and the same argument text the guard allows in one
    /// model pass. It refuses the next one. Default `3`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = u32::MAX))]
    pub max_identical_calls: Option<u32>,
}

/// The trace that the opt-in `telemetry-log` observer writes.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct TelemetryLogFile {
    /// How much of each run event the trace keeps. Default `full`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<TraceLevel>,
    /// The most bytes the trace file holds. Default 20971520 (20 MiB), at least 65536.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 65536))]
    pub max_file_bytes: Option<u64>,
}

/// How much of each run event the trace keeps. `summary` is the lower level.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize, JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum TraceLevel {
    /// Every event without its text fields: no tool arguments or results and no finding text.
    Summary,
    /// Every event with its text fields, after redaction and the text bound.
    Full,
}

impl TraceLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            TraceLevel::Summary => "summary",
            TraceLevel::Full => "full",
        }
    }
}

impl fmt::Display for TraceLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The run budget, which the `budget` Guard enforces.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct BudgetFile {
    /// The time for the whole run, over every model, attempt and wait. Default `30m`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_time: Option<Duration>,
    /// The maximum number of provider turns in one model pass. Default `30`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub max_turns: Option<u32>,
    /// The most tool-output bytes one model pass collects. Default `262144` (256 KiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub max_tool_output_bytes_per_pass: Option<u64>,
}

/// Per-command time limits for the built-in `shell` tool.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ShellFile {
    /// Default time limit for one shell command. Default `120s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_timeout: Option<Duration>,
    /// Maximum time limit a shell command may request. Default `600s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_command_timeout: Option<Duration>,
}

/// The model chains and the retry limits.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ModelsFile {
    /// One model chain per tier, first model first. A later layer replaces a tier's whole chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chains: Option<BTreeMap<Tier, Chain>>,
    /// The resend limits. The repo layer may only lower them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryFile>,
}

/// One model chain: the models to try in order.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct Chain(#[schemars(length(min = 1))] pub Vec<ModelId>);

/// The resend limits from the #45 decision.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RetryFile {
    /// Resends of one request after a `transient` failure. Default 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resends_per_request: Option<u32>,
    /// Resends in the whole run, over every model. Default 6.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resends_per_run: Option<u32>,
    /// The first backoff ceiling. Default `1s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_start: Option<Duration>,
    /// The largest backoff ceiling. Default `20s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_max: Option<Duration>,
    /// The longest `retry-after` the run waits for. Default `60s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_max: Option<Duration>,
}

/// One provider origin and its credential binding.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ProviderEntry {
    pub id: PluginId,
    /// An `https://` origin with no user name, password, query or fragment.
    pub origin: Origin,
    /// The environment variable that holds the credential. Config never holds the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_env: Option<EnvName>,
}

/// The grants from the #13 amendment: environment allowlist extensions and output bounds.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct GrantsFile {
    /// Environment variables added to the allowlist. The key needs a value: `null` or no value
    /// at all is an error. `[]` replaces an earlier list.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<EnvName>")]
    pub env_allowlist: Option<Vec<EnvName>>,
    /// The kernel output bound of each tool, in bytes. A bound above the default logs a warning.
    /// The key needs a value: `null` or no value at all is an error.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "BTreeMap<PluginId, u64>")]
    pub output_bounds: Option<BTreeMap<PluginId, u64>>,
}

/// Where repo config comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RepoConfigSource {
    /// The pull request's base commit.
    Base,
    /// The pull request head, only for trusted authors on same-repo pull requests.
    Head,
}

impl RepoConfigSource {
    pub fn as_str(self) -> &'static str {
        match self {
            RepoConfigSource::Base => "base",
            RepoConfigSource::Head => "head",
        }
    }
}

/// Defines a string newtype that a pattern checks on load and in the schema. The error never
/// repeats the value, which may be a secret pasted into the wrong key.
macro_rules! checked_string {
    ($(#[$doc:meta])* $name:ident, $pattern:literal, $what:literal, $check:expr) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                let check: fn(&str) -> bool = $check;
                if check(&value) {
                    Ok($name(value))
                } else {
                    Err(concat!("expected ", $what))
                }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                $name::try_from(value).map_err(de::Error::custom)
            }
        }

        impl JsonSchema for $name {
            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!({
                    "type": "string",
                    "pattern": $pattern,
                    "description": concat!("Expected ", $what, ".")
                })
            }
        }
    };
}

fn is_slug(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

checked_string!(
    /// A plugin id, such as `shell` or `json-file`. Plugin ids are stable API.
    PluginId,
    "^[a-z][a-z0-9-]*$",
    "a plugin id: lowercase letters, digits and `-`, starting with a letter",
    is_slug
);

checked_string!(
    /// A model tier, such as `default`, `critical` or `light`.
    Tier,
    "^[a-z][a-z0-9-]*$",
    "a tier name: lowercase letters, digits and `-`, starting with a letter",
    is_slug
);

checked_string!(
    /// A model id as the catalog names it, such as `opencode/some-model` or `anthropic/claude-sonnet-5-5#high`.
    ModelId,
    "^[A-Za-z0-9][A-Za-z0-9._:/#-]*$",
    "a model id: letters, digits and `.`, `_`, `:`, `/`, `#` or `-`, starting with a letter or digit",
    |v| {
        let mut chars = v.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && chars.all(|c| c.is_ascii_alphanumeric() || "._:/#-".contains(c))
    }
);

checked_string!(
    /// An environment variable name, such as `OPENCODE_API_KEY`.
    EnvName,
    "^[A-Z_][A-Z0-9_]*$",
    "an environment variable name: uppercase letters, digits and `_`, not starting with a digit",
    |v| {
        let mut chars = v.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
            && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    }
);

checked_string!(
    /// A provider origin: `https://` and a host, with an optional port and path.
    Origin,
    "^https://[A-Za-z0-9.-]+(:0*(0|[1-9][0-9]{0,3}|[1-5][0-9]{4}|6[0-4][0-9]{3}|65[0-4][0-9]{2}|655[0-2][0-9]|6553[0-5]))?(/[A-Za-z0-9._~/-]*)?$",
    "an `https://` origin with no user name, password, query or fragment",
    |v| {
        let Some(rest) = v.strip_prefix("https://") else {
            return false;
        };
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
            && port.is_none_or(|p| {
                !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) && p.parse::<u16>().is_ok()
            })
            && path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._~/-".contains(c))
    }
);

/// A length of time written as a whole number and a unit: `ms`, `s`, `m` or `h`, such as `30m`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Duration {
    millis: u64,
}

impl Duration {
    pub const fn from_millis(millis: u64) -> Self {
        Duration { millis }
    }

    pub const fn from_secs(secs: u64) -> Self {
        Duration {
            millis: secs * 1000,
        }
    }

    pub fn as_std(self) -> std::time::Duration {
        std::time::Duration::from_millis(self.millis)
    }

    fn parse(text: &str) -> Option<Self> {
        let split = text.find(|c: char| !c.is_ascii_digit())?;
        let (number, unit) = text.split_at(split);
        if number.is_empty() || (number.len() > 1 && number.starts_with('0')) {
            return None;
        }
        let number: u64 = number.parse().ok()?;
        let scale = match unit {
            "ms" => 1,
            "s" => 1000,
            "m" => 60_000,
            "h" => 3_600_000,
            _ => return None,
        };
        number.checked_mul(scale).map(Duration::from_millis)
    }
}

impl fmt::Display for Duration {
    /// The largest unit that divides the value, such as `30m` or `1500ms`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = self.millis;
        for (scale, unit) in [(3_600_000, "h"), (60_000, "m"), (1000, "s")] {
            if m != 0 && m.is_multiple_of(scale) {
                return write!(f, "{}{unit}", m / scale);
            }
        }
        if m == 0 {
            f.write_str("0s")
        } else {
            write!(f, "{m}ms")
        }
    }
}

impl Serialize for Duration {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Duration {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Duration::parse(&text).ok_or_else(|| {
            de::Error::custom(
                "expected a whole number and a unit, `ms`, `s`, `m` or `h`, such as `30m`",
            )
        })
    }
}

impl JsonSchema for Duration {
    fn schema_name() -> Cow<'static, str> {
        "Duration".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^(0|[1-9][0-9]*)(ms|s|m|h)$",
            "description": "A whole number and a unit, `ms`, `s`, `m` or `h`, such as `30m`."
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_parse_and_print() {
        for (text, millis, printed) in [
            ("30m", 1_800_000, "30m"),
            ("1s", 1000, "1s"),
            ("1500ms", 1500, "1500ms"),
            ("2h", 7_200_000, "2h"),
            ("0s", 0, "0s"),
            ("120s", 120_000, "2m"),
        ] {
            let d = Duration::parse(text).unwrap();
            assert_eq!(d, Duration::from_millis(millis), "{text}");
            assert_eq!(d.to_string(), printed);
        }
        for bad in ["", "30", "m", "1.5s", "-1s", "01s", "1d", "1 s"] {
            assert_eq!(Duration::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn origins_refuse_credentials_queries_and_plain_http() {
        for good in [
            "https://opencode.ai",
            "https://opencode.ai/inference",
            "https://host:0",
            "https://host:01",
            "https://host:08443",
            "https://host:8443/v1",
            "https://host:65535",
            "https://host:00065535",
            "https://host:65535/v1",
        ] {
            assert!(Origin::try_from(good.to_string()).is_ok(), "{good}");
        }
        for bad in [
            "http://opencode.ai",
            "https://user:secret@host",
            "https://host/?key=secret",
            "https://host/#frag",
            "https://",
            "https://host:",
            "https://host:65536",
            "https://host:065536",
            "https://host:99999",
            "https://host:+80",
        ] {
            assert!(Origin::try_from(bad.to_string()).is_err(), "{bad}");
        }
    }

    #[test]
    fn model_ids_allow_effort_suffixes() {
        for good in [
            "opencode/glm-5.3",
            "anthropic/claude-sonnet-5-5#high",
            "openai/gpt-5:2026#medium",
        ] {
            assert!(ModelId::try_from(good.to_string()).is_ok(), "{good}");
        }
        for bad in ["", "#high", "bad model", "a?b"] {
            assert!(ModelId::try_from(bad.to_string()).is_err(), "{bad}");
        }
    }
}
