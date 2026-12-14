//! The harness binary and its composition root. Only this crate names concrete plugins.
//!
//! Exit status: 0 when the review is written, 1 when the review fails, 2 for invalid input or
//! config. A failed run writes no result and runs no sink. An output directory that already holds
//! `result.json` or `review-body.md` is invalid input, and the run leaves it as it was.
//!
//! Each run prints the merged config to stderr, with the source of each value. The binary reads
//! the operator layer's credential bindings before it builds a plugin or reads a test file, and
//! every line it writes to the job log passes the kernel's secret store first: the config, the
//! warnings, the run error, the observer warnings, the `usage-log` lines and any panic message.

#[cfg(feature = "test-provider")]
mod github_fixture;
mod tools;

#[cfg(all(test, feature = "test-provider"))]
mod registry_matrix;

#[cfg(all(test, feature = "test-provider"))]
#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use plugin_api::{
    Catalog, CatalogRow, EVENT_TEXT_LIMIT_BYTES, Form, GitHubPrReader, PluginError, Request,
    SandboxExec,
};
use review_kernel::config::{
    self, Config, EnvName, ModelCatalog, Origin, PluginIds, PluginKind, PullRequest,
    RepoConfigSource, RepoLayer, Sources, escape,
};
use review_kernel::git::RepoPath;
use review_kernel::{
    DEFAULT_GITHUB_API_ORIGIN, Git, GitHubPrHandle, GitHubRepo, Host, PluginSlot, Registered, Repo,
    RunError, SandboxConfig, Secrets, clean_text,
};

const EXIT_REVIEW_FAILED: u8 = 1;
const EXIT_INVALID_INPUT: u8 = 2;

fn usage() -> String {
    let fake = if cfg!(feature = "test-provider") {
        "\n\x20                      [--fake-answer <file> | --fake-script <file>] [--fake-events <file>]\n\x20                      [--fake-observers <mode>] [--github-fixture <dir>]"
    } else {
        ""
    };
    let fake_option = if cfg!(feature = "test-provider") {
        "  --fake-answer <file>  The answer for the fake provider.\n\
         \x20 --fake-script <file>  A JSON script of skills and provider turns for the fake provider.\n\
         \x20 --fake-events <file>  Write every run event, at the full level, to <file> as JSON lines.\n\
         \x20                       If <file> exists or is a review output file, the review\n\
         \x20                       runs without recording events.\n\
         \x20 --fake-observers <mode>\n\
         \x20                       none: register no observer. panic or error: add an observer\n\
         \x20                       that fails that way on its first event.\n\
         \x20 --github-fixture <dir>\n\
         \x20                       Serve recorded GitHub PR JSON files from <dir> instead of live HTTPS.\n\
         \x20 The fake provider's key comes from BYTEMARK_FAKE_PROVIDER_KEY, if set.\n"
    } else {
        ""
    };
    format!(
        "Usage: bytemark-review --out-dir <dir> [--provider <id>] [--tier <tier>]\n\
         \x20                      [--operator-config <file>] [--action-inputs <file>]\n\
         \x20                      [--attempt-summary <file>]\n\
         \x20                      [--repo <dir> --base <rev> --head <rev> [--repo-config <path>]\n\
         \x20                       [--pr-author <trust>] [--pr-from <origin>]]\n\
         \x20                      [--pr <number> --github-repo <owner/name>\n\
         \x20                       [--github-api-url <https-origin>]]{fake}\n\n\
         Runs one review and writes <dir>/result.json and <dir>/review-body.md.\n\
         <dir> may exist, but it must not hold either file yet.\n\n\
         Options:\n\
         \x20 --out-dir <dir>       Where to write the result and the review body.\n\
         \x20 --provider <id>       The provider plugin to send the review to.\n\
         \x20 --tier <tier>         The model chain tier under `models.chains` (defaults to `default`\n\
         \x20                       when configured).\n\
         \x20 --operator-config <file>\n\
         \x20                       The operator's review.yaml. It wins over the Action inputs.\n\
         \x20 --action-inputs <file>\n\
         \x20                       The review.yaml that the ByteMark Action writes from its inputs.\n\
         \x20 --attempt-summary <file>\n\
         \x20                       Append a redacted Markdown table of model attempts to <file>.\n\
         \x20                       When omitted, appends to GITHUB_STEP_SUMMARY if set.\n\
         \x20 --repo <dir>          The repository under review. Git reads it and runs none of its code.\n\
         \x20 --base <rev>          The base commit. Repo config loads from it.\n\
         \x20 --head <rev>          The PR head commit.\n\
         \x20 --repo-config <path>  The path of the repo's review.yaml inside the repository. It\n\
         \x20                       loads from the base commit, or from the PR head when the\n\
         \x20                       operator sets `repo-config-source: head` and the PR is from a\n\
         \x20                       trusted author in the same repository.\n\
         \x20 --pr-author <trust>   trusted or untrusted. The default is untrusted.\n\
         \x20 --pr-from <origin>    same-repo or fork. The default is fork.\n\
         \x20 --pr <number>         Pull request number for read-only GitHub PR tools and context.\n\
         \x20 --github-repo <owner/name>\n\
         \x20                       GitHub repository for `--pr`.\n\
         \x20 --github-api-url <https-origin>\n\
         \x20                       HTTPS origin for the GitHub REST API. Defaults to {DEFAULT_GITHUB_API_ORIGIN}.\n\
         {fake_option}\
         \x20 -h, --help            Print this help.\n\n\
         Exit status: 0 when the review is written, 1 when the review fails, 2 for invalid input or config."
    )
}

struct Args {
    out_dir: PathBuf,
    provider: Option<String>,
    tier: Option<String>,
    attempt_summary: Option<PathBuf>,
    config: Sources,
    repo: Option<RepoArgs>,
    github: Option<GitHubArgs>,
    #[cfg(feature = "test-provider")]
    fake: FakeArgs,
}

/// The GitHub pull request coordinates for read-only PR tools and context packs.
struct GitHubArgs {
    pr: u64,
    repo: GitHubRepo,
    api_origin: Origin,
}

/// The repository under review and how to read it.
struct RepoArgs {
    dir: PathBuf,
    base: String,
    head: String,
    config_path: Option<RepoPath>,
    pull_request: PullRequest,
}

/// The options that only a `test-provider` build reads.
#[cfg(feature = "test-provider")]
struct FakeArgs {
    answer: Option<PathBuf>,
    script: Option<PathBuf>,
    events: Option<PathBuf>,
    observers: Option<String>,
    github_fixture: Option<PathBuf>,
}

enum Parsed {
    Run(Box<Args>),
    Help,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Parsed, String> {
    let mut out_dir = None;
    let mut provider = None;
    let mut tier = None;
    let mut attempt_summary = None;
    let mut operator_config = None;
    let mut action_inputs = None;
    let mut repo_config = None;
    let mut repo = None;
    let mut base = None;
    let mut head = None;
    let mut pr_author = None;
    let mut pr_from = None;
    let mut pr_number = None;
    let mut github_repo = None;
    let mut github_api_url = None;
    let mut fake_answer = None;
    let mut fake_script = None;
    let mut fake_events = None;
    let mut fake_observers = None;
    let mut github_fixture = None;
    // Parsing precedes credential discovery. Identify an invalid argument by its position.
    let mut args = args.into_iter().enumerate();
    while let Some((index, arg)) = args.next() {
        let arg = arg
            .into_string()
            .map_err(|_| format!("argument {} is not valid UTF-8", index + 1))?;
        let slot = match arg.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--out-dir" => &mut out_dir,
            "--provider" => &mut provider,
            "--tier" => &mut tier,
            "--attempt-summary" => &mut attempt_summary,
            "--operator-config" => &mut operator_config,
            "--action-inputs" => &mut action_inputs,
            "--repo-config" => &mut repo_config,
            "--repo" => &mut repo,
            "--base" => &mut base,
            "--head" => &mut head,
            "--pr-author" => &mut pr_author,
            "--pr-from" => &mut pr_from,
            "--pr" => &mut pr_number,
            "--github-repo" => &mut github_repo,
            "--github-api-url" => &mut github_api_url,
            "--fake-answer" if cfg!(feature = "test-provider") => &mut fake_answer,
            "--fake-script" if cfg!(feature = "test-provider") => &mut fake_script,
            "--fake-events" if cfg!(feature = "test-provider") => &mut fake_events,
            "--fake-observers" if cfg!(feature = "test-provider") => &mut fake_observers,
            "--github-fixture" if cfg!(feature = "test-provider") => &mut github_fixture,
            _ => return Err(format!("unknown argument at position {}", index + 1)),
        };
        let (_, value) = args
            .next()
            .ok_or_else(|| format!("`{arg}` needs a value"))?;
        if slot.replace(value).is_some() {
            return Err(format!("`{arg}` is given twice"));
        }
    }
    let provider = provider
        .map(|p| {
            p.into_string()
                .map_err(|_| "provider id is not valid UTF-8".to_string())
        })
        .transpose()?;
    let tier = tier
        .map(|t| {
            t.into_string()
                .map_err(|_| "tier name is not valid UTF-8".to_string())
        })
        .transpose()?;
    if provider.is_none() && tier.is_none() {
        return Err("`--provider` or `--tier` is required".to_string());
    }
    let repo = parse_repo(repo, base, head, repo_config, pr_author, pr_from)?;
    let has_fixture = github_fixture.is_some();
    let github = parse_github(pr_number, github_repo, github_api_url, has_fixture)?;
    #[cfg(feature = "test-provider")]
    let fake = {
        if fake_answer.is_some() && fake_script.is_some() {
            return Err("give `--fake-answer` or `--fake-script`, not both".to_string());
        }
        let observers = fake_observers
            .map(|mode| {
                mode.into_string()
                    .map_err(|_| "observer mode is not valid UTF-8")
            })
            .transpose()?;
        if let Some(mode) = &observers
            && !["none", "panic", "error"].contains(&mode.as_str())
        {
            return Err("`--fake-observers` takes none, panic or error".into());
        }
        FakeArgs {
            answer: fake_answer.map(PathBuf::from),
            script: fake_script.map(PathBuf::from),
            events: fake_events.map(PathBuf::from),
            observers,
            github_fixture: github_fixture.map(PathBuf::from),
        }
    };
    #[cfg(not(feature = "test-provider"))]
    let _ = (
        fake_answer,
        fake_script,
        fake_events,
        fake_observers,
        github_fixture,
    );
    Ok(Parsed::Run(Box::new(Args {
        out_dir: out_dir.ok_or("`--out-dir` is required")?.into(),
        provider,
        tier,
        attempt_summary: attempt_summary.map(PathBuf::from),
        config: Sources {
            operator_file: operator_config.map(PathBuf::from),
            action_inputs: action_inputs.map(PathBuf::from),
        },
        repo,
        github,
        #[cfg(feature = "test-provider")]
        fake,
    })))
}

