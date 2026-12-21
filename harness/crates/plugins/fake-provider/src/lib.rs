//! A `Provider` that returns scripted answers in order, and the observers that tests register.
//! Built for tests only: the binary links this crate only under its `test-provider` feature.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use plugin_api::{
    API_VERSION, BoxFuture, FailureDetail, Level, Manifest, Observer, Plugin, PluginError,
    Provider, ProviderCtx, Request, Response, RunEvent, SendError, Skill, Source, ToolCall,
    ToolStatus, Usage,
};
use serde::{Deserialize, Serialize};

pub const ID: &str = "fake";

struct ScriptedAnswer {
    outcome: Result<Response, SendError>,
    expect_repair: Option<bool>,
    delay: Option<Duration>,
}

/// Returns each scripted answer once, in order. Supports both a global queue and optional
/// per-model queues (keyed by `CatalogRow::model`). A request after the last answer fails as a
/// request error, so a test never gets an answer it did not script.
pub struct FakeProvider {
    manifest: Manifest,
    answers: Mutex<VecDeque<ScriptedAnswer>>,
    by_model: Mutex<BTreeMap<String, VecDeque<ScriptedAnswer>>>,
    request_log: Option<Mutex<BufWriter<File>>>,
}

impl FakeProvider {
    /// A provider that answers each request with the next text.
    pub fn new(answers: impl IntoIterator<Item = Result<String, PluginError>>) -> Self {
        Self::with_responses(
            answers
                .into_iter()
                .map(|answer| answer.map(Response::new).map_err(SendError::from)),
        )
    }

    pub fn with_responses(
        responses: impl IntoIterator<Item = Result<Response, SendError>>,
    ) -> Self {
        FakeProvider {
            manifest: Manifest::new(ID, API_VERSION, []),
            answers: Mutex::new(
                responses
                    .into_iter()
                    .map(|outcome| ScriptedAnswer {
                        outcome,
                        expect_repair: None,
                        delay: None,
                    })
                    .collect(),
            ),
            by_model: Mutex::new(BTreeMap::new()),
            request_log: None,
        }
    }

    /// Records every incoming [`Request`] as one JSON line in `path`.
    pub fn with_request_log(mut self, path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("cannot create the request log {}: {e}", path.display()))?;
        self.request_log = Some(Mutex::new(BufWriter::new(file)));
        Ok(self)
    }
}

#[derive(Serialize)]
struct RecordedRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_prompt: Option<&'a str>,
    prompt: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    notice: Option<&'a str>,
    skills: Vec<RecordedSkill<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_results: Vec<RecordedToolResult<'a>>,
}

#[derive(Serialize)]
struct RecordedToolResult<'a> {
    call: &'a str,
    status: ToolStatus,
    output: &'a str,
}

#[derive(Serialize)]
struct RecordedSkill<'a> {
    profile: &'a str,
    name: &'a str,
    source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha: Option<&'a str>,
    text: &'a str,
}

