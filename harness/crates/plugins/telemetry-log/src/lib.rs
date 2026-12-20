//! The opt-in `telemetry-log` observer. It writes one JSON Lines trace file per review run:
//! one line for each run event, from `run_started` through `run_finished`, in sequence order.
//!
//! The kernel event bus removes every secret value it holds and bounds each text field before it
//! hands an event to an observer. This observer subscribes at the level the operator picks
//! (`full` unless config says `summary`), so at `summary` the kernel builds no tool arguments,
//! tool results or finding text at all. Before it writes an event, the observer:
//!
//! - redacts again, with the token patterns in [`redact`], for secrets the kernel never held;
//! - at `full`, records in `run_finished.skills_applied` which loaded skills the run shows the
//!   model applied (see [`skill_named`]);
//! - keeps the file within its cap: it drops text fields first, then whole events, and ends the
//!   file with a `trace_capped` line that counts the drops. With no drop, no such line is
//!   written, so a trace under its cap is the same as before the cap existed.
//!
//! The trace file is created with `create_new`, so an existing file or symlink at the path is
//! refused and never replaced. The binary checks that the path does not resolve inside the
//! reviewed repository before it constructs this observer.

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;

use plugin_api::{
    API_VERSION, EVENT_SCHEMA_VERSION, Event, Level, Manifest, Observer, Plugin, PluginError,
    RunEvent, SkillApplied,
};

pub const ID: &str = "telemetry-log";

/// The default file name of the trace in the review output directory.
pub const FILE_NAME: &str = "telemetry.jsonl";

/// The name of the line that ends a trace from which the cap dropped text or events.
pub const TRACE_CAPPED: &str = "trace_capped";

/// Events other than `run_finished` stop this many bytes before the cap, so the `run_finished`
/// line and the `trace_capped` line still fit after the trace fills.
const END_RESERVE_BYTES: u64 = 16 * 1024;

/// `run_finished` stops this many bytes before the cap, so the `trace_capped` line still fits.
const CAPPED_LINE_RESERVE_BYTES: u64 = 512;

/// The most `evidence` entries that one skill keeps in `skills_applied`.
pub const SKILL_EVIDENCE_LIMIT: usize = 8;

/// The text that replaces each secret the writer finds.
const REDACTED: &str = "[REDACTED]";

pub struct TelemetryLog {
    manifest: Manifest,
    level: Level,
    max_file_bytes: u64,
    writer: Mutex<Writer>,
}

struct Writer {
    out: Box<dyn Write + Send>,
    written: u64,
    /// Set once an event did not fit whole. Every later event then goes without its text.
    text_dropping: bool,
    events_text_dropped: u64,
    events_dropped: u64,
    /// Each loaded skill, in load order, with the `seq` of each event that names it.
    skills: Vec<(String, Vec<u64>)>,
}

impl TelemetryLog {
    /// Creates the telemetry trace file at `path`. The observer subscribes at `level`, and the
    /// file never grows past `max_file_bytes`.
    ///
    /// The file is created with `create_new`, so an existing regular file, directory or symlink
    /// is refused and the path is never replaced or followed. On Unix the new file has mode 0600.
    pub fn create(path: &Path, level: Level, max_file_bytes: u64) -> Result<Self, String> {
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
        Ok(Self::with_writer(
            Box::new(BufWriter::new(file)),
            level,
            max_file_bytes,
        ))
    }

    fn with_writer(out: Box<dyn Write + Send>, level: Level, max_file_bytes: u64) -> Self {
        TelemetryLog {
            manifest: Manifest::new(ID, API_VERSION, []),
            level,
            max_file_bytes,
            writer: Mutex::new(Writer {
                out,
                written: 0,
                text_dropping: false,
                events_text_dropped: 0,
                events_dropped: 0,
                skills: Vec::new(),
            }),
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
        self.level
    }

    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
        let mut event = event.clone();
        event.event.for_each_text(&mut |_, text| {
            if let Some(clean) = redact(text) {
                *text = clean;
            }
        });
        let mut writer = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        if self.level >= Level::Full {
            writer.note_skills(&mut event);
        }
        let last = matches!(event.event, Event::RunFinished { .. });
        let reserve = if last {
            CAPPED_LINE_RESERVE_BYTES
        } else {
            END_RESERVE_BYTES
        };
        writer.write_within(&event, self.max_file_bytes.saturating_sub(reserve))?;
        if last && writer.events_text_dropped + writer.events_dropped > 0 {
            writer.write_capped_line(&event, self.max_file_bytes)?;
        }
        Ok(())
    }
}

