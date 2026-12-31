//! Production adapter: every GitHub operation runs through the `gh` CLI.
//!
//! All JSON payloads go on stdin and never into argv or the child environment. The token
//! precedence is `GH_TOKEN` then `GITHUB_TOKEN`, and the child receives it only as `GH_TOKEN`.
//! `gh` stderr is redacted before it is truncated and formatted.

use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;

use serde::Serialize;
use serde_json::Value;

use crate::CLOSING_ISSUES_QUERY;
use crate::json::{decode_json_stream, parse_posted_review};
use crate::policy::{can_hold_prior_state, own_state, resolve_commit_status_target};
use crate::redact::redacted_stderr_detail;
use crate::seam::GitHubAccess;
use crate::types::{
    ActionEnv, CommitStatus, CommitStatusResult, GhError, LinkedIssue, OwnReview, PostedReview,
    Review, ReviewPayload,
};

#[derive(Serialize)]
struct GraphQlVariables<'a> {
    owner: &'a str,
    name: &'a str,
    number: u64,
}

#[derive(Serialize)]
struct ClosingIssuesPayload<'a> {
    query: &'a str,
    variables: GraphQlVariables<'a>,
}

#[derive(Serialize)]
struct ViewerPayload<'a> {
    query: &'a str,
}

#[derive(Serialize)]
struct DismissalPayload<'a> {
    message: &'a str,
    event: &'a str,
}

#[derive(Serialize)]
struct StatusPayload<'a> {
    state: &'a str,
    description: String,
    context: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_url: Option<&'a str>,
}

struct RawOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct Spawned {
    child: Child,
    stdin_thread: Option<JoinHandle<()>>,
    stderr_thread: JoinHandle<(std::io::Result<usize>, Vec<u8>)>,
}

fn finish(mut spawned: Spawned, stdout: Vec<u8>) -> Result<RawOutput, GhError> {
    let status = spawned
        .child
        .wait()
        .map_err(|error| GhError::invalid_request(format!("could not wait for gh: {error}")))?;
    if let Some(thread) = spawned.stdin_thread.take() {
        let _ = thread.join();
    }
    let stderr = match spawned.stderr_thread.join() {
        Ok((_, bytes)) => bytes,
        Err(_) => Vec::new(),
    };
    Ok(RawOutput {
        success: status.success(),
        exit_code: status.code(),
        stdout,
        stderr,
    })
}

fn serialize_payload<T: Serialize>(value: &T) -> Result<Vec<u8>, GhError> {
    serde_json::to_vec(value)
        .map_err(|error| GhError::invalid_request(format!("could not serialize payload: {error}")))
}

fn extract_field(values: &[Value], keys: &[&str]) -> Result<String, GhError> {
    let mut value = values.first();
    for key in keys {
        value = value.and_then(|current| current.get(*key));
    }
    match value {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        _ => Err(GhError::invalid_response(format!(
            "GitHub's response has no {}",
            keys.join(".")
        ))),
    }
}

/// The production `gh`-CLI adapter.
#[derive(Clone, Debug)]
pub struct GhCli {
    env: ActionEnv,
    program: String,
}

impl GhCli {
    /// The adapter for the current process environment, using `gh` from `PATH`.
    pub fn from_process() -> Self {
        Self::new(ActionEnv::from_process())
    }

    /// The adapter for an explicit environment.
    pub fn new(env: ActionEnv) -> Self {
        Self {
            env,
            program: "gh".to_string(),
        }
    }

