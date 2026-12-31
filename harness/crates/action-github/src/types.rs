//! Shared types for the Action GitHub seam.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Environment strings the Action sees, captured once and passed to either adapter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionEnv {
    vars: BTreeMap<String, String>,
}

impl ActionEnv {
    /// The current process environment.
    pub fn from_process() -> Self {
        Self {
            vars: std::env::vars().collect(),
        }
    }

    /// Build an environment from key/value pairs.
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self {
            vars: pairs
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        }
    }

    /// Return a copy with one variable set.
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.vars.insert(key.into(), value.into());
        self
    }

    /// Return a copy without one variable.
    pub fn without(mut self, key: &str) -> Self {
        self.vars.remove(key);
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }

    /// A variable value, treating an empty string as unset.
    pub fn get_nonempty(&self, key: &str) -> Option<&str> {
        self.get(key).filter(|value| !value.is_empty())
    }

    pub fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    /// Token precedence: `GH_TOKEN`, then `GITHUB_TOKEN`.
    pub fn github_token(&self) -> Option<String> {
        self.get_nonempty("GH_TOKEN")
            .or_else(|| self.get_nonempty("GITHUB_TOKEN"))
            .map(str::to_string)
    }

    /// True only when `OA_DRY_RUN` is set to `true`.
    pub fn is_dry_run(&self) -> bool {
        self.get_nonempty("OA_DRY_RUN").unwrap_or("false") == "true"
    }

    /// The child environment for `gh`: a copy with the token injected as `GH_TOKEN` only.
    pub fn child_env(&self) -> BTreeMap<String, String> {
        let mut env = self.vars.clone();
        if let Some(token) = self.github_token() {
            env.insert("GH_TOKEN".to_string(), token);
        }
        env
    }
}

/// GitHub Actions annotation kind, plus plain stderr text for dry-run lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    Warning,
    Notice,
    Error,
    Plain,
}

/// Which output stream an Action message goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// One message the Action prints to stderr or stdout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionMessage {
    pub kind: MessageKind,
    pub text: String,
}

impl ActionMessage {
    pub fn warning(text: impl Into<String>) -> Self {
        Self {
            kind: MessageKind::Warning,
            text: text.into(),
        }
    }

    pub fn notice(text: impl Into<String>) -> Self {
        Self {
            kind: MessageKind::Notice,
            text: text.into(),
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            kind: MessageKind::Error,
            text: text.into(),
        }
    }

    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            kind: MessageKind::Plain,
            text: text.into(),
        }
    }

    /// The stream that carries this message. Notices go to stdout; warnings, errors and plain
    /// dry-run lines go to stderr.
    pub fn stream(&self) -> OutputStream {
        match self.kind {
            MessageKind::Notice => OutputStream::Stdout,
            MessageKind::Warning | MessageKind::Error | MessageKind::Plain => OutputStream::Stderr,
        }
    }

    /// Render as a GitHub Actions workflow command line (without a trailing newline).
    pub fn render(&self) -> String {
        match self.kind {
            MessageKind::Warning => format!("::warning::{}", escape_annotation(&self.text)),
            MessageKind::Notice => format!("::notice::{}", escape_annotation(&self.text)),
            MessageKind::Error => format!("::error::{}", escape_annotation(&self.text)),
            MessageKind::Plain => self.text.clone(),
        }
    }
}

/// Render stdout messages as log lines, each ending in a newline.
pub fn render_stdout(messages: &[ActionMessage]) -> String {
    let mut out = String::new();
    for message in messages {
        if message.stream() == OutputStream::Stdout {
            out.push_str(&message.render());
            out.push('\n');
        }
    }
    out
}

/// Render stderr messages as log lines, each ending in a newline.
pub fn render_stderr(messages: &[ActionMessage]) -> String {
    let mut out = String::new();
    for message in messages {
        if message.stream() == OutputStream::Stderr {
            out.push_str(&message.render());
            out.push('\n');
        }
    }
    out
}

/// Escape percent signs and line breaks for GitHub Actions workflow commands.
pub fn escape_annotation(text: &str) -> String {
    text.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// What kind of `gh` failure this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GhErrorKind {
    Spawn,
    NonZero,
    Parse,
    InvalidResponse,
    InvalidRequest,
    Dismissal,
}

/// Central error type for the Action GitHub seam.
///
/// `detail` holds either the raw OS error (for `Spawn`), the redacted `": first stderr line"`
/// suffix (for `NonZero`), or a response/validation message. Error formatting goes through
/// [`fmt::Display`] so every caller renders failures the same way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhError {
    pub kind: GhErrorKind,
    pub exit_code: Option<i32>,
    pub detail: String,
}

impl GhError {
    pub fn spawn(detail: impl Into<String>) -> Self {
        Self {
            kind: GhErrorKind::Spawn,
            exit_code: None,
            detail: detail.into(),
        }
    }

    pub fn nonzero(exit_code: i32, detail: impl Into<String>) -> Self {
        Self {
            kind: GhErrorKind::NonZero,
            exit_code: Some(exit_code),
            detail: detail.into(),
        }
    }

    pub fn parse(detail: impl Into<String>) -> Self {
        Self {
            kind: GhErrorKind::Parse,
            exit_code: None,
            detail: detail.into(),
        }
    }

    pub fn invalid_response(detail: impl Into<String>) -> Self {
        Self {
            kind: GhErrorKind::InvalidResponse,
            exit_code: None,
            detail: detail.into(),
        }
    }

