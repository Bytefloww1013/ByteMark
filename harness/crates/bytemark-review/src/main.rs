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

mod engine;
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
    Catalog, CatalogRow, Door, EVENT_TEXT_LIMIT_BYTES, Form, LinkedIssue, PluginError,
    PriorFinding, PriorReviewState, Profile, Request, ReviewPass, RouteInput,
    STRUCTURAL_RULES_SYSTEM_INSTRUCTIONS, SandboxExec, ShellDenial, ShellState, Skill, Source,
    render_structural_rules_block,
};
use review_kernel::config::{
    self, Config, ConfigError, ConfigErrorKind, DeclarativeKind, EnvName, ModelCatalog, Origin,
    PluginIds, PluginKind, PullRequest, RepoConfigSource, RepoLayer, Sources, escape,
};
use review_kernel::git::RepoPath;
#[cfg(feature = "telemetry-log")]
use review_kernel::path::resolve_posix_path;
use review_kernel::path::{
    PathGuard, ResolvedPosixPath, resolve_lenient_path, resolve_posix_path_until,
};
use review_kernel::sandbox::{is_within, resolve_path};
use review_kernel::{
    DEFAULT_GITHUB_API_ORIGIN, Git, GitErrorKind, GitHubPrConfig, GitHubRepo, Host, PluginSlot,
    Registered, Repo, RunError, SandboxConfig, Secrets, clean_text,
};
use serde_json::{Map, Value, json};

const EXIT_REVIEW_FAILED: u8 = 1;
const EXIT_INVALID_INPUT: u8 = 2;