/// Checks the GitHub PR options together. `--pr` and `--github-repo` require each other, and
/// `--github-api-url` requires both.
fn parse_github(
    pr: Option<OsString>,
    repo: Option<OsString>,
    api_url: Option<OsString>,
    has_fixture: bool,
) -> Result<Option<GitHubArgs>, String> {
    if has_fixture && api_url.is_some() {
        return Err("give `--github-fixture` or `--github-api-url`, not both".into());
    }
    if pr.is_none() && repo.is_none() {
        if api_url.is_some() {
            return Err("`--github-api-url` needs `--pr` and `--github-repo`".into());
        }
        return Ok(None);
    }
    let text = |flag: &str, value: OsString| {
        value
            .into_string()
            .map_err(|_| format!("the value of `{flag}` is not valid UTF-8"))
    };
    let pr_raw = text("--pr", pr.ok_or("`--github-repo` needs `--pr`")?)?;
    let pr_num: u64 = pr_raw
        .parse()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or("`--pr` must be a positive integer")?;
    let repo_raw = text("--github-repo", repo.ok_or("`--pr` needs `--github-repo`")?)?;
    let repo = GitHubRepo::parse(&repo_raw).map_err(|e| format!("`--github-repo`: {e}"))?;
    let api_origin = match api_url {
        Some(raw) => {
            let s = text("--github-api-url", raw)?;
            Origin::try_from(s).map_err(|e| format!("`--github-api-url`: {e}"))?
        }
        None => Origin::try_from(DEFAULT_GITHUB_API_ORIGIN.to_string())
            .expect("default GitHub API origin is valid"),
    };
    Ok(Some(GitHubArgs {
        pr: pr_num,
        repo,
        api_origin,
    }))
}

/// Checks the repository options together. `--repo` needs `--base` and `--head`, and every
/// other repository option needs `--repo`.
fn parse_repo(
    repo: Option<OsString>,
    base: Option<OsString>,
    head: Option<OsString>,
    config: Option<OsString>,
    author: Option<OsString>,
    from: Option<OsString>,
) -> Result<Option<RepoArgs>, String> {
    let Some(dir) = repo else {
        let given = [
            ("--base", &base),
            ("--head", &head),
            ("--repo-config", &config),
            ("--pr-author", &author),
            ("--pr-from", &from),
        ]
        .into_iter()
        .find(|(_, value)| value.is_some());
        return match given {
            Some((flag, _)) => Err(format!("`{flag}` needs `--repo`")),
            None => Ok(None),
        };
    };
    let text = |flag: &str, value: OsString| {
        value
            .into_string()
            .map_err(|_| format!("the value of `{flag}` is not valid UTF-8"))
    };
    let base = text("--base", base.ok_or("`--repo` needs `--base`")?)?;
    let head = text("--head", head.ok_or("`--repo` needs `--head`")?)?;
    let config_path = config
        .map(|path| {
            RepoPath::new(&text("--repo-config", path)?)
                .map_err(|e| format!("`--repo-config`: {e}"))
        })
        .transpose()?;
    let trusted_author = match author
        .map(|v| text("--pr-author", v))
        .transpose()?
        .as_deref()
    {
        None | Some("untrusted") => false,
        Some("trusted") => true,
        Some(_) => return Err("`--pr-author` takes trusted or untrusted".into()),
    };
    let same_repo = match from.map(|v| text("--pr-from", v)).transpose()?.as_deref() {
        None | Some("fork") => false,
        Some("same-repo") => true,
        Some(_) => return Err("`--pr-from` takes same-repo or fork".into()),
    };
    Ok(Some(RepoArgs {
        dir: dir.into(),
        base,
        head,
        config_path,
        pull_request: PullRequest {
            trusted_author,
            same_repo,
        },
    }))
}

/// What the registry builds for one run: the plugins and the request.
struct Setup {
    registry: Vec<Registered>,
    request: Request,
}

