//! The event bus. It numbers each event, removes secrets from its text, bounds each text field
//! and hands it to each observer at the observer's level. An observer that fails or panics is
//! logged and gets no further event; the run goes on.

use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
use std::time::{SystemTime, UNIX_EPOCH};

use plugin_api::{EVENT_TEXT_LIMIT_BYTES, Event, Level, Observer, RunEvent};

use crate::secrets::{Secrets, clean_text};

struct Slot<'h> {
    observer: &'h dyn Observer,
    id: String,
    level: Level,
    active: bool,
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
    pub(crate) fn new(observers: &'h [Box<dyn Observer>], secrets: &'h Secrets) -> Self {
        let slots = observers
            .iter()
            .map(|observer| {
                let observer = observer.as_ref();
                // Every call into an observer is guarded, these two included.
                let id = panic::catch_unwind(AssertUnwindSafe(|| observer.manifest().id.clone()))
                    .unwrap_or_else(|_| "unknown".to_string());
                let level = panic::catch_unwind(AssertUnwindSafe(|| observer.level()));
                if let Err(payload) = &level {
                    log_failure(secrets, &id, &panicked(payload.as_ref()));
                }
                Slot {
                    observer,
                    id,
                    level: *level.as_ref().unwrap_or(&Level::Summary),
                    active: level.is_ok(),
                }
            })
            .collect();
        Bus {
            slots,
            secrets,
            run_id: run_id(),
            seq: 0,
            text_fields_cut: 0,
            text_bytes_cut: 0,
        }
    }

    /// Whether some observer still takes `full` events, so the kernel builds their text.
    pub(crate) fn wants_text(&self) -> bool {
        self.slots
            .iter()
            .any(|s| s.active && s.level >= Level::Full)
    }

    /// Builds and publishes one event. With no active observer this costs one check and builds
    /// nothing. `build` gets whether to fill the `full`-only text fields.
    pub(crate) fn emit(&mut self, build: impl FnOnce(bool) -> Event) {
        if !self.slots.iter().any(|s| s.active) {
            return;
        }
        let full = self.wants_text();
        self.seq += 1;
        let mut event = RunEvent::new(self.run_id.clone(), self.seq, now_rfc3339(), build(full));
        self.clean(&mut event);
        let summary = self
            .slots
            .iter()
            .any(|s| s.active && s.level < Level::Full)
            .then(|| summary_of(&event));
        for slot in &mut self.slots {
            if !slot.active {
                continue;
            }
            let seen = match (&summary, slot.level) {
                (Some(summary), Level::Summary) => summary,
                _ => &event,
            };
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| slot.observer.on_event(seen)));
            let failure = match outcome {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => error.to_string(),
                Err(payload) => panicked(payload.as_ref()),
            };
            slot.active = false;
            log_failure(self.secrets, &slot.id, &failure);
        }
    }

    /// Removes secrets from every text field, then bounds it, and records each cut.
    fn clean(&mut self, event: &mut RunEvent) {
        let secrets = self.secrets;
        let mut cuts = Vec::new();
        event.event.for_each_text(&mut |name, text| {
            let (clean, cut) = clean_text(secrets, text, EVENT_TEXT_LIMIT_BYTES);
            *text = clean;
            if cut > 0 {
                cuts.push((name.to_string(), cut));
            }
        });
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

/// The event as a `summary` observer sees it, with `text_cut` limited to the fields it keeps.
fn summary_of(full: &RunEvent) -> RunEvent {
    let mut summary = full.clone();
    summary.event = full.event.to_summary();
    let mut kept = Vec::new();
    summary
        .event
        .for_each_text(&mut |name, _| kept.push(name.to_string()));
    summary.text_cut.retain(|name, _| kept.contains(name));
    summary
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

/// Writes one warning to the run log, with secrets removed and the text bounded. A log that
/// cannot be written is ignored, so it never changes the run.
pub(crate) fn log_warning(secrets: &Secrets, message: &str) {
    let (message, _) = clean_text(secrets, message, EVENT_TEXT_LIMIT_BYTES);
    let _ = writeln!(io::stderr(), "bytemark-review: warning: {message}");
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
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400, 7), "2000-02-29T00:00:00.007Z");
        assert_eq!(rfc3339(1_796_996_096, 999), "2026-12-11T13:34:56.999Z");
    }
}
