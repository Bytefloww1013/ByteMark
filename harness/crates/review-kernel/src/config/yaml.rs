//! Reads YAML with `serde-saphyr`. This is the only module that names the crate (#44).
//!
//! The settings: strict booleans, an error on any duplicate key, no source snippets in errors
//! and a tight parse budget. The loader also caps the file size before it parses.

use std::io::Read;

use plugin_api::{CatalogRow, ModelLimits, WireFormat};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_saphyr::options::DuplicateKeyPolicy;

use super::types::code_kind;
use super::{
    ConfigError, ConfigErrorKind, EnvName, MAX_DECLARATIVE_BYTES, MAX_FILE_BYTES, ModelId, Origin,
    ReviewFile, SUPPORTED_VERSIONS, Source,
};

/// The most parser events in one file. About ten times the full example config.
pub const BUDGET_MAX_EVENTS: usize = 2000;
/// The most nodes (maps, lists and scalars) in one file. About ten times the full example config.
pub const BUDGET_MAX_NODES: usize = 1500;
/// The deepest nesting in one file. The schema nests 5 levels.
pub const BUDGET_MAX_DEPTH: usize = 16;
/// The most aliases in one file. The example config has none; a few keep YAML anchors usable.
pub const BUDGET_MAX_ALIASES: usize = 64;

fn options() -> serde_saphyr::Options {
    options_with_limit(MAX_FILE_BYTES)
}

fn declarative_options() -> serde_saphyr::Options {
    options_with_limit(MAX_DECLARATIVE_BYTES)
}

fn options_with_limit(limit: u64) -> serde_saphyr::Options {
    let limit = limit as usize;
    let mut budget = serde_saphyr::Budget::default();
    budget.max_reader_input_bytes = Some(limit);
    budget.max_events = BUDGET_MAX_EVENTS;
    budget.max_nodes = BUDGET_MAX_NODES;
    budget.max_depth = BUDGET_MAX_DEPTH;
    budget.max_aliases = BUDGET_MAX_ALIASES;
    budget.max_anchors = BUDGET_MAX_ALIASES;
    budget.max_documents = 1;
    budget.max_total_scalar_bytes = limit;
    budget.max_merge_keys = 0;
    budget.max_recorded_anchor_events = BUDGET_MAX_EVENTS;
    budget.max_recorded_anchor_bytes = limit;

    let mut options = serde_saphyr::Options::default();
    options.budget = Some(budget);
    options.strict_booleans = true;
    options.duplicate_keys = DuplicateKeyPolicy::Error;
    // A snippet would copy file text, which may hold a secret, into the log.
    options.with_snippet = false;
    options.alias_limits.max_total_replayed_events = BUDGET_MAX_EVENTS;
    options
}

/// A parse failure, before the loader adds the file and the layer.
pub(crate) struct ParseError {
    pub path: String,
    pub location: Option<(u64, u64)>,
    pub message: String,
}

impl ParseError {
    pub(crate) fn into_config_error(self, source: &Source) -> ConfigError {
        ConfigError {
            kind: ConfigErrorKind::Other,
            source: source.clone(),
            path: Some(self.path),
            location: self.location,
            message: self.message,
        }
    }
}

/// Parses `text` into `T` and records the key path of any error. Generic, so the contract tests
/// can use probe types that the schema lacks.
pub(crate) fn parse<T: DeserializeOwned>(text: &str) -> Result<T, ParseError> {
    parse_with_options(text, options())
}

/// Parses declarative text, such as a Markdown profile's front matter, under the 128 KiB
/// declarative budget instead of the 16 KiB review-file budget.
pub(crate) fn parse_declarative<T: DeserializeOwned>(text: &str) -> Result<T, ParseError> {
    parse_with_options(text, declarative_options())
}

fn parse_with_options<T: DeserializeOwned>(
    text: &str,
    options: serde_saphyr::Options,
) -> Result<T, ParseError> {
    let mut track = serde_path_to_error::Track::new();
    let result = serde_saphyr::with_deserializer_from_str_with_options(text, options, |de| {
        T::deserialize(serde_path_to_error::Deserializer::new(de, &mut track))
    });
    result.map_err(|error| ParseError {
        path: error_path(&track.path(), &error),
        location: error
            .location()
            .filter(|l| l.line() > 0)
            .map(|l| (l.line(), l.column())),
        message: safe_message(&error.without_snippet().to_string()),
    })
}

/// The key path of a parse error. An empty path prints as the top level, and a trailing
/// `Segment::Unknown` stands for a map key the tracker had not captured yet. A duplicate key
/// replaces that trailing unknown segment (or empty root) with its own name, so repeated
/// adjacent names such as `models.chains.chains` keep every level.
fn error_path(tracked: &serde_path_to_error::Path, error: &serde_saphyr::Error) -> String {
    let mut segments: Vec<&serde_path_to_error::Segment> = tracked.iter().collect();
    let unknown_key = matches!(segments.last(), Some(serde_path_to_error::Segment::Unknown));
    if unknown_key {
        segments.pop();
    }
    let parent = format_segments(&segments);
    match error.without_snippet() {
        serde_saphyr::Error::DuplicateMappingKey { key: Some(key), .. }
            if unknown_key || parent.is_empty() =>
        {
            if parent.is_empty() {
                key.clone()
            } else {
                format!("{parent}.{key}")
            }
        }
        _ => parent,
    }
}

