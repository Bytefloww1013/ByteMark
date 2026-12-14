//! The opt-in `telemetry-log` observer. It writes one JSON Lines trace file per review run:
//! one line for each run event, from `run_started` through `run_finished`, in sequence order.
//!
//! The kernel event bus removes every secret value it holds and bounds each text field before it
//! hands an event to an observer. This observer serializes the event it receives unchanged, so
//! the trace file has the same schema, redaction and text bounds as the event bus. The observer
//! is off by default and only runs when the operator opts in.
//!
//! The trace file is created with `create_new`, so an existing file or symlink at the path is
//! refused and never replaced. The binary checks that the path does not resolve inside the
//! reviewed repository before it constructs this observer.

use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;

use plugin_api::{API_VERSION, Level, Manifest, Observer, Plugin, PluginError, RunEvent};

pub const ID: &str = "telemetry-log";

/// The default file name of the trace in the review output directory.
pub const FILE_NAME: &str = "telemetry.jsonl";

pub struct TelemetryLog {
    manifest: Manifest,
    out: Mutex<Box<dyn Write + Send>>,
}

impl TelemetryLog {
    /// Creates the telemetry trace file at `path`.
    ///
    /// The file is created with `create_new`, so an existing regular file, directory or symlink
    /// is refused and the path is never replaced or followed. On Unix the new file has mode 0600.
    pub fn create(path: &Path) -> Result<Self, String> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(path)
            .map_err(|e| format!("cannot create the telemetry log {}: {e}", path.display()))?;
        Ok(Self::with_writer(Box::new(BufWriter::new(file))))
    }

    fn with_writer(out: Box<dyn Write + Send>) -> Self {
        TelemetryLog {
            manifest: Manifest::new(ID, API_VERSION, []),
            out: Mutex::new(out),
        }
    }
}

