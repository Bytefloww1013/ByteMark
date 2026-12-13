//! The `json-file` sink. It writes `result.json`, the result block's keys plus
//! `schema_version: 1`, and `review-body.md`, the model's Markdown without the result block.
//!
//! The sink never replaces a file: an output directory that already holds either name is
//! refused, so each review needs a fresh one. An existing empty directory is fine, and other
//! files in it stay as they are.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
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

fn io_error(what: &str, path: &Path, e: io::Error) -> PluginError {
    PluginError::Config(format!("cannot {what} {}: {e}", path.display()))
}

fn already_there(path: &Path) -> PluginError {
    PluginError::Config(format!(
        "{} already exists. Use a fresh output directory for each review",
        path.display()
    ))
}

/// Refuses an output directory that already holds `result.json` or `review-body.md`, in any
/// form: a file, a directory or a symlink, even a dangling one. A directory that does not exist
/// yet, or that holds neither name, passes.
pub fn check_fresh(out_dir: &Path) -> Result<(), PluginError> {
    for name in [BODY_FILE, RESULT_FILE] {
        let path = out_dir.join(name);
        if fs::symlink_metadata(&path).is_ok() {
            return Err(already_there(&path));
        }
    }
    Ok(())
}

/// Creates `path`, which must not exist in any form, and writes `contents` to it. A failed write
/// removes the file it created.
fn write_new(path: &Path, contents: &[u8]) -> Result<(), PluginError> {
    // `create_new` refuses any existing entry, a symlink included, so the write never follows
    // a link or replaces a file.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => already_there(path),
            _ => io_error("create", path, e),
        })?;
    file.write_all(contents).map_err(|e| {
        let _ = fs::remove_file(path);
        io_error("write", path, e)
    })
}

/// Writes the body, then the result. Neither replaces an existing file, and a failed run removes
/// what it wrote, so it never leaves one file of the pair without the other.
fn write_files(out_dir: &Path, review: &Review) -> Result<(), PluginError> {
    let document = result_document(review)?;
    let mut json = serde_json::to_string(&document)
        .map_err(|e| PluginError::BadResult(format!("cannot encode the review result: {e}")))?;
    json.push('\n');
    fs::create_dir_all(out_dir).map_err(|e| io_error("create", out_dir, e))?;
    let body = out_dir.join(BODY_FILE);
    write_new(&body, review.markdown.as_bytes())?;
    write_new(&out_dir.join(RESULT_FILE), json.as_bytes()).inspect_err(|_| {
        let _ = fs::remove_file(&body);
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_api::ReviewResult;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("json-file-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn review() -> Review {
        Review::new("## Summary\nFine.\n", ReviewResult::new(1))
    }

    #[test]
    fn a_result_that_cannot_be_written_takes_the_body_back_out() {
        // The binary refuses this directory before the review starts; this is the race where
        // `result.json` appears after that check.
        let dir = scratch("rollback");
        fs::write(dir.join(RESULT_FILE), "earlier").unwrap();
        let err = write_files(&dir, &review()).unwrap_err();
        assert!(
            err.message().contains("Use a fresh output directory"),
            "{err}"
        );
        assert_eq!(names(&dir), [RESULT_FILE]);
        assert_eq!(
            fs::read_to_string(dir.join(RESULT_FILE)).unwrap(),
            "earlier"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_existing_body_is_kept_and_no_result_is_written() {
        let dir = scratch("body");
        fs::write(dir.join(BODY_FILE), "earlier").unwrap();
        assert!(write_files(&dir, &review()).is_err());
        assert_eq!(names(&dir), [BODY_FILE]);
        assert_eq!(fs::read_to_string(dir.join(BODY_FILE)).unwrap(), "earlier");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn check_fresh_passes_a_missing_or_unrelated_directory() {
        let dir = scratch("fresh");
        assert_eq!(check_fresh(&dir.join("missing")), Ok(()));
        fs::write(dir.join("notes.txt"), "x").unwrap();
        assert_eq!(check_fresh(&dir), Ok(()));
        fs::create_dir(dir.join(BODY_FILE)).unwrap();
        assert!(check_fresh(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
