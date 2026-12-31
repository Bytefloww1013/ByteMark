//! Pure scan status rendering shared by the prompt and the review comment.
//!
//! Wording and bounds mirror `bytemark/scans.py` so both languages render the same grade, status
//! detail, prompt line and review row and block.

use std::path::Path;

use super::{ScanRecords, ScanStatus};

/// Maximum characters kept from a sanitized scan reason, matching `scans.REASON_MAX_LEN`.
const MAX_REASON_CHARS: usize = 200;

/// Maximum characters kept from a scan skill or scan label in the review block, matching
/// `scans.MAX_SCAN_LABEL_CHARS`.
pub const MAX_SCAN_LABEL_CHARS: usize = 64;

/// Maximum characters kept in one review status line, matching `scans.MAX_SCAN_STATUS_LINE_CHARS`.
pub const MAX_SCAN_STATUS_LINE_CHARS: usize = 512;

/// Maximum partial or failed entries listed in the review block, matching
/// `scans.MAX_SCAN_STATUS_LINES`.
pub const MAX_SCAN_STATUS_LINES: usize = 20;

/// Maximum characters in the review block, matching `scans.MAX_SCAN_STATUS_BLOCK_CHARS`.
pub const MAX_SCAN_STATUS_BLOCK_CHARS: usize = 4096;

/// Marker appended when a label or status line exceeds its character bound, matching
/// `scans.SCAN_TRUNCATION_MARKER`.
pub const SCAN_TRUNCATION_MARKER: &str = "... [truncated]";

/// Line appended to the prompt and the review block when the scan phase did not finish.
pub(super) const SCAN_PHASE_INCOMPLETE_LINE: &str = "- The scan phase did not finish.";

/// Review row text when the scan phase did not finish.
const SCAN_PHASE_INCOMPLETE_TEXT: &str = "scan phase did not finish";

/// Review block heading, without its surrounding newlines.
const SCAN_GRADES_HEADER: &str = "**Scan grades** (recorded by ByteMark before the model ran):";

/// Derives the scan grade (`complete`, `partial` or `failed`) exactly as `scans.derive_grade`.
pub fn derive_grade(status: &ScanStatus) -> &'static str {
    let reason = sanitize_reason(&status.reason);
    derive_grade_from(&status.outcome, &reason, status.records)
}

fn derive_grade_from(outcome: &str, reason: &str, records: ScanRecords) -> &'static str {
    if outcome == "ok"
        && reason.is_empty()
        && records.shortened == 0
        && records.over_budget == 0
        && records.oversize == 0
        && records.invalid == 0
    {
        return "complete";
    }
    if outcome != "ok" && records.kept == 0 {
        return "failed";
    }
    "partial"
}

/// Formats one status detail sentence exactly as `scans.format_status_detail`.
pub fn format_status_detail(status: &ScanStatus) -> String {
    let reason = sanitize_reason(&status.reason);
    let grade = derive_grade_from(&status.outcome, &reason, status.records);
    if grade == "complete" {
        return "complete.".to_string();
    }
    let mut parts = vec![format!("{grade}.")];
    match status.outcome.as_str() {
        "timeout" => parts.push(format!("Timed out after {}s.", status.seconds)),
        "overflow" => parts.push("Raw output exceeded 64 MiB cap.".to_string()),
        "not-run" => parts.push("Not run.".to_string()),
        "ok" => {}
        _ => parts.push(format!("Exit code {}.", status.exit_code)),
    }
    let records = status.records;
    if grade == "partial" {
        if records.emitted > 0
            && (records.kept < records.emitted
                || records.shortened > 0
                || records.over_budget > 0
                || records.oversize > 0
                || records.invalid > 0
                || status.outcome != "ok")
        {
            parts.push(format!(
                "Kept {} of {} records.",
                format_count(records.kept),
                format_count(records.emitted)
            ));
        }
        if records.over_budget > 0 {
            parts.push(format!(
                "{} did not fit one page.",
                format_count(records.over_budget)
            ));
        }
        if records.oversize > 0 {
            parts.push(format!(
                "Oversize records dropped: {}.",
                format_count(records.oversize)
            ));
        }
        if records.invalid > 0 {
            parts.push(format!(
                "Invalid lines dropped: {}.",
                format_count(records.invalid)
            ));
        }
        if records.shortened > 0 {
            parts.push(format!(
                "Shortened values: {}.",
                format_count(records.shortened)
            ));
        }
    }
    if !reason.is_empty() {
        parts.push(format!("`{reason}`"));
    }
    parts.join(" ")
}

/// Formats one status line for the review prompt, matching `scans.render_scan_prompt`.
pub fn format_prompt_line(status: &ScanStatus, result_path: &Path) -> String {
    format!(
        "- {}/{}: {} Read {}",
        status.skill,
        status.scan,
        format_status_detail(status),
        result_path.display()
    )
}

