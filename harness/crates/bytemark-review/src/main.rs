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

#[cfg(all(test, feature = "test-provider"))]
mod registry_matrix;

#[cfg(all(test, feature = "test-provider"))]
#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use plugin_api::{EVENT_TEXT_LIMIT_BYTES, Form, PluginError, Request};
use review_kernel::config::{
    self, Catalog, Config, EnvName, PluginKind, PullRequest, RepoConfigSource, RepoLayer, Sources,
    escape,
};
use review_kernel::git::RepoPath;
use review_kernel::{Git, Host, PluginSlot, Registered, Repo, RunError, Secrets, clean_text};

const EXIT_REVIEW_FAILED: u8 = 1;
const EXIT_INVALID_INPUT: u8 = 2;

fn usage() -> String {
    let fake = if cfg!(feature = "test-provider") {
        "\n\x20                      [--fake-answer <file> | --fake-script <file>] [--fake-events <file>]\n\x20                      [--fake-observers <mode>]"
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
         \x20 The fake provider's key comes from BYTEMARK_FAKE_PROVIDER_KEY, if set.\n"
    } else {
        ""
    };
    format!(
        "Usage: bytemark-review --out-dir <dir> --provider <id> [--operator-config <file>]\n\
         \x20                      [--action-inputs <file>]\n\
         \x20                      [--repo <dir> --base <rev> --head <rev> [--repo-config <path>]\n\
         \x20                       [--pr-author <trust>] [--pr-from <origin>]]{fake}\n\n\
         Runs one review and writes <dir>/result.json and <dir>/review-body.md.\n\
         <dir> may exist, but it must not hold either file yet.\n\n\
         Options:\n\
         \x20 --out-dir <dir>       Where to write the result and the review body.\n\
         \x20 --provider <id>       The provider plugin to send the review to.\n\
         \x20 --operator-config <file>\n\
         \x20                       The operator's review.yaml. It wins over the Action inputs.\n\
         \x20 --action-inputs <file>\n\
         \x20                       The review.yaml that the ByteMark Action writes from its inputs.\n\
         \x20 --repo <dir>          The repository under review. Git reads it and runs none of its code.\n\
         \x20 --base <rev>          The base commit. Repo config loads from it.\n\
         \x20 --head <rev>          The PR head commit.\n\
         \x20 --repo-config <path>  The path of the repo's review.yaml inside the repository. It\n\
         \x20                       loads from the base commit, or from the PR head when the\n\
         \x20                       operator sets `repo-config-source: head` and the PR is from a\n\
         \x20                       trusted author in the same repository.\n\
         \x20 --pr-author <trust>   trusted or untrusted. The default is untrusted.\n\
         \x20 --pr-from <origin>    same-repo or fork. The default is fork.\n\
         {fake_option}\
         \x20 -h, --help            Print this help.\n\n\
         Exit status: 0 when the review is written, 1 when the review fails, 2 for invalid input or config."
    )
}

struct Args {
    out_dir: PathBuf,
    provider: String,
    config: Sources,
    repo: Option<RepoArgs>,
    #[cfg(feature = "test-provider")]
    fake: FakeArgs,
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
}

