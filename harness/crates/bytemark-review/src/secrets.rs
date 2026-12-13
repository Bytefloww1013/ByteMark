//! The secret values that the binary removes from every line it prints.
//!
//! The shape follows the kernel secret store that #58 adds (`Secrets::new`, `redact`,
//! `REDACTED`, longest value first). When #58 merges, this module gives way to that store.

use std::borrow::Cow;
use std::fmt;

use review_kernel::config::{EnvName, escape};

/// What a secret value becomes in the log.
pub const REDACTED: &str = "[REDACTED]";

/// Secret values to remove from log text.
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

    /// The values of the credential variables that the operator layer binds. Only those trusted
    /// names are read: repo config never names a variable to read. Each value is held as is and
    /// with its control characters escaped, because a log line escapes them before it is
    /// printed.
    pub fn from_env(names: &[EnvName]) -> Self {
        Secrets::new(
            names
                .iter()
                .filter_map(|name| std::env::var(name.as_str()).ok())
                .flat_map(|value| [escape(&value), value]),
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_that_contains_another_is_removed_whole() {
        let secrets = Secrets::new(["abc".to_string(), "xabcx".to_string(), String::new()]);
        assert_eq!(secrets.redact("1 xabcx 2 abc"), "1 [REDACTED] 2 [REDACTED]");
        assert_eq!(secrets.redact("clean"), "clean");
        assert_eq!(format!("{secrets:?}"), "Secrets(2 values)");
    }
}