fn format_segments(segments: &[&serde_path_to_error::Segment]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for segment in segments {
        if !out.is_empty() && !matches!(segment, serde_path_to_error::Segment::Seq { .. }) {
            out.push('.');
        }
        let _ = write!(out, "{segment}");
    }
    out
}

/// Drops any scalar that a serde message quotes, such as `invalid type: string "..."`, so an
/// error never copies a value into the log. Key names stay: they are what the reader must fix.
fn safe_message(message: &str) -> String {
    // serde-saphyr appends its own ` at line L, column C`; the loader prints the place itself.
    let message = match message.rfind(" at line ") {
        Some(at) if message[at..].contains(", column ") => &message[..at],
        _ => message,
    };
    if message.contains("budget breached: Documents") {
        return "the file holds more than one YAML document; keep one".into();
    }
    if let Some(breach) = message.strip_prefix("budget breached: ") {
        return format!("the file is over the loader's parse budget ({breach})");
    }
    let message = message
        .strip_suffix(", set DuplicateKeyPolicy in Options if acceptable")
        .unwrap_or(message);
    // serde quotes an unknown enum value in backticks, as it does a key; hide the value only.
    let unknown_value;
    let message = match message.find("unknown variant `") {
        Some(start) => {
            let after = start + "unknown variant `".len();
            let end = message[after..]
                .find('`')
                .map_or(message.len(), |e| after + e + 1);
            unknown_value = format!("{}unknown value{}", &message[..start], &message[end..]);
            unknown_value.as_str()
        }
        None => message,
    };
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(start) = rest.find(['"', '\'']) {
        let quote = rest[start..].chars().next().unwrap();
        out.push_str(&rest[..start]);
        match rest[start + 1..].find(quote) {
            Some(len) => {
                out.push_str("(value hidden)");
                rest = &rest[start + 1 + len + 1..];
            }
            None => {
                out.push_str("(value hidden)");
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// The result of reading an operator layer file.
pub(crate) enum OperatorRead {
    Ok(String),
    /// Reading or UTF-8 decoding failed. `prefix` holds the bounded valid UTF-8 prefix with any
    /// trailing incomplete env-name token trimmed, so complete bindings can still be recovered.
    /// `incomplete` is true whenever the file may hold further unread bindings.
    Failed {
        prefix: String,
        incomplete: bool,
        error: ConfigError,
    },
}

/// Reads one operator file as text, after the size cap. On an oversized file, invalid UTF-8, or
/// an unreadable file, returns any bounded valid UTF-8 prefix for credential recovery and marks
/// discovery incomplete with a safe source identifier.
pub(crate) fn read_operator_text(source: &Source) -> OperatorRead {
    let path = source.file().expect("a file source has a path");
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) => {
            let no_file = matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::IsADirectory
            );
            let error_source = if no_file {
                source.clone()
            } else {
                source.redacted_path()
            };
            return OperatorRead::Failed {
                prefix: String::new(),
                incomplete: !no_file,
                error: ConfigError::file(
                    &error_source,
                    format!("cannot open the file: {}", io_reason(&e)),
                ),
            };
        }
    };
    let mut bytes = Vec::new();
    if let Err(e) = file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes) {
        let cap = bytes.len().min(MAX_FILE_BYTES as usize);
        return OperatorRead::Failed {
            prefix: complete_utf8_prefix(&bytes[..cap]),
            incomplete: true,
            error: ConfigError::file(
                &source.redacted_path(),
                format!("cannot read the file: {}", io_reason(&e)),
            ),
        };
    }
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return OperatorRead::Failed {
            prefix: complete_utf8_prefix(&bytes[..MAX_FILE_BYTES as usize]),
            incomplete: true,
            error: ConfigError::file(
                &source.redacted_path(),
                format!("the file is larger than the {MAX_FILE_BYTES}-byte cap"),
            ),
        };
    }
    match String::from_utf8(bytes) {
        Ok(text) => OperatorRead::Ok(text),
        Err(e) => {
            let valid_up_to = e.utf8_error().valid_up_to();
            let bytes = e.into_bytes();
            OperatorRead::Failed {
                prefix: complete_utf8_prefix(&bytes[..valid_up_to]),
                incomplete: true,
                error: ConfigError::file(&source.redacted_path(), "the file is not valid UTF-8"),
            }
        }
    }
}