enum Parsed {
    Run(Box<Args>),
    Help,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Parsed, String> {
    let mut out_dir = None;
    let mut provider = None;
    let mut operator_config = None;
    let mut action_inputs = None;
    let mut repo_config = None;
    let mut repo = None;
    let mut base = None;
    let mut head = None;
    let mut pr_author = None;
    let mut pr_from = None;
    let mut fake_answer = None;
    let mut fake_script = None;
    let mut fake_events = None;
    let mut fake_observers = None;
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
            "--operator-config" => &mut operator_config,
            "--action-inputs" => &mut action_inputs,
            "--repo-config" => &mut repo_config,
            "--repo" => &mut repo,
            "--base" => &mut base,
            "--head" => &mut head,
            "--pr-author" => &mut pr_author,
            "--pr-from" => &mut pr_from,
            "--fake-answer" if cfg!(feature = "test-provider") => &mut fake_answer,
            "--fake-script" if cfg!(feature = "test-provider") => &mut fake_script,
            "--fake-events" if cfg!(feature = "test-provider") => &mut fake_events,
            "--fake-observers" if cfg!(feature = "test-provider") => &mut fake_observers,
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
        .ok_or("`--provider` is required")?
        .into_string()
        .map_err(|_| "provider id is not valid UTF-8")?;
    let repo = parse_repo(repo, base, head, repo_config, pr_author, pr_from)?;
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
        }
    };
    #[cfg(not(feature = "test-provider"))]
    let _ = (fake_answer, fake_script, fake_events, fake_observers);
    Ok(Parsed::Run(Box::new(Args {
        out_dir: out_dir.ok_or("`--out-dir` is required")?.into(),
        provider,
        config: Sources {
            operator_file: operator_config.map(PathBuf::from),
            action_inputs: action_inputs.map(PathBuf::from),
        },
        repo,
        #[cfg(feature = "test-provider")]
        fake,
    })))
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
fn setup(args: &Args, secrets: &Secrets) -> Result<Setup, String> {
    let mut setup = Setup {
        registry: vec![
            Registered::new(
                Form::BuiltIn,
                PluginSlot::FindingFilter(Box::new(plugin_schema::SchemaFilter::new())),
            ),
            Registered::new(
                Form::BuiltIn,
                PluginSlot::Sink(Box::new(plugin_json_file::JsonFileSink::new())),
            ),
        ],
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

/// The secret values that the kernel holds: the value of each credential variable that the
/// operator layer binds, from both of its sources, and in a `test-provider` build the fake
/// provider's planted key. Only those trusted names are read: repo config never names a
/// variable to read. Each value is held as is and with its control characters escaped, because a
/// log line escapes them before it is printed.
fn secrets(credential_envs: &[EnvName]) -> Secrets {
    let bound = credential_envs
        .iter()
        .filter_map(|name| std::env::var(name.as_str()).ok());
    Secrets::new(
        bound
            .chain(planted_key())
            .flat_map(|value| [escape(&value), value]),
    )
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
const RESERVED: &[(PluginKind, &[&str])] = &[
    (
        PluginKind::Tools,
        &[
            "read",
            "grep",
            "find",
            "diff",
            "git-log",
            "git-blame",
            "github-pr",
            "jq",
            "shell",
        ],
    ),
    (PluginKind::ContextPacks, &["pr-context"]),
    (PluginKind::Guards, &["budget"]),
    (PluginKind::Filters, &["in-diff"]),
];

/// The plugins that the built-in defaults require. Nothing can disable them.
const REQUIRED: &[(PluginKind, &str)] = &[
    (PluginKind::Guards, "budget"),
    (PluginKind::Filters, "schema"),
];

/// The plugin ids that config may name: each registered plugin with a `plugins` block, and the
/// reserved v1 ids. The defaults, the id checks, `active` and FF-0003-7 all read it.
fn catalog(registry: &[Registered]) -> Catalog {
    let mut catalog = Catalog::default();
    for entry in registry {
        if let Some((kind, id)) = entry.config_kind().zip(entry.id()) {
            catalog.add(kind, id);
        }
    }
    for (kind, ids) in RESERVED {
        for id in *ids {
            catalog.add(*kind, id);
        }
    }
    for (kind, id) in REQUIRED {
        catalog.require(*kind, id);
    }
    catalog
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

/// Runs one review with the operator layer already read and `secrets` already known, so every
/// line from here on is redacted.
fn run(
    args: &Args,
    operator: config::Operator,
    log: &mut dyn Write,
    secrets: &Secrets,
) -> Result<Wrote, (u8, String)> {
    let invalid = |message: String| (EXIT_INVALID_INPUT, message);
    // Stop on an operator read or parse error before plugin setup or output checks can print
    // other paths.
    operator
        .check()
        .map_err(|e| invalid(format!("invalid config: {e}")))?;
    // Refuse a reused output directory before the review starts, so a failed run cannot leave
    // an earlier review's files looking like its own.
    plugin_json_file::check_fresh(&args.out_dir)
        .map_err(|e| invalid(format!("invalid input or config: {}", e.message())))?;
    let setup = setup(args, secrets).map_err(invalid)?;
    let repo = read_repo(args, &operator, log, secrets)?;
    let config = operator
        .merge(
            &catalog(&setup.registry),
            repo.as_ref().and_then(|(_, layer)| layer.clone()),
        )
        .map_err(|e| invalid(format!("invalid config: {e}")))?;
    print_config(log, secrets, &config, &setup.registry);
    let mut registry = review_kernel::active(setup.registry, &config);
    if !observers_on(args) {
        registry.retain(|e| e.config_kind() != Some(PluginKind::Observers));
    }
    let wrote = if registry
        .iter()
        .any(|e| e.id() == Some(plugin_json_file::ID))
    {
        Wrote::Files
    } else {
        Wrote::Nothing
    };
    let mut host = Host::load(registry)
        .map_err(|e| invalid(format!("cannot load the plugins: {e}")))?
        .with_secrets(secrets.clone())
        .with_grants(config.grants());
    if let Some((repo, layer)) = &repo {
        let side = layer
            .as_ref()
            .map_or(RepoConfigSource::Base, RepoLayer::side);
        host = host.with_repo(repo, side);
    }
    match host.review(&args.provider, &setup.request, &args.out_dir) {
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
    #[cfg(unix)]
    handle_file_size_limit();
    // Until the arguments name the operator layer, only the planted test key is known.
    let early = Arc::new(secrets(&[]));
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
    // line, panic and event can be redacted.
    let operator = config::read_operator(&args.config);
    let secrets = Arc::new(secrets(&operator.credential_envs));
    install_panic_hook(Arc::clone(&secrets));
    match run(&args, operator, &mut io::stderr(), &secrets) {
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