fn usage() -> String {
    let fake = if cfg!(feature = "test-provider") {
        "\n\x20                      [--fake-answer <file> | --fake-script <file>] [--fake-events <file>]\n\x20                      [--fake-requests <file>] [--fake-observers <mode>] [--github-fixture <dir>]"
    } else {
        ""
    };
    let fake_option = if cfg!(feature = "test-provider") {
        "  --fake-answer <file>  The answer for the fake provider.\n\
         \x20 --fake-script <file>  A JSON script of skills and provider turns for the fake provider.\n\
         \x20 --fake-events <file>  Write every run event, at the full level, to <file> as JSON lines.\n\
         \x20                       If <file> exists or is a review output file, the review\n\
         \x20                       runs without recording events.\n\
         \x20 --fake-requests <file>\n\
         \x20                       Write each request received by the fake provider to <file> as JSON lines.\n\
         \x20 --fake-observers <mode>\n\
         \x20                       none: register no observer. panic or error: add an observer\n\
         \x20                       that fails that way on its first event.\n\
         \x20 --github-fixture <dir>\n\
         \x20                       Serve recorded GitHub PR JSON files from <dir> instead of live HTTPS.\n\
         \x20 The fake provider's key comes from BYTEMARK_FAKE_PROVIDER_KEY, if set.\n"
    } else {
        ""
    };
    let telemetry_option = if cfg!(feature = "telemetry-log") {
        "  --telemetry-log <file>\n\
         \x20                       Opt in to the run telemetry observer and write its JSON Lines trace\n\
         \x20                       to <file>. With `plugins.observers.enable: [telemetry-log]` in the\n\
         \x20                       operator config the default path is <dir>/telemetry.jsonl. Repo\n\
         \x20                       config cannot enable it and may disable it. The path must resolve\n\
         \x20                       outside the reviewed repository and must not already exist.\n\
         \x20                       `settings.telemetry-log.level` picks `summary` or `full`, default\n\
         \x20                       `full`. `settings.telemetry-log.max-file-bytes` caps the file,\n\
         \x20                       default 20 MiB.\n"
    } else {
        ""
    };
    format!(
        "Usage: bytemark-review --out-dir <dir> [--provider <id>] [--tier <tier>]\n\
         \x20                      [--route <file>] [--bundle-dir <path>]\n\
         \x20                      [--operator-config <file>] [--action-inputs <file>]\n\
         \x20                      [--attempt-summary <file>]\n\
         \x20                      [--repo <dir> --base <rev> --head <rev> [--repo-config <path>]\n\
         \x20                       [--pr-author <trust>] [--pr-from <origin>]]\n\
         \x20                      [--skills-root <dir> --scan-metadata <file>]\n\
         \x20                      [--pr <number> --github-repo <owner/name>\n\
         \x20                       [--github-api-url <https-origin>]]{fake}\n\
         \x20      bytemark-review --check-bundle --bundle-dir <path>\n\
         \x20      bytemark-review --operator-config-source <path>\n\
         \x20                      --operator-config-stage-dir <dir> --repo <dir> --base <full-oid>\n\
         \x20      bytemark-review engine <command> [options]\n\
         \x20      bytemark-review --normalize-result --result-kind <opencode|harness>\n\
         \x20                       --door <one-way-door|two-way-door|unspecified>\n\
         \x20                       [--shell <on|denied:operator|denied:repo-config|denied:sandbox>]\n\
         \x20                       --input <file> --output <file>\n\n\
         Runs one review and writes <dir>/result.json and <dir>/review-body.md.\n\
         <dir> may exist, but it must not hold either file yet.\n\n\
         Engine policy commands print JSON or a prompt and run no review:\n\
         \x20 engine parse [--engine <value>] (unset reads ENGINE, default opencode)\n\
         \x20 engine warnings --engine <engine>\n\
         \x20 engine policy --engine <engine>\n\
         \x20 engine chains --engine <engine> [--tier <tier>]\n\
         \x20 engine repo-config --engine <engine> [--source <source>]\n\
         \x20                     [--base-sha-override] [--pr-author <trust>]\n\
         \x20                     [--pr-from <origin>] [--assoc <assoc>]\n\
         \x20 engine finalize --engine <engine> [--run-outcome <outcome>]\n\
         \x20                 [--review-started <state>] [--post-outcome <outcome>]\n\
         \x20                 [--job-status <status>]\n\
         \x20 engine prompt --engine <engine> --route <file> [options]\n\
         \x20   --engine <engine>        opencode or harness; required.\n\
         \x20   --route <file>           Route JSON file; required.\n\
         \x20   --bundle-dir <dir>       Action bundle root; required for engine `harness`.\n\
         \x20   --skills-dir <dir>       Isolated skills directory (default $ISOLATED_HOME/.config/opencode/skills).\n\
         \x20   --repo-root <dir>        Repository root for --custom-prompt-file (default current directory).\n\
         \x20   --bash-denied            Render the shell-denied prompt.\n\
         \x20   --custom-prompt <text>   Inline custom instructions for engine `opencode`.\n\
         \x20   --custom-prompt-file <file>\n\
         \x20                            Repository-relative custom instructions file for engine `opencode`.\n\
         \x20   --scan-section <file>    Pre-rendered scan section file for engine `opencode`.\n\
         \x20   --patch-path <path>      Existing shared PR patch file for engine `opencode` (default under --skills-dir).\n\n\
         Options:\n\
         \x20 --out-dir <dir>       Where to write the result and the review body.\n\
         \x20 --provider <id>       The provider plugin to send the review to.\n\
         \x20 --tier <tier>         The model chain tier under `models.chains` (defaults to `default`\n\
         \x20                       when configured).\n\
         \x20 --route <file>        The JSON route file written by `bytemark/route.py`. Reads\n\
         \x20                       `primary_workflow`, `door`, `model_tier`, `skip`, `skills`,\n\
         \x20                       `matched_workflows`, `prompt_focus`, `linked_issues`,\n\
         \x20                       `review_mode` and `prior_state`.\n\
         \x20 --bundle-dir <path>   Action bundle root holding `workflows/`, `agents/` and `skills/`.\n\
         \x20 --check-bundle        Validate every bundled profile, reviewer and skill under\n\
         \x20                       `--bundle-dir` and exit.\n\
         \x20 --normalize-result    Validate one result block and write the compact normalized\n\
         \x20                       JSON to `--output`.\n\
         \x20 --result-kind <kind> opencode or harness. A harness result carries its own\n\
         \x20                       `schema_version` and `shell` envelope.\n\
         \x20 --door <door>        one-way-door, two-way-door or unspecified. Required.\n\
         \x20 --shell <state>      on, denied:operator, denied:repo-config or denied:sandbox.\n\
         \x20                       Required for opencode results. Harness results take the state\n\
         \x20                       from their own `shell` envelope and reject `--shell`.\n\
         \x20 --input <file>       The result JSON file to read.\n\
         \x20 --output <file>      Where to write the normalized result JSON.\n\
         \x20 --operator-config <file>\n\
         \x20                       The operator's review.yaml. It wins over the Action inputs.\n\
         \x20 --operator-config-source <path>\n\
         \x20                       Resolve and stage an operator config and its companions outside\n\
         \x20                       the checkout, print the staged main path and exit. Needs\n\
         \x20                       `--operator-config-stage-dir`, `--repo`, `--base` and no provider\n\
         \x20                       or route.\n\
         \x20 --operator-config-stage-dir <dir>\n\
         \x20                       Parent directory outside the checkout for the staged operator\n\
         \x20                       config.\n\
         \x20 --action-inputs <file>\n\
         \x20                       The review.yaml that the ByteMark Action writes from its inputs.\n\
         \x20 --attempt-summary <file>\n\
         \x20                       Append a redacted Markdown table of model attempts to <file>.\n\
         \x20                       When omitted, appends to GITHUB_STEP_SUMMARY if set.\n\
         {telemetry_option}\
         \x20 --repo <dir>          The repository under review. Git reads it and runs none of its code.\n\
         \x20 --base <rev>          The base commit. Repo config loads from it.\n\
         \x20 --head <rev>          The PR head commit.\n\
         \x20 --repo-config <path>  The path of the repo's review.yaml inside the repository. It\n\
         \x20                       loads from the base commit, or from the PR head when the\n\
         \x20                       operator sets `repo-config-source: head` and the PR is from a\n\
         \x20                       trusted author in the same repository.\n\
         \x20 --pr-author <trust>   trusted or untrusted. The default is untrusted.\n\
         \x20 --pr-from <origin>    same-repo or fork. The default is fork.\n\
         \x20 --skills-root <dir>\n\
         \x20                       Trusted read-only skills root directory outside the reviewed\n\
         \x20                       checkout. Requires `--scan-metadata`.\n\
         \x20 --scan-metadata <file>\n\
         \x20                       JSON scan metadata staged by the ByteMark Action: the scan phase\n\
         \x20                       and each scan's outcome and record counts.\n\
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
    route: Option<PathBuf>,
    bundle_dir: Option<PathBuf>,
    attempt_summary: Option<PathBuf>,
    telemetry_log: Option<PathBuf>,
    config: Sources,
    trusted_skills_dir: Option<PathBuf>,
    scan_metadata: Option<PathBuf>,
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
    requests: Option<PathBuf>,
    observers: Option<String>,
    github_fixture: Option<PathBuf>,
}

enum Parsed {
    Run(Box<Args>),
    CheckBundle(PathBuf),
    StageOperatorConfig(Box<StagedOperatorArgs>),
    Engine(engine::EngineCommand),
    NormalizeResult(Box<NormalizeResultArgs>),
    Help,
}

/// The arguments of the operator-config staging mode.
struct StagedOperatorArgs {
    source: String,
    stage_dir: PathBuf,
    repo: PathBuf,
    base: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResultKind {
    OpenCode,
    Harness,
}

struct NormalizeResultArgs {
    kind: ResultKind,
    door: Door,
    shell: ShellState,
    input: PathBuf,
    output: PathBuf,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Parsed, String> {
    let args: Vec<OsString> = args.into_iter().collect();
    if args.first().and_then(|arg| arg.to_str()) == Some("engine") {
        if args
            .get(1)
            .and_then(|arg| arg.to_str())
            .is_some_and(|value| value == "-h" || value == "--help")
        {
            return Ok(Parsed::Help);
        }
        return Ok(Parsed::Engine(engine::parse_engine_command(&args[1..])?));
    }
    let mut out_dir = None;
    let mut provider = None;
    let mut tier = None;
    let mut route = None;
    let mut bundle_dir = None;
    let mut check_bundle = false;
    let mut normalize_result = false;
    let mut result_kind = None;
    let mut door = None;
    let mut shell = None;
    let mut input = None;
    let mut output = None;
    let mut attempt_summary = None;
    #[cfg_attr(not(feature = "telemetry-log"), allow(unused_mut))]
    let mut telemetry_log: Option<OsString> = None;
    let mut operator_config = None;
    let mut operator_config_source = None;
    let mut operator_config_stage_dir = None;
    let mut action_inputs = None;
    let mut trusted_skills_dir = None;
    let mut scan_metadata = None;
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
    let mut fake_requests = None;
    let mut fake_observers = None;
    let mut github_fixture = None;
    // Parsing precedes credential discovery. Identify an invalid argument by its position.
    let mut args = args.into_iter().enumerate();
    while let Some((index, arg)) = args.next() {
        let arg = arg
            .into_string()
            .map_err(|_| format!("argument {} is not valid UTF-8", index + 1))?;
        if arg == "--check-bundle" {
            if check_bundle {
                return Err("`--check-bundle` is given twice".to_string());
            }
            check_bundle = true;
            continue;
        }
        if arg == "--normalize-result" {
            if normalize_result {
                return Err("`--normalize-result` is given twice".to_string());
            }
            normalize_result = true;
            continue;
        }
        let slot = match arg.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--out-dir" => &mut out_dir,
            "--provider" => &mut provider,
            "--tier" => &mut tier,
            "--route" => &mut route,
            "--bundle-dir" => &mut bundle_dir,
            "--result-kind" => &mut result_kind,
            "--door" => &mut door,
            "--shell" => &mut shell,
            "--input" => &mut input,
            "--output" => &mut output,
            "--attempt-summary" => &mut attempt_summary,
            #[cfg(feature = "telemetry-log")]
            "--telemetry-log" => &mut telemetry_log,
            #[cfg(not(feature = "telemetry-log"))]
            "--telemetry-log" => {
                return Err(
                    "`--telemetry-log` is not available in this build (compiled without the `telemetry-log` plugin)"
                        .to_string(),
                );
            }
            "--operator-config" => &mut operator_config,
            "--operator-config-source" => &mut operator_config_source,
            "--operator-config-stage-dir" => &mut operator_config_stage_dir,
            "--action-inputs" => &mut action_inputs,
            "--skills-root" => &mut trusted_skills_dir,
            "--scan-metadata" => &mut scan_metadata,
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
            "--fake-requests" if cfg!(feature = "test-provider") => &mut fake_requests,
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
    if check_bundle && normalize_result {
        return Err("give `--check-bundle` or `--normalize-result`, not both".to_string());
    }
    if check_bundle {
        let dir = bundle_dir.ok_or("`--check-bundle` needs `--bundle-dir`")?;
        return Ok(Parsed::CheckBundle(PathBuf::from(dir)));
    }
    if operator_config_source.is_some() || operator_config_stage_dir.is_some() {
        let source = operator_config_source
            .ok_or("`--operator-config-stage-dir` needs `--operator-config-source`")?;
        let stage_dir = operator_config_stage_dir
            .ok_or("`--operator-config-source` needs `--operator-config-stage-dir`")?;
        if operator_config.is_some() {
            return Err("give `--operator-config` or `--operator-config-source`, not both".into());
        }
        let unsupported = [
            ("--provider", provider.is_some()),
            ("--tier", tier.is_some()),
            ("--route", route.is_some()),
            ("--out-dir", out_dir.is_some()),
            ("--action-inputs", action_inputs.is_some()),
            ("--bundle-dir", bundle_dir.is_some()),
            ("--attempt-summary", attempt_summary.is_some()),
            ("--repo-config", repo_config.is_some()),
            ("--head", head.is_some()),
            ("--pr-author", pr_author.is_some()),
            ("--pr-from", pr_from.is_some()),
            ("--pr", pr_number.is_some()),
            ("--github-repo", github_repo.is_some()),
            ("--github-api-url", github_api_url.is_some()),
            ("--skills-root", trusted_skills_dir.is_some()),
            ("--scan-metadata", scan_metadata.is_some()),
            ("--telemetry-log", telemetry_log.is_some()),
            ("--fake-answer", fake_answer.is_some()),
            ("--fake-script", fake_script.is_some()),
            ("--fake-events", fake_events.is_some()),
            ("--fake-requests", fake_requests.is_some()),
            ("--fake-observers", fake_observers.is_some()),
            ("--github-fixture", github_fixture.is_some()),
        ]
        .into_iter()
        .find(|(_, present)| *present);
        if let Some((flag, _)) = unsupported {
            return Err(format!(
                "`{flag}` cannot be used with `--operator-config-source`"
            ));
        }
        let source = source.into_string().map_err(|_| {
            "the value of `--operator-config-source` is not valid UTF-8".to_string()
        })?;
        let repo = repo.ok_or("`--operator-config-source` needs `--repo`")?;
        let base = base.ok_or("`--operator-config-source` needs `--base`")?;
        let base = base
            .into_string()
            .map_err(|_| "the value of `--base` is not valid UTF-8".to_string())?;
        return Ok(Parsed::StageOperatorConfig(Box::new(StagedOperatorArgs {
            source,
            stage_dir: PathBuf::from(stage_dir),
            repo: PathBuf::from(repo),
            base,
        })));
    }
    if normalize_result {
        let text = |flag: &str, value: OsString| {
            value
                .into_string()
                .map_err(|_| format!("the value of `{flag}` is not valid UTF-8"))
        };
        let kind_raw = text(
            "--result-kind",
            result_kind.ok_or("`--normalize-result` needs `--result-kind`")?,
        )?;
        let kind = parse_result_kind(&kind_raw)?;
        let door_raw = text("--door", door.ok_or("`--normalize-result` needs `--door`")?)?;
        let door = Door::parse(&door_raw).ok_or_else(|| {
            format!("`--door` takes one-way-door, two-way-door or unspecified, not `{door_raw}`")
        })?;
        let shell = match kind {
            ResultKind::OpenCode => parse_shell_state(&text(
                "--shell",
                shell.ok_or("`--normalize-result` needs `--shell`")?,
            )?)?,
            ResultKind::Harness if shell.is_some() => {
                return Err("`--shell` applies only to `--result-kind opencode`".to_string());
            }
            ResultKind::Harness => ShellState::On,
        };
        let input = PathBuf::from(input.ok_or("`--normalize-result` needs `--input`")?);
        let output = PathBuf::from(output.ok_or("`--normalize-result` needs `--output`")?);
        return Ok(Parsed::NormalizeResult(Box::new(NormalizeResultArgs {
            kind,
            door,
            shell,
            input,
            output,
        })));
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
    if provider.is_none() && tier.is_none() && route.is_none() {
        return Err("`--provider`, `--tier` or `--route` is required".to_string());
    }
    if trusted_skills_dir.is_some() != scan_metadata.is_some() {
        return Err("`--skills-root` and `--scan-metadata` must be given together".to_string());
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
            requests: fake_requests.map(PathBuf::from),
            observers,
            github_fixture: github_fixture.map(PathBuf::from),
        }
    };
    #[cfg(not(feature = "test-provider"))]
    let _ = (
        fake_answer,
        fake_script,
        fake_events,
        fake_requests,
        fake_observers,
        github_fixture,
    );
    Ok(Parsed::Run(Box::new(Args {
        out_dir: out_dir.ok_or("`--out-dir` is required")?.into(),
        provider,
        tier,
        route: route.map(PathBuf::from),
        bundle_dir: bundle_dir.map(PathBuf::from),
        attempt_summary: attempt_summary.map(PathBuf::from),
        telemetry_log: telemetry_log.map(PathBuf::from),
        config: Sources {
            operator_file: operator_config.map(PathBuf::from),
            action_inputs: action_inputs.map(PathBuf::from),
        },
        trusted_skills_dir: trusted_skills_dir.map(PathBuf::from),
        scan_metadata: scan_metadata.map(PathBuf::from),
        repo,
        github,
        #[cfg(feature = "test-provider")]
        fake,
    })))
}

fn parse_result_kind(value: &str) -> Result<ResultKind, String> {
    match value {
        "opencode" => Ok(ResultKind::OpenCode),
        "harness" => Ok(ResultKind::Harness),
        _ => Err(format!(
            "`--result-kind` takes opencode or harness, not `{value}`"
        )),
    }
}

fn parse_shell_state(value: &str) -> Result<ShellState, String> {
    match value {
        "on" => Ok(ShellState::On),
        "denied:operator" => Ok(ShellState::Denied(ShellDenial::Operator)),
        "denied:repo-config" => Ok(ShellState::Denied(ShellDenial::RepoConfig)),
        "denied:sandbox" => Ok(ShellState::Denied(ShellDenial::Sandbox)),
        _ => Err(format!(
            "`--shell` takes on, denied:operator, denied:repo-config or denied:sandbox, not `{value}`"
        )),
    }
}

fn parse_harness_shell(value: &Value) -> Result<ShellState, String> {
    let Some(object) = value.as_object() else {
        return Err("harness result `shell` must be a JSON object".to_string());
    };
    match object.get("state").and_then(Value::as_str) {
        Some("on") => {
            let unexpected: Vec<&str> = object
                .keys()
                .map(String::as_str)
                .filter(|key| *key != "state")
                .collect();
            if !unexpected.is_empty() {
                return Err(format!(
                    "harness result `shell` with state `on` has unexpected keys: {}",
                    unexpected.join(", ")
                ));
            }
            Ok(ShellState::On)
        }
        Some("denied") => {
            let unexpected: Vec<&str> = object
                .keys()
                .map(String::as_str)
                .filter(|key| !matches!(*key, "state" | "reason"))
                .collect();
            if !unexpected.is_empty() {
                return Err(format!(
                    "harness result `shell` with state `denied` has unexpected keys: {}",
                    unexpected.join(", ")
                ));
            }
            let reason = match object.get("reason") {
                Some(Value::String(reason)) if !reason.is_empty() => reason,
                _ => {
                    return Err(
                        "harness result `shell` with state `denied` needs a non-empty `reason`"
                            .to_string(),
                    );
                }
            };
            match reason.as_str() {
                "operator" => Ok(ShellState::Denied(ShellDenial::Operator)),
                "repo-config" => Ok(ShellState::Denied(ShellDenial::RepoConfig)),
                "sandbox" => Ok(ShellState::Denied(ShellDenial::Sandbox)),
                other => Err(format!(
                    "unknown harness shell denial reason `{other}`; expected operator, repo-config or sandbox"
                )),
            }
        }
        Some(other) => Err(format!(
            "invalid harness result shell state `{other}`; expected `on` or `denied`"
        )),
        None => Err("invalid harness result shell state; expected `on` or `denied`".to_string()),
    }
}

fn split_harness_result(value: &Value) -> Result<(Value, ShellState), String> {
    let Some(object) = value.as_object() else {
        return Err("harness result must be a JSON object".to_string());
    };
    let version = object.get("schema_version");
    if version.and_then(Value::as_i64) != Some(1) {
        let found = version.map_or_else(|| "missing".to_string(), Value::to_string);
        return Err(format!(
            "unsupported or missing harness result schema_version {found}; expected integer 1"
        ));
    }
    let shell_value = object
        .get("shell")
        .ok_or("harness result is missing the required `shell` object")?;
    let shell = parse_harness_shell(shell_value)?;
    let mut block = object.clone();
    block.remove("schema_version");
    block.remove("shell");
    block.remove("accepted_model");
    Ok((Value::Object(block), shell))
}

fn normalize_result_json(
    kind: ResultKind,
    door: Door,
    shell: ShellState,
    value: &Value,
) -> Result<Value, String> {
    let (block, shell) = match kind {
        ResultKind::OpenCode => (value.clone(), shell),
        ResultKind::Harness => split_harness_result(value)?,
    };
    plugin_schema::validate_block(&block).map_err(|errors| {
        format!(
            "the result block breaks the shared result-block schema: {}",
            errors.join("; ")
        )
    })?;
    plugin_api::normalize_result(&block, door, shell)
}

fn normalize_result_file(args: &NormalizeResultArgs) -> Result<(), String> {
    let text = fs::read_to_string(&args.input)
        .map_err(|e| format!("could not read `{}`: {e}", args.input.display()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("`{}` is not valid JSON: {e}", args.input.display()))?;
    let normalized = normalize_result_json(args.kind, args.door, args.shell, &value)?;
    let compact = serde_json::to_string(&normalized)
        .map_err(|e| format!("could not encode the normalized result: {e}"))?;
    if let Some(parent) = args
        .output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("could not create `{}`: {e}", parent.display()))?;
    }
    fs::write(&args.output, format!("{compact}\n"))
        .map_err(|e| format!("could not write `{}`: {e}", args.output.display()))?;
    Ok(())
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
        #[cfg(feature = "pr-context")]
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
        #[cfg(feature = "in-diff")]
        Registered::new(
            Form::BuiltIn,
            PluginSlot::FindingFilter(Box::new(plugin_in_diff::InDiffFilter::new())),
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
    // Registered in every mode when compiled in, so config can always name it. `run` drops it
    // when a test asks for no observer.
    #[cfg(feature = "usage-log")]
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

/// The secret values that the kernel holds: the value of each variable in `credential_envs`,
/// GitHub and runner token values from the kernel's token inventory
/// (`review_kernel::config::{GITHUB_TOKEN_ENVS, RUNNER_TOKEN_ENVS}`), and in a `test-provider`
/// build the fake provider's planted key. The caller passes only names from trusted sources: the
/// operator layer's bindings, the built-in catalogs and the catalogs that the operator layer
/// loads. Repo config never names a variable to read. The GitHub reader credential is attached
/// only when `include_github_tokens` is true (PR flags are used), while the token values
/// themselves are always redacted.
fn secrets(credential_envs: &[EnvName], include_github_tokens: bool) -> Secrets {
    use review_kernel::config::{GITHUB_TOKEN_ENVS, RUNNER_TOKEN_ENVS};

    let store = Secrets::new(credential_values(credential_envs)).with_values(
        RUNNER_TOKEN_ENVS
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .flat_map(|value| [escape(&value), value]),
    );
    if include_github_tokens {
        store.with_github_tokens(
            GITHUB_TOKEN_ENVS
                .iter()
                .map(|name| std::env::var(name).ok()),
        )
    } else {
        store.with_values(
            GITHUB_TOKEN_ENVS
                .iter()
                .filter_map(|name| std::env::var(name).ok())
                .flat_map(|value| [escape(&value), value]),
        )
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

/// Attaches the configured GitHub PR source to `host`. Live runs pass a [`GitHubPrConfig`] so
/// the host builds its handle from its own [`Secrets`] store when the review starts.
fn attach_github_pr(host: Host, args: &Args, reviewed_head: Option<&str>) -> Result<Host, String> {
    #[cfg(feature = "test-provider")]
    if let Some(dir) = &args.fake.github_fixture {
        return Ok(host.with_github_pr_fixture(github_fixture::load(dir)?));
    }
    let Some(gh) = &args.github else {
        return Ok(host);
    };
    let mut config = GitHubPrConfig::new(gh.api_origin.clone(), gh.repo.clone(), gh.pr)?;
    if let Some(head) = reviewed_head {
        config = config.with_reviewed_head(head);
    }
    Ok(host.with_github_pr(config))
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
    if let Some(mut provider) = provider {
        if let Some(path) = &args.fake.requests {
            provider = provider.with_request_log(path)?;
        }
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

/// Resolves a telemetry path in POSIX component order, refusing any intermediate or final path
/// inside the reviewed checkout and failing closed if the checkout cannot be canonicalized.
#[cfg(feature = "telemetry-log")]
fn resolve_telemetry_path(
    path: &Path,
    subject: &str,
    repo_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    resolve_posix_path(
        path,
        &PathGuard {
            subject,
            forbidden_dir: repo_dir,
            allow_missing_parents: true,
        },
    )
}

/// Whether `id` is registered as an off-by-default built-in plugin.
#[cfg(all(test, feature = "test-provider"))]
fn is_opt_in_plugin(kind: PluginKind, id: &str) -> bool {
    OPT_IN_PLUGINS.iter().any(|(k, i)| *k == kind && *i == id)
}

/// Creates the opt-in telemetry trace file, refusing paths inside the reviewed repository, review
/// output files, existing paths and symlinks. The observer plugin itself also creates with
/// `create_new`, so it cannot overwrite or follow an existing path.
#[cfg(feature = "telemetry-log")]
fn open_telemetry_log(
    args: &Args,
    path: &Path,
    settings: &config::TelemetryLogSettings,
) -> Result<plugin_telemetry_log::TelemetryLog, String> {
    let repo_dir = args.repo.as_ref().map(|repo_args| repo_args.dir.as_path());
    // Resolve and check both paths before any directory is created, so a symlink or `..` cannot
    // make `create_dir_all` write inside the reviewed checkout.
    let mut resolved_out_dir =
        resolve_telemetry_path(&args.out_dir, "the output directory", repo_dir)?;
    let mut resolved = resolve_telemetry_path(path, "the telemetry log path", repo_dir)?;
    let in_out_dir = resolved.starts_with(&resolved_out_dir);
    if args.telemetry_log.is_none() || in_out_dir {
        fs::create_dir_all(&resolved_out_dir).map_err(|e| {
            format!(
                "cannot create the output directory {}: {e}",
                args.out_dir.display()
            )
        })?;
        // Re-resolve after creating the directory so the checks and the open name the same path.
        resolved_out_dir = resolve_telemetry_path(&args.out_dir, "the output directory", repo_dir)?;
        resolved = resolve_telemetry_path(path, "the telemetry log path", repo_dir)?;
    }
    let reserved = [plugin_json_file::RESULT_FILE, plugin_json_file::BODY_FILE]
        .iter()
        .any(|file| {
            resolved
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(file))
        });
    if reserved && resolved.starts_with(&resolved_out_dir) {
        return Err(format!(
            "the telemetry log path {} is a file that the review writes",
            path.display()
        ));
    }
    if fs::symlink_metadata(&resolved).is_ok() {
        return Err(format!(
            "the telemetry log path {} already exists or is a symlink",
            path.display()
        ));
    }
    let level = match settings.level.value {
        config::TraceLevel::Summary => plugin_api::Level::Summary,
        config::TraceLevel::Full => plugin_api::Level::Full,
    };
    plugin_telemetry_log::TelemetryLog::create(&resolved, level, settings.max_file_bytes.value)
}

/// Builds the opt-in telemetry observer when config or `--telemetry-log` enables it and config
/// does not disable it. Setup errors are warnings, and the review goes on without the observer.
#[cfg(feature = "telemetry-log")]
fn telemetry_observer_entry(
    args: &Args,
    config: &Config,
    secrets: &Secrets,
    log: &mut dyn Write,
) -> Option<Registered> {
    let id = plugin_telemetry_log::ID;
    let disabled = config
        .sets(PluginKind::Observers)
        .disable
        .keys()
        .any(|key| key.as_str() == id);
    let enabled_by_config = config.is_active(PluginKind::Observers, id);
    let enabled_by_cli = args.telemetry_log.is_some();
    if disabled || !(enabled_by_config || enabled_by_cli) {
        return None;
    }
    let path = args
        .telemetry_log
        .clone()
        .unwrap_or_else(|| args.out_dir.join(plugin_telemetry_log::FILE_NAME));
    match open_telemetry_log(args, &path, &config.telemetry_log) {
        Ok(observer) => Some(Registered::new(
            Form::BuiltIn,
            PluginSlot::Observer(Box::new(observer)),
        )),
        Err(reason) => {
            say(
                log,
                secrets,
                "bytemark-review: warning: ",
                &format!(
                    "the telemetry observer is off for this run, and the review goes on: {reason}"
                ),
            );
            None
        }
    }
}

#[cfg(not(feature = "telemetry-log"))]
fn telemetry_observer_entry(
    _args: &Args,
    _config: &Config,
    _secrets: &Secrets,
    _log: &mut dyn Write,
) -> Option<Registered> {
    None
}

/// The v1 plugins that this binary does not build yet, from the spec's "Every v1 plugin" table.
/// Config may name them, and they do nothing. When one joins the registry, remove it here.
const RESERVED: &[(PluginKind, &[&str])] = &[];

/// The plugins that the built-in defaults require. Nothing can disable them.
const REQUIRED: &[(PluginKind, &str)] = &[
    (PluginKind::Guards, "budget"),
    (PluginKind::Filters, "schema"),
];

/// Built-in plugins that are registered in the catalog yet off until explicitly enabled (or
/// required). The telemetry observer is the first: normal reviews pay no formatting or disk cost.
/// The `outline` tool stays off by default until it runs in a process without the provider key
/// and the GitHub token, because its C grammars parse files the PR author controls (#209,
/// ADR-0003 invariant 5). The `spin-loop` guard changes what a review reports when it refuses a
/// call, so it stays off until a replay-set run shows that it loses no finding (#206).
const OPT_IN_PLUGINS: &[(PluginKind, &str)] = &[
    #[cfg(feature = "telemetry-log")]
    (PluginKind::Observers, plugin_telemetry_log::ID),
    #[cfg(feature = "outline")]
    (PluginKind::Tools, plugin_outline::ID),
    #[cfg(feature = "spin-loop")]
    (PluginKind::Guards, plugin_spin_loop::ID),
];

/// Optional selectable built-in plugins whose Cargo feature is not compiled into this binary.
/// They remain inactive in built-in defaults (so omitting `shell` preserves
/// `ShellDenial::Operator`), `plugins.<kind>.disable` accepts them as a clean no-op, and
/// `enable`/`require` reject them as not compiled into this binary.
const COMPILED_OUT_PLUGINS: &[(PluginKind, &str)] = &[
    #[cfg(not(feature = "read"))]
    (PluginKind::Tools, "read"),
    #[cfg(not(feature = "scan-read"))]
    (PluginKind::Tools, "scan-read"),
    #[cfg(not(feature = "grep"))]
    (PluginKind::Tools, "grep"),
    #[cfg(not(feature = "find"))]
    (PluginKind::Tools, "find"),
    #[cfg(not(feature = "jq"))]
    (PluginKind::Tools, "jq"),
    #[cfg(not(feature = "diff"))]
    (PluginKind::Tools, "diff"),
    #[cfg(not(feature = "git-log"))]
    (PluginKind::Tools, "git-log"),
    #[cfg(not(feature = "git-blame"))]
    (PluginKind::Tools, "git-blame"),
    #[cfg(not(feature = "github-pr"))]
    (PluginKind::Tools, "github-pr"),
    #[cfg(not(feature = "shell"))]
    (PluginKind::Tools, "shell"),
    #[cfg(not(feature = "outline"))]
    (PluginKind::Tools, "outline"),
    #[cfg(not(feature = "spin-loop"))]
    (PluginKind::Guards, "spin-loop"),
    #[cfg(not(feature = "pr-context"))]
    (PluginKind::ContextPacks, "pr-context"),
    #[cfg(not(feature = "in-diff"))]
    (PluginKind::Filters, "in-diff"),
    #[cfg(not(feature = "usage-log"))]
    (PluginKind::Observers, "usage-log"),
    #[cfg(not(feature = "telemetry-log"))]
    (PluginKind::Observers, "telemetry-log"),
];

/// The plugin ids that config may name: each registered plugin with a `plugins` block, the
/// reserved v1 ids, the built-in opt-in plugins, and the compiled-out optional plugins. The
/// defaults, the id checks, `active` and FF-0003-7 all read it.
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
    for (kind, id) in OPT_IN_PLUGINS {
        ids.add_opt_in(*kind, id);
    }
    for (kind, id) in REQUIRED {
        ids.require(*kind, id);
    }
    for (kind, id) in COMPILED_OUT_PLUGINS {
        ids.add_unavailable(*kind, id);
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
    let in_out_dir = is_within(&resolve_lenient_path(path), &resolve_lenient_path(out_dir));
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

/// The file in the output directory that names a known startup failure for the ByteMark Action.
const STARTUP_ERROR_FILE: &str = "startup-error.json";

/// Why the run ended without a review: the exit status and the text for people.
#[derive(Debug)]
struct Failure {
    code: u8,
    message: String,
    /// What [`STARTUP_ERROR_FILE`] holds. Set only with [`EXIT_INVALID_INPUT`], and only from the
    /// kind of a kernel error, so no text that a pull request or a model wrote can choose it.
    startup_error: Option<Value>,
}

impl From<(u8, String)> for Failure {
    fn from((code, message): (u8, String)) -> Self {
        Failure {
            code,
            message,
            startup_error: None,
        }
    }
}

impl From<ConfigError> for Failure {
    fn from(error: ConfigError) -> Self {
        let source = match error.source {
            config::Source::ActionInputs(_) => Some("action-inputs"),
            config::Source::OperatorFile(_) => Some("operator-file"),
            config::Source::Defaults | config::Source::Repo(_) => None,
        };
        let startup_error = match (&error.kind, source) {
            (ConfigErrorKind::UnknownModel { tier, index }, Some(source)) => Some(json!({
                "version": 1,
                "name": "unknown-model",
                "source": source,
                "tier": tier.as_str(),
                "index": index,
            })),
            _ => None,
        };
        Failure {
            code: EXIT_INVALID_INPUT,
            message: format!("invalid config: {error}"),
            startup_error,
        }
    }
}

/// Replaces [`STARTUP_ERROR_FILE`] in `out_dir`. It never writes through a symlink.
fn write_startup_error(out_dir: &Path, error: &Value) -> io::Result<()> {
    fs::create_dir_all(out_dir)?;
    let path = out_dir.join(STARTUP_ERROR_FILE);
    if fs::symlink_metadata(&path).is_ok() {
        fs::remove_file(&path)?;
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    writeln!(file, "{error}")
}

/// Opens the repository, resolves the base and head commits once, and reads repo config from
/// the commit that the operator layer selects. `None` when the run has no repository.
#[allow(clippy::type_complexity)]
fn read_repo(
    args: &Args,
    operator: &config::Operator,
    log: &mut dyn Write,
    secrets: &Secrets,
) -> Result<Option<(Repo, Option<RepoLayer>)>, Failure> {
    let Some(repo_args) = &args.repo else {
        return Ok(None);
    };
    let invalid = |message: String| Failure::from((EXIT_INVALID_INPUT, message));
    let git =
        Git::open(&repo_args.dir).map_err(|e| invalid(format!("invalid input: `--repo`: {e}")))?;
    let repo = Repo::resolve(git, &repo_args.base, &repo_args.head).map_err(|e| Failure {
        code: EXIT_INVALID_INPUT,
        message: format!("invalid input: {e}"),
        startup_error: (e.kind() == GitErrorKind::MissingBaseCommit)
            .then(|| json!({"version": 1, "name": "missing-base-commit"})),
    })?;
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

/// Maximum size of a `--route <file>` JSON input (1 MiB).
const MAX_ROUTE_FILE_BYTES: u64 = 1024 * 1024;

/// Maximum route warnings printed for one run.
const MAX_ROUTE_WARNINGS: usize = 8;

#[derive(Default)]
struct RouteWarnings {
    messages: Vec<String>,
    suppressed: usize,
}

impl RouteWarnings {
    fn push(&mut self, message: impl Into<String>) {
        if self.messages.len() < MAX_ROUTE_WARNINGS {
            self.messages.push(message.into());
        } else {
            self.suppressed += 1;
        }
    }

    fn into_messages(self) -> Vec<String> {
        let mut messages = self.messages;
        if self.suppressed > 0 {
            messages.push(format!(
                "{} more route warnings were suppressed",
                self.suppressed
            ));
        }
        messages
    }
}

fn route_scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn lenient_route_text(
    value: Option<&Value>,
    path: &str,
    warn_on_null: bool,
    warnings: &mut RouteWarnings,
) -> Option<String> {
    match value {
        None => None,
        Some(Value::Null) => {
            if warn_on_null {
                warnings.push(format!("route field `{path}` is null; using the default"));
            }
            None
        }
        Some(value) => match route_scalar_text(value) {
            Some(text) => Some(text),
            None => {
                warnings.push(format!(
                    "route field `{path}` has an unexpected type; using the default"
                ));
                None
            }
        },
    }
}

fn lenient_route_string_list(
    value: Option<&Value>,
    path: &str,
    warn_on_null: bool,
    warnings: &mut RouteWarnings,
) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let items = match value {
        Value::Null => {
            if warn_on_null {
                warnings.push(format!("route field `{path}` is null; using none"));
            }
            return Vec::new();
        }
        Value::Array(items) => items,
        _ => {
            warnings.push(format!("route field `{path}` is not an array; ignoring it"));
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match item {
            Value::String(text) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
            Value::Number(number) => out.push(number.to_string()),
            _ => warnings.push(format!(
                "route field `{path}[{index}]` is not a string; dropped"
            )),
        }
    }
    out
}

fn lenient_route_u64(
    value: Option<&Value>,
    path: &str,
    warnings: &mut RouteWarnings,
) -> Option<u64> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => match number.as_u64() {
            Some(number) => Some(number),
            None => {
                warnings.push(format!(
                    "route field `{path}` is not a non-negative integer; using none"
                ));
                None
            }
        },
        Some(Value::String(text)) => match text.trim().parse::<u64>() {
            Ok(number) => Some(number),
            Err(_) => {
                warnings.push(format!(
                    "route field `{path}` is not a non-negative integer; using none"
                ));
                None
            }
        },
        Some(_) => {
            warnings.push(format!(
                "route field `{path}` has an unexpected type; using none"
            ));
            None
        }
    }
}

fn lenient_route_line(value: Option<&Value>, path: &str, warnings: &mut RouteWarnings) -> i64 {
    let line = match value {
        None => Some(0),
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|n| i64::try_from(n).ok())),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        Some(_) => None,
    };
    match line {
        Some(line) => {
            if line < 0 {
                warnings.push(format!(
                    "route field `{path}` is negative; keeping it as review context"
                ));
            }
            line
        }
        None => {
            warnings.push(format!("route field `{path}` is not an integer; using 0"));
            0
        }
    }
}

fn parse_linked_issues(value: Option<&Value>, warnings: &mut RouteWarnings) -> Vec<LinkedIssue> {
    let Some(value) = value else {
        return Vec::new();
    };
    let items = match value {
        Value::Null => return Vec::new(),
        Value::Array(items) => items,
        _ => {
            warnings.push("route field `linked_issues` is not an array; ignoring it".to_string());
            return Vec::new();
        }
    };
    let mut issues = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let path = format!("linked_issues[{index}]");
        let Some(object) = item.as_object() else {
            warnings.push(format!("route field `{path}` is not an object; dropped"));
            continue;
        };
        let number = lenient_route_u64(object.get("number"), &format!("{path}.number"), warnings);
        let title = lenient_route_text(
            object.get("title"),
            &format!("{path}.title"),
            true,
            warnings,
        )
        .unwrap_or_default();
        let body = lenient_route_text(object.get("body"), &format!("{path}.body"), true, warnings)
            .unwrap_or_default();
        let labels = lenient_route_string_list(
            object.get("labels"),
            &format!("{path}.labels"),
            true,
            warnings,
        );
        issues.push(LinkedIssue::new(number, title, body, labels));
    }
    issues
}

fn parse_prior_findings(value: Option<&Value>, warnings: &mut RouteWarnings) -> Vec<PriorFinding> {
    let Some(value) = value else {
        return Vec::new();
    };
    let items = match value {
        Value::Null => {
            warnings
                .push("route field `prior_state.open_findings` is null; using none".to_string());
            return Vec::new();
        }
        Value::Array(items) => items,
        _ => {
            warnings.push(
                "route field `prior_state.open_findings` is not an array; using none".to_string(),
            );
            return Vec::new();
        }
    };
    let mut findings = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let path = format!("prior_state.open_findings[{index}]");
        let Some(object) = item.as_object() else {
            warnings.push(format!("route field `{path}` is not an object; dropped"));
            continue;
        };
        let id = lenient_route_text(object.get("id"), &format!("{path}.id"), true, warnings)
            .unwrap_or_default();
        let severity = lenient_route_text(
            object.get("severity"),
            &format!("{path}.severity"),
            true,
            warnings,
        )
        .unwrap_or_default();
        let file = lenient_route_text(object.get("file"), &format!("{path}.file"), true, warnings)
            .unwrap_or_default();
        let line = lenient_route_line(object.get("line"), &format!("{path}.line"), warnings);
        let title = lenient_route_text(
            object.get("title"),
            &format!("{path}.title"),
            true,
            warnings,
        )
        .unwrap_or_default();
        findings.push(PriorFinding::new(id, severity, file, line, title));
    }
    findings
}

fn parse_prior_state(
    value: Option<&Value>,
    warnings: &mut RouteWarnings,
) -> Option<PriorReviewState> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    let Some(object) = value.as_object() else {
        warnings.push("route field `prior_state` is not an object; ignoring it".to_string());
        return None;
    };
    let reviewed_sha = lenient_route_text(
        object.get("reviewed_sha"),
        "prior_state.reviewed_sha",
        true,
        warnings,
    )
    .unwrap_or_default();
    let merge_risk = lenient_route_text(
        object.get("merge_risk"),
        "prior_state.merge_risk",
        false,
        warnings,
    );
    let max_severity = lenient_route_text(
        object.get("max_severity"),
        "prior_state.max_severity",
        false,
        warnings,
    );
    let open_findings = parse_prior_findings(object.get("open_findings"), warnings);
    Some(PriorReviewState::new(
        reviewed_sha,
        merge_risk,
        max_severity,
        open_findings,
    ))
}

/// The validated route file read once by the hardened loader.
struct RouteFile {
    input: RouteInput,
    object: Map<String, Value>,
    warnings: Vec<String>,
}

/// Reads the Action's route JSON file (`bytemark/route.py`). It carries the profile selection,
/// requested skills, matched-profile focus, linked closing issues, and re-review state; all other
/// fields are ignored. `skip`, `primary_workflow`, `door`, and `model_tier` keep strict typing.
/// Advisory fields (`skills`, `matched_workflows`, `prompt_focus`, `linked_issues`, `review_mode`,
/// and `prior_state`) are read leniently: malformed entries are dropped or sanitized with a
/// warning instead of rejecting the route.
fn read_route_file(path: &Path) -> Result<RouteFile, String> {
    use std::io::Read;

    let pre_meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect route file {}: {e}", path.display()))?;
    if pre_meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to follow symlink at route path {}",
            path.display()
        ));
    }
    if !pre_meta.is_file() {
        return Err(format!(
            "route path {} is not a regular file",
            path.display()
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return format!(
                "refusing to follow symlink at route path {}",
                path.display()
            );
        }
        format!("cannot open route file {}: {e}", path.display())
    })?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect route file {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "route path {} is not a regular file",
            path.display()
        ));
    }
    if meta.len() > MAX_ROUTE_FILE_BYTES {
        return Err(format!(
            "route file {} is larger than the {MAX_ROUTE_FILE_BYTES}-byte cap",
            path.display()
        ));
    }
    let mut buf = Vec::new();
    file.take(MAX_ROUTE_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read route file {}: {e}", path.display()))?;
    if buf.len() as u64 > MAX_ROUTE_FILE_BYTES {
        return Err(format!(
            "route file {} is larger than the {MAX_ROUTE_FILE_BYTES}-byte cap",
            path.display()
        ));
    }
    let text = String::from_utf8(buf)
        .map_err(|_| format!("route file {} is not valid UTF-8", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("route file {} is not valid JSON: {e}", path.display()))?;
    let Some(object) = value.as_object() else {
        return Err(format!(
            "route file {} is not a JSON object",
            path.display()
        ));
    };
    let mut warnings = RouteWarnings::default();
    let skip = match object.get("skip") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(skip)) => *skip,
        Some(_) => {
            return Err(format!(
                "route file {} has invalid `skip` value (expected a boolean)",
                path.display()
            ));
        }
    };
    let model_tier = match object.get("model_tier") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.trim().to_string(),
        Some(_) => {
            return Err(format!(
                "route file {} has invalid `model_tier` value (expected a string)",
                path.display()
            ));
        }
    };
    let primary_workflow_value = match object.get("primary_workflow") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => {
            return Err(format!(
                "route file {} lacks a non-empty `primary_workflow`",
                path.display()
            ));
        }
    };
    let door_value = match object.get("door") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => {
            return Err(format!(
                "route file {} has invalid `door` value (expected one-way-door, two-way-door or unspecified)",
                path.display()
            ));
        }
    };
    if skip {
        return Ok(RouteFile {
            input: RouteInput::new("", Door::Unspecified, "").with_skip(true),
            object: object.clone(),
            warnings: warnings.into_messages(),
        });
    }
    let primary_workflow = primary_workflow_value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "route file {} lacks a non-empty `primary_workflow`",
                path.display()
            )
        })?
        .to_string();
    let door = match door_value.map(str::trim) {
        None | Some("") => Door::Unspecified,
        Some(value) => Door::parse(value).ok_or_else(|| {
            format!(
                "route file {} has unknown `door` value `{value}` (expected one-way-door, two-way-door or unspecified)",
                path.display()
            )
        })?,
    };
    let skills = lenient_route_string_list(object.get("skills"), "skills", false, &mut warnings);
    let matched_workflows = lenient_route_string_list(
        object.get("matched_workflows"),
        "matched_workflows",
        false,
        &mut warnings,
    );
    let prompt_focus = lenient_route_text(
        object.get("prompt_focus"),
        "prompt_focus",
        true,
        &mut warnings,
    )
    .unwrap_or_default();
    let linked_issues = parse_linked_issues(object.get("linked_issues"), &mut warnings);
    let review_mode = lenient_route_text(
        object.get("review_mode"),
        "review_mode",
        true,
        &mut warnings,
    )
    .map(|mode| mode.trim().to_string())
    .filter(|mode| !mode.is_empty())
    .unwrap_or_else(|| "initial".to_string());
    let prior_state = parse_prior_state(object.get("prior_state"), &mut warnings);
    Ok(RouteFile {
        input: RouteInput::new(primary_workflow, door, model_tier)
            .with_skills(skills)
            .with_matched_workflows(matched_workflows)
            .with_prompt_focus(prompt_focus)
            .with_linked_issues(linked_issues)
            .with_review_mode(review_mode)
            .with_prior_state(prior_state),
        object: object.clone(),
        warnings: warnings.into_messages(),
    })
}

