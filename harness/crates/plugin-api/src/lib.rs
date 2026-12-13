//! The contract between the review kernel and its plugins.
//!
//! Every plugin implements [`Plugin`] and one of the review traits. This crate holds the
//! `Provider`, `Tool`, `FindingFilter`, `Sink` and `Observer` traits, and the run-event types
//! beside `Observer`. The other four traits arrive with their first plugin, under the same shape
//! rules: dyn compatible, a [`BoxFuture`] for async work, a context argument that never holds a
//! token value, and `#[non_exhaustive]` on every public type.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

mod events;

pub use events::{
    ConfigSource, EVENT_SCHEMA_VERSION, EVENT_TEXT_LIMIT_BYTES, Event, EventError, Level, Observer,
    Point, RunEvent, RunStatus, Source, ToolStatus,
};

/// The plugin API version that this crate defines. A manifest must carry the same number.
pub const API_VERSION: u32 = 1;

/// The future that every async trait method returns. Built from the standard library only.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An effect that a plugin declares in its manifest. The set is closed.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Effect {
    Write,
    Exec,
    Net,
    SandboxedExec,
}

impl Effect {
    /// The effect's name as a manifest spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Effect::Write => "write",
            Effect::Exec => "exec",
            Effect::Net => "net",
            Effect::SandboxedExec => "sandboxed-exec",
        }
    }
}

impl fmt::Display for Effect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a plugin reaches the kernel: compiled in, or read from a data file by a built-in plugin.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Form {
    BuiltIn,
    Declarative,
}

/// A plugin's id, the plugin API version it targets and the effects it declares.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub id: String,
    pub api: u32,
    pub effects: Vec<Effect>,
}

impl Manifest {
    pub fn new(id: impl Into<String>, api: u32, effects: impl IntoIterator<Item = Effect>) -> Self {
        Manifest {
            id: id.into(),
            api,
            effects: effects.into_iter().collect(),
        }
    }
}

/// The six failure classes. The kernel owns the resend and fallback policy for each.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginError {
    Transient(String),
    Quota(String),
    Auth(String),
    Request(String),
    BadResult(String),
    Config(String),
}

impl PluginError {
    /// The class name, as the run log prints it.
    pub fn class(&self) -> &'static str {
        match self {
            PluginError::Transient(_) => "transient",
            PluginError::Quota(_) => "quota",
            PluginError::Auth(_) => "auth",
            PluginError::Request(_) => "request",
            PluginError::BadResult(_) => "bad-result",
            PluginError::Config(_) => "config",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            PluginError::Transient(m)
            | PluginError::Quota(m)
            | PluginError::Auth(m)
            | PluginError::Request(m)
            | PluginError::BadResult(m)
            | PluginError::Config(m) => m,
        }
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} error: {}", self.class(), self.message())
    }
}

impl std::error::Error for PluginError {}

/// A failed provider request: the error class and any usage the provider reported for it. A
/// request can fail after the provider has billed its tokens, so a failure carries usage too.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct SendError {
    pub error: PluginError,
    pub usage: Option<Usage>,
}

impl SendError {
    pub fn new(error: PluginError) -> Self {
        SendError { error, usage: None }
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }
}

impl From<PluginError> for SendError {
    fn from(error: PluginError) -> Self {
        SendError::new(error)
    }
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for SendError {}

/// Finding severity.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

/// The model's confidence in a finding.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// The highest finding severity in a review, or `none` for a clean one.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MaxSeverity {
    None,
    Low,
    Medium,
    High,
    Critical,
}

/// One finding. The field names match the JSON keys of the shared result-block schema.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u64>,
    pub severity: Severity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Confidence>,
    pub title: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Vec<String>>,
}

impl Finding {
    pub fn new(
        id: impl Into<String>,
        file: impl Into<String>,
        severity: Severity,
        title: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Finding {
            id: id.into(),
            file: file.into(),
            line: None,
            end_line: None,
            severity,
            confidence: None,
            title: title.into(),
            summary: summary.into(),
            evidence: None,
        }
    }
}

/// The result block as the model writes it. It carries no `schema_version`: the `json-file`
/// sink adds that key. The open objects of the schema stay JSON maps, so no key is dropped.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewResult {
    pub merge_risk: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_severity: Option<MaxSeverity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blast_radius: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_breakdown: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings: Option<Vec<Finding>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_findings: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_checked: Option<Vec<String>>,
}

impl ReviewResult {
    pub fn new(merge_risk: u8) -> Self {
        ReviewResult {
            merge_risk,
            max_severity: None,
            verdict: None,
            blast_radius: None,
            risk_breakdown: None,
            findings: None,
            resolved_findings: None,
            cleared: None,
            not_checked: None,
        }
    }