/// Extracts the valid UTF-8 prefix of `bytes` and trims any trailing env-name characters at the
/// cut point so a truncated identifier (such as `HOME_TOKEN` cut to `HOME`) is not bound.
fn complete_utf8_prefix(bytes: &[u8]) -> String {
    let valid = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or(""),
    };
    valid
        .trim_end_matches(|c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        .to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct CatalogFile {
    models: Vec<CatalogFileRow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct CatalogFileRow {
    model: ModelId,
    wire_format: WireFormat,
    origin: Origin,
    #[serde(default)]
    credential_env: Option<EnvName>,
    #[serde(default)]
    quota_codes: Vec<String>,
    #[serde(default)]
    limits: ModelLimits,
}

/// Reads and parses a declarative operator catalog file (YAML or JSON) under the loader's size cap
/// and strict YAML settings.
pub(crate) fn parse_catalog_file(source: &Source) -> Result<Vec<CatalogRow>, ConfigError> {
    let text = match read_operator_text(source) {
        OperatorRead::Ok(text) => text,
        OperatorRead::Failed { error, .. } => return Err(error),
    };
    let parsed: CatalogFile = parse(&text).map_err(|e| e.into_config_error(source))?;
    Ok(parsed
        .models
        .into_iter()
        .map(|raw| {
            let mut row = CatalogRow::new(raw.model.as_str(), raw.wire_format, raw.origin.as_str())
                .with_quota_codes(raw.quota_codes)
                .with_limits(raw.limits);
            if let Some(env) = raw.credential_env {
                row = row.with_credential_env(env.as_str());
            }
            row
        })
        .collect())
}

/// Recover credential names and keyless provider origins from an operator file that failed strict
/// parsing. Record each binding as it is read so a later syntax error cannot discard earlier
/// bindings. Returns the bindings found, any `https://` origins whose provider entry omitted
/// `credential-env`, and whether the scan reached the end of the file without a YAML error.
pub(crate) fn scan_provider_bindings(text: &str) -> (Vec<EnvName>, Vec<String>, bool) {
    let mut options = options();
    options.duplicate_keys = DuplicateKeyPolicy::PassThrough;
    let mut names = Vec::new();
    let mut origins = Vec::new();
    // The strict parse supplies the diagnostic. This pass only protects its text.
    let complete = serde_saphyr::with_deserializer_from_str_with_options(text, options, |de| {
        de.deserialize_any(Bindings::Root {
            text,
            names: &mut names,
            origins: &mut origins,
        })
    })
    .is_ok();
    (names, origins, complete)
}

/// Recover credential names from an operator file that failed strict parsing.
#[cfg(test)]
pub(crate) fn credential_envs(text: &str) -> (Vec<EnvName>, bool) {
    let (names, _, complete) = scan_provider_bindings(text);
    (names, complete)
}

/// Lists every `plugins.load[].catalog` path of an operator file that failed its strict parse.
///
/// Duplicate keys pass through, so every repeated `plugins`, `load` or `catalog` key adds its
/// paths. Each key and each path is read as a `String`, the way `LoadEntry` reads them, so a key
/// that the strict parser decodes to `catalog` (such as `!!binary Y2F0YWxvZw==`) counts here too.
/// Returns `None` when the scan cannot read the whole file, or finds a shape along
/// `plugins.load[]` other than the map, list or null it expects. The caller then treats the file's
/// catalog list as unknown.
pub(crate) fn scan_catalog_paths(text: &str) -> Option<Vec<String>> {
    let mut options = options();
    options.duplicate_keys = DuplicateKeyPolicy::PassThrough;
    let mut paths = Vec::new();
    serde_saphyr::with_deserializer_from_str_with_options(text, options, |de| {
        de.deserialize_any(Catalogs {
            level: CatalogLevel::Root,
            paths: &mut paths,
        })
    })
    .ok()?;
    Some(paths)
}

/// Where the catalog scan stands on the way to `plugins.load[].catalog`.
#[derive(Clone, Copy)]
enum CatalogLevel {
    /// The file: a map.
    Root,
    /// The `plugins` value: a map.
    Plugins,
    /// The `load` value: a list.
    Load,
    /// One `load` entry: a map.
    Entry,
}

struct Catalogs<'a> {
    level: CatalogLevel,
    paths: &'a mut Vec<String>,
}

impl<'de> serde::de::DeserializeSeed<'de> for Catalogs<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_any(self)
    }
}

// A null holds no catalog. Every other scalar falls through to serde's default, an error, so the
// scan stops and the caller treats the catalog list as unknown.
impl<'de> serde::de::Visitor<'de> for Catalogs<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self.level {
            CatalogLevel::Root | CatalogLevel::Plugins | CatalogLevel::Entry => "a map",
            CatalogLevel::Load => "a list",
        })
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_some<D: Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_any(self)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let CatalogLevel::Load = self.level else {
            return Err(serde::de::Error::invalid_type(
                serde::de::Unexpected::Seq,
                &self,
            ));
        };
        while seq
            .next_element_seed(Catalogs {
                level: CatalogLevel::Entry,
                paths: &mut *self.paths,
            })?
            .is_some()
        {}
        Ok(())
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        if let CatalogLevel::Load = self.level {
            return Err(serde::de::Error::invalid_type(
                serde::de::Unexpected::Map,
                &self,
            ));
        }
        while let Some(key) = map.next_key::<String>()? {
            let level = match (self.level, key.as_str()) {
                (CatalogLevel::Root, "plugins") => CatalogLevel::Plugins,
                (CatalogLevel::Plugins, "load") => CatalogLevel::Load,
                (CatalogLevel::Entry, "catalog") => {
                    let path: String = map.next_value()?;
                    // The strict parser refuses an empty path, so it never loads.
                    if !path.is_empty() {
                        self.paths.push(path);
                    }
                    continue;
                }
                _ => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                    continue;
                }
            };
            map.next_value_seed(Catalogs {
                level,
                paths: &mut *self.paths,
            })?;
        }
        Ok(())
    }
}