/// Reads the staged scan metadata JSON file outside the reviewed checkout.
fn read_scan_metadata_file(
    path: &Path,
    checkout: Option<&Path>,
) -> Result<review_kernel::scan::ScanMetadata, String> {
    let resolved = review_kernel::scan::resolve_trusted_scan_path(
        path,
        checkout,
        "scan metadata file",
        false,
    )?;
    let bytes = review_kernel::scan::read_bounded_nofollow(
        &resolved,
        review_kernel::scan::MAX_METADATA_BYTES,
    )
    .map_err(|err| format!("scan metadata file {}: {err}", path.display()))?;
    review_kernel::scan::parse_metadata(&bytes)
        .map_err(|err| format!("scan metadata file {} is invalid: {err}", path.display()))
}

/// Loads the trusted Action bundle for a review run. When `--bundle-dir` (or any external
/// symlink leading to it) enters the reviewed `--repo` checkout, resolves symlinks one hop at a
/// time through the kernel path seam and stops the instant the path hits the checkout, so
/// checkout-controlled deletions or directory symlinks never redirect a bundle (ADR-0003
/// invariant 7).
fn load_bundle_for_run(
    bundle_dir: &Path,
    repo: Option<(&Repo, &Path)>,
) -> Result<(plugin_markdown::Bundle, Vec<String>), String> {
    if let Some((repo, repo_dir)) = repo {
        let canon_repo = fs::canonicalize(repo_dir)
            .map_err(|e| format!("cannot resolve repo dir {}: {e}", repo_dir.display()))?;
        let guard = PathGuard {
            subject: "bundle path",
            forbidden_dir: None,
            allow_missing_parents: false,
        };
        match resolve_posix_path_until(bundle_dir, &guard, &canon_repo)? {
            ResolvedPosixPath::At { rest, .. } => {
                let mut parts = Vec::new();
                for component in rest.components() {
                    match component {
                        Component::Normal(part) => {
                            let part = part.to_str().ok_or_else(|| {
                                format!(
                                    "bundle path {} contains non-UTF-8 component",
                                    bundle_dir.display()
                                )
                            })?;
                            parts.push(part.to_string());
                        }
                        _ => {
                            return Err(format!(
                                "bundle path {} must not traverse inside the reviewed repository {}",
                                bundle_dir.display(),
                                repo_dir.display()
                            ));
                        }
                    }
                }
                return load_bundle_from_base_commit(repo, &parts.join("/"));
            }
            ResolvedPosixPath::Complete(resolved) => {
                if resolved.starts_with(&canon_repo) {
                    return Err(format!(
                        "bundle dir {} resolves inside the reviewed repository {}",
                        bundle_dir.display(),
                        repo_dir.display()
                    ));
                }
                if canon_repo.starts_with(&resolved) {
                    return Err(format!(
                        "bundle dir {} must not be an ancestor of the reviewed repository {}",
                        bundle_dir.display(),
                        repo_dir.display()
                    ));
                }
                return plugin_markdown::load_all_bundled(&resolved)
                    .map(|bundle| (bundle, Vec::new()))
                    .map_err(|e| e.to_string());
            }
        }
    }
    plugin_markdown::load_all_bundled(bundle_dir)
        .map(|bundle| (bundle, Vec::new()))
        .map_err(|e| e.to_string())
}