    /// The findings, or an empty slice when the block has no `findings` key.
    pub fn findings(&self) -> &[Finding] {
        self.findings.as_deref().unwrap_or(&[])
    }
}

/// The fence tag that opens the result block in the model's Markdown.
pub const RESULT_FENCE_TAG: &str = "opencode-review-result";

/// Whether a line opens the result block: the fence and tag, then only spaces or tabs.
pub fn is_result_fence_start(line: &str) -> bool {
    line.strip_prefix("```")
        .and_then(|rest| rest.strip_prefix(RESULT_FENCE_TAG))
        .is_some_and(|rest| rest.chars().all(|c| c == ' ' || c == '\t'))
}

/// Whether a line closes a fence: three backticks, then only spaces or tabs.
pub fn is_fence_end(line: &str) -> bool {
    line.strip_prefix("```")
        .is_some_and(|rest| rest.chars().all(|c| c == ' ' || c == '\t'))
}

/// The text of the last closed result block in the model's Markdown, as the ByteMark Action
/// extracts it for OpenCode.
pub fn result_block(text: &str) -> Option<String> {
    let mut in_block = false;
    let mut buf: Vec<&str> = Vec::new();
    let mut last = None;
    for line in text.lines() {
        if is_result_fence_start(line) {
            in_block = true;
            buf.clear();
        } else if in_block && is_fence_end(line) {
            in_block = false;
            last = Some(buf.join("\n"));
        } else if in_block {
            buf.push(line);
        }
    }
    last
}

/// A skill that the review pass loads: its text goes to the model with the prompt.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    /// The profile that loads the skill.
    pub profile: String,
    pub name: String,
    pub source: Source,
    /// The commit the skill was read from. Absent for a built-in skill.
    pub sha: Option<String>,
    pub text: String,
}

impl Skill {
    pub fn new(
        profile: impl Into<String>,
        name: impl Into<String>,
        source: Source,
        text: impl Into<String>,
    ) -> Self {
        Skill {
            profile: profile.into(),
            name: name.into(),
            source,
            sha: None,
            text: text.into(),
        }
    }
}

/// The request that the loop sends to a provider.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub prompt: String,
    pub skills: Vec<Skill>,
    /// The results of the tool calls that the previous turn asked for. Empty on the first turn.
    pub tool_results: Vec<ToolOutcome>,
}

impl Request {
    pub fn new(prompt: impl Into<String>) -> Self {
        Request {
            prompt: prompt.into(),
            skills: Vec::new(),
            tool_results: Vec::new(),
        }
    }

    pub fn with_skills(mut self, skills: Vec<Skill>) -> Self {
        self.skills = skills;
        self
    }

    pub fn with_tool_results(mut self, tool_results: Vec<ToolOutcome>) -> Self {
        self.tool_results = tool_results;
        self
    }
}

/// Tokens and cost that a provider reports for one request. A count it does not report stays
/// `None`, never zero.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// In US dollars.
    pub cost: Option<f64>,
}

impl Usage {
    pub fn new(input_tokens: Option<u64>, output_tokens: Option<u64>, cost: Option<f64>) -> Self {
        Usage {
            input_tokens,
            output_tokens,
            cost,
        }
    }
}

/// A tool call that the model plans.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub tool: String,
    /// The arguments as the model wrote them.
    pub arguments: String,
}

impl ToolCall {
    pub fn new(
        id: impl Into<String>,
        tool: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        ToolCall {
            id: id.into(),
            tool: tool.into(),
            arguments: arguments.into(),
        }
    }
}

/// How one tool call ended, as the next turn tells the model.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutcome {
    pub call: String,
    pub status: ToolStatus,
    pub output: String,
}

impl ToolOutcome {
    pub fn new(call: impl Into<String>, status: ToolStatus, output: impl Into<String>) -> Self {
        ToolOutcome {
            call: call.into(),
            status,
            output: output.into(),
        }
    }
}

/// A provider's answer to one request: text, the tool calls the model plans, and usage.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<Usage>,
}

impl Response {
    pub fn new(text: impl Into<String>) -> Self {
        Response {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: None,
        }
    }

    pub fn with_tool_calls(mut self, tool_calls: Vec<ToolCall>) -> Self {
        self.tool_calls = tool_calls;
        self
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }
}

/// The final answer that filters see: the raw text and, if its result block parsed, the result.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub text: String,
    pub result: Option<ReviewResult>,
}

impl Answer {
    pub fn new(text: impl Into<String>, result: Option<ReviewResult>) -> Self {
        Answer {
            text: text.into(),
            result,
        }
    }
}

/// What sinks write: the model's Markdown with the result block cut out, and the parsed result.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct Review {
    pub markdown: String,
    pub result: ReviewResult,
}

