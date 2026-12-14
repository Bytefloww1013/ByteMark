//! The plugin host and the run lifecycle.
//!
//! The host checks every manifest at load. A run sends the request through the loop in
//! `review-core`, checks every finding against the `Finding` contract, passes the answer through
//! each filter, checks the findings again after each one and, only when a result survives, hands
//! the review to each sink.
//!
//! Each run publishes the run events on the event bus, from `run_started` to `run_finished`.
//! Observers see each event only after the kernel has removed its secret values and bounded its
//! text, and nothing an observer does changes the run.

mod bus;
pub mod config;
pub mod git;
pub mod github;
pub mod sandbox;
mod secrets;
mod totals;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::future::Future;
use std::io::Write;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Instant;

use config::{Config, PluginKind};
use plugin_api::{
    API_VERSION, Answer, ConfigSource, ContextPack, ContextPackCtx, Effect, Event, EventError,
    FilterCtx, FindingFilter, Form, GitHubPrReader, Manifest, Observer, PluginError, Point,
    Provider, ProviderCtx, RepoFiles, RepoHistory, Request, Response, Review, ReviewResult,
    RunStatus, SandboxExec, SendError, ShellDenial, ShellState, Sink, SinkCtx, Source, Tool,
    ToolCall, ToolCtx, ToolOutcome, ToolOutput,
};

use bus::Bus;
pub use bus::{log_warning, log_warning_to, panic_message};
pub use git::{BoundedGitOutput, CommitId, Git, GitError, Repo};
pub use github::{DEFAULT_GITHUB_API_ORIGIN, GitHubPrHandle, GitHubRepo};
pub use sandbox::{Sandbox, SandboxConfig, SetupError, SetupFailureKind};
pub use secrets::{REDACTED, Secrets, bound_text, clean_text};
use totals::{UsageTotals, attempt_usage};

/// Plugin id of the built-in sandboxed shell tool.
pub const SHELL_TOOL_ID: &str = "shell";

/// A plugin as the binary's registry hands it to the kernel.
pub enum PluginSlot {
    Provider(Box<dyn Provider>),
    Tool(Box<dyn Tool>),
    ContextPack(Box<dyn ContextPack>),
    FindingFilter(Box<dyn FindingFilter>),
    Sink(Box<dyn Sink>),
    Observer(Box<dyn Observer>),
}

impl PluginSlot {
    /// The plugin's manifest, read once. An observer's call is guarded: `None` means it
    /// panicked. A panic in any other plugin's manifest is not caught, as a panic in its work
    /// is not.
    fn manifest(&self) -> Option<Manifest> {
        match self {
            PluginSlot::Provider(p) => Some(p.manifest().clone()),
            PluginSlot::Tool(t) => Some(t.manifest().clone()),
            PluginSlot::ContextPack(c) => Some(c.manifest().clone()),
            PluginSlot::FindingFilter(f) => Some(f.manifest().clone()),
            PluginSlot::Sink(s) => Some(s.manifest().clone()),
            PluginSlot::Observer(o) => {
                panic::catch_unwind(AssertUnwindSafe(|| o.manifest().clone())).ok()
            }
        }
    }

    fn point(&self) -> Point {
        match self {
            PluginSlot::Provider(_) => Point::Provider,
            PluginSlot::Tool(_) => Point::Tool,
            PluginSlot::ContextPack(_) => Point::ContextPack,
            PluginSlot::FindingFilter(_) => Point::FindingFilter,
            PluginSlot::Sink(_) => Point::Sink,
            PluginSlot::Observer(_) => Point::Observer,
        }
    }

    /// The `plugins` block that turns this plugin on and off, or `None` for a provider, which the
    /// run picks by id. The match is exhaustive, so a new slot cannot skip the config or the
    /// FF-0003-7 matrix.
    pub fn config_kind(&self) -> Option<PluginKind> {
        match self {
            PluginSlot::Provider(_) => None,
            PluginSlot::Tool(_) => Some(PluginKind::Tools),
            PluginSlot::ContextPack(_) => Some(PluginKind::ContextPacks),
            PluginSlot::FindingFilter(_) => Some(PluginKind::Filters),
            PluginSlot::Sink(_) => Some(PluginKind::Sinks),
            PluginSlot::Observer(_) => Some(PluginKind::Observers),
        }
    }
}

