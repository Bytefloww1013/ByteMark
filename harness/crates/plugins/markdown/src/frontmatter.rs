//! Minimal, strict YAML front-matter parser for declarative Markdown reviewers, profiles, and
//! skills. Uses no external YAML crate so the config loader stays the only YAML-crate consumer.

use std::collections::BTreeMap;

use plugin_api::API_VERSION;

use crate::{MarkdownError, ToolRestrictions, forbidden_key_reason};

/// A parsed front-matter value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FmValue {
    Scalar(String),
    List(Vec<String>),
    Map(BTreeMap<String, String>),
}

/// A parsed Markdown document with YAML front matter and a body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrontMatterDoc {
    pub(crate) fields: BTreeMap<String, FmValue>,
    pub(crate) body: String,
}

impl FrontMatterDoc {
    pub(crate) fn scalar(&self, key: &str, path: &str) -> Result<Option<&str>, MarkdownError> {
        match self.fields.get(key) {
            None => Ok(None),
            Some(FmValue::Scalar(s)) => Ok(Some(s.as_str())),
            Some(_) => Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("front-matter key `{key}` must be a scalar string"),
            }),
        }
    }

    pub(crate) fn list(&self, key: &str, path: &str) -> Result<Option<Vec<String>>, MarkdownError> {
        match self.fields.get(key) {
            None => Ok(None),
            Some(FmValue::List(items)) => Ok(Some(items.clone())),
            Some(_) => Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("front-matter key `{key}` must be a list"),
            }),
        }
    }

    pub(crate) fn tool_restrictions(&self, path: &str) -> Result<ToolRestrictions, MarkdownError> {
        match self.fields.get("tools") {
            None => Ok(ToolRestrictions::default()),
            Some(FmValue::List(items)) => Ok(ToolRestrictions {
                allowlist: Some(items.clone()),
                denylist: Vec::new(),
            }),
            Some(FmValue::Map(map)) => {
                let mut allowed = Vec::new();
                let mut denied = Vec::new();
                for (name, raw) in map {
                    match raw.as_str() {
                        "true" => allowed.push(name.clone()),
                        "false" => denied.push(name.clone()),
                        other => {
                            return Err(MarkdownError::Parse {
                                path: path.to_string(),
                                reason: format!(
                                    "front-matter `tools.{name}` must be `true` or `false`, got `{other}`"
                                ),
                            });
                        }
                    }
                }
                Ok(ToolRestrictions {
                    allowlist: if allowed.is_empty() {
                        None
                    } else {
                        Some(allowed)
                    },
                    denylist: denied,
                })
            }
            Some(FmValue::Scalar(_)) => Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: "front-matter key `tools` must be a list of tool ids or a boolean map"
                    .to_string(),
            }),
        }
    }
}

/// Parses a Markdown document whose top block is delimited by `---` lines, enforces `api == 1`,
/// and refuses executable declarations (`process`, `library`, `command`).
pub(crate) fn parse_markdown_front_matter(
    path: &str,
    text: &str,
) -> Result<FrontMatterDoc, MarkdownError> {
    let normalized = text.replace("\r\n", "\n");
    let rest = normalized
        .strip_prefix("---\n")
        .ok_or_else(|| MarkdownError::Parse {
            path: path.to_string(),
            reason: "missing YAML front matter starting with `---`".to_string(),
        })?;

    let mut fm_lines: Vec<&str> = Vec::new();
    let mut closing_offset = None;
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n');
        if trimmed == "---" {
            closing_offset = Some(offset + line.len());
            break;
        }
        fm_lines.push(trimmed);
        offset += line.len();
    }

    let body_start = closing_offset.ok_or_else(|| MarkdownError::Parse {
        path: path.to_string(),
        reason: "unterminated YAML front matter (missing closing `---`)".to_string(),
    })?;
    let body = rest[body_start..].trim().to_string();

    let fields = parse_yaml_mapping(path, &fm_lines)?;
    check_forbidden_keys(path, &fields)?;
    check_front_matter_api(path, &fields)?;

    Ok(FrontMatterDoc { fields, body })
}

