//! The harness binary and its composition root. Only this crate names concrete plugins.
//!
//! Exit status: 0 when the review is written, 1 when the review fails, 2 for invalid input or
//! config. A failed run writes no result and runs no sink. An output directory that already holds
//! `result.json` or `review-body.md` is invalid input, and the run leaves it as it was.
//!
//! Each run prints the merged config to stderr, with the source of each value. Every line the
//! run prints passes one redactor, which removes the values of the credential variables that the
//! operator layer binds.

#[cfg(all(test, feature = "test-provider"))]
mod registry_matrix;
mod secrets;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use plugin_api::{Form, PluginError, Request};
use review_kernel::config::{self, Catalog, Config, PluginKind, Sources, escape};
use review_kernel::{Host, PluginSlot, Registered, RunError};

use secrets::Secrets;

const EXIT_REVIEW_FAILED: u8 = 1;
const EXIT_INVALID_INPUT: u8 = 2;

fn usage() -> String {
    let fake = if cfg!(feature = "test-provider") {
        " [--fake-answer <file>]"
    } else {
        ""
    };
    let fake_option = if cfg!(feature = "test-provider") {
        "  --fake-answer <file>  The answer for the fake provider.\n"
    } else {
        ""
    };
    format!(
        "Usage: bytemark-review --out-dir <dir> --provider <id> [--operator-config <file>]\n\
         \x20                      [--action-inputs <file>] [--repo-config <file>]{fake}\n\n\
         Runs one review and writes <dir>/result.json and <dir>/review-body.md.\n\
         <dir> may exist, but it must not hold either file yet.\n\n\
         Options:\n\
         \x20 --out-dir <dir>       Where to write the result and the review body.\n\
         \x20 --provider <id>       The provider plugin to send the review to.\n\
         \x20 --operator-config <file>\n\
         \x20                       The operator's review.yaml. It wins over the Action inputs.\n\
         \x20 --action-inputs <file>\n\
         \x20                       The review.yaml that the ByteMark Action writes from its inputs.\n\
         \x20 --repo-config <file>  The repo's review.yaml.\n\
         {fake_option}\
         \x20 -h, --help            Print this help.\n\n\
         Exit status: 0 when the review is written, 1 when the review fails, 2 for invalid input or config."
    )
}

struct Args {
    out_dir: PathBuf,
    provider: String,
    config: Sources,
    #[cfg(feature = "test-provider")]
    fake_answer: Option<PathBuf>,
}

enum Parsed {
    Run(Args),
    Help,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Parsed, String> {
    let mut out_dir = None;
    let mut provider = None;
    let mut operator_config = None;
    let mut action_inputs = None;
    let mut repo_config = None;
    let mut fake_answer = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let arg = arg
            .into_string()
            .map_err(|a| format!("argument {a:?} is not valid UTF-8"))?;
        let slot = match arg.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--out-dir" => &mut out_dir,
            "--provider" => &mut provider,
            "--operator-config" => &mut operator_config,
            "--action-inputs" => &mut action_inputs,
            "--repo-config" => &mut repo_config,
            "--fake-answer" if cfg!(feature = "test-provider") => &mut fake_answer,
            other => return Err(format!("unknown argument `{other}`")),
        };
        let value = args
            .next()
            .ok_or_else(|| format!("`{arg}` needs a value"))?;
        if slot.replace(value).is_some() {
            return Err(format!("`{arg}` is given twice"));
        }
    }
    let provider = provider
        .ok_or("`--provider` is required")?
        .into_string()
        .map_err(|p| format!("provider id {p:?} is not valid UTF-8"))?;
    Ok(Parsed::Run(Args {
        out_dir: out_dir.ok_or("`--out-dir` is required")?.into(),
        provider,
        config: Sources {
            operator_file: operator_config.map(PathBuf::from),
            action_inputs: action_inputs.map(PathBuf::from),
            repo_file: repo_config.map(PathBuf::from),
        },
        #[cfg(feature = "test-provider")]
        fake_answer: fake_answer.map(PathBuf::from),
    }))
}

/// Every built-in plugin and its form.
fn registry(args: &Args) -> Result<Vec<Registered>, String> {
    let mut entries = vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::FindingFilter(Box::new(plugin_schema::SchemaFilter::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Sink(Box::new(plugin_json_file::JsonFileSink::new())),
        ),
    ];
    entries.extend(test_providers(args)?);
    Ok(entries)
}

/// The fake provider, scripted with the answer file. Only a `test-provider` build links it.
#[cfg(feature = "test-provider")]
fn test_providers(args: &Args) -> Result<Option<Registered>, String> {
    let Some(path) = &args.fake_answer else {
        return Ok(None);
    };
    let answer = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the fake answer {}: {e}", path.display()))?;
    Ok(Some(Registered::new(
        Form::BuiltIn,
        PluginSlot::Provider(Box::new(plugin_fake_provider::FakeProvider::new([Ok(
            answer,
        )]))),
    )))
}