impl Review {
    pub fn new(markdown: impl Into<String>, result: ReviewResult) -> Self {
        Review {
            markdown: markdown.into(),
            result,
        }
    }
}

/// The context of a provider call. It never holds a token value.
#[non_exhaustive]
#[derive(Clone, Debug, Default)]
pub struct ProviderCtx {}

impl ProviderCtx {
    pub fn new() -> Self {
        ProviderCtx {}
    }
}

/// The context of a filter call. It never holds a token value.
#[non_exhaustive]
#[derive(Clone, Debug, Default)]
pub struct FilterCtx {}

impl FilterCtx {
    pub fn new() -> Self {
        FilterCtx {}
    }
}

/// A path inside the repository: relative, with `/` between plain names. It names one exact
/// tree entry, with no pattern, no `.` or `..` and no `.git`.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoPath(String);

impl RepoPath {
    pub fn new(path: &str) -> Result<RepoPath, String> {
        if path.is_empty() {
            return Err("the repo path is empty".into());
        }
        if path.len() > 4096 {
            return Err("the repo path is longer than 4096 bytes".into());
        }
        if path.chars().any(|c| c.is_control() || c == '\\') {
            return Err("the repo path holds a control character or a backslash".into());
        }
        if path.starts_with('/') {
            return Err("the repo path must be relative to the repository root".into());
        }
        for part in path.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return Err(
                    "the repo path must name plain names joined by `/`, with no empty, `.` or `..` part"
                        .into(),
                );
            }
            if part.eq_ignore_ascii_case(".git") {
                return Err("the repo path must not name `.git`".into());
            }
        }
        Ok(RepoPath(path.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What kind of tree entry a repository listing reports.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoEntryKind {
    /// A regular file (mode `100644` or `100755`).
    File,
    /// A symbolic link (mode `120000`). Never followed.
    Symlink,
    /// A submodule entry (kind `commit`). Never entered.
    Submodule,
    /// Any other non-regular entry.
    Other,
}

/// One entry in a commit's tree listing.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoEntry {
    pub path: String,
    pub kind: RepoEntryKind,
    /// Git object id, used to read regular file blobs without a second listing.
    pub oid: String,
    /// Size in bytes, or 0 for entries whose git listing reports `-`.
    pub size: u64,
}

impl RepoEntry {
    pub fn new(
        path: impl Into<String>,
        kind: RepoEntryKind,
        oid: impl Into<String>,
        size: u64,
    ) -> Self {
        RepoEntry {
            path: path.into(),
            kind,
            oid: oid.into(),
            size,
        }
    }
}

/// The result of listing a commit's tree.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoListing {
    pub entries: Vec<RepoEntry>,
    /// True when the listing stopped at the kernel's output cap.
    pub truncated: bool,
}

impl RepoListing {
    pub fn new(entries: Vec<RepoEntry>, truncated: bool) -> Self {
        RepoListing { entries, truncated }
    }
}

/// Why a read through [`RepoFiles`] failed.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoReadError {
    /// The path failed repository path validation.
    InvalidPath(String),
    /// The entry exists, but it is not a regular file (for example a symbolic link, directory or
    /// submodule).
    NotAFile(String),
    /// The file is larger than the requested byte cap.
    TooLarge { cap: u64 },
    /// The git service failed to read the repository.
    Git(String),
}

impl fmt::Display for RepoReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RepoReadError::InvalidPath(reason) => f.write_str(reason),
            RepoReadError::NotAFile(what) => write!(f, "it is {what}, not a regular file"),
            RepoReadError::TooLarge { cap } => {
                write!(f, "the file is larger than the {cap}-byte cap")
            }
            RepoReadError::Git(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for RepoReadError {}

/// Origin-bound read-only handle to the repository under review.
///
/// Code-inspection tools read the PR head tree through this handle. The kernel implements it on
/// top of the hardened git service, so tools never read the working directory on disk and never
/// follow symbolic links.
pub trait RepoFiles: Send + Sync {
    /// The resolved base commit id (full hex SHA).
    fn base_sha(&self) -> &str;
    /// The resolved PR head commit id (full hex SHA).
    fn head_sha(&self) -> &str;
    /// Lists entries in the PR head tree up to the kernel's listing cap.
    ///
    /// When `prefix` is given, only entries equal to `prefix` or under `prefix/` are returned.
    /// Symbolic links and submodules are reported with their [`RepoEntryKind`] and never
    /// followed.
    fn list_tree(&self, prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError>;
    /// Reads a regular file at `path` in the PR head tree, up to `cap` bytes.
    /// Returns `Ok(None)` when the head tree has no entry at `path`.
    fn read_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError>;
    /// Reads a regular blob from the repository by its object id, up to `cap` bytes.
    fn read_blob(&self, oid: &str, cap: u64) -> Result<Vec<u8>, RepoReadError>;
}

/// What a [`Tool`] call returns to the kernel before the kernel applies its output bound.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub status: ToolStatus,
    pub text: String,
    /// An optional lower byte limit requested by the tool. The kernel enforces the smaller of the
    /// effective bound and this value, so a tool can only lower the bound, never raise it.
    pub max_bytes: Option<u64>,
}

impl ToolOutput {
    pub fn new(status: ToolStatus, text: impl Into<String>) -> Self {
        ToolOutput {
            status,
            text: text.into(),
            max_bytes: None,
        }
    }

    pub fn ok(text: impl Into<String>) -> Self {
        Self::new(ToolStatus::Ok, text)
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self::new(ToolStatus::Error, text)
    }

    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }
}

