//! The plugin host and the run lifecycle.
//!
//! The host checks every manifest at load. A run sends the request through the loop in
//! `review-core`, checks every finding against the `Finding` contract, passes the answer through
//! each filter, checks the findings again after each one and, only when a result survives, hands
//! the review to each sink.

pub mod config;

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use config::{Config, PluginKind};
use plugin_api::{
    API_VERSION, Answer, Effect, FilterCtx, FindingFilter, Form, Manifest, PluginError, Provider,
    ProviderCtx, Request, Review, ReviewResult, Sink, SinkCtx,
};

/// A plugin as the binary's registry hands it to the kernel.
pub enum PluginSlot {
    Provider(Box<dyn Provider>),
    FindingFilter(Box<dyn FindingFilter>),
    Sink(Box<dyn Sink>),
}

impl PluginSlot {
    fn manifest(&self) -> &Manifest {
        match self {
            PluginSlot::Provider(p) => p.manifest(),
            PluginSlot::FindingFilter(f) => f.manifest(),
            PluginSlot::Sink(s) => s.manifest(),
        }
    }

    /// The `plugins` block that turns this plugin on and off, or `None` for a provider, which the
    /// run picks by id. The match is exhaustive, so a new slot cannot skip the config or the
    /// FF-0003-7 matrix.
    pub fn config_kind(&self) -> Option<PluginKind> {
        match self {
            PluginSlot::Provider(_) => None,
            PluginSlot::FindingFilter(_) => Some(PluginKind::Filters),
            PluginSlot::Sink(_) => Some(PluginKind::Sinks),
        }
    }
}

/// One registry entry: a plugin and its form.
pub struct Registered {
    pub form: Form,
    pub plugin: PluginSlot,
}

impl Registered {
    pub fn new(form: Form, plugin: PluginSlot) -> Self {
        Registered { form, plugin }
    }

    /// The plugin's id, from its manifest.
    pub fn id(&self) -> &str {
        &self.plugin.manifest().id
    }

    pub fn config_kind(&self) -> Option<PluginKind> {
        self.plugin.config_kind()
    }
}

/// The registry entries that the config leaves on: every provider, and each other plugin whose
/// kind's sets make it active. With `plugins.filters.order` set, the filters come in that order,
/// which is the order they run in; the loader has checked that it names each active filter once.
/// The host keeps each slot kind in its own list, so only the order among filters matters.
pub fn active(registry: Vec<Registered>, config: &Config) -> Vec<Registered> {
    let mut entries: Vec<Registered> = registry
        .into_iter()
        .filter(|entry| {
            entry
                .config_kind()
                .is_none_or(|kind| config.is_active(kind, entry.id()))
        })
        .collect();
    if let Some(order) = &config.filter_order {
        // A stable sort: other plugins keep their registry order.
        entries.sort_by_key(|entry| match entry.config_kind() {
            Some(PluginKind::Filters) => {
                order.value.iter().position(|id| id.as_str() == entry.id())
            }
            _ => None,
        });
    }
    entries
}

/// Why the host refused a plugin.
#[derive(Debug, PartialEq, Eq)]
pub enum LoadError {
    ApiMismatch {
        plugin: String,
        declared: u32,
        supported: u32,
    },
    ForbiddenEffect {
        plugin: String,
        effect: Effect,
    },
    DuplicateId {
        plugin: String,
    },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::ApiMismatch {
                plugin,
                declared,
                supported,
            } => write!(
                f,
                "plugin `{plugin}` declares plugin API {declared}, but this harness supports plugin API {supported}"
            ),
            LoadError::ForbiddenEffect {
                plugin,
                effect: Effect::SandboxedExec,
            } => write!(
                f,
                "plugin `{plugin}` declares the effect `sandboxed-exec`, which only the built-in `shell` plugin may declare, and only after the sandbox starts"
            ),
            LoadError::ForbiddenEffect { plugin, effect } => write!(
                f,
                "plugin `{plugin}` declares the effect `{effect}`, which the harness refuses"
            ),
            LoadError::DuplicateId { plugin } => {
                write!(f, "two plugins share the id `{plugin}`")
            }
        }
    }
}

impl std::error::Error for LoadError {}

