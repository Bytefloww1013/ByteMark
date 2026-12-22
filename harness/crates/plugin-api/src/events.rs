//! The run-event schema and the `Observer` trait, from the #21 decision.
//!
//! The kernel builds each event, removes every secret value it holds from the event's text,
//! bounds each text field and only then hands the event to the observers. One schema serves the
//! event bus and the later trace file.
//!
//! Compatibility rule: a consumer ignores event names and fields it does not know. An added event
//! or an added optional field keeps [`EVENT_SCHEMA_VERSION`]. A rename, a removal, or a change of
//! a field's type or meaning bumps it. An optional field that the run cannot fill stays absent,
//! never zero or empty.
//!
//! `finding_dropped.filter` and the keys of `run_finished.findings_dropped` name what removed a
//! finding: a filter id, or the reviewer name of a refuting subagent pass such as `refuter`. A
//! new value there is additive and keeps the version, so a consumer must not assume that every
//! value is a filter plugin id.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::{Confidence, Effect, Form, Plugin, PluginError, SendError, Severity};

/// The version of the run-event schema. Every event carries it as `schema_version`.
pub const EVENT_SCHEMA_VERSION: u32 = 1;

/// The most bytes that one event text field keeps, after secret removal.
///
/// Provisional: the maintainer accepted 4 KiB for now. The final value waits for evidence from
/// representative reviews on how often text is cut and whether useful evidence is lost; the
/// `text_fields_cut` and `text_bytes_cut` totals on `run_finished` give that count without
/// collecting the text. A later observer, such as `trace`, may set a lower bound, never a
/// higher one.
pub const EVENT_TEXT_LIMIT_BYTES: usize = 4096;

/// How much of each event an observer receives.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Every event, without the text fields that only `full` carries: tool arguments and
    /// results, and a finding's `summary` and `evidence`.
    Summary,
    /// Every event with its text fields, after secret removal and bounds.
    Full,
}

/// Watches the run. An observer is read-only: nothing it returns reaches the review loop.
///
/// An observer that returns an error or panics changes neither the findings nor the exit status.
/// The kernel logs the failure and sends that observer no further event in the run.
pub trait Observer: Plugin {
    fn level(&self) -> Level;
    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError>;
}

/// One run event: the envelope that every event carries, and the event itself.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RunEvent {
    pub schema_version: u32,
    pub run_id: String,
    /// The event's place in the run, from 1, with no gap.
    pub seq: u64,
    /// When the kernel built the event: RFC 3339 in UTC, with milliseconds.
    pub time: String,
    /// The text fields that the bound cut, mapped to the bytes cut from each. Absent when the
    /// bound cut nothing. A path such as `evidence.1` names one item of a list.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub text_cut: BTreeMap<String, u64>,
    #[serde(flatten)]
    pub event: Event,
}

impl RunEvent {
    pub fn new(run_id: impl Into<String>, seq: u64, time: impl Into<String>, event: Event) -> Self {
        RunEvent {
            schema_version: EVENT_SCHEMA_VERSION,
            run_id: run_id.into(),
            seq,
            time: time.into(),
            text_cut: BTreeMap::new(),
            event,
        }
    }

    /// The event's name, as the `event` key spells it.
    pub fn name(&self) -> &'static str {
        self.event.name()
    }

    /// The event as a `summary` observer sees it: without the fields that only `full` carries,
    /// and with `text_cut` limited to the fields it keeps.
    pub fn to_summary(&self) -> RunEvent {
        let mut summary = self.clone();
        summary.event = self.event.to_summary();
        let mut kept = Vec::new();
        summary
            .event
            .for_each_text(&mut |name, _| kept.push(name.to_string()));
        summary.text_cut.retain(|name, _| kept.contains(name));
        summary
    }
}

/// Where a plugin or a skill came from.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    BuiltIn,
    Operator,
    Repo,
}

/// Which commit the run's repo config came from.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConfigSource {
    Base,
    Head,
}

/// The nine extension points.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Point {
    Provider,
    Catalog,
    Tool,
    ContextPack,
    Profile,
    Guard,
    FindingFilter,
    Sink,
    Observer,
}

/// How a tool call ended.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolStatus {
    Ok,
    Error,
    Refused,
}