fn parse_yaml_mapping(
    path: &str,
    lines: &[&str],
) -> Result<BTreeMap<String, FmValue>, MarkdownError> {
    let mut map: BTreeMap<String, FmValue> = BTreeMap::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("unexpected indentation on front-matter line {}", i + 2),
            });
        }
        let lineno = i + 2;
        let (key, raw_val) = split_yaml_key_value(path, lineno, line)?;
        if map.contains_key(&key) {
            return Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("duplicate front-matter key `{key}`"),
            });
        }
        let val_str = raw_val.trim();
        if !val_str.is_empty() {
            let value = if val_str.starts_with('[') && val_str.ends_with(']') {
                FmValue::List(parse_inline_list(path, &key, val_str)?)
            } else {
                FmValue::Scalar(unquote_scalar(path, &key, val_str)?)
            };
            map.insert(key, value);
            i += 1;
            continue;
        }

        // Empty value after `:`: read indented block items (list or nested map).
        i += 1;
        let mut block_lines: Vec<(usize, &str)> = Vec::new();
        while i < lines.len() {
            let sub = lines[i];
            let sub_trimmed = sub.trim();
            if sub_trimmed.is_empty() || sub_trimmed.starts_with('#') {
                i += 1;
                continue;
            }
            if sub.starts_with(' ') || sub.starts_with('\t') {
                block_lines.push((i + 2, sub_trimmed));
                i += 1;
            } else {
                break;
            }
        }
        if block_lines.is_empty() {
            map.insert(key, FmValue::Scalar(String::new()));
        } else if block_lines[0].1.starts_with("- ") || block_lines[0].1 == "-" {
            let mut items = Vec::with_capacity(block_lines.len());
            for (lineno, item) in block_lines {
                let Some(rest) = item.strip_prefix('-') else {
                    return Err(MarkdownError::Parse {
                        path: path.to_string(),
                        reason: format!(
                            "expected list item under `{key}` on front-matter line {lineno}"
                        ),
                    });
                };
                items.push(unquote_scalar(path, &key, rest.trim())?);
            }
            map.insert(key, FmValue::List(items));
        } else {
            let mut nested = BTreeMap::new();
            for (lineno, entry) in block_lines {
                let (sub_k, sub_v) = split_yaml_key_value(path, lineno, entry)?;
                if nested.contains_key(&sub_k) {
                    return Err(MarkdownError::Parse {
                        path: path.to_string(),
                        reason: format!("duplicate nested key `{key}.{sub_k}`"),
                    });
                }
                let decoded_val = unquote_scalar(path, &sub_k, sub_v.trim())?;
                nested.insert(sub_k, decoded_val);
            }
            map.insert(key, FmValue::Map(nested));
        }
    }
    Ok(map)
}

fn split_yaml_key_value<'a>(
    path: &str,
    lineno: usize,
    line: &'a str,
) -> Result<(String, &'a str), MarkdownError> {
    let s = line.trim_start();
    if s.is_empty() {
        return Err(MarkdownError::Parse {
            path: path.to_string(),
            reason: format!("empty front-matter key on line {lineno}"),
        });
    }
    if s.starts_with('!') || s.starts_with('?') || s.starts_with('&') || s.starts_with('*') {
        return Err(MarkdownError::Parse {
            path: path.to_string(),
            reason: format!(
                "unsupported YAML key syntax on front-matter line {lineno} (tags, anchors, aliases, and explicit keys are not allowed)"
            ),
        });
    }

    if let Some(rest) = s.strip_prefix('"') {
        let mut escaped = false;
        let mut end_quote = None;
        for (idx, ch) in rest.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end_quote = Some(idx);
                break;
            }
        }
        let end = end_quote.ok_or_else(|| MarkdownError::Parse {
            path: path.to_string(),
            reason: format!("unterminated double-quoted front-matter key on line {lineno}"),
        })?;
        let key_body = &rest[..end];
        let after_quote = rest[end + 1..].trim_start();
        let raw_val = after_quote
            .strip_prefix(':')
            .ok_or_else(|| MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("expected `:` after quoted front-matter key on line {lineno}"),
            })?;
        let key = decode_double_quoted_strict(path, lineno, key_body)?;
        if key.is_empty() {
            return Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("empty front-matter key on line {lineno}"),
            });
        }
        return Ok((key, raw_val));
    }

    if let Some(rest) = s.strip_prefix('\'') {
        let bytes = rest.as_bytes();
        let mut i = 0usize;
        let mut end_quote = None;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                end_quote = Some(i);
                break;
            }
            i += 1;
        }
        let end = end_quote.ok_or_else(|| MarkdownError::Parse {
            path: path.to_string(),
            reason: format!("unterminated single-quoted front-matter key on line {lineno}"),
        })?;
        let key = rest[..end].replace("''", "'");
        let after_quote = rest[end + 1..].trim_start();
        let raw_val = after_quote
            .strip_prefix(':')
            .ok_or_else(|| MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("expected `:` after quoted front-matter key on line {lineno}"),
            })?;
        if key.is_empty() {
            return Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("empty front-matter key on line {lineno}"),
            });
        }
        return Ok((key, raw_val));
    }

    let Some((raw_key, raw_val)) = s.split_once(':') else {
        return Err(MarkdownError::Parse {
            path: path.to_string(),
            reason: format!("expected `key: value` on front-matter line {lineno}"),
        });
    };
    let key = raw_key.trim();
    if key.is_empty() {
        return Err(MarkdownError::Parse {
            path: path.to_string(),
            reason: format!("empty front-matter key on line {lineno}"),
        });
    }
    if key.contains('"') || key.contains('\'') || key.starts_with('!') {
        return Err(MarkdownError::Parse {
            path: path.to_string(),
            reason: format!("unsupported front-matter key spelling `{key}` on line {lineno}"),
        });
    }
    Ok((key.to_string(), raw_val))
}