impl Plugin for FakeProvider {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for FakeProvider {
    fn send<'a>(
        &'a self,
        ctx: &'a ProviderCtx,
        req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        if let Some(log) = &self.request_log {
            let record = RecordedRequest {
                model: ctx.model.as_ref().map(|m| m.model.as_str()),
                system_prompt: req.system_prompt.as_deref(),
                prompt: &req.prompt,
                notice: req.notice.as_deref(),
                skills: req
                    .skills
                    .iter()
                    .map(|s| RecordedSkill {
                        profile: &s.profile,
                        name: &s.name,
                        source: s.source,
                        sha: s.sha.as_deref(),
                        text: &s.text,
                    })
                    .collect(),
                tool_results: req
                    .tool_results
                    .iter()
                    .map(|r| RecordedToolResult {
                        call: &r.call,
                        status: r.status,
                        output: &r.output,
                    })
                    .collect(),
            };
            if let Ok(line) = serde_json::to_string(&record) {
                let mut out = log.lock().unwrap_or_else(|p| p.into_inner());
                let _ = writeln!(out, "{line}").and_then(|()| out.flush());
            }
        }
        let next = ctx
            .model
            .as_ref()
            .and_then(|row| {
                let mut map = self
                    .by_model
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                map.get_mut(&row.model).and_then(VecDeque::pop_front)
            })
            .or_else(|| {
                self.answers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pop_front()
            });
        let has_repair = req.repair.is_some();
        Box::pin(async move {
            let Some(answer) = next else {
                return Err(PluginError::Request(
                    "the fake provider has no scripted answer left".to_string(),
                )
                .into());
            };
            if let Some(expected) = answer.expect_repair
                && expected != has_repair
            {
                return Err(PluginError::Request(format!(
                    "the fake script expected repair={expected}, got repair={has_repair}"
                ))
                .into());
            }
            if let Some(delay) = answer.delay {
                std::thread::sleep(delay);
            }
            answer.outcome
        })
    }
}