impl Writer {
    /// Records the skills that `event` loads or names, and fills `skills_applied` on
    /// `run_finished` when the run loaded a skill. Only at `full`, where the kernel fills the
    /// text that names a skill.
    fn note_skills(&mut self, event: &mut RunEvent) {
        let seq = event.seq;
        let texts: Vec<&str> = match &event.event {
            Event::SkillLoaded { skill, .. } => {
                if !self.skills.iter().any(|(name, _)| name == skill) {
                    self.skills.push((skill.clone(), Vec::new()));
                }
                Vec::new()
            }
            Event::ToolCalled { arguments, .. } => arguments.iter().map(String::as_str).collect(),
            Event::FindingProduced {
                title,
                summary,
                evidence,
                ..
            } => std::iter::once(title)
                .chain(summary)
                .chain(evidence.iter().flatten())
                .map(String::as_str)
                .collect(),
            _ => Vec::new(),
        };
        for (skill, evidence) in &mut self.skills {
            if evidence.len() < SKILL_EVIDENCE_LIMIT
                && texts.iter().any(|text| skill_named(text, skill))
            {
                evidence.push(seq);
            }
        }
        if let Event::RunFinished { skills_applied, .. } = &mut event.event
            && !self.skills.is_empty()
        {
            *skills_applied = Some(
                self.skills
                    .iter()
                    .map(|(skill, evidence)| SkillApplied::new(skill.clone(), evidence.clone()))
                    .collect(),
            );
        }
    }

    /// Writes `event` whole if it fits within `limit` bytes of file, else without its text fields
    /// if that fits, else drops it. Once one event did not fit whole, every later event goes
    /// without its text, so text always goes before whole events.
    fn write_within(&mut self, event: &RunEvent, limit: u64) -> Result<(), PluginError> {
        let whole = encode(event)?;
        // `run_finished` keeps `skills_applied` whenever it fits whole, even after earlier events
        // lost their text, because the reserve before the cap is kept for it.
        let finishing = matches!(event.event, Event::RunFinished { .. });
        if (!self.text_dropping || finishing) && self.fits(&whole, limit) {
            return self.write_line(&whole);
        }
        self.text_dropping = true;
        let summary = encode(&summary_of(event))?;
        let had_text = summary != whole;
        if self.fits(&summary, limit) {
            if had_text {
                self.events_text_dropped += 1;
            }
            return self.write_line(&summary);
        }
        self.events_dropped += 1;
        Ok(())
    }

    /// Ends a capped trace with one line that counts the drops. The line carries the envelope of
    /// the last event, with the next `seq`, so a reader can check it like any other line.
    fn write_capped_line(&mut self, last: &RunEvent, cap: u64) -> Result<(), PluginError> {
        let line = format!(
            r#"{{"schema_version":{},"run_id":{},"seq":{},"time":{},"event":"{TRACE_CAPPED}","max_file_bytes":{cap},"events_text_dropped":{},"events_dropped":{}}}"#,
            EVENT_SCHEMA_VERSION,
            json_string(&last.run_id),
            last.seq + 1,
            json_string(&last.time),
            self.events_text_dropped,
            self.events_dropped,
        );
        if self.fits(&line, cap) {
            self.write_line(&line)?;
        }
        Ok(())
    }

    /// Whether `line` and its newline fit within `limit` bytes.
    fn fits(&self, line: &str, limit: u64) -> bool {
        self.written + (line.len() as u64) < limit
    }

    fn write_line(&mut self, line: &str) -> Result<(), PluginError> {
        writeln!(self.out, "{line}")
            .and_then(|()| self.out.flush())
            .map_err(|e| PluginError::Transient(format!("cannot write the telemetry log: {e}")))?;
        self.written += line.len() as u64 + 1;
        Ok(())
    }
}