fn decode_double_quoted_strict(
    path: &str,
    lineno: usize,
    body: &str,
) -> Result<String, MarkdownError> {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some(' ') => out.push(' '),
            Some('0') => out.push('\0'),
            Some('a') => out.push('\x07'),
            Some('b') => out.push('\x08'),
            Some('v') => out.push('\x0b'),
            Some('f') => out.push('\x0c'),
            Some('e') => out.push('\x1b'),
            Some('x') => out.push(take_hex_char(path, lineno, &mut chars, 2)?),
            Some('u') => out.push(take_hex_char(path, lineno, &mut chars, 4)?),
            Some('U') => out.push(take_hex_char(path, lineno, &mut chars, 8)?),
            Some(other) => {
                return Err(MarkdownError::Parse {
                    path: path.to_string(),
                    reason: format!(
                        "unsupported escape `\\{other}` in front-matter key on line {lineno}"
                    ),
                });
            }
            None => {
                return Err(MarkdownError::Parse {
                    path: path.to_string(),
                    reason: format!("dangling escape in front-matter key on line {lineno}"),
                });
            }
        }
    }
    Ok(out)
}

fn take_hex_char(
    path: &str,
    lineno: usize,
    chars: &mut std::str::Chars<'_>,
    digits: usize,
) -> Result<char, MarkdownError> {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        let Some(c) = chars.next() else {
            return Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("truncated hex escape in front-matter key on line {lineno}"),
            });
        };
        hex.push(c);
    }
    let code = u32::from_str_radix(&hex, 16).map_err(|_| MarkdownError::Parse {
        path: path.to_string(),
        reason: format!("invalid hex escape `\\{hex}` in front-matter key on line {lineno}"),
    })?;
    char::from_u32(code).ok_or_else(|| MarkdownError::Parse {
        path: path.to_string(),
        reason: format!("invalid Unicode scalar `{hex}` in front-matter key on line {lineno}"),
    })
}

fn parse_inline_list(path: &str, key: &str, raw: &str) -> Result<Vec<String>, MarkdownError> {
    let inner = raw[1..raw.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if quote == Some('"') && ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }
        match (quote, ch) {
            (None, '"') | (None, '\'') => {
                quote = Some(ch);
                current.push(ch);
            }
            (Some(q), c) if q == c => {
                quote = None;
                current.push(c);
            }
            (None, ',') => {
                items.push(unquote_scalar(path, key, current.trim())?);
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if quote.is_some() {
        return Err(MarkdownError::Parse {
            path: path.to_string(),
            reason: format!("unterminated quote in inline list `{key}`"),
        });
    }
    if !current.trim().is_empty() {
        items.push(unquote_scalar(path, key, current.trim())?);
    }
    Ok(items)
}

fn unquote_scalar(path: &str, key: &str, raw: &str) -> Result<String, MarkdownError> {
    if let Some(inner) = raw.strip_prefix('"') {
        if !inner.ends_with('"') || inner.is_empty() {
            return Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("unterminated double-quoted string for `{key}`"),
            });
        }
        let body = &inner[..inner.len() - 1];
        let mut out = String::with_capacity(body.len());
        let mut chars = body.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => {
                        return Err(MarkdownError::Parse {
                            path: path.to_string(),
                            reason: format!("dangling escape in `{key}`"),
                        });
                    }
                }
            } else {
                out.push(ch);
            }
        }
        Ok(out)
    } else if let Some(inner) = raw.strip_prefix('\'') {
        if !inner.ends_with('\'') || inner.is_empty() {
            return Err(MarkdownError::Parse {
                path: path.to_string(),
                reason: format!("unterminated single-quoted string for `{key}`"),
            });
        }
        Ok(inner[..inner.len() - 1].replace("''", "'"))
    } else {
        Ok(raw.to_string())
    }
}

fn check_forbidden_keys(
    path: &str,
    fields: &BTreeMap<String, FmValue>,
) -> Result<(), MarkdownError> {
    for key in fields.keys() {
        if let Some(reason) = forbidden_key_reason(key) {
            return Err(MarkdownError::ForbiddenDeclaration {
                path: path.to_string(),
                key: key.clone(),
                reason: reason.to_string(),
            });
        }
    }
    Ok(())
}

fn check_front_matter_api(
    path: &str,
    fields: &BTreeMap<String, FmValue>,
) -> Result<(), MarkdownError> {
    let Some(val) = fields.get("api") else {
        return Err(MarkdownError::MissingApi {
            path: path.to_string(),
            supported: API_VERSION,
        });
    };
    let FmValue::Scalar(raw) = val else {
        return Err(MarkdownError::InvalidApi {
            path: path.to_string(),
            found: "non-scalar".to_string(),
            supported: API_VERSION,
        });
    };
    let declared: u32 = raw.parse().map_err(|_| MarkdownError::InvalidApi {
        path: path.to_string(),
        found: raw.clone(),
        supported: API_VERSION,
    })?;
    if declared != API_VERSION {
        return Err(MarkdownError::ApiMismatch {
            path: path.to_string(),
            declared,
            supported: API_VERSION,
        });
    }
    Ok(())
}
