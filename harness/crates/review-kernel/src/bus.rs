//! The event bus. It numbers each event, removes secrets from its text, bounds each text field
//! and hands it to each observer at the observer's level. An observer that fails or panics is
//! logged and gets no further event; the run goes on.

use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
use std::time::{SystemTime, UNIX_EPOCH};

use plugin_api::{EVENT_TEXT_LIMIT_BYTES, Event, Level, Observer, RunEvent};

use crate::LoadedObserver;
use crate::secrets::{Secrets, clean_text, clean_text_with_cuts};

struct Slot<'h> {
    observer: &'h dyn Observer,
    id: String,
    level: Level,
}

pub(crate) struct Bus<'h> {
    slots: Vec<Slot<'h>>,
    secrets: &'h Secrets,
    run_id: String,
    seq: u64,
    text_fields_cut: u64,
    text_bytes_cut: u64,
}

impl<'h> Bus<'h> {
    pub(crate) fn new(observers: &'h [LoadedObserver], secrets: &'h Secrets) -> Self {
        let slots: Vec<_> = observers
            .iter()
            .filter_map(|loaded| {
                let observer = loaded.observer.as_ref();
                // The host read the id at load. Every call into an observer is guarded, this one
                // included.
                let id = loaded.id.clone();
                match panic::catch_unwind(AssertUnwindSafe(|| observer.level())) {
                    Ok(level) => Some(Slot {
                        observer,
                        id,
                        level,
                    }),
                    Err(payload) => {
                        log_failure(secrets, &id, &panicked(payload.as_ref()));
                        None
                    }
                }
            })
            .collect();
        Bus {
            run_id: if slots.is_empty() {
                String::new()
            } else {
                run_id()
            },
            slots,
            secrets,
            seq: 0,
            text_fields_cut: 0,
            text_bytes_cut: 0,
        }
    }

    pub(crate) fn active(&self) -> bool {
        !self.slots.is_empty()
    }

    /// Whether some observer still takes `full` events, so the kernel builds their text.
    pub(crate) fn wants_text(&self) -> bool {
        self.slots.iter().any(|s| s.level >= Level::Full)
    }

    /// Builds and publishes one event. With no active observer this costs one check and builds
    /// nothing. `build` gets whether to fill the `full`-only text fields.
    /// Returns whether any observer remains to receive the next event.
    pub(crate) fn emit(&mut self, build: impl FnOnce(bool) -> Event) -> bool {
        if !self.active() {
            return false;
        }
        let full = self.wants_text();
        self.seq += 1;
        let mut event = RunEvent::new(self.run_id.clone(), self.seq, now_rfc3339(), build(full));
        self.clean(&mut event);
        let summary = self
            .slots
            .iter()
            .any(|s| s.level < Level::Full)
            .then(|| event.to_summary());
        self.slots.retain(|slot| {
            let seen = match (&summary, slot.level) {
                (Some(summary), Level::Summary) => summary,
                _ => &event,
            };
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| slot.observer.on_event(seen)));
            let failure = match outcome {
                Ok(Ok(())) => return true,
                Ok(Err(error)) => error.to_string(),
                Err(payload) => panicked(payload.as_ref()),
            };
            log_failure(self.secrets, &slot.id, &failure);
            false
        });
        self.active()
    }

    /// Removes secrets from every text field, then bounds it, and records each cut.
    fn clean(&mut self, event: &mut RunEvent) {
        let secrets = self.secrets;
        let mut cuts = Vec::new();
        let mut result_cuts = match &mut event.event {
            Event::ToolResult { cuts, .. } => std::mem::take(cuts),
            _ => Vec::new(),
        };
        event.event.for_each_text(&mut |name, text| {
            let (clean, cut) = if name == "result" {
                clean_text_with_cuts(secrets, text, EVENT_TEXT_LIMIT_BYTES, &mut result_cuts)
            } else {
                clean_text(secrets, text, EVENT_TEXT_LIMIT_BYTES)
            };
            *text = clean;
            if cut > 0 {
                cuts.push((name.to_string(), cut));
            }
        });
        if let Event::ToolResult { cuts, .. } = &mut event.event {
            *cuts = result_cuts;
        }
        for (name, cut) in cuts {
            self.text_fields_cut += 1;
            self.text_bytes_cut += cut;
            event.text_cut.insert(name, cut);
        }
        // The final error can itself exceed the limit. Count it before reporting totals.
        if let Event::RunFinished {
            text_fields_cut,
            text_bytes_cut,
            ..
        } = &mut event.event
        {
            *text_fields_cut = self.text_fields_cut;
            *text_bytes_cut = self.text_bytes_cut;
        }
    }
}

