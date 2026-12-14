//! The kernel's secret store and the text bound that every event field and kernel log line
//! passes.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use plugin_api::{Finding, Review, ReviewResult};

use crate::config::escape;

/// What a secret value becomes in event text and in the run log.
pub const REDACTED: &str = "[REDACTED]";

/// The secret values that the kernel holds, such as provider keys and the GitHub token. Only the
/// kernel holds them: no plugin context carries one.
#[derive(Clone, Default)]
pub struct Secrets {
    // Longest first, and without duplicates.
    values: Vec<String>,
    // One of `values`. The kernel's GitHub reader is built from the store, so it can only send a
    // token that the store also removes from text.
    github: Option<GitHubCredential>,
    // Normalized `https://` origin (no trailing `/`) -> credential value, also one of `values`.
    // Never printed in Debug.
    origin_credentials: BTreeMap<String, String>,
}

/// The GitHub token that the kernel's GitHub reader sends. Only this crate can read the value, and
/// only from a [`Secrets`] store that holds it.
#[derive(Clone)]
pub(crate) struct GitHubCredential(Arc<str>);

impl GitHubCredential {
    pub(crate) fn value(&self) -> &str {
        &self.0
    }
}

impl Secrets {
    /// The store for these values. An empty value is ignored.
    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        let mut secrets = Secrets::default();
        secrets.add(values);
        secrets
    }

    /// The store with the GitHub token values added, in order of preference: the binary passes
    /// `GH_TOKEN` and then `GITHUB_TOKEN`, each read once. Every value that is set and not empty
    /// is removed from text, as is and with its control characters escaped. The first one is the
    /// credential that the kernel's GitHub reader sends.
    pub fn with_github_tokens(mut self, tokens: impl IntoIterator<Item = Option<String>>) -> Self {
        let tokens: Vec<String> = tokens
            .into_iter()
            .flatten()
            .filter(|t| !t.is_empty())
            .collect();
        if let Some(first) = tokens.first() {
            self.github = Some(GitHubCredential(Arc::from(first.as_str())));
        }
        self.add(tokens.into_iter().flat_map(|t| [escape(&t), t]));
        self
    }

    /// The store with more values added. An empty value is ignored. The GitHub credential and
    /// the origin credentials stay as they are.
    pub fn with_values(mut self, values: impl IntoIterator<Item = String>) -> Self {
        self.add(values);
        self
    }

    /// The credential for the kernel's GitHub reader, when the store holds a GitHub token.
    pub(crate) fn github_credential(&self) -> Option<&GitHubCredential> {
        self.github.as_ref()
    }

    fn add(&mut self, values: impl IntoIterator<Item = String>) {
        self.values
            .extend(values.into_iter().filter(|v| !v.is_empty()));
        self.values.sort_unstable();
        self.values.dedup();
        // Stable, so equal lengths keep the sorted order.
        self.values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    }

    /// Whether `bytes` contain any held value, compared byte for byte.
    pub(crate) fn found_in(&self, bytes: &[u8]) -> bool {
        self.values
            .iter()
            .any(|value| contains_bytes(bytes, value.as_bytes()))
    }

    /// Binds a credential value to an operator-configured `https://` origin and registers both the
    /// raw and control-escaped forms for redaction. An empty credential is ignored.
    pub fn with_origin_credential(
        mut self,
        origin: impl AsRef<str>,
        credential: impl Into<String>,
    ) -> Self {
        let credential = credential.into();
        if credential.is_empty() {
            return self;
        }
        self.add([escape(&credential), credential.clone()]);
        let key = normalize_origin(origin.as_ref());
        self.origin_credentials.insert(key, credential);
        self
    }

    /// Whether a credential is bound to `origin`. Never exposes the credential value.
    pub fn has_origin_credential(&self, origin: &str) -> bool {
        self.origin_credentials
            .contains_key(&normalize_origin(origin))
    }

    /// Returns the credential bound to `origin` for kernel-owned HTTP transport.
    pub(crate) fn credential_for_origin(&self, origin: &str) -> Option<&str> {
        self.origin_credentials
            .get(&normalize_origin(origin))
            .map(String::as_str)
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

    /// Removes every held secret from `review.markdown` and every string field inside
    /// `review.result`, including keys and string values inside open JSON maps and arrays.
    pub fn redact_review(&self, review: &mut Review) {
        if self.values.is_empty() {
            return;
        }
        self.redact_string(&mut review.markdown);
        self.redact_result(&mut review.result);
    }

    fn redact_string(&self, text: &mut String) {
        if let Cow::Owned(redacted) = self.redact(text) {
            *text = redacted;
        }
    }

    fn redact_result(&self, result: &mut ReviewResult) {
        if let Some(verdict) = &mut result.verdict {
            self.redact_string(verdict);
        }
        if let Some(blast_radius) = &mut result.blast_radius {
            self.redact_json_map(blast_radius);
        }
        if let Some(risk_breakdown) = &mut result.risk_breakdown {
            self.redact_json_map(risk_breakdown);
        }
        if let Some(findings) = &mut result.findings {
            for finding in findings {
                self.redact_finding(finding);
            }
        }
        if let Some(resolved_findings) = &mut result.resolved_findings {
            for value in resolved_findings {
                self.redact_json_value(value);
            }
        }
        if let Some(cleared) = &mut result.cleared {
            for item in cleared {
                self.redact_string(item);
            }
        }
        if let Some(not_checked) = &mut result.not_checked {
            for item in not_checked {
                self.redact_string(item);
            }
        }
    }

    fn redact_finding(&self, finding: &mut Finding) {
        self.redact_string(&mut finding.id);
        self.redact_string(&mut finding.file);
        self.redact_string(&mut finding.title);
        self.redact_string(&mut finding.summary);
        if let Some(evidence) = &mut finding.evidence {
            for item in evidence {
                self.redact_string(item);
            }
        }
    }

    fn redact_json_value(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(s) => self.redact_string(s),
            serde_json::Value::Array(items) => {
                for item in items {
                    self.redact_json_value(item);
                }
            }
            serde_json::Value::Object(map) => self.redact_json_map(map),
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
        }
    }

    fn redact_json_map(&self, map: &mut serde_json::Map<String, serde_json::Value>) {
        let entries = std::mem::take(map);
        for (mut key, mut value) in entries {
            self.redact_string(&mut key);
            self.redact_json_value(&mut value);
            map.insert(key, value);
        }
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
    // Never prints a value or an origin credential.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secrets({} values)", self.values.len())
    }
}