fn load_bundle_from_base_commit(
    repo: &Repo,
    prefix: &str,
) -> Result<(plugin_markdown::Bundle, Vec<String>), String> {
    let join_repo = |sub: &str| -> String {
        if prefix.is_empty() {
            sub.to_string()
        } else {
            format!("{prefix}/{sub}")
        }
    };
    let read_base_utf8 = |path_str: &str| -> Result<String, String> {
        let repo_path = RepoPath::new(path_str)?;
        let bytes = repo
            .read_base_file(&repo_path, plugin_markdown::MAX_BUNDLE_FILE_BYTES)
            .map_err(|e| format!("{path_str}: base commit {}: {e}", repo.base().short()))?
            .ok_or_else(|| {
                format!(
                    "{path_str}: was not found in the base commit {}",
                    repo.base().short()
                )
            })?;
        String::from_utf8(bytes).map_err(|_| {
            format!(
                "{path_str}: the copy in the base commit {} is not valid UTF-8",
                repo.base().short()
            )
        })
    };

    let wf_dir = join_repo("workflows");
    let wf_prefix = RepoPath::new(&wf_dir)?;
    let wf_listing = repo
        .list_base_tree(Some(&wf_prefix))
        .map_err(|e| format!("{wf_dir}: {e}"))?;
    let mut wf_paths: Vec<String> = wf_listing
        .entries
        .into_iter()
        .filter_map(|entry| {
            let rel = entry.path.strip_prefix(&format!("{wf_dir}/"))?;
            if !rel.contains('/') && rel.ends_with(".json") {
                Some(entry.path)
            } else {
                None
            }
        })
        .collect();
    wf_paths.sort();
    let mut workflows = Vec::with_capacity(wf_paths.len());
    for path in wf_paths {
        let text = read_base_utf8(&path)?;
        workflows.push((path, text));
    }

    let ag_dir = join_repo("agents");
    let ag_prefix = RepoPath::new(&ag_dir)?;
    let ag_listing = repo
        .list_base_tree(Some(&ag_prefix))
        .map_err(|e| format!("{ag_dir}: {e}"))?;
    let mut ag_paths: Vec<String> = ag_listing
        .entries
        .into_iter()
        .filter_map(|entry| {
            let rel = entry.path.strip_prefix(&format!("{ag_dir}/"))?;
            if !rel.contains('/') && rel.ends_with(".md") {
                Some(entry.path)
            } else {
                None
            }
        })
        .collect();
    ag_paths.sort();
    let mut reviewers = Vec::with_capacity(ag_paths.len());
    for path in ag_paths {
        let name = Path::new(&path)
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("{path}: reviewer filename is not valid UTF-8"))?
            .to_string();
        let text = read_base_utf8(&path)?;
        reviewers.push((path, name, text));
    }

    let sk_dir = join_repo("skills");
    let sk_prefix = RepoPath::new(&sk_dir)?;
    let sk_listing = repo
        .list_base_tree(Some(&sk_prefix))
        .map_err(|e| format!("{sk_dir}: {e}"))?;
    let mut sk_entries: Vec<(String, String)> = Vec::new();
    let mut sk_references: Vec<(String, String, String)> = Vec::new();
    for entry in &sk_listing.entries {
        let Some(rel) = entry.path.strip_prefix(&format!("{sk_dir}/")) else {
            continue;
        };
        let parts: Vec<&str> = rel.split('/').collect();
        if parts.len() == 2 && !parts[0].is_empty() && parts[1] == "SKILL.md" {
            sk_entries.push((entry.path.clone(), parts[0].to_string()));
        } else if parts.len() == 3
            && !parts[0].is_empty()
            && parts[1] == "references"
            && parts[2].ends_with(".md")
            && !parts[2].contains('/')
        {
            let name = parts[2].trim_end_matches(".md").to_string();
            if !name.is_empty() {
                sk_references.push((parts[0].to_string(), name, entry.path.clone()));
            }
        }
    }
    sk_entries.sort();
    let mut skills = Vec::with_capacity(sk_entries.len());
    for (path, dir_name) in sk_entries {
        let text = read_base_utf8(&path)?;
        skills.push((path, Some(dir_name), text));
    }

    let mut bundle = plugin_markdown::Bundle::load_from_parts(
        &wf_dir,
        &ag_dir,
        &sk_dir,
        workflows,
        reviewers,
        skills,
        Source::Repo,
        Some(repo.base().to_string()),
    )
    .map_err(|e| e.to_string())?;
    let mut warnings = Vec::new();
    for (skill_dir, name, path) in sk_references {
        let loaded = bundle
            .skills
            .values()
            .any(|spec| spec.directory.as_deref() == Some(skill_dir.as_str()));
        if !loaded {
            warnings.push(format!(
                "bundle reference `{path}`: no skill loaded from directory `{skill_dir}`; skipping"
            ));
            continue;
        }
        let text = read_base_utf8(&path)?;
        if !bundle.add_skill_reference(&skill_dir, &name, text) {
            warnings.push(format!(
                "bundle reference `{path}`: no skill loaded from directory `{skill_dir}`; skipping"
            ));
        }
    }
    Ok((bundle, warnings))
}