/// How the run ended.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunStatus {
    /// A review was written.
    Ok,
    /// The run stopped with no review written.
    Failed,
    /// Every model in the model chain failed to produce a valid review.
    AllModelsFailed,
    /// The run's time, turn or token budget was spent before a review finished.
    BudgetSpent,
}

/// A failed request: its error class, message, and any structured provider detail.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EventError {
    pub class: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
}

impl EventError {
    pub fn new(class: impl Into<String>, message: impl Into<String>) -> Self {
        EventError {
            class: class.into(),
            message: message.into(),
            status: None,
            provider_code: None,
            request_id: None,
            retry_after_ms: None,
            attempt: None,
        }
    }

    pub fn from_send_error(failure: &SendError, attempt: Option<u32>) -> Self {
        let mut error = EventError::from(&failure.error);
        error.attempt = attempt;
        if let Some(detail) = failure.detail() {
            error.status = detail.status;
            error.provider_code = detail.provider_code.clone();
            error.request_id = detail.request_id.clone();
            error.retry_after_ms = detail
                .retry_after
                .map(|d| d.as_millis().try_into().unwrap_or(u64::MAX));
        }
        error
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_provider_code(mut self, code: impl Into<String>) -> Self {
        self.provider_code = Some(code.into());
        self
    }

    pub fn with_request_id(mut self, id: impl Into<String>) -> Self {
        self.request_id = Some(id.into());
        self
    }

    pub fn with_retry_after_ms(mut self, retry_after_ms: u64) -> Self {
        self.retry_after_ms = Some(retry_after_ms);
        self
    }

    pub fn with_attempt(mut self, attempt: u32) -> Self {
        self.attempt = Some(attempt);
        self
    }
}

impl From<&PluginError> for EventError {
    fn from(error: &PluginError) -> Self {
        EventError::new(error.class(), error.message())
    }
}

/// The run events, `run_started` to `run_finished`. The `event` key holds the name.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The run starts. Base and head SHAs and the config source stay absent until the kernel
    /// resolves them from git and config.
    #[non_exhaustive]
    RunStarted {
        #[serde(skip_serializing_if = "Option::is_none")]
        base_sha: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        head_sha: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        config_source: Option<ConfigSource>,
        /// The active operator grants, by name.
        grants: Vec<String>,
    },
    /// A plugin is registered for the run.
    #[non_exhaustive]
    PluginLoaded {
        point: Point,
        plugin: String,
        api: u32,
        effects: Vec<Effect>,
        form: Form,
        source: Source,
        /// The commit a repo plugin loaded from. Absent for a built-in plugin.
        #[serde(skip_serializing_if = "Option::is_none")]
        sha: Option<String>,
    },
    /// A profile loads a skill.
    #[non_exhaustive]
    SkillLoaded {
        profile: String,
        skill: String,
        source: Source,
        #[serde(skip_serializing_if = "Option::is_none")]
        sha: Option<String>,
        bytes: u64,
    },
    /// A request goes to a provider. `model` and `wire_format` stay absent until the catalog
    /// names them.
    #[non_exhaustive]
    RequestSent {
        request: u64,
        provider: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        wire_format: Option<String>,
        turn: u32,
    },
    /// The request ends, with an answer or an error. Token counts and cost stay absent when the
    /// provider does not report them.
    #[non_exhaustive]
    ResponseReceived {
        request: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        attempt: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        moved_to: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        /// Cached input tokens reported by the provider, when available.
        #[serde(skip_serializing_if = "Option::is_none")]
        cached_input_tokens: Option<u64>,
        /// Input tokens the provider wrote to its prompt cache, when available.
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_creation_input_tokens: Option<u64>,
        /// Reasoning tokens reported by the provider, when available.
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_tokens: Option<u64>,
        /// In US dollars.
        #[serde(skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
        duration_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<EventError>,
    },
    /// A call that the model planned reaches the gate.
    #[non_exhaustive]
    ToolCalled {
        call: String,
        tool: String,
        /// Only at [`Level::Full`].
        #[serde(skip_serializing_if = "Option::is_none")]
        arguments: Option<String>,
    },
    /// The call ends, or a guard refuses it.
    #[non_exhaustive]
    ToolResult {
        call: String,
        status: ToolStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        refused_by: Option<String>,
        duration_ms: u64,
        /// The size of the whole result, before any bound. The kernel measures it after it
        /// removes the secrets it holds. A refused call gives the size of the refusal text.
        bytes: u64,
        /// The bytes that the tool's output bound cut from the result. When it is above 0, the
        /// kernel removed held secrets, measured `bytes`, kept the first `bytes - bytes_cut`
        /// bytes, and only then appended its truncation note. So `result` starts with exactly
        /// those kept bytes, until the event text bound cuts it.
        bytes_cut: u64,
        /// Only at [`Level::Full`].
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        /// The byte offsets in `result` where the tool cut its own text (see
        /// [`crate::ToolOutput::cuts`]). It is for observers only and is never written.
        #[serde(skip)]
        cuts: Vec<usize>,
    },
    /// The final result yields a finding. The fields follow the `Finding` contract.
    #[non_exhaustive]
    FindingProduced {
        finding: String,
        file: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        line: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_line: Option<u64>,
        severity: Severity,
        #[serde(skip_serializing_if = "Option::is_none")]
        confidence: Option<Confidence>,
        title: String,
        /// Only at [`Level::Full`].
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// Only at [`Level::Full`].
        #[serde(skip_serializing_if = "Option::is_none")]
        evidence: Option<Vec<String>>,
    },
    /// A finding was removed by a finding filter or by the opt-in `refuter` pass. `filter` holds
    /// the filter id, or `refuter`. The kernel emits this when the pass is accepted, before any
    /// `finding_produced` event, so a dropped finding stays attributable.
    #[non_exhaustive]
    FindingDropped {
        filter: String,
        finding: String,
        file: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        line: Option<u64>,
        severity: Severity,
        /// Only at [`Level::Full`].
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// The run ends.
    #[non_exhaustive]
    RunFinished {
        status: RunStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Totals over the run's responses. Absent when no response reported the count.
        #[serde(skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cached_input_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_creation_input_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
        findings_kept: u64,
        /// For each filter that dropped findings, and for the `refuter` pass when it finished,
        /// how many it dropped.
        findings_dropped: BTreeMap<String, u64>,
        /// How many event text fields the bound cut in this run, and the bytes it cut.
        text_fields_cut: u64,
        text_bytes_cut: u64,
    },
}

impl Event {
    pub fn run_started(grants: Vec<String>) -> Self {
        Event::RunStarted {
            base_sha: None,
            head_sha: None,
            config_source: None,
            grants,
        }
    }

