//! Redaction for `gh` stderr and warning text.
//!
//! The Action redacts secret environment values (raw and encoded forms) and known token shapes
//! before it truncates a stderr line, so a cut can never split a secret. Token shapes match the
//! shared `tests/fixtures/run_trace/redaction-cases.json` table except where the Action's Python
//! log redaction differs: `gh[pousr]_` and `github_pat_` tokens are hidden after any character,
//! as in `bytemark/token_shapes.py` log mode, and private keys mask the whole block from their
//! BEGIN label through their END label, while Python log mode keeps the labels and key runs.

use std::collections::BTreeSet;

use crate::types::ActionEnv;

/// Marker the Action uses for redacted text.
pub const REDACTED: &str = "***";

const MIN_SECRET_VALUE_LEN: usize = 8;
const MAX_STDERR_DETAIL_CHARS: usize = 160;

const KNOWN_SECRET_ENV_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_GENERATIVE_AI_API_KEY",
    "OPENCODE_API_KEY",
    "OPENROUTER_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
    "DEEPSEEK_API_KEY",
    "MISTRAL_API_KEY",
];

const SECRET_NAME_WORDS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PAT",
    "CREDENTIAL",
    "CREDENTIALS",
    "AUTH",
];

/// Whether an environment variable is in the secret scrub set.
pub fn is_secret_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if KNOWN_SECRET_ENV_VARS.contains(&upper.as_str()) {
        return true;
    }
    if upper.ends_with("_KEY") || upper.ends_with("_KEY_ID") {
        return true;
    }
    upper
        .split('_')
        .any(|segment| SECRET_NAME_WORDS.contains(&segment))
}

/// Redact secret environment values and token shapes with `***`.
pub fn redact_text(text: &str, env: &ActionEnv) -> String {
    let mut redacted = text.to_string();
    for form in secret_forms(env) {
        if !form.is_empty() && redacted.contains(&form) {
            redacted = redacted.replace(&form, REDACTED);
        }
    }
    redact_token_shapes(&redacted, REDACTED)
}

/// The first non-empty line of `gh` stderr, redacted before truncating to 160 characters.
/// Returns `": <line>"` or an empty string.
pub fn redacted_stderr_detail(stderr: &[u8], env: &ActionEnv) -> String {
    let text = String::from_utf8_lossy(stderr);
    let redacted = redact_text(&text, env);
    format_stderr_detail(&redacted)
}

/// Return `": <first non-empty line>"` capped at 160 characters, or an empty string.
pub fn format_stderr_detail(text: &str) -> String {
    for line in split_lines(text) {
        let stripped = line.trim();
        if !stripped.is_empty() {
            return format!(": {}", take_chars(stripped, MAX_STDERR_DETAIL_CHARS));
        }
    }
    String::new()
}

fn take_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn split_lines(text: &str) -> impl Iterator<Item = &str> {
    text.split([
        '\n', '\r', '\u{000b}', '\u{000c}', '\u{001c}', '\u{001d}', '\u{001e}', '\u{0085}',
        '\u{2028}', '\u{2029}',
    ])
}

fn secret_forms(env: &ActionEnv) -> Vec<String> {
    let mut forms = BTreeSet::new();
    for (name, value) in env.vars() {
        if !is_secret_env_var(name) || value.chars().count() < MIN_SECRET_VALUE_LEN {
            continue;
        }
        for form in encoded_forms(value) {
            forms.insert(form);
        }
    }
    let mut forms: Vec<String> = forms.into_iter().collect();
    forms.sort_by(|a, b| {
        b.chars()
            .count()
            .cmp(&a.chars().count())
            .then_with(|| a.cmp(b))
    });
    forms
}

/// Python `json.dumps(value)[1:-1]` with the default `ensure_ascii=True` escaping.
fn python_json_escape_interior(value: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if (c as u32) < 0x7f => out.push(c),
            c => {
                let code = c as u32;
                if code <= 0xffff {
                    let _ = write!(out, "\\u{code:04x}");
                } else {
                    let value = code - 0x10000;
                    let high = 0xd800 + (value >> 10);
                    let low = 0xdc00 + (value & 0x3ff);
                    let _ = write!(out, "\\u{high:04x}\\u{low:04x}");
                }
            }
        }
    }
    out
}