/// Validates every bundled review profile, reviewer, and skill under `bundle_dir` and verifies
/// each profile builds a valid pass against the shared result-block schema (FF-0002-6).
fn check_bundle(bundle_dir: &Path) -> Result<String, String> {
    let bundle = plugin_markdown::load_all_bundled(bundle_dir).map_err(|e| e.to_string())?;
    let profile_count = bundle.profiles.len();
    let reviewer_count = bundle.reviewers.len();
    let skill_count = bundle.skills.len();
    let profile_specs: Vec<(String, String, bool)> = bundle
        .profiles
        .values()
        .map(|p| {
            let lists_refuter = p
                .subagents
                .iter()
                .any(|name| name == plugin_markdown::REFUTER_REVIEWER);
            (p.name.clone(), p.model_tier.clone(), lists_refuter)
        })
        .collect();
    let plugin = plugin_markdown::MarkdownProfile::new(bundle.clone(), plugin_schema::SCHEMA_TEXT)
        .map_err(|e| e.to_string())?;
    let with_refuter = plugin_markdown::MarkdownProfile::new(bundle, plugin_schema::SCHEMA_TEXT)
        .map_err(|e| e.to_string())?
        .with_refuter(true);
    for (name, tier, lists_refuter) in profile_specs {
        let route = RouteInput::new(&name, Door::OneWayDoor, &tier);
        plugin
            .pass(&route)
            .map_err(|e| format!("profile `{name}` failed pass construction: {e}"))?;
        // A profile with its own `refuter` subagent is valid while the key is off. A run that
        // turns the key on reports the clash itself, so the check skips that build.
        if !lists_refuter {
            with_refuter.pass(&route).map_err(|e| {
                format!(
                    "profile `{name}` failed pass construction with `settings.refuter: true`: {e}"
                )
            })?;
        }
    }
    Ok(format!(
        "bundle ok: {profile_count} profiles, {reviewer_count} reviewers, {skill_count} skills"
    ))
}

/// What a finished review wrote.
enum Wrote {
    Files,
    /// No sink is on, so the review wrote nothing.
    Nothing,
    /// Route marked the pull request as skipped; no model ran and nothing was written.
    Skipped,
}

/// Collects the harness's own private paths that the shell sandbox must never mount or expose:
/// the output directory, the operator layer's files, the custom catalogs and operator declarative
/// files (including resolved companion prompts) it declares, `--route`, and an explicit
/// `--attempt-summary` target.
fn harness_private_paths(args: &Args, extra_operator_paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = vec![args.out_dir.clone()];
    if let Some(path) = &args.config.operator_file {
        paths.push(path.clone());
    }
    if let Some(path) = &args.config.action_inputs {
        paths.push(path.clone());
    }
    if let Some(path) = &args.scan_metadata {
        paths.push(path.clone());
    }
    if let Some(path) = &args.route {
        paths.push(path.clone());
    }
    paths.extend(extra_operator_paths.iter().cloned());
    if let Some(path) = &args.attempt_summary {
        paths.push(path.clone());
    }
    if let Some(path) = &args.telemetry_log {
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
        if let Some(path) = &args.fake.requests {
            paths.push(path.clone());
        }
    }
    paths
}

/// Returns the warning for a bundled skills directory that the kernel refuses to mount, or `None`
/// when the directory can be mounted. A refused directory skips the mount, so bundled skill scripts
/// such as `quote_check.py` cannot run in the shell.
fn bundled_skills_mount_refusal(
    dir: &Path,
    runner_temp: Option<&Path>,
    private_paths: &[PathBuf],
) -> Option<String> {
    let resolved = resolve_path(dir);
    if let Some(runner_temp) = runner_temp
        && is_within(&resolved, &resolve_path(runner_temp))
    {
        return Some(format!(
            "bundled skills directory `{}` is inside RUNNER_TEMP. The bundled skills mount is skipped, so bundled skill scripts such as quote_check.py cannot run in the shell.",
            dir.display()
        ));
    }
    for private in private_paths {
        if is_within(&resolved, &resolve_path(private)) {
            return Some(format!(
                "bundled skills directory `{}` is inside a harness private path. The bundled skills mount is skipped, so bundled skill scripts such as quote_check.py cannot run in the shell.",
                dir.display()
            ));
        }
    }
    None
}

