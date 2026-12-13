//! Reads YAML with `serde-saphyr`. This is the only module that names the crate (#44).
//!
//! The settings: strict booleans, an error on any duplicate key, no source snippets in errors
//! and a tight parse budget. The loader also caps the file size before it parses.

use std::io::Read;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_saphyr::options::DuplicateKeyPolicy;

use super::{ConfigError, EnvName, MAX_FILE_BYTES, ReviewFile, SUPPORTED_VERSIONS, Source};

/// The most parser events in one file. About ten times the full example config.
pub const BUDGET_MAX_EVENTS: usize = 2000;
/// The most nodes (maps, lists and scalars) in one file. About ten times the full example config.
pub const BUDGET_MAX_NODES: usize = 1500;
/// The deepest nesting in one file. The schema nests 5 levels.
pub const BUDGET_MAX_DEPTH: usize = 16;
/// The most aliases in one file. The example config has none; a few keep YAML anchors usable.
pub const BUDGET_MAX_ALIASES: usize = 64;

fn options() -> serde_saphyr::Options {
    let mut budget = serde_saphyr::Budget::default();
    budget.max_reader_input_bytes = Some(MAX_FILE_BYTES as usize);
    budget.max_events = BUDGET_MAX_EVENTS;
    budget.max_nodes = BUDGET_MAX_NODES;
    budget.max_depth = BUDGET_MAX_DEPTH;
    budget.max_aliases = BUDGET_MAX_ALIASES;
    budget.max_anchors = BUDGET_MAX_ALIASES;
    budget.max_documents = 1;
    budget.max_total_scalar_bytes = MAX_FILE_BYTES as usize;
    budget.max_merge_keys = 0;
    budget.max_recorded_anchor_events = BUDGET_MAX_EVENTS;
    budget.max_recorded_anchor_bytes = MAX_FILE_BYTES as usize;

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
    fn into_config_error(self, source: &Source) -> ConfigError {
        ConfigError {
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
    let mut track = serde_path_to_error::Track::new();
    let result = serde_saphyr::with_deserializer_from_str_with_options(text, options(), |de| {
        T::deserialize(serde_path_to_error::Deserializer::new(de, &mut track))
    });
    result.map_err(|error| ParseError {
        path: error_path(&track.path().to_string(), &error),
        location: error
            .location()
            .filter(|l| l.line() > 0)
            .map(|l| (l.line(), l.column())),
        message: safe_message(&error.without_snippet().to_string()),
    })
}

/// The key path of a parse error. `.` is the root, and `?` a map key that the parser had not
/// read yet; a trailing `?` is dropped, and an empty path prints as the top level. A duplicate key gets its own name in place of `?`, or
/// after the path, so the path names the key to remove: `models.chains.light`, not
/// `models.chains.?`.
fn error_path(tracked: &str, error: &serde_saphyr::Error) -> String {
    let parent = match tracked {
        "." | "?" => "",
        p => p.strip_suffix(".?").unwrap_or(p),
    };
    match error.without_snippet() {
        serde_saphyr::Error::DuplicateMappingKey { key: Some(key), .. } => {
            if parent.is_empty() {
                key.clone()
            } else if parent.ends_with(&format!(".{key}")) || parent == key {
                parent.to_string()
            } else {
                format!("{parent}.{key}")
            }
        }
        _ => parent.to_string(),
    }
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

/// Reads one layer's file: caps its size, checks `version`, then parses it strictly.
pub(crate) fn read_file(source: &Source) -> Result<ReviewFile, ConfigError> {
    parse_review_file(&read_text(source)?, source)
}

/// Reads one layer's file as text, after the size cap.
pub(crate) fn read_text(source: &Source) -> Result<String, ConfigError> {
    let path = source.file().expect("a file source has a path");
    let file = std::fs::File::open(path).map_err(|e| {
        ConfigError::file(source, format!("cannot open the file: {}", io_reason(&e)))
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            ConfigError::file(source, format!("cannot read the file: {}", io_reason(&e)))
        })?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ConfigError::file(
            source,
            format!("the file is larger than the {MAX_FILE_BYTES}-byte cap"),
        ));
    }
    String::from_utf8(bytes).map_err(|_| ConfigError::file(source, "the file is not valid UTF-8"))
}

/// Recover credential names from an operator file that failed strict parsing. Record each
/// binding as it is read so a later syntax error cannot discard earlier bindings.
pub(crate) fn credential_envs(text: &str) -> Vec<EnvName> {
    let mut options = options();
    options.duplicate_keys = DuplicateKeyPolicy::PassThrough;
    let mut names = Vec::new();
    // The strict parse supplies the diagnostic. This pass only protects its text.
    let _ = serde_saphyr::with_deserializer_from_str_with_options(text, options, |de| {
        de.deserialize_any(Bindings::Root(&mut names))
    });
    names
}

enum Bindings<'a> {
    Root(&'a mut Vec<EnvName>),
    Providers(&'a mut Vec<EnvName>),
    Provider(&'a mut Vec<EnvName>),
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
            Self::Providers(names) => {
                while seq.next_element_seed(Bindings::Provider(names))?.is_some() {}
            }
            _ => while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {},
        }
        Ok(())
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key_seed(Text)? {
            match (&mut self, key.as_deref()) {
                (Self::Root(names), Some("providers")) => {
                    map.next_value_seed(Bindings::Providers(names))?
                }
                (Self::Provider(names), Some("credential-env")) => {
                    if let Some(name) = map
                        .next_value_seed(Text)?
                        .and_then(|text| EnvName::try_from(text).ok())
                    {
                        names.push(name);
                    }
                }
                _ => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        Ok(())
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

/// Checks `version` first, so a file from a newer harness gets a version error, not an unknown
/// key error. Then parses the whole file.
pub(crate) fn parse_review_file(text: &str, source: &Source) -> Result<ReviewFile, ConfigError> {
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(ConfigError::file(
            source,
            format!("the file is larger than the {MAX_FILE_BYTES}-byte cap"),
        ));
    }
    let supported = SUPPORTED_VERSIONS
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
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
        serde::de::Error::custom("`version` must be a whole number, such as `1`")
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
}