/// A scripted review: the skills the pass loads, global turns, and optional per-model turns.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
    #[serde(default)]
    skills: Vec<ScriptSkill>,
    #[serde(default)]
    turns: Vec<ScriptTurn>,
    #[serde(default)]
    models: BTreeMap<String, Vec<ScriptTurn>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptSkill {
    profile: String,
    name: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptTurn {
    #[serde(default)]
    text: String,
    #[serde(default)]
    tool_calls: Vec<ScriptCall>,
    usage: Option<ScriptUsage>,
    error: Option<ScriptError>,
    #[serde(default)]
    expect_repair: Option<bool>,
    /// Milliseconds the provider blocks before it answers, so a test can pass the run deadline
    /// while a request is in flight.
    #[serde(default)]
    delay_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptCall {
    id: String,
    tool: String,
    arguments: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cost: Option<f64>,
    #[serde(default)]
    cached_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptError {
    class: String,
    message: String,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    provider_code: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    retry_after_ms: Option<u64>,
    #[serde(default)]
    should_retry: Option<bool>,
}

fn build_turns(raw: Vec<ScriptTurn>) -> Result<VecDeque<ScriptedAnswer>, String> {
    let mut turns = VecDeque::with_capacity(raw.len());
    for turn in raw {
        let usage = turn.usage.map(|u| {
            Usage::new(u.input_tokens, u.output_tokens, u.cost)
                .with_cached_input_tokens(u.cached_input_tokens)
                .with_cache_creation_input_tokens(u.cache_creation_input_tokens)
                .with_reasoning_tokens(u.reasoning_tokens)
        });
        let outcome = match turn.error {
            Some(error) => {
                let mut failure = SendError::new(plugin_error(&error.class, error.message)?);
                if let Some(usage) = usage {
                    failure = failure.with_usage(usage);
                }
                let mut detail = FailureDetail::new();
                if let Some(status) = error.status {
                    detail = detail.with_status(status);
                }
                if let Some(code) = error.provider_code {
                    detail = detail.with_provider_code(code);
                }
                if let Some(id) = error.request_id {
                    detail = detail.with_request_id(id);
                }
                if let Some(ms) = error.retry_after_ms {
                    detail = detail.with_retry_after(Duration::from_millis(ms));
                }
                if let Some(should_retry) = error.should_retry {
                    detail = detail.with_should_retry(should_retry);
                }
                if !detail.is_empty() {
                    failure = failure.with_detail(detail);
                }
                Err(failure)
            }
            None => {
                let calls = turn
                    .tool_calls
                    .into_iter()
                    .map(|c| ToolCall::new(c.id, c.tool, c.arguments))
                    .collect();
                let mut response = Response::new(turn.text).with_tool_calls(calls);
                if let Some(usage) = usage {
                    response = response.with_usage(usage);
                }
                Ok(response)
            }
        };
        turns.push_back(ScriptedAnswer {
            outcome,
            expect_repair: turn.expect_repair,
            delay: turn.delay_ms.map(Duration::from_millis),
        });
    }
    Ok(turns)
}

/// Reads a script: the skills for the request, and the provider that plays its turns.
///
/// A turn with `error` fails with that class and message, and with its usage and failure detail
/// when present. Any other turn answers with its text, its tool calls and its usage. A turn with
/// `delay_ms` blocks for that long before it answers or fails.
pub fn from_script(text: &str) -> Result<(Vec<Skill>, FakeProvider), String> {
    let script: Script =
        serde_json::from_str(text).map_err(|e| format!("the fake script is invalid: {e}"))?;
    let skills = script
        .skills
        .into_iter()
        .map(|s| Skill::new(s.profile, s.name, Source::BuiltIn, s.text))
        .collect();
    let answers = build_turns(script.turns)?;
    let mut by_model = BTreeMap::new();
    for (model, model_turns) in script.models {
        by_model.insert(model, build_turns(model_turns)?);
    }
    Ok((
        skills,
        FakeProvider {
            manifest: Manifest::new(ID, API_VERSION, []),
            answers: Mutex::new(answers),
            by_model: Mutex::new(by_model),
            request_log: None,
        },
    ))
}

fn plugin_error(class: &str, message: String) -> Result<PluginError, String> {
    Ok(match class {
        "transient" => PluginError::Transient(message),
        "quota" => PluginError::Quota(message),
        "auth" => PluginError::Auth(message),
        "request" => PluginError::Request(message),
        "bad-result" => PluginError::BadResult(message),
        "config" => PluginError::Config(message),
        other => {
            return Err(format!(
                "the fake script names an unknown error class `{other}`"
            ));
        }
    })
}

/// A test observer at `full` that writes each event it receives as one JSON line.
pub struct EventRecorder {
    manifest: Manifest,
    out: Mutex<BufWriter<File>>,
}

impl EventRecorder {
    /// Creates the event file. A path that already exists, in any form, is refused, so the
    /// recorder never replaces a file.
    pub fn create(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("cannot create the event file {}: {e}", path.display()))?;
        Ok(EventRecorder {
            manifest: Manifest::new("fake-event-recorder", API_VERSION, []),
            out: Mutex::new(BufWriter::new(file)),
        })
    }
}

impl Plugin for EventRecorder {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Observer for EventRecorder {
    fn level(&self) -> Level {
        Level::Full
    }

    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
        let line = serde_json::to_string(event)
            .map_err(|e| PluginError::BadResult(format!("cannot encode the event: {e}")))?;
        let mut out = self.out.lock().unwrap_or_else(|p| p.into_inner());
        writeln!(out, "{line}")
            .and_then(|()| out.flush())
            .map_err(|e| PluginError::Transient(format!("cannot write the event file: {e}")))
    }
}

/// How a [`FailingObserver`] fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Panic,
    Error,
}

/// A test observer that fails on its first event, by panic or by error. Its message quotes the
/// text it was given, as a careless plugin might quote a secret.
pub struct FailingObserver {
    manifest: Manifest,
    failure: Failure,
    quoted: String,
}

impl FailingObserver {
    pub fn new(failure: Failure, quoted: impl Into<String>) -> Self {
        FailingObserver {
            manifest: Manifest::new("fake-failing-observer", API_VERSION, []),
            failure,
            quoted: quoted.into(),
        }
    }
}

impl Plugin for FailingObserver {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Observer for FailingObserver {
    fn level(&self) -> Level {
        Level::Full
    }

    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
        let message = format!(
            "the test observer broke on `{}` while it held {}",
            event.name(),
            self.quoted
        );
        match self.failure {
            Failure::Panic => panic!("{message}"),
            Failure::Error => Err(PluginError::Transient(message)),
        }
    }
}