    pub fn plugin_loaded(
        point: Point,
        plugin: impl Into<String>,
        api: u32,
        effects: Vec<Effect>,
        form: Form,
        source: Source,
    ) -> Self {
        Event::PluginLoaded {
            point,
            plugin: plugin.into(),
            api,
            effects,
            form,
            source,
            sha: None,
        }
    }

    pub fn skill_loaded(
        profile: impl Into<String>,
        skill: impl Into<String>,
        source: Source,
        sha: Option<String>,
        bytes: u64,
    ) -> Self {
        Event::SkillLoaded {
            profile: profile.into(),
            skill: skill.into(),
            source,
            sha,
            bytes,
        }
    }

    pub fn request_sent(request: u64, provider: impl Into<String>, turn: u32) -> Self {
        Event::RequestSent {
            request,
            provider: provider.into(),
            model: None,
            wire_format: None,
            turn,
        }
    }

    pub fn request_sent_for(
        request: u64,
        provider: impl Into<String>,
        model: Option<String>,
        wire_format: Option<String>,
        turn: u32,
    ) -> Self {
        Event::RequestSent {
            request,
            provider: provider.into(),
            model,
            wire_format,
            turn,
        }
    }

    pub fn response_received(
        request: u64,
        usage: Option<&crate::Usage>,
        duration_ms: u64,
        error: Option<EventError>,
    ) -> Self {
        Event::ResponseReceived {
            request,
            model: None,
            attempt: None,
            moved_to: None,
            input_tokens: usage.and_then(|u| u.input_tokens),
            output_tokens: usage.and_then(|u| u.output_tokens),
            cached_input_tokens: usage.and_then(|u| u.cached_input_tokens),
            cache_creation_input_tokens: usage.and_then(|u| u.cache_creation_input_tokens),
            reasoning_tokens: usage.and_then(|u| u.reasoning_tokens),
            cost: usage.and_then(|u| u.cost),
            duration_ms,
            error,
        }
    }