/// One registry entry: a plugin, its form and its manifest.
pub struct Registered {
    pub form: Form,
    // Replacing a plugin would separate it from its checked manifest.
    plugin: PluginSlot,
    // Read once here, so the config, `active` and the host never call the plugin again.
    manifest: Option<Manifest>,
}

impl Registered {
    /// Reads the plugin's manifest once. An observer whose manifest panics gets `None`, and the
    /// host skips it with a warning at load.
    pub fn new(form: Form, plugin: PluginSlot) -> Self {
        let manifest = plugin.manifest();
        Registered {
            form,
            plugin,
            manifest,
        }
    }

    /// The plugin's id, from its manifest, or `None` for an observer whose manifest panicked.
    pub fn id(&self) -> Option<&str> {
        self.manifest.as_ref().map(|m| m.id.as_str())
    }

    /// The plugin's manifest, read once when this entry was constructed.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.manifest.as_ref()
    }

    pub fn config_kind(&self) -> Option<PluginKind> {
        self.plugin.config_kind()
    }
}

/// The registry entries that the config leaves on: every provider, each other plugin whose
/// kind's sets make it active, and each observer whose manifest panicked, which the host skips
/// with a warning. With `plugins.filters.order` set, the filters come in that order, which is
/// the order they run in; the loader has checked that it names each active filter once. The
/// filters trade places among their own registry slots, so every other plugin keeps its place
/// and `plugin_loaded` still follows the registry.
pub fn active(registry: Vec<Registered>, config: &Config) -> Vec<Registered> {
    let entries: Vec<Registered> = registry
        .into_iter()
        .filter(|entry| {
            entry
                .config_kind()
                .zip(entry.id())
                .is_none_or(|(kind, id)| config.is_active(kind, id))
        })
        .collect();
    let Some(order) = &config.filter_order else {
        return entries;
    };
    let is_filter = |entry: &Registered| entry.config_kind() == Some(PluginKind::Filters);
    let mut filters: Vec<Registered> = Vec::new();
    let mut slots: Vec<Option<Registered>> = entries
        .into_iter()
        .map(|entry| {
            if is_filter(&entry) {
                filters.push(entry);
                None
            } else {
                Some(entry)
            }
        })
        .collect();
    // The loader has checked that the order names every active filter.
    filters.sort_by_key(|entry| {
        order
            .value
            .iter()
            .position(|id| Some(id.as_str()) == entry.id())
    });
    let mut filters = filters.into_iter();
    for slot in &mut slots {
        if slot.is_none() {
            *slot = filters.next();
        }
    }
    slots.into_iter().flatten().collect()
}

/// Why config turns the shell off, or `None` when config leaves it on.
///
/// Each id keeps the first layer that disabled it, and the operator layers merge before repo
/// config, so an operator disable names the operator even when repo config disables `shell` too.
/// Only a disable that repo config alone made names repo config.
pub fn config_shell_denial(config: &Config) -> Option<ShellDenial> {
    if config.is_active(PluginKind::Tools, SHELL_TOOL_ID) {
        return None;
    }
    let source = config
        .sets(PluginKind::Tools)
        .disable
        .iter()
        .find(|(id, _)| id.as_str() == SHELL_TOOL_ID)
        .map(|(_, source)| source);
    Some(match source {
        Some(source) if source.is_repo() => ShellDenial::RepoConfig,
        _ => ShellDenial::Operator,
    })
}

/// Removes the `shell` tool entry from `registry`, if present.
pub fn drop_shell(registry: &mut Vec<Registered>) {
    registry.retain(|entry| {
        !(entry.config_kind() == Some(PluginKind::Tools) && entry.id() == Some(SHELL_TOOL_ID))
    });
}

