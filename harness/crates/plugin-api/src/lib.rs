//! The contract between the review kernel and its plugins.
//!
//! Every plugin implements [`Plugin`] and one of the review traits. This crate holds the
//! `Provider`, `FindingFilter` and `Sink` traits. The other six traits arrive with their first
//! plugin, under the same shape rules: dyn compatible, a [`BoxFuture`] for async work, a context
//! argument that never holds a token value, and `#[non_exhaustive]` on every public type.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use serde::{Deserialize, Serialize};

/// The plugin API version that this crate defines. A manifest must carry the same number.
pub const API_VERSION: u32 = 1;

/// The future that every async trait method returns. Built from the standard library only.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An effect that a plugin declares in its manifest. The set is closed.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    Read,
    Write,
    Exec,
    Net,
    SandboxedExec,
}

impl Effect {
    /// The effect's name as a manifest spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Effect::Read => "read",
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// The request that the loop sends to a provider.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub prompt: String,
}

impl Request {
    pub fn new(prompt: impl Into<String>) -> Self {
        Request {
            prompt: prompt.into(),
        }
    }
}

/// A provider's answer to one request.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub text: String,
}

impl Response {
    pub fn new(text: impl Into<String>) -> Self {
        Response { text: text.into() }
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

/// Sends a request to a model and returns its answer.
pub trait Provider: Plugin {
    fn send<'a>(
        &'a self,
        ctx: &'a ProviderCtx,
        req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, PluginError>>;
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
        fn filter(_: Option<Box<dyn FindingFilter>>) {}
        fn sink(_: Option<Box<dyn Sink>>) {}
        provider(None);
        filter(None);
        sink(None);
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