#[cfg(not(feature = "test-provider"))]
fn test_providers(_args: &Args) -> Result<Option<Registered>, String> {
    Ok(None)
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
    (PluginKind::Observers, &["usage-log"]),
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
        if let Some(kind) = entry.config_kind() {
            catalog.add(kind, entry.id());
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

/// Writes one line with every secret value removed and control characters escaped. A closed
/// stream is ignored, so it cannot change the status of the review.
fn say(out: &mut dyn Write, secrets: &Secrets, text: &str) {
    let _ = writeln!(out, "{}", escape(&secrets.redact(text)));
}

/// Prints the merged config, the reserved plugins that the config leaves on, then each grant
/// warning.
fn print_config(log: &mut dyn Write, secrets: &Secrets, config: &Config, registry: &[Registered]) {
    say(
        log,
        secrets,
        "bytemark-review: merged config, secrets removed. After each `#` is the source of the value:",
    );
    for line in config.render() {
        say(log, secrets, &format!("  {line}"));
    }
    let unbuilt: Vec<String> = RESERVED
        .iter()
        .flat_map(|(kind, ids)| ids.iter().map(move |id| (*kind, *id)))
        .filter(|(kind, id)| {
            config.is_active(*kind, id)
                && !registry
                    .iter()
                    .any(|e| e.config_kind() == Some(*kind) && e.id() == *id)
        })
        .map(|(kind, id)| format!("{}.{id}", kind.key()))
        .collect();
    if !unbuilt.is_empty() {
        say(
            log,
            secrets,
            &format!(
                "bytemark-review: not built into this binary yet, so they do not run: {}",
                unbuilt.join(", ")
            ),
        );
    }
    for warning in config.warnings() {
        say(
            log,
            secrets,
            &format!("bytemark-review: warning: {warning}"),
        );
    }
}

/// What a finished review wrote.
enum Wrote {
    Files,
    /// No sink is on, so the review wrote nothing.
    Nothing,
}

/// Runs one review. It sets `secrets` as soon as the operator layer names its credential
/// variables, so the caller can remove them from the final message too.
fn run(args: &Args, log: &mut dyn Write, secrets: &mut Secrets) -> Result<Wrote, (u8, String)> {
    let invalid = |message: String| (EXIT_INVALID_INPUT, message);
    let registry = registry(args).map_err(invalid)?;
    let loaded = config::load(&args.config, &catalog(&registry));
    *secrets = Secrets::from_env(&loaded.credential_envs);
    let config = loaded
        .config
        .map_err(|e| invalid(format!("invalid config: {e}")))?;
    print_config(log, secrets, &config, &registry);
    // Refuse a reused output directory before the review starts, so a failed run cannot leave
    // an earlier review's files looking like its own.
    plugin_json_file::check_fresh(&args.out_dir)
        .map_err(|e| invalid(format!("invalid input or config: {}", e.message())))?;
    let registry = review_kernel::active(registry, &config);
    let wrote = if registry.iter().any(|e| e.id() == plugin_json_file::ID) {
        Wrote::Files
    } else {
        Wrote::Nothing
    };
    let host =
        Host::load(registry).map_err(|e| invalid(format!("cannot load the plugins: {e}")))?;
    match host.review(&args.provider, &Request::default(), &args.out_dir) {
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

fn main() -> ExitCode {
    // A closed log stream must not change the status of the review.
    let args = match parse_args(std::env::args_os().skip(1)) {
        Ok(Parsed::Run(args)) => args,
        Ok(Parsed::Help) => {
            let _ = writeln!(io::stdout(), "{}", usage());
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            let _ = writeln!(io::stderr(), "bytemark-review: {message}\n\n{}", usage());
            return ExitCode::from(EXIT_INVALID_INPUT);
        }
    };
    let mut secrets = Secrets::default();
    match run(&args, &mut io::stderr(), &mut secrets) {
        Ok(Wrote::Files) => {
            let text = format!(
                "bytemark-review: wrote {} and {}",
                args.out_dir.join(plugin_json_file::RESULT_FILE).display(),
                args.out_dir.join(plugin_json_file::BODY_FILE).display()
            );
            say(&mut io::stdout(), &secrets, &text);
            ExitCode::SUCCESS
        }
        Ok(Wrote::Nothing) => {
            say(
                &mut io::stdout(),
                &secrets,
                "bytemark-review: the review finished, but no sink is on, so it wrote no file",
            );
            ExitCode::SUCCESS
        }
        Err((code, message)) => {
            say(
                &mut io::stderr(),
                &secrets,
                &format!("bytemark-review: {message}"),
            );
            ExitCode::from(code)
        }
    }
}