    pub fn response_received_for(
        request: u64,
        model: Option<String>,
        attempt: Option<u32>,
        moved_to: Option<String>,
        usage: Option<&crate::Usage>,
        duration_ms: u64,
        error: Option<EventError>,
    ) -> Self {
        Event::ResponseReceived {
            request,
            model,
            attempt,
            moved_to,
            input_tokens: usage.and_then(|u| u.input_tokens),
            output_tokens: usage.and_then(|u| u.output_tokens),
            cached_input_tokens: usage.and_then(|u| u.cached_input_tokens),
            cache_creation_input_tokens: usage.and_then(|u| u.cache_creation_input_tokens),
            reasoning_tokens: usage.and_then(|u| u.reasoning_tokens),
            cost: usage.and_then(|u| u.cost),
            duration_ms,
            error,
        }
    }

    pub fn tool_called(
        call: impl Into<String>,
        tool: impl Into<String>,
        arguments: Option<String>,
    ) -> Self {
        Event::ToolCalled {
            call: call.into(),
            tool: tool.into(),
            arguments,
        }
    }

    pub fn tool_result(
        call: impl Into<String>,
        status: ToolStatus,
        duration_ms: u64,
        bytes: u64,
        bytes_cut: u64,
        refused_by: Option<String>,
        result: Option<String>,
    ) -> Self {
        Event::ToolResult {
            call: call.into(),
            status,
            refused_by,
            duration_ms,
            bytes,
            bytes_cut,
            result,
            cuts: Vec::new(),
        }
    }

    pub fn tool_result_full(
        call: impl Into<String>,
        status: ToolStatus,
        refused_by: Option<String>,
        duration_ms: u64,
        bytes: u64,
        bytes_cut: u64,
        result: Option<String>,
    ) -> Self {
        Event::ToolResult {
            call: call.into(),
            status,
            refused_by,
            duration_ms,
            bytes,
            bytes_cut,
            result,
            cuts: Vec::new(),
        }
    }

    /// This event with the offsets where the tool cut its own text, when it is a `tool_result`
    /// that carries its text.
    pub fn with_result_cuts(mut self, offsets: Vec<usize>) -> Self {
        if let Event::ToolResult {
            result: Some(_),
            cuts,
            ..
        } = &mut self
        {
            *cuts = offsets;
        }
        self
    }

    /// A `finding_produced` event. With `full`, it carries the summary and evidence.
    pub fn finding_produced(finding: &crate::Finding, full: bool) -> Self {
        Event::FindingProduced {
            finding: finding.id.clone(),
            file: finding.file.clone(),
            line: finding.line,
            end_line: finding.end_line,
            severity: finding.severity,
            confidence: finding.confidence,
            title: finding.title.clone(),
            summary: full.then(|| finding.summary.clone()),
            evidence: if full { finding.evidence.clone() } else { None },
        }
    }

    /// A `finding_dropped` event. With `full`, it carries the finding title.
    pub fn finding_dropped(
        filter: impl Into<String>,
        finding: &crate::Finding,
        full: bool,
    ) -> Self {
        Event::FindingDropped {
            filter: filter.into(),
            finding: finding.id.clone(),
            file: finding.file.clone(),
            line: finding.line,
            severity: finding.severity,
            title: full.then(|| finding.title.clone()),
        }
    }

    pub fn run_finished(
        status: RunStatus,
        error: Option<String>,
        usage: &crate::Usage,
        findings_kept: u64,
        findings_dropped: BTreeMap<String, u64>,
    ) -> Self {
        Event::RunFinished {
            status,
            error,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            cost: usage.cost,
            findings_kept,
            findings_dropped,
            text_fields_cut: 0,
            text_bytes_cut: 0,
        }
    }

    /// The event's name, as the `event` key spells it.
    pub fn name(&self) -> &'static str {
        match self {
            Event::RunStarted { .. } => "run_started",
            Event::PluginLoaded { .. } => "plugin_loaded",
            Event::SkillLoaded { .. } => "skill_loaded",
            Event::RequestSent { .. } => "request_sent",
            Event::ResponseReceived { .. } => "response_received",
            Event::ToolCalled { .. } => "tool_called",
            Event::ToolResult { .. } => "tool_result",
            Event::FindingProduced { .. } => "finding_produced",
            Event::FindingDropped { .. } => "finding_dropped",
            Event::RunFinished { .. } => "run_finished",
        }
    }

