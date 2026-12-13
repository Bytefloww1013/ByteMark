//! A `Provider` that returns scripted answers in order, and the observers that tests register.
//! Built for tests only: the binary links this crate only under its `test-provider` feature.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;

use plugin_api::{
    API_VERSION, BoxFuture, Level, Manifest, Observer, Plugin, PluginError, Provider, ProviderCtx,
    Request, Response, RunEvent, SendError, Skill, Source, ToolCall, Usage,
};
use serde::Deserialize;

pub const ID: &str = "fake";

/// Returns each scripted answer once, in order. A request after the last one fails as a request
/// error, so a test never gets an answer it did not script.
pub struct FakeProvider {
    manifest: Manifest,
    answers: Mutex<VecDeque<Result<Response, SendError>>>,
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
            answers: Mutex::new(responses.into_iter().collect()),
        }
    }
}

impl Plugin for FakeProvider {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for FakeProvider {
    fn send<'a>(
        &'a self,
        _ctx: &'a ProviderCtx,
        _req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        let next = self
            .answers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        Box::pin(async move {
            next.unwrap_or_else(|| {
                Err(PluginError::Request(
                    "the fake provider has no scripted answer left".to_string(),
                )
                .into())
            })
        })
    }
}

/// A scripted review: the skills the pass loads and one entry per provider turn.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
    #[serde(default)]
    skills: Vec<ScriptSkill>,
    turns: Vec<ScriptTurn>,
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptError {
    class: String,
    message: String,
}

/// Reads a script: the skills for the request, and the provider that plays its turns.
///
/// A turn with `error` fails with that class and message, and with its usage when it has one.
/// Any other turn answers with its text, its tool calls and its usage.
pub fn from_script(text: &str) -> Result<(Vec<Skill>, FakeProvider), String> {
    let script: Script =
        serde_json::from_str(text).map_err(|e| format!("the fake script is invalid: {e}"))?;
    let skills = script
        .skills
        .into_iter()
        .map(|s| Skill::new(s.profile, s.name, Source::BuiltIn, s.text))
        .collect();
    let mut turns = Vec::new();
    for turn in script.turns {
        let usage = turn
            .usage
            .map(|u| Usage::new(u.input_tokens, u.output_tokens, u.cost));
        turns.push(match turn.error {
            Some(error) => {
                let mut failure = SendError::new(plugin_error(&error.class, error.message)?);
                if let Some(usage) = usage {
                    failure = failure.with_usage(usage);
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
        });
    }
    Ok((skills, FakeProvider::with_responses(turns)))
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