impl Plugin for TelemetryLog {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Observer for TelemetryLog {
    fn level(&self) -> Level {
        Level::Full
    }

    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
        let line = serde_json::to_string(event).map_err(|e| {
            PluginError::BadResult(format!("cannot encode the telemetry event: {e}"))
        })?;
        let mut out = self.out.lock().unwrap_or_else(|p| p.into_inner());
        writeln!(out, "{line}")
            .and_then(|()| out.flush())
            .map_err(|e| PluginError::Transient(format!("cannot write the telemetry log: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use plugin_api::{
        Event, EventError, Form, Point, RunStatus, Severity, Source, ToolStatus, Usage,
    };
    use plugin_api::{Finding, RunEvent};

    use super::*;

    struct Shared(std::sync::Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn scratch(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "bytemark-telemetry-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn event(event: Event) -> RunEvent {
        RunEvent::new("run-1", 1, "2026-12-14T00:00:00.000Z", event)
    }

    fn all_events() -> Vec<Event> {
        let finding = Finding::new("F1", "src/lib.rs", Severity::Low, "A title", "A summary");
        vec![
            Event::run_started(vec!["grants.env-allowlist.RUST_LOG".into()]),
            Event::plugin_loaded(
                Point::Observer,
                ID,
                API_VERSION,
                vec![],
                Form::BuiltIn,
                Source::BuiltIn,
            ),
            Event::skill_loaded("default", "blast-radius", Source::BuiltIn, None, 42),
            Event::request_sent_for(
                1,
                "opencode",
                Some("opencode/model".into()),
                Some("openai-chat".into()),
                1,
            ),
            Event::response_received_for(
                1,
                Some("opencode/model".into()),
                Some(1),
                None,
                Some(&Usage::new(Some(10), Some(2), Some(0.5))),
                7,
                None,
            ),
            Event::tool_called("c1", "read", Some(r#"{"path":"src/lib.rs"}"#.into())),
            Event::tool_result(
                "c1",
                ToolStatus::Ok,
                3,
                12,
                0,
                None,
                Some("file text".into()),
            ),
            Event::finding_produced(&finding, true),
            Event::run_finished(
                RunStatus::Ok,
                None,
                &Usage::new(Some(10), Some(2), Some(0.5)),
                1,
                BTreeMap::from([("schema".to_string(), 0)]),
            ),
        ]
    }

    #[test]
    fn subscribes_at_full_and_writes_one_json_line_per_event_in_order() {
        let out = std::sync::Arc::new(Mutex::new(Vec::new()));
        let log = TelemetryLog::with_writer(Box::new(Shared(out.clone())));
        assert_eq!(log.manifest().id, ID);
        assert!(log.manifest().effects.is_empty());
        assert_eq!(log.level(), Level::Full);

        let names: Vec<&str> = all_events().iter().map(Event::name).collect();
        for (i, event) in all_events().into_iter().enumerate() {
            log.on_event(&RunEvent::new(
                "run-1",
                (i + 1) as u64,
                "2026-12-14T00:00:00.000Z",
                event,
            ))
            .unwrap();
        }
        let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 9);
        for (i, line) in lines.iter().enumerate() {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(value["schema_version"], 1);
            assert_eq!(value["run_id"], "run-1");
            assert_eq!(value["seq"], (i + 1) as u64);
            assert_eq!(value["time"], "2026-12-14T00:00:00.000Z");
            assert_eq!(value["event"], names[i]);
        }
    }

    #[test]
    fn preserves_redacted_fields_and_absent_fields_from_the_bus() {
        let out = std::sync::Arc::new(Mutex::new(Vec::new()));
        let log = TelemetryLog::with_writer(Box::new(Shared(out.clone())));
        let mut called = Event::tool_called("c1", "read", Some("[REDACTED]".into()));
        if let Event::ToolCalled { arguments, .. } = &mut called {
            *arguments = Some(r#"{"path":"[REDACTED]"}"#.into());
        }
        let response = Event::response_received_for(
            1,
            None,
            Some(2),
            None,
            None,
            4,
            Some(EventError::new("transient", "failed: [REDACTED]")),
        );
        let mut seq = 0;
        for event in [called, response] {
            seq += 1;
            log.on_event(&RunEvent::new(
                "run-1",
                seq,
                "2026-12-14T00:00:00.000Z",
                event,
            ))
            .unwrap();
        }
        let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        assert!(
            text.contains(r#""arguments":"{\"path\":\"[REDACTED]\"}""#),
            "{text}"
        );
        assert!(
            text.contains(r#""error":{"class":"transient","message":"failed: [REDACTED]"}"#),
            "{text}"
        );
        assert!(!text.contains("dummy-secret"), "{text}");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines[1].get("input_tokens").is_none(), "{}", lines[1]);
    }

    #[test]
    fn creates_a_new_file_and_refuses_to_replace_an_existing_file() {
        let dir = scratch("existing");
        let path = dir.join(FILE_NAME);
        let log = TelemetryLog::create(&path).unwrap();
        log.on_event(&event(Event::run_started(vec![]))).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert_eq!(first.lines().count(), 1);

        let err = match TelemetryLog::create(&path) {
            Ok(_) => panic!("an existing telemetry file was replaced"),
            Err(err) => err,
        };
        assert!(err.contains("cannot create the telemetry log"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), first);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlink_without_touching_its_target() {
        use std::os::unix::fs::symlink;

        let dir = scratch("symlink");
        let target = dir.join("target.jsonl");
        fs::write(&target, "keep me\n").unwrap();
        let link = dir.join(FILE_NAME);
        symlink(&target, &link).unwrap();
        let err = match TelemetryLog::create(&link) {
            Ok(_) => panic!("a symlinked telemetry file was followed"),
            Err(err) => err,
        };
        assert!(err.contains("cannot create the telemetry log"), "{err}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep me\n");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_failure_returns_a_transient_error() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let log = TelemetryLog::with_writer(Box::new(Broken));
        let err = log
            .on_event(&event(Event::run_finished(
                RunStatus::Failed,
                Some("failed".into()),
                &Usage::default(),
                0,
                BTreeMap::new(),
            )))
            .unwrap_err();
        assert_eq!(err.class(), "transient");
        assert!(
            err.message().contains("cannot write the telemetry log"),
            "{err}"
        );
    }
}