/// Renders the review comment's Scans table row and Scan grades block.
///
/// Returns `(table_row, status_block)` exactly as `scans.render_scan_status`. `phase` is `None`
/// when the scan phase was not recorded; any other value except `"done"` marks the phase
/// incomplete. Complete entries count in the row and are omitted from the block; partial and
/// failed entries appear in input order, bounded by the label, line and block caps.
pub fn render_review_scan_status(statuses: &[ScanStatus], phase: Option<&str>) -> (String, String) {
    let phase_incomplete = phase.is_some_and(|value| value != "done");
    if statuses.is_empty() && !phase_incomplete {
        return (String::new(), String::new());
    }

    let mut complete = 0usize;
    let mut partial = 0usize;
    let mut failed = 0usize;
    let mut non_complete_lines = Vec::new();
    for status in statuses {
        let grade = derive_grade(status);
        match grade {
            "complete" => complete += 1,
            "partial" => partial += 1,
            _ => failed += 1,
        }
        if grade != "complete" {
            non_complete_lines.push(review_status_line(status));
        }
    }

    let mut counts = Vec::new();
    if complete > 0 {
        counts.push(format!("{complete} complete"));
    }
    if partial > 0 {
        counts.push(format!("{partial} partial"));
    }
    if failed > 0 {
        counts.push(format!("{failed} failed"));
    }
    let row_value = if !counts.is_empty() && phase_incomplete {
        format!("{}; {SCAN_PHASE_INCOMPLETE_TEXT}", counts.join(", "))
    } else if !counts.is_empty() {
        counts.join(", ")
    } else {
        SCAN_PHASE_INCOMPLETE_TEXT.to_string()
    };
    let table_row = format!("| **Scans** | {row_value} |\n");

    let mut status_block = String::new();
    if !non_complete_lines.is_empty() || phase_incomplete {
        let header = format!("\n{SCAN_GRADES_HEADER}\n");
        let mut used_chars = header.chars().count() + 1;
        if phase_incomplete {
            used_chars += SCAN_PHASE_INCOMPLETE_LINE.chars().count() + 1;
        }
        let total_entries = non_complete_lines.len();
        let mut kept_lines: Vec<String> = Vec::new();
        for (index, line) in non_complete_lines.iter().enumerate() {
            if kept_lines.len() >= MAX_SCAN_STATUS_LINES {
                break;
            }
            let remaining_after = total_entries - (index + 1);
            let omitted_reserve = if remaining_after > 0 {
                format!("- +{remaining_after} more scan entries.")
                    .chars()
                    .count()
                    + 1
            } else {
                0
            };
            let line_cost = line.chars().count() + usize::from(!kept_lines.is_empty());
            if used_chars + line_cost + omitted_reserve > MAX_SCAN_STATUS_BLOCK_CHARS {
                break;
            }
            kept_lines.push(line.clone());
            used_chars += line_cost;
        }
        let omitted = total_entries - kept_lines.len();
        if omitted > 0 {
            kept_lines.push(format!("- +{omitted} more scan entries."));
        }
        if phase_incomplete {
            kept_lines.push(SCAN_PHASE_INCOMPLETE_LINE.to_string());
        }
        status_block = format!("{header}{}\n", kept_lines.join("\n"));
    }

    (table_row, status_block)
}

fn review_status_line(status: &ScanStatus) -> String {
    let skill = bound_scan_text(&status.skill, MAX_SCAN_LABEL_CHARS);
    let scan = bound_scan_text(&status.scan, MAX_SCAN_LABEL_CHARS);
    let line = format!("- `{skill}/{scan}`: {}", format_status_detail(status));
    bound_scan_text(&line, MAX_SCAN_STATUS_LINE_CHARS)
}

/// Bounds a scan label or rendered status line to a single line and at most `max_chars`
/// characters without splitting a character, matching `scans._bound_scan_text`.
fn bound_scan_text(text: &str, max_chars: usize) -> String {
    let collapsed;
    let text = if text.contains(['\n', '\r']) {
        collapsed = collapse_line_breaks(text);
        collapsed.as_str()
    } else {
        text
    };
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let marker_len = SCAN_TRUNCATION_MARKER.chars().count();
    if max_chars <= marker_len {
        return SCAN_TRUNCATION_MARKER.chars().take(max_chars).collect();
    }
    let mut bounded: String = text.chars().take(max_chars - marker_len).collect();
    bounded.push_str(SCAN_TRUNCATION_MARKER);
    bounded
}

/// Replaces each run of `\r` or `\n` with one space, matching `SINGLE_LINE_RE`.
fn collapse_line_breaks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_break = false;
    for ch in text.chars() {
        if ch == '\n' || ch == '\r' {
            if !in_break {
                out.push(' ');
                in_break = true;
            }
        } else {
            in_break = false;
            out.push(ch);
        }
    }
    out
}

fn format_count(value: u64) -> String {
    let raw = value.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    let first = raw.len() % 3;
    for (idx, ch) in raw.chars().enumerate() {
        if idx > 0 && (idx % 3 == first) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Returns true for each code point that Python `str.splitlines()` treats as a line break.
fn is_python_line_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{001c}'
            | '\u{001d}'
            | '\u{001e}'
            | '\u{0085}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Sanitizes a scan reason to one bounded line without control characters or angle brackets,
/// matching `scans.sanitize_reason`.
///
/// Splits on the same line breaks as Python `str.splitlines()`: U+000A, U+000B, U+000C,
/// U+000D, U+001C, U+001D, U+001E, U+0085, U+2028 and U+2029. Trims each line like Python
/// `str.strip()`, which also strips U+001C..U+001F.
pub(super) fn sanitize_reason(raw: &str) -> String {
    let first_line = raw
        .split(is_python_line_break)
        .map(|line| {
            line.trim_matches(|c: char| c.is_whitespace() || ('\u{001c}'..='\u{001f}').contains(&c))
        })
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut cleaned = String::with_capacity(first_line.len());
    for ch in first_line.chars() {
        let code = ch as u32;
        if ch == '<' || ch == '>' {
            continue;
        }
        if code < 32 || code == 127 {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_REASON_CHARS).collect()
}