    pub fn invalid_request(detail: impl Into<String>) -> Self {
        Self {
            kind: GhErrorKind::InvalidRequest,
            exit_code: None,
            detail: detail.into(),
        }
    }

    pub fn dismissal(detail: impl Into<String>) -> Self {
        Self {
            kind: GhErrorKind::Dismissal,
            exit_code: None,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for GhError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            GhErrorKind::Spawn => write!(f, "could not run gh: {}", self.detail),
            GhErrorKind::NonZero => {
                let code = self.exit_code.unwrap_or(-1);
                write!(f, "gh exited with code {code}{}", self.detail)
            }
            _ => write!(f, "{}", self.detail),
        }
    }
}

impl std::error::Error for GhError {}

/// A review author as GitHub's REST API returns it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewUser {
    pub login: String,
    /// The `type` field, such as `Bot` or `User`.
    pub user_type: Option<String>,
}

/// One pull request review, covering the fields the Action reads and posts with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Review {
    pub id: Option<i64>,
    pub state: Option<String>,
    pub body: String,
    pub commit_id: Option<String>,
    pub user: Option<ReviewUser>,
    pub author_association: Option<String>,
    pub html_url: Option<String>,
}

impl Review {
    /// Convert a GitHub review JSON object into a typed review. Missing or malformed fields
    /// become `None`/empty, matching the Python dict lookups.
    pub fn from_value(value: &Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        let id = object.get("id").and_then(Value::as_i64);
        let state = object
            .get("state")
            .and_then(Value::as_str)
            .map(str::to_string);
        let body = object
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let commit_id = object
            .get("commit_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let user = object
            .get("user")
            .and_then(Value::as_object)
            .map(|user| ReviewUser {
                login: user
                    .get("login")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                user_type: user.get("type").and_then(Value::as_str).map(str::to_string),
            });
        let author_association = object
            .get("author_association")
            .and_then(Value::as_str)
            .map(str::to_string);
        let html_url = object
            .get("html_url")
            .and_then(Value::as_str)
            .map(str::to_string);
        Self {
            id,
            state,
            body,
            commit_id,
            user,
            author_association,
            html_url,
        }
    }
}

/// A review by ByteMark's own login that ends with a complete review state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnReview {
    pub id: i64,
    pub state: String,
    pub body: String,
    pub commit_id: Option<String>,
    pub html_url: Option<String>,
}

/// A linked closing issue returned by GraphQL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedIssue {
    pub number: Option<u64>,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
}

/// A review state object parsed from a hidden trailing comment.
pub type ReviewState = serde_json::Map<String, Value>;

/// The verdict fields a skipped review may report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredVerdict {
    pub merge_risk: i64,
    pub max_severity: String,
    pub verdict: String,
    pub reviewed_sha: String,
}

/// What the Action posts to `POST repos/{repo}/pulls/{pr}/reviews`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewPayload {
    pub commit_id: String,
    pub event: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comments: Vec<Value>,
}

/// The parsed response to a review POST. Empty or non-object responses leave the fields empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostedReview {
    pub raw_response: String,
    pub html_url: Option<String>,
    pub id: Option<i64>,
    pub author_login: Option<String>,
    pub parse_error: Option<String>,
}

/// Input to a commit status POST. `sha` and `repo` fall back to the adapter's environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitStatus {
    pub state: String,
    pub description: String,
    pub context: String,
    pub target_url: Option<String>,
    pub sha: Option<String>,
    pub repo: Option<String>,
}

impl CommitStatus {
    pub fn new(
        state: impl Into<String>,
        description: impl Into<String>,
        context: impl Into<String>,
    ) -> Self {
        Self {
            state: state.into(),
            description: description.into(),
            context: context.into(),
            target_url: None,
            sha: None,
            repo: None,
        }
    }

    pub fn with_target_url(mut self, target_url: impl Into<String>) -> Self {
        self.target_url = Some(target_url.into());
        self
    }

    pub fn with_sha(mut self, sha: impl Into<String>) -> Self {
        self.sha = Some(sha.into());
        self
    }

    pub fn with_repo(mut self, repo: impl Into<String>) -> Self {
        self.repo = Some(repo.into());
        self
    }
}

/// Outcome of a commit status request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitStatusResult {
    /// True when GitHub recorded the status or the run was a dry-run.
    pub recorded: bool,
    pub dry_run: bool,
    pub dry_run_message: Option<String>,
}

/// Outcome of the posting ladder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostOutcome {
    pub published: bool,
    pub event: String,
    pub posted: PostedReview,
}

/// Input to the high-level decision publishing policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishRequest {
    pub repo: String,
    pub pr_number: u64,
    pub head_sha: String,
    /// The event that the Merge Risk calls for, before head or fallback adjustments.
    pub scored_event: String,
    pub body: String,
    pub inline_comments: Vec<Value>,
    pub status: Option<CommitStatus>,
    /// When false, skip event selection, posting and dismissal, as `post-pr-review: false` does.
    pub post_review: bool,
}

/// Outcome of [`crate::policy::publish_review`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishOutcome {
    pub published: bool,
    pub review_event: String,
    pub review_url: String,
    pub posted: Option<PostedReview>,
    pub head_moved: bool,
    pub status_ok: Option<bool>,
}

/// A status request the in-memory adapter recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentStatus {
    pub state: String,
    pub description: String,
    pub context: String,
    pub target_url: Option<String>,
    pub repo: String,
    pub sha: String,
}

/// A dismissal the in-memory adapter recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DismissalRecord {
    pub review_id: i64,
    pub message: String,
}
