//! The kernel's secret store and the text bound that every event field and kernel log line
//! passes.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Arc;

use plugin_api::{BoundedGitOutput, Finding, OutputRedactor, Review, ReviewResult};

use crate::config::escape;

/// What a secret value becomes in event text and in the run log.
pub const REDACTED: &str = "[REDACTED]";

/// Maximum nested JSON string escape layers decoded while scanning for escaped secrets.
const MAX_JSON_DECODE_DEPTH: usize = 16;

/// Maximum candidate keys tried per suffix family when resolving colliding redacted JSON keys.
const MAX_KEY_ALLOCATION_ATTEMPTS: usize = 1024;

/// Maximum JSON nesting depth accepted by [`Secrets::redact_json_bytes`] before falling back to
/// raw-byte redaction.
const MAX_JSON_PARSE_DEPTH: usize = 256;

/// Minimum byte length for registering an individual line component of a multiline secret as a
/// standalone match value. Shorter lines (or any line that is a substring of [`REDACTED`]) are
/// matched only as part of the full or decorated multiline sequence so they cannot collide with
/// `[REDACTED]` or erase unrelated content.
const MIN_STANDALONE_MULTILINE_LINE_LEN: usize = 8;

/// How a bounded byte stream ended before redaction and UTF-8 finalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamEnd {
    /// The producer exited and reached EOF without hitting the capture read cap.
    Complete,
    /// The reader stopped at its capture read cap (with lookahead bytes past `raw_cap` when
    /// available).
    Truncated,
    /// The producer terminated abruptly (for example, killed on timeout or signal) before
    /// reaching EOF, so unwritten bytes that would complete a held secret at the end of the
    /// buffer may be missing.
    Incomplete,
}

/// Redacted, bounded UTF-8 text produced by [`Secrets::finalize_bounded_bytes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedRedactedText {
    pub text: String,
    /// True when the raw stream exceeded `raw_cap`, hit the capture cap, or post-decode bounding
    /// cut bytes.
    pub truncated: bool,
}