    /// Use another executable in place of `gh` (tests use a fake `gh` script).
    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    fn spawn_child(
        &self,
        args: &[String],
        stdin: Option<Vec<u8>>,
        stdout: Stdio,
    ) -> Result<Spawned, GhError> {
        let mut command = Command::new(&self.program);
        command.args(args);
        command.env_clear();
        command.envs(self.env.child_env());
        command.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        command.stdout(stdout);
        command.stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| GhError::spawn(error.to_string()))?;
        let stdin_thread = stdin.map(|bytes| {
            let mut writer = child.stdin.take().expect("piped stdin");
            std::thread::spawn(move || {
                let _ = writer.write_all(&bytes);
            })
        });
        let mut stderr_pipe = child.stderr.take().expect("piped stderr");
        let stderr_thread = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let read = stderr_pipe.read_to_end(&mut buffer);
            (read, buffer)
        });
        Ok(Spawned {
            child,
            stdin_thread,
            stderr_thread,
        })
    }

    fn run_capture(
        &self,
        args: &[String],
        stdin: Option<Vec<u8>>,
        discard_stdout: bool,
    ) -> Result<RawOutput, GhError> {
        let stdout_target = if discard_stdout {
            Stdio::null()
        } else {
            Stdio::piped()
        };
        let mut spawned = self.spawn_child(args, stdin, stdout_target)?;
        let mut stdout = Vec::new();
        if !discard_stdout {
            let mut pipe = spawned.child.stdout.take().expect("piped stdout");
            if let Err(error) = pipe.read_to_end(&mut stdout) {
                let _ = spawned.child.kill();
                let _ = spawned.child.wait();
                if let Some(thread) = spawned.stdin_thread.take() {
                    let _ = thread.join();
                }
                let _ = spawned.stderr_thread.join();
                return Err(GhError::invalid_request(format!(
                    "could not read gh stdout: {error}"
                )));
            }
        }
        finish(spawned, stdout)
    }

    fn api_args(api_args: &[String]) -> Vec<String> {
        let mut args = Vec::with_capacity(api_args.len() + 1);
        args.push("api".to_string());
        args.extend(api_args.iter().cloned());
        args
    }

    fn run_api(
        &self,
        api_args: &[String],
        stdin: Option<Vec<u8>>,
        discard_stdout: bool,
    ) -> Result<RawOutput, GhError> {
        let args = Self::api_args(api_args);
        let raw = self.run_capture(&args, stdin, discard_stdout)?;
        if !raw.success {
            let code = raw.exit_code.unwrap_or(-1);
            let detail = redacted_stderr_detail(&raw.stderr, &self.env);
            return Err(GhError::nonzero(code, detail));
        }
        Ok(raw)
    }

    fn api_json_values(
        &self,
        api_args: &[String],
        stdin: Option<Vec<u8>>,
    ) -> Result<Vec<Value>, GhError> {
        let raw = self.run_api(api_args, stdin, false)?;
        let text = String::from_utf8_lossy(&raw.stdout);
        decode_json_stream(&text)
    }

    fn string_args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).collect()
    }
}

