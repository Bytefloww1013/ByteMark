//! JSON helpers shared by the `gh` and in-memory adapters.

use serde_json::Value;

use crate::types::{GhError, PostedReview};

/// Decode one or more concatenated JSON values (for example `gh --paginate` output).
pub fn decode_json_stream(text: &str) -> Result<Vec<Value>, GhError> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let stream = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let mut values = Vec::new();
    for item in stream {
        values.push(item.map_err(|error| GhError::parse(error.to_string()))?);
    }
    Ok(values)
}

/// Parse a review POST response. An empty or non-object response yields empty fields; invalid
/// JSON records the parse error for the caller to warn about.
pub fn parse_posted_review(raw: &str) -> PostedReview {
    if raw.trim().is_empty() {
        return PostedReview {
            raw_response: raw.to_string(),
            ..PostedReview::default()
        };
    }
    match serde_json::from_str::<Value>(raw) {
        Err(error) => PostedReview {
            raw_response: raw.to_string(),
            parse_error: Some(error.to_string()),
            ..PostedReview::default()
        },
        Ok(Value::Object(object)) => {
            let html_url = object
                .get("html_url")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let id = object.get("id").and_then(Value::as_i64);
            let author_login = object
                .get("user")
                .and_then(Value::as_object)
                .and_then(|user| user.get("login"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            PostedReview {
                raw_response: raw.to_string(),
                html_url,
                id,
                author_login,
                parse_error: None,
            }
        }
        Ok(_) => PostedReview {
            raw_response: raw.to_string(),
            ..PostedReview::default()
        },
    }
}