enum Bindings<'a> {
    Root {
        text: &'a str,
        names: &'a mut Vec<EnvName>,
        origins: &'a mut Vec<String>,
    },
    Providers {
        text: &'a str,
        names: &'a mut Vec<EnvName>,
        origins: &'a mut Vec<String>,
    },
    Provider {
        text: &'a str,
        names: &'a mut Vec<EnvName>,
        origins: &'a mut Vec<String>,
    },
}

impl<'de> serde::de::DeserializeSeed<'de> for Bindings<'_> {
    type Value = ();

    // Any shape is read: a value the scan does not expect is skipped, so a bad entry anywhere in
    // the file cannot stop the scan before a later binding.
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_any(self)
    }
}

/// Skips every scalar shape that the binding scan does not read.
macro_rules! skip_scalars {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(fn $method<E: serde::de::Error>(self, _: $ty) -> Result<Self::Value, E> {
            Ok(Default::default())
        })*
    };
}

impl<'de> serde::de::Visitor<'de> for Bindings<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the operator's providers list and credential bindings")
    }

    skip_scalars!(
        visit_bool(bool),
        visit_i64(i64),
        visit_u64(u64),
        visit_i128(i128),
        visit_u128(u128),
        visit_f64(f64),
        visit_str(&str),
        visit_bytes(&[u8])
    );

    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_some<D: Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_any(self)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        match self {
            Self::Providers {
                text,
                names,
                origins,
            } => {
                while seq
                    .next_element_seed(Bindings::Provider {
                        text,
                        names,
                        origins,
                    })?
                    .is_some()
                {}
            }
            _ => while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {},
        }
        Ok(())
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        let mut entry_origin: Option<String> = None;
        let mut saw_credential_env = false;
        while let Some(key) = map.next_key_seed(Text)? {
            match (&mut self, key.as_deref()) {
                (
                    Self::Root {
                        text,
                        names,
                        origins,
                    },
                    Some("providers"),
                ) => map.next_value_seed(Bindings::Providers {
                    text,
                    names,
                    origins,
                })?,
                (Self::Provider { text, names, .. }, Some("credential-env")) => {
                    let spanned = map.next_value::<serde_saphyr::Spanned<CredentialScalar>>()?;
                    if let Some(name) = resolve_credential_scalar(spanned, text) {
                        names.push(name);
                        saw_credential_env = true;
                    }
                }
                (Self::Provider { .. }, Some("origin")) => {
                    if let Some(origin) = map.next_value_seed(Text)?
                        && origin.starts_with("https://")
                    {
                        entry_origin = Some(origin);
                    }
                }
                _ => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        if let Self::Provider { origins, .. } = self
            && !saw_credential_env
            && let Some(origin) = entry_origin
        {
            origins.push(origin);
        }
        Ok(())
    }
}

/// Converts a scanned `credential-env` scalar into an [`EnvName`] with the strict parser's
/// string semantics. Unquoted YAML 1.2 booleans (`TRUE`, `FALSE`) arrive via `visit_bool` under
/// `deserialize_any`, so their exact source spelling is checked from `defined.span()`.
fn resolve_credential_scalar(
    spanned: serde_saphyr::Spanned<CredentialScalar>,
    text: &str,
) -> Option<EnvName> {
    match spanned.value {
        CredentialScalar::Str(raw) => EnvName::try_from(raw).ok(),
        CredentialScalar::Bool(value) => {
            let span = spanned.defined.span();
            let raw = match (span.byte_offset(), span.byte_len()) {
                (Some(offset), Some(len)) => {
                    let start = offset as usize;
                    let end = start.saturating_add(len as usize);
                    text.get(start..end).map(str::trim)
                }
                _ => Some(if value { "TRUE" } else { "FALSE" }),
            };
            raw.and_then(|s| EnvName::try_from(s.to_owned()).ok())
        }
        CredentialScalar::Other => None,
    }
}

/// A scanned `credential-env` value: a string, a YAML boolean (whose exact spelling may be
/// `TRUE` or `FALSE`), or any other shape, which is skipped.
#[derive(Default)]
enum CredentialScalar {
    Str(String),
    Bool(bool),
    #[default]
    Other,
}

impl<'de> Deserialize<'de> for CredentialScalar {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CredentialVisitor;

        impl<'de> serde::de::Visitor<'de> for CredentialVisitor {
            type Value = CredentialScalar;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any value")
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
                Ok(CredentialScalar::Str(text.to_owned()))
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(CredentialScalar::Bool(value))
            }