/// Every built-in plugin and its form.
fn setup(args: &Args, secrets: &Secrets, custom_rows: Vec<CatalogRow>) -> Result<Setup, String> {
    let mut registry = tools::built_in_tools();
    registry.extend([
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(
                plugin_anthropic_messages::AnthropicMessagesProvider::new(),
            )),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(plugin_openai_chat::OpenAiChatProvider::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(
                plugin_openai_responses::OpenAiResponsesProvider::new(),
            )),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::ContextPack(Box::new(plugin_pr_context::PrContextPack::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Guard(Box::new(plugin_budget::BudgetGuard::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Catalog(Box::new(plugin_opencode::OpenCodeCatalog::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Catalog(Box::new(plugin_opencode_go::OpenCodeGoCatalog::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Catalog(Box::new(plugin_custom::CustomCatalog::new(custom_rows))),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::FindingFilter(Box::new(plugin_schema::SchemaFilter::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Sink(Box::new(plugin_json_file::JsonFileSink::new())),
        ),
    ]);
    let mut setup = Setup {
        registry,
        request: Request::default(),
    };
    // Registered in every mode, so config can always name it. `run` drops it when a test asks
    // for no observer.
    setup.registry.push(Registered::new(
        Form::BuiltIn,
        PluginSlot::Observer(Box::new(plugin_usage_log::UsageLog::new(Box::new(
            io::stderr(),
        )))),
    ));
    add_test_plugins(args, secrets, &mut setup)?;
    Ok(setup)
}

#[cfg(feature = "test-provider")]
fn observers_on(args: &Args) -> bool {
    args.fake.observers.as_deref() != Some("none")
}

#[cfg(not(feature = "test-provider"))]
fn observers_on(_args: &Args) -> bool {
    true
}

/// The environment variable that plants the fake provider's key in a `test-provider` build.
#[cfg(feature = "test-provider")]
const FAKE_KEY_ENV: &str = "BYTEMARK_FAKE_PROVIDER_KEY";

/// The GitHub token variables, in the order the GitHub reader prefers them.
const GITHUB_TOKEN_ENVS: [&str; 2] = ["GH_TOKEN", "GITHUB_TOKEN"];

/// The secret values that the kernel holds: the value of each variable in `credential_envs`, the
/// GitHub token values when PR flags are used, and in a `test-provider` build the fake provider's
/// planted key. The caller passes only names from trusted sources: the operator layer's bindings,
/// the built-in catalogs and the catalogs that the operator layer loads. Repo config never names a
/// variable to read. This is the only place that reads the GitHub token variables, and only one
/// call in `main` asks for them: the GitHub reader takes its credential from the store.
fn secrets(credential_envs: &[EnvName], include_github_tokens: bool) -> Secrets {
    let store = Secrets::new(credential_values(credential_envs));
    if include_github_tokens {
        store.with_github_tokens(GITHUB_TOKEN_ENVS.map(|name| std::env::var(name).ok()))
    } else {
        store
    }
}

/// The value of each variable in `credential_envs` that is set, and in a `test-provider` build the
/// fake provider's planted key. Each value comes as is and with its control characters escaped,
/// because a log line escapes them before it is printed.
fn credential_values(credential_envs: &[EnvName]) -> Vec<String> {
    credential_envs
        .iter()
        .filter_map(|name| std::env::var(name.as_str()).ok())
        .chain(planted_key())
        .flat_map(|value| [escape(&value), value])
        .collect()
}

fn has_github_context(args: &Args) -> bool {
    #[cfg(feature = "test-provider")]
    if args.fake.github_fixture.is_some() {
        return true;
    }
    args.github.is_some()
}

/// Opens the PR reader. The live handle takes its credential from `secrets`, never from the
/// environment, so it only sends a token the store removes from text.
fn open_github_pr(
    args: &Args,
    reviewed_head: Option<&str>,
    secrets: &Secrets,
) -> Result<Option<Arc<dyn GitHubPrReader>>, String> {
    #[cfg(feature = "test-provider")]
    if let Some(dir) = &args.fake.github_fixture {
        return github_fixture::FixtureGitHubPr::open(dir).map(Some);
    }
    let Some(gh) = &args.github else {
        return Ok(None);
    };
    let mut handle = GitHubPrHandle::new(gh.api_origin.clone(), gh.repo.clone(), gh.pr, secrets)?;
    if let Some(head) = reviewed_head {
        handle = handle.with_reviewed_head(head);
    }
    Ok(Some(Arc::new(handle) as Arc<dyn GitHubPrReader>))
}

#[cfg(feature = "test-provider")]
fn planted_key() -> Option<String> {
    std::env::var(FAKE_KEY_ENV).ok()
}

#[cfg(not(feature = "test-provider"))]
fn planted_key() -> Option<String> {
    None
}

/// The fake provider, scripted with the answer or script file, and the test observers. Only a
/// `test-provider` build links them.
#[cfg(feature = "test-provider")]
fn add_test_plugins(args: &Args, secrets: &Secrets, setup: &mut Setup) -> Result<(), String> {
    use plugin_fake_provider::{FailingObserver, Failure, FakeProvider};

    let read = |what: &str, path: &PathBuf| {
        std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read the fake {what} {}: {e}", path.display()))
    };
    let provider = if let Some(path) = &args.fake.answer {
        Some(FakeProvider::new([Ok(read("answer", path)?)]))
    } else if let Some(path) = &args.fake.script {
        let (skills, provider) = plugin_fake_provider::from_script(&read("script", path)?)?;
        setup.request = Request::default().with_skills(skills);
        Some(provider)
    } else {
        None
    };
    if let Some(provider) = provider {
        setup.registry.push(Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(provider)),
        ));
    }
    if !observers_on(args) {
        return Ok(());
    }
    let failure = match args.fake.observers.as_deref() {
        Some("panic") => Some(Failure::Panic),
        Some("error") => Some(Failure::Error),
        _ => None,
    };
    if let Some(failure) = failure {
        // The observer quotes the planted key, so the test sees whether its message is redacted.
        let quoted = std::env::var(FAKE_KEY_ENV).unwrap_or_default();
        let observer = FailingObserver::new(failure, quoted);
        // First in line, so the observers after it show that the run goes on.
        setup.registry.insert(
            0,
            Registered::new(Form::BuiltIn, PluginSlot::Observer(Box::new(observer))),
        );
    }
    if let Some(path) = &args.fake.events {
        // The recorder only watches the run, so a recorder that cannot start leaves the review
        // as it would be with no observer.
        match open_recorder(path, &args.out_dir) {
            Ok(recorder) => setup.registry.push(Registered::new(
                Form::BuiltIn,
                PluginSlot::Observer(Box::new(recorder)),
            )),
            Err(reason) => review_kernel::log_warning(
                secrets,
                &format!(
                    "the event recorder is off for this run, and the review goes on: {reason}"
                ),
            ),
        }
    }
    Ok(())
}

/// Opens the event file, unless it would replace a file or take a path the review writes.
#[cfg(feature = "test-provider")]
fn open_recorder(
    path: &std::path::Path,
    out_dir: &std::path::Path,
) -> Result<plugin_fake_provider::EventRecorder, String> {
    // The sink creates the output directory anyway. Creating it now lets both paths resolve,
    // so an alias through `..` or a symlink cannot hide a review file.
    std::fs::create_dir_all(out_dir).map_err(|e| {
        format!(
            "cannot create the output directory {}: {e}",
            out_dir.display()
        )
    })?;
    let resolve = |dir: &std::path::Path| {
        std::fs::canonicalize(dir).map_err(|e| format!("cannot resolve {}: {e}", dir.display()))
    };
    let out_dir = resolve(out_dir)?;
    let name = path
        .file_name()
        .ok_or_else(|| format!("the event path {} names no file", path.display()))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => std::path::Path::new("."),
    };
    // Compared without case, so the guard also holds on a file system that ignores case.
    let reserved = [plugin_json_file::RESULT_FILE, plugin_json_file::BODY_FILE]
        .iter()
        .any(|file| name.eq_ignore_ascii_case(file));
    if reserved && resolve(parent)? == out_dir {
        return Err(format!(
            "the event path {} is a file that the review writes",
            path.display()
        ));
    }
    plugin_fake_provider::EventRecorder::create(path)
}

#[cfg(not(feature = "test-provider"))]
fn add_test_plugins(_args: &Args, _secrets: &Secrets, _setup: &mut Setup) -> Result<(), String> {
    Ok(())
}

/// The v1 plugins that this binary does not build yet, from the spec's "Every v1 plugin" table.
/// Config may name them, and they do nothing. When one joins the registry, remove it here.
const RESERVED: &[(PluginKind, &[&str])] = &[(PluginKind::Filters, &["in-diff"])];

/// The plugins that the built-in defaults require. Nothing can disable them.
const REQUIRED: &[(PluginKind, &str)] = &[
    (PluginKind::Guards, "budget"),
    (PluginKind::Filters, "schema"),
];

/// The plugin ids that config may name: each registered plugin with a `plugins` block, and the
/// reserved v1 ids. The defaults, the id checks, `active` and FF-0003-7 all read it.
fn plugin_ids(registry: &[Registered]) -> PluginIds {
    let mut ids = PluginIds::default();
    for entry in registry {
        if let Some((kind, id)) = entry.config_kind().zip(entry.id()) {
            ids.add(kind, id);
        }
    }
    for (kind, reserved) in RESERVED {
        for id in *reserved {
            ids.add(*kind, id);
        }
    }
    for (kind, id) in REQUIRED {
        ids.require(*kind, id);
    }
    ids
}

/// Rows supplied by the static built-in catalogs, available before plugin setup so catalog-default
/// credentials can be loaded into `Secrets` before any log line or error is printed.
fn built_in_catalog_rows() -> Vec<CatalogRow> {
    let mut rows = plugin_opencode::OpenCodeCatalog::new().rows();
    rows.extend(plugin_opencode_go::OpenCodeGoCatalog::new().rows());
    rows
}

fn build_model_catalog(args: &Args, registry: &[Registered]) -> ModelCatalog {
    let rows = review_kernel::catalog_rows(registry);
    #[cfg(feature = "test-provider")]
    if args.provider.as_deref() == Some(plugin_fake_provider::ID) {
        return ModelCatalog::with_all_formats(rows);
    }
    let _ = args;
    ModelCatalog::new(rows, review_kernel::supported_wire_formats(registry))
}

fn bind_origin_credentials(secrets: &Secrets, config: &Config, models: &ModelCatalog) -> Secrets {
    let mut bound = secrets.clone();
    for (origin, env_name) in config.effective_origin_credentials(models) {
        if let Ok(value) = std::env::var(env_name.as_str())
            && !value.is_empty()
        {
            bound = bound.with_origin_credential(&origin, value);
        }
    }
    bound
}

/// Normalizes `.` and `..` components lexically without touching the file system.
fn normalize_lexical(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether `path` lies inside `dir` (lexically or through a resolved parent directory).
fn is_within_dir(path: &Path, dir: &Path) -> bool {
    let norm_path = normalize_lexical(path);
    let norm_dir = normalize_lexical(dir);
    if norm_path.starts_with(&norm_dir) {
        return true;
    }
    if let Ok(canon_dir) = fs::canonicalize(dir)
        && let Some(parent) = path.parent()
    {
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = fs::canonicalize(parent)
            && canon_parent.starts_with(&canon_dir)
        {
            return true;
        }
    }
    false
}

/// Appends the redacted attempt summary table to `path`, refusing symlinks and other files that
/// are not regular files at `path`, refusing review output files in `out_dir`, and refusing any
/// write inside `out_dir` on a failed run. It never waits on a named pipe.
fn append_attempt_summary(
    path: &Path,
    out_dir: &Path,
    run_succeeded: bool,
    table: &str,
) -> Result<(), String> {
    let name = path
        .file_name()
        .ok_or_else(|| "the attempt summary path names no file".to_string())?;
    let in_out_dir = is_within_dir(path, out_dir);
    if !run_succeeded && in_out_dir {
        return Err("refusing to write attempt summary into `--out-dir` on a failed run".into());
    }
    let reserved = [plugin_json_file::RESULT_FILE, plugin_json_file::BODY_FILE]
        .iter()
        .any(|file| name.eq_ignore_ascii_case(file));
    if reserved && in_out_dir {
        return Err("the attempt summary path is a review output file".into());
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err("refusing to follow a symlink at the attempt summary path".into());
        }
        // Opening a named pipe or a device can wait forever, so refuse one before the open.
        if !meta.is_file() {
            return Err("the attempt summary path is not a regular file".into());
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK: a named pipe put at the path after the check above fails the open at
        // once instead of waiting for a reader. The descriptor check below then refuses it.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return "refusing to follow a symlink at the attempt summary path".to_string();
        }
        format!("cannot open attempt summary file: {e}")
    })?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect attempt summary file: {e}"))?;
    if !meta.is_file() {
        return Err("the attempt summary path is not a regular file".into());
    }
    if meta.len() > 0 {
        file.write_all(b"\n")
            .map_err(|e| format!("cannot write attempt summary file: {e}"))?;
    }
    file.write_all(table.as_bytes())
        .and_then(|()| file.flush())
        .map_err(|e| format!("cannot write attempt summary file: {e}"))
}

/// Writes `prefix` and then `text`, with control characters escaped and every secret value
/// removed. A closed stream is ignored, so it cannot change the status of the review.
fn say(out: &mut dyn Write, secrets: &Secrets, prefix: &str, text: &str) {
    // Escaped first, so the store also sees a value with control characters in the escaped
    // form that it holds. The prefix stays when the store clears the whole text.
    let _ = writeln!(out, "{prefix}{}", secrets.redact(&escape(text)));
}

/// Prints the merged config, the reserved plugins that the config leaves on, then each grant
/// warning.
fn print_config(log: &mut dyn Write, secrets: &Secrets, config: &Config, registry: &[Registered]) {
    say(
        log,
        secrets,
        "bytemark-review: ",
        "merged config, secrets removed. After each `#` is the source of the value:",
    );
    for line in config.render() {
        say(log, secrets, "  ", &line);
    }
    let unbuilt: Vec<String> = RESERVED
        .iter()
        .flat_map(|(kind, ids)| ids.iter().map(move |id| (*kind, *id)))
        .filter(|(kind, id)| {
            config.is_active(*kind, id)
                && !registry
                    .iter()
                    .any(|e| e.config_kind() == Some(*kind) && e.id() == Some(*id))
        })
        .map(|(kind, id)| format!("{}.{id}", kind.key()))
        .collect();
    if !unbuilt.is_empty() {
        say(
            log,
            secrets,
            "bytemark-review: ",
            &format!(
                "not built into this binary yet, so they do not run: {}",
                unbuilt.join(", ")
            ),
        );
    }
    for warning in config.warnings() {
        say(log, secrets, "bytemark-review: warning: ", &warning);
    }
}

/// Opens the repository, resolves the base and head commits once, and reads repo config from
/// the commit that the operator layer selects. `None` when the run has no repository.
#[allow(clippy::type_complexity)]
fn read_repo(
    args: &Args,
    operator: &config::Operator,
    log: &mut dyn Write,
    secrets: &Secrets,
) -> Result<Option<(Repo, Option<RepoLayer>)>, (u8, String)> {
    let Some(repo_args) = &args.repo else {
        return Ok(None);
    };
    let invalid = |message: String| (EXIT_INVALID_INPUT, message);
    let git =
        Git::open(&repo_args.dir).map_err(|e| invalid(format!("invalid input: `--repo`: {e}")))?;
    let repo = Repo::resolve(git, &repo_args.base, &repo_args.head)
        .map_err(|e| invalid(format!("invalid input: {e}")))?;
    let Some(path) = &repo_args.config_path else {
        return Ok(Some((repo, None)));
    };
    let layer = operator
        .read_repo(&repo, path, repo_args.pull_request)
        .map_err(|e| invalid(format!("invalid config: {e}")))?;
    let (side, commit) = match layer.side() {
        RepoConfigSource::Base => ("base", repo.base()),
        RepoConfigSource::Head => ("PR head", repo.head()),
    };
    let text = if layer.has_file() {
        format!("repo config `{path}` comes from the {side} commit {commit}")
    } else {
        format!("the {side} commit {commit} has no `{path}`, so the run has no repo config")
    };
    say(log, secrets, "bytemark-review: ", &text);
    Ok(Some((repo, Some(layer))))
}

/// What a finished review wrote.
enum Wrote {
    Files,
    /// No sink is on, so the review wrote nothing.
    Nothing,
}

/// Collects the harness's own private paths that the shell sandbox must never mount or expose:
/// the output directory, the operator layer's files, the custom catalogs it declares
/// (`catalog_paths`, as resolved for loading), and an explicit `--attempt-summary` target.
fn harness_private_paths(args: &Args, catalog_paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = vec![args.out_dir.clone()];
    if let Some(path) = &args.config.operator_file {
        paths.push(path.clone());
    }
    if let Some(path) = &args.config.action_inputs {
        paths.push(path.clone());
    }
    paths.extend(catalog_paths.iter().cloned());
    if let Some(path) = &args.attempt_summary {
        paths.push(path.clone());
    }
    #[cfg(feature = "test-provider")]
    {
        if let Some(path) = &args.fake.answer {
            paths.push(path.clone());
        }
        if let Some(path) = &args.fake.script {
            paths.push(path.clone());
        }
        if let Some(path) = &args.fake.events {
            paths.push(path.clone());
        }
    }
    paths
}

/// Runs one review with the operator layer already read and `secrets` already holding explicit
/// and built-in catalog credentials. The run-time budget counts from `run_started`, the start of
/// the CLI, so setup time is part of it for the shell sandbox and the review alike. Updates `secrets_slot` (and the panic hook when requested) as
/// custom catalog defaults and origin credentials resolve, so every line from here through `main`
/// is redacted.
fn run(
    args: &Args,
    mut operator: config::Operator,
    run_started: Instant,
    log: &mut dyn Write,
    secrets_slot: &mut Arc<Secrets>,
    update_panic_hook: bool,
) -> Result<Wrote, (u8, String)> {
    let invalid = |message: String| (EXIT_INVALID_INPUT, message);
    // Load every readable custom catalog and register all discovered credentials before any error
    // or output check can print a path or a diagnostic that holds a custom-catalog credential.
    // The kernel hides operator and catalog error details while that discovery is incomplete.
    let catalogs = operator.load_catalogs();
    let catalog_paths = catalogs.paths;
    let custom_rows = catalogs.rows;
    // Resolve effective credentials across operator providers and all loaded catalog rows
    // (built-in and custom) before operator or catalog errors, output checks, plugin setup
    // warnings, repo reads or config printing.
    let catalog_rows: Vec<CatalogRow> = built_in_catalog_rows()
        .into_iter()
        .chain(custom_rows.iter().cloned())
        .collect();
    let pre_catalog = ModelCatalog::with_all_formats(catalog_rows.iter().cloned());
    let mut redacted_envs = operator.effective_credential_envs(&pre_catalog);
    // Redact the credential that every loaded catalog row names, even when no `providers` entry
    // configures the row's origin. This adds redaction only: the credential a request sends still
    // comes from the operator's `providers` bindings.
    redacted_envs.extend(
        catalog_rows
            .iter()
            .filter_map(|row| row.credential_env.clone())
            .filter_map(|name| EnvName::try_from(name).ok()),
    );
    // Add to the store that `main` built, so the GitHub token variables are read only once.
    *secrets_slot = Arc::new(
        (**secrets_slot)
            .clone()
            .with_values(credential_values(&redacted_envs)),
    );
    if update_panic_hook {
        install_panic_hook(Arc::clone(secrets_slot));
    }
    // Stop on an operator read or parse error, or a catalog that failed to load, before plugin
    // setup or output checks can print other paths.
    operator
        .check()
        .map_err(|e| invalid(format!("invalid config: {e}")))?;
    // Refuse a reused output directory before the review starts, so a failed run cannot leave
    // an earlier review's files looking like its own.
    plugin_json_file::check_fresh(&args.out_dir)
        .map_err(|e| invalid(format!("invalid input or config: {}", e.message())))?;

    let setup = setup(args, secrets_slot, custom_rows).map_err(invalid)?;
    let repo = read_repo(args, &operator, log, secrets_slot)?;
    let model_catalog = build_model_catalog(args, &setup.registry);
    // Every credential variable named so far: the operator layer's bindings from both sources and
    // the credential each loaded catalog row names. The shell sandbox never takes a value from one.
    let credential_envs: Vec<String> = redacted_envs
        .iter()
        .map(|name| name.as_str().to_string())
        .collect();
    let config = operator
        .merge(
            &plugin_ids(&setup.registry),
            &model_catalog,
            repo.as_ref().and_then(|(_, layer)| layer.clone()),
        )
        .map_err(|e| invalid(format!("invalid config: {e}")))?;
    let bound_secrets = bind_origin_credentials(secrets_slot, &config, &model_catalog);
    *secrets_slot = Arc::new(bound_secrets);
    if update_panic_hook {
        install_panic_hook(Arc::clone(secrets_slot));
    }
    // After the origin binding, so a granted value that holds any credential in the store,
    // including a catalog row's, is refused.
    let granted_env = config
        .granted_env(|name| std::env::var_os(name), secrets_slot)
        .map_err(|e| invalid(format!("invalid config: {e}")))?;
    print_config(log, secrets_slot, &config, &setup.registry);
    let selected_tier = args.tier.as_deref().or_else(|| {
        config
            .chains
            .keys()
            .any(|t| t.as_str() == "default")
            .then_some("default")
    });
    let resolved_chain = if let Some(tier) = selected_tier {
        let (chain, warnings) = config
            .resolve_chain(tier, &model_catalog, |env| {
                std::env::var(env).is_ok_and(|v| !v.is_empty())
            })
            .map_err(|e| invalid(format!("invalid config: {e}")))?;
        for warning in warnings {
            say(log, secrets_slot, "bytemark-review: warning: ", &warning);
        }
        Some(chain)
    } else {
        None
    };
    let mut registry = review_kernel::active(setup.registry, &config);
    if !observers_on(args) {
        registry.retain(|e| e.config_kind() != Some(PluginKind::Observers));
    }
    let effective_bounds = config.effective_output_bounds();
    // One deadline for the whole run: the shell sandbox and the review both stop at it.
    let run_deadline = run_started.checked_add(config.run_time.value.as_std());
    let sandbox_config = args.repo.as_ref().map(|repo_args| {
        let shell_bound = effective_bounds
            .get(plugin_shell::ID)
            .copied()
            .unwrap_or(config::DEFAULT_OUTPUT_BOUND);
        let sandbox_config = SandboxConfig::new(&repo_args.dir, credential_envs.iter().cloned())
            .with_timeouts(
                config.shell.command_timeout.value.as_std(),
                config.shell.max_command_timeout.value.as_std(),
            )
            .with_output_bound(shell_bound)
            .with_harness_private_paths(harness_private_paths(args, &catalog_paths))
            .with_extra_env(granted_env);
        match run_deadline {
            Some(deadline) => sandbox_config.with_run_deadline(deadline),
            None => sandbox_config,
        }
    });
    let sandbox: Option<Arc<dyn SandboxExec>> =
        review_kernel::prepare_shell_sandbox(&mut registry, sandbox_config, secrets_slot, log)
            .ok()
            .flatten()
            .map(|s| s as Arc<dyn SandboxExec>);
    let wrote = if registry
        .iter()
        .any(|e| e.id() == Some(plugin_json_file::ID))
    {
        Wrote::Files
    } else {
        Wrote::Nothing
    };
    let mut host = Host::load_with_sandbox(registry, sandbox)
        .map_err(|e| invalid(format!("cannot load the plugins: {e}")))?
        .with_secrets((**secrets_slot).clone())
        .with_grants(config.grants())
        .with_shell_config(&config)
        .with_output_bounds(effective_bounds)
        .with_retry_limits(config.retry_limits())
        .with_run_time(config.run_time.value.as_std());
    if let Some(deadline) = run_deadline {
        host = host.with_run_deadline(deadline);
    }
    if let Some((repo, layer)) = &repo {
        let side = layer
            .as_ref()
            .map_or(RepoConfigSource::Base, RepoLayer::side);
        host = host.with_repo(repo, side);
    }
    let reviewed_head = repo.as_ref().map(|(r, _)| r.head().as_str());
    if let Some(github_pr) = open_github_pr(args, reviewed_head, secrets_slot)
        .map_err(|e| invalid(format!("invalid input: {e}")))?
    {
        host = host.with_github_pr(github_pr);
    }
    let outcome = if let Some(chain) = &resolved_chain {
        host.review_chain(
            chain,
            args.provider.as_deref(),
            &setup.request,
            &args.out_dir,
        )
    } else {
        let provider = args
            .provider
            .as_deref()
            .expect("parse_args requires --provider or --tier");
        host.review(provider, &setup.request, &args.out_dir)
    };
    let summary_target = args.attempt_summary.clone().or_else(|| {
        std::env::var_os("GITHUB_STEP_SUMMARY")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });
    if let Some(target) = summary_target
        && let Some(table) = host.attempt_summary_markdown()
        && let Err(reason) = append_attempt_summary(&target, &args.out_dir, outcome.is_ok(), &table)
    {
        say(
            log,
            secrets_slot,
            "bytemark-review: warning: ",
            &format!(
                "could not write attempt summary to {}: {reason}",
                target.display()
            ),
        );
    }
    match outcome {
        Ok(_) => Ok(wrote),
        Err(e @ RunError::UnknownProvider(_))
        | Err(
            e @ RunError::Plugin {
                error: PluginError::Config(_),
                ..
            },
        ) => Err(invalid(format!("invalid input or config: {e}"))),
        Err(e) => Err((EXIT_REVIEW_FAILED, format!("the review failed: {e}"))),
    }
}

/// Prints a panic's message and place with the kernel's secrets removed, in place of the
/// default hook, which would print the message as it is.
fn install_panic_hook(secrets: Arc<Secrets>) {
    std::panic::set_hook(Box::new(move |info| {
        let message = review_kernel::panic_message(info.payload());
        let place = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let (message, _) = clean_text(&secrets, &escape(message), EVENT_TEXT_LIMIT_BYTES);
        let _ = writeln!(
            io::stderr(),
            "bytemark-review: internal error{place}: {message}"
        );
    }));
}

/// Let file writes report the process size limit as an ordinary I/O error. Otherwise
/// SIGXFSZ can terminate a valid review when just the job log or an observer file fills up.
#[cfg(unix)]
fn handle_file_size_limit() {
    // A caught signal resets to the default on exec, so child programs keep their own policy.
    extern "C" fn on_limit(_: libc::c_int) {}
    // SAFETY: At startup the binary owns signal setup. The handler has the C signal
    // signature, lives for the whole process and performs no operations.
    unsafe {
        libc::signal(libc::SIGXFSZ, on_limit as *const () as libc::sighandler_t);
    }
}

fn main() -> ExitCode {
    // The run-time budget covers the whole CLI run, setup included.
    let run_started = Instant::now();
    #[cfg(unix)]
    handle_file_size_limit();
    // Until the arguments name the operator layer, only the planted test key is known.
    let early = Arc::new(secrets(&[], false));
    install_panic_hook(Arc::clone(&early));
    // A closed log stream must not change the status of the review.
    let args = match parse_args(std::env::args_os().skip(1)) {
        Ok(Parsed::Run(args)) => args,
        Ok(Parsed::Help) => {
            let _ = writeln!(io::stdout(), "{}", usage());
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            say(&mut io::stderr(), &early, "bytemark-review: ", &message);
            let _ = writeln!(io::stderr(), "\n{}", usage());
            return ExitCode::from(EXIT_INVALID_INPUT);
        }
    };
    // The bindings come before any plugin, test file or repo config is read, so every later
    // line, panic and event can be redacted. Include built-in catalog defaults immediately.
    let operator = config::read_operator(&args.config);
    let built_in_catalog = ModelCatalog::with_all_formats(built_in_catalog_rows());
    let mut secrets = Arc::new(secrets(
        &operator.effective_credential_envs(&built_in_catalog),
        has_github_context(&args),
    ));
    install_panic_hook(Arc::clone(&secrets));
    match run(
        &args,
        operator,
        run_started,
        &mut io::stderr(),
        &mut secrets,
        true,
    ) {
        Ok(Wrote::Files) => {
            let text = format!(
                "wrote {} and {}",
                args.out_dir.join(plugin_json_file::RESULT_FILE).display(),
                args.out_dir.join(plugin_json_file::BODY_FILE).display()
            );
            say(&mut io::stdout(), &secrets, "bytemark-review: ", &text);
            ExitCode::SUCCESS
        }
        Ok(Wrote::Nothing) => {
            say(
                &mut io::stdout(),
                &secrets,
                "bytemark-review: ",
                "the review finished, but no sink is on, so it wrote no file",
            );
            ExitCode::SUCCESS
        }
        Err((code, message)) => {
            // Plugin messages can quote a secret, so the error passes the secret store too.
            say(&mut io::stderr(), &secrets, "bytemark-review: ", &message);
            ExitCode::from(code)
        }
    }
}

#[cfg(all(test, feature = "test-provider"))]
mod pr_context_prompt_tests {
    use std::sync::Mutex;

    use plugin_api::{
        API_VERSION, BoxFuture, Manifest, Plugin, Provider, ProviderCtx, Response, SendError,
    };

    use super::*;

    struct CapturingProvider {
        manifest: Manifest,
        prompts: Arc<Mutex<Vec<String>>>,
    }

    impl Plugin for CapturingProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Provider for CapturingProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.prompts.lock().unwrap().push(req.prompt.clone());
            Box::pin(async {
                Ok(Response::new(
                    "## Summary\nOk.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n",
                ))
            })
        }
    }

    #[test]
    fn d4_pr_context_injects_diff_stats_merge_base_and_labels_into_request_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let repo_dir = root.join("repo");
        git_fixture::init(&repo_dir);
        let base = git_fixture::commit(&repo_dir, &[("src/app.rs", Some("fn a() {}\n"))], "base");
        let head = git_fixture::commit(
            &repo_dir,
            &[("src/app.rs", Some("fn a() {}\nfn b() {}\n"))],
            "head",
        );

        let git = Git::open(&repo_dir).unwrap();
        let repo = Repo::resolve(git, &base, &head).unwrap();

        let fx_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../plugins/github-pr/tests/fixtures");
        let gh = github_fixture::FixtureGitHubPr::open(&fx_dir).unwrap();

        let prompts = Arc::new(Mutex::new(Vec::new()));
        let mut registry = tools::built_in_tools();
        // No sandbox config, so this drops `shell` as a run without one does.
        review_kernel::prepare_shell_sandbox(
            &mut registry,
            None,
            &review_kernel::Secrets::default(),
            &mut std::io::sink(),
        )
        .unwrap();
        registry.push(Registered::new(
            Form::BuiltIn,
            PluginSlot::ContextPack(Box::new(plugin_pr_context::PrContextPack::new())),
        ));
        registry.push(Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(CapturingProvider {
                manifest: Manifest::new("capture", API_VERSION, []),
                prompts: Arc::clone(&prompts),
            })),
        ));

        let host = Host::load(registry)
            .unwrap()
            .with_repo(&repo, RepoConfigSource::Base)
            .with_github_pr(gh);
        host.review("capture", &Request::default(), &root.join("out"))
            .unwrap();

        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        let prompt = &prompts[0];
        assert!(
            prompt.contains(plugin_pr_context::UNTRUSTED_DATA_NOTICE),
            "{prompt}"
        );
        assert!(prompt.contains(&format!("merge_base: {base}")), "{prompt}");
        assert!(prompt.contains("1\t0\tsrc/app.rs"), "{prompt}");
        assert!(prompt.contains("labels: harness, enhancement"), "{prompt}");
    }
}