    /// Calls `f` on every string in the event, with a name for the field. The kernel removes
    /// secrets and applies the bound through this one function, so every match below names each
    /// field: a new string field does not compile until it is listed here.
    pub fn for_each_text(&mut self, f: &mut dyn FnMut(&str, &mut String)) {
        fn opt(name: &str, value: &mut Option<String>, f: &mut dyn FnMut(&str, &mut String)) {
            if let Some(value) = value {
                f(name, value);
            }
        }
        match self {
            Event::RunStarted {
                base_sha,
                head_sha,
                config_source: _,
                grants,
            } => {
                opt("base_sha", base_sha, f);
                opt("head_sha", head_sha, f);
                for (i, grant) in grants.iter_mut().enumerate() {
                    f(&format!("grants.{i}"), grant);
                }
            }
            Event::PluginLoaded {
                point: _,
                plugin,
                api: _,
                effects: _,
                form: _,
                source: _,
                sha,
            } => {
                f("plugin", plugin);
                opt("sha", sha, f);
            }
            Event::SkillLoaded {
                profile,
                skill,
                source: _,
                sha,
                bytes: _,
            } => {
                f("profile", profile);
                f("skill", skill);
                opt("sha", sha, f);
            }
            Event::RequestSent {
                request: _,
                provider,
                model,
                wire_format,
                turn: _,
            } => {
                f("provider", provider);
                opt("model", model, f);
                opt("wire_format", wire_format, f);
            }
            Event::ResponseReceived {
                request: _,
                model,
                attempt: _,
                moved_to,
                input_tokens: _,
                output_tokens: _,
                cached_input_tokens: _,
                cache_creation_input_tokens: _,
                reasoning_tokens: _,
                cost: _,
                duration_ms: _,
                error,
            } => {
                opt("model", model, f);
                opt("moved_to", moved_to, f);
                if let Some(EventError {
                    class,
                    message,
                    status: _,
                    provider_code,
                    request_id,
                    retry_after_ms: _,
                    attempt: _,
                }) = error
                {
                    f("error.class", class);
                    f("error.message", message);
                    opt("error.provider_code", provider_code, f);
                    opt("error.request_id", request_id, f);
                }
            }
            Event::ToolCalled {
                call,
                tool,
                arguments,
            } => {
                f("call", call);
                f("tool", tool);
                opt("arguments", arguments, f);
            }
            Event::ToolResult {
                call,
                status: _,
                refused_by,
                duration_ms: _,
                bytes: _,
                bytes_cut: _,
                result,
                cuts: _,
            } => {
                f("call", call);
                opt("refused_by", refused_by, f);
                opt("result", result, f);
            }
            Event::FindingProduced {
                finding,
                file,
                line: _,
                end_line: _,
                severity: _,
                confidence: _,
                title,
                summary,
                evidence,
            } => {
                f("finding", finding);
                f("file", file);
                f("title", title);
                opt("summary", summary, f);
                for (i, item) in evidence.iter_mut().flatten().enumerate() {
                    f(&format!("evidence.{i}"), item);
                }
            }
            Event::FindingDropped {
                filter,
                finding,
                file,
                line: _,
                severity: _,
                title,
            } => {
                f("filter", filter);
                f("finding", finding);
                f("file", file);
                opt("title", title, f);
            }
            Event::RunFinished {
                status: _,
                error,
                input_tokens: _,
                output_tokens: _,
                cached_input_tokens: _,
                cache_creation_input_tokens: _,
                reasoning_tokens: _,
                cost: _,
                findings_kept: _,
                findings_dropped,
                text_fields_cut: _,
                text_bytes_cut: _,
            } => {
                opt("error", error, f);
                // Filter ids are map keys. They come from manifests, never from the model, so
                // they are checked for secrets here and kept whole.
                let keys: Vec<String> = findings_dropped.keys().cloned().collect();
                for key in keys {
                    let mut new_key = key.clone();
                    f("findings_dropped", &mut new_key);
                    if new_key != key {
                        let count = findings_dropped.remove(&key).unwrap_or(0);
                        *findings_dropped.entry(new_key).or_insert(0) += count;
                    }
                }
            }
        }
    }

    /// The event as a `summary` observer sees it: the same event without its `full`-only text.
    pub fn to_summary(&self) -> Event {
        let mut event = self.clone();
        match &mut event {
            Event::ToolCalled { arguments, .. } => *arguments = None,
            Event::ToolResult { result, cuts, .. } => {
                *result = None;
                cuts.clear();
            }
            Event::FindingProduced {
                summary, evidence, ..
            } => {
                *summary = None;
                *evidence = None;
            }
            Event::FindingDropped { title, .. } => *title = None,
            _ => {}
        }
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Finding, Usage};