/// The secret values that the kernel holds, such as provider keys and the GitHub token. Only the
/// kernel holds them: no plugin context carries one.
#[derive(Clone, Default)]
pub struct Secrets {
    // Longest first, and without duplicates.
    values: Vec<String>,
    // Multiline secrets split into line components (preserving blank lines as `""`) for matching
    // raw and Git-decorated multiline sequences without registering short/marker-colliding lines
    // standalone.
    multiline_secrets: Vec<Vec<String>>,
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
            if value.contains(['\n', '\r']) {
                let lines = split_secret_lines(&value);
                if lines.len() >= 2 && lines.iter().any(|l| !l.is_empty()) {
                    for line in &lines {
                        if line.len() >= MIN_STANDALONE_MULTILINE_LINE_LEN
                            && !REDACTED.contains(line.as_str())
                        {
                            if let Some(json_escaped) = json_string_interior(line) {
                                self.values.push(json_escaped);
                            }
                            self.values.push(line.clone());
                        }
                    }
                    if !self.multiline_secrets.contains(&lines) {
                        self.multiline_secrets.push(lines);
                    }
                }
            }
            self.values.push(value);
        }
        self.values.sort_unstable();
        self.values.dedup();
        // Stable, so equal lengths keep the sorted order.
        self.values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    }

    /// Whether the store holds no secret values.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Whether the store holds any multiline secret.
    pub(crate) fn has_multiline_secrets(&self) -> bool {
        !self.multiline_secrets.is_empty()
    }

    /// The maximum number of lines in any held multiline secret, or `0` when none is held.
    pub(crate) fn max_multiline_lines(&self) -> usize {
        self.multiline_secrets
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
    }

    /// The byte length of the longest held secret, or `0` when the store is empty.
    pub fn max_secret_len(&self) -> usize {
        self.values.first().map_or(0, String::len)
    }

    /// How many raw bytes a bounded reader should capture so any held secret starting before
    /// `raw_cap` (including secrets formed by lossy UTF-8 replacement characters, Git-decorated
    /// multiline secrets, or secrets split across a multibyte scalar) is visible in the lookahead
    /// window.
    pub fn capture_read_cap(&self, raw_cap: usize) -> usize {
        if self.values.is_empty() {
            raw_cap
        } else {
            // Every invalid UTF-8 maximal subpart is 1..=3 raw bytes and decodes to 3 UTF-8 bytes
            // (U+FFFD), so raw length is always <= decoded length. Adding 3 extra bytes covers a
            // 4-byte UTF-8 scalar split at the far lookahead boundary.
            let max_len = self
                .max_secret_len()
                .max(self.max_multiline_decorated_len());
            raw_cap.saturating_add(max_len).saturating_add(3)
        }
    }

    fn max_multiline_decorated_len(&self) -> usize {
        self.multiline_secrets
            .iter()
            .map(|lines| {
                let content: usize = lines.iter().map(String::len).sum();
                // Up to `\r\n` (2 bytes) + 4-space decoration (4 bytes) per line break.
                content.saturating_add(lines.len().saturating_sub(1).saturating_mul(6))
            })
            .max()
            .unwrap_or(0)
    }

    /// Whether `bytes` contain any held value or decorated multiline secret, compared byte for
    /// byte.
    pub(crate) fn found_in(&self, bytes: &[u8]) -> bool {
        self.values
            .iter()
            .any(|value| contains_bytes(bytes, value.as_bytes()))
            || !self.find_multiline_spans(bytes).is_empty()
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
    /// Every match is found in the original text (literal, Git-decorated multiline, and through
    /// bounded JSON escape encoding/decoding), and overlapping matches become one marker. The
    /// marker and the text around it can still form a held value, as with a value inside the
    /// marker or a value that ends where another begins. The result is checked, and when it
    /// still holds a value, the whole text is cleared to an empty string.
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.redact_with_cuts(text, &mut Vec::new())
    }

    /// [`Secrets::redact`], which also moves each byte offset in `cuts` to the same place in the
    /// result. It drops an offset that has no such place: one past the end of `text`, one inside a
    /// character or a replaced value, and every one when the text is cleared.
    pub(crate) fn redact_with_cuts<'a>(
        &self,
        text: &'a str,
        cuts: &mut Vec<usize>,
    ) -> Cow<'a, str> {
        cuts.retain(|&cut| text.is_char_boundary(cut));
        let spans = self.matches(text);
        if spans.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut redacted = String::with_capacity(text.len());
        let mut kept_from = 0;
        // The end of each marker in `redacted`.
        let mut marker_ends = Vec::with_capacity(spans.len());
        for &(start, end) in &spans {
            redacted.push_str(&text[kept_from..start]);
            redacted.push_str(REDACTED);
            marker_ends.push(redacted.len());
            kept_from = end;
        }
        redacted.push_str(&text[kept_from..]);
        if self.contains_secret(&redacted) {
            redacted.clear();
            cuts.clear();
        }
        cuts.retain_mut(|cut| {
            let before = spans.partition_point(|&(_, end)| end <= *cut);
            if spans.get(before).is_some_and(|&(start, _)| start < *cut) {
                return false;
            }
            if before > 0 {
                *cut = *cut - spans[before - 1].1 + marker_ends[before - 1];
            }
            true
        });
        Cow::Owned(redacted)
    }

    pub(crate) fn contains_secret(&self, text: &str) -> bool {
        if self.values.is_empty() {
            return false;
        }
        if self
            .values
            .iter()
            .any(|value| text.contains(value.as_str()))
            || !self.find_multiline_spans(text.as_bytes()).is_empty()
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

    /// Redacts every held secret inside a parsed JSON document in place while keeping valid JSON
    /// syntax: strings and object keys are redacted in place (allocating deterministic unique
    /// secret-free names on key collision rather than overwriting existing entries), and matching
    /// numbers, booleans, or `null` tokens become JSON strings containing the redacted value.
    ///
    /// Returns `Ok(true)` if any key or value changed, or `Err` if colliding redacted object keys
    /// cannot be assigned unique secret-free names within bounded attempts.
    pub(crate) fn redact_json_value(&self, value: &mut serde_json::Value) -> Result<bool, String> {
        if self.values.is_empty() {
            return Ok(false);
        }
        match value {
            serde_json::Value::String(s) => match self.redact(s) {
                Cow::Borrowed(_) => Ok(false),
                Cow::Owned(redacted) => {
                    *s = redacted;
                    Ok(true)
                }
            },
            serde_json::Value::Number(n) => {
                let rendered = n.to_string();
                if let Cow::Owned(redacted) = self.redact(&rendered) {
                    *value = serde_json::Value::String(redacted);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            serde_json::Value::Bool(b) => {
                let rendered = if *b { "true" } else { "false" };
                if let Cow::Owned(redacted) = self.redact(rendered) {
                    *value = serde_json::Value::String(redacted);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            serde_json::Value::Null => {
                if let Cow::Owned(redacted) = self.redact("null") {
                    *value = serde_json::Value::String(redacted);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            serde_json::Value::Array(items) => {
                let mut changed = false;
                for item in items {
                    if self.redact_json_value(item)? {
                        changed = true;
                    }
                }
                Ok(changed)
            }
            serde_json::Value::Object(map) => self.redact_json_map(map),
        }
    }

    fn redact_json_map(
        &self,
        map: &mut serde_json::Map<String, serde_json::Value>,
    ) -> Result<bool, String> {
        let mut orig_keys = Vec::with_capacity(map.len());
        let mut values = Vec::with_capacity(map.len());
        let mut changed_any = false;
        for (orig_key, mut value) in std::mem::take(map) {
            if self.redact_json_value(&mut value)? {
                changed_any = true;
            }
            orig_keys.push(orig_key);
            values.push(value);
        }
        let (final_keys, keys_changed) = self.redact_object_keys(&orig_keys)?;
        if keys_changed {
            changed_any = true;
        }
        for (key, value) in final_keys.into_iter().zip(values) {
            map.insert(key, value);
        }
        Ok(changed_any)
    }

    /// Redacts JSON object keys in place using the kernel's non-overwriting collision policy:
    /// unchanged keys keep their original names, and colliding redacted keys receive deterministic
    /// unique secret-free names in the same order as `orig_keys`.
    ///
    /// Returns `(final_keys, changed_any)`.
    pub(crate) fn redact_object_keys(
        &self,
        orig_keys: &[String],
    ) -> Result<(Vec<String>, bool), String> {
        if self.values.is_empty() || orig_keys.is_empty() {
            return Ok((orig_keys.to_vec(), false));
        }
        let mut changed_any = false;
        let mut redacted_keys = Vec::with_capacity(orig_keys.len());
        for orig_key in orig_keys {
            match self.redact(orig_key) {
                Cow::Borrowed(_) => redacted_keys.push(orig_key.clone()),
                Cow::Owned(redacted) => {
                    changed_any = true;
                    redacted_keys.push(redacted);
                }
            }
        }
        if !changed_any {
            return Ok((redacted_keys, false));
        }
        let reserved_orig: HashSet<String> = orig_keys.iter().cloned().collect();
        let reserved_redacted: HashSet<String> = redacted_keys.iter().cloned().collect();
        let mut taken: HashSet<String> = HashSet::with_capacity(orig_keys.len());

        // Reserve unchanged keys first so a colliding secret key never displaces an existing
        // literal key (such as a literal `[REDACTED]` entry).
        for (orig_key, redacted_key) in orig_keys.iter().zip(&redacted_keys) {
            if orig_key == redacted_key {
                taken.insert(redacted_key.clone());
            }
        }
        let mut final_keys = Vec::with_capacity(orig_keys.len());
        for (orig_key, redacted_key) in orig_keys.iter().zip(redacted_keys) {
            if orig_key == &redacted_key {
                final_keys.push(redacted_key);
            } else {
                let final_key = if taken.contains(&redacted_key) {
                    self.allocate_unique_key(
                        &redacted_key,
                        &taken,
                        &reserved_orig,
                        &reserved_redacted,
                    )?
                } else {
                    redacted_key
                };
                taken.insert(final_key.clone());
                final_keys.push(final_key);
            }
        }
        Ok((final_keys, true))
    }

    /// Parses and redacts a UTF-8 JSON document while preserving exact raw numeric tokens (such as
    /// integers beyond `u64::MAX`) when unchanged, applying the kernel's non-overwriting key
    /// collision policy.
    ///
    /// Returns:
    /// - `Ok(None)` when `bytes` is not valid JSON (or exceeds `MAX_JSON_PARSE_DEPTH`) so callers
    ///   can fall back to raw-byte redaction.
    /// - `Ok(Some((out, changed)))` when `bytes` parsed as valid JSON. When `!changed`, `out` is
    ///   empty and callers may return the original bytes if raw-byte checks are clean.
    pub(crate) fn redact_json_bytes(
        &self,
        bytes: &[u8],
    ) -> Result<Option<(Vec<u8>, bool)>, String> {
        let Ok(text) = std::str::from_utf8(bytes) else {
            return Ok(None);
        };
        let Some(mut node) = parse_json_node(text) else {
            return Ok(None);
        };
        let changed = self.redact_json_node(&mut node)?;
        if !changed {
            return Ok(Some((Vec::new(), false)));
        }
        let mut out = Vec::with_capacity(bytes.len());
        write_json_node(&node, &mut out);
        Ok(Some((out, true)))
    }

    fn redact_json_node(&self, node: &mut JsonNode) -> Result<bool, String> {
        if self.values.is_empty() {
            return Ok(false);
        }
        match node {
            JsonNode::Null => {
                if let Cow::Owned(redacted) = self.redact("null") {
                    *node = JsonNode::String(redacted);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            JsonNode::Bool(b) => {
                let rendered = if *b { "true" } else { "false" };
                if let Cow::Owned(redacted) = self.redact(rendered) {
                    *node = JsonNode::String(redacted);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            JsonNode::Number(raw) => {
                if let Cow::Owned(redacted) = self.redact(raw) {
                    *node = JsonNode::String(redacted);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            JsonNode::String(s) => match self.redact(s) {
                Cow::Borrowed(_) => Ok(false),
                Cow::Owned(redacted) => {
                    *s = redacted;
                    Ok(true)
                }
            },
            JsonNode::Array(items) => {
                let mut changed = false;
                for item in items {
                    if self.redact_json_node(item)? {
                        changed = true;
                    }
                }
                Ok(changed)
            }
            JsonNode::Object(entries) => {
                let mut orig_keys = Vec::with_capacity(entries.len());
                let mut changed = false;
                for (key, value) in entries.iter_mut() {
                    if self.redact_json_node(value)? {
                        changed = true;
                    }
                    orig_keys.push(key.clone());
                }
                let (final_keys, keys_changed) = self.redact_object_keys(&orig_keys)?;
                if keys_changed {
                    changed = true;
                    for ((key, _), new_key) in entries.iter_mut().zip(final_keys) {
                        *key = new_key;
                    }
                }
                Ok(changed)
            }
        }
    }

    fn allocate_unique_key(
        &self,
        base: &str,
        taken: &HashSet<String>,
        reserved_orig: &HashSet<String>,
        reserved_redacted: &HashSet<String>,
    ) -> Result<String, String> {
        let is_usable = |candidate: &str| {
            !taken.contains(candidate)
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

    /// The byte spans of every match of every value in `text` (literal, Git-decorated multiline,
    /// and through bounded JSON escape encoding/decoding), overlapping matches included, sorted
    /// and with overlapping spans merged.
    pub(crate) fn matches(&self, text: &str) -> Vec<(usize, usize)> {
        if self.values.is_empty() {
            return Vec::new();
        }
        let mut spans = self.find_literal_spans(text);
        spans.extend(self.find_multiline_spans(text.as_bytes()));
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
                for (dec_start, dec_end) in self
                    .find_literal_spans(&decoded)
                    .into_iter()
                    .chain(self.find_multiline_spans(decoded.as_bytes()))
                {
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
        merge_spans(spans)
    }

    /// `bytes` with every secret value replaced by [`REDACTED`].
    ///
    /// Mirrors [`Secrets::redact`] for raw (possibly non-UTF-8) buffers: overlapping matches
    /// become one marker, line breaks inside matched spans are preserved, and if the redacted
    /// output still contains any held value, the whole buffer is cleared.
    ///
    /// Bytes that are not valid UTF-8 are searched as tools read them, with `U+FFFD` for each
    /// ill-formed sequence, so such a buffer gets the same search as valid text. Every byte
    /// outside a match stays as it is.
    pub fn redact_bytes<'a>(&self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        if self.values.is_empty() || bytes.is_empty() {
            return Cow::Borrowed(bytes);
        }
        let text = String::from_utf8_lossy(bytes);
        let mut spans = self.matches(&text);
        if spans.is_empty() {
            return Cow::Borrowed(bytes);
        }
        if matches!(text, Cow::Owned(_)) {
            lossy_spans_to_raw(bytes, &mut spans);
        }
        Cow::Owned(self.redact_bytes_prefix_spans(bytes, bytes.len(), &spans))
    }

    /// Finalizes a bounded raw byte capture into redacted UTF-8 text of at most `raw_cap` bytes.
    ///
    /// Uses bytes in `bytes[raw_cap..]` strictly as lookahead for both raw UTF-8 and lossy-decoded
    /// `U+FFFD` secret matching without ever emitting bytes sourced from raw offsets `>= raw_cap`.
    /// When `stream_end` is [`StreamEnd::Incomplete`] (for example, a timed-out sandbox command),
    /// any trailing proper prefix of a held secret is also suppressed before bounding while
    /// preserving unrelated partial output.
    pub fn finalize_bounded_bytes(
        &self,
        bytes: &[u8],
        raw_cap: usize,
        stream_end: StreamEnd,
    ) -> BoundedRedactedText {
        self.finalize_bounded_bytes_with_extra_spans(bytes, raw_cap, stream_end, |_, _| Vec::new())
    }

    /// Like [`Secrets::finalize_bounded_bytes`], also merging caller-supplied extra byte spans
    /// computed on the lossy-decoded buffer (such as consecutive porcelain blame source lines
    /// mapped back to porcelain byte offsets) before applying redaction and bounding.
    pub(crate) fn finalize_bounded_bytes_with_extra_spans(
        &self,
        bytes: &[u8],
        raw_cap: usize,
        stream_end: StreamEnd,
        extra_spans: impl FnOnce(&str, usize) -> Vec<(usize, usize)>,
    ) -> BoundedRedactedText {
        let raw_truncated = stream_end == StreamEnd::Truncated || bytes.len() > raw_cap;
        let source = if stream_end == StreamEnd::Truncated {
            trim_incomplete_utf8_tail_slice(bytes)
        } else {
            bytes
        };
        let raw_limit = source.len().min(raw_cap);

        if self.values.is_empty() {
            let (mut text, decoded_limit) =
                lossy_decode_with_limit(source, raw_limit, raw_truncated);
            text.truncate(decoded_limit);
            let bytes_cut = bound_text(&mut text, raw_cap);
            return BoundedRedactedText {
                text,
                truncated: raw_truncated || bytes_cut > 0,
            };
        }

        let effective_raw_limit = if stream_end == StreamEnd::Incomplete {
            let trailing = self.longest_trailing_prefix_len(source);
            raw_limit.min(source.len().saturating_sub(trailing))
        } else {
            raw_limit
        };

        // Every valid UTF-8 secret occurring in `source` also occurs verbatim in the lossy UTF-8
        // decode (ill-formed maximal subparts never swallow valid UTF-8 leading bytes), and
        // decoding with lookahead also catches secrets containing U+FFFD formed by invalid bytes
        // on either side of `raw_cap`.
        let (decoded, decoded_limit) =
            lossy_decode_with_limit(source, effective_raw_limit, raw_truncated);

        let mut effective_decoded_limit = if stream_end == StreamEnd::Incomplete {
            let trailing = self.longest_trailing_prefix_len(decoded.as_bytes());
            let mut prefix_start = decoded.len().saturating_sub(trailing);
            while !decoded.is_char_boundary(prefix_start) {
                prefix_start -= 1;
            }
            decoded_limit.min(prefix_start)
        } else {
            decoded_limit
        };

        let mut spans = self.matches(&decoded);
        spans.extend(extra_spans(&decoded, effective_decoded_limit));
        match stream_end {
            StreamEnd::Truncated => {
                if let Some(orig_start) =
                    self.trailing_unresolved_prefix_start(&decoded, effective_decoded_limit)
                {
                    spans.push((orig_start, decoded.len()));
                }
            }
            StreamEnd::Incomplete => {
                if let Some(orig_start) =
                    self.trailing_unresolved_prefix_start(&decoded, effective_decoded_limit)
                {
                    let mut end = orig_start;
                    while !decoded.is_char_boundary(end) {
                        end -= 1;
                    }
                    effective_decoded_limit = effective_decoded_limit.min(end);
                }
            }
            StreamEnd::Complete => {}
        }
        let spans = merge_spans(spans);

        let redacted_bytes = if spans.is_empty() || spans[0].0 >= effective_decoded_limit {
            decoded.as_bytes()[..effective_decoded_limit].to_vec()
        } else {
            self.redact_bytes_prefix_spans(decoded.as_bytes(), effective_decoded_limit, &spans)
        };
        let mut text = String::from_utf8(redacted_bytes)
            .expect("redacted UTF-8 prefix must remain valid UTF-8");

        if stream_end == StreamEnd::Incomplete {
            let post_trailing = self.longest_trailing_prefix_len(text.as_bytes());
            if post_trailing > 0 {
                let mut end = text.len().saturating_sub(post_trailing);
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
        }

        let bytes_cut = bound_text(&mut text, raw_cap);
        BoundedRedactedText {
            text,
            truncated: raw_truncated || bytes_cut > 0,
        }
    }

    /// Applies precomputed merged `spans` to `bytes[..limit]`, using spans that start before
    /// `limit` and extend past it to redact straddling secrets without emitting bytes from
    /// `>= limit`. Preserves line breaks inside each replaced span and clears the buffer on
    /// marker collision.
    fn redact_bytes_prefix_spans(
        &self,
        bytes: &[u8],
        limit: usize,
        spans: &[(usize, usize)],
    ) -> Vec<u8> {
        let mut redacted = Vec::with_capacity(limit);
        let mut kept_from = 0usize;
        for &(start, end) in spans {
            if start >= limit {
                break;
            }
            redacted.extend_from_slice(&bytes[kept_from..start]);
            push_redacted_span(&bytes[start..end.min(limit)], &mut redacted);
            kept_from = end;
            if end >= limit {
                break;
            }
        }
        if kept_from < limit {
            redacted.extend_from_slice(&bytes[kept_from..limit]);
        }
        if self.contains_secret(&String::from_utf8_lossy(&redacted)) {
            redacted.clear();
        }
        redacted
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

    /// Matches held multiline secrets across raw line breaks (`\r\n`, `\n`, `\r`) and optional Git
    /// line decorations (`+`, `-`, `\t`, or 1..=4 spaces for `git diff`, `git blame --porcelain`,
    /// and `git log`). Emits one span per non-empty secret line so Git diff/blame/log line
    /// decorations and blank lines remain intact.
    fn find_multiline_spans(&self, bytes: &[u8]) -> Vec<(usize, usize)> {
        if self.multiline_secrets.is_empty() || bytes.is_empty() {
            return Vec::new();
        }
        let mut spans = Vec::new();
        for lines in &self.multiline_secrets {
            if lines.len() < 2 {
                continue;
            }
            let first = lines[0].as_bytes();
            if first.is_empty() {
                let mut matched = Vec::new();
                if match_multiline_tail(bytes, 0, &lines[1..], &mut matched) {
                    spans.extend(matched);
                }
                let mut i = 0;
                while i < bytes.len() {
                    if let Some(after_nl) = match_line_break(bytes, i) {
                        let mut matched = Vec::new();
                        if match_multiline_tail(bytes, after_nl, &lines[1..], &mut matched) {
                            spans.extend(matched);
                        }
                        i = after_nl;
                    } else {
                        i += 1;
                    }
                }
            } else {
                let mut from = 0;
                while let Some(found) = find_bytes(&bytes[from..], first) {
                    let start = from + found;
                    let after_first = start + first.len();
                    let mut matched = Vec::with_capacity(lines.len());
                    matched.push((start, after_first));
                    if match_multiline_tail(bytes, after_first, &lines[1..], &mut matched) {
                        spans.extend(matched);
                    }
                    from = start + 1;
                }
            }
        }
        spans
    }

    /// Finds the earliest byte offset `< max_orig_start` in `text` where an unresolved trailing
    /// proper prefix of any held secret (literal, multiline, JSON-escaped, or through up to
    /// `MAX_JSON_DECODE_DEPTH` JSON escape decode layers, even if cut mid-escape) starts and
    /// reaches the end of `text`.
    pub(crate) fn trailing_unresolved_prefix_start(
        &self,
        text: &str,
        max_orig_start: usize,
    ) -> Option<usize> {
        if self.values.is_empty() || text.is_empty() || max_orig_start == 0 {
            return None;
        }
        let mut earliest: Option<usize> = None;
        let check_layer = |layer: &str, spans: &[(usize, usize)], earliest: &mut Option<usize>| {
            let trimmed_end = layer.len() - incomplete_json_escape_tail_len(layer);
            let endpoints = if trimmed_end < layer.len() {
                [Some(layer.len()), Some(trimmed_end)]
            } else {
                [Some(layer.len()), None]
            };
            for end in endpoints.into_iter().flatten() {
                if end == 0 {
                    continue;
                }
                let slice = &layer.as_bytes()[..end];
                let val_len = self.longest_trailing_prefix_len(slice);
                if val_len > 0 {
                    let dec_start = end - val_len;
                    let orig_start = spans[dec_start].0;
                    if orig_start < max_orig_start {
                        *earliest = Some(earliest.map_or(orig_start, |prev| prev.min(orig_start)));
                    }
                }
                if let Some(multi_start) = self.find_trailing_multiline_prefix_start(slice) {
                    let orig_start = spans[multi_start].0;
                    if orig_start < max_orig_start {
                        *earliest = Some(earliest.map_or(orig_start, |prev| prev.min(orig_start)));
                    }
                }
            }
        };

        let initial_spans = initial_char_spans(text);
        check_layer(text, &initial_spans, &mut earliest);

        if needs_json_escaping(text) {
            let (encoded, encoded_spans) = encode_json_interior_with_spans(text);
            let val_len = self.longest_trailing_prefix_len(encoded.as_bytes());
            if val_len > 0 {
                let enc_start = encoded.len() - val_len;
                let orig_start = encoded_spans[enc_start].0;
                if orig_start < max_orig_start {
                    earliest = Some(earliest.map_or(orig_start, |prev| prev.min(orig_start)));
                }
            }
        }

        if text.contains('\\') {
            let mut current = text.to_string();
            let mut current_spans = initial_spans;
            for _ in 0..MAX_JSON_DECODE_DEPTH {
                let Some((decoded, decoded_spans)) =
                    decode_one_json_escape_layer(&current, &current_spans)
                else {
                    break;
                };
                check_layer(&decoded, &decoded_spans, &mut earliest);
                current = decoded;
                current_spans = decoded_spans;
            }
        }
        earliest
    }

    fn find_trailing_multiline_prefix_start(&self, bytes: &[u8]) -> Option<usize> {
        if self.multiline_secrets.is_empty() || bytes.is_empty() {
            return None;
        }
        let mut earliest: Option<usize> = None;
        for lines in &self.multiline_secrets {
            if lines.len() < 2 {
                continue;
            }
            let first = lines[0].as_bytes();
            if first.is_empty() {
                if match_multiline_prefix_to_eof(bytes, 0, &lines[1..]) {
                    return Some(0);
                }
                let mut i = 0;
                while i < bytes.len() {
                    if let Some(after_nl) = match_line_break(bytes, i) {
                        if match_multiline_prefix_to_eof(bytes, after_nl, &lines[1..]) {
                            earliest = Some(earliest.map_or(i, |prev| prev.min(i)));
                            break;
                        }
                        i = after_nl;
                    } else {
                        i += 1;
                    }
                }
            } else {
                let mut from = 0;
                while let Some(found) = find_bytes(&bytes[from..], first) {
                    let start = from + found;
                    let after_first = start + first.len();
                    if match_multiline_prefix_to_eof(bytes, after_first, &lines[1..]) {
                        earliest = Some(earliest.map_or(start, |prev| prev.min(start)));
                        break;
                    }
                    from = start + 1;
                }
            }
        }
        earliest
    }

    /// The byte length of the longest non-empty proper prefix of any held secret that appears as a
    /// suffix of `bytes`, or `0` when none matches.
    fn longest_trailing_prefix_len(&self, bytes: &[u8]) -> usize {
        if bytes.is_empty() || self.values.is_empty() {
            return 0;
        }
        let mut best = 0usize;
        for value in &self.values {
            let needle = value.as_bytes();
            if needle.len().saturating_sub(1) <= best {
                continue;
            }
            let len = longest_trailing_prefix_of_needle(bytes, needle);
            if len > best {
                best = len;
            }
        }
        best
    }
}

impl OutputRedactor for Secrets {
    fn lookahead_bytes(&self) -> usize {
        self.capture_read_cap(0)
    }

    fn finalize_bounded(&self, bytes: &[u8], cap: usize, truncated: bool) -> BoundedGitOutput {
        let stream_end = if truncated {
            StreamEnd::Truncated
        } else {
            StreamEnd::Complete
        };
        let finalized = self.finalize_bounded_bytes(bytes, cap, stream_end);
        BoundedGitOutput::new(finalized.text, finalized.truncated)
    }

    fn redact_text(&self, text: &str) -> Option<String> {
        match self.redact(text) {
            Cow::Borrowed(_) => None,
            Cow::Owned(redacted) => Some(redacted),
        }
    }

    fn redact_object_keys(&self, keys: &[String]) -> Result<Vec<String>, String> {
        self.redact_object_keys(keys).map(|(keys, _)| keys)
    }
}

impl fmt::Debug for Secrets {
    // Never prints a value or an origin credential.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secrets({} values)", self.values.len())
    }
}

/// Replaces `span` in `out` with [`REDACTED`], preserving `\r\n`, `\n`, and `\r` line breaks so
/// multiline secrets never shift subsequent line numbers.
fn push_redacted_span(span: &[u8], out: &mut Vec<u8>) {
    if !span.iter().any(|&b| b == b'\n' || b == b'\r') {
        out.extend_from_slice(REDACTED.as_bytes());
        return;
    }
    let mut i = 0;
    let mut seg_start = 0;
    while i < span.len() {
        if span[i] == b'\r' || span[i] == b'\n' {
            if i > seg_start {
                out.extend_from_slice(REDACTED.as_bytes());
            }
            if span[i] == b'\r' && i + 1 < span.len() && span[i + 1] == b'\n' {
                out.extend_from_slice(b"\r\n");
                i += 2;
            } else {
                out.push(span[i]);
                i += 1;
            }
            seg_start = i;
        } else {
            i += 1;
        }
    }
    if seg_start < span.len() {
        out.extend_from_slice(REDACTED.as_bytes());
    }
}

fn merge_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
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

/// Moves `spans`, found in the lossy UTF-8 decode of `bytes`, to the same places in `bytes`. The
/// spans are sorted, do not overlap, and start and end at character boundaries, so one pass over
/// `bytes` moves them all.
fn lossy_spans_to_raw(bytes: &[u8], spans: &mut [(usize, usize)]) {
    let mut offsets = spans
        .iter_mut()
        .flat_map(|(start, end)| [start, end])
        .peekable();
    let mut decoded = 0;
    let mut raw = 0;
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid().len();
        while let Some(offset) = offsets.next_if(|offset| **offset <= decoded + valid) {
            *offset = *offset - decoded + raw;
        }
        decoded += valid;
        raw += valid + chunk.invalid().len();
        if !chunk.invalid().is_empty() {
            decoded += char::REPLACEMENT_CHARACTER.len_utf8();
        }
    }
    // Only an offset at the end of the text is left.
    for offset in offsets {
        *offset = raw;
    }
}

/// Splits a secret string on `\r\n`, `\n`, and `\r`, preserving empty lines as `""`.
fn split_secret_lines(value: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let bytes = value.as_bytes();
    let mut seg_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            lines.push(value[seg_start..i].to_string());
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            seg_start = i;
        } else if bytes[i] == b'\n' {
            lines.push(value[seg_start..i].to_string());
            i += 1;
            seg_start = i;
        } else {
            i += 1;
        }
    }
    lines.push(value[seg_start..].to_string());
    lines
}

fn match_line_break(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos >= bytes.len() {
        return None;
    }
    if bytes[pos] == b'\r' {
        if pos + 1 < bytes.len() && bytes[pos + 1] == b'\n' {
            Some(pos + 2)
        } else {
            Some(pos + 1)
        }
    } else if bytes[pos] == b'\n' {
        Some(pos + 1)
    } else {
        None
    }
}

fn match_multiline_tail(
    bytes: &[u8],
    pos: usize,
    rest: &[String],
    out: &mut Vec<(usize, usize)>,
) -> bool {
    let Some((line, tail)) = rest.split_first() else {
        return true;
    };
    let Some(after_nl) = match_line_break(bytes, pos) else {
        return false;
    };
    let needle = line.as_bytes();

    let mut candidates = [0usize; 5];
    let mut count = 0usize;
    candidates[count] = after_nl;
    count += 1;
    if after_nl < bytes.len() {
        match bytes[after_nl] {
            b'+' | b'-' | b'\t' => {
                candidates[count] = after_nl + 1;
                count += 1;
            }
            b' ' => {
                let mut spaces = 0;
                while spaces < 4
                    && after_nl + spaces < bytes.len()
                    && bytes[after_nl + spaces] == b' '
                {
                    spaces += 1;
                    candidates[count] = after_nl + spaces;
                    count += 1;
                }
            }
            _ => {}
        }
    }

    for &start in &candidates[..count] {
        if bytes[start..].starts_with(needle) {
            let after_line = start + needle.len();
            let saved_len = out.len();
            if !needle.is_empty() {
                out.push((start, after_line));
            }
            if tail.is_empty() || match_multiline_tail(bytes, after_line, tail, out) {
                return true;
            }
            out.truncate(saved_len);
        }
    }
    false
}

/// Drops at most 3 trailing bytes if they form an incomplete UTF-8 scalar value.
fn trim_incomplete_utf8_tail_slice(bytes: &[u8]) -> &[u8] {
    let len = bytes.len();
    let start = len.saturating_sub(3);
    for i in (start..len).rev() {
        let b = bytes[i];
        if (b & 0b1100_0000) == 0b1000_0000 {
            continue;
        }
        let expected = if b < 0x80 {
            1
        } else if (b & 0b1110_0000) == 0b1100_0000 {
            2
        } else if (b & 0b1111_0000) == 0b1110_0000 {
            3
        } else if (b & 0b1111_1000) == 0b1111_0000 {
            4
        } else {
            return bytes;
        };
        if len - i < expected {
            return &bytes[..i];
        }
        return bytes;
    }
    bytes
}

/// Lossily decodes `bytes` into UTF-8 while tracking the exact UTF-8 byte offset in the decoded
/// string corresponding to `raw_limit` (`<= bytes.len()`).
///
/// If `raw_limit` cuts inside a valid multibyte UTF-8 scalar (or a multibyte ill-formed sequence
/// when `trim_split_tail` is true), the returned `decoded_limit` backs down to the boundary before
/// that scalar so partial scalars never turn into spurious U+FFFD characters or admit lookahead
/// bytes.
fn lossy_decode_with_limit(
    bytes: &[u8],
    raw_limit: usize,
    trim_split_tail: bool,
) -> (String, usize) {
    debug_assert!(raw_limit <= bytes.len());
    let mut decoded = String::with_capacity(bytes.len());
    let mut decoded_limit: Option<usize> = (raw_limit == 0).then_some(0);
    let mut raw_pos = 0usize;

    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        if !valid.is_empty() {
            let chunk_start = raw_pos;
            let chunk_end = raw_pos + valid.len();
            let decoded_start = decoded.len();
            decoded.push_str(valid);
            if decoded_limit.is_none() && raw_limit <= chunk_end {
                let mut rel = raw_limit - chunk_start;
                while !valid.is_char_boundary(rel) {
                    rel -= 1;
                }
                decoded_limit = Some(decoded_start + rel);
            }
            raw_pos = chunk_end;
        }
        let invalid = chunk.invalid();
        if !invalid.is_empty() {
            let chunk_end = raw_pos + invalid.len();
            let decoded_start = decoded.len();
            decoded.push('\u{FFFD}');
            if decoded_limit.is_none() && raw_limit <= chunk_end {
                if raw_limit == chunk_end || !trim_split_tail {
                    decoded_limit = Some(decoded.len());
                } else {
                    decoded_limit = Some(decoded_start);
                }
            }
            raw_pos = chunk_end;
        }
    }

    let limit = decoded_limit.unwrap_or(decoded.len());
    (decoded, limit)
}

/// Returns the first byte offset of non-empty `needle` in `haystack`, if any.
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    let mut i = 0;
    while i <= last_start {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Whether `needle`, which is not empty, occurs in `haystack`.
pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    find_bytes(haystack, needle).is_some()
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

/// Returns the length of the longest non-empty proper prefix of `needle` that is a suffix of
/// `haystack`, in `O(min(haystack.len(), needle.len()))` time via KMP prefix function.
fn longest_trailing_prefix_of_needle(haystack: &[u8], needle: &[u8]) -> usize {
    if haystack.is_empty() || needle.len() < 2 {
        return 0;
    }
    let tail_len = haystack.len().min(needle.len() - 1);
    let tail = &haystack[haystack.len() - tail_len..];
    let pattern = &needle[..tail_len];

    let mut pi = vec![0usize; pattern.len()];
    let mut k = 0usize;
    for i in 1..pattern.len() {
        while k > 0 && pattern[k] != pattern[i] {
            k = pi[k - 1];
        }
        if pattern[k] == pattern[i] {
            k += 1;
        }
        pi[i] = k;
    }

    let mut matched = 0usize;
    for &b in tail {
        while matched > 0 && pattern[matched] != b {
            matched = pi[matched - 1];
        }
        if pattern[matched] == b {
            matched += 1;
        }
    }
    matched
}

fn match_multiline_prefix_to_eof(bytes: &[u8], pos: usize, rest: &[String]) -> bool {
    let Some((line, tail)) = rest.split_first() else {
        return false;
    };
    if pos == bytes.len() {
        return true;
    }
    if pos + 1 == bytes.len() && bytes[pos] == b'\r' {
        return true;
    }
    let Some(after_nl) = match_line_break(bytes, pos) else {
        return false;
    };
    if after_nl == bytes.len() {
        return true;
    }
    let needle = line.as_bytes();

    let mut candidates = [0usize; 5];
    let mut count = 0usize;
    candidates[count] = after_nl;
    count += 1;
    match bytes[after_nl] {
        b'+' | b'-' | b'\t' => {
            candidates[count] = after_nl + 1;
            count += 1;
        }
        b' ' => {
            let mut spaces = 0;
            while spaces < 4 && after_nl + spaces < bytes.len() && bytes[after_nl + spaces] == b' '
            {
                spaces += 1;
                candidates[count] = after_nl + spaces;
                count += 1;
            }
        }
        _ => {}
    }

    for &start in &candidates[..count] {
        if start == bytes.len() {
            return true;
        }
        let rem = &bytes[start..];
        if rem.len() < needle.len() && needle.starts_with(rem) {
            return true;
        }
        if rem.starts_with(needle) {
            let after_line = start + needle.len();
            if !tail.is_empty() && match_multiline_prefix_to_eof(bytes, after_line, tail) {
                return true;
            }
        }
    }
    false
}

fn is_unescaped_backslash(bytes: &[u8], pos: usize) -> bool {
    if bytes.get(pos) != Some(&b'\\') {
        return false;
    }
    let mut backslashes = 0usize;
    let mut i = pos;
    while i > 0 && bytes[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    backslashes.is_multiple_of(2)
}

/// Returns the byte length of any trailing incomplete JSON escape sequence at the end of `text`
/// (`\`, `\u`, `\uH`..`\uHHH`, or a high surrogate `\uD800`..`\uDBFF` followed by an incomplete low
/// surrogate `\`, `\u`, `\uH`..`\uHHH`), or `0` when none is present.
fn incomplete_json_escape_tail_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    // 1. High surrogate `\uHHHH` (6 bytes) plus 0..=5 bytes of an incomplete `\uLLLL` low surrogate.
    for tail_len in (6..=11).rev() {
        if len < tail_len {
            continue;
        }
        let pos = len - tail_len;
        if is_unescaped_backslash(bytes, pos)
            && bytes[pos + 1] == b'u'
            && let Some(u1) = text.get(pos + 2..pos + 6).and_then(parse_hex4)
            && (0xD800..=0xDBFF).contains(&u1)
        {
            let rem = &bytes[pos + 6..];
            let valid_rem = match rem.len() {
                0 => true,
                1 => rem[0] == b'\\',
                2..=5 => {
                    rem[0] == b'\\' && rem[1] == b'u' && rem[2..].iter().all(u8::is_ascii_hexdigit)
                }
                _ => false,
            };
            if valid_rem {
                return tail_len;
            }
        }
    }
    // 2. Incomplete `\u` escape (`\u`, `\uH`, `\uHH`, `\uHHH`).
    for tail_len in (2..=5).rev() {
        if len < tail_len {
            continue;
        }
        let pos = len - tail_len;
        if is_unescaped_backslash(bytes, pos)
            && bytes[pos + 1] == b'u'
            && bytes[pos + 2..].iter().all(u8::is_ascii_hexdigit)
        {
            return tail_len;
        }
    }
    // 3. Lone trailing unescaped backslash.
    if is_unescaped_backslash(bytes, len - 1) {
        return 1;
    }
    0
}

enum JsonNode {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonNode>),
    Object(Vec<(String, JsonNode)>),
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        JsonParser {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonNode> {
        if depth > MAX_JSON_PARSE_DEPTH {
            return None;
        }
        self.skip_ws();
        let &b = self.bytes.get(self.pos)?;
        match b {
            b'n' => self.parse_literal(b"null").map(|()| JsonNode::Null),
            b't' => self.parse_literal(b"true").map(|()| JsonNode::Bool(true)),
            b'f' => self.parse_literal(b"false").map(|()| JsonNode::Bool(false)),
            b'"' => self.parse_string().map(JsonNode::String),
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonNode::Number),
            b'[' => self.parse_array(depth + 1),
            b'{' => self.parse_object(depth + 1),
            _ => None,
        }
    }

    fn parse_literal(&mut self, lit: &[u8]) -> Option<()> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Some(())
        } else {
            None
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let &esc = self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self.src.get(self.pos..self.pos + 4)?;
                            let u1 = parse_hex4(hex)?;
                            self.pos += 4;
                            if (0xD800..=0xDBFF).contains(&u1) {
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return None;
                                }
                                self.pos += 2;
                                let hex2 = self.src.get(self.pos..self.pos + 4)?;
                                let u2 = parse_hex4(hex2)?;
                                if !(0xDC00..=0xDFFF).contains(&u2) {
                                    return None;
                                }
                                self.pos += 4;
                                let code = 0x10000
                                    + (u32::from(u1 - 0xD800) << 10)
                                    + u32::from(u2 - 0xDC00);
                                out.push(char::from_u32(code)?);
                            } else if (0xDC00..=0xDFFF).contains(&u1) {
                                return None;
                            } else {
                                out.push(char::from_u32(u32::from(u1))?);
                            }
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None,
                _ => {
                    let ch = self.src[self.pos..].chars().next()?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        None
    }

    fn parse_number(&mut self) -> Option<String> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.bytes.get(self.pos)? {
            b'0' => {
                self.pos += 1;
            }
            b'1'..=b'9' => {
                self.pos += 1;
                while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Some(self.src[start..self.pos].to_string())
    }

    fn parse_array(&mut self, depth: usize) -> Option<JsonNode> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Some(JsonNode::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.bytes.get(self.pos)? {
                b',' => {
                    self.pos += 1;
                }
                b']' => {
                    self.pos += 1;
                    return Some(JsonNode::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<JsonNode> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut entries = Vec::new();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Some(JsonNode::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return None;
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            entries.push((key, value));
            self.skip_ws();
            match self.bytes.get(self.pos)? {
                b',' => {
                    self.pos += 1;
                }
                b'}' => {
                    self.pos += 1;
                    return Some(JsonNode::Object(entries));
                }
                _ => return None,
            }
        }
    }
}

fn parse_json_node(src: &str) -> Option<JsonNode> {
    let mut parser = JsonParser::new(src);
    let node = parser.parse_value(0)?;
    parser.skip_ws();
    (parser.pos == parser.bytes.len()).then_some(node)
}

fn write_json_node(node: &JsonNode, out: &mut Vec<u8>) {
    match node {
        JsonNode::Null => out.extend_from_slice(b"null"),
        JsonNode::Bool(true) => out.extend_from_slice(b"true"),
        JsonNode::Bool(false) => out.extend_from_slice(b"false"),
        JsonNode::Number(raw) => out.extend_from_slice(raw.as_bytes()),
        JsonNode::String(s) => {
            let encoded = serde_json::to_string(s).expect("UTF-8 string serializes to JSON");
            out.extend_from_slice(encoded.as_bytes());
        }
        JsonNode::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_json_node(item, out);
            }
            out.push(b']');
        }
        JsonNode::Object(entries) => {
            out.push(b'{');
            for (idx, (key, value)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                let encoded = serde_json::to_string(key).expect("UTF-8 key serializes to JSON");
                out.extend_from_slice(encoded.as_bytes());
                out.push(b':');
                write_json_node(value, out);
            }
            out.push(b'}');
        }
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
    clean_text_with_cuts(secrets, text, limit, &mut Vec::new())
}

/// [`clean_text`], which also moves each byte offset in `cuts` to the same place in the result, as
/// [`Secrets::redact_with_cuts`] does, and drops each one past `limit`.
pub(crate) fn clean_text_with_cuts(
    secrets: &Secrets,
    text: &str,
    limit: usize,
    cuts: &mut Vec<usize>,
) -> (String, u64) {
    let mut text = secrets.redact_with_cuts(text, cuts).into_owned();
    let bytes_cut = bound_text(&mut text, limit);
    cuts.retain(|&cut| cut <= text.len());
    (text, bytes_cut)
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

    #[test]
    fn max_secret_len_reports_longest_value_or_zero() {
        assert_eq!(Secrets::default().max_secret_len(), 0);
        let secrets = Secrets::new(["short".to_string(), "much-longer-secret".to_string()]);
        assert_eq!(secrets.max_secret_len(), "much-longer-secret".len());
    }

    #[test]
    fn redact_bytes_handles_binary_and_overlapping_secrets() {
        let secrets = Secrets::new(["abcd".to_string(), "cdef".to_string()]);
        let mut raw = vec![0xff, 0x00];
        raw.extend_from_slice(b"abcdef");
        raw.extend_from_slice(&[0xfe, 0x01]);
        let redacted = secrets.redact_bytes(&raw);
        let mut expected = vec![0xff, 0x00];
        expected.extend_from_slice(REDACTED.as_bytes());
        expected.extend_from_slice(&[0xfe, 0x01]);
        assert_eq!(redacted.as_ref(), expected.as_slice());
        assert!(matches!(
            secrets.redact_bytes(&[0xff, 0x00]),
            Cow::Borrowed(_)
        ));
    }

    /// Every spelling that [`Secrets::redact_bytes`] finds in valid text, it finds in the same text
    /// next to a byte that is not valid UTF-8, and it changes no other byte.
    #[test]
    fn redact_bytes_finds_every_spelling_next_to_invalid_utf8() {
        // (held value, spelling in the file)
        let cases: &[(&str, &[u8])] = &[
            ("tok_MADEUP-SECRET98765", br"tok_\u004dADEUP-SECRET98765"),
            ("tok_MADEUP.SECRET98765", br"tok_\u004dADEUP.SECRET98765"),
            ("tok_MADEUP/SECRET98765", br"tok_MADEUP\/SECRET98765"),
            ("tok_MADEUP::SECRET98765", br"tok_\u004dADEUP::SECRET98765"),
            ("#MADEUPHASHSECRET98765", br"#\u004dADEUPHASHSECRET98765"),
            // Two JSON layers.
            ("tok_MADEUP-SECRET98765", br"tok_\\u004dADEUP-SECRET98765"),
            ("tok\"MADEUP\\SECRET98765", br#"tok\"MADEUP\\SECRET98765"#),
            // Tools read an invalid byte as U+FFFD, so it can complete a value that holds one.
            ("tok_\u{fffd}-SECRET98765", b"tok_\xff-SECRET98765"),
            ("tok_\u{fffd}-SECRET98765", b"tok_\xe2\x82-SECRET98765"),
            ("\u{fffd}tok_SECRET98765", b"\xfftok_SECRET98765"),
            ("tok_SECRET98765\u{fffd}", b"tok_SECRET98765\xf0\x9f\x98"),
            (
                "tok_é😀-SECRET98765",
                br"tok_\u00e9\ud83d\ude00-SECRET98765",
            ),
            ("tok_MADEUP-SECRET98765", b"tok_MADEUP-SECRET98765"),
        ];
        // Invalid sequences of 1, 2 and 3 bytes, a NUL, and valid characters of 2 to 4 bytes.
        let before: &[u8] =
            b"// \xff\r\n\xe2\x82 \xf0\x9f\x98\n\0caf\xc3\xa9 \xf0\x9f\x98\x80 x = ";
        let after: &[u8] = b";\n\xc3\xa9\xfe \xe2\x82\n// end \xff";
        for (value, spelling) in cases {
            let secrets = Secrets::new([value.to_string()]);
            let raw = [before, spelling, b" + ", spelling, after].concat();
            let want = [
                before,
                REDACTED.as_bytes(),
                b" + ",
                REDACTED.as_bytes(),
                after,
            ]
            .concat();
            assert_eq!(
                secrets.redact_bytes(&raw).as_ref(),
                want,
                "{value:?} as {:?}",
                String::from_utf8_lossy(spelling)
            );
            let without = [before, after].concat();
            assert!(
                matches!(secrets.redact_bytes(&without), Cow::Borrowed(_)),
                "{value:?}"
            );
        }
    }

    #[test]
    fn redact_bytes_keeps_line_breaks_next_to_invalid_utf8() {
        let secrets = Secrets::new(["FIRST_TOKEN_123\nSECOND_TOKEN_456".to_string()]);
        assert_eq!(
            secrets
                .redact_bytes(b"\xff\n+FIRST_TOKEN_123\r\n+SECOND_TOKEN_456\n\xe2\x82 line 4\n")
                .as_ref(),
            b"\xff\n+[REDACTED]\r\n+[REDACTED]\n\xe2\x82 line 4\n"
        );
        assert_eq!(
            secrets
                .redact_bytes(b"\xff\nFIRST_TOKEN_123\nSECOND_TOKEN_456\n\xe2\x82 line 4\n")
                .as_ref(),
            b"\xff\n[REDACTED]\n[REDACTED]\n\xe2\x82 line 4\n"
        );
    }

    /// A value that the marker completes clears the buffer, as in valid text.
    #[test]
    fn redact_bytes_clears_invalid_utf8_that_still_holds_a_value() {
        let secrets = Secrets::new(["MADEUP-98765".to_string(), "]\u{fffd}x".to_string()]);
        assert_eq!(secrets.redact_bytes(b"a MADEUP-98765\xffx").as_ref(), b"");
    }

    /// Each offset keeps its place in the text, and an offset without a place is dropped.
    #[test]
    fn a_cut_offset_moves_with_the_text_or_is_dropped() {
        let secrets = Secrets::new(["LONG-SECRET-98765".to_string(), "ab".to_string()]);
        let check = |text: &str, cut: usize, limit: usize, want: Option<&str>| {
            let mut cuts = vec![cut];
            let (clean, _) = clean_text_with_cuts(&secrets, text, limit, &mut cuts);
            assert_eq!(clean, clean_text(&secrets, text, limit).0);
            let before: Vec<&str> = cuts.iter().map(|&cut| &clean[..cut]).collect();
            assert_eq!(
                before,
                Vec::from_iter(want),
                "{text:?} cut at {cut}, limit {limit}"
            );
        };
        let text = "x LONG-SECRET-98765 y ab z|end";
        let cut = text.find('|').unwrap();
        // No secret, a longer one and a shorter one before the offset.
        check("no value|end", 8, 99, Some("no value"));
        check(text, cut, 99, Some("x [REDACTED] y [REDACTED] z"));
        check(text, 0, 99, Some(""));
        check(text, 1, 99, Some("x"));
        // At each end of a value, and inside it.
        check(text, 2, 99, Some("x "));
        check(text, 19, 99, Some("x [REDACTED]"));
        check(text, 3, 99, None);
        check(text, 18, 99, None);
        // At the end of the text, and past it.
        check("no value", 8, 99, Some("no value"));
        check("no value", 9, 99, None);
        check(text, usize::MAX, 99, None);
        // At the bound, and past it.
        check(text, cut, 27, Some("x [REDACTED] y [REDACTED] z"));
        check(text, cut, 26, None);
        // At each end of a character, and inside it.
        check("ab é", 3, 99, Some("[REDACTED] "));
        check("ab é", 4, 99, None);
        check("ab é", 5, 99, Some("[REDACTED] é"));
        // A cleared text has no place for any offset.
        let clears = Secrets::new(["ab".to_string(), "]c".to_string()]);
        let mut cuts = vec![0, 3];
        assert_eq!(clears.redact_with_cuts("abc", &mut cuts), "");
        assert!(cuts.is_empty(), "{cuts:?}");
    }

    #[test]
    fn finalize_bounded_bytes_redacts_straddling_secret_and_never_pulls_in_lookahead_tail() {
        let secret = format!("planted-{}", "Q".repeat(7_000));
        let secrets = Secrets::new([secret.clone()]);
        assert_eq!(secrets.max_secret_len(), 7_008);

        // 1. Secret straddling `raw_cap` at 1 byte, 8 bytes, and half-length.
        for visible_prefix in [1usize, 8, secret.len() / 2] {
            let lead = b"lead-";
            let raw_cap = lead.len() + visible_prefix;
            let mut stream = Vec::new();
            stream.extend_from_slice(lead);
            stream.extend_from_slice(secret.as_bytes());
            stream.extend_from_slice(b"-tail");
            let cap_read = secrets.capture_read_cap(raw_cap);
            let buf = &stream[..cap_read.min(stream.len())];
            let stream_end = if stream.len() > cap_read {
                StreamEnd::Truncated
            } else {
                StreamEnd::Complete
            };
            let out = secrets.finalize_bounded_bytes(buf, raw_cap, stream_end);
            assert!(out.truncated, "visible_prefix={visible_prefix}");
            assert!(out.text.len() <= raw_cap, "visible_prefix={visible_prefix}");
            assert!(out.text.starts_with("lead-"), "{}", out.text);
            let tail = &out.text[lead.len()..];
            assert!(
                REDACTED.starts_with(tail) && !tail.is_empty(),
                "visible_prefix={visible_prefix}: leaked `{tail}`"
            );
            if visible_prefix >= REDACTED.len() {
                assert_eq!(out.text, "lead-[REDACTED]");
            }
        }

        // 2. Two-secret lookahead-shrinkage edge case:
        //    First secret inside `0..raw_cap` shrinks the output by 6,998 bytes, while a second
        //    secret starts past `raw_cap` and is only partially present in the lookahead window.
        //    Because raw offsets >= `raw_cap` are never emitted, the second secret's prefix must
        //    never appear in the output.
        let raw_cap = 10_000usize;
        let mut stream = Vec::new();
        stream.extend_from_slice(&vec![b'a'; 1_000]);
        stream.extend_from_slice(secret.as_bytes()); // 1000..8008
        stream.extend_from_slice(&vec![b'b'; 2_992]); // 8008..11000 (crosses raw_cap at 10_000)
        stream.extend_from_slice(secret.as_bytes()); // 11000..18008 (cut in lookahead)
        let cap_read = secrets.capture_read_cap(raw_cap);
        let buf = &stream[..cap_read.min(stream.len())];
        let out = secrets.finalize_bounded_bytes(buf, raw_cap, StreamEnd::Truncated);
        assert!(!out.text.contains("planted-"));
        assert!(out.text.contains(REDACTED));
        assert!(out.truncated);
    }

    #[test]
    fn finalize_bounded_bytes_handles_lossy_utf8_lookahead_and_incomplete_streams() {
        // M2: Secret containing U+FFFD formed by invalid bytes on both sides of the cut.
        let lossy_secret = "PRELUDE\u{FFFD}tail".to_string();
        let secrets = Secrets::new([lossy_secret]);
        let mut raw = vec![b'a'; 122];
        raw.push(0xff);
        raw.extend_from_slice(b"PRELUDE");
        raw.push(0xff);
        raw.extend_from_slice(b"tail");
        for cap in [128usize, 129, 133] {
            let out = secrets.finalize_bounded_bytes(&raw, cap, StreamEnd::Complete);
            assert!(out.truncated, "cap={cap}");
            assert!(out.text.len() <= cap, "cap={cap}, len={}", out.text.len());
            assert!(
                !out.text.contains("PRELU"),
                "cap={cap}: leaked prefix in `{}`",
                out.text
            );
        }

        // H3: Incomplete stream suppresses trailing proper prefix while preserving unrelated text.
        let secrets = Secrets::new(["PLANTED_TOKEN_END".to_string()]);
        let only_prefix = secrets.finalize_bounded_bytes(b"PLANTED_", 1024, StreamEnd::Incomplete);
        assert_eq!(only_prefix.text, "");

        let with_lead =
            secrets.finalize_bounded_bytes(b"ok\nPLANTED_", 1024, StreamEnd::Incomplete);
        assert_eq!(with_lead.text, "ok\n");

        let unrelated = secrets.finalize_bounded_bytes(
            b"unrelated partial output\n",
            1024,
            StreamEnd::Incomplete,
        );
        assert_eq!(unrelated.text, "unrelated partial output\n");

        // H4 + M1a: Multiline secret preserves line breaks in byte/stream redaction.
        let multi = Secrets::new(["FIRST_TOKEN_123\nSECOND_TOKEN_456".to_string()]);
        assert_eq!(
            multi
                .redact_bytes(b"FIRST_TOKEN_123\nSECOND_TOKEN_456\nREAL_LINE_3\n")
                .as_ref(),
            b"[REDACTED]\n[REDACTED]\nREAL_LINE_3\n"
        );
        assert_eq!(
            multi
                .redact_bytes(b"FIRST_TOKEN_123\r\nSECOND_TOKEN_456\r\nREAL_LINE_3\r\n")
                .as_ref(),
            b"[REDACTED]\r\n[REDACTED]\r\nREAL_LINE_3\r\n"
        );
        assert_eq!(
            multi
                .redact_bytes(b"+FIRST_TOKEN_123\n+SECOND_TOKEN_456\n+REAL_LINE_3\n")
                .as_ref(),
            b"+[REDACTED]\n+[REDACTED]\n+REAL_LINE_3\n"
        );

        // Overlapping full secret and trailing proper prefix on incomplete stream: neither leaks.
        let overlap = Secrets::new(["abcde".to_string(), "deXYZ".to_string()]);
        let out = overlap.finalize_bounded_bytes(b"ok\nabcdeXY", 1024, StreamEnd::Incomplete);
        assert_eq!(out.text, "ok\n[REDACTED]");
        assert!(!out.text.contains("XY"));
    }

    #[test]
    fn output_redactor_and_json_redaction_cover_straddling_and_structured_values() {
        let big = format!("PLANTED-{}", "Q".repeat(7_000));
        let secrets = Secrets::new([big.clone(), "123456".to_string()]);

        // OutputRedactor redacts a straddling secret using lookahead before cutting at cap.
        let mut buf = b"\"lead-".to_vec();
        buf.extend_from_slice(big.as_bytes());
        buf.push(b'"');
        let finalized = OutputRedactor::finalize_bounded(&secrets, &buf, 128, true);
        assert!(finalized.truncated);
        assert!(finalized.text.len() <= 128);
        assert!(!finalized.text.contains("PLANTED-"));
        assert!(finalized.text.contains(REDACTED));

        // JSON redaction preserves valid syntax for numeric, key, and escaped string values.
        let escaped = format!(
            r#"{{"key":"\u0050{}","123456":123456,"ok":true}}"#,
            &big[1..]
        );
        let mut parsed: serde_json::Value = serde_json::from_str(&escaped).unwrap();
        assert!(secrets.redact_json_value(&mut parsed).unwrap());
        assert_eq!(parsed["ok"], serde_json::Value::Bool(true));
        assert_eq!(parsed["key"], serde_json::Value::String(REDACTED.into()));
        assert_eq!(parsed[REDACTED], serde_json::Value::String(REDACTED.into()));
    }

    #[test]
    fn multiline_short_marker_colliding_line_preserves_unrelated_text_and_redacts_decorated_matches()
     {
        let secrets = Secrets::new(["E\n\nSECOND_TOKEN_456".to_string()]);

        // Unrelated text containing `E` must stay 100% intact (never cleared).
        assert_eq!(secrets.redact("REAL_LINE_3\n"), "REAL_LINE_3\n");
        assert_eq!(
            secrets.redact_bytes(b"REAL_LINE_3\n").as_ref(),
            b"REAL_LINE_3\n"
        );
        let bounded = secrets.finalize_bounded_bytes(b"REAL_LINE_3\n", 128, StreamEnd::Complete);
        assert_eq!(bounded.text, "REAL_LINE_3\n");

        // Raw and Git-decorated multiline matches are redacted while preserving decorations and
        // line breaks.
        assert_eq!(
            secrets
                .redact_bytes(b"E\n\nSECOND_TOKEN_456\nREAL_LINE_3\n")
                .as_ref(),
            b"[REDACTED]\n\n[REDACTED]\nREAL_LINE_3\n"
        );
        assert_eq!(
            secrets
                .redact_bytes(b"+E\n+\n+SECOND_TOKEN_456\n+REAL_LINE_3\n")
                .as_ref(),
            b"+[REDACTED]\n+\n+[REDACTED]\n+REAL_LINE_3\n"
        );
        assert_eq!(
            secrets
                .redact_bytes(b"    E\n    \n    SECOND_TOKEN_456\n    REAL_LINE_3\n")
                .as_ref(),
            b"    [REDACTED]\n    \n    [REDACTED]\n    REAL_LINE_3\n"
        );
        assert_eq!(
            secrets
                .redact_bytes(b"\tE\n\t\n\tSECOND_TOKEN_456\n\tREAL_LINE_3\n")
                .as_ref(),
            b"\t[REDACTED]\n\t\n\t[REDACTED]\n\tREAL_LINE_3\n"
        );

        // Long standalone line component still redacts when a cap cuts inside line 1 before line 2
        // arrives.
        let long_multi = Secrets::new(["FIRST_TOKEN_123\nSECOND_TOKEN_456".to_string()]);
        let capped = long_multi.finalize_bounded_bytes(
            b"FIRST_TOKEN_123\nSECOND_TOKEN_456",
            10,
            StreamEnd::Truncated,
        );
        assert!(!capped.text.contains("FIRST_TO"));
        assert!(capped.text.contains("[RE"));
    }

    #[test]
    fn output_redactor_preserves_colliding_keys_in_both_orders_and_exact_large_numbers() {
        let secrets = Secrets::new(["xyzxyz".to_string()]);
        let forward = OutputRedactor::redact_object_keys(
            &secrets,
            &[REDACTED.to_string(), "xyzxyz".to_string(), "ok".to_string()],
        )
        .unwrap();
        assert_eq!(forward, vec![REDACTED, "[REDACTED]#2", "ok"]);

        let reversed = OutputRedactor::redact_object_keys(
            &secrets,
            &["ok".to_string(), "xyzxyz".to_string(), REDACTED.to_string()],
        )
        .unwrap();
        assert_eq!(reversed, vec!["ok", "[REDACTED]#2", REDACTED]);

        assert_eq!(
            OutputRedactor::redact_text(&secrets, "123456789012345678901234567890"),
            None
        );
        assert_eq!(
            OutputRedactor::redact_text(&secrets, "prefix-xyzxyz-suffix"),
            Some("prefix-[REDACTED]-suffix".to_string())
        );

        // Exact-number-preserving JSON redaction keeps integers beyond u64 verbatim even when
        // sibling fields are redacted, and redacts a >u64 numeric secret itself.
        let with_sibling = br#"{"id":123456789012345678901234567890,"secret":"xyzxyz"}"#;
        let (redacted_bytes, changed) = secrets.redact_json_bytes(with_sibling).unwrap().unwrap();
        assert!(changed);
        assert_eq!(
            String::from_utf8(redacted_bytes).unwrap(),
            r#"{"id":123456789012345678901234567890,"secret":"[REDACTED]"}"#
        );

        let huge_secret = Secrets::new(["123456789012345678901234567890".to_string()]);
        let huge_doc = br#"{"id":123456789012345678901234567890,"ok":true}"#;
        let (redacted_huge, changed) = huge_secret.redact_json_bytes(huge_doc).unwrap().unwrap();
        assert!(changed);
        assert_eq!(
            String::from_utf8(redacted_huge).unwrap(),
            r#"{"id":"[REDACTED]","ok":true}"#
        );
    }

    #[test]
    fn finalize_bounded_bytes_redacts_unicode_escaped_suffix_beyond_lookahead() {
        let secret = format!("PLANTED-{}", "Q".repeat(7_000));
        let secrets = Secrets::new([secret.clone()]);
        let mut encoded_line = format!("+{}{}", &secret[..1_008], r"\u0051".repeat(6_000));
        encoded_line.push('\n');

        let raw_cap = 20_480usize;
        let capture_cap = secrets.capture_read_cap(raw_cap);
        assert!(encoded_line.len() > capture_cap);

        // Cut at capture_cap (and at 5 neighboring offsets that slice mid-`\u0051` escape!).
        for delta in 0..6usize {
            let buf = &encoded_line.as_bytes()[..capture_cap + delta];
            let out = secrets.finalize_bounded_bytes(buf, raw_cap, StreamEnd::Truncated);
            assert!(out.truncated, "delta={delta}");
            assert!(
                !out.text.contains("PLANTED-"),
                "delta={delta}: leaked literal prefix in `{}`",
                &out.text[..out.text.len().min(120)]
            );
            assert!(out.text.contains(REDACTED), "delta={delta}: {}", out.text);
        }

        // Double-escaped `\\u0051` cut mid-escape also redacts cleanly.
        let double_escaped = format!("+{}{}", &secret[..1_008], r"\\u0051".repeat(6_000));
        for delta in 0..7usize {
            let buf = &double_escaped.as_bytes()[..capture_cap + delta];
            let out = secrets.finalize_bounded_bytes(buf, raw_cap, StreamEnd::Truncated);
            assert!(
                !out.text.contains("PLANTED-"),
                "double delta={delta}: leaked prefix"
            );
            assert!(out.text.contains(REDACTED), "double delta={delta}");
        }

        // Surrogate pair cut mid-pair (`\uD83D\uDE00`) on incomplete/truncated stream.
        let emoji_secret = format!("PLANTED-{}", "😀".repeat(2_000));
        let emoji_secrets = Secrets::new([emoji_secret.clone()]);
        let emoji_encoded = format!("+{}{}", &emoji_secret[..16], r"\uD83D\uDE00".repeat(2_000));
        let emoji_cap = 512usize;
        let emoji_read = emoji_secrets.capture_read_cap(emoji_cap);
        for delta in 0..12usize {
            let buf = &emoji_encoded.as_bytes()[..emoji_read + delta];
            let out = emoji_secrets.finalize_bounded_bytes(buf, emoji_cap, StreamEnd::Truncated);
            assert!(
                !out.text.contains("PLANTED-"),
                "surrogate delta={delta}: leaked prefix"
            );
        }
    }
}
