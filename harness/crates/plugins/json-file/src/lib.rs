//! The `json-file` sink. It writes `result.json`, the result block's keys plus
//! `schema_version: 1`, the kernel's `shell` state and its `accepted_model`, and
//! `review-body.md`, the model's Markdown without the result block.
//!
//! The sink never replaces a file: an output directory that already holds either name is
//! refused, so each review needs a fresh one. An existing empty directory is fine, and other
//! files in it stay as they are.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use plugin_api::{
    API_VERSION, BoxFuture, Manifest, Plugin, PluginError, Review, ShellState, Sink, SinkCtx,
};
use serde_json::{Map, Value};
use tempfile::NamedTempFile;

pub const ID: &str = "json-file";
pub const RESULT_FILE: &str = "result.json";
pub const BODY_FILE: &str = "review-body.md";
/// The version of the `result.json` format. The shared block schema does not list it.
pub const SCHEMA_VERSION: u64 = 1;
/// The `result.json` key that holds the kernel's shell state. The shared block schema does not
/// list it, because the model never writes it.
pub const SHELL_KEY: &str = "shell";
/// The `result.json` key that names the model that wrote the accepted review. It is absent when
/// the run has no catalog model.
pub const ACCEPTED_MODEL_KEY: &str = "accepted_model";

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

/// The `shell` value: `{"state": "on"}`, or `{"state": "denied", "reason": <reason>}`.
pub fn shell_value(shell: ShellState) -> Value {
    let mut object = Map::new();
    object.insert("state".to_string(), Value::from(shell.as_str()));
    if let Some(reason) = shell.reason() {
        object.insert("reason".to_string(), Value::from(reason.as_str()));
    }
    Value::Object(object)
}