    const PLANT: &str = "PLANTED";

    /// One event of each kind, with the planted text in every string field.
    fn every_event() -> Vec<Event> {
        let p = || PLANT.to_string();
        let mut finding = Finding::new(p(), p(), Severity::High, p(), p());
        finding.evidence = Some(vec![p(), p()]);
        let tool_result =
            Event::tool_result(p(), ToolStatus::Refused, 1, 2, 0, Some(p()), Some(p()));
        let mut started = Event::run_started(vec![p()]);
        if let Event::RunStarted {
            base_sha, head_sha, ..
        } = &mut started
        {
            *base_sha = Some(p());
            *head_sha = Some(p());
        }
        let mut loaded =
            Event::plugin_loaded(Point::Sink, p(), 1, vec![], Form::BuiltIn, Source::Repo);
        if let Event::PluginLoaded { sha, .. } = &mut loaded {
            *sha = Some(p());
        }
        let mut sent = Event::request_sent(1, p(), 1);
        if let Event::RequestSent {
            model, wire_format, ..
        } = &mut sent
        {
            *model = Some(p());
            *wire_format = Some(p());
        }
        vec![
            started,
            loaded,
            Event::skill_loaded(p(), p(), Source::Repo, Some(p()), 3),
            sent,
            Event::response_received_for(
                1,
                Some(p()),
                Some(2),
                Some(p()),
                None,
                4,
                Some(
                    EventError::new(p(), p())
                        .with_status(429)
                        .with_provider_code(p())
                        .with_request_id(p())
                        .with_retry_after_ms(1000)
                        .with_attempt(2),
                ),
            ),
            Event::tool_called(p(), p(), Some(p())),
            tool_result,
            Event::finding_produced(&finding, true),
            Event::finding_dropped(p(), &finding, true),
            Event::run_finished(
                RunStatus::Failed,
                Some(p()),
                &Usage::default(),
                0,
                BTreeMap::from([(p(), 1)]),
            ),
        ]
    }

    #[test]
    fn the_ten_events_have_their_names() {
        let names: Vec<&str> = every_event().iter().map(Event::name).collect();
        assert_eq!(
            names,
            [
                "run_started",
                "plugin_loaded",
                "skill_loaded",
                "request_sent",
                "response_received",
                "tool_called",
                "tool_result",
                "finding_produced",
                "finding_dropped",
                "run_finished"
            ]
        );
    }

    #[test]
    fn for_each_text_reaches_every_string_of_every_event() {
        for mut event in every_event() {
            let before = serde_json::to_string(&event).unwrap();
            assert!(before.contains(PLANT), "{before}");
            event.for_each_text(&mut |_, text| *text = text.replace(PLANT, "x"));
            let after = serde_json::to_string(&event).unwrap();
            assert!(!after.contains(PLANT), "a string field was missed: {after}");
        }
    }

    #[test]
    fn an_event_serializes_its_envelope_then_its_fields() {
        let event = RunEvent::new(
            "run-1",
            7,
            "2026-12-13T00:00:00.000Z",
            Event::plugin_loaded(
                Point::FindingFilter,
                "schema",
                1,
                vec![Effect::SandboxedExec],
                Form::BuiltIn,
                Source::BuiltIn,
            ),
        );
        assert_eq!(
            serde_json::to_string(&event).unwrap(),
            r#"{"schema_version":1,"run_id":"run-1","seq":7,"time":"2026-12-13T00:00:00.000Z","event":"plugin_loaded","point":"finding-filter","plugin":"schema","api":1,"effects":["sandboxed-exec"],"form":"built-in","source":"built-in"}"#
        );
    }

    #[test]
    fn finding_produced_carries_summary_and_never_body() {
        let finding = Finding::new("F1", "a.rs", Severity::Low, "T", "S.");
        let full = serde_json::to_value(Event::finding_produced(&finding, true)).unwrap();
        assert_eq!(full["summary"], "S.");
        assert!(full.get("body").is_none());
        let summary = serde_json::to_value(Event::finding_produced(&finding, false)).unwrap();
        assert!(summary.get("summary").is_none());
    }

