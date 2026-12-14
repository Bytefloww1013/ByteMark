//! The kernel's secret store and the text bound that every event field and kernel log line
//! passes.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Arc;

use plugin_api::{Finding, Review, ReviewResult};

use crate::config::escape;

/// What a secret value becomes in event text and in the run log.
pub const REDACTED: &str = "[REDACTED]";

/// Maximum nested JSON string escape layers decoded while scanning for escaped secrets.
const MAX_JSON_DECODE_DEPTH: usize = 16;

/// Maximum candidate keys tried per suffix family when resolving colliding redacted JSON keys.
const MAX_KEY_ALLOCATION_ATTEMPTS: usize = 1024;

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
        for value in values.into_iter().filter(|v| !v.is_empty()) {
            if let Some(json_escaped) = json_string_interior(&value) {
                self.values.push(json_escaped);
            }
            self.values.push(value);
        }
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
        if self.contains_secret(&redacted) {
            redacted.clear();
        }
        Cow::Owned(redacted)
    }

    fn contains_secret(&self, text: &str) -> bool {
        if self.values.is_empty() {
            return false;
        }
        if self
            .values
            .iter()
            .any(|value| text.contains(value.as_str()))
        {
            return true;
        }
        if !text.contains('\\') && !needs_json_escaping(text) {
            return false;
        }
        if needs_json_escaping(text)
            && let Some(encoded) = json_string_interior(text)
            && self
                .values
                .iter()
                .any(|value| encoded.contains(value.as_str()))
        {
            return true;
        }
        if !text.contains('\\') {
            return false;
        }
        let mut current = text.to_string();
        let mut current_spans = initial_char_spans(text);
        for _ in 0..MAX_JSON_DECODE_DEPTH {
            let Some((decoded, decoded_spans)) =
                decode_one_json_escape_layer(&current, &current_spans)
            else {
                break;
            };
            if self
                .values
                .iter()
                .any(|value| decoded.contains(value.as_str()))
            {
                return true;
            }
            current = decoded;
            current_spans = decoded_spans;
        }
        false
    }

    /// Removes every held secret from `review.markdown` and every string or numeric value inside
    /// `review.result`, including keys and values inside open JSON maps and arrays. Returns an
    /// error if colliding redacted JSON object keys cannot be assigned unique secret-free names
    /// within bounded attempts.
    pub(crate) fn redact_review(&self, review: &mut Review) -> Result<(), String> {
        if self.values.is_empty() {
            return Ok(());
        }
        self.redact_string(&mut review.markdown);
        self.redact_result(&mut review.result)
    }

    fn redact_string(&self, text: &mut String) {
        if let Cow::Owned(redacted) = self.redact(text) {
            *text = redacted;
        }
    }

    fn redact_result(&self, result: &mut ReviewResult) -> Result<(), String> {
        if let Some(verdict) = &mut result.verdict {
            self.redact_string(verdict);
        }
        if let Some(blast_radius) = &mut result.blast_radius {
            self.redact_json_map(blast_radius)?;
        }
        if let Some(risk_breakdown) = &mut result.risk_breakdown {
            self.redact_json_map(risk_breakdown)?;
        }
        if let Some(findings) = &mut result.findings {
            for finding in findings {
                self.redact_finding(finding);
            }
        }
        if let Some(resolved_findings) = &mut result.resolved_findings {
            for value in resolved_findings {
                self.redact_json_value(value)?;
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
        Ok(())
    }

    fn redact_finding(&self, finding: &mut Finding) {
        self.redact_string(&mut finding.id);
        self.redact_string(&mut finding.file);
        let line_leaks = finding
            .line
            .is_some_and(|n| self.contains_secret(&n.to_string()));
        let end_line_leaks = finding
            .end_line
            .is_some_and(|n| self.contains_secret(&n.to_string()));
        if line_leaks || end_line_leaks {
            finding.line = None;
            finding.end_line = None;
        }
        self.redact_string(&mut finding.title);
        self.redact_string(&mut finding.summary);
        if let Some(evidence) = &mut finding.evidence {
            for item in evidence {
                self.redact_string(item);
            }
        }
    }

    fn redact_json_value(&self, value: &mut serde_json::Value) -> Result<(), String> {
        match value {
            serde_json::Value::String(s) => self.redact_string(s),
            serde_json::Value::Number(n) => {
                let rendered = n.to_string();
                if let Cow::Owned(redacted) = self.redact(&rendered) {
                    *value = serde_json::Value::String(redacted);
                }
            }
            serde_json::Value::Bool(b) => {
                let rendered = if *b { "true" } else { "false" };
                if let Cow::Owned(redacted) = self.redact(rendered) {
                    *value = serde_json::Value::String(redacted);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    self.redact_json_value(item)?;
                }
            }
            serde_json::Value::Object(map) => self.redact_json_map(map)?,
            serde_json::Value::Null => {}
        }
        Ok(())
    }

    fn redact_json_map(
        &self,
        map: &mut serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        let mut entries = Vec::with_capacity(map.len());
        for (orig_key, mut value) in std::mem::take(map) {
            let redacted_key = self.redact(&orig_key).into_owned();
            self.redact_json_value(&mut value)?;
            entries.push((orig_key, redacted_key, value));
        }
        let reserved_orig: HashSet<String> = entries.iter().map(|(o, _, _)| o.clone()).collect();
        let reserved_redacted: HashSet<String> =
            entries.iter().map(|(_, r, _)| r.clone()).collect();

        // Keep keys that did not change at their original names so a colliding secret key does
        // not displace an existing literal key (such as a literal `[REDACTED]` entry).
        let mut changed = Vec::new();
        for (orig_key, redacted_key, value) in entries {
            if orig_key == redacted_key {
                map.insert(redacted_key, value);
            } else {
                changed.push((redacted_key, value));
            }
        }
        for (redacted_key, value) in changed {
            let final_key = if map.contains_key(&redacted_key) {
                self.allocate_unique_key(&redacted_key, map, &reserved_orig, &reserved_redacted)?
            } else {
                redacted_key
            };
            map.insert(final_key, value);
        }
        Ok(())
    }

    fn allocate_unique_key(
        &self,
        base: &str,
        taken: &serde_json::Map<String, serde_json::Value>,
        reserved_orig: &HashSet<String>,
        reserved_redacted: &HashSet<String>,
    ) -> Result<String, String> {
        let is_usable = |candidate: &str| {
            !taken.contains_key(candidate)
                && !reserved_orig.contains(candidate)
                && !reserved_redacted.contains(candidate)
                && !self.contains_secret(candidate)
        };
        for sep in ["#", "_", "-", ":", "."] {
            let prefix = format!("{base}{sep}");
            if self.contains_secret(&prefix) {
                continue;
            }
            for n in 2..=(MAX_KEY_ALLOCATION_ATTEMPTS + 1) {
                let candidate = format!("{prefix}{n}");
                if is_usable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        if !self.contains_secret(base) {
            for idx in 0..MAX_KEY_ALLOCATION_ATTEMPTS {
                let suffix = alphabetic_suffix(idx);
                let candidate = format!("{base}{suffix}");
                if is_usable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        for neutral in ["redacted_key_", "key_", "k"] {
            if self.contains_secret(neutral) {
                continue;
            }
            for n in 1..=MAX_KEY_ALLOCATION_ATTEMPTS {
                let candidate = format!("{neutral}{n}");
                if is_usable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        Err("could not allocate a secret-free key for colliding redacted object keys".to_string())
    }

    /// The byte spans of every match of every value in `text` (both literal and through bounded
    /// JSON escape decoding), overlapping matches included, sorted and with overlapping spans
    /// merged.
    fn matches(&self, text: &str) -> Vec<(usize, usize)> {
        if self.values.is_empty() {
            return Vec::new();
        }
        let mut spans = self.find_literal_spans(text);
        if needs_json_escaping(text) {
            let (encoded, encoded_spans) = encode_json_interior_with_spans(text);
            for (enc_start, enc_end) in self.find_literal_spans(&encoded) {
                let orig_start = encoded_spans[enc_start].0;
                let orig_end = encoded_spans[enc_end - 1].1;
                debug_assert!(
                    text.is_char_boundary(orig_start)
                        && text.is_char_boundary(orig_end)
                        && orig_start < orig_end
                );
                spans.push((orig_start, orig_end));
            }
        }
        if text.contains('\\') {
            let mut current = text.to_string();
            let mut current_spans = initial_char_spans(text);
            for _ in 0..MAX_JSON_DECODE_DEPTH {
                let Some((decoded, decoded_spans)) =
                    decode_one_json_escape_layer(&current, &current_spans)
                else {
                    break;
                };
                for (dec_start, dec_end) in self.find_literal_spans(&decoded) {
                    let orig_start = decoded_spans[dec_start].0;
                    let orig_end = decoded_spans[dec_end - 1].1;
                    debug_assert!(
                        text.is_char_boundary(orig_start)
                            && text.is_char_boundary(orig_end)
                            && orig_start < orig_end
                    );
                    spans.push((orig_start, orig_end));
                }
                current = decoded;
                current_spans = decoded_spans;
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

    fn find_literal_spans(&self, text: &str) -> Vec<(usize, usize)> {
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
        spans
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

/// Returns the canonical JSON string interior for `value` when it differs from `value` and is not
/// empty (for example, when `value` contains quotes, backslashes, newlines, or control characters).
fn json_string_interior(value: &str) -> Option<String> {
    let encoded = serde_json::to_string(value).ok()?;
    let interior = encoded.strip_prefix('"')?.strip_suffix('"')?;
    if interior.is_empty() || interior == value {
        None
    } else {
        Some(interior.to_string())
    }
}

fn needs_json_escaping(text: &str) -> bool {
    text.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\')
}

/// Encodes `src` to its canonical `serde_json` string interior while mapping every emitted UTF-8
/// byte back to its original `(start, end)` byte span in `src`.
fn encode_json_interior_with_spans(src: &str) -> (String, Vec<(usize, usize)>) {
    let mut out = String::with_capacity(src.len() + 8);
    let mut spans = Vec::with_capacity(src.len() + 8);
    for (idx, ch) in src.char_indices() {
        let orig = (idx, idx + ch.len_utf8());
        let escaped: Cow<'static, str> = match ch {
            '"' => Cow::Borrowed("\\\""),
            '\\' => Cow::Borrowed("\\\\"),
            '\u{0008}' => Cow::Borrowed("\\b"),
            '\u{000C}' => Cow::Borrowed("\\f"),
            '\n' => Cow::Borrowed("\\n"),
            '\r' => Cow::Borrowed("\\r"),
            '\t' => Cow::Borrowed("\\t"),
            c if (c as u32) < 0x20 => Cow::Owned(format!("\\u{:04x}", c as u32)),
            _ => {
                let mut buf = [0u8; 4];
                let enc = ch.encode_utf8(&mut buf);
                out.push_str(enc);
                for _ in 0..enc.len() {
                    spans.push(orig);
                }
                continue;
            }
        };
        out.push_str(&escaped);
        for _ in 0..escaped.len() {
            spans.push(orig);
        }
    }
    (out, spans)
}

fn initial_char_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::with_capacity(text.len());
    for (idx, ch) in text.char_indices() {
        let len = ch.len_utf8();
        for _ in 0..len {
            spans.push((idx, idx + len));
        }
    }
    spans
}

fn parse_hex4(s: &str) -> Option<u16> {
    u16::from_str_radix(s, 16).ok()
}

/// Decodes one layer of JSON string escape sequences (`\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`,
/// `\t`, `\uXXXX`, and UTF-16 surrogate pairs) while mapping every decoded UTF-8 byte back to its
/// original `(start, end)` byte span in the top-level text. Returns `None` when no escape
/// sequence was decoded.
fn decode_one_json_escape_layer(
    src: &str,
    src_spans: &[(usize, usize)],
) -> Option<(String, Vec<(usize, usize)>)> {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut out_spans = Vec::with_capacity(src.len());
    let mut decoded_any = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && let Some(&next) = bytes.get(i + 1)
        {
            let simple = match next {
                b'"' => Some('"'),
                b'\\' => Some('\\'),
                b'/' => Some('/'),
                b'b' => Some('\u{0008}'),
                b'f' => Some('\u{000C}'),
                b'n' => Some('\n'),
                b'r' => Some('\r'),
                b't' => Some('\t'),
                _ => None,
            };
            if let Some(ch) = simple {
                let orig = (src_spans[i].0, src_spans[i + 1].1);
                let mut buf = [0u8; 4];
                let enc = ch.encode_utf8(&mut buf);
                out.push_str(enc);
                for _ in 0..enc.len() {
                    out_spans.push(orig);
                }
                decoded_any = true;
                i += 2;
                continue;
            }
            if next == b'u'
                && i + 6 <= bytes.len()
                && let Some(u1) = src.get(i + 2..i + 6).and_then(parse_hex4)
            {
                if (0xD800..=0xDBFF).contains(&u1) {
                    if i + 12 <= bytes.len()
                        && &bytes[i + 6..i + 8] == b"\\u"
                        && let Some(u2) = src.get(i + 8..i + 12).and_then(parse_hex4)
                        && (0xDC00..=0xDFFF).contains(&u2)
                    {
                        let code =
                            0x10000 + (u32::from(u1 - 0xD800) << 10) + u32::from(u2 - 0xDC00);
                        if let Some(ch) = char::from_u32(code) {
                            let orig = (src_spans[i].0, src_spans[i + 11].1);
                            let mut buf = [0u8; 4];
                            let enc = ch.encode_utf8(&mut buf);
                            out.push_str(enc);
                            for _ in 0..enc.len() {
                                out_spans.push(orig);
                            }
                            decoded_any = true;
                            i += 12;
                            continue;
                        }
                    }
                } else if !(0xDC00..=0xDFFF).contains(&u1)
                    && let Some(ch) = char::from_u32(u32::from(u1))
                {
                    let orig = (src_spans[i].0, src_spans[i + 5].1);
                    let mut buf = [0u8; 4];
                    let enc = ch.encode_utf8(&mut buf);
                    out.push_str(enc);
                    for _ in 0..enc.len() {
                        out_spans.push(orig);
                    }
                    decoded_any = true;
                    i += 6;
                    continue;
                }
            }
        }
        let ch = src[i..].chars().next().expect("i is on a char boundary");
        let len = ch.len_utf8();
        let orig = (src_spans[i].0, src_spans[i + len - 1].1);
        out.push(ch);
        for _ in 0..len {
            out_spans.push(orig);
        }
        i += len;
    }
    if decoded_any {
        Some((out, out_spans))
    } else {
        None
    }
}

fn alphabetic_suffix(mut n: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push((b'a' + (n % 26) as u8) as char);
        n /= 26;
        if n == 0 {
            break;
        }
        n -= 1;
    }
    out.into_iter().rev().collect()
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

        secrets.redact_review(&mut review).unwrap();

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

    #[test]
    fn json_escaped_secret_spellings_are_registered_and_redacted() {
        use plugin_api::Severity;
        use serde_json::json;

        let secret = "cat\"quoted\\path\n\u{0001}end89";
        let escaped = serde_json::to_string(secret).unwrap();
        let escaped = escaped
            .strip_prefix('"')
            .unwrap()
            .strip_suffix('"')
            .unwrap();
        assert_ne!(escaped, secret);

        for secrets in [
            Secrets::new([secret.to_string()]),
            Secrets::default().with_values([secret.to_string()]),
            Secrets::default().with_github_tokens([Some(secret.to_string())]),
            Secrets::default().with_origin_credential("https://custom.example.test", secret),
        ] {
            let mixed = format!("literal={secret} escaped={escaped}");
            let redacted = secrets.redact(&mixed);
            assert!(!redacted.contains(secret), "{redacted}");
            assert!(!redacted.contains(escaped), "{redacted}");
            assert_eq!(redacted, "literal=[REDACTED] escaped=[REDACTED]");

            let nested_json = format!(r#"{{"token":"{escaped}"}}"#);
            let mut finding = Finding::new(
                "F-1",
                "src/lib.rs",
                Severity::High,
                format!("title {secret} {escaped}"),
                format!("nested {nested_json}"),
            );
            finding.evidence = Some(vec![format!("ev {escaped}")]);

            let mut result = ReviewResult::new(3);
            result.findings = Some(vec![finding]);
            result.blast_radius = Some(
                json!({
                    "nested": [{ "quoted": nested_json }]
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            let mut review = Review::new(format!("prose {secret} and {escaped}"), result);
            secrets.redact_review(&mut review).unwrap();

            assert!(!review.markdown.contains(secret));
            assert!(!review.markdown.contains(escaped));
            let f = &review.result.findings()[0];
            for field in [
                f.title.as_str(),
                f.summary.as_str(),
                f.evidence.as_ref().unwrap()[0].as_str(),
            ] {
                assert!(!field.contains(secret), "{field}");
                assert!(!field.contains(escaped), "{field}");
            }
            let nested_val = review.result.blast_radius.as_ref().unwrap()["nested"][0]["quoted"]
                .as_str()
                .unwrap();
            assert!(!nested_val.contains(secret), "{nested_val}");
            assert!(!nested_val.contains(escaped), "{nested_val}");
        }
    }

    #[test]
    fn redact_json_map_preserves_colliding_keys() {
        use serde_json::json;

        let secret_a = "aaa-secret-key-89";
        let secret_b = "zzz-secret-key-89";
        let secrets = Secrets::new([secret_a.to_string(), secret_b.to_string()]);

        let mut result = ReviewResult::new(2);
        result.blast_radius = Some(
            json!({
                secret_a: "first",
                secret_b: "second",
                "[REDACTED]": "literal",
                "[REDACTED]#2": "literal-two"
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        result.risk_breakdown = Some(
            json!({
                secret_a: "rb-first",
                secret_b: "rb-second"
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        result.resolved_findings = Some(vec![json!({
            secret_a: "rf-first",
            secret_b: "rf-second",
            "[REDACTED]": "rf-literal"
        })]);

        let mut review = Review::new("clean", result);
        secrets.redact_review(&mut review).unwrap();

        let br = review.result.blast_radius.as_ref().unwrap();
        assert_eq!(br.len(), 4, "no blast_radius entry may be dropped: {br:?}");
        assert_eq!(
            br.get("[REDACTED]").and_then(|v| v.as_str()),
            Some("literal")
        );
        assert_eq!(
            br.get("[REDACTED]#2").and_then(|v| v.as_str()),
            Some("literal-two")
        );
        let mut br_values: Vec<&str> = br.values().filter_map(|v| v.as_str()).collect();
        br_values.sort_unstable();
        assert_eq!(br_values, vec!["first", "literal", "literal-two", "second"]);
        for key in br.keys() {
            assert!(!key.contains(secret_a), "{key}");
            assert!(!key.contains(secret_b), "{key}");
        }

        let rb = review.result.risk_breakdown.as_ref().unwrap();
        assert_eq!(
            rb.len(),
            2,
            "no risk_breakdown entry may be dropped: {rb:?}"
        );
        let mut rb_values: Vec<&str> = rb.values().filter_map(|v| v.as_str()).collect();
        rb_values.sort_unstable();
        assert_eq!(rb_values, vec!["rb-first", "rb-second"]);

        let rf = review.result.resolved_findings.as_ref().unwrap()[0]
            .as_object()
            .unwrap();
        assert_eq!(
            rf.len(),
            3,
            "no resolved_findings entry may be dropped: {rf:?}"
        );
        let mut rf_values: Vec<&str> = rf.values().filter_map(|v| v.as_str()).collect();
        rf_values.sort_unstable();
        assert_eq!(rf_values, vec!["rf-first", "rf-literal", "rf-second"]);
    }

    #[test]
    fn embedded_json_unicode_slash_surrogate_and_nested_escapes_are_redacted() {
        let slash_secret = "alpha/beta-gt89";
        let complex_secret = "cat\"quoted\\path\n\r\t\u{0001}end89";
        let emoji_secret = "tok-\u{1F600}-89";
        let secrets = Secrets::new([
            slash_secret.to_string(),
            complex_secret.to_string(),
            emoji_secret.to_string(),
        ]);

        let unicode_json = r#"{"token":"\u0061lpha/beta-gt89"}"#;
        let slash_json = r#"{"token":"alpha\/beta-gt89"}"#;
        let surrogate_json = r#"{"token":"tok-\uD83D\uDE00-89"}"#;
        let inner = serde_json::json!({ "token": complex_secret }).to_string();
        let nested_json = serde_json::json!({ "data": inner }).to_string();

        for (label, raw, secret) in [
            ("unicode", unicode_json, slash_secret),
            ("slash", slash_json, slash_secret),
            ("surrogate", surrogate_json, emoji_secret),
            ("nested", nested_json.as_str(), complex_secret),
        ] {
            let redacted = secrets.redact(raw);
            assert!(
                !redacted.contains(secret),
                "{label}: raw redacted output leaked {secret:?}: {redacted}"
            );
            let parsed: serde_json::Value = serde_json::from_str(&redacted)
                .unwrap_or_else(|e| panic!("{label}: redacted JSON invalid ({e}): {redacted}"));
            let decoded_str = match parsed.get("token").or_else(|| parsed.get("data")) {
                Some(serde_json::Value::String(s)) => s.clone(),
                other => panic!("{label}: unexpected parsed JSON {other:?}"),
            };
            assert!(
                !decoded_str.contains(secret),
                "{label}: decoded embedded JSON recovered {secret:?}: {decoded_str}"
            );
            if label == "nested" {
                let inner_parsed: serde_json::Value = serde_json::from_str(&decoded_str)
                    .unwrap_or_else(|e| panic!("nested inner JSON invalid ({e}): {decoded_str}"));
                let inner_tok = inner_parsed["token"].as_str().unwrap();
                assert!(
                    !inner_tok.contains(secret),
                    "nested inner token recovered {secret:?}: {inner_tok}"
                );
            }
        }
    }

    #[test]
    fn numeric_credentials_are_redacted_across_all_open_json_structures() {
        use serde_json::json;

        let numeric_secret = "819347562091837";
        let numeric_u64: u64 = numeric_secret.parse().unwrap();
        let secrets = Secrets::new([numeric_secret.to_string()]);

        let mut result = ReviewResult::new(3);
        result.blast_radius = Some(
            json!({
                "echo": numeric_u64,
                "nested": [numeric_u64, { "inner": numeric_u64 }],
                "safe_count": 4
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        result.risk_breakdown = Some(
            json!({
                "echo": numeric_u64,
                "safe": 2
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        result.resolved_findings = Some(vec![json!({
            "echo": numeric_u64,
            "nested": [numeric_u64]
        })]);

        let mut review = Review::new("Numeric open values.", result);
        secrets.redact_review(&mut review).unwrap();

        let serialized = serde_json::to_string(&review.result).unwrap();
        assert!(
            !serialized.contains(numeric_secret),
            "serialized result leaked numeric secret: {serialized}"
        );
        let br = review.result.blast_radius.as_ref().unwrap();
        assert_eq!(br["echo"].as_str(), Some(REDACTED));
        assert_eq!(br["nested"][0].as_str(), Some(REDACTED));
        assert_eq!(br["nested"][1]["inner"].as_str(), Some(REDACTED));
        assert_eq!(br["safe_count"].as_u64(), Some(4));

        let rb = review.result.risk_breakdown.as_ref().unwrap();
        assert_eq!(rb["echo"].as_str(), Some(REDACTED));
        assert_eq!(rb["safe"].as_u64(), Some(2));

        let rf = &review.result.resolved_findings.as_ref().unwrap()[0];
        assert_eq!(rf["echo"].as_str(), Some(REDACTED));
        assert_eq!(rf["nested"][0].as_str(), Some(REDACTED));
    }

    #[test]
    fn colliding_keys_with_secret_spanning_base_and_separator_finish_promptly_and_exhaustion_fails_cleanly()
     {
        use serde_json::json;
        use std::time::{Duration, Instant};

        // Holding "tail#" makes every "[REDACTED]tail#<n>" unsafe; allocation must skip '#'
        // immediately and use the next safe separator without hanging.
        let secret_a = "aaa-span-key-89";
        let secret_b = "zzz-span-key-89";
        let secrets = Secrets::new([
            secret_a.to_string(),
            secret_b.to_string(),
            "tail#".to_string(),
        ]);
        let mut result = ReviewResult::new(2);
        result.blast_radius = Some(
            json!({
                format!("{secret_a}tail"): "first",
                format!("{secret_b}tail"): "second"
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let mut review = Review::new("clean", result);
        let started = Instant::now();
        secrets.redact_review(&mut review).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "key allocation took too long: {:?}",
            started.elapsed()
        );
        let br = review.result.blast_radius.as_ref().unwrap();
        assert_eq!(br.len(), 2, "both colliding entries must survive: {br:?}");
        for key in br.keys() {
            assert!(!key.contains("tail#"), "key leaked tail#: {key}");
            assert!(!key.contains(secret_a), "{key}");
            assert!(!key.contains(secret_b), "{key}");
        }

        // If every separator, alphabetic suffix, and neutral fallback prefix is poisoned by held
        // secrets, allocation must terminate within bounded attempts and return Err.
        let mut blocked = vec![
            secret_a.to_string(),
            secret_b.to_string(),
            "#".to_string(),
            "_".to_string(),
            "-".to_string(),
            ":".to_string(),
            ".".to_string(),
            "k".to_string(),
        ];
        for ch in 'a'..='z' {
            blocked.push(ch.to_string());
        }
        let exhausted = Secrets::new(blocked);
        let mut exhausted_result = ReviewResult::new(2);
        exhausted_result.blast_radius = Some(
            json!({
                secret_a: "first",
                secret_b: "second"
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let mut exhausted_review = Review::new("clean", exhausted_result);
        let started = Instant::now();
        let err = exhausted
            .redact_review(&mut exhausted_review)
            .expect_err("all bounded key families are blocked; must fail cleanly");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "exhausted key allocation took too long: {:?}",
            started.elapsed()
        );
        assert!(err.contains("colliding redacted"), "{err}");
    }

    #[test]
    fn json_serialization_recreated_credentials_and_finding_coords_are_redacted() {
        use plugin_api::Severity;
        use serde_json::json;

        // Verify span-tracking JSON interior encoder matches serde_json byte-for-byte.
        let mut all_ascii = String::new();
        for b in 0u8..=127u8 {
            all_ascii.push(b as char);
        }
        all_ascii.push_str("é😀");
        let (encoded, spans) = encode_json_interior_with_spans(&all_ascii);
        let serde_encoded = serde_json::to_string(&all_ascii).unwrap();
        let serde_interior = serde_encoded
            .strip_prefix('"')
            .unwrap()
            .strip_suffix('"')
            .unwrap();
        assert_eq!(encoded, serde_interior);
        assert_eq!(spans.len(), encoded.len());

        // Held credentials containing literal JSON escape sequences (`\n`, `\"`, `\u0001`) must
        // never be recreated when serde_json serializes a decoded newline, quote, or control byte.
        let wire_nl = r"token89\nend89";
        let wire_quote = r#"q\"89"#;
        let wire_ctrl = r"c\u000189";
        let numeric_secret = "819347562091837";
        let numeric_u64: u64 = numeric_secret.parse().unwrap();
        let secrets = Secrets::new([
            wire_nl.to_string(),
            wire_quote.to_string(),
            wire_ctrl.to_string(),
            numeric_secret.to_string(),
            "true".to_string(),
        ]);

        let mut f_line = Finding::new(
            "F-1",
            "src/lib.rs",
            Severity::High,
            "Title with q\"89",
            "Before token89\nend89 and c\u{0001}89 after",
        );
        f_line.line = Some(numeric_u64);
        f_line.end_line = Some(numeric_u64 + 1);

        let mut f_end = Finding::new("F-2", "src/lib.rs", Severity::Low, "Other", "Clean.");
        f_end.line = Some(10);
        f_end.end_line = Some(numeric_u64);

        let mut result = ReviewResult::new(3);
        result.blast_radius = Some(
            json!({
                "bool_echo": true,
                "k\nend": "val"
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        result.findings = Some(vec![f_line, f_end]);

        let mut review = Review::new("Prose token89\nend89", result);
        secrets.redact_review(&mut review).unwrap();

        let serialized = serde_json::to_string(&review.result).unwrap();
        for forbidden in [wire_nl, wire_quote, wire_ctrl, numeric_secret] {
            assert!(
                !serialized.contains(forbidden),
                "serialized result recreated `{forbidden}`: {serialized}"
            );
        }
        assert!(
            !review.markdown.contains("token89\nend89"),
            "{}",
            review.markdown
        );
        assert_eq!(review.result.findings()[0].line, None);
        assert_eq!(review.result.findings()[0].end_line, None);
        assert_eq!(review.result.findings()[1].line, None);
        assert_eq!(review.result.findings()[1].end_line, None);
        assert_eq!(
            review.result.blast_radius.as_ref().unwrap()["bool_echo"].as_str(),
            Some(REDACTED)
        );
    }
}