#[cfg(test)]
mod private_path_tests {
    //! FF-0003-10 for the private files that only the CLI knows: the custom catalogs that the
    //! operator layer declares and an explicit `--attempt-summary` target. These cases run the
    //! sandbox's workspace check without bubblewrap. `tests/sandbox.rs` runs setup with it.

    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use review_kernel::sandbox::{check_workspace_holds_no_protected_path, protected_paths};
    use review_kernel::{SetupError, SetupFailureKind};

    use super::*;

    const CATALOG: &str = "models:\n  - model: custom/model\n    wire-format: openai-chat\n    origin: https://custom.example.test\n    credential-env: REVIEW_TEST_ENV\n";

    /// The private paths of a run whose operator file loads `catalog` (as written in the file)
    /// and whose attempt summary goes to `summary`.
    fn private_paths(root: &Path, catalog: &str, summary: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let operator = root.join("operator/operator.yaml");
        fs::write(
            &operator,
            format!("version: 1\nplugins:\n  load:\n    - catalog: {catalog}\n"),
        )
        .unwrap();
        let argv = [
            OsString::from("--provider"),
            OsString::from("fake"),
            OsString::from("--operator-config"),
            operator.into_os_string(),
            OsString::from("--attempt-summary"),
            summary.as_os_str().to_os_string(),
            OsString::from("--out-dir"),
            root.join("out").into_os_string(),
        ];
        let Ok(Parsed::Run(args)) = parse_args(argv) else {
            panic!("the arguments parse");
        };
        let mut operator = config::read_operator(&args.config);
        let catalogs = operator.load_catalogs();
        assert_eq!(catalogs.rows.len(), 1, "the catalog loads");
        let private = harness_private_paths(&args, &catalogs.paths);
        (private, catalogs.paths)
    }