fn encoded_forms(value: &str) -> Vec<String> {
    let mut forms = BTreeSet::new();
    forms.insert(value.to_string());

    let json = python_json_escape_interior(value);
    forms.insert(json.clone());
    forms.insert(json.replace('/', "\\/"));

    forms.insert(percent_encode(value, false));
    forms.insert(percent_encode(value, true));

    let raw = value.as_bytes();
    for offset in 0..3 {
        let mut buf = vec![0u8; offset];
        buf.extend_from_slice(raw);
        let encoded = base64_encode(&buf);
        let start = (8 * offset).div_ceil(6);
        let end = (8 * (offset + raw.len())) / 6;
        if start <= end && end <= encoded.len() {
            forms.insert(encoded[start..end].to_string());
        }
    }

    for line in split_lines(value) {
        let stripped = line.trim();
        if stripped.chars().count() >= MIN_SECRET_VALUE_LEN {
            forms.insert(stripped.to_string());
        }
    }

    let normalized = value.replace("\r\n", "\n").replace('\r', "\n");
    let stripped = normalized.trim();
    let mut out: Vec<String> = forms
        .into_iter()
        .filter(|form| form.chars().count() >= MIN_SECRET_VALUE_LEN)
        .collect();
    if !stripped.is_empty() && !out.iter().any(|form| form == stripped) {
        out.push(stripped.to_string());
    }
    out
}

fn percent_encode(value: &str, plus: bool) -> String {
    let mut out = String::new();
    for &byte in value.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(byte as char);
        } else if plus && byte == b' ' {
            out.push('+');
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Replace known token shapes with `marker`.
pub fn redact_token_shapes(text: &str, marker: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        match secret_at(bytes, i) {
            Some((start, end)) => {
                out.push_str(&text[copied..start]);
                out.push_str(marker);
                copied = end;
                i = end;
            }
            None => i += 1,
        }
    }
    if copied == 0 {
        return text.to_string();
    }
    out.push_str(&text[copied..]);
    out
}

fn key_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

fn starts_word(b: &[u8], i: usize) -> bool {
    if i == 0 || !key_char(b[i - 1]) {
        return true;
    }
    let short = i >= 2 && b"ntrbf".contains(&b[i - 1]) && b[i - 2] == b'\\';
    let unicode = i >= 6
        && b[i - 5] == b'u'
        && b[i - 4..i].iter().all(u8::is_ascii_hexdigit)
        && b[i - 6] == b'\\';
    short || unicode
}

fn plain_words(body: &[u8]) -> bool {
    !body.starts_with(b"-")
        && !body.ends_with(b"-")
        && !body.windows(3).any(|w| w == b"---")
        && body
            .split(|&c| c == b'-')
            .all(|word| word.len() <= 16 && word.iter().all(u8::is_ascii_lowercase))
}

fn secret_at(b: &[u8], i: usize) -> Option<(usize, usize)> {
    let alnum = |c: u8| c.is_ascii_alphanumeric();
    let run = |from: usize, ok: &dyn Fn(u8) -> bool| {
        if from >= b.len() {
            return 0;
        }
        b[from..].iter().take_while(|&&c| ok(c)).count()
    };
    let at = |prefix: &[u8]| b.get(i..).is_some_and(|rest| rest.starts_with(prefix));

    if at(b"-----BEGIN ") {
        let rest = std::str::from_utf8(&b[i..]).unwrap_or_default();
        let label_end = 11 + rest[11..].find("-----")?;
        let label = &rest[11..label_end];
        if label.chars().count() > 40
            || !(label.ends_with("PRIVATE KEY") || label.ends_with("PRIVATE KEY BLOCK"))
        {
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
    // The Action's log redaction hides a GitHub token after any character, such as a color
    // code or URL-encoded text, so these checks run before the word-start rule.
    for prefix in [b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_"] {
        if at(prefix) {
            let n = run(i + 4, &alnum);
            return (n >= 20).then_some((i, i + 4 + n));
        }
    }
    if at(b"github_pat_") {
        let n = run(i + 11, &|c| c.is_ascii_alphanumeric() || c == b'_');
        return (n >= 22).then_some((i, i + 11 + n));
    }
    if !starts_word(b, i) {
        return None;
    }
    if at(b"AKIA") || at(b"ASIA") {
        let n = run(i + 4, &|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        if n == 16 && !b.get(i + 20).is_some_and(|&c| key_char(c)) {
            return Some((i, i + 20));
        }
        return None;
    }
    if at(b"AIza") {
        let n = run(i + 4, &key_char);
        return (n == 35).then_some((i, i + 4 + n));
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
        let key = n >= 20 && !plain_words(&b[i + 3..i + 3 + n]);
        return key.then_some((i, i + 3 + n));
    }
    if at(b"Bearer ") {
        let n = run(i + 7, &|c| {
            c.is_ascii_alphanumeric() || b"._~+/=-".contains(&c)
        });
        let n = n - b[i + 7..i + 7 + n]
            .iter()
            .rev()
            .take_while(|&&c| c == b'.')
            .count();
        let token = n >= 20 && !plain_words(&b[i + 7..i + 7 + n]);
        return token.then_some((i + 7, i + 7 + n));
    }
    None
}
