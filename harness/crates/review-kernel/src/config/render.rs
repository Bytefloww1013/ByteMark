//! Prints the merged config, one key per line, with the source of each value.

use std::collections::BTreeMap;

use super::merge::{Config, Sourced};
use super::{Source, escape};

impl Config {
    /// The merged config as lines of `<key path>: <value>  # <source>`. A set prints one line for
    /// each source that added to it.
    ///
    /// Config holds no secret by design: a provider names the variable that holds its credential.
    /// Each line still has every value in `secrets` replaced with `***`, and its control
    /// characters escaped, so no line can carry a secret or start a log line of its own.
    pub fn render(&self, secrets: &[&str]) -> Vec<String> {
        let mut lines = Vec::new();
        let mut line = |key: &str, value: String, source: &Source| {
            lines.push(scrub(&format!("{key}: {value}  # {source}"), secrets));
        };
        line(
            "version",
            self.version.value.to_string(),
            &self.version.source,
        );
        for (kind, sets) in &self.plugins {
            for (name, set) in [
                ("enable", &sets.enable),
                ("disable", &sets.disable),
                ("require", &sets.require),
            ] {
                let mut by_source: Vec<(&Source, Vec<&str>)> = Vec::new();
                for (id, source) in set {
                    match by_source.iter_mut().find(|(s, _)| *s == source) {
                        Some((_, ids)) => ids.push(id.as_str()),
                        None => by_source.push((source, vec![id.as_str()])),
                    }
                }
                for (source, ids) in by_source {
                    line(
                        &format!("plugins.{}.{name}", kind.key()),
                        ids.join(", "),
                        source,
                    );
                }
            }
        }
        for entry in &self.load {
            line(
                &format!("plugins.load.{}", entry.value.kind()),
                entry.value.path().to_string(),
                &entry.source,
            );
        }
        line(
            "settings.budget.run-time",
            self.run_time.value.to_string(),
            &self.run_time.source,
        );
        map(
            &mut line,
            "settings.output-bounds",
            &self.output_bounds,
            |v| format!("{v} bytes"),
        );
        map(&mut line, "models.chains", &self.chains, |chain| {
            chain
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        });
        let r = &self.retry;
        line(
            "models.retry.resends-per-request",
            r.resends_per_request.value.to_string(),
            &r.resends_per_request.source,
        );
        line(
            "models.retry.resends-per-run",
            r.resends_per_run.value.to_string(),
            &r.resends_per_run.source,
        );
        line(
            "models.retry.backoff-start",
            r.backoff_start.value.to_string(),
            &r.backoff_start.source,
        );
        line(
            "models.retry.backoff-max",
            r.backoff_max.value.to_string(),
            &r.backoff_max.source,
        );
        line(
            "models.retry.retry-after-max",
            r.retry_after_max.value.to_string(),
            &r.retry_after_max.source,
        );
        if self.providers.value.is_empty() {
            line("providers", "none".into(), &self.providers.source);
        }
        for p in &self.providers.value {
            let credential = p
                .credential_env
                .as_ref()
                .map_or(String::new(), |env| format!(", credential from ${env}"));
            line(
                &format!("providers.{}", p.id),
                format!("{}{credential}", p.origin),
                &self.providers.source,
            );
        }
        let allow = &self.env_allowlist;
        let names = allow.value.iter().map(|n| n.as_str()).collect::<Vec<_>>();
        line(
            "grants.env-allowlist",
            if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            },
            &allow.source,
        );
        map(
            &mut line,
            "grants.output-bounds",
            &self.granted_output_bounds,
            |v| format!("{v} bytes"),
        );
        line(
            "repo-config-source",
            self.repo_config_source.value.as_str().into(),
            &self.repo_config_source.source,
        );
        lines
    }
}

fn map<K: std::fmt::Display, V>(
    line: &mut impl FnMut(&str, String, &Source),
    prefix: &str,
    entries: &BTreeMap<K, Sourced<V>>,
    show: impl Fn(&V) -> String,
) {
    for (key, value) in entries {
        line(
            &format!("{prefix}.{key}"),
            show(&value.value),
            &value.source,
        );
    }
}

fn scrub(line: &str, secrets: &[&str]) -> String {
    let mut line = line.to_string();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        line = line.replace(secret, "***");
    }
    escape(&line)
}
