//! The `json-file` sink. It writes `result.json`, the result block's keys plus
//! `schema_version: 1`, and `review-body.md`, the model's Markdown without the result block.

use std::fs;
use std::path::Path;

use plugin_api::{API_VERSION, BoxFuture, Manifest, Plugin, PluginError, Review, Sink, SinkCtx};
use serde_json::Value;

pub const ID: &str = "json-file";
pub const RESULT_FILE: &str = "result.json";
pub const BODY_FILE: &str = "review-body.md";
/// The version of the `result.json` format. The shared block schema does not list it.
pub const SCHEMA_VERSION: u64 = 1;

pub struct JsonFileSink {
    manifest: Manifest,
}

impl JsonFileSink {
    pub fn new() -> Self {
        JsonFileSink {
            manifest: Manifest::new(ID, API_VERSION, []),
        }
    }
}

impl Default for JsonFileSink {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for JsonFileSink {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

/// The JSON object that `result.json` holds.
pub fn result_document(review: &Review) -> Result<Value, PluginError> {
    let mut value = serde_json::to_value(&review.result)
        .map_err(|e| PluginError::BadResult(format!("cannot encode the review result: {e}")))?;
    let Some(object) = value.as_object_mut() else {
        return Err(PluginError::BadResult(
            "the review result is not a JSON object".to_string(),
        ));
    };
    object.insert("schema_version".to_string(), Value::from(SCHEMA_VERSION));
    Ok(value)
}

fn io_error(what: &str, path: &Path, e: std::io::Error) -> PluginError {
    PluginError::Config(format!("cannot {what} {}: {e}", path.display()))
}

/// Writes both files under temporary names, then renames them, the result last, so a failed
/// write never leaves a `result.json` behind.
fn write_files(out_dir: &Path, review: &Review) -> Result<(), PluginError> {
    let document = result_document(review)?;
    fs::create_dir_all(out_dir).map_err(|e| io_error("create", out_dir, e))?;
    let body_tmp = out_dir.join(format!(".{BODY_FILE}.tmp"));
    let result_tmp = out_dir.join(format!(".{RESULT_FILE}.tmp"));
    fs::write(&body_tmp, &review.markdown).map_err(|e| io_error("write", &body_tmp, e))?;
    let mut json = serde_json::to_string(&document)
        .map_err(|e| PluginError::BadResult(format!("cannot encode the review result: {e}")))?;
    json.push('\n');
    fs::write(&result_tmp, json).map_err(|e| io_error("write", &result_tmp, e))?;
    let body = out_dir.join(BODY_FILE);
    fs::rename(&body_tmp, &body).map_err(|e| io_error("write", &body, e))?;
    let result = out_dir.join(RESULT_FILE);
    fs::rename(&result_tmp, &result).map_err(|e| io_error("write", &result, e))?;
    Ok(())
}

impl Sink for JsonFileSink {
    fn write<'a>(
        &'a self,
        ctx: &'a SinkCtx,
        review: &'a Review,
    ) -> BoxFuture<'a, Result<(), PluginError>> {
        Box::pin(async move { write_files(ctx.out_dir(), review) })
    }
}
