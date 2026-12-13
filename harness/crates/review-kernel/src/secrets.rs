//! The kernel's secret store and the text bound that every event field and kernel log line
//! passes.

use std::borrow::Cow;
use std::fmt;

/// What a secret value becomes in event text and in the run log.
pub const REDACTED: &str = "[REDACTED]";

/// The secret values that the kernel holds, such as provider keys. Only the kernel holds them:
/// no plugin context carries one.
#[derive(Clone, Default)]
pub struct Secrets {
    // Longest first, and without duplicates.
    values: Vec<String>,
}

impl Secrets {
    /// The store for these values. An empty value is ignored.
    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        let mut values: Vec<String> = values.into_iter().filter(|v| !v.is_empty()).collect();
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        values.dedup();
        Secrets { values }
    }

    /// `text` with every secret value replaced by [`REDACTED`].
    ///
    /// Every match is found in the original text, and overlapping matches become one marker. The
    /// marker and the text around it can still form a held value, as with a value inside the
    /// marker or a value that ends where another begins. The result is checked, and when it
    /// still holds a value, the whole text is cleared to an empty string.
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let spans = self.matches(text);
        if spans.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut redacted = String::with_capacity(text.len());
        let mut kept_from = 0;
        for (start, end) in spans {
            redacted.push_str(&text[kept_from..start]);
            redacted.push_str(REDACTED);
            kept_from = end;
        }
        redacted.push_str(&text[kept_from..]);
        if self
            .values
            .iter()
            .any(|value| redacted.contains(value.as_str()))
        {
            redacted.clear();
        }
        Cow::Owned(redacted)
    }

    /// The byte spans of every match of every value in `text`, overlapping matches included,
    /// sorted and with overlapping spans merged.
    fn matches(&self, text: &str) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        for value in &self.values {
            let mut from = 0;
            while let Some(found) = text[from..].find(value.as_str()) {
                let start = from + found;
                spans.push((start, start + value.len()));
                // Step one character, so a match that overlaps this one is found too.
                from = start + text[start..].chars().next().map_or(1, char::len_utf8);
            }
        }
        spans.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
        for (start, end) in spans {
            match merged.last_mut() {
                Some(last) if start < last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        merged
    }
}

impl fmt::Debug for Secrets {
    // Never prints a value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secrets({} values)", self.values.len())
    }
}

/// Cuts `text` to at most `limit` bytes at a UTF-8 character boundary. Returns the bytes cut.
pub fn bound_text(text: &mut String, limit: usize) -> u64 {
    if text.len() <= limit {
        return 0;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let cut = text.len() - end;
    text.truncate(end);
    cut as u64
}

/// `text` with secrets removed, then cut to `limit` bytes. The order matters: a bound applied
/// first could leave the start of a secret behind.
pub fn clean_text(secrets: &Secrets, text: &str, limit: usize) -> (String, u64) {
    let mut text = secrets.redact(text).into_owned();
    let cut = bound_text(&mut text, limit);
    (text, cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_removes_every_value_and_the_longest_first() {
        let secrets = Secrets::new(["abc".to_string(), "abcdef".to_string(), String::new()]);
        assert_eq!(
            secrets.redact("x abcdef y abc z"),
            "x [REDACTED] y [REDACTED] z"
        );
        assert!(matches!(secrets.redact("clean"), Cow::Borrowed(_)));
        assert_eq!(format!("{secrets:?}"), "Secrets(2 values)");
    }

    #[test]
    fn overlapping_matches_become_one_marker() {
        let secrets = Secrets::new(["abcd".to_string(), "cdef".to_string()]);
        assert_eq!(secrets.redact("x abcdef y"), "x [REDACTED] y");
        let secrets = Secrets::new(["aa".to_string()]);
        assert_eq!(secrets.redact("aaa b aa"), "[REDACTED] b [REDACTED]");
    }

    #[test]
    fn a_value_inside_the_marker_clears_the_text() {
        for value in ["REDACTED", "[REDACTED]", "RED", "[", "D]"] {
            let secrets = Secrets::new([value.to_string()]);
            let text = format!("an error that quotes {value} here");
            assert_eq!(secrets.redact(&text), "", "value {value:?}");
        }
    }

    #[test]
    fn a_value_formed_across_a_marker_clears_the_text() {
        // Replacing `dummy` in `prefixdummy` would yield the other held value.
        let secrets = Secrets::new(["prefix[REDACTED]".to_string(), "dummy".to_string()]);
        assert_eq!(secrets.redact("prefixdummy"), "");
        // Text around the marker that only looks close is kept.
        assert_eq!(secrets.redact("prefix dummy"), "prefix [REDACTED]");
    }

    #[test]
    fn redaction_holds_for_multibyte_text() {
        let secrets = Secrets::new(["é-key".to_string()]);
        assert_eq!(secrets.redact("ééé-keyé"), "éé[REDACTED]é");
    }

    #[test]
    fn bound_cuts_at_a_char_boundary() {
        let mut text = "aé".repeat(3); // 9 bytes
        assert_eq!(bound_text(&mut text, 4), 5);
        assert_eq!(text, "aéa");
        // A limit inside `é` backs off to the boundary before it.
        let mut text = "aé".to_string();
        assert_eq!(bound_text(&mut text, 2), 2);
        assert_eq!(text, "a");
        let mut short = "abc".to_string();
        assert_eq!(bound_text(&mut short, 3), 0);
    }

    #[test]
    fn clean_redacts_before_it_bounds() {
        // Bounding first would keep "sec", the start of the secret.
        let secrets = Secrets::new(["secret-value".to_string()]);
        let (text, cut) = clean_text(&secrets, "ab secret-value", 6);
        assert_eq!(text, "ab [RE");
        assert_eq!(cut, 7);
    }
}