            skip_scalars!(
                visit_i64(i64),
                visit_u64(u64),
                visit_i128(i128),
                visit_u128(u128),
                visit_f64(f64),
                visit_bytes(&[u8])
            );

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(CredentialScalar::Other)
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(CredentialScalar::Other)
            }

            fn visit_some<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
                de.deserialize_any(self)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(CredentialScalar::Other)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(CredentialScalar::Other)
            }
        }

        deserializer.deserialize_any(CredentialVisitor)
    }
}

/// A string scalar, or `None` for a value of any other shape, which is skipped.
struct Text;

impl<'de> serde::de::DeserializeSeed<'de> for Text {
    type Value = Option<String>;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Text {
    type Value = Option<String>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("any value")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
        Ok(Some(text.to_owned()))
    }

    skip_scalars!(
        visit_bool(bool),
        visit_i64(i64),
        visit_u64(u64),
        visit_i128(i128),
        visit_u128(u128),
        visit_f64(f64),
        visit_bytes(&[u8])
    );

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(self)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map
            .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
            .is_some()
        {}
        Ok(None)
    }
}

/// The reason for an I/O error, without the OS message, which may quote a path or a value.
fn io_reason(error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => "it does not exist".into(),
        std::io::ErrorKind::PermissionDenied => "permission denied".into(),
        std::io::ErrorKind::IsADirectory => "it is a directory".into(),
        kind => kind.to_string(),
    }
}

fn supported_versions() -> String {
    SUPPORTED_VERSIONS
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Strict YAML options for declarative rules files: disables anchors, aliases, merge keys,
/// unsupported tags, duplicate keys, multi-document streams, and snippets.
fn rules_options() -> serde_saphyr::Options {
    let mut opts = options();
    if let Some(budget) = opts.budget.as_mut() {
        budget.max_aliases = 0;
        budget.max_anchors = 0;
        budget.max_merge_keys = 0;
        budget.max_recorded_anchor_events = 0;
        budget.max_recorded_anchor_bytes = 0;
    }
    opts.reject_unsupported_tags = true;
    opts.alias_limits.max_total_replayed_events = 0;
    opts
}

/// Parses a declarative rules YAML file into `T` under strict rules options, rejecting YAML tags,
/// anchors, aliases, merge keys, and executable keys (`command`, `process`, `library`) in any
/// spelling (plain, quoted, or escaped) before deserializing into `T`.
pub(crate) fn parse_rules_yaml<T: DeserializeOwned>(text: &str) -> Result<T, ParseError> {
    parse_rules_with_options::<RulesSafetyProbe>(text)?;
    parse_rules_with_options(text)
}

/// Probes `api` in a declarative rules YAML file after rejecting tags, anchors, aliases, merge
/// keys, and executable keys so an unsupported or missing `api` fails before unknown-field errors.
pub(crate) fn probe_rules_api(text: &str) -> Result<Option<u64>, ParseError> {
    parse_rules_with_options::<RulesSafetyProbe>(text)?;
    let probe: RulesApiProbe = parse_rules_with_options(text)?;
    Ok(probe.api)
}

fn parse_rules_with_options<T: DeserializeOwned>(text: &str) -> Result<T, ParseError> {
    let mut track = serde_path_to_error::Track::new();
    let result =
        serde_saphyr::with_deserializer_from_str_with_options(text, rules_options(), |de| {
            T::deserialize(serde_path_to_error::Deserializer::new(de, &mut track))
        });
    result.map_err(|error| ParseError {
        path: error_path(&track.path(), &error),
        location: error
            .location()
            .filter(|l| l.line() > 0)
            .map(|l| (l.line(), l.column())),
        message: safe_message(&error.without_snippet().to_string()),
    })
}

/// Recursive probe that rejects any explicit YAML tag (`!!str`, `!!binary`, `!custom`, etc.) on
/// any node and rejects executable keys (`command`, `process`, `library`) at any nesting depth
/// after YAML string decoding (catching quoted and escape-encoded spellings too).
struct RulesSafetyProbe;

impl<'de> Deserialize<'de> for RulesSafetyProbe {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tagged = serde_saphyr::Tagged::<RulesNode>::deserialize(deserializer)?;
        if tagged.1.is_some() {
            return Err(serde::de::Error::custom(
                "YAML tags are not allowed in rules files",
            ));
        }
        Ok(RulesSafetyProbe)
    }
}

#[derive(Default)]
struct RulesNode;

impl<'de> Deserialize<'de> for RulesNode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RulesNodeVisitor;

        impl<'de> serde::de::Visitor<'de> for RulesNodeVisitor {
            type Value = RulesNode;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a YAML data node without tags or executable keys")
            }

            skip_scalars!(
                visit_bool(bool),
                visit_i64(i64),
                visit_u64(u64),
                visit_i128(i128),
                visit_u128(u128),
                visit_f64(f64),
                visit_str(&str),
                visit_bytes(&[u8])
            );

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RulesNode)
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RulesNode)
            }

            fn visit_some<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
                let _ = RulesSafetyProbe::deserialize(de)?;
                Ok(RulesNode)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<RulesSafetyProbe>()?.is_some() {}
                Ok(RulesNode)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while let Some(tagged_key) = map.next_key::<serde_saphyr::Tagged<String>>()? {
                    if tagged_key.1.is_some() {
                        return Err(serde::de::Error::custom(
                            "YAML tags are not allowed in rules files",
                        ));
                    }
                    if let Some(what) = code_kind(&tagged_key.0) {
                        return Err(serde::de::Error::custom(format!(
                            "`{}` {what}; rules files are data only",
                            tagged_key.0
                        )));
                    }
                    let _ = map.next_value::<RulesSafetyProbe>()?;
                }
                Ok(RulesNode)
            }
        }

        deserializer.deserialize_any(RulesNodeVisitor)
    }
}