/// Sets up the shell sandbox when `shell` is active in `registry`.
///
/// - When `shell` is not in `registry` (for example, config disabled it), does nothing and
///   returns `Ok(None)`.
/// - When `sandbox_config` is `None` (no repository checkout was provided), removes `shell` from
///   `registry` cleanly without logging a warning and returns `Ok(None)`.
/// - Otherwise runs [`Sandbox::setup`]. On failure, removes `shell` from `registry`, logs one
///   warning to `log`, and returns `Err(error)` so the review continues without a shell and
///   never falls back to an unsandboxed shell.
pub fn prepare_shell_sandbox(
    registry: &mut Vec<Registered>,
    sandbox_config: Option<SandboxConfig>,
    secrets: &Secrets,
    log: &mut dyn Write,
) -> Result<Option<Arc<Sandbox>>, SetupError> {
    let has_shell = registry.iter().any(|entry| {
        entry.config_kind() == Some(PluginKind::Tools) && entry.id() == Some(SHELL_TOOL_ID)
    });
    if !has_shell {
        return Ok(None);
    }
    let Some(config) = sandbox_config else {
        drop_shell(registry);
        return Ok(None);
    };
    match Sandbox::setup(config) {
        Ok(sandbox) => Ok(Some(Arc::new(sandbox))),
        Err(err) => {
            drop_shell(registry);
            log_warning_to(
                log,
                secrets,
                &format!(
                    "the shell tool is off for this run because sandbox setup failed, and the review goes on without it: {err}"
                ),
            );
            Err(err)
        }
    }
}

/// What `plugin_loaded` reports for one plugin.
struct Loaded {
    point: Point,
    id: String,
    api: u32,
    effects: Vec<Effect>,
    form: Form,
}

/// A loaded plugin and the id from its manifest, read once at load so the host never calls
/// the manifest again.
struct LoadedPlugin<T> {
    id: String,
    plugin: T,
}

/// A loaded observer and the id from its manifest, read once at load so the bus never calls
/// the manifest again.
pub(crate) struct LoadedObserver {
    pub(crate) id: String,
    pub(crate) observer: Box<dyn Observer>,
}

/// A loaded tool and the checked id and form from its manifest.
struct LoadedTool {
    id: String,
    form: Form,
    declares_sandboxed_exec: bool,
    tool: Box<dyn Tool>,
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
    ObserverMustBeBuiltIn {
        plugin: String,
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
            LoadError::ObserverMustBeBuiltIn { plugin } => {
                write!(f, "observer `{plugin}` must be built-in")
            }
            LoadError::DuplicateId { plugin } => {
                write!(f, "two plugins share the id `{plugin}`")
            }
        }
    }
}

impl std::error::Error for LoadError {}

/// Checks one manifest against the plugin API version and the allowed effects.
///
/// `sandboxed-exec` is accepted only from the built-in `shell` tool when `sandbox_ready` is true
/// (that is, sandbox setup passed in this run). `write`, `exec` and `net` are refused everywhere.
pub fn check_manifest(
    manifest: &Manifest,
    form: Form,
    sandbox_ready: bool,
) -> Result<(), LoadError> {
    if manifest.api != API_VERSION {
        return Err(LoadError::ApiMismatch {
            plugin: manifest.id.clone(),
            declared: manifest.api,
            supported: API_VERSION,
        });
    }
    for &effect in &manifest.effects {
        let allowed = matches!(effect, Effect::SandboxedExec)
            && sandbox_ready
            && form == Form::BuiltIn
            && manifest.id == SHELL_TOOL_ID;
        if !allowed {
            return Err(LoadError::ForbiddenEffect {
                plugin: manifest.id.clone(),
                effect,
            });
        }
    }
    Ok(())
}

/// The loaded plugins and the secret values that the kernel holds.
pub struct Host {
    providers: Vec<LoadedPlugin<Box<dyn Provider>>>,
    tools: Vec<LoadedTool>,
    context_packs: Vec<LoadedPlugin<Box<dyn ContextPack>>>,
    filters: Vec<LoadedPlugin<Box<dyn FindingFilter>>>,
    sinks: Vec<LoadedPlugin<Box<dyn Sink>>>,
    observers: Vec<LoadedObserver>,
    loaded: Vec<Loaded>,
    secrets: Secrets,
    grants: Vec<String>,
    output_bounds: BTreeMap<String, u64>,
    commits: Option<Commits>,
    repo: Option<Arc<dyn RepoFiles>>,
    history: Option<Arc<dyn RepoHistory>>,
    github_pr: Option<Arc<dyn GitHubPrReader>>,
    sandbox: Option<Arc<dyn SandboxExec>>,
    shell_denial: Option<ShellDenial>,
}

/// The commits that `run_started` names.
struct Commits {
    base: String,
    head: String,
    config_source: ConfigSource,
}