    fn workspace_check(checkout: &Path, private: &[PathBuf]) -> Result<(), SetupError> {
        let env = BTreeMap::<String, String>::new();
        let protected = protected_paths(&env, checkout, None, private);
        check_workspace_holds_no_protected_path(checkout, &protected, None)
    }

    #[test]
    fn a_catalog_or_attempt_summary_inside_the_checkout_is_a_protected_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let checkout = root.join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        fs::create_dir_all(root.join("operator")).unwrap();
        fs::write(checkout.join("models.yaml"), CATALOG).unwrap();
        fs::write(root.join("operator/models.yaml"), CATALOG).unwrap();
        fs::write(checkout.join("summary.md"), "an earlier summary\n").unwrap();
        let summary_outside = root.join("summary.md");

        // A catalog in the checkout, named relative to the operator file outside it.
        let (private, catalogs) = private_paths(&root, "../checkout/models.yaml", &summary_outside);
        assert_eq!(catalogs, [root.join("operator/../checkout/models.yaml")]);
        let err = workspace_check(&checkout, &private).expect_err("catalog in the checkout");
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");

        // An explicit attempt summary in the checkout, with the catalog outside it.
        let (private, _) = private_paths(&root, "models.yaml", &checkout.join("summary.md"));
        let err = workspace_check(&checkout, &private).expect_err("summary in the checkout");
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");

