//! Redacted Markdown attempt table for job step summaries.

use std::fmt::Write as _;

use crate::config::escape;
use crate::secrets::{Secrets, clean_text};

/// Maximum bytes kept for one attempt detail cell after secret redaction.
const DETAIL_LIMIT_BYTES: usize = 256;

/// One provider attempt recorded during a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptRecord {
    pub attempt: u32,
    pub model: String,
    pub turn: u32,
    pub outcome: String,
    pub http_status: Option<u16>,
    pub moved_to: Option<String>,
    pub detail: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub duration_ms: u64,
}

/// Formats `attempts` as a Markdown table with every dynamic field redacted through `secrets`.
/// Returns an empty string when `attempts` is empty.
pub fn render_attempt_table(attempts: &[AttemptRecord], secrets: &Secrets) -> String {
    if attempts.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "### Model attempts\n\n\
         | Attempt | Model | Turn | Outcome | HTTP status | Detail / Moved to | Tokens / Duration |\n\
         | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for row in attempts {
        let model = sanitize_cell(&row.model, secrets);
        let outcome = sanitize_cell(&row.outcome, secrets);
        let status = row
            .http_status
            .map_or_else(|| "-".to_string(), |s| s.to_string());
        let detail = format_detail(row, secrets);
        let tokens_duration = format_tokens_duration(row);
        let _ = writeln!(
            out,
            "| {} | `{model}` | {} | {outcome} | {status} | {detail} | {tokens_duration} |",
            row.attempt, row.turn
        );
    }
    secrets.redact(&out).into_owned()
}

fn format_detail(row: &AttemptRecord, secrets: &Secrets) -> String {
    match (&row.moved_to, &row.detail) {
        (Some(next), Some(detail)) if !detail.is_empty() => {
            let next = sanitize_cell(next, secrets);
            let detail = sanitize_cell(detail, secrets);
            format!("moved to `{next}`: {detail}")
        }
        (Some(next), _) => {
            let next = sanitize_cell(next, secrets);
            format!("moved to `{next}`")
        }
        (None, Some(detail)) if !detail.is_empty() => sanitize_cell(detail, secrets),
        (None, _) => "-".to_string(),
    }
}

fn format_tokens_duration(row: &AttemptRecord) -> String {
    let mut parts = Vec::new();
    match (row.input_tokens, row.output_tokens) {
        (Some(i), Some(o)) => parts.push(format!("{i} in / {o} out")),
        (Some(i), None) => parts.push(format!("{i} in")),
        (None, Some(o)) => parts.push(format!("{o} out")),
        (None, None) => {}
    }
    if let Some(tokens) = row.cached_input_tokens {
        parts.push(format!("cached_input_tokens={tokens}"));
    }
    if let Some(tokens) = row.cache_creation_input_tokens {
        parts.push(format!("cache_creation_input_tokens={tokens}"));
    }
    if let Some(tokens) = row.reasoning_tokens {
        parts.push(format!("reasoning_tokens={tokens}"));
    }
    parts.push(format!("{}ms", row.duration_ms));
    parts.join(", ")
}

fn sanitize_cell(raw: &str, secrets: &Secrets) -> String {
    let escaped = escape(raw);
    let (redacted, _) = clean_text(secrets, &escaped, DETAIL_LIMIT_BYTES);
    redacted.replace('|', "\\|").replace('`', "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_redacted_markdown_table_and_escapes_pipes_and_control_chars() {
        let secret = "dummy-summary-secret-61";
        let secrets = Secrets::new([secret.to_string()]);
        let rows = vec![
            AttemptRecord {
                attempt: 1,
                model: "opencode/glm-5.3".into(),
                turn: 1,
                outcome: "auth".into(),
                http_status: Some(401),
                moved_to: Some("opencode-go/glm-5.3".into()),
                detail: Some(format!("unauthorized | {secret}\nline2")),
                input_tokens: Some(40),
                output_tokens: None,
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                reasoning_tokens: None,
                duration_ms: 12,
            },
            AttemptRecord {
                attempt: 1,
                model: "opencode-go/glm-5.3".into(),
                turn: 1,
                outcome: "ok".into(),
                http_status: None,
                moved_to: None,
                detail: None,
                input_tokens: Some(100),
                output_tokens: Some(25),
                cached_input_tokens: Some(600),
                cache_creation_input_tokens: Some(80),
                reasoning_tokens: Some(5),
                duration_ms: 34,
            },
        ];
        let table = render_attempt_table(&rows, &secrets);
        assert!(!table.contains(secret), "{table}");
        assert!(table.contains("[REDACTED]"), "{table}");
        assert!(table.contains("moved to `opencode-go/glm-5.3`"), "{table}");
        assert!(
            table.contains("unauthorized \\| [REDACTED]\\nline2"),
            "{table}"
        );
        assert!(
            table.contains("| 1 | `opencode/glm-5.3` | 1 | auth | 401 |"),
            "{table}"
        );
        assert!(
            table.contains(
                "| 1 | `opencode-go/glm-5.3` | 1 | ok | - | - | 100 in / 25 out, cached_input_tokens=600, cache_creation_input_tokens=80, reasoning_tokens=5, 34ms |"
            ),
            "{table}"
        );
        assert!(
            table.contains("40 in, 12ms |"),
            "unreported cached counts stay off the row: {table}"
        );
    }

    #[test]
    fn empty_attempts_returns_empty_string() {
        assert_eq!(render_attempt_table(&[], &Secrets::default()), "");
    }
}