impl Host {
    /// Checks every manifest and loads the plugins with no shell sandbox handle. One refused
    /// plugin refuses the whole load.
    ///
    /// The host skips an observer whose manifest panics and logs a warning. The review goes on
    /// without that observer, as it does when an observer fails during the run.
    pub fn load(registry: Vec<Registered>) -> Result<Host, LoadError> {
        Self::load_with_sandbox(registry, None)
    }

    /// Checks every manifest and loads the plugins, optionally attaching a verified shell sandbox
    /// handle. Only the built-in `shell` tool may declare `sandboxed-exec`, and only when
    /// `sandbox` is `Some`.
    pub fn load_with_sandbox(
        registry: Vec<Registered>,
        sandbox: Option<Arc<dyn SandboxExec>>,
    ) -> Result<Host, LoadError> {
        let mut ids = HashSet::new();
        let mut checked = Vec::new();
        for (position, mut entry) in registry.into_iter().enumerate() {
            let is_observer = matches!(entry.plugin, PluginSlot::Observer(_));
            let is_tool = matches!(entry.plugin, PluginSlot::Tool(_));
            let manifest = entry.manifest.take();
            if is_observer && entry.form != Form::BuiltIn {
                return Err(LoadError::ObserverMustBeBuiltIn {
                    plugin: manifest.map_or_else(|| "unknown".to_string(), |m| m.id),
                });
            }
            let Some(manifest) = manifest else {
                // The secret store is not set yet, so the warning quotes no plugin text. The
                // binary's panic hook logs the panic itself, with the secrets removed.
                log_warning(
                    &Secrets::default(),
                    &format!(
                        "the observer at registry position {} panicked while it reported its manifest. The host skips it, and the review goes on",
                        position + 1
                    ),
                );
                continue;
            };
            check_manifest(&manifest, entry.form, sandbox.is_some() && is_tool)?;
            if !ids.insert(manifest.id.clone()) {
                return Err(LoadError::DuplicateId {
                    plugin: manifest.id,
                });
            }
            checked.push((manifest, entry));
        }
        let mut host = Host {
            providers: Vec::new(),
            tools: Vec::new(),
            context_packs: Vec::new(),
            filters: Vec::new(),
            sinks: Vec::new(),
            observers: Vec::new(),
            loaded: Vec::new(),
            secrets: Secrets::default(),
            grants: Vec::new(),
            output_bounds: BTreeMap::new(),
            commits: None,
            repo: None,
            history: None,
            github_pr: None,
            sandbox,
            shell_denial: None,
        };
        for (manifest, entry) in checked {
            let declares_sandboxed_exec = manifest.effects.contains(&Effect::SandboxedExec);
            host.loaded.push(Loaded {
                point: entry.plugin.point(),
                id: manifest.id.clone(),
                api: manifest.api,
                effects: manifest.effects,
                form: entry.form,
            });
            match entry.plugin {
                PluginSlot::Provider(plugin) => host.providers.push(LoadedPlugin {
                    id: manifest.id,
                    plugin,
                }),
                PluginSlot::Tool(tool) => host.tools.push(LoadedTool {
                    id: manifest.id,
                    form: entry.form,
                    declares_sandboxed_exec,
                    tool,
                }),
                PluginSlot::ContextPack(plugin) => host.context_packs.push(LoadedPlugin {
                    id: manifest.id,
                    plugin,
                }),
                PluginSlot::FindingFilter(plugin) => host.filters.push(LoadedPlugin {
                    id: manifest.id,
                    plugin,
                }),
                PluginSlot::Sink(plugin) => host.sinks.push(LoadedPlugin {
                    id: manifest.id,
                    plugin,
                }),
                PluginSlot::Observer(observer) => host.observers.push(LoadedObserver {
                    id: manifest.id,
                    observer,
                }),
            }
        }
        Ok(host)
    }

    /// Gives the kernel the secret values it holds. The kernel removes each of them from every
    /// event before an observer sees it, and from its own log lines.
    pub fn with_secrets(mut self, secrets: Secrets) -> Self {
        self.secrets = secrets;
        self
    }

    /// Gives the kernel the names of the active operator grants, which `run_started` reports.
    pub fn with_grants(mut self, grants: Vec<String>) -> Self {
        self.grants = grants;
        self
    }

    /// Gives the kernel the reason, if any, that config turned the shell off, so sinks get the
    /// operator or repo-config reason.
    pub fn with_shell_config(mut self, config: &Config) -> Self {
        self.shell_denial = config_shell_denial(config);
        self
    }