        // Every private file outside the checkout keeps the shell.
        let (private, catalogs) = private_paths(&root, "models.yaml", &summary_outside);
        assert_eq!(catalogs, [root.join("operator/models.yaml")]);
        assert!(private.contains(&summary_outside), "{private:?}");
        workspace_check(&checkout, &private).expect("no private file in the checkout");
    }
}

#[cfg(test)]
mod provider_dispatch_tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use plugin_api::{BoxFuture, HttpAuth, HttpRequest, HttpResponse, HttpTransport, WireFormat};

    use super::*;

    struct ScriptedTransport {
        origin: String,
        responses: Mutex<VecDeque<Result<HttpResponse, PluginError>>>,
        recorded: Arc<Mutex<Vec<HttpRequest>>>,
    }

    impl ScriptedTransport {
        fn new(
            origin: &str,
            responses: Vec<Result<HttpResponse, PluginError>>,
        ) -> (Arc<Self>, Arc<Mutex<Vec<HttpRequest>>>) {
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let transport = Arc::new(ScriptedTransport {
                origin: origin.to_string(),
                responses: Mutex::new(VecDeque::from(responses)),
                recorded: Arc::clone(&recorded),
            });
            (transport, recorded)
        }
    }

    impl HttpTransport for ScriptedTransport {
        fn origin(&self) -> &str {
            &self.origin
        }

        fn send<'a>(
            &'a self,
            request: HttpRequest,
        ) -> BoxFuture<'a, Result<HttpResponse, PluginError>> {
            self.recorded.lock().unwrap().push(request);
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(PluginError::Transient("unexpected extra request".into())));
            Box::pin(async move { next })
        }
    }

    #[test]
    fn host_review_chain_dispatches_all_three_wire_formats_with_no_fake_override() {
        let registry = vec![
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Provider(Box::new(
                    plugin_anthropic_messages::AnthropicMessagesProvider::new(),
                )),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Provider(Box::new(plugin_openai_chat::OpenAiChatProvider::new())),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Provider(Box::new(
                    plugin_openai_responses::OpenAiResponsesProvider::new(),
                )),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Guard(Box::new(plugin_budget::BudgetGuard::new())),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::FindingFilter(Box::new(plugin_schema::SchemaFilter::new())),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(plugin_json_file::JsonFileSink::new())),
            ),
        ];

        let formats = review_kernel::supported_wire_formats(&registry);
        for wf in WireFormat::ALL {
            assert!(formats.contains(&wf), "missing {wf}");
        }

        let (transport, recorded) = ScriptedTransport::new(
            "https://opencode.ai/inference",
            vec![
                Ok(HttpResponse::new(
                    401,
                    vec![],
                    br#"{"type":"error","error":{"type":"authentication_error","message":"bad key"}}"#
                        .to_vec(),
                )),
                Ok(HttpResponse::new(
                    429,
                    vec![("retry-after".into(), "73574".into())],
                    br#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"limit"}}"#
                        .to_vec(),
                )),
                Ok(HttpResponse::new(
                    200,
                    vec![],
                    br###"{"id":"resp_1","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"## Summary\nGood.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n"}]}],"usage":{"input_tokens":100,"output_tokens":20}}"###
                        .to_vec(),
                )),
            ],
        );

        let chain = vec![
            CatalogRow::new(
                "opencode/claude-sonnet-4-5#high",
                WireFormat::AnthropicMessages,
                "https://opencode.ai/inference",
            ),
            CatalogRow::new(
                "opencode/big-pickle",
                WireFormat::OpenAiChat,
                "https://opencode.ai/inference",
            )
            .with_quota_codes(["FreeUsageLimitError"]),
            CatalogRow::new(
                "opencode/gpt-5#medium",
                WireFormat::OpenAiResponses,
                "https://opencode.ai/inference",
            ),
        ];

        let out = tempfile::tempdir().unwrap();
        let out_dir = out.path().join("review");
        let host = Host::load(registry).unwrap().with_http_transport(transport);
        let result = host
            .review_chain(&chain, None, &Request::new("Review this PR."), &out_dir)
            .unwrap();
        assert_eq!(result.merge_risk, 1);
        assert!(out_dir.join(plugin_json_file::RESULT_FILE).is_file());
        assert!(out_dir.join(plugin_json_file::BODY_FILE).is_file());

        let sent = recorded.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].path, "/anthropic/v1/messages");
        assert_eq!(sent[0].auth, HttpAuth::XApiKey);
        assert_eq!(sent[1].path, "/openai/v1/chat/completions");
        assert_eq!(sent[1].auth, HttpAuth::Bearer);
        assert_eq!(sent[2].path, "/openai/v1/responses");
        assert_eq!(sent[2].auth, HttpAuth::Bearer);

        let attempts = host.last_attempts();
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[0].outcome, "auth");
        assert_eq!(attempts[1].outcome, "quota");
        assert_eq!(attempts[2].outcome, "ok");
    }

    #[test]
    fn host_review_chain_builds_kernel_transport_and_rejects_plain_http_origin() {
        let registry = vec![Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(plugin_openai_chat::OpenAiChatProvider::new())),
        )];
        let chain = vec![CatalogRow::new(
            "custom/insecure",
            WireFormat::OpenAiChat,
            "http://insecure.example.test",
        )];
        let out = tempfile::tempdir().unwrap();
        let host = Host::load(registry).unwrap();
        let err = host
            .review_chain(&chain, None, &Request::new("hi"), &out.path().join("out"))
            .unwrap_err();
        assert!(
            matches!(
                err,
                RunError::Plugin {
                    error: PluginError::Config(_),
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn known_builtin_and_catalog_quota_codes_move_immediately_even_with_should_retry_true() {
        let registry = || {
            vec![
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Provider(Box::new(plugin_openai_chat::OpenAiChatProvider::new())),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Provider(Box::new(
                        plugin_openai_responses::OpenAiResponsesProvider::new(),
                    )),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Guard(Box::new(plugin_budget::BudgetGuard::new())),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::FindingFilter(Box::new(plugin_schema::SchemaFilter::new())),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Sink(Box::new(plugin_json_file::JsonFileSink::new())),
                ),
            ]
        };

        let ok_resp = br###"{"id":"resp_ok","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"## Summary\nGood.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n"}]}],"usage":{"input_tokens":50,"output_tokens":10}}"###;

        // 1. Built-in insufficient_quota (NOT listed in row.quota_codes) with x-should-retry: true & retry-after: 0
        let (transport, recorded) = ScriptedTransport::new(
            "https://opencode.ai/inference",
            vec![
                Ok(HttpResponse::new(
                    429,
                    vec![
                        ("x-should-retry".into(), "true".into()),
                        ("retry-after".into(), "0".into()),
                    ],
                    br#"{"error":{"type":"insufficient_quota","code":"rate_limit_exceeded","message":"quota exceeded"}}"#
                        .to_vec(),
                )),
                Ok(HttpResponse::new(200, vec![], ok_resp.to_vec())),
            ],
        );
        let chain = vec![
            CatalogRow::new(
                "opencode/big-pickle",
                WireFormat::OpenAiChat,
                "https://opencode.ai/inference",
            ),
            CatalogRow::new(
                "opencode/gpt-5",
                WireFormat::OpenAiResponses,
                "https://opencode.ai/inference",
            ),
        ];
        let out = tempfile::tempdir().unwrap();
        let host = Host::load(registry())
            .unwrap()
            .with_http_transport(transport);
        let result = host
            .review_chain(
                &chain,
                None,
                &Request::new("Review"),
                &out.path().join("r1"),
            )
            .unwrap();
        assert_eq!(result.merge_risk, 1);
        let sent = recorded.lock().unwrap();
        assert_eq!(sent.len(), 2, "must move immediately without resending");
        assert_eq!(sent[0].path, "/openai/v1/chat/completions");
        assert_eq!(sent[1].path, "/openai/v1/responses");
        let attempts = host.last_attempts();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].outcome, "quota");
        assert_eq!(attempts[0].moved_to.as_deref(), Some("opencode/gpt-5"));

        // 2. Catalog quota code (FreeUsageLimitError) with x-should-retry: true & retry-after: 0
        let (transport, recorded) = ScriptedTransport::new(
            "https://opencode.ai/inference",
            vec![
                Ok(HttpResponse::new(
                    429,
                    vec![
                        ("x-should-retry".into(), "true".into()),
                        ("retry-after".into(), "0".into()),
                    ],
                    br#"{"error":{"type":"FreeUsageLimitError","message":"limit reached"}}"#
                        .to_vec(),
                )),
                Ok(HttpResponse::new(200, vec![], ok_resp.to_vec())),
            ],
        );
        let chain = vec![
            CatalogRow::new(
                "opencode/big-pickle",
                WireFormat::OpenAiChat,
                "https://opencode.ai/inference",
            )
            .with_quota_codes(["FreeUsageLimitError"]),
            CatalogRow::new(
                "opencode/gpt-5",
                WireFormat::OpenAiResponses,
                "https://opencode.ai/inference",
            ),
        ];
        let host = Host::load(registry())
            .unwrap()
            .with_http_transport(transport);
        let result = host
            .review_chain(
                &chain,
                None,
                &Request::new("Review"),
                &out.path().join("r2"),
            )
            .unwrap();
        assert_eq!(result.merge_risk, 1);
        let sent = recorded.lock().unwrap();
        assert_eq!(sent.len(), 2, "catalog quota code must not resend");
        assert_eq!(host.last_attempts()[0].outcome, "quota");
    }

    #[test]
    fn inline_http_200_errors_honor_should_retry_false_and_retry_after_over_ceiling() {
        let ok_resp = br###"{"id":"resp_ok","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"## Summary\nGood.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n"}]}],"usage":{"input_tokens":10,"output_tokens":5}}"###;

        let formats = [
            (
                "anthropic-messages",
                WireFormat::AnthropicMessages,
                br#"{"type":"error","error":{"type":"server_error","message":"busy"}}"#.as_slice(),
            ),
            (
                "openai-chat",
                WireFormat::OpenAiChat,
                br#"{"error":{"type":"server_error","message":"busy"}}"#.as_slice(),
            ),
            (
                "openai-responses",
                WireFormat::OpenAiResponses,
                br#"{"error":{"type":"server_error","message":"busy"}}"#.as_slice(),
            ),
        ];

        for (label, wf, inline_err) in formats {
            for (hdr_label, headers) in [
                (
                    "x-should-retry: false",
                    vec![("x-should-retry".into(), "false".into())],
                ),
                (
                    "retry-after: 120",
                    vec![("retry-after".into(), "120".into())],
                ),
            ] {
                let registry = vec![
                    Registered::new(
                        Form::BuiltIn,
                        PluginSlot::Provider(Box::new(
                            plugin_anthropic_messages::AnthropicMessagesProvider::new(),
                        )),
                    ),
                    Registered::new(
                        Form::BuiltIn,
                        PluginSlot::Provider(Box::new(
                            plugin_openai_chat::OpenAiChatProvider::new(),
                        )),
                    ),
                    Registered::new(
                        Form::BuiltIn,
                        PluginSlot::Provider(Box::new(
                            plugin_openai_responses::OpenAiResponsesProvider::new(),
                        )),
                    ),
                    Registered::new(
                        Form::BuiltIn,
                        PluginSlot::Guard(Box::new(plugin_budget::BudgetGuard::new())),
                    ),
                    Registered::new(
                        Form::BuiltIn,
                        PluginSlot::FindingFilter(Box::new(plugin_schema::SchemaFilter::new())),
                    ),
                    Registered::new(
                        Form::BuiltIn,
                        PluginSlot::Sink(Box::new(plugin_json_file::JsonFileSink::new())),
                    ),
                ];
                let (transport, recorded) = ScriptedTransport::new(
                    "https://opencode.ai/inference",
                    vec![
                        Ok(HttpResponse::new(200, headers, inline_err.to_vec())),
                        Ok(HttpResponse::new(200, vec![], ok_resp.to_vec())),
                    ],
                );
                let chain = vec![
                    CatalogRow::new("opencode/m1", wf, "https://opencode.ai/inference"),
                    CatalogRow::new(
                        "opencode/m2",
                        WireFormat::OpenAiResponses,
                        "https://opencode.ai/inference",
                    ),
                ];
                let out = tempfile::tempdir().unwrap();
                let host = Host::load(registry).unwrap().with_http_transport(transport);
                host.review_chain(
                    &chain,
                    None,
                    &Request::new("Review"),
                    &out.path().join("out"),
                )
                .unwrap_or_else(|e| panic!("{label} + {hdr_label}: {e}"));
                assert_eq!(
                    recorded.lock().unwrap().len(),
                    2,
                    "{label} + {hdr_label}: expected immediate move without resend"
                );
            }
        }
    }

    #[test]
    fn incomplete_tool_calls_dispatch_zero_tools_across_all_three_formats() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingTool {
            manifest: plugin_api::Manifest,
            calls: Arc<AtomicUsize>,
        }

        impl plugin_api::Plugin for CountingTool {
            fn manifest(&self) -> &plugin_api::Manifest {
                &self.manifest
            }
        }

        impl plugin_api::Tool for CountingTool {
            fn call<'a>(
                &'a self,
                _ctx: &'a plugin_api::ToolCtx,
                _call: &'a plugin_api::ToolCall,
            ) -> BoxFuture<'a, Result<plugin_api::ToolOutput, PluginError>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(plugin_api::ToolOutput::ok("ran")) })
            }
        }

        let cases = [
            (
                "anthropic-messages",
                WireFormat::AnthropicMessages,
                br#"{"stop_reason":"max_tokens","content":[{"type":"tool_use","id":"c1","name":"read","input":{"path":"a.rs"}},{"type":"tool_use","id":"c2","name":"read"}],"usage":{"input_tokens":10,"output_tokens":3}}"#.as_slice(),
            ),
            (
                "openai-chat",
                WireFormat::OpenAiChat,
                br#"{"choices":[{"finish_reason":"length","message":{"tool_calls":[{"id":"c1","function":{"name":"read","arguments":"{\"path\":\"a.rs\"}"}},{"id":"c2","function":{"name":"read","arguments":"{"}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":3}}"#.as_slice(),
            ),
            (
                "openai-responses",
                WireFormat::OpenAiResponses,
                br#"{"status":"in_progress","output":[{"type":"function_call","call_id":"c1","name":"read","arguments":"{\"path\":\"a.rs\"}"},{"type":"function_call","call_id":"c2","name":"read","arguments":"{"}],"usage":{"input_tokens":10,"output_tokens":3}}"#.as_slice(),
            ),
        ];

        for (label, wf, body) in cases {
            let calls = Arc::new(AtomicUsize::new(0));
            let registry = vec![
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Tool(Box::new(CountingTool {
                        manifest: plugin_api::Manifest::new("read", plugin_api::API_VERSION, []),
                        calls: Arc::clone(&calls),
                    })),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Provider(Box::new(
                        plugin_anthropic_messages::AnthropicMessagesProvider::new(),
                    )),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Provider(Box::new(plugin_openai_chat::OpenAiChatProvider::new())),
                ),
                Registered::new(
                    Form::BuiltIn,
                    PluginSlot::Provider(Box::new(
                        plugin_openai_responses::OpenAiResponsesProvider::new(),
                    )),
                ),
            ];
            let (transport, _) = ScriptedTransport::new(
                "https://api.example.test",
                vec![Ok(HttpResponse::new(
                    200,
                    vec![("x-should-retry".into(), "false".into())],
                    body.to_vec(),
                ))],
            );
            let chain = vec![CatalogRow::new("custom/m", wf, "https://api.example.test")];
            let out = tempfile::tempdir().unwrap();
            let host = Host::load(registry).unwrap().with_http_transport(transport);
            let err = host
                .review_chain(
                    &chain,
                    None,
                    &Request::new("Review"),
                    &out.path().join("out"),
                )
                .unwrap_err();
            assert!(
                matches!(err, RunError::AllModelsFailed { tried: 1, .. }),
                "{label}: expected AllModelsFailed, got {err:?}"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "{label}: incomplete turn must dispatch zero tools"
            );
            let attempts = host.last_attempts();
            assert_eq!(attempts[0].outcome, "transient", "{label}");
            assert_eq!(attempts[0].input_tokens, Some(10), "{label}");
            assert_eq!(attempts[0].output_tokens, Some(3), "{label}");
        }
    }

    #[test]
    fn anthropic_cached_input_tokens_trip_budget_guard_before_next_turn() {
        let registry = vec![
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Tool(Box::new(plugin_read::ReadTool::new())),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Provider(Box::new(
                    plugin_anthropic_messages::AnthropicMessagesProvider::new(),
                )),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Guard(Box::new(plugin_budget::BudgetGuard::new())),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::FindingFilter(Box::new(plugin_schema::SchemaFilter::new())),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(plugin_json_file::JsonFileSink::new())),
            ),
        ];

        // Turn 1 uses 10 uncached + 80 cache_creation + 500 cache_read = 590 input tokens (+ 3 output = 593 total).
        // With a token_limit of 200 (between 10 and 590), BudgetGuard MUST refuse Turn 2.
        let turn1 = br#"{"id":"msg_1","type":"message","role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"t1","name":"read","input":{"path":"README.md"}}],"usage":{"input_tokens":10,"output_tokens":3,"cache_creation_input_tokens":80,"cache_read_input_tokens":500}}"#;
        let (transport, recorded) = ScriptedTransport::new(
            "https://api.anthropic.com",
            vec![Ok(HttpResponse::new(200, vec![], turn1.to_vec()))],
        );
        let chain = vec![CatalogRow::new(
            "anthropic/claude-sonnet-4-5",
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com",
        )];
        let out = tempfile::tempdir().unwrap();
        let host = Host::load(registry)
            .unwrap()
            .with_token_limit(Some(200))
            .with_http_transport(transport);
        let err = host
            .review_chain(
                &chain,
                None,
                &Request::new("Review"),
                &out.path().join("out"),
            )
            .unwrap_err();
        assert!(
            matches!(err, RunError::BudgetSpent(ref reason) if reason.contains("token")),
            "expected token budget refusal on turn 2, got {err:?}"
        );
        assert_eq!(recorded.lock().unwrap().len(), 1);
    }

    #[test]
    fn real_setup_passes_enabled_tool_schemas_and_omits_disabled_tools() {
        let dir = tempfile::tempdir().unwrap();
        let operator = dir.path().join("operator.yaml");
        fs::write(
            &operator,
            "version: 1\nplugins:\n  tools:\n    disable: [grep]\n",
        )
        .unwrap();
        let args = Args {
            out_dir: dir.path().join("out"),
            provider: None,
            tier: Some("default".to_string()),
            attempt_summary: None,
            config: Sources {
                operator_file: Some(operator),
                ..Sources::default()
            },
            repo: None,
            github: None,
            #[cfg(feature = "test-provider")]
            fake: FakeArgs {
                answer: None,
                script: None,
                events: None,
                observers: Some("none".to_string()),
                github_fixture: None,
            },
        };
        let setup_out = setup(&args, &Secrets::default(), vec![]).unwrap();
        let model_catalog = build_model_catalog(&args, &setup_out.registry);
        let config = config::load(
            &args.config,
            None,
            &plugin_ids(&setup_out.registry),
            &model_catalog,
        )
        .config
        .unwrap();
        let mut registry = review_kernel::active(setup_out.registry, &config);
        review_kernel::prepare_shell_sandbox(
            &mut registry,
            None,
            &Secrets::default(),
            &mut io::sink(),
        )
        .unwrap();

        let ok_resp = br###"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"## Summary\nGood.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n"}}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"###;
        let (transport, recorded) = ScriptedTransport::new(
            "https://api.openai.com",
            vec![Ok(HttpResponse::new(200, vec![], ok_resp.to_vec()))],
        );
        let chain = vec![CatalogRow::new(
            "openai/gpt-4.1",
            WireFormat::OpenAiChat,
            "https://api.openai.com",
        )];
        let host = Host::load(registry).unwrap().with_http_transport(transport);
        host.review_chain(&chain, None, &setup_out.request, &args.out_dir)
            .unwrap();

        let sent = recorded.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
        let tools = body["tools"].as_array().expect("tools array in request");
        let read_tool = tools
            .iter()
            .find(|t| t["function"]["name"] == "read")
            .expect("enabled `read` tool must appear in live provider request");
        assert_eq!(read_tool["function"]["parameters"]["type"], "object");
        assert!(
            read_tool["function"]["parameters"]["properties"]["path"].is_object(),
            "read tool schema must carry `path` property: {read_tool}"
        );
        assert!(
            !tools.iter().any(|t| t["function"]["name"] == "grep"),
            "disabled `grep` tool must be absent from live provider request"
        );
    }
}