/// The context of a tool call: origin-bound read handles and the tool's effective output bound.
/// It never holds a token value.
#[non_exhaustive]
#[derive(Clone)]
pub struct ToolCtx {
    repo: Option<Arc<dyn RepoFiles>>,
    output_bound: u64,
}

impl ToolCtx {
    pub fn new(output_bound: u64) -> Self {
        ToolCtx {
            repo: None,
            output_bound,
        }
    }

    pub fn with_repo(mut self, repo: Arc<dyn RepoFiles>) -> Self {
        self.repo = Some(repo);
        self
    }

    /// The origin-bound repository handle, or `None` when the review runs without `--repo`.
    pub fn repo(&self) -> Option<&dyn RepoFiles> {
        self.repo.as_deref()
    }

    /// The tool's effective output bound in bytes.
    pub fn output_bound(&self) -> u64 {
        self.output_bound
    }
}

impl fmt::Debug for ToolCtx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCtx")
            .field("has_repo", &self.repo.is_some())
            .field("output_bound", &self.output_bound)
            .finish()
    }
}

/// The context of a sink call: the output directory that the kernel was given. It never holds a
/// token value.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct SinkCtx {
    out_dir: PathBuf,
}

impl SinkCtx {
    pub fn new(out_dir: impl Into<PathBuf>) -> Self {
        SinkCtx {
            out_dir: out_dir.into(),
        }
    }

    pub fn out_dir(&self) -> &Path {
        &self.out_dir
    }
}

/// Every plugin has a manifest.
pub trait Plugin: Send + Sync {
    fn manifest(&self) -> &Manifest;
}

/// Sends a request to a model and returns its answer. A failed request returns its error class
/// and any usage the provider reported for it.
pub trait Provider: Plugin {
    fn send<'a>(
        &'a self,
        ctx: &'a ProviderCtx,
        req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>>;
}

/// Checks or changes the final answer before any sink sees it.
pub trait FindingFilter: Plugin {
    fn filter<'a>(
        &'a self,
        ctx: &'a FilterCtx,
        answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>>;
}

/// Writes a finished review somewhere.
pub trait Sink: Plugin {
    fn write<'a>(
        &'a self,
        ctx: &'a SinkCtx,
        review: &'a Review,
    ) -> BoxFuture<'a, Result<(), PluginError>>;
}

/// Inspects repository or review data for the model. Every built-in tool is read-only, and the
/// kernel enforces its output bound.
pub trait Tool: Plugin {
    fn call<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<ToolOutput, PluginError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_block_takes_the_last_closed_block() {
        let text = "## Summary\n```opencode-review-result\n{\"merge_risk\":5}\n```\nmore\n```opencode-review-result \t\n{\"merge_risk\":1}\n```\n";
        assert_eq!(result_block(text).as_deref(), Some("{\"merge_risk\":1}"));
    }

    #[test]
    fn result_block_ignores_an_unclosed_block_and_other_tags() {
        assert_eq!(result_block("```json\n{}\n```\n"), None);
        assert_eq!(result_block("```opencode-review-result\n{}\n"), None);
        assert_eq!(result_block("```opencode-review-resultx\n{}\n```\n"), None);
    }

    #[test]
    fn traits_are_dyn_compatible() {
        fn provider(_: Option<Box<dyn Provider>>) {}
        fn tool(_: Option<Box<dyn Tool>>) {}
        fn repo_files(_: Option<Arc<dyn RepoFiles>>) {}
        fn filter(_: Option<Box<dyn FindingFilter>>) {}
        fn sink(_: Option<Box<dyn Sink>>) {}
        fn observer(_: Option<Box<dyn Observer>>) {}
        provider(None);
        tool(None);
        repo_files(None);
        filter(None);
        sink(None);
        observer(None);
    }

    #[test]
    fn finding_serializes_without_absent_optional_keys() {
        let finding = Finding::new("F1", "src/lib.rs", Severity::Low, "Title", "Summary.");
        let value = serde_json::to_value(&finding).unwrap();
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["file", "id", "severity", "summary", "title"]);
    }
}