/// Runs one review with the operator layer already read and `secrets` already holding explicit
/// and built-in catalog credentials. The run-time budget counts from `run_started`, the start of
/// the CLI, so setup time is part of it for the shell sandbox and the review alike. Updates `secrets_slot` (and the panic hook when requested) as
/// custom catalog defaults and origin credentials resolve, so every line from here through `main`
/// is redacted.
fn run(
    args: &Args,
    operator: config::UnloadedOperator,
    run_started: Instant,
    log: &mut dyn Write,
    secrets_slot: &mut Arc<Secrets>,
    update_panic_hook: bool,
) -> Result<Wrote, Failure> {
    let invalid = |message: String| Failure::from((EXIT_INVALID_INPUT, message));
    // Load every readable custom catalog and register all discovered credentials before any error
    // or output check can print a path or a diagnostic that holds a custom-catalog credential.
    // The kernel hides operator and catalog error details while that discovery is incomplete.
    let config::LoadedOperator { operator, catalogs } = operator.load_catalogs();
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
    // Read `--route` early so `skip: true` exits cleanly without touching `--out-dir`, resolving
    // chains, or calling any provider.
    let (route, route_warnings) = match args.route.as_deref() {
        Some(path) => {
            let route_file =
                read_route_file(path).map_err(|e| invalid(format!("invalid input: {e}")))?;
            (Some(route_file.input), route_file.warnings)
        }
        None => (None, Vec::new()),
    };
    for warning in &route_warnings {
        say(log, secrets_slot, "bytemark-review: warning: ", warning);
    }
    if route.as_ref().is_some_and(|r| r.skip) {
        return Ok(Wrote::Skipped);
    }
    // Refuse a reused output directory before the review starts, so a failed run cannot leave
    // an earlier review's files looking like its own.
    plugin_json_file::check_fresh(&args.out_dir)
        .map_err(|e| invalid(format!("invalid input or config: {}", e.message())))?;

    let scan_context = match (&args.trusted_skills_dir, &args.scan_metadata) {
        (Some(results_dir), Some(metadata_path)) => {
            let checkout = args.repo.as_ref().map(|repo| repo.dir.as_path());
            let skills_dir = review_kernel::scan::resolve_trusted_skills_dir(results_dir, checkout)
                .map_err(|e| invalid(format!("invalid input: {e}")))?;
            let metadata = read_scan_metadata_file(metadata_path, checkout)
                .map_err(|e| invalid(format!("invalid input: {e}")))?;
            Some(review_kernel::scan::ScanContext::new(metadata, skills_dir))
        }
        _ => None,
    };

    let mut setup = setup(args, secrets_slot, custom_rows).map_err(invalid)?;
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
        .map_err(Failure::from)?;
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

    let repo_ref = repo.as_ref().map(|(r, _)| r);
    let repo_dir_ref = args.repo.as_ref().map(|r| r.dir.as_path());
    let declarative = config
        .read_declarative_entries(repo_ref)
        .map_err(|e| invalid(format!("invalid config: {e}")))?;
    let loaded_rules = config
        .read_rules_entries(repo_ref, repo_dir_ref)
        .map_err(|e| invalid(format!("invalid config: {e}")))?;
    let mut private_operator_paths = catalog_paths;
    for entry in &declarative {
        if let Some(local) = &entry.local_path {
            private_operator_paths.push(local.clone());
        }
    }
    private_operator_paths.extend(loaded_rules.operator_paths);
    let in_diff_active = {
        #[cfg(feature = "in-diff")]
        {
            config.is_active(PluginKind::Filters, plugin_in_diff::ID)
        }
        #[cfg(not(feature = "in-diff"))]
        {
            false
        }
    };
    if !in_diff_active {
        for file in loaded_rules.rules.filter_rule_files() {
            say(
                log,
                secrets_slot,
                "bytemark-review: warning: ",
                &format!(
                    "rules file `{file}`: the `filters` section is not applied because the `in-diff` filter is disabled; structural `checks` remain active and the review continues without dropping findings"
                ),
            );
        }
    }

    let mut bundle = match &args.bundle_dir {
        Some(dir) => {
            let (bundle, warnings) = load_bundle_for_run(dir, repo_ref.zip(repo_dir_ref))
                .map_err(|e| invalid(format!("invalid bundle: {e}")))?;
            for warning in warnings {
                say(log, secrets_slot, "bytemark-review: warning: ", &warning);
            }
            bundle
        }
        None => plugin_markdown::Bundle::empty(),
    };
    for entry in &declarative {
        match entry.kind {
            DeclarativeKind::Profile => {
                bundle
                    .add_profile_text(
                        &entry.path,
                        &entry.text,
                        entry.source,
                        entry.sha.clone(),
                        |rel| {
                            if let Some(local) =
                                config::resolve_declarative_companion_local_path(entry, rel)
                            {
                                private_operator_paths.push(local);
                            }
                            config::read_declarative_companion(entry, rel, repo_ref)
                        },
                    )
                    .map_err(|e| invalid(format!("invalid profile: {e}")))?;
            }
            DeclarativeKind::Skill => {
                bundle
                    .add_skill_text(&entry.path, &entry.text, entry.source, entry.sha.clone())
                    .map_err(|e| invalid(format!("invalid skill: {e}")))?;
            }
        }
    }
    let loaded_extra_skills: Vec<Skill> = if route.is_none() {
        bundle
            .extra_skills
            .iter()
            .filter_map(|name| bundle.skills.get(name))
            .map(|spec| {
                let mut skill = Skill::new("default", &spec.name, spec.source, &spec.body);
                if let Some(sha) = &spec.sha {
                    skill = skill.with_sha(sha.clone());
                }
                skill
            })
            .collect()
    } else {
        Vec::new()
    };
    let private_paths = harness_private_paths(args, &private_operator_paths);
    let bundled_skills_root = bundle.skills_root().map(Path::to_path_buf);
    let structural_rules = loaded_rules.rules.structural;
    let filter_rules = loaded_rules.rules.filter;
    let markdown_profile =
        plugin_markdown::MarkdownProfile::new(bundle, plugin_schema::SCHEMA_TEXT)
            .and_then(|profile| profile.with_structural_rules(structural_rules.clone()))
            .map(|profile| profile.with_refuter(config.refuter.value))
            .map_err(|e| invalid(format!("invalid profile: {e}")))?;
    setup.registry.push(Registered::new(
        Form::BuiltIn,
        PluginSlot::Profile(Box::new(markdown_profile)),
    ));

    let mut registry = review_kernel::active(setup.registry, &config);
    // After `active`, so the guard joins the end of the list and the required `budget` guard,
    // which `setup` registers, runs before it.
    #[cfg(feature = "spin-loop")]
    if config.is_active(PluginKind::Guards, plugin_spin_loop::ID) {
        registry.push(Registered::new(
            Form::BuiltIn,
            PluginSlot::Guard(Box::new(plugin_spin_loop::SpinLoopGuard::new(
                config.spin_loop_max_identical_calls.value,
            ))),
        ));
    }
    if !observers_on(args) {
        registry.retain(|e| e.config_kind() != Some(PluginKind::Observers));
    } else if let Some(observer) =
        telemetry_observer_entry(args, &config, secrets_slot.as_ref(), log)
    {
        registry.push(observer);
    }
    let effective_bounds = config.effective_output_bounds();
    // One deadline for the whole run: the shell sandbox and the review both stop at it.
    let run_deadline = run_started.checked_add(config.run_time.value.as_std());
    let runner_temp = std::env::var_os("RUNNER_TEMP")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let sandbox_config = args.repo.as_ref().map(|repo_args| {
        let bundled_skills_dir = match &bundled_skills_root {
            Some(dir) => {
                match bundled_skills_mount_refusal(dir, runner_temp.as_deref(), &private_paths) {
                    Some(warning) => {
                        say(log, secrets_slot, "bytemark-review: warning: ", &warning);
                        None
                    }
                    None => Some(dir.clone()),
                }
            }
            None => None,
        };
        #[cfg(feature = "shell")]
        let shell_id = plugin_shell::ID;
        #[cfg(not(feature = "shell"))]
        let shell_id = "shell";
        let shell_bound = effective_bounds
            .get(shell_id)
            .copied()
            .unwrap_or(config::DEFAULT_OUTPUT_BOUND);
        let mut sandbox_config =
            SandboxConfig::new(&repo_args.dir, credential_envs.iter().cloned())
                .with_timeouts(
                    config.shell.command_timeout.value.as_std(),
                    config.shell.max_command_timeout.value.as_std(),
                )
                .with_output_bound(shell_bound)
                .with_harness_private_paths(private_paths)
                .with_extra_env(granted_env);
        if let Some(scan) = &scan_context {
            sandbox_config =
                sandbox_config.with_trusted_skills_dir(scan.skills_dir().to_path_buf());
        }
        if let Some(dir) = &bundled_skills_dir {
            sandbox_config = sandbox_config.with_bundled_skills_dir(dir);
        }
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
        .with_filter_rules(filter_rules)
        .with_retry_limits(config.retry_limits())
        .with_run_time(config.run_time.value.as_std())
        .with_max_turns(config.max_turns.value)
        .with_max_tool_output_bytes_per_pass(
            usize::try_from(config.max_tool_output_bytes_per_pass.value).unwrap_or(usize::MAX),
        );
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
    host = attach_github_pr(host, args, reviewed_head)
        .map_err(|e| invalid(format!("invalid input: {e}")))?;
    if let Some(scan) = scan_context {
        host = host.with_scan_context(scan);
    }

    let (request, subagent_passes, selected_tier): (Request, Vec<ReviewPass>, Option<String>) =
        if let Some(route) = &route {
            let pass = host
                .profile_pass(plugin_markdown::ID, route)
                .map_err(|e| invalid(format!("invalid profile or route: {e}")))?;
            if let Some(allowlist) = pass.tool_allowlist.clone() {
                host = host.with_tool_allowlist(Some(allowlist));
            }
            if !pass.tool_denylist.is_empty() {
                host = host.with_tool_denylist(pass.tool_denylist.clone());
            }
            if let Some(pass_run_time) = pass.budget.run_time {
                let tighter = config.run_time.value.as_std().min(pass_run_time);
                host = host.with_run_time(tighter);
                if let Some(tighter_deadline) = run_started.checked_add(tighter) {
                    host = host.with_run_deadline(tighter_deadline);
                }
            }
            if let Some(token_limit) = pass.budget.token_limit {
                host = host.with_token_limit(Some(token_limit));
            }
            let tier = if let Some(cli_tier) = &args.tier {
                Some(cli_tier.clone())
            } else if !pass.model_tier.is_empty()
                && pass.model_tier != "none"
                && (!config.chains.is_empty() || args.provider.is_none())
            {
                Some(pass.model_tier.clone())
            } else if args.provider.is_none() {
                return Err(invalid(
                    "invalid route: route lacks a usable `model_tier` and neither `--tier` nor `--provider` was set"
                        .to_string(),
                ));
            } else {
                None
            };
            let req = pass.to_request();
            (req, pass.subagent_passes, tier)
        } else {
            let mut req = setup.request;
            if !loaded_extra_skills.is_empty() {
                req.skills.extend(loaded_extra_skills);
            }
            if !structural_rules.is_empty() {
                let block = render_structural_rules_block(&structural_rules)
                    .map_err(|e| invalid(format!("invalid config: {e}")))?;
                if let Some(block) = block {
                    let mut sys = req.system_prompt.unwrap_or_default();
                    sys.push_str(STRUCTURAL_RULES_SYSTEM_INSTRUCTIONS);
                    req.system_prompt = Some(sys);
                    if !req.prompt.is_empty() {
                        if !req.prompt.ends_with('\n') {
                            req.prompt.push('\n');
                        }
                        req.prompt.push('\n');
                    }
                    req.prompt.push_str(&block);
                }
            }
            let tier = args.tier.clone().or_else(|| {
                config
                    .chains
                    .keys()
                    .any(|t| t.as_str() == "default")
                    .then(|| "default".to_string())
            });
            (req, Vec::new(), tier)
        };

    let resolved_chain = if let Some(tier) = selected_tier.as_deref() {
        let (chain, warnings) = config
            .resolve_chain(tier, &model_catalog, |env| {
                std::env::var(env).is_ok_and(|v| !v.is_empty())
            })
            .map_err(Failure::from)?;
        for warning in warnings {
            say(log, secrets_slot, "bytemark-review: warning: ", &warning);
        }
        Some(chain)
    } else {
        None
    };

    let outcome = if let Some(chain) = &resolved_chain {
        host.review_chain_with_subagents(
            chain,
            args.provider.as_deref(),
            &request,
            &subagent_passes,
            &args.out_dir,
        )
    } else {
        let provider = args
            .provider
            .as_deref()
            .expect("parse_args requires --provider, --tier or --route");
        host.review_with_subagents(provider, &request, &subagent_passes, &args.out_dir)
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
        Err(e) => Err((EXIT_REVIEW_FAILED, format!("the review failed: {e}")).into()),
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
        Ok(Parsed::CheckBundle(bundle_dir)) => {
            return match check_bundle(&bundle_dir) {
                Ok(summary) => {
                    say(&mut io::stdout(), &early, "bytemark-review: ", &summary);
                    ExitCode::SUCCESS
                }
                Err(message) => {
                    say(
                        &mut io::stderr(),
                        &early,
                        "bytemark-review: ",
                        &format!("invalid bundle: {message}"),
                    );
                    ExitCode::from(EXIT_INVALID_INPUT)
                }
            };
        }
        Ok(Parsed::StageOperatorConfig(staged)) => {
            return match config::resolve_operator_config(
                &staged.source,
                &staged.repo,
                &staged.base,
                &staged.stage_dir,
            ) {
                Ok(Some(path)) => {
                    if let Err(e) = writeln!(io::stdout(), "{}", path.display()) {
                        say(
                            &mut io::stderr(),
                            &early,
                            "bytemark-review: ",
                            &format!("cannot write the staged operator-config path: {e}"),
                        );
                        return ExitCode::from(EXIT_INVALID_INPUT);
                    }
                    ExitCode::SUCCESS
                }
                Ok(None) => ExitCode::SUCCESS,
                Err(e) => {
                    say(
                        &mut io::stderr(),
                        &early,
                        "bytemark-review: ",
                        &e.to_string(),
                    );
                    ExitCode::from(EXIT_INVALID_INPUT)
                }
            };
        }
        Ok(Parsed::Engine(command)) => {
            return match command.execute() {
                Ok(text) => {
                    let mut stdout = io::stdout();
                    let _ = stdout.write_all(text.as_bytes());
                    let _ = stdout.flush();
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    let _ = writeln!(io::stderr(), "bytemark-review: {error}");
                    ExitCode::from(EXIT_INVALID_INPUT)
                }
            };
        }
        Ok(Parsed::NormalizeResult(args)) => {
            return match normalize_result_file(&args) {
                Ok(()) => {
                    say(
                        &mut io::stdout(),
                        &early,
                        "bytemark-review: ",
                        &format!("wrote {}", args.output.display()),
                    );
                    ExitCode::SUCCESS
                }
                Err(message) => {
                    say(&mut io::stderr(), &early, "bytemark-review: ", &message);
                    ExitCode::from(EXIT_INVALID_INPUT)
                }
            };
        }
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
        Ok(Wrote::Skipped) => {
            say(
                &mut io::stdout(),
                &secrets,
                "bytemark-review: ",
                "route marks this pull request as skipped; no model called and no review written",
            );
            ExitCode::SUCCESS
        }
        Err(Failure {
            code,
            message,
            startup_error,
        }) => {
            // Any warning goes first, so the error that stopped the run stays the last line.
            if let Some(error) = startup_error
                && let Err(e) = write_startup_error(&args.out_dir, &error)
            {
                say(
                    &mut io::stderr(),
                    &secrets,
                    "bytemark-review: warning: ",
                    &format!("could not write {STARTUP_ERROR_FILE}: {e}"),
                );
            }
            // Plugin messages can quote a secret, so the error passes the secret store too.
            say(&mut io::stderr(), &secrets, "bytemark-review: ", &message);
            ExitCode::from(code)
        }
    }
}

#[cfg(all(test, feature = "test-provider", feature = "pr-context"))]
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
        let gh = github_fixture::load(&fx_dir).unwrap();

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
            .with_github_pr_fixture(gh);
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
        let catalogs = config::read_operator(&args.config).load_catalogs().catalogs;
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

        // `--route` inside the checkout is a protected path.
        let route_in_checkout = checkout.join("route.json");
        fs::write(&route_in_checkout, r#"{"primary_workflow":"default"}"#).unwrap();
        let argv = [
            OsString::from("--provider"),
            OsString::from("fake"),
            OsString::from("--route"),
            route_in_checkout.clone().into_os_string(),
            OsString::from("--out-dir"),
            root.join("out").into_os_string(),
        ];
        let Ok(Parsed::Run(args)) = parse_args(argv) else {
            panic!("route arguments parse");
        };
        let private = harness_private_paths(&args, &[]);
        assert!(private.contains(&route_in_checkout), "{private:?}");
        let err = workspace_check(&checkout, &private).expect_err("route in the checkout");
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");

        // A resolved operator companion prompt inside the checkout is a protected path.
        let companion_in_checkout = checkout.join("companion.md");
        fs::write(&companion_in_checkout, "---\napi: 1\n---\nPrompt.\n").unwrap();
        let entry = config::LoadedDeclarative {
            kind: DeclarativeKind::Profile,
            path: root.join("operator/profile.md").display().to_string(),
            source: Source::Operator,
            sha: None,
            local_path: Some(root.join("operator/profile.md")),
            text: "---\napi: 1\nprompt: ../checkout/companion.md\n---\n".to_string(),
        };
        let resolved_companion =
            config::resolve_declarative_companion_local_path(&entry, "../checkout/companion.md")
                .expect("operator companion resolves a local path");
        let argv = [
            OsString::from("--provider"),
            OsString::from("fake"),
            OsString::from("--out-dir"),
            root.join("out").into_os_string(),
        ];
        let Ok(Parsed::Run(args)) = parse_args(argv) else {
            panic!("base arguments parse");
        };
        let private = harness_private_paths(&args, &[resolved_companion]);
        let err = workspace_check(&checkout, &private).expect_err("companion in the checkout");
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");

        // `--scan-metadata` inside the checkout is a protected path, and the staged scan metadata
        // file is hidden from the shell.
        let scan_metadata = checkout.join("scan-metadata.json");
        fs::write(
            &scan_metadata,
            r#"{"version":1,"phase":"done","statuses":[]}"#,
        )
        .unwrap();
        let argv = [
            OsString::from("--provider"),
            OsString::from("fake"),
            OsString::from("--skills-root"),
            root.join("skills").into_os_string(),
            OsString::from("--scan-metadata"),
            scan_metadata.clone().into_os_string(),
            OsString::from("--out-dir"),
            root.join("out").into_os_string(),
        ];
        let Ok(Parsed::Run(args)) = parse_args(argv) else {
            panic!("scan arguments parse");
        };
        let private = harness_private_paths(&args, &[]);
        assert!(private.contains(&scan_metadata), "{private:?}");
        let err = workspace_check(&checkout, &private).expect_err("scan metadata in the checkout");
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    }
}

#[cfg(test)]
mod bundled_skills_mount_refusal_tests {
    use std::fs;

    use super::*;

    #[test]
    fn refusal_warns_for_runner_temp_and_private_paths_and_allows_other_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let runner_temp = root.join("runner-temp");
        let bundle = runner_temp.join("bundle/skills");
        fs::create_dir_all(&bundle).unwrap();
        let private = root.join("private");
        let private_bundle = private.join("skills");
        fs::create_dir_all(&private_bundle).unwrap();
        let outside = root.join("outside/skills");
        fs::create_dir_all(&outside).unwrap();

        let warning = bundled_skills_mount_refusal(&bundle, Some(&runner_temp), &[])
            .expect("a bundle inside RUNNER_TEMP is refused");
        assert!(warning.contains("inside RUNNER_TEMP"), "{warning}");
        assert!(
            warning.contains(
                "The bundled skills mount is skipped, so bundled skill scripts such as quote_check.py cannot run in the shell."
            ),
            "{warning}"
        );
        assert!(!warning.contains("shell stays on"), "{warning}");

        let warning =
            bundled_skills_mount_refusal(&private_bundle, None, std::slice::from_ref(&private))
                .expect("a bundle inside a harness private path is refused");
        assert!(
            warning.contains("inside a harness private path"),
            "{warning}"
        );
        assert!(
            warning.contains(
                "The bundled skills mount is skipped, so bundled skill scripts such as quote_check.py cannot run in the shell."
            ),
            "{warning}"
        );
        assert!(!warning.contains("shell stays on"), "{warning}");

        assert!(
            bundled_skills_mount_refusal(&outside, Some(&runner_temp), &[private]).is_none(),
            "a bundle outside RUNNER_TEMP and every private path is allowed"
        );
        assert!(
            bundled_skills_mount_refusal(&bundle, None, &[]).is_none(),
            "no RUNNER_TEMP leaves the mount in place"
        );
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

    #[cfg(feature = "read")]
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

    #[cfg(feature = "read")]
    #[test]
    fn anthropic_multi_turn_replays_thinking_blocks_with_adaptive_effort_and_cache_control() {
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

        let turn1 = br#"{"id":"msg_1","type":"message","role":"assistant","stop_reason":"tool_use","content":[{"type":"thinking","thinking":"Need to read README.","signature":"sig_turn_1"},{"type":"redacted_thinking","data":"opaque_turn_1"},{"type":"text","text":"Reading README.md"},{"type":"tool_use","id":"t1","name":"read","input":{"path":"README.md"}}],"usage":{"input_tokens":100,"output_tokens":40,"cache_creation_input_tokens":200,"cache_read_input_tokens":0}}"#;
        let turn2 = br###"{"id":"msg_2","type":"message","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"## Summary\nLooks good.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n"}],"usage":{"input_tokens":50,"output_tokens":30,"cache_creation_input_tokens":0,"cache_read_input_tokens":300}}"###;
        let (transport, recorded) = ScriptedTransport::new(
            "https://api.anthropic.com",
            vec![
                Ok(HttpResponse::new(200, vec![], turn1.to_vec())),
                Ok(HttpResponse::new(200, vec![], turn2.to_vec())),
            ],
        );
        let chain = vec![CatalogRow::new(
            "anthropic/claude-sonnet-5-5#high",
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com",
        )];
        let out = tempfile::tempdir().unwrap();
        let host = Host::load(registry).unwrap().with_http_transport(transport);
        let req = Request::new("Review this repo.").with_system_prompt("Be thorough.");
        let result = host
            .review_chain(&chain, None, &req, &out.path().join("out"))
            .unwrap();
        assert_eq!(result.merge_risk, 1);

        let sent = recorded.lock().unwrap();
        assert_eq!(sent.len(), 2);

        let body1: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
        assert_eq!(body1["thinking"], serde_json::json!({ "type": "adaptive" }));
        assert_eq!(
            body1["output_config"],
            serde_json::json!({ "effort": "high" })
        );
        assert!(body1["max_tokens"].as_u64().unwrap() >= 20480);

        let body2: serde_json::Value = serde_json::from_slice(&sent[1].body).unwrap();
        let assistant_blocks = body2["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks.len(), 4, "{body2}");
        assert_eq!(assistant_blocks[0]["type"], "thinking");
        assert_eq!(assistant_blocks[0]["thinking"], "Need to read README.");
        assert_eq!(assistant_blocks[0]["signature"], "sig_turn_1");
        assert_eq!(assistant_blocks[1]["type"], "redacted_thinking");
        assert_eq!(assistant_blocks[1]["data"], "opaque_turn_1");
        assert_eq!(assistant_blocks[2]["type"], "text");
        assert_eq!(assistant_blocks[3]["type"], "tool_use");
        assert_eq!(
            body2["messages"][2]["content"][0]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
    }

    #[cfg(all(feature = "read", feature = "grep"))]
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
            telemetry_log: None,
            config: Sources {
                operator_file: Some(operator),
                ..Sources::default()
            },
            trusted_skills_dir: None,
            scan_metadata: None,
            repo: None,
            github: None,
            route: None,
            bundle_dir: None,
            #[cfg(feature = "test-provider")]
            fake: FakeArgs {
                answer: None,
                script: None,
                events: None,
                observers: Some("none".to_string()),
                github_fixture: None,
                requests: None,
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

#[cfg(test)]
mod feature_selection_tests {
    use super::*;

    #[test]
    fn scan_flag_options_are_listed_in_help() {
        // The ByteMark Action gate reads these option lines in `bytemark/harness.py`
        // (`_help_lists_option`, `SKILLS_ROOT_FLAG`, `SCAN_METADATA_FLAG`). Change both together.
        let help = usage();
        let lists_option = |flag: &str| {
            help.lines().any(|line| {
                line.strip_prefix("  ")
                    .and_then(|rest| rest.strip_prefix(flag))
                    .is_some_and(|after| after.is_empty() || after.starts_with([' ', '\t']))
            })
        };
        for flag in ["--skills-root", "--scan-metadata"] {
            assert!(
                lists_option(flag),
                "usage() options list must have a line for {flag} (see bytemark/harness.py):\n{help}"
            );
        }
    }

    #[test]
    fn telemetry_log_cli_and_opt_in_registry_match_feature_flag() {
        let help = usage();
        let argv = [
            OsString::from("--out-dir"),
            OsString::from("out"),
            OsString::from("--provider"),
            OsString::from("openai-chat"),
            OsString::from("--telemetry-log"),
            OsString::from("trace.jsonl"),
        ];
        if cfg!(feature = "telemetry-log") {
            assert!(help.contains("--telemetry-log"), "{help}");
            assert!(
                OPT_IN_PLUGINS
                    .iter()
                    .any(|(k, id)| *k == PluginKind::Observers && *id == "telemetry-log")
            );
            let parsed = parse_args(argv).expect("--telemetry-log must parse when enabled");
            assert!(matches!(parsed, Parsed::Run(args) if args.telemetry_log.is_some()));
        } else {
            assert!(!help.contains("--telemetry-log"), "{help}");
            assert!(
                !OPT_IN_PLUGINS
                    .iter()
                    .any(|(k, id)| *k == PluginKind::Observers && *id == "telemetry-log")
            );
            let err = parse_args(argv)
                .err()
                .expect("--telemetry-log must fail when compiled without telemetry-log");
            assert!(err.contains("telemetry-log"), "{err}");
        }
    }

    #[test]
    fn built_in_registry_matches_compiled_optional_plugin_features() {
        let args = Args {
            out_dir: PathBuf::from("out"),
            provider: Some("openai-chat".to_string()),
            tier: None,
            route: None,
            bundle_dir: None,
            attempt_summary: None,
            telemetry_log: None,
            config: Sources::default(),
            trusted_skills_dir: None,
            scan_metadata: None,
            repo: None,
            github: None,
            #[cfg(feature = "test-provider")]
            fake: FakeArgs {
                answer: None,
                script: None,
                events: None,
                requests: None,
                observers: None,
                github_fixture: None,
            },
        };
        let setup_out = setup(&args, &Secrets::default(), vec![]).expect("setup succeeds");
        let has = |kind: PluginKind, id: &str| {
            setup_out
                .registry
                .iter()
                .any(|e| e.config_kind() == Some(kind) && e.id() == Some(id))
        };
        assert_eq!(has(PluginKind::Tools, "read"), cfg!(feature = "read"));
        assert_eq!(
            has(PluginKind::Tools, "scan-read"),
            cfg!(feature = "scan-read")
        );
        assert_eq!(has(PluginKind::Tools, "grep"), cfg!(feature = "grep"));
        assert_eq!(has(PluginKind::Tools, "find"), cfg!(feature = "find"));
        assert_eq!(has(PluginKind::Tools, "jq"), cfg!(feature = "jq"));
        assert_eq!(has(PluginKind::Tools, "diff"), cfg!(feature = "diff"));
        assert_eq!(has(PluginKind::Tools, "git-log"), cfg!(feature = "git-log"));
        assert_eq!(
            has(PluginKind::Tools, "git-blame"),
            cfg!(feature = "git-blame")
        );
        assert_eq!(
            has(PluginKind::Tools, "github-pr"),
            cfg!(feature = "github-pr")
        );
        assert_eq!(has(PluginKind::Tools, "shell"), cfg!(feature = "shell"));
        assert_eq!(
            has(PluginKind::ContextPacks, "pr-context"),
            cfg!(feature = "pr-context")
        );
        assert_eq!(
            has(PluginKind::Filters, "in-diff"),
            cfg!(feature = "in-diff")
        );
        assert_eq!(
            has(PluginKind::Observers, "usage-log"),
            cfg!(feature = "usage-log")
        );
        assert_eq!(
            tools::BUILT_IN_TOOLS.iter().any(|tool| tool.id == "grep"),
            cfg!(feature = "grep")
        );
        assert_eq!(
            tools::BUILT_IN_TOOLS
                .iter()
                .any(|tool| tool.id == "scan-read"),
            cfg!(feature = "scan-read")
        );
    }

    #[test]
    fn compiled_out_optional_plugins_accept_disable_and_reject_enable_or_require() {
        let dir = tempfile::tempdir().unwrap();
        let args = Args {
            out_dir: dir.path().join("out"),
            provider: Some("openai-chat".to_string()),
            tier: None,
            route: None,
            bundle_dir: None,
            attempt_summary: None,
            telemetry_log: None,
            config: Sources::default(),
            trusted_skills_dir: None,
            scan_metadata: None,
            repo: None,
            github: None,
            #[cfg(feature = "test-provider")]
            fake: FakeArgs {
                answer: None,
                script: None,
                events: None,
                requests: None,
                observers: None,
                github_fixture: None,
            },
        };
        let setup_out = setup(&args, &Secrets::default(), vec![]).expect("setup succeeds");
        let ids = plugin_ids(&setup_out.registry);

        // `allow-bash: false` writes `plugins.tools.disable: [shell]` to Action inputs.
        let allow_bash_false = dir.path().join("action-inputs.yaml");
        fs::write(
            &allow_bash_false,
            "version: 1\nplugins:\n  tools:\n    disable: [shell]\n",
        )
        .unwrap();
        let cfg = config::load(
            &Sources {
                action_inputs: Some(allow_bash_false),
                operator_file: None,
            },
            None,
            &ids,
            &ModelCatalog::empty(),
        )
        .config
        .expect("allow-bash: false must succeed whether or not `shell` is compiled in");
        assert!(!cfg.is_active(PluginKind::Tools, "shell"));
        assert_eq!(
            review_kernel::config_shell_denial(&cfg),
            Some(plugin_api::ShellDenial::Operator)
        );

        // Every compiled-out optional plugin accepts `disable` as a clean no-op and rejects
        // `enable` and `require` with "not compiled into this binary".
        let defaults = Config::defaults(&ids);
        for &(kind, id) in COMPILED_OUT_PLUGINS {
            assert!(
                !defaults.is_active(kind, id),
                "compiled-out `{id}` must stay inactive in defaults"
            );
            let disable_path = dir.path().join(format!("disable-{id}.yaml"));
            fs::write(
                &disable_path,
                format!(
                    "version: 1\nplugins:\n  {}:\n    disable: [{id}]\n",
                    kind.key()
                ),
            )
            .unwrap();
            let merged = config::load(
                &Sources {
                    operator_file: Some(disable_path),
                    action_inputs: None,
                },
                None,
                &ids,
                &ModelCatalog::empty(),
            )
            .config
            .unwrap_or_else(|e| panic!("disable of compiled-out `{id}` must succeed: {e}"));
            assert!(!merged.is_active(kind, id));

            for key in ["enable", "require"] {
                let path = dir.path().join(format!("{key}-{id}.yaml"));
                fs::write(
                    &path,
                    format!(
                        "version: 1\nplugins:\n  {}:\n    {key}: [{id}]\n",
                        kind.key()
                    ),
                )
                .unwrap();
                let err = config::load(
                    &Sources {
                        operator_file: Some(path),
                        action_inputs: None,
                    },
                    None,
                    &ids,
                    &ModelCatalog::empty(),
                )
                .config
                .expect_err("compiled-out plugin must fail");
                assert!(
                    err.message.contains("not compiled into this binary"),
                    "{key} `{id}`: {err}"
                );
            }
        }
    }
}

#[cfg(test)]
mod normalize_result_tests {
    use super::*;

    fn harness_result(extra: Value) -> Value {
        let mut object = serde_json::json!({
            "schema_version": 1,
            "shell": {"state": "on"},
            "merge_risk": 2,
            "findings": []
        });
        if let Some(extra) = extra.as_object() {
            for (key, value) in extra {
                object
                    .as_object_mut()
                    .unwrap()
                    .insert(key.clone(), value.clone());
            }
        }
        object
    }

    #[test]
    fn harness_schema_version_must_be_integer_one() {
        for value in [
            serde_json::json!({"schema_version": true, "shell": {"state": "on"}, "merge_risk": 1}),
            serde_json::json!({"schema_version": 1.0, "shell": {"state": "on"}, "merge_risk": 1}),
            serde_json::json!({"schema_version": 2, "shell": {"state": "on"}, "merge_risk": 1}),
            serde_json::json!({"schema_version": "1", "shell": {"state": "on"}, "merge_risk": 1}),
            serde_json::json!({"shell": {"state": "on"}, "merge_risk": 1}),
        ] {
            let error = normalize_result_json(
                ResultKind::Harness,
                Door::Unspecified,
                ShellState::On,
                &value,
            )
            .unwrap_err();
            assert!(error.contains("schema_version"), "{value}: {error}");
        }
    }

    #[test]
    fn harness_shell_envelope_is_strict() {
        for (shell, expected) in [
            (None, "shell"),
            (Some(serde_json::json!("on")), "shell"),
            (
                Some(serde_json::json!({"state": "on", "reason": "operator"})),
                "unexpected",
            ),
            (Some(serde_json::json!({"state": "denied"})), "reason"),
            (
                Some(serde_json::json!({"state": "denied", "reason": ""})),
                "reason",
            ),
            (
                Some(serde_json::json!({"state": "denied", "reason": "operator", "extra": true})),
                "unexpected",
            ),
            (
                Some(serde_json::json!({"state": "denied", "reason": "manual"})),
                "unknown",
            ),
            (Some(serde_json::json!({"state": "off"})), "invalid"),
        ] {
            let mut value = serde_json::json!({"schema_version": 1, "merge_risk": 1});
            if let Some(shell) = shell {
                value
                    .as_object_mut()
                    .unwrap()
                    .insert("shell".to_string(), shell);
            }
            let error = normalize_result_json(
                ResultKind::Harness,
                Door::Unspecified,
                ShellState::On,
                &value,
            )
            .unwrap_err();
            assert!(error.contains(expected), "{value}: {error}");
        }
    }

    #[test]
    fn harness_result_strips_envelope_and_uses_its_shell_state() {
        let value = serde_json::json!({
            "schema_version": 1,
            "shell": {"state": "denied", "reason": "operator"},
            "accepted_model": "opencode/test",
            "merge_risk": 2,
            "blast_radius": {"proof_step": 5, "proven": true},
            "findings": []
        });
        let normalized = normalize_result_json(
            ResultKind::Harness,
            Door::OneWayDoor,
            ShellState::On,
            &value,
        )
        .unwrap();
        assert_eq!(normalized["merge_risk"], 3);
        assert_eq!(normalized["verdict"], "MERGE_WITH_CAUTION");
        assert_eq!(normalized["blast_radius"]["proof_step"], 3);
        assert_eq!(normalized["blast_radius"]["proven"], false);
        assert!(normalized.get("schema_version").is_none());
        assert!(normalized.get("shell").is_none());
        assert!(normalized.get("accepted_model").is_none());
        assert_eq!(
            normalized["guardrail_notes"],
            serde_json::json!([
                "Capped the Blast Radius proof step at 3 because bash was denied for this review.",
                "Raised Merge Risk to 3 because this one-way-door change has an unproven Blast Radius safety fact. The proof could not run because the operator turned the shell off."
            ])
        );

        let with_unknown = harness_result(serde_json::json!({"extra": true}));
        let error = normalize_result_json(
            ResultKind::Harness,
            Door::Unspecified,
            ShellState::On,
            &with_unknown,
        )
        .unwrap_err();
        assert!(error.contains("shared result-block schema"), "{error}");
    }

    #[test]
    fn opencode_result_validates_the_raw_block_before_normalizing() {
        let valid = serde_json::json!({
            "merge_risk": 1,
            "blast_radius": {"proof_step": 5, "proven": true},
            "findings": []
        });
        let normalized = normalize_result_json(
            ResultKind::OpenCode,
            Door::OneWayDoor,
            ShellState::Denied(ShellDenial::Sandbox),
            &valid,
        )
        .unwrap();
        assert_eq!(normalized["merge_risk"], 3);
        assert_eq!(normalized["blast_radius"]["proof_step"], 3);
        assert_eq!(normalized["blast_radius"]["proven"], false);

        for invalid in [
            serde_json::json!({"merge_risk": 1, "extra": true}),
            serde_json::json!({"merge_risk": 1, "findings": [{"id": "F1", "file": "a.rs", "severity": "low", "title": "T"}]}),
            serde_json::json!({"merge_risk": 1, "findings": [{"id": "F1", "file": "a.rs", "severity": "low", "title": "T", "summary": "S.", "extra": true}]}),
        ] {
            let error = normalize_result_json(
                ResultKind::OpenCode,
                Door::Unspecified,
                ShellState::On,
                &invalid,
            )
            .unwrap_err();
            assert!(
                error.contains("shared result-block schema"),
                "{invalid}: {error}"
            );
        }
    }

    #[test]
    fn normalize_args_parse_and_require_every_input() {
        let parsed = parse_args([
            OsString::from("--normalize-result"),
            OsString::from("--result-kind"),
            OsString::from("opencode"),
            OsString::from("--door"),
            OsString::from("one-way-door"),
            OsString::from("--shell"),
            OsString::from("denied:repo-config"),
            OsString::from("--input"),
            OsString::from("in.json"),
            OsString::from("--output"),
            OsString::from("out.json"),
        ])
        .unwrap();
        let Parsed::NormalizeResult(args) = parsed else {
            panic!("expected normalize-result mode");
        };
        assert_eq!(args.kind, ResultKind::OpenCode);
        assert_eq!(args.door, Door::OneWayDoor);
        assert_eq!(args.shell, ShellState::Denied(ShellDenial::RepoConfig));
        assert_eq!(args.input, PathBuf::from("in.json"));
        assert_eq!(args.output, PathBuf::from("out.json"));

        let parsed = parse_args([
            OsString::from("--normalize-result"),
            OsString::from("--result-kind"),
            OsString::from("harness"),
            OsString::from("--door"),
            OsString::from("two-way-door"),
            OsString::from("--input"),
            OsString::from("in.json"),
            OsString::from("--output"),
            OsString::from("out.json"),
        ])
        .unwrap();
        let Parsed::NormalizeResult(args) = parsed else {
            panic!("expected normalize-result mode");
        };
        assert_eq!(args.kind, ResultKind::Harness);
        assert_eq!(args.door, Door::TwoWayDoor);
        assert_eq!(args.shell, ShellState::On);
        assert_eq!(args.input, PathBuf::from("in.json"));

        for (argv, expected) in [
            (
                vec![
                    "--normalize-result",
                    "--input",
                    "in.json",
                    "--output",
                    "out.json",
                ],
                "needs `--result-kind`",
            ),
            (
                vec![
                    "--normalize-result",
                    "--result-kind",
                    "opencode",
                    "--door",
                    "unspecified",
                    "--shell",
                    "on",
                    "--output",
                    "out.json",
                ],
                "needs `--input`",
            ),
            (
                vec![
                    "--normalize-result",
                    "--result-kind",
                    "opencode",
                    "--door",
                    "unspecified",
                    "--shell",
                    "on",
                    "--input",
                    "in.json",
                ],
                "needs `--output`",
            ),
            (
                vec![
                    "--normalize-result",
                    "--result-kind",
                    "opencode",
                    "--shell",
                    "on",
                    "--input",
                    "in.json",
                    "--output",
                    "out.json",
                ],
                "needs `--door`",
            ),
            (
                vec![
                    "--normalize-result",
                    "--result-kind",
                    "harness",
                    "--input",
                    "in.json",
                    "--output",
                    "out.json",
                ],
                "needs `--door`",
            ),
            (
                vec![
                    "--normalize-result",
                    "--result-kind",
                    "opencode",
                    "--door",
                    "unspecified",
                    "--input",
                    "in.json",
                    "--output",
                    "out.json",
                ],
                "needs `--shell`",
            ),
            (
                vec![
                    "--normalize-result",
                    "--result-kind",
                    "harness",
                    "--door",
                    "unspecified",
                    "--shell",
                    "denied:operator",
                    "--input",
                    "in.json",
                    "--output",
                    "out.json",
                ],
                "`--shell` applies only to `--result-kind opencode`",
            ),
            (
                vec![
                    "--normalize-result",
                    "--result-kind",
                    "other",
                    "--door",
                    "unspecified",
                    "--shell",
                    "on",
                    "--input",
                    "in.json",
                    "--output",
                    "out.json",
                ],
                "takes opencode or harness",
            ),
            (
                vec![
                    "--normalize-result",
                    "--result-kind",
                    "opencode",
                    "--door",
                    "sideways",
                    "--shell",
                    "on",
                    "--input",
                    "in.json",
                    "--output",
                    "out.json",
                ],
                "`--door` takes one-way-door",
            ),
            (
                vec![
                    "--normalize-result",
                    "--result-kind",
                    "opencode",
                    "--door",
                    "unspecified",
                    "--shell",
                    "denied",
                    "--input",
                    "in.json",
                    "--output",
                    "out.json",
                ],
                "`--shell` takes on",
            ),
            (
                vec![
                    "--check-bundle",
                    "--normalize-result",
                    "--bundle-dir",
                    "b",
                    "--result-kind",
                    "opencode",
                    "--door",
                    "unspecified",
                    "--shell",
                    "on",
                    "--input",
                    "in.json",
                    "--output",
                    "out.json",
                ],
                "not both",
            ),
        ] {
            let error = match parse_args(argv.into_iter().map(OsString::from)) {
                Ok(_) => panic!("expected an argument error for {expected}"),
                Err(error) => error,
            };
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }
}