    /// The run's shell state. The shell is on only when the host holds a sandbox handle and loaded
    /// the built-in `shell` tool that declares `sandboxed-exec`. Otherwise it is denied, for the
    /// reason config gave, or because the sandbox could not start.
    pub fn shell_state(&self) -> ShellState {
        let on = self.sandbox.is_some()
            && self.tools.iter().any(|tool| {
                tool.id == SHELL_TOOL_ID
                    && tool.form == Form::BuiltIn
                    && tool.declares_sandboxed_exec
            });
        if on {
            ShellState::On
        } else {
            ShellState::Denied(self.shell_denial.unwrap_or(ShellDenial::Sandbox))
        }
    }

    /// Gives the kernel the effective output bound in bytes for each configured tool. Any tool not
    /// in `bounds` uses [`config::DEFAULT_OUTPUT_BOUND`].
    pub fn with_output_bounds(mut self, bounds: BTreeMap<String, u64>) -> Self {
        self.output_bounds = bounds;
        self
    }

    /// Gives the kernel the repository's resolved commits, the read-only repository file and
    /// history handles for code-inspection tools and context packs, and the commit that repo
    /// config came from.
    pub fn with_repo(mut self, repo: &Repo, config_source: config::RepoConfigSource) -> Self {
        self.commits = Some(Commits {
            base: repo.base().to_string(),
            head: repo.head().to_string(),
            config_source: match config_source {
                config::RepoConfigSource::Base => ConfigSource::Base,
                config::RepoConfigSource::Head => ConfigSource::Head,
            },
        });
        self.repo = Some(repo.head_files());
        self.history = Some(repo.history());
        self
    }

    /// Gives the kernel the origin-bound GET-only GitHub PR handle for tools and context packs.
    pub fn with_github_pr(mut self, github_pr: Arc<dyn GitHubPrReader>) -> Self {
        self.github_pr = Some(github_pr);
        self
    }

    /// Runs one review on the provider with id `provider` and writes it through every sink.
    ///
    /// On any failure the run stops before the sinks, so a failed run writes no result. Every
    /// run, failed or not, publishes `run_started` first and `run_finished` last.
    pub fn review(
        &self,
        provider: &str,
        request: &Request,
        out_dir: &Path,
    ) -> Result<ReviewResult, RunError> {
        let mut bus = Bus::new(&self.observers, &self.secrets);
        bus.emit(|_| {
            let mut event = Event::run_started(self.grants.clone());
            if let (
                Some(commits),
                Event::RunStarted {
                    base_sha,
                    head_sha,
                    config_source,
                    ..
                },
            ) = (&self.commits, &mut event)
            {
                *base_sha = Some(commits.base.clone());
                *head_sha = Some(commits.head.clone());
                *config_source = Some(commits.config_source);
            }
            event
        });
        for plugin in &self.loaded {
            bus.emit(|_| {
                Event::plugin_loaded(
                    plugin.point,
                    plugin.id.clone(),
                    plugin.api,
                    plugin.effects.clone(),
                    plugin.form,
                    // Every v1 plugin in the registry is compiled in.
                    Source::BuiltIn,
                )
            });
        }
        let mut tally = Tally::default();
        let outcome = self.run(&mut bus, &mut tally, provider, request, out_dir);
        bus.emit(|_| {
            let (status, error, kept) = match &outcome {
                Ok(result) => (RunStatus::Ok, None, result.findings().len() as u64),
                Err(e) => (RunStatus::Failed, Some(e.to_string()), 0),
            };
            Event::run_finished(status, error, &tally.usage.usage(), kept, tally.dropped)
        });
        outcome
    }