fn panicked(payload: &(dyn std::any::Any + Send)) -> String {
    format!("it panicked: {}", panic_message(payload))
}

fn log_failure(secrets: &Secrets, id: &str, failure: &str) {
    log_warning(
        secrets,
        &format!(
            "observer `{id}` failed and gets no more events in this run; the review goes on: {failure}"
        ),
    );
}

/// Writes one log line to `out`, with secrets removed, control characters escaped, and the text
/// bounded. A log that cannot be written is ignored, so it never changes the run.
///
/// Secrets come out of the raw text first, so a cut never splits one. Escaping can then spell a
/// held value (a newline becomes the two characters `\n`) and can double the length, so the
/// escaped text is redacted and bounded again before it is written.
fn log_line_to(out: &mut dyn Write, secrets: &Secrets, prefix: &str, message: &str) {
    let raw = secrets.redact(message);
    let escaped = crate::config::escape(&raw);
    let (message, _) = clean_text(secrets, &escaped, EVENT_TEXT_LIMIT_BYTES);
    let _ = writeln!(out, "{prefix}{message}");
}

/// Writes one warning to `out`, with secrets removed, control characters escaped, and the text
/// bounded.
pub fn log_warning_to(out: &mut dyn Write, secrets: &Secrets, message: &str) {
    log_line_to(out, secrets, "bytemark-review: warning: ", message);
}

/// Writes one warning to the run log, with secrets removed, control characters escaped, and the
/// text bounded. A log that cannot be written is ignored, so it never changes the run.
pub fn log_warning(secrets: &Secrets, message: &str) {
    log_warning_to(&mut io::stderr(), secrets, message);
}

/// Writes one informational line to the run log, with secrets removed, control characters
/// escaped, and the text bounded. A log that cannot be written is ignored, so it never changes
/// the run.
pub fn log_info(secrets: &Secrets, message: &str) {
    log_line_to(&mut io::stderr(), secrets, "bytemark-review: ", message);
}

/// The text of a panic payload, when it holds one.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(text) = payload.downcast_ref::<&str>() {
        text
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text
    } else {
        "no message"
    }
}

/// A run id from the clock and the process id. Unique enough to tell runs apart in one log.
fn run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:016x}-{:x}", nanos as u64, std::process::id())
}

/// The current time as RFC 3339 in UTC, with milliseconds.
fn now_rfc3339() -> String {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    rfc3339(since.as_secs(), since.subsec_millis())
}