/// Whether `needle`, which is not empty, occurs in `haystack`.
pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

pub(crate) fn normalize_origin(origin: &str) -> String {
    origin.trim_end_matches('/').to_string()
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
    fn github_tokens_are_redacted_and_the_first_set_one_is_the_credential() {
        let secrets = Secrets::new(["provider-key".to_string()]).with_github_tokens([
            Some(String::new()),
            Some("ghp_from_github_token".to_string()),
            Some("ghp_later".to_string()),
        ]);
        let credential = secrets.github_credential().map(GitHubCredential::value);
        assert_eq!(credential, Some("ghp_from_github_token"));
        assert_eq!(
            secrets.redact("ghp_from_github_token ghp_later provider-key"),
            "[REDACTED] [REDACTED] [REDACTED]"
        );
        assert_eq!(format!("{secrets:?}"), "Secrets(3 values)");
        let none = Secrets::default().with_github_tokens([None, Some(String::new())]);
        assert!(none.github_credential().is_none());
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

    #[test]
    fn origin_credentials_are_bound_redacted_and_hidden_from_debug() {
        let token = "dummy-origin-token-61";
        let secrets =
            Secrets::default().with_origin_credential("https://opencode.ai/inference/", token);
        assert!(secrets.has_origin_credential("https://opencode.ai/inference"));
        assert_eq!(
            secrets.credential_for_origin("https://opencode.ai/inference"),
            Some(token)
        );
        assert_eq!(secrets.redact(&format!("auth {token}")), "auth [REDACTED]");
        let debug = format!("{secrets:?}");
        assert!(!debug.contains(token), "{debug}");
        assert!(!debug.contains("opencode.ai"), "{debug}");
    }

    #[test]
    fn one_store_holds_bound_github_and_origin_credentials() {
        let secrets = Secrets::new(["bound-key-value".to_string()])
            .with_github_tokens([Some("ghp_one_store".to_string())])
            .with_origin_credential("https://models.example.test/", "catalog-origin-key");
        let secrets = secrets.with_values(["catalog-row-key".to_string()]);
        let credential = secrets.github_credential().map(GitHubCredential::value);
        assert_eq!(credential, Some("ghp_one_store"));
        assert_eq!(
            secrets.credential_for_origin("https://models.example.test"),
            Some("catalog-origin-key")
        );
        assert_eq!(
            secrets.redact("bound-key-value ghp_one_store catalog-origin-key catalog-row-key"),
            "[REDACTED] [REDACTED] [REDACTED] [REDACTED]"
        );
    }

    #[test]
    fn redact_review_strips_secrets_from_markdown_and_every_result_field() {
        use plugin_api::Severity;
        use serde_json::json;

        let provider_key = "sk-provider-secret-89";
        let catalog_key = "cat-\"quoted\"\\slash-89";
        let github_token = "ghp_github_token_89";
        let runner_token = "runner_actions_token_89";
        let secrets = Secrets::new([provider_key.to_string(), catalog_key.to_string()])
            .with_github_tokens([Some(github_token.to_string())])
            .with_values([runner_token.to_string()]);

        let mut finding = Finding::new(
            format!("F-{provider_key}"),
            format!("src/{github_token}.rs"),
            Severity::High,
            format!("Leaked {catalog_key}"),
            format!("Summary quotes {runner_token} and {provider_key}"),
        );
        finding.evidence = Some(vec![format!("evidence: {github_token}")]);

        let mut result = ReviewResult::new(4);
        result.verdict = Some(format!("BLOCK {provider_key}"));
        result.blast_radius = Some(
            json!({
                format!("key-{provider_key}"): format!("val-{catalog_key}"),
                "nested": [{ format!("inner-{runner_token}"): format!("leaf-{github_token}") }],
                "count": 3
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        result.risk_breakdown = Some(
            json!({
                format!("dim-{catalog_key}"): format!("note-{runner_token}")
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        result.findings = Some(vec![finding]);
        result.resolved_findings = Some(vec![json!({
            "id": format!("R-{runner_token}"),
            format!("k-{github_token}"): format!("v-{provider_key}")
        })]);
        result.cleared = Some(vec![format!("cleared-{catalog_key}")]);
        result.not_checked = Some(vec![format!("unchecked-{runner_token}")]);

        let mut review = Review::new(
            format!(
                "## Summary\nProse quotes {provider_key}, {catalog_key}, {github_token}, and {runner_token}.\n"
            ),
            result,
        );

        secrets.redact_review(&mut review);

        let serialized_result = serde_json::to_string(&review.result).unwrap();
        let parsed_back: serde_json::Value = serde_json::from_str(&serialized_result).unwrap();
        assert!(parsed_back.is_object());

        for secret in [provider_key, catalog_key, github_token, runner_token] {
            assert!(
                !review.markdown.contains(secret),
                "markdown leaked {secret}: {}",
                review.markdown
            );
            assert!(
                !serialized_result.contains(secret),
                "result leaked {secret}: {serialized_result}"
            );
        }
        assert!(review.markdown.contains(REDACTED));
        assert!(serialized_result.contains(REDACTED));
        assert_eq!(review.result.verdict.as_deref(), Some("BLOCK [REDACTED]"));
        assert_eq!(review.result.findings()[0].id, "F-[REDACTED]");
        assert_eq!(review.result.findings()[0].file, "src/[REDACTED].rs");
        assert_eq!(review.result.findings()[0].title, "Leaked [REDACTED]");
        assert_eq!(
            review.result.findings()[0].summary,
            "Summary quotes [REDACTED] and [REDACTED]"
        );
        assert_eq!(
            review.result.findings()[0].evidence.as_deref(),
            Some(&["evidence: [REDACTED]".to_string()][..])
        );
        assert_eq!(
            review.result.cleared.as_deref(),
            Some(&["cleared-[REDACTED]".to_string()][..])
        );
        assert_eq!(
            review.result.not_checked.as_deref(),
            Some(&["unchecked-[REDACTED]".to_string()][..])
        );
    }
}