/// Checks one manifest against the plugin API version and the allowed effects.
///
/// `sandboxed-exec` is accepted only from the built-in `shell` plugin once the sandbox passes its
/// probe. No sandbox service exists yet, so every declaration of it fails to load.
pub fn check_manifest(manifest: &Manifest, _form: Form) -> Result<(), LoadError> {
    if manifest.api != API_VERSION {
        return Err(LoadError::ApiMismatch {
            plugin: manifest.id.clone(),
            declared: manifest.api,
            supported: API_VERSION,
        });
    }
    if let Some(&effect) = manifest.effects.first() {
        // No v1 grant allows write, exec or net, and sandboxed-exec waits for the sandbox service.
        return Err(LoadError::ForbiddenEffect {
            plugin: manifest.id.clone(),
            effect,
        });
    }
    Ok(())
}

/// The loaded plugins.
pub struct Host {
    providers: Vec<Box<dyn Provider>>,
    filters: Vec<Box<dyn FindingFilter>>,
    sinks: Vec<Box<dyn Sink>>,
}

impl Host {
    /// Checks every manifest and loads the plugins. One refused plugin refuses the whole load.
    pub fn load(registry: Vec<Registered>) -> Result<Host, LoadError> {
        let mut ids = HashSet::new();
        for entry in &registry {
            let manifest = entry.plugin.manifest();
            check_manifest(manifest, entry.form)?;
            if !ids.insert(manifest.id.clone()) {
                return Err(LoadError::DuplicateId {
                    plugin: manifest.id.clone(),
                });
            }
        }
        let mut host = Host {
            providers: Vec::new(),
            filters: Vec::new(),
            sinks: Vec::new(),
        };
        for entry in registry {
            match entry.plugin {
                PluginSlot::Provider(p) => host.providers.push(p),
                PluginSlot::FindingFilter(f) => host.filters.push(f),
                PluginSlot::Sink(s) => host.sinks.push(s),
            }
        }
        Ok(host)
    }

    /// Runs one review on the provider with id `provider` and writes it through every sink.
    ///
    /// On any failure the run stops before the sinks, so a failed run writes no result.
    pub fn review(
        &self,
        provider: &str,
        request: &Request,
        out_dir: &Path,
    ) -> Result<ReviewResult, RunError> {
        let provider = self
            .providers
            .iter()
            .find(|p| p.manifest().id == provider)
            .ok_or_else(|| RunError::UnknownProvider(provider.to_string()))?;

        let text = block_on(review_core::run(
            provider.as_ref(),
            &ProviderCtx::new(),
            request,
        ))
        .map_err(|error| RunError::Plugin {
            plugin: provider.manifest().id.clone(),
            error,
        })?;

        let result = plugin_api::result_block(&text)
            .and_then(|block| serde_json::from_str::<ReviewResult>(&block).ok());
        if let Some(result) = &result {
            check_findings(result)?;
        }

        let mut answer = Answer::new(text, result);
        for filter in &self.filters {
            answer = block_on(filter.filter(&FilterCtx::new(), answer)).map_err(|error| {
                RunError::Plugin {
                    plugin: filter.manifest().id.clone(),
                    error,
                }
            })?;
            // A filter may change the findings, so the contract holds again before the next
            // filter or any sink sees them.
            if let Some(result) = &answer.result {
                check_findings(result)?;
            }
        }

        let result = answer.result.ok_or(RunError::NoResult)?;
        let review = Review::new(strip_result_block(&answer.text), result);
        let ctx = SinkCtx::new(out_dir);
        for sink in &self.sinks {
            block_on(sink.write(&ctx, &review)).map_err(|error| RunError::Plugin {
                plugin: sink.manifest().id.clone(),
                error,
            })?;
        }
        Ok(review.result)
    }
}

/// Why a run failed.
#[derive(Debug, PartialEq)]
pub enum RunError {
    UnknownProvider(String),
    Plugin { plugin: String, error: PluginError },
    Contract(String),
    NoResult,
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::UnknownProvider(id) => write!(f, "no provider has the id `{id}`"),
            RunError::Plugin { plugin, error } => write!(f, "plugin `{plugin}`: {error}"),
            RunError::Contract(reason) => {
                write!(f, "a finding breaks the Finding contract: {reason}")
            }
            RunError::NoResult => f.write_str("the final answer holds no parsed result block"),
        }
    }
}