    #[test]
    fn cached_and_reasoning_tokens_stay_absent_when_unreported() {
        let usage = Usage::new(Some(10), Some(2), None);
        let response =
            serde_json::to_value(Event::response_received(1, Some(&usage), 5, None)).unwrap();
        for key in [
            "cached_input_tokens",
            "cache_creation_input_tokens",
            "reasoning_tokens",
        ] {
            assert!(response.get(key).is_none(), "{key} in {response}");
        }
        let usage = usage
            .with_cached_input_tokens(Some(400))
            .with_cache_creation_input_tokens(Some(80))
            .with_reasoning_tokens(Some(12));
        let response =
            serde_json::to_value(Event::response_received(1, Some(&usage), 5, None)).unwrap();
        assert_eq!(response["cached_input_tokens"], 400);
        assert_eq!(response["cache_creation_input_tokens"], 80);
        assert_eq!(response["reasoning_tokens"], 12);
        let finished = serde_json::to_value(Event::run_finished(
            RunStatus::Ok,
            None,
            &usage,
            0,
            BTreeMap::new(),
        ))
        .unwrap();
        assert_eq!(finished["cached_input_tokens"], 400);
        assert_eq!(finished["cache_creation_input_tokens"], 80);
        assert_eq!(finished["reasoning_tokens"], 12);
    }

    #[test]
    fn finding_dropped_carries_identity_and_title_only_at_full() {
        let finding = Finding::new("F1", "a.rs", Severity::Low, "T", "S.");
        let full = serde_json::to_value(Event::finding_dropped("in-diff", &finding, true)).unwrap();
        assert_eq!(full["event"], "finding_dropped");
        assert_eq!(full["filter"], "in-diff");
        assert_eq!(full["finding"], "F1");
        assert_eq!(full["file"], "a.rs");
        assert_eq!(full["severity"], "low");
        assert_eq!(full["title"], "T");
        let summary =
            serde_json::to_value(Event::finding_dropped("in-diff", &finding, false)).unwrap();
        assert_eq!(summary["filter"], "in-diff");
        assert!(summary.get("title").is_none(), "{summary}");
    }

    #[test]
    fn to_summary_drops_only_the_full_text() {
        for event in every_event() {
            let summary = serde_json::to_value(event.to_summary()).unwrap();
            for key in ["arguments", "result", "summary", "evidence"] {
                assert!(summary.get(key).is_none(), "{key} in {summary}");
            }
            assert_eq!(summary["event"], event.name());
        }
        let called = serde_json::to_value(Event::tool_called("c1", "read", None)).unwrap();
        assert_eq!(called["tool"], "read");
    }

    #[test]
    fn a_summary_event_keeps_only_the_cuts_of_the_fields_it_keeps() {
        let mut event = RunEvent::new(
            "run-1",
            3,
            "2026-12-13T00:00:00.000Z",
            Event::tool_called("c1", "read", Some("{}".to_string())),
        );
        event.text_cut.insert("tool".to_string(), 5);
        event.text_cut.insert("arguments".to_string(), 9);
        let summary = event.to_summary();
        assert_eq!(
            summary.text_cut,
            BTreeMap::from([("tool".to_string(), 5)]),
            "{summary:?}"
        );
        let json = serde_json::to_value(&summary).unwrap();
        assert!(json.get("arguments").is_none(), "{json}");
        assert_eq!(json["seq"], 3);
        assert_eq!(
            event.text_cut.len(),
            2,
            "to_summary must not change the event"
        );
    }

    /// The cuts are offsets in the result text, so they go where it goes and are never written.
    #[test]
    fn the_cuts_of_a_tool_result_are_kept_only_beside_its_text() {
        let result = |event: &Event| match event {
            Event::ToolResult { result, cuts, .. } => (result.clone(), cuts.clone()),
            other => panic!("{other:?}"),
        };
        let event = |text: Option<&str>| {
            let text = text.map(str::to_string);
            Event::tool_result("c1", ToolStatus::Ok, 1, 7, 0, None, text).with_result_cuts(vec![4])
        };
        let full = event(Some("cut ..."));
        assert_eq!(result(&full), (Some("cut ...".to_string()), vec![4]));
        assert!(serde_json::to_value(&full).unwrap().get("cuts").is_none());
        assert_eq!(result(&full.to_summary()), (None, vec![]));
        assert_eq!(result(&event(None)), (None, vec![]));
    }
}