#[derive(Debug, Deserialize)]
struct RulesApiProbe {
    #[serde(default, deserialize_with = "rules_api_number")]
    api: Option<u64>,
}

fn rules_api_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    Option::<u64>::deserialize(deserializer).map_err(|_: D::Error| {
        serde::de::Error::custom(format!(
            "`api` must be a whole number; this harness reads declarative api {}",
            plugin_api::API_VERSION
        ))
    })
}

/// Checks `version` first, so a file from a newer harness gets a version error, not an unknown
/// key error. Then parses the whole file.
pub(crate) fn parse_review_file(text: &str, source: &Source) -> Result<ReviewFile, ConfigError> {
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(ConfigError::file(
            source,
            format!("the file is larger than the {MAX_FILE_BYTES}-byte cap"),
        ));
    }
    let supported = supported_versions();
    let probe: VersionProbe = parse(text).map_err(|e| e.into_config_error(source))?;
    match probe.version {
        None => {
            return Err(ConfigError::at(
                source,
                "version",
                format!("`version` is required; this harness reads version {supported}"),
            ));
        }
        Some(v) if !SUPPORTED_VERSIONS.iter().any(|&s| u64::from(s) == v) => {
            return Err(ConfigError::at(
                source,
                "version",
                format!("version {v} is not supported; this harness reads version {supported}"),
            ));
        }
        Some(_) => {}
    }
    parse(text).map_err(|e| e.into_config_error(source))
}

/// Reads only `version` and skips every other key.
#[derive(Debug, Deserialize)]
struct VersionProbe {
    #[serde(default, deserialize_with = "version_number")]
    version: Option<u64>,
}