fn rfc3339(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_event_work_without_observers_or_after_the_last_one_fails() {
        use crate::{KernelTurns, UsageTotals};
        use plugin_api::{API_VERSION, Manifest, Plugin, PluginError, Request, SendError, Usage};
        use review_core::Turns;

        struct Fails(Manifest);
        impl Plugin for Fails {
            fn manifest(&self) -> &Manifest {
                &self.0
            }
        }
        impl Observer for Fails {
            fn level(&self) -> Level {
                Level::Summary
            }
            fn on_event(&self, _: &RunEvent) -> Result<(), PluginError> {
                Err(PluginError::Transient("unavailable".into()))
            }
        }
        let observers = [LoadedObserver {
            id: "fails".into(),
            observer: Box::new(Fails(Manifest::new("fails", API_VERSION, []))),
        }];
        let secrets = Secrets::default();
        let output_redactor: std::sync::Arc<dyn plugin_api::OutputRedactor> =
            std::sync::Arc::new(secrets.clone());
        for subscribers in [&[][..], &observers[..]] {
            let mut bus = Bus::new(subscribers, &secrets);
            let mut builds = 0;
            for _ in 0..2 {
                bus.emit(|_| {
                    builds += 1;
                    Event::run_started(vec![])
                });
            }
            assert_eq!(builds, subscribers.len());
            let mut usage = UsageTotals::default();
            let output_bounds = std::collections::BTreeMap::new();
            let tool_denylist = std::collections::BTreeSet::new();
            let mut dropped = std::collections::BTreeMap::new();
            let mut attempts = Vec::new();
            let mut requests = 0u64;
            let mut resends_in_run = 0u32;
            let mut rng_state = 1u64;
            let mut turns = KernelTurns {
                bus: &mut bus,
                usage: &mut usage,
                dropped: &mut dropped,
                attempts: &mut attempts,
                secrets: &secrets,
                output_redactor: &output_redactor,
                guards: &[],
                filters: &[],
                filter_rules: &[],
                diff_lines: None,
                run_all_filters: true,
                provider: "fake",
                tools: &[],
                tool_allowlist: None,
                tool_denylist: &tool_denylist,
                output_bounds: &output_bounds,
                repo: None,
                history: None,
                github_pr: None,
                sandbox: None,
                search: None,
                scan_files: None,
                model: None,
                wire_format: None,
                next_model: None,
                quota_codes: &[],
                requests: &mut requests,
                started: None,
                in_flight_started: None,
                current_turn: 0,
                current_attempt: 0,
                run_start: std::time::Instant::now(),
                deadline: None,
                run_time_limit: crate::DEFAULT_RUN_TIME,
                max_turns: review_core::MAX_TURNS,
                max_tool_output_bytes_per_pass: review_core::MAX_TOOL_OUTPUT_BYTES_PER_PASS,
                token_limit: None,
                turns_completed: 0,
                resends_in_run: &mut resends_in_run,
                rng_state: &mut rng_state,
                accepted_review: None,
                last_run_error: None,
                budget_exceeded: None,
                identical_calls: std::collections::BTreeMap::new(),
            };
            turns.request_sent(1, 1, &Request::new("test"));
            assert!(turns.started.is_none());
            assert_eq!(*turns.requests, 0);
            turns.response_received(
                1,
                false,
                &Err(
                    SendError::new(PluginError::Quota("busy".into())).with_usage(Usage::new(
                        Some(10),
                        None,
                        None,
                    )),
                ),
            );
            // Usage totals are tracked for the budget Guard even when no observer is active.
            assert_eq!(usage.usage().input_tokens, Some(10));
        }
    }

    /// The payload of the one warning line `log_warning_to` writes.
    fn warning_payload(secrets: &Secrets, message: &str) -> String {
        let mut out = Vec::new();
        log_warning_to(&mut out, secrets, message);
        let line = String::from_utf8(out).expect("the warning is UTF-8");
        let line = line.strip_suffix('\n').expect("the warning ends its line");
        assert!(
            !line.contains('\n'),
            "the warning stays on one line: {line:?}"
        );
        line.strip_prefix("bytemark-review: warning: ")
            .expect("the warning has its prefix")
            .to_string()
    }

    #[test]
    fn warning_redacts_a_held_value_in_either_spelling() {
        // The held value is a backslash and `n`, as a catalog credential may be.
        let held = r"sample\nvalue";
        let secrets = Secrets::new([held.to_string()]);
        for message in [held, "sample\nvalue"] {
            let payload = warning_payload(&secrets, &format!("attempt failed: {message}"));
            assert!(
                !payload.contains(held),
                "{message:?} logged the held value: {payload}"
            );
            assert_eq!(payload, "attempt failed: [REDACTED]", "{message:?}");
        }
    }

    #[test]
    fn warning_payload_stays_within_the_event_text_limit_after_escaping() {
        let payload = warning_payload(&Secrets::default(), &"\n".repeat(EVENT_TEXT_LIMIT_BYTES));
        assert_eq!(payload.len(), EVENT_TEXT_LIMIT_BYTES);
        assert!(payload.chars().all(|c| !c.is_control()));
    }

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400, 7), "2000-02-29T00:00:00.007Z");
        assert_eq!(rfc3339(1_796_996_096, 999), "2026-12-11T13:34:56.999Z");
    }
}
