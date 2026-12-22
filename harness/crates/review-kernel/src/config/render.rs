//! Prints the merged config, one key per line, with the source of each value.

use std::collections::BTreeMap;

use super::merge::{Config, Sourced};
use super::{Source, escape};

impl Config {
    /// The merged config as lines of `<key path>: <value>  # <source>`. A set prints one line for
    /// each source that added to it.
    ///
    /// Config holds no secret by design: a provider names the variable that holds its credential.
    /// Each line has its control characters escaped, so it cannot start a log line of its own.
    /// The caller still removes the credential values, as from every line it prints, because a
    /// path or an id may hold one.
    pub fn render(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut line = |key: &str, value: String, source: &Source| {
            lines.push(escape(&format!("{key}: {value}  # {source}")));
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
        if let Some(order) = &self.filter_order {
            let ids: Vec<&str> = order.value.iter().map(|id| id.as_str()).collect();
            line("plugins.filters.order", ids.join(", "), &order.source);
        }
        if let Some(load) = &self.load {
            if load.value.is_empty() {
                line("plugins.load", "[]".into(), &load.source);
            } else {
                for entry in &load.value {
                    line(
                        &format!("plugins.load.{}", entry.kind()),
                        entry.path().to_string(),
                        &load.source,
                    );
                }
            }
        }
        line(
            "settings.budget.run-time",
            self.run_time.value.to_string(),
            &self.run_time.source,
        );
        line(
            "settings.budget.max-turns",
            self.max_turns.value.to_string(),
            &self.max_turns.source,
        );
        line(
            "settings.budget.max-tool-output-bytes-per-pass",
            self.max_tool_output_bytes_per_pass.value.to_string(),
            &self.max_tool_output_bytes_per_pass.source,
        );
        line(
            "settings.shell.command-timeout",
            self.shell.command_timeout.value.to_string(),
            &self.shell.command_timeout.source,
        );
        line(
            "settings.shell.max-command-timeout",
            self.shell.max_command_timeout.value.to_string(),
            &self.shell.max_command_timeout.source,
        );
        map(
            &mut line,
            "settings.output-bounds",
            &self.output_bounds,
            |v| format!("{v} bytes"),
        );
        line(
            "settings.refuter",
            self.refuter.value.to_string(),
            &self.refuter.source,
        );
        // The trace settings print only when a layer sets one, so a default run's summary does
        // not mention the opt-in observer.
        let trace = &self.telemetry_log;
        if trace.level.source != Source::Defaults || trace.max_file_bytes.source != Source::Defaults
        {
            line(
                "settings.telemetry-log.level",
                trace.level.value.to_string(),
                &trace.level.source,
            );
            line(
                "settings.telemetry-log.max-file-bytes",
                trace.max_file_bytes.value.to_string(),
                &trace.max_file_bytes.source,
            );
        }
        // Like the trace settings, the limit prints only when a layer sets it.
        if self.spin_loop_max_identical_calls.source != Source::Defaults {
            line(
                "settings.spin-loop.max-identical-calls",
                self.spin_loop_max_identical_calls.value.to_string(),
                &self.spin_loop_max_identical_calls.source,
            );
        }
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