    fn run<'a>(
        &'a self,
        bus: &mut Bus<'a>,
        tally: &mut Tally,
        provider_id: &str,
        request: &Request,
        out_dir: &Path,
    ) -> Result<ReviewResult, RunError> {
        for skill in &request.skills {
            bus.emit(|_| {
                Event::skill_loaded(
                    skill.profile.clone(),
                    skill.name.clone(),
                    skill.source,
                    skill.sha.clone(),
                    skill.text.len() as u64,
                )
            });
        }
        let provider = self
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .ok_or_else(|| RunError::UnknownProvider(provider_id.to_string()))?;

        let mut packed_request = request.clone();
        for pack in &self.context_packs {
            let bound = self
                .output_bounds
                .get(&pack.id)
                .copied()
                .unwrap_or(config::DEFAULT_OUTPUT_BOUND);
            let mut ctx = ContextPackCtx::new(bound);
            if let Some(commits) = &self.commits {
                ctx = ctx.with_commits(commits.base.clone(), commits.head.clone());
            }
            if let Some(history) = &self.history {
                ctx = ctx.with_history(Arc::clone(history));
            }
            if let Some(github_pr) = &self.github_pr {
                ctx = ctx.with_github_pr(Arc::clone(github_pr));
            }
            let raw = block_on(pack.plugin.collect(&ctx)).map_err(|error| RunError::Plugin {
                plugin: pack.id.clone(),
                error,
            })?;
            if raw.trim().is_empty() {
                continue;
            }
            let limit_bytes = usize::try_from(bound).unwrap_or(usize::MAX);
            let (mut text, bytes_cut) = clean_text(&self.secrets, &raw, limit_bytes);
            if bytes_cut > 0 {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&format!(
                    "[context pack `{}` truncated at the {bound}-byte bound; {bytes_cut} bytes omitted]",
                    pack.id
                ));
            }
            if !packed_request.prompt.is_empty() {
                if !packed_request.prompt.ends_with('\n') {
                    packed_request.prompt.push('\n');
                }
                packed_request.prompt.push('\n');
            }
            packed_request.prompt.push_str(&text);
        }

        let mut turns = KernelTurns {
            bus,
            usage: &mut tally.usage,
            provider: provider_id,
            tools: &self.tools,
            secrets: &self.secrets,
            output_bounds: &self.output_bounds,
            repo: self.repo.as_ref(),
            history: self.history.as_ref(),
            github_pr: self.github_pr.as_ref(),
            sandbox: self.sandbox.as_ref(),
            requests: 0,
            started: None,
        };
        let text = block_on(review_core::run(
            provider.plugin.as_ref(),
            &ProviderCtx::new(),
            &packed_request,
            &mut turns,
        ))
        .map_err(|error| RunError::Plugin {
            plugin: provider.id.clone(),
            error,
        })?;

        let result = plugin_api::result_block(&text)
            .and_then(|block| serde_json::from_str::<ReviewResult>(&block).ok());
        if let Some(result) = &result {
            check_findings(result)?;
        }

        let mut answer = Answer::new(text, result);
        for filter in &self.filters {
            let before = bus.active().then(|| finding_count(&answer));
            answer =
                block_on(filter.plugin.filter(&FilterCtx::new(), answer)).map_err(|error| {
                    RunError::Plugin {
                        plugin: filter.id.clone(),
                        error,
                    }
                })?;
            if let Some(before) = before {
                *tally.dropped.entry(filter.id.clone()).or_insert(0) +=
                    before.saturating_sub(finding_count(&answer));
            }
            // A filter may change the findings, so the contract holds again before the next
            // filter or any sink sees them.
            if let Some(result) = &answer.result {
                check_findings(result)?;
            }
        }

        let result = answer.result.ok_or(RunError::NoResult)?;
        for finding in result.findings() {
            bus.emit(|full| Event::finding_produced(finding, full));
        }
        let review = Review::new(strip_result_block(&answer.text), result);
        let ctx = SinkCtx::new(out_dir, self.shell_state());
        for sink in &self.sinks {
            block_on(sink.plugin.write(&ctx, &review)).map_err(|error| RunError::Plugin {
                plugin: sink.id.clone(),
                error,
            })?;
        }
        Ok(review.result)
    }
}

/// What a run counts for `run_finished`.
#[derive(Default)]
struct Tally {
    usage: UsageTotals,
    dropped: BTreeMap<String, u64>,
}

fn finding_count(answer: &Answer) -> u64 {
    answer.result.as_ref().map_or(0, |r| r.findings().len()) as u64
}

/// The kernel's side of the review loop: it publishes each request, response and tool call, and
/// it is the gate that every planned tool call passes.
struct KernelTurns<'a, 'h> {
    bus: &'a mut Bus<'h>,
    usage: &'a mut UsageTotals,
    provider: &'a str,
    tools: &'h [LoadedTool],
    secrets: &'h Secrets,
    output_bounds: &'h BTreeMap<String, u64>,
    repo: Option<&'h Arc<dyn RepoFiles>>,
    history: Option<&'h Arc<dyn RepoHistory>>,
    github_pr: Option<&'h Arc<dyn GitHubPrReader>>,
    sandbox: Option<&'h Arc<dyn SandboxExec>>,
    requests: u64,
    started: Option<Instant>,
}

