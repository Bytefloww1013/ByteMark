//! The `usage-log` observer. It writes one job log line for each provider attempt: the request
//! number, its tokens and cost, its duration and, for a failed attempt, the error class.
//!
//! A line holds numbers and the error class only, never model or provider text. A count that the
//! provider did not report is left off the line, never printed as zero. The observer reads
//! `summary` events, so the kernel builds no text fields for it.

use std::fmt::Write as _;
use std::io::Write;
use std::sync::Mutex;

use plugin_api::{API_VERSION, Event, Level, Manifest, Observer, Plugin, PluginError, RunEvent};

pub const ID: &str = "usage-log";

/// The start of every line that the observer writes.
pub const LINE_PREFIX: &str = "bytemark-review: usage:";

pub struct UsageLog {
    manifest: Manifest,
    out: Mutex<Box<dyn Write + Send>>,
}

impl UsageLog {
    /// A usage log that writes to `out`, the job log.
    pub fn new(out: Box<dyn Write + Send>) -> Self {
        UsageLog {
            manifest: Manifest::new(ID, API_VERSION, []),
            out: Mutex::new(out),
        }
    }
}

impl Plugin for UsageLog {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

/// The log line for one `response_received` event, or `None` for any other event.
pub fn line(event: &RunEvent) -> Option<String> {
    let Event::ResponseReceived {
        request,
        input_tokens,
        output_tokens,
        cached_input_tokens,
        cache_creation_input_tokens,
        reasoning_tokens,
        cost,
        duration_ms,
        error,
        ..
    } = &event.event
    else {
        return None;
    };
    let mut line = format!("{LINE_PREFIX} request={request}");
    if let Some(tokens) = input_tokens {
        let _ = write!(line, " input_tokens={tokens}");
    }
    if let Some(tokens) = output_tokens {
        let _ = write!(line, " output_tokens={tokens}");
    }
    if let Some(tokens) = cached_input_tokens {
        let _ = write!(line, " cached_input_tokens={tokens}");
    }
    if let Some(tokens) = cache_creation_input_tokens {
        let _ = write!(line, " cache_creation_input_tokens={tokens}");
    }
    if let Some(tokens) = reasoning_tokens {
        let _ = write!(line, " reasoning_tokens={tokens}");
    }
    if let Some(cost) = cost {
        let _ = write!(line, " cost_usd={cost}");
    }
    let _ = write!(line, " duration_ms={duration_ms}");
    if let Some(error) = error {
        let _ = write!(line, " error={}", error.class);
    }
    Some(line)
}

impl Observer for UsageLog {
    fn level(&self) -> Level {
        Level::Summary
    }

    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
        let Some(line) = line(event) else {
            return Ok(());
        };
        let mut out = self.out.lock().unwrap_or_else(|p| p.into_inner());
        writeln!(out, "{line}")
            .and_then(|()| out.flush())
            .map_err(|e| PluginError::Transient(format!("cannot write the job log: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_api::{EventError, Usage};
    use std::sync::Arc;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn event(event: Event) -> RunEvent {
        RunEvent::new("run", 1, "2026-12-13T00:00:00.000Z", event)
    }

    #[test]
    fn writes_one_line_per_response_and_nothing_else() {
        let out = Shared::default();
        let log = UsageLog::new(Box::new(out.clone()));
        let usage = Usage::new(Some(1200), Some(80), Some(0.0042));
        for e in [
            Event::request_sent(1, "fake", 1),
            Event::response_received(1, Some(&usage), 12, None),
            Event::request_sent(2, "fake", 2),
            Event::response_received(
                2,
                None,
                3,
                Some(EventError::new("transient", "the model text stays out")),
            ),
        ] {
            log.on_event(&event(e)).unwrap();
        }
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text,
            "bytemark-review: usage: request=1 input_tokens=1200 output_tokens=80 cost_usd=0.0042 duration_ms=12\n\
             bytemark-review: usage: request=2 duration_ms=3 error=transient\n"
        );
    }

    #[test]
    fn writes_cached_cache_creation_and_reasoning_tokens_and_omits_unreported_ones() {
        let out = Shared::default();
        let log = UsageLog::new(Box::new(out.clone()));
        let usage = Usage::new(Some(1200), Some(80), None)
            .with_cached_input_tokens(Some(900))
            .with_cache_creation_input_tokens(Some(150))
            .with_reasoning_tokens(Some(12));
        log.on_event(&event(Event::response_received(1, Some(&usage), 5, None)))
            .unwrap();
        log.on_event(&event(Event::response_received(
            2,
            Some(&Usage::new(Some(10), None, None)),
            2,
            None,
        )))
        .unwrap();
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text,
            "bytemark-review: usage: request=1 input_tokens=1200 output_tokens=80 cached_input_tokens=900 cache_creation_input_tokens=150 reasoning_tokens=12 duration_ms=5\n\
             bytemark-review: usage: request=2 input_tokens=10 duration_ms=2\n"
        );
    }

    #[test]
    fn a_log_that_cannot_be_written_returns_an_error() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = UsageLog::new(Box::new(Broken));
        let err = log
            .on_event(&event(Event::response_received(1, None, 0, None)))
            .unwrap_err();
        assert!(err.message().contains("cannot write the job log"), "{err}");
    }
}