impl GitHubAccess for GhCli {
    fn linked_issues(&self, repo: &str, pr_number: u64) -> Result<Vec<LinkedIssue>, GhError> {
        if !repo.contains('/') {
            return Err(GhError::invalid_request(format!(
                "Invalid repository name '{repo}'"
            )));
        }
        let (owner, name) = repo.split_once('/').expect("checked repository separator");
        let payload = ClosingIssuesPayload {
            query: CLOSING_ISSUES_QUERY,
            variables: GraphQlVariables {
                owner,
                name,
                number: pr_number,
            },
        };
        let stdin = serialize_payload(&payload)?;
        let args = Self::string_args(&["graphql", "--input", "-"]);
        let raw = self.run_api(&args, Some(stdin), false)?;
        let text = String::from_utf8_lossy(&raw.stdout);
        let parsed: Value =
            serde_json::from_str(&text).map_err(|error| GhError::parse(error.to_string()))?;
        let Some(root) = parsed.as_object() else {
            return Err(GhError::invalid_response(
                "closingIssuesReferences response is not a JSON object",
            ));
        };
        let nodes = root
            .get("data")
            .and_then(Value::as_object)
            .and_then(|data| data.get("repository"))
            .and_then(Value::as_object)
            .and_then(|repository| repository.get("pullRequest"))
            .and_then(Value::as_object)
            .and_then(|pull| pull.get("closingIssuesReferences"))
            .and_then(Value::as_object)
            .and_then(|references| references.get("nodes"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut issues = Vec::new();
        for node in nodes {
            let Some(object) = node.as_object() else {
                continue;
            };
            let labels = object
                .get("labels")
                .and_then(Value::as_object)
                .and_then(|labels| labels.get("nodes"))
                .and_then(Value::as_array)
                .map(|nodes| {
                    nodes
                        .iter()
                        .filter_map(|label| {
                            label.as_object()?.get("name")?.as_str().map(str::to_string)
                        })
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default();
            let raw_body = match object.get("body") {
                Some(Value::String(body)) => body.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            let body: String = raw_body.replace('\r', "").chars().take(1500).collect();
            let title = object
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            issues.push(LinkedIssue {
                number: object.get("number").and_then(Value::as_u64),
                title,
                body,
                labels,
            });
        }
        Ok(issues)
    }

    fn prior_reviews(&self, repo: &str, pr_number: u64) -> Result<Vec<Review>, GhError> {
        let base = self
            .env
            .get_nonempty("RUNNER_TEMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let mut temp = tempfile::Builder::new()
            .prefix("bytemark-reviews.")
            .suffix(".json")
            .tempfile_in(&base)
            .map_err(|error| {
                GhError::invalid_request(format!("could not create temporary file: {error}"))
            })?;
        let api_args = vec![
            "--paginate".to_string(),
            format!("repos/{repo}/pulls/{pr_number}/reviews"),
        ];
        let args = Self::api_args(&api_args);
        let mut spawned = self.spawn_child(&args, None, Stdio::piped())?;
        let mut stdout = spawned.child.stdout.take().expect("piped stdout");
        if let Err(error) = std::io::copy(&mut stdout, temp.as_file_mut()) {
            let _ = spawned.child.kill();
            let _ = spawned.child.wait();
            drop(stdout);
            if let Some(thread) = spawned.stdin_thread.take() {
                let _ = thread.join();
            }
            let _ = spawned.stderr_thread.join();
            return Err(GhError::invalid_request(format!(
                "could not read gh stdout: {error}"
            )));
        }
        drop(stdout);
        let raw = finish(spawned, Vec::new())?;
        if !raw.success {
            let code = raw.exit_code.unwrap_or(-1);
            let detail = redacted_stderr_detail(&raw.stderr, &self.env);
            return Err(GhError::nonzero(code, detail));
        }
        temp.as_file_mut()
            .seek(SeekFrom::Start(0))
            .map_err(|error| {
                GhError::invalid_request(format!("could not rewind temp file: {error}"))
            })?;
        let reader = BufReader::new(temp.as_file());
        let stream = serde_json::Deserializer::from_reader(reader).into_iter::<Value>();
        let mut reviews = Vec::new();
        for item in stream {
            let value = item.map_err(|error| GhError::parse(error.to_string()))?;
            match value {
                Value::Array(items) => {
                    for item in items {
                        push_prior_review(&item, &mut reviews);
                    }
                }
                other => push_prior_review(&other, &mut reviews),
            }
        }
        Ok(reviews)
    }

    fn pull_head_sha(&self, repo: &str, pr_number: u64) -> Result<String, GhError> {
        let path = format!("repos/{repo}/pulls/{pr_number}");
        let values = self.api_json_values(&Self::string_args(&[&path]), None)?;
        extract_field(&values, &["head", "sha"])
    }

    fn token_login(&self) -> Result<String, GhError> {
        let payload = ViewerPayload {
            query: "query { viewer { login } }",
        };
        let stdin = serialize_payload(&payload)?;
        let args = Self::string_args(&["graphql", "--input", "-"]);
        let values = self.api_json_values(&args, Some(stdin))?;
        extract_field(&values, &["data", "viewer", "login"])
    }

    fn list_own_reviews(
        &self,
        repo: &str,
        pr_number: u64,
        login: &str,
    ) -> Result<Vec<OwnReview>, GhError> {
        let path = format!("repos/{repo}/pulls/{pr_number}/reviews?per_page=100");
        let args = Self::string_args(&["--paginate", &path]);
        let pages = self.api_json_values(&args, None)?;
        let valid = !pages.is_empty()
            && pages.iter().all(|page| {
                page.as_array()
                    .is_some_and(|items| items.iter().all(Value::is_object))
            });
        if !valid {
            return Err(GhError::invalid_response(
                "GitHub's response is not a list of reviews",
            ));
        }
        let mut own = Vec::new();
        for page in pages {
            if let Value::Array(items) = page {
                for item in items {
                    let review = Review::from_value(&item);
                    let (Some(id), Some(state)) = (review.id, review.state.as_ref()) else {
                        continue;
                    };
                    if own_state(&review, login).is_some() {
                        own.push(OwnReview {
                            id,
                            state: state.clone(),
                            body: review.body,
                            commit_id: review.commit_id,
                            html_url: review.html_url,
                        });
                    }
                }
            }
        }
        Ok(own)
    }

    fn post_review(
        &self,
        repo: &str,
        pr_number: u64,
        payload: &ReviewPayload,
    ) -> Result<PostedReview, GhError> {
        let path = format!("repos/{repo}/pulls/{pr_number}/reviews");
        let api_args = vec![
            "--method".to_string(),
            "POST".to_string(),
            path,
            "--input".to_string(),
            "-".to_string(),
        ];
        let stdin = serialize_payload(payload)?;
        let raw = self.run_api(&api_args, Some(stdin), false)?;
        let text = String::from_utf8_lossy(&raw.stdout);
        Ok(parse_posted_review(&text))
    }

    fn dismiss_review(
        &self,
        repo: &str,
        pr_number: u64,
        review_id: i64,
        message: &str,
    ) -> Result<(), GhError> {
        let review_path = format!("repos/{repo}/pulls/{pr_number}/reviews/{review_id}");
        let dismissal_path = format!("{review_path}/dismissals");
        let payload = DismissalPayload {
            message,
            event: "DISMISS",
        };
        let stdin = serialize_payload(&payload)?;
        let args = vec![
            "--method".to_string(),
            "PUT".to_string(),
            dismissal_path,
            "--input".to_string(),
            "-".to_string(),
        ];
        let reason = match self.api_json_values(&args, Some(stdin)) {
            Ok(_) => return Ok(()),
            Err(error) => error.to_string(),
        };
        let get_args = Self::string_args(&[&review_path]);
        if let Ok(values) = self.api_json_values(&get_args, None)
            && let Ok(state) = extract_field(&values, &["state"])
            && state == "DISMISSED"
        {
            return Ok(());
        }
        Err(GhError::dismissal(reason))
    }

    fn set_commit_status(&self, status: &CommitStatus) -> Result<CommitStatusResult, GhError> {
        let (repo, sha) = resolve_commit_status_target(&self.env, status);
        if self.env.is_dry_run() {
            let message = format!(
                "[dry-run] status {} ({}) on {repo}@{sha}: {}",
                status.state, status.context, status.description
            );
            return Ok(CommitStatusResult {
                recorded: true,
                dry_run: true,
                dry_run_message: Some(message),
            });
        }
        let token = self.env.github_token();
        if repo.is_empty() || sha.is_empty() || token.is_none() {
            return Ok(CommitStatusResult::default());
        }
        let description: String = status.description.chars().take(140).collect();
        let target_url = status
            .target_url
            .as_deref()
            .filter(|value| !value.is_empty());
        let payload = StatusPayload {
            state: &status.state,
            description,
            context: &status.context,
            target_url,
        };
        let stdin = serialize_payload(&payload)?;
        let path = format!("repos/{repo}/statuses/{sha}");
        let args = vec![
            "--method".to_string(),
            "POST".to_string(),
            path,
            "--input".to_string(),
            "-".to_string(),
        ];
        self.run_api(&args, Some(stdin), true)?;
        Ok(CommitStatusResult {
            recorded: true,
            dry_run: false,
            dry_run_message: None,
        })
    }

    fn env(&self) -> &ActionEnv {
        &self.env
    }
}

fn push_prior_review(value: &Value, reviews: &mut Vec<Review>) {
    if !value.is_object() {
        return;
    }
    let review = Review::from_value(value);
    if can_hold_prior_state(&review) {
        reviews.push(review);
    }
}