impl review_core::Turns for KernelTurns<'_, '_> {
    fn request_sent(&mut self, turn: u32, _request: &Request) {
        let active = self.bus.emit(|_| {
            self.requests += 1;
            Event::request_sent(self.requests, self.provider, turn)
        });
        self.started = active.then(Instant::now);
    }

    fn response_received(&mut self, result: &Result<Response, SendError>) {
        self.bus.emit(|_| {
            let duration_ms = elapsed_ms(self.started.take());
            // A failed request keeps the usage it reported: the provider can bill a request that
            // fails.
            let (usage, error) = match result {
                Ok(response) => (response.usage.as_ref(), None),
                Err(failure) => (
                    failure.usage.as_ref(),
                    Some(EventError::from(&failure.error)),
                ),
            };
            // The total sees the cost as reported, so a cost that is not finite leaves the total
            // unavailable; the attempt's event leaves that cost off.
            if let Some(usage) = usage {
                self.usage.add(usage);
            }
            let usage = usage.map(attempt_usage);
            Event::response_received(self.requests, usage.as_ref(), duration_ms, error)
        });
    }

    fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
        let active = self.bus.emit(|full| {
            Event::tool_called(&call.id, &call.tool, full.then(|| call.arguments.clone()))
        });
        let started = active.then(Instant::now);
        let effective_bound = self
            .output_bounds
            .get(&call.tool)
            .copied()
            .unwrap_or(config::DEFAULT_OUTPUT_BOUND);

        let (output, trusted_tool_name) = match self.tools.iter().find(|t| t.id == call.tool) {
            Some(loaded) => {
                let mut ctx = ToolCtx::new(effective_bound);
                if let Some(repo) = self.repo {
                    ctx = ctx.with_repo(Arc::clone(repo));
                }
                if let Some(history) = self.history {
                    ctx = ctx.with_history(Arc::clone(history));
                }
                if let Some(github_pr) = self.github_pr {
                    ctx = ctx.with_github_pr(Arc::clone(github_pr));
                }
                if loaded.id == SHELL_TOOL_ID
                    && loaded.form == Form::BuiltIn
                    && loaded.declares_sandboxed_exec
                    && let Some(sandbox) = self.sandbox
                {
                    ctx = ctx.with_sandbox(Arc::clone(sandbox));
                }
                let output = match block_on(loaded.tool.call(&ctx, call)) {
                    Ok(output) => output,
                    Err(error) => ToolOutput::error(error.to_string()),
                };
                (output, Some(loaded.id.as_str()))
            }
            None => (
                ToolOutput::error(format!(
                    "no tool named `{}` is available in this review",
                    call.tool
                )),
                self.output_bounds
                    .contains_key(&call.tool)
                    .then_some(call.tool.as_str()),
            ),
        };

        let limit = effective_bound.min(output.max_bytes.unwrap_or(effective_bound));
        let limit_bytes = usize::try_from(limit).unwrap_or(usize::MAX);
        let redacted = self.secrets.redact(&output.text);
        let bytes = redacted.len() as u64;
        let mut text = redacted.into_owned();
        let bytes_cut = bound_text(&mut text, limit_bytes);
        if bytes_cut > 0 {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            match trusted_tool_name {
                Some(name) => text.push_str(&format!(
                    "[output truncated for `{name}` at the {limit}-byte bound; {bytes_cut} bytes omitted]"
                )),
                None => text.push_str(&format!(
                    "[output truncated at the {limit}-byte bound; {bytes_cut} bytes omitted]"
                )),
            }
        }

        let outcome = ToolOutcome::new(&call.id, output.status, text);
        self.bus.emit(|full| {
            Event::tool_result(
                &call.id,
                outcome.status,
                elapsed_ms(started),
                bytes,
                bytes_cut,
                None,
                full.then(|| outcome.output.clone()),
            )
        });
        outcome
    }
}

fn elapsed_ms(started: Option<Instant>) -> u64 {
    started.map_or(0, |s| {
        s.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
    })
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