fn version_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    Option::<u64>::deserialize(deserializer).map_err(|_: D::Error| {
        serde::de::Error::custom(format!(
            "`version` must be a whole number; this harness reads version {}",
            supported_versions()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = include_str!("../../tests/fixtures/full-operator.yaml");

    /// The #48 rule: the limits sit at about ten times the full example config.
    #[test]
    fn the_loader_limits_sit_at_about_ten_times_the_full_example() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let report = Rc::new(RefCell::new(None));
        let mut opts = options();
        let sink = report.clone();
        opts.budget_report_cb = Some(Rc::new(RefCell::new(
            move |r: serde_saphyr::budget::BudgetReport| *sink.borrow_mut() = Some(r),
        )));
        let parsed: Result<ReviewFile, _> = serde_saphyr::from_str_with_options(FULL, opts);
        parsed.expect("the full example parses");
        let report = report
            .borrow_mut()
            .take()
            .expect("the parser reports its budget");
        println!(
            "full example: {} bytes, {} events, {} nodes, depth {}",
            FULL.len(),
            report.events,
            report.nodes,
            report.max_depth
        );
        let about_ten_times = |limit: usize, used: usize| (8 * used..=12 * used).contains(&limit);
        assert!(
            about_ten_times(MAX_FILE_BYTES as usize, FULL.len()),
            "file cap {MAX_FILE_BYTES} for {} bytes",
            FULL.len()
        );
        assert!(
            about_ten_times(BUDGET_MAX_EVENTS, report.events),
            "events {BUDGET_MAX_EVENTS} for {}",
            report.events
        );
        assert!(
            about_ten_times(BUDGET_MAX_NODES, report.nodes),
            "nodes {BUDGET_MAX_NODES} for {}",
            report.nodes
        );
        assert!(
            BUDGET_MAX_DEPTH >= 2 * report.max_depth,
            "depth {BUDGET_MAX_DEPTH} for {}",
            report.max_depth
        );
    }

    fn parse_err<T: DeserializeOwned + std::fmt::Debug>(text: &str) -> ParseError {
        match parse::<T>(text) {
            Ok(value) => panic!("parsed {value:?}"),
            Err(e) => e,
        }
    }

    // The #44 contract tests. A new serde-saphyr version must pass them before `Cargo.lock` takes
    // it.

    #[test]
    fn contract_an_unknown_key_fails_with_line_column_and_key_path() {
        let e = parse_err::<ReviewFile>("version: 1\nplugins:\n  tools:\n    enabel: [shell]\n");
        assert_eq!(e.path, "plugins.tools.enabel");
        assert_eq!(e.location, Some((4, 5)));
        assert!(
            e.message.contains("unknown field `enabel`"),
            "{}",
            e.message
        );
    }

    #[test]
    fn contract_a_duplicate_key_in_a_struct_fails() {
        let e = parse_err::<ReviewFile>("version: 1\nplugins:\n  tools: {}\n  tools: {}\n");
        assert!(e.message.contains("duplicate"), "{}", e.message);
        assert_eq!(e.location.map(|l| l.0), Some(4));
    }

    #[test]
    fn contract_a_duplicate_key_in_a_map_fails() {
        let e = parse_err::<ReviewFile>(
            "version: 1\nmodels:\n  chains:\n    light: [a]\n    light: [b]\n",
        );
        assert!(e.message.contains("duplicate"), "{}", e.message);
        assert_eq!(e.location.map(|l| l.0), Some(5));
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Switch {
        enabled: bool,
    }

    #[test]
    fn contract_enabled_no_is_not_a_boolean() {
        let e = parse_err::<Switch>("enabled: no\n");
        assert_eq!(e.path, "enabled");
        assert_eq!(e.location, Some((1, 10)));
        assert!(parse::<Switch>("enabled: true\n").is_ok_and(|s| s.enabled));
    }

    #[derive(Debug, Deserialize)]
    #[serde(untagged)]
    #[allow(dead_code)]
    enum Node {
        Leaf(String),
        List(Vec<Node>),
    }

    #[test]
    fn contract_an_alias_bomb_stops_under_the_parse_budget() {
        // 9 levels of 9 aliases each: 9^9 leaves if expanded.
        let mut text = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x]\n");
        for level in 1..9 {
            let prev = format!("*a{}", level - 1);
            let items = [prev.as_str(); 9].join(", ");
            text.push_str(&format!("a{level}: &a{level} [{items}]\n"));
        }
        let started = std::time::Instant::now();
        let e = parse_err::<std::collections::BTreeMap<String, Node>>(&text);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "took {:?}",
            started.elapsed()
        );
        assert!(e.message.contains("budget"), "{}", e.message);
        assert!(e.location.is_some(), "the error names a place");
    }

    #[test]
    fn root_level_errors_read_as_the_top_level_and_a_duplicate_names_its_key() {
        let e = parse_err::<ReviewFile>("version: 1\n---\nversion: 1\n");
        assert_eq!(e.path, "");
        assert_eq!(
            e.message,
            "the file holds more than one YAML document; keep one"
        );
        // A duplicate key names itself, at the top level too.
        let e = parse_err::<VersionProbe>("version: 1\nversion: 1\n");
        assert_eq!(e.path, "version");
        assert_eq!(e.message, "duplicate mapping key: version");
        // Repeated adjacent key names keep every segment.
        let e = parse_err::<ReviewFile>(
            "version: 1\nmodels:\n  chains:\n    chains: [a]\n    chains: [b]\n",
        );
        assert_eq!(e.path, "models.chains.chains");
        assert_eq!(e.location, Some((5, 5)));
        assert_eq!(e.message, "duplicate mapping key: chains");
    }

    #[test]
    fn credential_envs_matches_strict_string_semantics_for_booleans_and_anchors() {
        let text = concat!(
            "version: 1\n",
            "anchor: &bool_env TRUE\n",
            "providers:\n",
            "  - {id: a, origin: https://a.test, credential-env: TRUE}\n",
            "  - {id: b, origin: https://b.test, credential-env: FALSE}\n",
            "  - {id: c, origin: https://c.test, credential-env: true}\n",
            "  - {id: d, origin: https://d.test, credential-env: false}\n",
            "  - {id: e, origin: https://e.test, credential-env: NULL}\n",
            "  - {id: f, origin: https://f.test, credential-env: \"NULL\"}\n",
            "  - {id: g, origin: https://g.test, credential-env: *bool_env}\n",
            "  - {id: h, origin: https://h.test, credential-env: [bad]}\n",
            "  - {id: i, origin: https://i.test, credential-env: !!binary VEVTVF9CSU5ESU5H}\n",
            "typo: 1\n",
        );
        let (found, complete) = credential_envs(text);
        assert!(complete);
        let names: Vec<String> = found.into_iter().map(|n| n.as_str().to_owned()).collect();
        assert_eq!(names, ["TRUE", "FALSE", "NULL", "TRUE", "TEST_BINDING"]);
    }

    #[test]
    fn errors_never_copy_a_value_into_the_message() {
        let secret = "sk-ant-not-a-real-token";
        for text in [
            format!("version: 1\nmodels:\n  retry:\n    resends-per-run: {secret}\n"),
            format!("version: 1\nproviders:\n  - id: x\n    origin: {secret}\n"),
            format!("version: 1\ngrants:\n  env-allowlist: [{secret}]\n"),
            format!("version: 1\nsettings:\n  budget:\n    run-time: {secret}\n"),
            format!("version: 1\nrepo-config-source: {secret}\n"),
            format!("version: 1\nplugins:\n  tools:\n    enable: {secret}\n"),
        ] {
            let e = parse_err::<ReviewFile>(&text);
            assert!(!e.message.contains(secret), "{}", e.message);
            assert!(!e.path.contains(secret), "{}", e.path);
        }
    }

    #[test]
    fn safe_message_hides_quoted_values_and_keeps_key_names() {
        assert_eq!(
            safe_message("invalid type: string \"sk-secret\", expected u32 at line 3, column 9"),
            "invalid type: string (value hidden), expected u32"
        );
        assert_eq!(
            safe_message("unknown field `enabel`, expected one of `enable`, `disable`"),
            "unknown field `enabel`, expected one of `enable`, `disable`"
        );
        assert_eq!(safe_message("odd 'open"), "odd (value hidden)");
        assert_eq!(
            safe_message("unknown variant `sk-x`, expected `base` or `head`"),
            "unknown value, expected `base` or `head`"
        );
    }

    /// The catalog paths that the strict parser loads from `text`.
    fn strict_catalogs(text: &str) -> Vec<String> {
        let file = parse::<ReviewFile>(text).unwrap_or_else(|e| panic!("{text}: {}", e.message));
        file.plugins
            .and_then(|p| p.load)
            .into_iter()
            .flatten()
            .filter_map(|entry| match entry {
                crate::config::LoadEntry::Catalog(path) => Some(path),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_catalog_scan_reads_every_key_form_that_the_strict_parser_loads() {
        let entry = |key: &str| format!("version: 1\nplugins:\n  load:\n    - {key}: c.yaml\n");
        for text in [
            entry("catalog"),
            entry("!!binary Y2F0YWxvZw=="),
            entry("!!str catalog"),
            entry("!custom catalog"),
            entry("\"cat\\x61log\""),
            entry("? catalog\n      "),
            "version: 1\nplugins:\n  load:\n    - catalog: !!binary Yy55YW1s\n".to_string(),
            "version: 1\nplugins:\n  load:\n    - catalog: 5\n".to_string(),
            "version: 1\nplugins: &p\n  load:\n    - skill: s.md\n    - catalog: c.yaml\n"
                .to_string(),
            "version: 1\nplugins:\n  load: []\n".to_string(),
            "version: 1\n".to_string(),
        ] {
            let strict = strict_catalogs(&text);
            assert_eq!(scan_catalog_paths(&text), Some(strict), "{text}");
            // The same file, failing its strict parse, still lists the same catalogs.
            for broken in [
                format!("{text}no-such-key: true\n"),
                format!("{text}version: 1\n"),
            ] {
                assert!(parse::<ReviewFile>(&broken).is_err(), "{broken}");
                assert_eq!(
                    scan_catalog_paths(&broken),
                    Some(strict_catalogs(&text)),
                    "{broken}"
                );
            }
        }
        // An alias key decodes as its anchor's value, as the strict parser decodes it.
        let alias = "version: 1\nname: &k catalog\nplugins:\n  load:\n    - *k : c.yaml\n";
        assert!(parse::<ReviewFile>(alias).is_err());
        assert_eq!(scan_catalog_paths(alias), Some(vec!["c.yaml".to_string()]));
    }

    #[test]
    fn the_catalog_scan_lists_every_duplicate_and_stops_on_shapes_it_cannot_read() {
        let duplicates = "version: 1\nplugins:\n  load:\n    - catalog: a.yaml\n      catalog: b.yaml\n  load:\n    - catalog: c.yaml\nplugins:\n  load:\n    - !!binary Y2F0YWxvZw==: d.yaml\n";
        assert_eq!(
            scan_catalog_paths(duplicates),
            Some(
                ["a.yaml", "b.yaml", "c.yaml", "d.yaml"]
                    .map(String::from)
                    .to_vec()
            )
        );
        // A null holds no catalog, and an empty path never loads.
        assert_eq!(
            scan_catalog_paths("version: 1\nplugins:\n  load:\n    - ~\n    - catalog: \"\"\n"),
            Some(Vec::new())
        );
        assert_eq!(
            scan_catalog_paths("version: 1\nplugins:\n"),
            Some(Vec::new())
        );
        for text in [
            "[1, {load: [{catalog: c.yaml}]}]",
            "version: 1\nplugins: [load]\n",
            "version: 1\nplugins:\n  load:\n    catalog: c.yaml\n",
            "version: 1\nplugins:\n  load:\n    - 5\n",
            "version: 1\nplugins:\n  load:\n    - catalog: [c.yaml]\n",
            "version: 1\nplugins:\n  load:\n    - [catalog]: c.yaml\n",
            "version: 1\nplugins:\n  load:\n    - !!binary not-base64: c.yaml\n",
            "version: 1\nplugins:\n  load:\n    - catalog: c.yaml\n  oops\n",
        ] {
            assert_eq!(scan_catalog_paths(text), None, "{text}");
        }
    }

    #[test]
    fn declarative_parse_uses_the_declarative_budget_while_review_parse_stays_at_16_kib() {
        let declarative = format!("note: \"{}\"\n", "x".repeat(17 * 1024));
        assert!(parse::<serde_json::Value>(&declarative).is_err());
        let value: serde_json::Value = match parse_declarative(&declarative) {
            Ok(value) => value,
            Err(error) => panic!("{}", error.message),
        };
        assert_eq!(value["note"].as_str().unwrap().len(), 17 * 1024);
        let over = format!("note: \"{}\"\n", "y".repeat(128 * 1024));
        let error = parse_declarative::<serde_json::Value>(&over).unwrap_err();
        assert!(error.message.contains("parse budget"), "{}", error.message);
    }
}
