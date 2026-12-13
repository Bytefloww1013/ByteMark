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
    // Longest first, so a secret that contains another is removed whole.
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
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut text = Cow::Borrowed(text);
        for value in &self.values {
            if text.contains(value.as_str()) {
                text = Cow::Owned(text.replace(value.as_str(), REDACTED));
            }
        }
        text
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
