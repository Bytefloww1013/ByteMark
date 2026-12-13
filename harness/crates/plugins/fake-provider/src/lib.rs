//! A `Provider` that returns scripted answers in order. Built for tests only: the binary links it
//! only under its `test-provider` feature.

use std::collections::VecDeque;
use std::sync::Mutex;

use plugin_api::{
    API_VERSION, BoxFuture, Manifest, Plugin, PluginError, Provider, ProviderCtx, Request, Response,
};

pub const ID: &str = "fake";

/// Returns each scripted answer once, in order. A request after the last one fails as a request
/// error, so a test never gets an answer it did not script.
pub struct FakeProvider {
    manifest: Manifest,
    answers: Mutex<VecDeque<Result<String, PluginError>>>,
}

impl FakeProvider {
    pub fn new(answers: impl IntoIterator<Item = Result<String, PluginError>>) -> Self {
        FakeProvider {
            manifest: Manifest::new(ID, API_VERSION, []),
            answers: Mutex::new(answers.into_iter().collect()),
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
    ) -> BoxFuture<'a, Result<Response, PluginError>> {
        let next = self
            .answers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        Box::pin(async move {
            match next {
                Some(answer) => answer.map(Response::new),
                None => Err(PluginError::Request(
                    "the fake provider has no scripted answer left".to_string(),
                )),
            }
        })
    }
}