/// The JSON object that `result.json` holds. The keys that the kernel sets come only from `ctx`,
/// so the model's output never sets them.
pub fn result_document(review: &Review, ctx: &SinkCtx) -> Result<Value, PluginError> {
    let mut value = serde_json::to_value(&review.result)
        .map_err(|e| PluginError::BadResult(format!("cannot encode the review result: {e}")))?;
    let Some(object) = value.as_object_mut() else {
        return Err(PluginError::BadResult(
            "the review result is not a JSON object".to_string(),
        ));
    };
    object.insert("schema_version".to_string(), Value::from(SCHEMA_VERSION));
    object.insert(SHELL_KEY.to_string(), shell_value(ctx.shell()));
    if let Some(model) = ctx.accepted_model() {
        object.insert(ACCEPTED_MODEL_KEY.to_string(), Value::from(model));
    }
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

fn stage(dir: &Path, contents: &[u8]) -> Result<NamedTempFile, PluginError> {
    let mut file =
        NamedTempFile::new_in(dir).map_err(|e| io_error("create a temporary file in", dir, e))?;
    file.write_all(contents)
        .map_err(|e| io_error("write", file.path(), e))?;
    Ok(file)
}

fn publish(file: NamedTempFile, path: &Path) -> Result<(), PluginError> {
    file.persist_noclobber(path)
        .map(|_| ())
        .map_err(|e| match e.error.kind() {
            io::ErrorKind::AlreadyExists => already_there(path),
            _ => io_error("publish", path, e.error),
        })
}

fn budget_expired_error() -> PluginError {
    PluginError::Transient(
        "the run-time budget ran out before the review was published".to_string(),
    )
}

/// Stage both files before publishing either. Publish the result last so an interrupted
/// write cannot leave a partial result under the name that the Action reads. When the run's
/// deadline passes before or during publication, remove only files this run created and fail
/// so a consumer never reads output from an expired review.
fn write_files_with(
    ctx: &SinkCtx,
    review: &Review,
    mut publish_fn: impl FnMut(NamedTempFile, &Path) -> Result<(), PluginError>,
) -> Result<(), PluginError> {
    let out_dir = ctx.out_dir();
    let document = result_document(review, ctx)?;
    let mut json = serde_json::to_string(&document)
        .map_err(|e| PluginError::BadResult(format!("cannot encode the review result: {e}")))?;
    json.push('\n');
    fs::create_dir_all(out_dir).map_err(|e| io_error("create", out_dir, e))?;
    let body = out_dir.join(BODY_FILE);
    let result = out_dir.join(RESULT_FILE);
    let body_file = stage(out_dir, review.markdown.as_bytes())?;
    let result_file = stage(out_dir, json.as_bytes())?;
    if ctx.expired() {
        return Err(budget_expired_error());
    }
    publish_fn(body_file, &body)?;
    if ctx.expired() {
        let _ = fs::remove_file(&body);
        return Err(budget_expired_error());
    }
    publish_fn(result_file, &result).inspect_err(|_| {
        let _ = fs::remove_file(&body);
    })?;
    if ctx.expired() {
        let _ = fs::remove_file(&result);
        let _ = fs::remove_file(&body);
        return Err(budget_expired_error());
    }
    Ok(())
}

fn write_files(ctx: &SinkCtx, review: &Review) -> Result<(), PluginError> {
    write_files_with(ctx, review, publish)
}

impl Sink for JsonFileSink {
    fn write<'a>(
        &'a self,
        ctx: &'a SinkCtx,
        review: &'a Review,
    ) -> BoxFuture<'a, Result<(), PluginError>> {
        Box::pin(async move { write_files(ctx, review) })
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
        let err = write_files(&SinkCtx::new(&dir, ShellState::On), &review()).unwrap_err();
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
        assert!(write_files(&SinkCtx::new(&dir, ShellState::On), &review()).is_err());
        assert_eq!(names(&dir), [BODY_FILE]);
        assert_eq!(fs::read_to_string(dir.join(BODY_FILE)).unwrap(), "earlier");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_review_past_the_run_deadline_publishes_nothing() {
        let dir = scratch("late");
        let past = std::time::Instant::now() - std::time::Duration::from_millis(1);
        let ctx = SinkCtx::new(&dir, ShellState::On).with_deadline(Some(past));
        let err = write_files(&ctx, &review()).unwrap_err();
        assert!(err.message().contains("run-time budget"), "{err}");
        assert!(names(&dir).is_empty(), "{:?}", names(&dir));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expiry_during_body_publication_removes_the_body_and_skips_the_result() {
        use std::time::{Duration, Instant};
        let dir = scratch("late-body");
        let deadline = Instant::now() + Duration::from_millis(30);
        let ctx = SinkCtx::new(&dir, ShellState::On).with_deadline(Some(deadline));
        let mut published = Vec::new();
        let err = write_files_with(&ctx, &review(), |file, path| {
            published.push(path.file_name().unwrap().to_string_lossy().into_owned());
            publish(file, path)?;
            if path.ends_with(BODY_FILE) {
                std::thread::sleep(Duration::from_millis(60));
            }
            Ok(())
        })
        .unwrap_err();
        assert!(err.message().contains("run-time budget"), "{err}");
        assert_eq!(published, [BODY_FILE]);
        assert!(names(&dir).is_empty(), "{:?}", names(&dir));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expiry_during_result_publication_cleans_up_both_files() {
        use std::time::{Duration, Instant};
        let dir = scratch("late-result");
        let deadline = Instant::now() + Duration::from_millis(30);
        let ctx = SinkCtx::new(&dir, ShellState::On).with_deadline(Some(deadline));
        let mut published = Vec::new();
        let err = write_files_with(&ctx, &review(), |file, path| {
            published.push(path.file_name().unwrap().to_string_lossy().into_owned());
            publish(file, path)?;
            if path.ends_with(RESULT_FILE) {
                std::thread::sleep(Duration::from_millis(60));
            }
            Ok(())
        })
        .unwrap_err();
        assert!(err.message().contains("run-time budget"), "{err}");
        assert_eq!(published, [BODY_FILE, RESULT_FILE]);
        assert!(names(&dir).is_empty(), "{:?}", names(&dir));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_shell_state_sits_beside_schema_version_in_every_state() {
        use plugin_api::ShellDenial;
        use serde_json::json;
        let cases = [
            (ShellState::On, json!({"state": "on"})),
            (
                ShellState::Denied(ShellDenial::Operator),
                json!({"state": "denied", "reason": "operator"}),
            ),
            (
                ShellState::Denied(ShellDenial::RepoConfig),
                json!({"state": "denied", "reason": "repo-config"}),
            ),
            (
                ShellState::Denied(ShellDenial::Sandbox),
                json!({"state": "denied", "reason": "sandbox"}),
            ),
        ];
        for (shell, expected) in cases {
            let document = result_document(&review(), &SinkCtx::new("unused", shell)).unwrap();
            assert_eq!(document["schema_version"], json!(SCHEMA_VERSION));
            assert_eq!(document[SHELL_KEY], expected, "{shell:?}");
        }
    }

    #[test]
    fn the_accepted_model_is_written_only_when_the_kernel_names_one() {
        let ctx = SinkCtx::new("unused", ShellState::On);
        let document = result_document(&review(), &ctx).unwrap();
        assert!(document.get(ACCEPTED_MODEL_KEY).is_none(), "{document}");

        let ctx = ctx.with_accepted_model(Some("opencode/glm-5.3".to_string()));
        let document = result_document(&review(), &ctx).unwrap();
        assert_eq!(document[ACCEPTED_MODEL_KEY], "opencode/glm-5.3");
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