impl std::error::Error for RunError {}

/// Checks every finding against the `Finding` contract: a unique id, a `file` path from the repo
/// root, `line` of 1 or more, and an `end_line` of `line` or more, which needs a `line`.
pub fn check_findings(result: &ReviewResult) -> Result<(), RunError> {
    let mut ids = HashSet::new();
    for finding in result.findings() {
        let id = &finding.id;
        if !ids.insert(id.as_str()) {
            return Err(RunError::Contract(format!(
                "finding id `{id}` appears twice"
            )));
        }
        if let Some(problem) = repo_path_problem(&finding.file) {
            return Err(RunError::Contract(format!(
                "finding `{id}` has file {:?}, {problem}; give a path from the repo root",
                finding.file
            )));
        }
        match (finding.line, finding.end_line) {
            (Some(0), _) => {
                return Err(RunError::Contract(format!(
                    "finding `{id}` has line 0; lines start at 1"
                )));
            }
            (None, Some(end)) => {
                return Err(RunError::Contract(format!(
                    "finding `{id}` has end_line {end} but no line"
                )));
            }
            (Some(line), Some(end)) if end < line => {
                return Err(RunError::Contract(format!(
                    "finding `{id}` has end_line {end}, lower than its line {line}"
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Why `file` is not a path from the repo root, or `None` when it is. The check reads the string
/// alone, so the answer does not depend on the host's path rules.
fn repo_path_problem(file: &str) -> Option<&'static str> {
    if file.is_empty() {
        Some("which is empty")
    } else if file.contains('\0') {
        Some("which holds a NUL byte")
    } else if file.starts_with('/') {
        Some("which is absolute")
    } else if file.split('/').any(|segment| segment == "..") {
        Some("which has a `..` segment")
    } else {
        None
    }
}

/// The model's Markdown with every result block cut out and any narration before the first
/// review heading dropped, as the ByteMark Action does for OpenCode.
pub fn strip_result_block(text: &str) -> String {
    let mut in_block = false;
    let mut kept: Vec<&str> = Vec::new();
    let mut first_heading = None;
    for line in text.lines() {
        if plugin_api::is_result_fence_start(line) {
            in_block = true;
            continue;
        }
        if in_block && plugin_api::is_fence_end(line) {
            in_block = false;
            continue;
        }
        if !in_block {
            if first_heading.is_none() && is_review_heading(line) {
                first_heading = Some(kept.len());
            }
            kept.push(line);
        }
    }
    let mut start = first_heading.unwrap_or(0);
    let mut end = kept.len();
    while start < end && kept[start].trim().is_empty() {
        start += 1;
    }
    while end > start && kept[end - 1].trim().is_empty() {
        end -= 1;
    }
    if start >= end {
        return String::new();
    }
    let mut body = kept[start..end].join("\n");
    body.push('\n');
    body
}

fn is_review_heading(line: &str) -> bool {
    const HEADINGS: [&str; 5] = [
        "Summary",
        "Action items",
        "What changed",
        "Blast Radius",
        "Findings",
    ];
    let Some(rest) = line.strip_prefix("## ") else {
        return false;
    };
    HEADINGS.iter().any(|heading| {
        rest.strip_prefix(heading)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', '\t']))
    })
}

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Drives one future to completion on the current thread.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_drops_the_block_and_leading_narration() {
        let text = "Let me look.\n\n## Summary\nFine.\n\n```opencode-review-result\n{}\n```\n\n";
        assert_eq!(strip_result_block(text), "## Summary\nFine.\n");
    }

    #[test]
    fn strip_keeps_text_without_a_review_heading() {
        assert_eq!(
            strip_result_block("\nPlain.\n```opencode-review-result\n{}\n```"),
            "Plain.\n"
        );
        assert_eq!(
            strip_result_block("```opencode-review-result\n{}\n```\n"),
            ""
        );
    }

    #[test]
    fn review_heading_needs_a_separator_after_the_name() {
        assert!(is_review_heading("## Summary"));
        assert!(is_review_heading("## Findings (2)"));
        assert!(!is_review_heading("## Summaryx"));
        assert!(!is_review_heading("### Summary"));
    }
}