fn encode(event: &RunEvent) -> Result<String, PluginError> {
    serde_json::to_string(event)
        .map_err(|e| PluginError::BadResult(format!("cannot encode the telemetry event: {e}")))
}

fn json_string(value: &str) -> String {
    serde_json::Value::String(value.to_string()).to_string()
}

/// The event without its `full`-only fields, with `text_cut` limited to the fields it keeps.
fn summary_of(full: &RunEvent) -> RunEvent {
    let mut summary = full.clone();
    summary.event = full.event.to_summary();
    let mut kept = BTreeSet::new();
    summary.event.for_each_text(&mut |name, _| {
        kept.insert(name.to_string());
    });
    summary.text_cut.retain(|name, _| kept.contains(name));
    summary
}

/// Whether `text` names `skill` as a whole word: the name, in any ASCII case, with no letter,
/// digit, `_` or `-` right before or after it. So `blast-radius` is named in
/// `skills/blast-radius/scan-results/a.ndjson` and in "per the Blast-Radius skill", and not in
/// `blast-radius-2`.
pub fn skill_named(text: &str, skill: &str) -> bool {
    if skill.is_empty() || text.len() < skill.len() {
        return false;
    }
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let text = text.as_bytes();
    let skill = skill.as_bytes();
    (0..=text.len() - skill.len()).any(|start| {
        let end = start + skill.len();
        text[start..end].eq_ignore_ascii_case(skill)
            && (start == 0 || !word(text[start - 1]))
            && (end == text.len() || !word(text[end]))
    })
}

/// Replaces each secret that `text` holds in a known token shape with `[REDACTED]`. Returns
/// `None` when it finds none.
///
/// These are secrets the kernel may never have held, such as a key that a repository file or a
/// tool result quotes. The shapes: GitHub tokens (`ghp_`, `gho_`, `ghu_`, `ghs_` and `ghr_` with
/// 20 or more letters and digits, and `github_pat_`, as `collect-logs` matches them), AWS access
/// key ids (`AKIA` or `ASIA` and 16 capitals or digits), Google API keys (`AIza` and 35 more),
/// Slack tokens (`xoxa-`, `xoxb-`, `xoxo-`, `xoxp-`, `xoxr-` and `xoxs-`), provider API keys
/// (`sk-` and 20 or more letters, digits, `_` or `-`), the token after `Bearer `, and PEM private
/// key blocks.
pub fn redact(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        match secret_at(bytes, i) {
            Some((start, end)) => {
                out.push_str(&text[copied..start]);
                out.push_str(REDACTED);
                copied = end;
                i = end;
            }
            None => i += 1,
        }
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&text[copied..]);
    Some(out)
}

/// The byte span of a secret that starts its match at `i`, if any. Every span starts and ends
/// at an ASCII byte, so it is a valid `str` range.
fn secret_at(b: &[u8], i: usize) -> Option<(usize, usize)> {
    let alnum = |c: u8| c.is_ascii_alphanumeric();
    let key_char = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'-';
    let run = |from: usize, ok: &dyn Fn(u8) -> bool| {
        b[from.min(b.len())..]
            .iter()
            .take_while(|&&c| ok(c))
            .count()
    };
    let at = |prefix: &[u8]| b[i..].starts_with(prefix);
    let starts_word = i == 0 || !key_char(b[i - 1]);

    if at(b"-----BEGIN ") {
        // The label ends at the next `-----`. Only a private key label counts. The block ends
        // after its `-----END ...-----` line, or at the end of the text when the bound cut it.
        let rest = text_from(b, i);
        let label_end = 11 + rest[11..].find("-----").filter(|&n| n <= 40)?;
        if !rest[11..label_end].ends_with("PRIVATE KEY") {
            return None;
        }
        let body = label_end + 5;
        let end = rest[body..]
            .find("-----END ")
            .and_then(|n| {
                let footer = body + n + 9;
                rest[footer..].find("-----").map(|m| footer + m + 5)
            })
            .unwrap_or(rest.len());
        return Some((i, i + end));
    }
    if !starts_word {
        return None;
    }
    for prefix in [b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_"] {
        if at(prefix) {
            let n = run(i + 4, &alnum);
            return (n >= 20).then_some((i, i + 4 + n));
        }
    }
    if at(b"github_pat_") {
        let n = run(i + 11, &|c| c.is_ascii_alphanumeric() || c == b'_');
        return (n >= 1).then_some((i, i + 11 + n));
    }
    if at(b"AKIA") || at(b"ASIA") {
        let n = run(i + 4, &|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        return (n == 16 && !b.get(i + 20).is_some_and(|&c| alnum(c))).then_some((i, i + 20));
    }
    if at(b"AIza") {
        let n = run(i + 4, &key_char);
        return (n == 35).then_some((i, i + 39));
    }
    if at(b"xox")
        && b.get(i + 4) == Some(&b'-')
        && b.get(i + 3).is_some_and(|c| b"abopsr".contains(c))
    {
        let n = run(i + 5, &|c| c.is_ascii_alphanumeric() || c == b'-');
        return (n >= 10).then_some((i, i + 5 + n));
    }
    if at(b"sk-") {
        let n = run(i + 3, &key_char);
        return (n >= 20).then_some((i, i + 3 + n));
    }
    if at(b"Bearer ") {
        let n = run(i + 7, &|c| {
            c.is_ascii_alphanumeric() || b"._~+/=-".contains(&c)
        });
        return (n >= 20).then_some((i + 7, i + 7 + n));
    }
    None
}

fn text_from(b: &[u8], i: usize) -> &str {
    // `i` is at an ASCII byte, so the rest is valid UTF-8.
    std::str::from_utf8(&b[i..]).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use plugin_api::{
        Event, EventError, Form, Point, RunStatus, Severity, Source, ToolStatus, Usage,
    };
    use plugin_api::{Finding, RunEvent};
    use serde_json::Value;

    use super::*;

    const BIG: u64 = 20 * 1024 * 1024;

    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Capture {
        log: TelemetryLog,
        out: Arc<Mutex<Vec<u8>>>,
    }

    impl Capture {
        fn new(level: Level, max_file_bytes: u64) -> Self {
            let out = Arc::new(Mutex::new(Vec::new()));
            let log =
                TelemetryLog::with_writer(Box::new(Shared(out.clone())), level, max_file_bytes);
            Capture { log, out }
        }

        /// Sends each event with the next `seq`, from 1.
        fn send(&self, events: impl IntoIterator<Item = Event>) {
            for (i, event) in events.into_iter().enumerate() {
                self.log
                    .on_event(&RunEvent::new(
                        "run-1",
                        (i + 1) as u64,
                        "2026-12-14T00:00:00.000Z",
                        event,
                    ))
                    .unwrap();
            }
        }

        fn text(&self) -> String {
            String::from_utf8(self.out.lock().unwrap().clone()).unwrap()
        }

        fn lines(&self) -> Vec<Value> {
            self.text()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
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

    fn finished() -> Event {
        Event::run_finished(
            RunStatus::Ok,
            None,
            &Usage::new(Some(10), Some(2), Some(0.5)),
            1,
            BTreeMap::from([("schema".to_string(), 0)]),
        )
    }

    fn result_with(call: &str, text: String) -> Event {
        let bytes = text.len() as u64;
        Event::tool_result(call, ToolStatus::Ok, 3, bytes, 0, None, Some(text))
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
            result_with("c1", "file text".into()),
            Event::finding_produced(&finding, true),
            finished(),
        ]
    }

    #[test]
    fn subscribes_at_the_level_it_was_given() {
        assert_eq!(Capture::new(Level::Full, BIG).log.level(), Level::Full);
        assert_eq!(
            Capture::new(Level::Summary, BIG).log.level(),
            Level::Summary
        );
    }

    #[test]
    fn writes_one_json_line_per_event_in_order() {
        let capture = Capture::new(Level::Full, BIG);
        assert_eq!(capture.log.manifest().id, ID);
        assert!(capture.log.manifest().effects.is_empty());

        let names: Vec<&str> = all_events().iter().map(Event::name).collect();
        capture.send(all_events());
        let lines = capture.lines();
        assert_eq!(lines.len(), 9);
        for (i, value) in lines.iter().enumerate() {
            assert_eq!(value["schema_version"], 1);
            assert_eq!(value["run_id"], "run-1");
            assert_eq!(value["seq"], (i + 1) as u64);
            assert_eq!(value["time"], "2026-12-14T00:00:00.000Z");
            assert_eq!(value["event"], names[i]);
        }
    }

    #[test]
    fn preserves_redacted_fields_and_absent_fields_from_the_bus() {
        let capture = Capture::new(Level::Full, BIG);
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
        capture.send([called, response]);
        let text = capture.text();
        assert!(
            text.contains(r#""arguments":"{\"path\":\"[REDACTED]\"}""#),
            "{text}"
        );
        assert!(
            text.contains(r#""error":{"class":"transient","message":"failed: [REDACTED]"}"#),
            "{text}"
        );
        assert!(!text.contains("dummy-secret"), "{text}");
        assert!(capture.lines()[1].get("input_tokens").is_none());
    }

    #[test]
    fn redacts_token_shapes_the_kernel_never_held() {
        let planted = [
            format!("ghp_{}", "A1".repeat(18)),
            format!("github_pat_{}", "x9_".repeat(20)),
            format!("AKIA{}", "Z7".repeat(8)),
            format!("AIza{}", "k_-".repeat(11) + "ab"),
            format!("xoxb-{}", "1234-abcd".repeat(3)),
            format!("sk-ant-api03-{}", "q".repeat(40)),
        ];
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAA\n-----END OPENSSH PRIVATE KEY-----";
        let bearer = format!("Bearer {}", "t0k.".repeat(8));
        let quoted = format!(
            "config: {} | {pem} | curl -H 'Authorization: {bearer}' | done",
            planted.join(" ")
        );
        let capture = Capture::new(Level::Full, BIG);
        capture.send([
            Event::tool_called(
                "c1",
                "read",
                Some(format!(r#"{{"note":"{}"}}"#, planted[0])),
            ),
            result_with("c1", quoted),
            Event::run_finished(
                RunStatus::Failed,
                Some(format!("failed with {}", planted[5])),
                &Usage::default(),
                0,
                BTreeMap::new(),
            ),
        ]);
        let text = capture.text();
        for secret in &planted {
            assert!(!text.contains(secret.as_str()), "{secret} in {text}");
        }
        assert!(!text.contains("b3BlbnNzaC1rZXktdjEAAAA"), "{text}");
        assert!(!text.contains("t0k.t0k."), "{text}");
        let lines = capture.lines();
        assert_eq!(lines[0]["arguments"], r#"{"note":"[REDACTED]"}"#);
        assert_eq!(
            lines[1]["result"],
            "config: [REDACTED] [REDACTED] [REDACTED] [REDACTED] [REDACTED] [REDACTED] | \
             [REDACTED] | curl -H 'Authorization: Bearer [REDACTED]' | done"
        );
        assert_eq!(lines[2]["error"], "failed with [REDACTED]");
    }

    #[test]
    fn redaction_keeps_text_that_only_looks_like_a_token() {
        for text in [
            "plain text with no secret",
            "ghp_short123",
            "a task-list-with-a-very-long-name-here",
            "AKIAIOSFODNN7EXAMPL",
            "notghp_ABCDEFGHIJKLMNOPQRSTUVWX",
            "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
            "Bearer short",
            "github_pat_",
            "ünïcode ghp_ and sk- stay",
        ] {
            assert_eq!(redact(text), None, "{text}");
        }
        assert_eq!(
            redact("key=AKIAIOSFODNN7EXAMPLE;").as_deref(),
            Some("key=[REDACTED];")
        );
        assert_eq!(
            redact("é ghp_ABCDEFGHIJKLMNOPQRSTUVWX é").as_deref(),
            Some("é [REDACTED] é")
        );
        assert_eq!(
            redact("-----BEGIN RSA PRIVATE KEY-----\\nMIIE cut by the bound").as_deref(),
            Some("[REDACTED]")
        );
    }

    #[test]
    fn a_trace_under_its_cap_is_written_whole_with_no_capped_line() {
        let capture = Capture::new(Level::Full, 64 * 1024);
        capture.send(all_events());
        let lines = capture.lines();
        assert_eq!(lines.len(), 9);
        assert_eq!(lines.last().unwrap()["event"], "run_finished");
        assert!(capture.text().lines().all(|l| !l.contains(TRACE_CAPPED)));
    }

    #[test]
    fn the_cap_drops_text_first_then_whole_events_and_counts_the_drops() {
        let cap = 40 * 1024;
        let capture = Capture::new(Level::Full, cap);
        let mut events = vec![Event::run_started(vec![])];
        for i in 0..60 {
            events.push(result_with(&format!("c{i}"), "x".repeat(1024)));
        }
        events.push(finished());
        let sent = events.len() as u64;
        capture.send(events);

        let text = capture.text();
        assert!(text.len() as u64 <= cap, "{} > {cap}", text.len());
        let lines = capture.lines();
        let capped = lines.last().unwrap();
        assert_eq!(capped["event"], TRACE_CAPPED);
        assert_eq!(capped["schema_version"], 1);
        assert_eq!(capped["run_id"], "run-1");
        assert_eq!(capped["seq"], sent + 1);
        assert_eq!(capped["max_file_bytes"], cap);
        let finished = &lines[lines.len() - 2];
        assert_eq!(finished["event"], "run_finished");
        assert_eq!(finished["seq"], sent);

        // Text goes first: once one event lost its text, no later event keeps any.
        let results: Vec<&Value> = lines
            .iter()
            .filter(|l| l["event"] == "tool_result")
            .collect();
        let first_cut = results
            .iter()
            .position(|l| l.get("result").is_none())
            .unwrap();
        assert!(first_cut > 0);
        assert!(
            results[first_cut..]
                .iter()
                .all(|l| l.get("result").is_none())
        );
        assert_eq!(
            capped["events_text_dropped"],
            (results.len() - first_cut) as u64
        );

        // Then whole events: the count matches the `seq` numbers missing from the file.
        let written = (lines.len() - 1) as u64;
        assert!(sent > written, "the test must reach the second stage");
        assert_eq!(capped["events_dropped"], sent - written);
    }

    #[test]
    fn run_finished_keeps_skills_applied_after_the_cap_drops_text() {
        let capture = Capture::new(Level::Full, 40 * 1024);
        let mut events = vec![
            Event::run_started(vec![]),
            Event::skill_loaded("default", "blast-radius", Source::BuiltIn, None, 42),
            Event::tool_called(
                "c0",
                "read",
                Some(r#"{"path":"blast-radius/notes.md"}"#.into()),
            ),
        ];
        for i in 1..60 {
            events.push(result_with(&format!("c{i}"), "x".repeat(1024)));
        }
        events.push(finished());
        capture.send(events);

        let lines = capture.lines();
        assert_eq!(lines.last().unwrap()["event"], TRACE_CAPPED);
        let finished = &lines[lines.len() - 2];
        assert_eq!(finished["event"], "run_finished");
        assert_eq!(
            finished["skills_applied"],
            serde_json::json!([{"skill": "blast-radius", "applied": true, "evidence": [3]}])
        );
        let cut = lines
            .iter()
            .filter(|l| l["event"] == "tool_result" && l.get("result").is_none())
            .count() as u64;
        assert!(cut > 0, "the test must reach the text-dropping stage");
        assert_eq!(lines.last().unwrap()["events_text_dropped"], cut);
    }

    #[test]
    fn the_file_never_passes_its_cap() {
        for cap in [16 * 1024, 17 * 1024, 20_000, 33 * 1024, 64 * 1024] {
            for size in [0, 100, 1000, 4096] {
                let capture = Capture::new(Level::Full, cap);
                let mut events = vec![Event::run_started(vec![])];
                for i in 0..40 {
                    events.push(result_with(&format!("c{i}"), "y".repeat(size)));
                }
                let mut last = finished();
                if let Event::RunFinished { error, .. } = &mut last {
                    *error = Some("e".repeat(size));
                }
                events.push(last);
                capture.send(events);
                let len = capture.text().len() as u64;
                assert!(len <= cap, "cap {cap}, size {size}: wrote {len}");
            }
        }
    }

    #[test]
    fn records_which_loaded_skills_the_run_shows_were_applied() {
        let mut finding = Finding::new(
            "F1",
            "src/lib.rs",
            Severity::Low,
            "A title",
            "Per the Blast-Radius skill, this reaches the parser.",
        );
        finding.evidence = Some(vec!["merge-risk-2 is not a skill".into()]);
        let events = || {
            vec![
                Event::skill_loaded("default", "blast-radius", Source::BuiltIn, None, 42),
                Event::skill_loaded("default", "merge-risk", Source::BuiltIn, None, 7),
                Event::skill_loaded("sub", "blast-radius", Source::BuiltIn, None, 42),
                Event::tool_called(
                    "c1",
                    "scan-read",
                    Some(r#"{"path":"blast-radius/scan-results/a.ndjson"}"#.into()),
                ),
                Event::tool_called("c2", "read", Some(r#"{"path":"src/lib.rs"}"#.into())),
                Event::finding_produced(&finding, true),
                finished(),
            ]
        };
        let capture = Capture::new(Level::Full, BIG);
        capture.send(events());
        let lines = capture.lines();
        let last = lines.last().unwrap();
        assert_eq!(
            last["skills_applied"],
            serde_json::json!([
                {"skill": "blast-radius", "applied": true, "evidence": [4, 6]},
                {"skill": "merge-risk", "applied": false, "evidence": []}
            ])
        );

        // At `summary` the kernel sends no text that could name a skill, so the field is absent.
        let summary = Capture::new(Level::Summary, BIG);
        summary.send(events().iter().map(Event::to_summary));
        assert!(
            summary
                .lines()
                .last()
                .unwrap()
                .get("skills_applied")
                .is_none()
        );
    }

    #[test]
    fn skill_evidence_keeps_at_most_the_limit() {
        let capture = Capture::new(Level::Full, BIG);
        let mut events = vec![Event::skill_loaded(
            "default",
            "docs-drift",
            Source::BuiltIn,
            None,
            1,
        )];
        for i in 0..20 {
            events.push(Event::tool_called(
                format!("c{i}"),
                "read",
                Some(r#"{"path":"docs-drift/SKILL.md"}"#.into()),
            ));
        }
        events.push(finished());
        capture.send(events);
        let last = capture.lines().pop().unwrap();
        let evidence = last["skills_applied"][0]["evidence"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(evidence, SKILL_EVIDENCE_LIMIT);
    }

    #[test]
    fn skill_named_matches_whole_words_in_any_case() {
        assert!(skill_named("skills/blast-radius/SKILL.md", "blast-radius"));
        assert!(skill_named("Per BLAST-RADIUS.", "blast-radius"));
        assert!(skill_named("blast-radius", "blast-radius"));
        assert!(!skill_named("blast-radius-2", "blast-radius"));
        assert!(!skill_named("my-blast-radius", "blast-radius"));
        assert!(!skill_named("blast_radius", "blast-radius"));
        assert!(!skill_named("anything", ""));
        assert!(!skill_named("short", "longer-name"));
    }

    #[test]
    fn creates_a_new_file_and_refuses_to_replace_an_existing_file() {
        let dir = scratch("existing");
        let path = dir.join(FILE_NAME);
        let log = TelemetryLog::create(&path, Level::Full, BIG).unwrap();
        log.on_event(&event(Event::run_started(vec![]))).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert_eq!(first.lines().count(), 1);

        let err = match TelemetryLog::create(&path, Level::Full, BIG) {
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
        let err = match TelemetryLog::create(&link, Level::Full, BIG) {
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
        let log = TelemetryLog::with_writer(Box::new(Broken), Level::Full, BIG);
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
