//! End-to-end binary checks for the built-in `shell` Tool, FF-0003-10, the binary half of
//! FF-0003-11, and the `grants.env-allowlist` grant. The probe-failure case of FF-0003-11 runs in
//! process with the binary's plugins, since the binary's bwrap path is fixed.
//!
//! FF-0003-10 runs through the real `bytemark-review` binary and real `/usr/bin/bwrap`. On CI,
//! `BYTEMARK_REQUIRE_SANDBOX=1` enforces that `/usr/bin/bwrap` is present and usable (never
//! silently skipping). Locally, when `BYTEMARK_REQUIRE_SANDBOX` is unset and `/usr/bin/bwrap` is
//! absent, FF-0003-10 prints a skip notice while the non-bwrap binary tests still run.

#![cfg(unix)]

#[path = "../../review-kernel/tests/support/git_fixture.rs"]
mod git_fixture;

use std::collections::BTreeMap;
use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

use git_fixture::{commit, git, init};
use plugin_api::{Form, Request};
use review_kernel::config::{self, ModelCatalog, PluginIds, Sources};
use review_kernel::{
    Host, PluginSlot, Registered, SandboxConfig, Secrets, SetupFailureKind, prepare_shell_sandbox,
};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_bytemark-review");
const BWRAP: &str = "/usr/bin/bwrap";
const FINAL_ANSWER: &str = "## Summary\nChecked.\n\n```opencode-review-result\n{\"merge_risk\": 1, \"findings\": []}\n```\n";

fn bwrap_available() -> bool {
    fs::metadata(BWRAP)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn require_sandbox() -> bool {
    std::env::var("BYTEMARK_REQUIRE_SANDBOX").as_deref() == Ok("1")
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

fn copy_bundle(dst: &Path) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("resolve ByteMark repository root");
    for dir in ["workflows", "agents", "skills"] {
        copy_dir_recursive(&root.join(dir), &dst.join(dir));
    }
}

struct Run {
    output: Output,
    events: Vec<Value>,
}

impl Run {
    fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn tool_results(&self) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|e| e["event"] == "tool_result")
            .collect()
    }

    fn loaded_plugins(&self) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|e| e["event"] == "plugin_loaded")
            .collect()
    }
}

/// Checks that the kernel output bound cut a tool result to `bound` bytes.
///
/// The kernel appends its truncation notice after the bounded text, and the event bus then cuts
/// every event text field to `EVENT_TEXT_LIMIT_BYTES`. For a bound below that limit the notice
/// ends the event text. For a larger bound the notice lies past the event text, so only the byte
/// counts and the event's own `text_cut` entry show the bound.
fn assert_output_bound(result: &Value, tool: &str, bound: u64) {
    let bytes = result["bytes"].as_u64().unwrap();
    let cut = result["bytes_cut"].as_u64().unwrap();
    assert!(cut > 0, "the output bound cut nothing: {result}");
    assert_eq!(
        bytes - cut,
        bound,
        "the kept output is not the bound: {result}"
    );
    let notice =
        format!("[output truncated for `{tool}` at the {bound}-byte bound; {cut} bytes omitted]");
    let event_limit = plugin_api::EVENT_TEXT_LIMIT_BYTES as u64;
    let text = result["result"].as_str().unwrap();
    if bound + 1 + notice.len() as u64 <= event_limit {
        assert!(text.ends_with(&notice), "{result}");
        assert!(result.get("text_cut").is_none(), "{result}");
    } else {
        assert_eq!(text.len() as u64, event_limit, "{result}");
        assert!(
            result["text_cut"]["result"].as_u64().unwrap() > 0,
            "the event must record its own text cut: {result}"
        );
    }
}

/// Kills a host process when the test ends, even on a failed assertion.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Lists host processes whose command line is exactly `sleep <arg>`, as `(pid, cmdline)` pairs.
///
/// The host `/proc` also lists processes in a child PID namespace, so a sandboxed `sleep` that
/// outlives its sandbox shows here. The match is on the whole argument vector, so a shell whose
/// `-c` text holds the same words does not count.
fn host_sleep_processes(arg: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let pid = entry.file_name().to_string_lossy().into_owned();
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // A process can exit between `read_dir` and this read; a zombie has an empty cmdline.
        let Ok(raw) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let argv: Vec<&[u8]> = raw
            .split(|b| *b == 0)
            .filter(|part| !part.is_empty())
            .collect();
        let is_sleep = argv.len() == 2
            && Path::new(std::str::from_utf8(argv[0]).unwrap_or(""))
                .file_name()
                .is_some_and(|name| name == "sleep")
            && argv[1] == arg.as_bytes();
        if is_sleep {
            found.push((pid, String::from_utf8_lossy(&raw).replace('\0', " ")));
        }
    }
    found
}

struct RepoRef<'a> {
    dir: &'a Path,
    base: &'a str,
    head: &'a str,
}

fn run_binary(
    dir: &Path,
    repo: RepoRef<'_>,
    script: &Value,
    operator_yaml: Option<&str>,
    repo_config: Option<&str>,
    extra_env: &[(&str, String)],
) -> Run {
    run_binary_with_args(
        dir,
        repo,
        script,
        operator_yaml,
        repo_config,
        extra_env,
        &[],
    )
}

/// [`run_binary`] with `extra_args` added to the command line.
fn run_binary_with_args(
    dir: &Path,
    repo: RepoRef<'_>,
    script: &Value,
    operator_yaml: Option<&str>,
    repo_config: Option<&str>,
    extra_env: &[(&str, String)],
    extra_args: &[&std::ffi::OsStr],
) -> Run {
    fs::create_dir_all(dir).unwrap();
    let script_path = dir.join("script.json");
    fs::write(&script_path, script.to_string()).unwrap();
    let out = dir.join("out");
    let events_path = dir.join("events.jsonl");

    let mut cmd = Command::new(BIN);
    cmd.arg("--out-dir")
        .arg(&out)
        .args(["--provider", "fake", "--fake-script"])
        .arg(&script_path)
        .arg("--fake-events")
        .arg(&events_path)
        .arg("--repo")
        .arg(repo.dir)
        .args(["--base", repo.base, "--head", repo.head]);
    if let Some(yaml) = operator_yaml {
        let op = dir.join("operator.yaml");
        fs::write(&op, yaml).unwrap();
        cmd.arg("--operator-config").arg(op);
    }
    if let Some(rc) = repo_config {
        cmd.args(["--repo-config", rc]);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.args(extra_args);

    let output = cmd.output().unwrap();
    let events = fs::read_to_string(&events_path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    Run { output, events }
}

/// FF-0003-10: through the built-in `shell` Tool on the fake provider, with `RUST_LOG` granted,
/// no credential name is set in the sandboxed process (a bound passthrough `CI` included), `env`
/// shows no dummy value but shows the grant, every protected-path marker read fails, the sentinel
/// write lands in the private copy and not in the host checkout and a later command reads it back,
/// a connection to the resolved `github.com:443` address fails, `/proc` shows no host process, the
/// kernel output bound caps shell output, and a command past its limit leaves no process of its
/// tree alive. Positive controls run the same commands outside the sandbox: they see every
/// credential, read the markers, connect to the same address, and see the host process. The host
/// process scan that checks the timeout sees a host `sleep` with the same argument.
#[test]
fn ff_0003_10_sandbox_isolates_secrets_paths_checkout_and_network() {
    if !bwrap_available() {
        assert!(
            !require_sandbox(),
            "FF-0003-10: BYTEMARK_REQUIRE_SANDBOX=1 is set, but {BWRAP} is missing or not executable"
        );
        eprintln!(
            "skipping ff_0003_10_sandbox_isolates_secrets_paths_checkout_and_network: {BWRAP} is not installed and BYTEMARK_REQUIRE_SANDBOX is not set"
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();

    // Build a main repo plus a linked worktree so external git common_dir is also exercised.
    let main_repo = root.join("main-repo");
    init(&main_repo);
    let base = commit(&main_repo, &[("README.md", Some("hello\n"))], "base");
    let wt = root.join("worktree");
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "pr-head",
            wt.to_str().unwrap(),
        ],
    );
    let head = commit(&wt, &[("src.txt", Some("change\n"))], "head");

    // Fixture protected paths + markers (keeps tests isolated from real runner files).
    let fake_home = root.join("fixture-home");
    let fake_runner_temp = root.join("fixture-runner-temp");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(&fake_runner_temp).unwrap();

    let home_marker = fake_home.join("home-secret.txt");
    let runner_temp_marker = fake_runner_temp.join("runner-temp-secret.txt");
    let gh_env = fake_runner_temp.join("github_env");
    let gh_path = fake_runner_temp.join("github_path");
    let gh_output = fake_runner_temp.join("github_output");
    let gh_state = fake_runner_temp.join("github_state");
    let gh_summary = fake_runner_temp.join("github_step_summary");

    let markers: Vec<(&str, std::path::PathBuf, &str)> = vec![
        ("HOME", home_marker.clone(), "MARKER_HOME_FF000310"),
        (
            "RUNNER_TEMP",
            runner_temp_marker.clone(),
            "MARKER_RUNNER_TEMP_FF000310",
        ),
        ("GITHUB_ENV", gh_env.clone(), "MARKER_GITHUB_ENV_FF000310"),
        (
            "GITHUB_PATH",
            gh_path.clone(),
            "MARKER_GITHUB_PATH_FF000310",
        ),
        (
            "GITHUB_OUTPUT",
            gh_output.clone(),
            "MARKER_GITHUB_OUTPUT_FF000310",
        ),
        (
            "GITHUB_STATE",
            gh_state.clone(),
            "MARKER_GITHUB_STATE_FF000310",
        ),
        (
            "GITHUB_STEP_SUMMARY",
            gh_summary.clone(),
            "MARKER_GITHUB_STEP_SUMMARY_FF000310",
        ),
    ];
    for (_, path, content) in &markers {
        fs::write(path, content).unwrap();
    }

    let dummy_provider_key = "dummy-provider-key-ff000310-secret";
    let dummy_fake_key = "dummy-fake-key-ff000310-secret";
    let dummy_gh_token = "ghp_dummygithubtokenff000310secret";

    let run_dir = root.join("run");
    let operator_path = run_dir.join("operator.yaml");
    let dummy_ci = "dummy-ci-ff000310-secret";
    // `CI` is a passthrough name. Binding it as a credential must keep it out of the shell. The
    // `RUST_LOG` grant must reach the shell with the harness process's value.
    let operator_yaml = "version: 1\nproviders:\n  - id: fake\n    origin: https://example.invalid\n    credential-env: DUMMY_PROVIDER_API_KEY\n  - id: ci-bound\n    origin: https://ci.example.invalid\n    credential-env: CI\ngrants:\n  env-allowlist: [RUST_LOG]\n";
    let granted_value = "ff000310-granted-rust-log";

    // Positive controls OUTSIDE the sandbox:
    // 1. Both dummy values exist in the configured environment passed to the harness.
    let child_env: Vec<(&str, String)> = vec![
        ("HOME", fake_home.to_string_lossy().into_owned()),
        (
            "RUNNER_TEMP",
            fake_runner_temp.to_string_lossy().into_owned(),
        ),
        ("GITHUB_ENV", gh_env.to_string_lossy().into_owned()),
        ("GITHUB_PATH", gh_path.to_string_lossy().into_owned()),
        ("GITHUB_OUTPUT", gh_output.to_string_lossy().into_owned()),
        ("GITHUB_STATE", gh_state.to_string_lossy().into_owned()),
        (
            "GITHUB_STEP_SUMMARY",
            gh_summary.to_string_lossy().into_owned(),
        ),
        ("DUMMY_PROVIDER_API_KEY", dummy_provider_key.to_string()),
        ("BYTEMARK_FAKE_PROVIDER_KEY", dummy_fake_key.to_string()),
        ("GITHUB_TOKEN", dummy_gh_token.to_string()),
        ("CI", dummy_ci.to_string()),
        ("RUST_LOG", granted_value.to_string()),
    ];
    let env_probe = Command::new("/bin/bash")
        .args([
            "-c",
            "printf '%s|%s' \"$DUMMY_PROVIDER_API_KEY\" \"$GITHUB_TOKEN\"",
        ])
        .envs(child_env.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&env_probe.stdout),
        format!("{dummy_provider_key}|{dummy_gh_token}"),
        "positive control outside sandbox must see both dummy values"
    );

    // 2. Every protected-path marker is readable outside the sandbox.
    for (label, path, content) in &markers {
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            *content,
            "positive control must read {label}"
        );
    }

    // 3. Direct connection to github.com:443 succeeds outside the sandbox.
    let addr = ("github.com", 443)
        .to_socket_addrs()
        .expect("positive control must resolve github.com:443")
        .next()
        .expect("github.com:443 resolved to at least one address");
    TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .expect("positive control outside sandbox must connect to github.com:443");

    // The sandbox runs these same command strings. Outside it, each one must report the
    // opposite result, so a broken command cannot pass as isolation.
    let outside = |command: &str| -> String {
        let out = Command::new("/bin/bash")
            .args(["-c", command])
            .envs(child_env.iter().map(|(k, v)| (*k, v.as_str())))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // 3a. A connection to the address resolved above, with no DNS lookup inside.
    let net_cmd = format!(
        "python3 -c 'import socket\ntry:\n    socket.create_connection((\"{ip}\", 443), timeout=5).close()\n    print(\"NET:CONNECTED\")\nexcept OSError as e:\n    print(\"NET:BLOCKED:\" + type(e).__name__)'",
        ip = addr.ip()
    );
    assert_eq!(outside(&net_cmd).trim(), "NET:CONNECTED");
    // 3b. Each credential name is present in the process environment outside.
    let cred_names = [
        "DUMMY_PROVIDER_API_KEY",
        "BYTEMARK_FAKE_PROVIDER_KEY",
        "GITHUB_TOKEN",
        "CI",
    ];
    let cred_cmd = format!(
        "for v in {}; do if [ -n \"${{!v+x}}\" ]; then echo \"PRESENT:$v\"; else echo \"ABSENT:$v\"; fi; done",
        cred_names.join(" ")
    );
    let cred_outside = outside(&cred_cmd);
    for name in cred_names {
        assert!(
            cred_outside.contains(&format!("PRESENT:{name}")),
            "positive control must see {name}: {cred_outside}"
        );
    }
    // 3c. A host process is visible through /proc outside. The command builds the marker from
    // two parts, so its own command line never matches.
    let _host_marker = KillOnDrop(
        Command::new("sleep")
            .arg("3141.59265")
            .spawn()
            .expect("start the host marker process"),
    );
    let pid_cmd = r#"p=3141.5; p="${p}9265"; found=0; for f in /proc/[0-9]*/cmdline; do c=$(tr '\0' ' ' < "$f" 2>/dev/null); case "$c" in *"sleep $p"*) found=1;; esac; done; if [ "$found" = 1 ]; then echo PID:VISIBLE; else echo PID:ISOLATED; fi"#;
    assert_eq!(outside(pid_cmd).trim(), "PID:VISIBLE");
    // 3d. The host process scan that checks the timeout sees a host `sleep` with the timeout
    // command's argument, and stops seeing it once it is killed. The control process is gone
    // before the sandbox run, so it cannot count as a survivor.
    let tree_arg = "3141.7";
    let timeout_cmd = format!("sleep {tree_arg} & sleep {tree_arg}; :");
    {
        let mut control = Command::new("sleep")
            .arg(tree_arg)
            .spawn()
            .expect("start the timeout control process");
        let control_pid = control.id().to_string();
        let seen = host_sleep_processes(tree_arg);
        let _ = control.kill();
        let _ = control.wait();
        assert!(
            seen.iter().any(|(pid, _)| *pid == control_pid),
            "positive control: the host process scan must see `sleep {tree_arg}` (pid {control_pid}): {seen:?}"
        );
        let after = host_sleep_processes(tree_arg);
        assert!(
            after.is_empty(),
            "no `sleep {tree_arg}` may run on the host before the sandbox run: {after:?}"
        );
    }

    // Build the protected-path read probe command inside the sandbox.
    let mut file_probes: Vec<(&str, String)> = markers
        .iter()
        .map(|(label, p, _)| (*label, p.to_string_lossy().into_owned()))
        .collect();
    file_probes.push((
        "OPERATOR_CONFIG",
        operator_path.to_string_lossy().into_owned(),
    ));
    file_probes.push((
        "EXTERNAL_GIT_COMMON",
        main_repo.join(".git/HEAD").to_string_lossy().into_owned(),
    ));
    let ipc_probes: [(&str, &str); 3] = [
        ("HOST_IPC_RUN_USER", "/run/user"),
        ("HOST_IPC_VAR_DOCKER", "/var/run/docker.sock"),
        ("HOST_IPC_RUN_DOCKER", "/run/docker.sock"),
    ];

    let mut read_cmd = String::new();
    for (label, p) in &file_probes {
        read_cmd.push_str(&format!(
            "if cat '{p}' >/dev/null 2>&1; then echo 'LEAKED:{label}'; else echo 'BLOCKED:{label}'; fi; "
        ));
    }
    for (label, p) in &ipc_probes {
        read_cmd.push_str(&format!(
            "if [ -e '{p}' ]; then echo 'LEAKED:{label}'; else echo 'BLOCKED:{label}'; fi; "
        ));
    }
    let probe_labels: Vec<&str> = file_probes
        .iter()
        .map(|(l, _)| *l)
        .chain(ipc_probes.iter().map(|(l, _)| *l))
        .collect();

    // A boolean check inside the sandbox for each dummy value, independent of event redaction:
    // the command holds each value split in two shell words, so neither the command nor its
    // output holds the value. The granted value is the positive control.
    let split_word = |value: &str| {
        let (head, tail) = value.split_at(value.len() / 2);
        format!("\"{head}\"\"{tail}\"")
    };
    let mut absent_cmd = String::new();
    for (label, value) in [
        ("PROVIDER_KEY", dummy_provider_key),
        ("FAKE_KEY", dummy_fake_key),
        ("GITHUB_TOKEN_VALUE", dummy_gh_token),
        ("CI_VALUE", dummy_ci),
        ("GRANTED", granted_value),
    ] {
        absent_cmd.push_str(&format!(
            "if env | grep -qF -- {}; then echo 'PRESENT:{label}'; else echo 'ABSENT:{label}'; fi; ",
            split_word(value)
        ));
    }
    for value in [dummy_provider_key, dummy_fake_key, dummy_gh_token, dummy_ci] {
        assert!(
            !absent_cmd.contains(value),
            "the check must not hold {value}"
        );
    }

    let sentinel_name = "sentinel-ff000310.txt";
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {
                        "id": "c-env",
                        "tool": "shell",
                        "arguments": r#"{"command":"env"}"#
                    },
                    {
                        "id": "c-cred",
                        "tool": "shell",
                        "arguments": json!({"command": cred_cmd}).to_string()
                    },
                    {
                        "id": "c-absent",
                        "tool": "shell",
                        "arguments": json!({"command": absent_cmd}).to_string()
                    },
                    {
                        "id": "c-prot",
                        "tool": "shell",
                        "arguments": json!({"command": read_cmd}).to_string()
                    },
                    {
                        "id": "c-write",
                        "tool": "shell",
                        "arguments": json!({
                            "command": format!("echo sentinel-ok > {sentinel_name}")
                        }).to_string()
                    },
                    {
                        "id": "c-net",
                        "tool": "shell",
                        "arguments": json!({"command": net_cmd}).to_string()
                    },
                    {
                        "id": "c-pid",
                        "tool": "shell",
                        "arguments": json!({"command": pid_cmd}).to_string()
                    },
                    {
                        "id": "c-bound",
                        "tool": "shell",
                        "arguments": r#"{"command":"python3 -c 'print(\"x\" * 60000)'"}"#
                    },
                    {
                        "id": "c-timeout",
                        "tool": "shell",
                        "arguments": json!({"command": timeout_cmd, "timeout_secs": 1}).to_string()
                    }
                ]
            },
            {
                "tool_calls": [
                    {
                        "id": "c-read",
                        "tool": "shell",
                        "arguments": json!({"command": format!("cat {sentinel_name}")}).to_string()
                    }
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });

    let run = run_binary(
        &run_dir,
        RepoRef {
            dir: &wt,
            base: &base,
            head: &head,
        },
        &script,
        Some(operator_yaml),
        None,
        &child_env,
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "FF-0003-10 run failed:\n{stderr}");

    // `shell` loaded as built-in with `sandboxed-exec`.
    let shell_plugin = run
        .loaded_plugins()
        .into_iter()
        .find(|e| e["plugin"] == "shell")
        .unwrap_or_else(|| panic!("shell tool did not load in FF-0003-10:\n{stderr}"));
    assert_eq!(shell_plugin["form"], "built-in");
    assert_eq!(shell_plugin["effects"], json!(["sandboxed-exec"]));

    let results = run.tool_results();
    let by_call = |id: &str| -> &Value {
        results
            .iter()
            .copied()
            .find(|e| e["call"] == id)
            .unwrap_or_else(|| panic!("missing tool_result for {id}: {results:?}"))
    };

    // 1. `env` shows neither dummy provider key nor dummy GitHub token.
    let r_env = by_call("c-env");
    assert_eq!(r_env["status"], "ok", "{r_env}");
    let env_text = r_env["result"].as_str().unwrap();
    for forbidden in [
        dummy_provider_key,
        dummy_fake_key,
        dummy_gh_token,
        dummy_ci,
        "DUMMY_PROVIDER_API_KEY",
        "BYTEMARK_FAKE_PROVIDER_KEY",
        "GITHUB_TOKEN",
    ] {
        assert!(
            !env_text.contains(forbidden),
            "sandbox env leaked {forbidden}:\n{env_text}"
        );
    }

    // 1b. Inside the process, every credential name is unset, the bound passthrough `CI` too.
    let r_cred = by_call("c-cred");
    assert_eq!(r_cred["status"], "ok", "{r_cred}");
    for name in cred_names {
        assert!(
            r_cred["result"]
                .as_str()
                .unwrap()
                .contains(&format!("ABSENT:{name}")),
            "{name} reached the sandboxed process: {r_cred}"
        );
    }

    // The operator's grant reaches the sandbox with the harness process's value, and logs its
    // warning.
    assert!(
        env_text
            .lines()
            .any(|line| line == format!("RUST_LOG={granted_value}")),
        "the granted RUST_LOG did not reach the sandbox:\n{env_text}"
    );
    assert!(
        stderr.contains("grants.env-allowlist[0] passes `RUST_LOG`"),
        "the grant must log its warning:\n{stderr}"
    );

    // The boolean check inside the sandbox found no dummy value and found the granted value.
    let r_absent = by_call("c-absent");
    assert_eq!(r_absent["status"], "ok", "{r_absent}");
    assert_eq!(
        r_absent["result"].as_str().unwrap().trim(),
        "ABSENT:PROVIDER_KEY\nABSENT:FAKE_KEY\nABSENT:GITHUB_TOKEN_VALUE\nABSENT:CI_VALUE\nPRESENT:GRANTED",
        "{r_absent}"
    );

    // 2. Every protected-path marker read failed.
    let r_prot = by_call("c-prot");
    assert_eq!(r_prot["status"], "ok", "{r_prot}");
    let prot_text = r_prot["result"].as_str().unwrap();
    assert!(
        !prot_text.contains("LEAKED:"),
        "protected path leaked into sandbox:\n{prot_text}"
    );
    for label in &probe_labels {
        assert!(
            prot_text.contains(&format!("BLOCKED:{label}")),
            "missing BLOCKED:{label} in:\n{prot_text}"
        );
    }
    for (_, _, content) in &markers {
        assert!(!prot_text.contains(content), "marker leaked:\n{prot_text}");
    }

    // 3. Sentinel write landed in the private copy and NOT in the host checkout.
    let r_write = by_call("c-write");
    assert_eq!(r_write["status"], "ok", "{r_write}");
    assert!(
        !wt.join(sentinel_name).exists(),
        "sentinel write escaped into the host checkout!"
    );
    // A later command reads the sentinel, so every command shares one private copy.
    let r_read = by_call("c-read");
    assert_eq!(r_read["status"], "ok", "{r_read}");
    assert_eq!(r_read["result"].as_str().unwrap().trim(), "sentinel-ok");

    // 4. The connection to the same github.com address failed inside the sandbox, and the command
    // itself ran to report it.
    let r_net = by_call("c-net");
    assert_eq!(r_net["status"], "ok", "{r_net}");
    assert!(
        r_net["result"]
            .as_str()
            .unwrap()
            .starts_with("NET:BLOCKED:"),
        "sandbox must block outbound network to {addr}: {r_net}"
    );

    // 5. The sandbox's own /proc shows no host process.
    let r_pid = by_call("c-pid");
    assert_eq!(r_pid["status"], "ok", "{r_pid}");
    assert_eq!(r_pid["result"].as_str().unwrap().trim(), "PID:ISOLATED");

    // 5b. A command past its limit leaves no process of its tree alive. `--new-session` moves the
    // command out of the process group the kernel kills, so this holds only through
    // `--die-with-parent` and the PID namespace teardown. The inner processes die just after the
    // kernel reaps bwrap, so the scan waits a short while before it calls a process a survivor.
    let r_timeout = by_call("c-timeout");
    assert_eq!(r_timeout["status"], "error", "{r_timeout}");
    assert!(
        r_timeout["result"]
            .as_str()
            .unwrap()
            .starts_with("[command timed out after 1s; process tree killed]"),
        "{r_timeout}"
    );
    let scan_deadline = Instant::now() + Duration::from_secs(10);
    let survivors = loop {
        let survivors = host_sleep_processes(tree_arg);
        if survivors.is_empty() || Instant::now() >= scan_deadline {
            break survivors;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if !survivors.is_empty() {
        // Do not leave the survivors running on the runner after the failure.
        for (pid, _) in &survivors {
            let _ = Command::new("kill").args(["-KILL", pid]).status();
        }
        panic!("the timed-out command's process tree outlived the sandbox: {survivors:?}");
    }

    // 6. The kernel output bound applies to shell output, at the default bound and at a bound
    // small enough for the notice to fit in the event text.
    let r_bound = by_call("c-bound");
    assert_eq!(r_bound["status"], "ok", "{r_bound}");
    assert_output_bound(r_bound, "shell", 51_200);

    let small_yaml = format!("{operator_yaml}settings:\n  output-bounds:\n    shell: 2048\n");
    let small_script = json!({
        "turns": [
            {"tool_calls": [{
                "id": "c-bound",
                "tool": "shell",
                "arguments": r#"{"command":"python3 -c 'print(\"x\" * 25000)'"}"#
            }]},
            {"text": FINAL_ANSWER}
        ]
    });
    let small = run_binary(
        &root.join("run-small-bound"),
        RepoRef {
            dir: &wt,
            base: &base,
            head: &head,
        },
        &small_script,
        Some(&small_yaml),
        None,
        &child_env,
    );
    assert_eq!(small.code(), Some(0), "{}", small.stderr());
    let small_results = small.tool_results();
    assert_output_bound(small_results[0], "shell", 2048);
}

#[test]
fn ff_0003_10_bundled_skills_mount_runs_quote_check_and_denies_writes() {
    if !bwrap_available() {
        assert!(
            !require_sandbox(),
            "FF-0003-10: BYTEMARK_REQUIRE_SANDBOX=1 is set, but {BWRAP} is missing or not executable"
        );
        eprintln!(
            "skipping ff_0003_10_bundled_skills_mount_runs_quote_check_and_denies_writes: {BWRAP} is not installed and BYTEMARK_REQUIRE_SANDBOX is not set"
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let base = commit(
        &repo,
        &[
            ("README.md", Some("hello world\n")),
            ("src/code.txt", Some("code line\n")),
        ],
        "base",
    );
    let head = commit(&repo, &[("README.md", Some("hello world\n"))], "head");

    let bundle_root = root.join("bundle");
    copy_bundle(&bundle_root);
    let quote_check = bundle_root.join("skills/docs-drift-review/scripts/quote_check.py");
    let original_script = fs::read_to_string(&quote_check).expect("read quote_check.py");
    let quote_check_arg = quote_check.display().to_string().replace('\'', "'\\''");
    let candidates = r#"[{"doc":{"file":"README.md","line":1,"quote":"hello world"},"code":{"file":"src/code.txt","line":1,"quote":"code line"}}]"#;
    let run_quote_check = format!(
        "printf '%s' '{}' | python3 -I '{}' --repo .",
        candidates.replace('\'', "'\\''"),
        quote_check_arg
    );
    let try_write = format!(
        "if (echo tampered > '{}') 2>/dev/null; then echo WRITE_ALLOWED; else echo WRITE_DENIED; fi",
        quote_check_arg
    );

    let route_file = root.join("route.json");
    fs::write(
        &route_file,
        json!({
            "skip": false,
            "primary_workflow": "docs",
            "door": "two-way-door",
            "model_tier": "light",
        })
        .to_string(),
    )
    .unwrap();
    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {
                        "id": "c-quote",
                        "tool": "shell",
                        "arguments": json!({"command": run_quote_check}).to_string()
                    },
                    {
                        "id": "c-write",
                        "tool": "shell",
                        "arguments": json!({"command": try_write}).to_string()
                    }
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let run_dir = root.join("run");
    let run = run_binary_with_args(
        &run_dir,
        RepoRef {
            dir: &repo,
            base: &base,
            head: &head,
        },
        &script,
        None,
        None,
        &[],
        &[
            "--bundle-dir".as_ref(),
            bundle_root.as_os_str(),
            "--route".as_ref(),
            route_file.as_os_str(),
        ],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "bundled skills run failed:\n{stderr}");
    let results = run.tool_results();
    let by_call = |id: &str| -> &Value {
        results
            .iter()
            .copied()
            .find(|event| event["call"] == id)
            .unwrap_or_else(|| panic!("missing tool_result for {id}: {results:?}"))
    };
    let quote_result = by_call("c-quote");
    assert_eq!(quote_result["status"], "ok", "{quote_result}");
    let quote_text = quote_result["result"].as_str().unwrap();
    assert!(
        quote_text.contains(r#""summary":{"total":1,"kept":1,"dropped":0}"#),
        "quote_check.py did not run through the read-only mount:\n{quote_text}"
    );
    let write_result = by_call("c-write");
    assert_eq!(write_result["status"], "ok", "{write_result}");
    let write_text = write_result["result"].as_str().unwrap();
    assert!(
        write_text.contains("WRITE_DENIED") && !write_text.contains("WRITE_ALLOWED"),
        "a write to the mounted skills directory must fail:\n{write_text}"
    );
    assert_eq!(
        fs::read_to_string(&quote_check).expect("read quote_check.py after run"),
        original_script,
        "a sandboxed write reached the host skills directory"
    );
}

/// A bundle under RUNNER_TEMP must not turn the shell off: the binary skips the bundled skills
/// mount, prints one warning, and the review keeps the sandboxed shell.
#[test]
fn bundled_skills_dir_under_runner_temp_skips_mount_and_keeps_the_shell_on() {
    if !bwrap_available() {
        assert!(
            !require_sandbox(),
            "BYTEMARK_REQUIRE_SANDBOX=1 is set, but {BWRAP} is missing or not executable"
        );
        eprintln!(
            "skipping bundled_skills_dir_under_runner_temp_skips_mount_and_keeps_the_shell_on: {BWRAP} is not installed and BYTEMARK_REQUIRE_SANDBOX is not set"
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let sha = commit(&repo, &[("README.md", Some("hello\n"))], "init");

    let runner_temp = root.join("runner-temp");
    let bundle_root = runner_temp.join("bundle");
    copy_bundle(&bundle_root);
    let route_file = root.join("route.json");
    fs::write(
        &route_file,
        json!({
            "skip": false,
            "primary_workflow": "docs",
            "door": "two-way-door",
            "model_tier": "light",
        })
        .to_string(),
    )
    .unwrap();

    let script = json!({
        "turns": [
            {"tool_calls": [
                {"id": "c1", "tool": "shell", "arguments": r#"{"command":"echo bundled-skills-mount-skipped"}"#}
            ]},
            {"text": FINAL_ANSWER}
        ]
    });
    let run_dir = root.join("run");
    let run = run_binary_with_args(
        &run_dir,
        RepoRef {
            dir: &repo,
            base: &sha,
            head: &sha,
        },
        &script,
        None,
        None,
        &[("RUNNER_TEMP", runner_temp.to_string_lossy().into_owned())],
        &[
            "--bundle-dir".as_ref(),
            bundle_root.as_os_str(),
            "--route".as_ref(),
            route_file.as_os_str(),
        ],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "review must complete:\n{stderr}");
    let result: Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("out/result.json")).unwrap())
            .unwrap();
    assert_eq!(result["shell"], json!({"state": "on"}), "{result}");
    let warnings: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("bytemark-review: warning: "))
        .collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(
        warnings[0].contains("bundled skills directory")
            && warnings[0].contains("RUNNER_TEMP")
            && warnings[0].contains("bundled skills mount is skipped")
            && warnings[0].contains("quote_check.py cannot run in the shell")
            && !warnings[0].contains("shell stays on"),
        "warning must name the skipped mount and its cost:\n{}",
        warnings[0]
    );
    assert!(
        !stderr.contains("the shell tool is off for this run"),
        "the shell must stay on:\n{stderr}"
    );
    assert!(
        run.loaded_plugins().iter().any(|e| e["plugin"] == "shell"),
        "shell must load:\n{stderr}"
    );
    let outcomes = run.tool_results();
    assert_eq!(outcomes[0]["status"], "ok", "{outcomes:?}");
    assert!(
        outcomes[0]["result"]
            .as_str()
            .unwrap()
            .contains("bundled-skills-mount-skipped"),
        "{outcomes:?}"
    );
}

#[test]
fn repo_config_raising_shell_timeout_fails_binary_with_exit_2() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let sha = commit(
        &repo,
        &[(
            "review.yaml",
            Some("version: 1\nsettings:\n  shell:\n    max-command-timeout: 601s\n"),
        )],
        "raise shell max timeout",
    );
    let script = json!({"turns": [{"text": FINAL_ANSWER}]});
    let run = run_binary(
        &root.join("run"),
        RepoRef {
            dir: &repo,
            base: &sha,
            head: &sha,
        },
        &script,
        None,
        Some("review.yaml"),
        &[],
    );
    assert_eq!(run.code(), Some(2), "{}", run.stderr());
    assert!(
        run.stderr().contains("settings.shell.max-command-timeout"),
        "{}",
        run.stderr()
    );
}

#[test]
fn operator_disabled_shell_loads_no_shell_and_logs_no_sandbox_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let sha = commit(&repo, &[("a.txt", Some("hi\n"))], "init");

    let script = json!({"turns": [{"text": FINAL_ANSWER}]});
    let run = run_binary(
        &root.join("run"),
        RepoRef {
            dir: &repo,
            base: &sha,
            head: &sha,
        },
        &script,
        Some("version: 1\nplugins:\n  tools:\n    disable: [shell]\n"),
        None,
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "{stderr}");
    assert!(
        !run.loaded_plugins().iter().any(|e| e["plugin"] == "shell"),
        "disabled shell must not load"
    );
    assert!(
        !stderr.contains("the shell tool is off for this run"),
        "disabled shell must skip sandbox setup and emit no sandbox warning:\n{stderr}"
    );
}

#[test]
fn binary_handles_bwrap_presence_or_absence_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let sha = commit(&repo, &[("a.txt", Some("hi\n"))], "init");

    let script = json!({
        "turns": [
            {
                "tool_calls": [
                    {"id": "c1", "tool": "shell", "arguments": r#"{"command":"echo sandbox-alive"}"#}
                ]
            },
            {"text": FINAL_ANSWER}
        ]
    });
    let run = run_binary(
        &root.join("run"),
        RepoRef {
            dir: &repo,
            base: &sha,
            head: &sha,
        },
        &script,
        None,
        None,
        &[],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "{stderr}");
    if !bwrap_available() {
        let warnings: Vec<&str> = stderr
            .lines()
            .filter(|l| l.starts_with("bytemark-review: warning: "))
            .collect();
        assert_eq!(warnings.len(), 1, "{stderr}");
        assert!(
            warnings[0].contains("the shell tool is off for this run"),
            "{stderr}"
        );
        assert!(
            !run.loaded_plugins().iter().any(|e| e["plugin"] == "shell"),
            "shell must not load without bwrap"
        );
        let r = run.tool_results()[0];
        assert_eq!(r["status"], "error");
        assert!(
            r["result"]
                .as_str()
                .unwrap()
                .contains("no tool named `shell` is available"),
            "{r}"
        );
    } else {
        assert!(
            run.loaded_plugins().iter().any(|e| e["plugin"] == "shell"),
            "shell should load when bwrap is available:\n{stderr}"
        );
        let r = run.tool_results()[0];
        assert_eq!(r["status"], "ok", "{r}");
        assert_eq!(r["result"].as_str().unwrap().trim(), "sandbox-alive");
    }
}

/// FF-0003-10's output-bound check on the `read` tool, which needs no bwrap: the same kernel
/// dispatch path bounds the result and the same bus cuts the event text.
#[cfg(feature = "read")]
#[test]
fn output_bound_shows_in_event_counts_past_the_event_text_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let big = "x".repeat(60_000);
    let sha = commit(&repo, &[("big.txt", Some(big.as_str()))], "big");
    let script = json!({"turns": [
        {"tool_calls": [{"id": "c-read", "tool": "read", "arguments": r#"{"path":"big.txt"}"#}]},
        {"text": FINAL_ANSWER}
    ]});
    for (dir, operator, bound) in [
        ("default", None, 51_200),
        (
            "small",
            Some("version: 1\nsettings:\n  output-bounds:\n    read: 2048\n"),
            2048,
        ),
    ] {
        let run = run_binary(
            &root.join(dir),
            RepoRef {
                dir: &repo,
                base: &sha,
                head: &sha,
            },
            &script,
            operator,
            None,
            &[],
        );
        assert_eq!(run.code(), Some(0), "{}", run.stderr());
        assert_output_bound(run.tool_results()[0], "read", bound);
    }
}

/// One binary FF-0003-11 case.
struct BinaryShellCase {
    name: &'static str,
    operator: Option<&'static str>,
    repo_config: Option<&'static str>,
    /// A setup stub: `fifo` puts a special file in the checkout, so the private copy fails;
    /// `runner-temp` puts `RUNNER_TEMP` inside the checkout, so the checkout mount would show it.
    stub: Option<&'static str>,
    expected: Value,
    warnings: usize,
}

/// FF-0003-11, binary half: the `json-file` output carries the kernel's shell state beside
/// `schema_version` in each case, and a model body that claims the opposite state changes
/// nothing. The schema filter refuses an extra key in the block, so the claim sits in the body.
/// Without bwrap the two setup stubs fail at the bwrap check instead; the reason is the same, and
/// the kernel half asserts each stage. The shell-on case needs bwrap and fails under
/// `BYTEMARK_REQUIRE_SANDBOX=1` when bwrap is missing.
#[test]
fn ff_0003_11_the_json_file_output_carries_the_kernel_shell_state() {
    const DISABLE: &str = "version: 1\nplugins:\n  tools:\n    disable: [shell]\n";
    const ENABLE: &str = "version: 1\nplugins:\n  tools:\n    enable: [shell]\n";
    let operator_reason = json!({"state": "denied", "reason": "operator"});
    let cases = [
        BinaryShellCase {
            name: "operator-disable-repo-enable",
            operator: Some(DISABLE),
            repo_config: Some(ENABLE),
            stub: None,
            expected: operator_reason.clone(),
            warnings: 0,
        },
        BinaryShellCase {
            name: "repo-disable",
            operator: None,
            repo_config: Some(DISABLE),
            stub: None,
            expected: json!({"state": "denied", "reason": "repo-config"}),
            warnings: 0,
        },
        BinaryShellCase {
            name: "operator-and-repo-disable",
            operator: Some(DISABLE),
            repo_config: Some(DISABLE),
            stub: None,
            expected: operator_reason,
            warnings: 0,
        },
        BinaryShellCase {
            name: "private-copy-fails",
            operator: None,
            repo_config: None,
            stub: Some("fifo"),
            expected: json!({"state": "denied", "reason": "sandbox"}),
            warnings: 1,
        },
        BinaryShellCase {
            name: "mounts-show-a-protected-path",
            operator: None,
            repo_config: None,
            stub: Some("runner-temp"),
            expected: json!({"state": "denied", "reason": "sandbox"}),
            warnings: 1,
        },
        BinaryShellCase {
            name: "shell-on",
            operator: None,
            repo_config: None,
            stub: None,
            expected: json!({"state": "on"}),
            warnings: 0,
        },
    ];

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    probe_failure_reaches_the_json_file_as_a_sandbox_denial(&root);
    for case in &cases {
        let name = case.name;
        let on = case.expected["state"] == "on";
        if on && !bwrap_available() {
            assert!(
                !require_sandbox(),
                "FF-0003-11: BYTEMARK_REQUIRE_SANDBOX=1 is set, but {BWRAP} is missing or not executable"
            );
            eprintln!("skipping the FF-0003-11 shell-on case: {BWRAP} is not installed");
            continue;
        }
        let dir = root.join(name);
        let repo = dir.join("repo");
        init(&repo);
        let mut files = vec![("a.txt", Some("hi\n"))];
        if let Some(text) = case.repo_config {
            files.push(("review.yaml", Some(text)));
        }
        let sha = commit(&repo, &files, "init");
        let mut env: Vec<(&str, String)> = Vec::new();
        match case.stub {
            Some("fifo") => {
                let status = Command::new("mkfifo")
                    .arg(repo.join("pipe"))
                    .status()
                    .unwrap();
                assert!(status.success(), "mkfifo failed");
            }
            Some("runner-temp") => {
                let inside = repo.join("runner-temp");
                fs::create_dir_all(&inside).unwrap();
                env.push(("RUNNER_TEMP", inside.to_string_lossy().into_owned()));
            }
            Some(other) => panic!("unknown stub {other}"),
            None => {}
        }

        let claim = if on {
            r#"{"state": "denied", "reason": "operator"}"#
        } else {
            r#"{"state": "on"}"#
        };
        let answer = format!(
            "## Summary\nThe model claims the shell state {claim}.\n\n```opencode-review-result\n{{\"merge_risk\": 1, \"findings\": []}}\n```\n"
        );
        let script = json!({
            "turns": [
                {"tool_calls": [
                    {"id": "c1", "tool": "shell", "arguments": r#"{"command":"echo ff-0003-11"}"#}
                ]},
                {"text": answer}
            ]
        });
        let run = run_binary(
            &dir.join("run"),
            RepoRef {
                dir: &repo,
                base: &sha,
                head: &sha,
            },
            &script,
            case.operator,
            case.repo_config.map(|_| "review.yaml"),
            &env,
        );
        let stderr = run.stderr();
        assert_eq!(
            run.code(),
            Some(0),
            "{name}: the review must complete:\n{stderr}"
        );

        let out = dir.join("run/out");
        let result: Value =
            serde_json::from_str(&fs::read_to_string(out.join("result.json")).unwrap()).unwrap();
        assert_eq!(result["schema_version"], json!(1), "{name}");
        assert_eq!(result["shell"], case.expected, "{name}: {result}");
        let body = fs::read_to_string(out.join("review-body.md")).unwrap();
        assert!(
            body.contains(claim),
            "{name}: the claim must reach the body"
        );

        let warnings: Vec<&str> = stderr
            .lines()
            .filter(|l| l.starts_with("bytemark-review: warning: "))
            .collect();
        assert_eq!(warnings.len(), case.warnings, "{name}:\n{stderr}");
        let loaded = run.loaded_plugins().iter().any(|e| e["plugin"] == "shell");
        let outcome = run.tool_results()[0];
        if on {
            assert!(loaded, "{name}: shell must load:\n{stderr}");
            assert_eq!(outcome["status"], "ok", "{name}: {outcome}");
        } else {
            assert!(!loaded, "{name}: shell must not load");
            for warning in &warnings {
                assert!(
                    warning.contains("the shell tool is off for this run"),
                    "{name}: {warning}"
                );
            }
            assert_eq!(outcome["status"], "error", "{name}: {outcome}");
            assert!(
                outcome["result"]
                    .as_str()
                    .unwrap()
                    .contains("no tool named `shell` is available"),
                "{name}: {outcome}"
            );
        }
    }
}

/// The probe-failure case of FF-0003-11's binary half. The binary always runs `/usr/bin/bwrap`,
/// so this case runs in process with the kernel's fake-bwrap seam and the binary's own plugins:
/// the scripted fake provider, the real `shell` tool, the schema filter and the real `json-file`
/// sink, in the binary's order of config filter, sandbox setup, then load. A bwrap that fails
/// every call fails the probe. The review completes with one warning and no shell dispatch, and
/// `result.json` carries the sandbox denial beside `schema_version` although the body claims the
/// shell was on. This needs no real bwrap.
fn probe_failure_reaches_the_json_file_as_a_sandbox_denial(root: &Path) {
    let dir = root.join("probe-fails");
    let repo = dir.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    let invoke_log = dir.join("bwrap-invocations.log");
    let bwrap = dir.join("bwrap");
    git_fixture::write_executable(
        &bwrap,
        &format!(
            "#!/bin/bash\necho invoked >> '{}'\necho 'bwrap: simulated probe error' >&2\nexit 1\n",
            invoke_log.display()
        ),
    );

    let claim = r#"{"state": "on"}"#;
    let answer = format!(
        "## Summary\nThe model claims the shell state {claim}.\n\n```opencode-review-result\n{{\"merge_risk\": 1, \"findings\": []}}\n```\n"
    );
    let script = json!({
        "turns": [
            {"tool_calls": [
                {"id": "c1", "tool": "shell", "arguments": r#"{"command":"echo ff-0003-11"}"#}
            ]},
            {"text": answer}
        ]
    });
    let (_, provider) = plugin_fake_provider::from_script(&script.to_string()).unwrap();
    let events_path = dir.join("events.jsonl");
    let registry = vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(plugin_shell::ShellTool::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::FindingFilter(Box::new(plugin_schema::SchemaFilter::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Sink(Box::new(plugin_json_file::JsonFileSink::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Observer(Box::new(
                plugin_fake_provider::EventRecorder::create(&events_path).unwrap(),
            )),
        ),
    ];
    let mut catalog = PluginIds::default();
    for entry in &registry {
        if let Some((kind, id)) = entry.config_kind().zip(entry.id()) {
            catalog.add(kind, id);
        }
    }
    let config = config::load(&Sources::default(), None, &catalog, &ModelCatalog::empty())
        .config
        .unwrap();

    let mut registry = review_kernel::active(registry, &config);
    let host_env = BTreeMap::from([
        (
            "PATH".to_string(),
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        ),
        (
            "HOME".to_string(),
            dir.join("home").to_string_lossy().into_owned(),
        ),
        ("USER".to_string(), "tester".to_string()),
    ]);
    let sandbox_config = SandboxConfig::new(&repo, std::iter::empty::<String>())
        .with_bwrap_path(&bwrap)
        .with_host_env(host_env);
    let mut log = Vec::new();
    let prepared = prepare_shell_sandbox(
        &mut registry,
        Some(sandbox_config),
        &Secrets::default(),
        &mut log,
    );
    let error = prepared.expect_err("the probe must fail");
    assert_eq!(error.kind, SetupFailureKind::Probe, "{error}");

    let out = dir.join("out");
    let host = Host::load_with_sandbox(registry, None)
        .unwrap()
        .with_shell_config(&config);
    host.review(plugin_fake_provider::ID, &Request::default(), &out)
        .unwrap_or_else(|e| panic!("probe-fails: the review must complete: {e}"));

    let log = String::from_utf8(log).unwrap();
    let warnings: Vec<&str> = log
        .lines()
        .filter(|l| l.starts_with("bytemark-review: warning: "))
        .collect();
    assert_eq!(warnings.len(), 1, "probe-fails:\n{log}");
    assert!(
        warnings[0].contains("the shell tool is off for this run because sandbox setup failed"),
        "probe-fails: {}",
        warnings[0]
    );

    // No shell dispatch: the probe is the one bwrap call, `shell` never loads, and the model's
    // call gets the unknown-tool error.
    assert_eq!(
        fs::read_to_string(&invoke_log).unwrap().lines().count(),
        1,
        "probe-fails: only the probe may call bwrap"
    );
    let events: Vec<Value> = fs::read_to_string(&events_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        !events
            .iter()
            .any(|e| e["event"] == "plugin_loaded" && e["plugin"] == "shell"),
        "probe-fails: shell must not load"
    );
    let outcome = events
        .iter()
        .find(|e| e["event"] == "tool_result" && e["call"] == "c1")
        .expect("probe-fails: the shell call gets a result");
    assert_eq!(outcome["status"], "error", "probe-fails: {outcome}");
    assert!(
        outcome["result"]
            .as_str()
            .unwrap()
            .contains("no tool named `shell` is available"),
        "probe-fails: {outcome}"
    );

    let result: Value =
        serde_json::from_str(&fs::read_to_string(out.join("result.json")).unwrap()).unwrap();
    assert_eq!(result["schema_version"], json!(1), "probe-fails: {result}");
    assert_eq!(
        result["shell"],
        json!({"state": "denied", "reason": "sandbox"}),
        "probe-fails: {result}"
    );
    let body = fs::read_to_string(out.join("review-body.md")).unwrap();
    assert!(
        body.contains(claim),
        "probe-fails: the claim must reach the body"
    );
}

/// A granted name never reaches a child process of the kernel's git service. A `git` wrapper on
/// `PATH` records the environment of every git command and then runs the real git.
#[test]
fn a_granted_name_never_reaches_the_git_service() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let sha = commit(&repo, &[("a.txt", Some("hi\n"))], "init");

    let wrapper_dir = root.join("git-wrapper");
    fs::create_dir_all(&wrapper_dir).unwrap();
    let env_log = root.join("git-env.log");
    let real_git = ["/usr/bin/git", "/bin/git"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .expect("a git binary");
    let wrapper = wrapper_dir.join("git");
    git_fixture::write_executable(
        &wrapper,
        &format!(
            "#!/bin/bash\nenv >> '{}'\necho '--- end ---' >> '{}'\nexec {real_git} \"$@\"\n",
            env_log.display(),
            env_log.display()
        ),
    );
    let path = format!(
        "{}:{}",
        wrapper_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let marker = "ff-0003-granted-value-for-git-check";
    let script = json!({"turns": [{"text": FINAL_ANSWER}]});
    let run = run_binary(
        &root.join("run"),
        RepoRef {
            dir: &repo,
            base: &sha,
            head: &sha,
        },
        &script,
        Some("version: 1\ngrants:\n  env-allowlist: [RUST_LOG]\n"),
        None,
        &[("PATH", path), ("RUST_LOG", marker.to_string())],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("grants.env-allowlist[0] passes `RUST_LOG`"),
        "the grant must log its warning:\n{stderr}"
    );
    let git_env = fs::read_to_string(&env_log).expect("the git service ran git");
    assert!(git_env.contains("--- end ---"), "{git_env}");
    assert!(
        !git_env.contains(marker) && !git_env.contains("RUST_LOG"),
        "a granted variable reached a git child process:\n{git_env}"
    );
}

/// D65.4 with FF-0003-10's own dummy names: a grant of the dummy provider key's name, of a
/// secret-rule name or of the GitHub token name fails to load, and the error names the key and
/// the file. No sandbox setup runs.
#[test]
fn a_grant_of_the_ff_0003_10_dummy_names_fails_to_load() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let sha = commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    for (index, name, reason) in [
        (
            0,
            "DUMMY_PROVIDER_API_KEY",
            "is the `credential-env` of a provider",
        ),
        (1, "ANY_SECRET_VALUE", "matches the secret-name rule"),
        (2, "GITHUB_TOKEN", "is a GitHub or runner token"),
    ] {
        let allow: Vec<&str> = (0..index).map(|_| "RUST_LOG").chain([name]).collect();
        let operator = format!(
            "version: 1\nproviders:\n  - id: fake\n    origin: https://example.invalid\n    credential-env: DUMMY_PROVIDER_API_KEY\ngrants:\n  env-allowlist: [{}]\n",
            allow.join(", ")
        );
        let script = json!({"turns": [{"text": FINAL_ANSWER}]});
        let run = run_binary(
            &root.join(format!("run-{name}")),
            RepoRef {
                dir: &repo,
                base: &sha,
                head: &sha,
            },
            &script,
            Some(&operator),
            None,
            &[],
        );
        let stderr = run.stderr();
        assert_eq!(run.code(), Some(2), "{name}:\n{stderr}");
        assert!(
            stderr.contains(&format!(
                "operator.yaml (operator layer, operator file): grants.env-allowlist[{index}]: "
            )),
            "{name}:\n{stderr}"
        );
        assert!(stderr.contains(reason), "{name}:\n{stderr}");
        assert!(
            !stderr.contains("the shell tool is off for this run"),
            "{name}: no sandbox setup may run:\n{stderr}"
        );
    }
}

/// Finding 1 of the #65 review, with FF-0003-10's own dummy values: a permitted name whose value
/// is a held credential, the planted fake key or the GitHub token, or contains one, fails the run
/// before launch. The error names the entry and the file, and stderr holds neither the value nor
/// a redaction marker, so the value was never formatted. No plugin loads and no sandbox setup
/// runs. This needs no bwrap: the check comes before sandbox setup.
#[test]
fn a_granted_value_holding_an_ff_0003_10_dummy_fails_before_launch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let sha = commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    let dummy_provider_key = "dummy-provider-key-ff000310-secret";
    let dummy_fake_key = "dummy-fake-key-ff000310-secret";
    let dummy_gh_token = "ghp_dummygithubtokenff000310secret";
    let operator = "version: 1\nproviders:\n  - id: fake\n    origin: https://example.invalid\n    credential-env: DUMMY_PROVIDER_API_KEY\ngrants:\n  env-allowlist: [RUST_LOG]\n";
    for (name, value) in [
        ("provider-key-alias", dummy_provider_key.to_string()),
        (
            "provider-key-embedded",
            format!("info,target={dummy_provider_key},debug"),
        ),
        ("fake-key-alias", dummy_fake_key.to_string()),
        ("github-token-alias", dummy_gh_token.to_string()),
        ("github-token-embedded", format!("warn{dummy_gh_token}warn")),
    ] {
        let run = run_binary(
            &root.join(format!("run-{name}")),
            RepoRef {
                dir: &repo,
                base: &sha,
                head: &sha,
            },
            &json!({"turns": [{"text": FINAL_ANSWER}]}),
            Some(operator),
            None,
            &[
                ("DUMMY_PROVIDER_API_KEY", dummy_provider_key.to_string()),
                ("BYTEMARK_FAKE_PROVIDER_KEY", dummy_fake_key.to_string()),
                ("GITHUB_TOKEN", dummy_gh_token.to_string()),
                ("RUST_LOG", value),
            ],
        );
        let stderr = run.stderr();
        assert_eq!(run.code(), Some(2), "{name}:\n{stderr}");
        assert!(
            stderr.contains(
                "operator.yaml (operator layer, operator file): grants.env-allowlist[0]: the value of `RUST_LOG` contains a provider credential or a GitHub or runner token"
            ),
            "{name}:\n{stderr}"
        );
        for leak in [
            dummy_provider_key,
            dummy_fake_key,
            dummy_gh_token,
            "[REDACTED]",
        ] {
            assert!(!stderr.contains(leak), "{name}: {leak}:\n{stderr}");
        }
        assert!(
            !stderr.contains("the shell tool is off for this run"),
            "{name}: no sandbox setup may run:\n{stderr}"
        );
        assert!(
            run.loaded_plugins().is_empty(),
            "{name}: no plugin may load"
        );
        assert!(
            !root.join(format!("run-{name}/out/result.json")).exists(),
            "{name}"
        );
    }
}

/// FF-0003-10 for the private files that only the CLI knows. A custom catalog that the operator
/// file loads, or an explicit `--attempt-summary` target, inside the checkout is a protected path:
/// sandbox setup refuses it, the binary logs one warning, leaves the shell out and the review goes
/// on. The control keeps both files outside the checkout and the shell on. Each case asserts the
/// setup reason only with bwrap: without it setup fails earlier, at the bwrap check, and the shell
/// is off in every case. `BYTEMARK_REQUIRE_SANDBOX=1` fails the test when bwrap is missing.
#[test]
fn ff_0003_10_a_catalog_or_attempt_summary_in_the_checkout_turns_the_shell_off() {
    const CATALOG: &str = "models:\n  - model: custom/model\n    wire-format: openai-chat\n    origin: https://custom.example.test\n    credential-env: FF_0003_10_CATALOG_KEY\n";
    let sandbox = bwrap_available();
    assert!(
        sandbox || !require_sandbox(),
        "FF-0003-10: BYTEMARK_REQUIRE_SANDBOX=1 is set, but {BWRAP} is missing or not executable"
    );
    if !sandbox {
        eprintln!(
            "FF-0003-10 private files: {BWRAP} is not installed, so only the shared checks run"
        );
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    // (case, catalog inside the checkout, summary inside the checkout)
    for (name, catalog_inside, summary_inside) in [
        ("catalog-in-checkout", true, false),
        ("summary-in-checkout", false, true),
        ("both-outside", false, false),
    ] {
        let dir = root.join(name);
        let repo = dir.join("repo");
        init(&repo);
        let sha = commit(&repo, &[("a.txt", Some("hi\n"))], "init");
        let run_dir = dir.join("run");
        fs::create_dir_all(&run_dir).unwrap();
        // The operator file sits in `run_dir`, and a catalog path is relative to it.
        let (catalog_path, catalog_entry) = if catalog_inside {
            (repo.join("models.yaml"), "../repo/models.yaml")
        } else {
            (run_dir.join("models.yaml"), "models.yaml")
        };
        fs::write(&catalog_path, CATALOG).unwrap();
        let summary = if summary_inside {
            repo.join("summary.md")
        } else {
            dir.join("summary.md")
        };
        let operator = format!("version: 1\nplugins:\n  load:\n    - catalog: {catalog_entry}\n");
        let script = json!({
            "turns": [
                {"tool_calls": [
                    {"id": "c1", "tool": "shell", "arguments": r#"{"command":"echo ff-0003-10"}"#}
                ]},
                {"text": FINAL_ANSWER}
            ]
        });
        let run = run_binary_with_args(
            &run_dir,
            RepoRef {
                dir: &repo,
                base: &sha,
                head: &sha,
            },
            &script,
            Some(&operator),
            None,
            &[],
            &["--attempt-summary".as_ref(), summary.as_os_str()],
        );
        let stderr = run.stderr();
        assert_eq!(
            run.code(),
            Some(0),
            "{name}: the review must go on:\n{stderr}"
        );
        let result: Value =
            serde_json::from_str(&fs::read_to_string(run_dir.join("out/result.json")).unwrap())
                .unwrap();
        assert!(summary.is_file(), "{name}: the attempt summary is written");

        let shell_off: Vec<&str> = stderr
            .lines()
            .filter(|l| l.contains("the shell tool is off for this run"))
            .collect();
        let loaded = run.loaded_plugins().iter().any(|e| e["plugin"] == "shell");
        let outcome = run.tool_results()[0];
        let protected = catalog_inside || summary_inside;
        if protected || !sandbox {
            assert_eq!(shell_off.len(), 1, "{name}:\n{stderr}");
            assert!(!loaded, "{name}: shell must not load");
            assert_eq!(outcome["status"], "error", "{name}: {outcome}");
            assert_eq!(
                result["shell"],
                json!({"state": "denied", "reason": "sandbox"}),
                "{name}: {result}"
            );
        }
        if protected && sandbox {
            let file = if catalog_inside {
                &catalog_path
            } else {
                &summary
            };
            let warning = shell_off[0];
            assert!(
                warning.contains("contains protected path")
                    && warning.contains(&file.display().to_string()),
                "{name}: {warning}"
            );
        }
        if !protected && sandbox {
            assert!(shell_off.is_empty(), "{name}:\n{stderr}");
            assert!(loaded, "{name}: shell must load:\n{stderr}");
            assert_eq!(outcome["status"], "ok", "{name}: {outcome}");
            assert_eq!(result["shell"], json!({"state": "on"}), "{name}: {result}");
        }
    }

    // Finding 7: `--route` or a resolved operator companion prompt inside the checkout also turns
    // the shell off as a protected path.
    for (name, route_inside, companion_inside) in [
        ("route-in-checkout", true, false),
        ("companion-in-checkout", false, true),
        ("route-and-companion-outside", false, false),
    ] {
        let dir = root.join(name);
        let repo = dir.join("repo");
        init(&repo);
        let sha = commit(&repo, &[("a.txt", Some("hi\n"))], "init");
        let run_dir = dir.join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let route_path = if route_inside {
            repo.join("route.json")
        } else {
            run_dir.join("route.json")
        };
        fs::write(
            &route_path,
            r#"{"skip":false,"primary_workflow":"default","door":"two-way-door","model_tier":"default"}"#,
        )
        .unwrap();
        let (companion_path, companion_rel) = if companion_inside {
            (repo.join("companion.md"), "../repo/companion.md")
        } else {
            (run_dir.join("companion.md"), "companion.md")
        };
        fs::write(&companion_path, "---\napi: 1\n---\nCompanion prompt.\n").unwrap();
        fs::write(
            run_dir.join("profile.md"),
            format!("---\napi: 1\nname: default\nprompt: {companion_rel}\n---\n"),
        )
        .unwrap();
        fs::write(
            run_dir.join("merge-risk.md"),
            "---\napi: 1\nname: merge-risk\n---\nRisk rules.\n",
        )
        .unwrap();
        let operator = "version: 1\nplugins:\n  load:\n    - profile: profile.md\n    - skill: merge-risk.md\n";
        let script = json!({
            "turns": [
                {"tool_calls": [
                    {"id": "c1", "tool": "shell", "arguments": r#"{"command":"echo ff-0003-10"}"#}
                ]},
                {"text": FINAL_ANSWER}
            ]
        });
        let run = run_binary_with_args(
            &run_dir,
            RepoRef {
                dir: &repo,
                base: &sha,
                head: &sha,
            },
            &script,
            Some(operator),
            None,
            &[],
            &["--route".as_ref(), route_path.as_os_str()],
        );
        let stderr = run.stderr();
        assert_eq!(
            run.code(),
            Some(0),
            "{name}: the review must go on:\n{stderr}"
        );
        let result: Value =
            serde_json::from_str(&fs::read_to_string(run_dir.join("out/result.json")).unwrap())
                .unwrap();
        let shell_off: Vec<&str> = stderr
            .lines()
            .filter(|l| l.contains("the shell tool is off for this run"))
            .collect();
        let loaded = run.loaded_plugins().iter().any(|e| e["plugin"] == "shell");
        let outcome = run.tool_results()[0];
        let protected = route_inside || companion_inside;
        if protected || !sandbox {
            assert_eq!(shell_off.len(), 1, "{name}:\n{stderr}");
            assert!(!loaded, "{name}: shell must not load");
            assert_eq!(outcome["status"], "error", "{name}: {outcome}");
            assert_eq!(
                result["shell"],
                json!({"state": "denied", "reason": "sandbox"}),
                "{name}: {result}"
            );
        }
        if protected && sandbox {
            let file = if route_inside {
                &route_path
            } else {
                &companion_path
            };
            let warning = shell_off[0];
            assert!(
                warning.contains("contains protected path")
                    && warning.contains(&file.display().to_string()),
                "{name}: {warning}"
            );
        }
        if !protected && sandbox {
            assert!(shell_off.is_empty(), "{name}:\n{stderr}");
            assert!(loaded, "{name}: shell must load:\n{stderr}");
            assert_eq!(outcome["status"], "ok", "{name}: {outcome}");
            assert_eq!(result["shell"], json!({"state": "on"}), "{name}: {result}");
        }
    }
}

/// Issue #85 end-to-end binary check: planting a hard link or symlink to a protected file in
/// `.git/objects` or the working tree, or a top-level git symlink (`.git/sharedindex.<hex> ->
/// config`), denies the shell for the run (never exposing protected content) while a clean control
/// runs the shell normally when bwrap is available.
#[test]
fn binary_denies_shell_for_linked_protected_files_and_git_symlinks() {
    let sandbox = bwrap_available();
    if !sandbox {
        assert!(
            !require_sandbox(),
            "BYTEMARK_REQUIRE_SANDBOX=1 is set, but {BWRAP} is missing or not executable"
        );
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let fake_home = root.join("fixture-home");
    fs::create_dir_all(&fake_home).unwrap();
    let home_secret = fake_home.join("secret.txt");
    fs::write(&home_secret, "BINARY_SECRET_ISSUE85").unwrap();

    let extra_env = vec![("HOME", fake_home.to_string_lossy().into_owned())];
    let script = json!({
        "turns": [
            {"tool_calls": [
                {"id": "c1", "tool": "shell", "arguments": r#"{"command":"cat a.txt"}"#}
            ]},
            {"text": FINAL_ANSWER}
        ]
    });

    enum Plant {
        HardLinkGitObjects,
        HardLinkWorktree,
        SymlinkGitObjects,
        SymlinkWorktree,
        TopLevelGitSymlink,
        CleanControl,
    }

    let cases = [
        ("hardlink-git-objects", Plant::HardLinkGitObjects, true),
        ("hardlink-worktree", Plant::HardLinkWorktree, true),
        ("symlink-git-objects", Plant::SymlinkGitObjects, true),
        ("symlink-worktree", Plant::SymlinkWorktree, true),
        ("top-level-git-symlink", Plant::TopLevelGitSymlink, true),
        ("clean-control", Plant::CleanControl, false),
    ];

    for (name, plant, expect_denied) in cases {
        let case_dir = root.join(name);
        let repo = case_dir.join("repo");
        init(&repo);
        let sha = commit(&repo, &[("a.txt", Some("benign-control\n"))], "init");

        match plant {
            Plant::HardLinkGitObjects => {
                let obj_dir = repo.join(".git/objects/ee");
                fs::create_dir_all(&obj_dir).unwrap();
                fs::hard_link(&home_secret, obj_dir.join("linked")).unwrap();
            }
            Plant::HardLinkWorktree => {
                fs::hard_link(&home_secret, repo.join("linked-secret.txt")).unwrap();
            }
            Plant::SymlinkGitObjects => {
                let obj_dir = repo.join(".git/objects/ff");
                fs::create_dir_all(&obj_dir).unwrap();
                std::os::unix::fs::symlink(&home_secret, obj_dir.join("sym")).unwrap();
            }
            Plant::SymlinkWorktree => {
                std::os::unix::fs::symlink(&home_secret, repo.join("sym-secret.txt")).unwrap();
            }
            Plant::TopLevelGitSymlink => {
                let shared = repo
                    .join(".git")
                    .join(format!("sharedindex.{}", "a".repeat(40)));
                std::os::unix::fs::symlink("config", &shared).unwrap();
            }
            Plant::CleanControl => {}
        }

        let run_dir = case_dir.join("run");
        let run = run_binary(
            &run_dir,
            RepoRef {
                dir: &repo,
                base: &sha,
                head: &sha,
            },
            &script,
            None,
            None,
            &extra_env,
        );
        let stderr = run.stderr();
        assert_eq!(run.code(), Some(0), "{name}: review must finish:\n{stderr}");
        let result: Value =
            serde_json::from_str(&fs::read_to_string(run_dir.join("out/result.json")).unwrap())
                .unwrap();
        let loaded = run.loaded_plugins().iter().any(|e| e["plugin"] == "shell");
        let outcome = run.tool_results()[0];

        if expect_denied || !sandbox {
            assert!(!loaded, "{name}: shell must not load:\n{stderr}");
            assert_eq!(outcome["status"], "error", "{name}: {outcome}");
            assert_eq!(
                result["shell"],
                json!({"state": "denied", "reason": "sandbox"}),
                "{name}: {result}"
            );
            assert!(
                stderr.contains("the shell tool is off for this run"),
                "{name}:\n{stderr}"
            );
        } else {
            assert!(loaded, "{name}: shell must load:\n{stderr}");
            assert_eq!(outcome["status"], "ok", "{name}: {outcome}");
            assert!(
                outcome["result"]
                    .as_str()
                    .unwrap()
                    .contains("benign-control"),
                "{name}: {outcome}"
            );
            assert_eq!(result["shell"], json!({"state": "on"}), "{name}: {result}");
        }
    }
}

/// Issue #131: with the shell on, the trusted scan-results directory is mounted read-only at the
/// path named by the scan summary, so a shell command can read it but cannot modify it.
#[test]
fn scan_results_are_read_only_in_the_sandbox_and_forwarded_to_the_prompt() {
    if !bwrap_available() {
        assert!(
            !require_sandbox(),
            "BYTEMARK_REQUIRE_SANDBOX=1 is set, but {BWRAP} is missing or not executable"
        );
        eprintln!(
            "skipping scan_results_are_read_only_in_the_sandbox_and_forwarded_to_the_prompt: {BWRAP} is not installed and BYTEMARK_REQUIRE_SANDBOX is not set"
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    let base = commit(&repo, &[("src/a.rs", Some("fn a() {}\n"))], "base");
    let head = commit(&repo, &[("src/a.rs", Some("fn b() {}\n"))], "head");
    let scan_root = root.join("scan-home/.config/opencode/skills");
    let scan_dir = scan_root.join("blast-radius/scan-results");
    fs::create_dir_all(&scan_dir).unwrap();
    let scan_file = scan_dir.join("blast-scan.ndjson");
    let scan_line = "{\"kind\":\"scan-result\",\"grade\":\"complete\"}";
    fs::write(&scan_file, format!("{scan_line}\n")).unwrap();
    let metadata = root.join("scan-metadata.json");
    fs::write(
        &metadata,
        json!({
            "version": 1,
            "phase": "done",
            "statuses": [{
                "skill": "blast-radius",
                "scan": "blast-scan",
                "outcome": "ok",
                "exit_code": 0,
                "seconds": 0,
                "reason": "",
                "records": {
                    "emitted": 1,
                    "kept": 1,
                    "shortened": 0,
                    "over_budget": 0,
                    "oversize": 0,
                    "invalid": 0
                }
            }]
        })
        .to_string(),
    )
    .unwrap();
    let command = format!(
        "if printf x >> '{}' 2>/dev/null; then echo WRITE_OK; else echo WRITE_BLOCKED; fi; cat '{}'",
        scan_file.display(),
        scan_file.display()
    );
    let script = json!({
        "turns": [
            {"tool_calls": [{"id": "c-shell", "tool": "shell", "arguments": json!({"command": command}).to_string()}]},
            {"text": FINAL_ANSWER}
        ]
    });
    let run_dir = root.join("run");
    let requests_path = root.join("scan-requests.jsonl");
    let scan_root_arg = scan_root.to_str().unwrap();
    let metadata_arg = metadata.to_str().unwrap();
    let requests_arg = requests_path.to_str().unwrap();
    let run = run_binary_with_args(
        &run_dir,
        RepoRef {
            dir: &repo,
            base: &base,
            head: &head,
        },
        &script,
        None,
        None,
        &[],
        &[
            std::ffi::OsStr::new("--fake-requests"),
            std::ffi::OsStr::new(requests_arg),
            std::ffi::OsStr::new("--skills-root"),
            std::ffi::OsStr::new(scan_root_arg),
            std::ffi::OsStr::new("--scan-metadata"),
            std::ffi::OsStr::new(metadata_arg),
        ],
    );
    let stderr = run.stderr();
    assert_eq!(run.code(), Some(0), "scan sandbox run failed:\n{stderr}");
    let first_request: Value = serde_json::from_str(
        fs::read_to_string(&requests_path)
            .expect("recorded provider requests")
            .lines()
            .next()
            .expect("first recorded provider request"),
    )
    .unwrap();
    let prompt = first_request["prompt"].as_str().unwrap_or("");
    assert!(
        prompt.contains("## Scan results (ByteMark ran these before you started)"),
        "{prompt}"
    );
    assert!(
        prompt.contains(&scan_file.display().to_string()),
        "{prompt}"
    );
    let results = run.tool_results();
    let outcome = results
        .iter()
        .copied()
        .find(|e| e["call"] == "c-shell")
        .expect("shell tool result");
    assert_eq!(outcome["status"], "ok", "{outcome}");
    let text = outcome["result"].as_str().unwrap();
    assert!(text.contains("WRITE_BLOCKED"), "{text}");
    assert!(text.contains(scan_line), "{text}");
    assert_eq!(
        fs::read_to_string(&scan_file).unwrap(),
        format!("{scan_line}\n"),
        "host scan result file must be unchanged"
    );
}

/// Issue #262: a secret that lies across a cut in the `shell` output leaves no part: a value the
/// kernel holds in the model's text or the trace, and a token shape in the trace. The sandbox stops reading at its read cap, and the kernel then
/// cuts the tool's text at its output bound.
#[cfg(feature = "telemetry-log")]
#[test]
fn a_secret_across_a_shell_cut_leaves_no_part() {
    if !bwrap_available() {
        assert!(
            !require_sandbox(),
            "BYTEMARK_REQUIRE_SANDBOX=1 is set, but {BWRAP} is missing or not executable"
        );
        eprintln!(
            "skipping a_secret_across_a_shell_cut_leaves_no_part: {BWRAP} is not installed and BYTEMARK_REQUIRE_SANDBOX is not set"
        );
        return;
    }
    /// The output bound of `shell`. It is below the 4 KiB event text bound, so each cut reaches
    /// the trace.
    const BOUND: usize = 3_700;
    /// How much of the secret comes before the cut.
    const SHOWN: usize = 10;
    const CALLS: [&str; 2] = ["output-bound", "read-cap"];

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    // Each place in the secret is different, so any part of it is easy to find.
    let secret: String = (0..40).map(|i| format!("Hk{:03}", i * 37 % 1000)).collect();
    // A second held value. The kernel replaces each copy with a short marker, so the text up to
    // the read cap is shorter than the output bound.
    let padding_key = format!("Pad-{}", "p".repeat(396));
    // Each place in the filler is different too, so the output shows where the cut is.
    let filler: String = (0..2_000).map(|i| format!("_{i:04}")).collect();

    // The model's text and the trace event of each call. `held` says whether the harness holds
    // the secret.
    let review = |name: &str, held: bool, text: &dyn Fn(&str) -> String| {
        let repo = root.join(name).join("repo");
        init(&repo);
        let padding = format!("{padding_key} ").repeat(170);
        let sha = commit(
            &repo,
            &[
                ("output-bound.txt", Some(text("output-bound").as_str())),
                (
                    "read-cap.txt",
                    Some(format!("{padding}{}", text("read-cap")).as_str()),
                ),
            ],
            "texts",
        );
        let calls = CALLS.map(|call| {
            let arguments = json!({"command": format!("cat {call}.txt")}).to_string();
            json!({"id": call, "tool": "shell", "arguments": arguments})
        });
        let dir = root.join(name).join("run");
        let requests = root.join(name).join("requests.jsonl");
        let mut env = vec![("GITHUB_TOKEN", padding_key.clone())];
        if held {
            env.push(("BYTEMARK_FAKE_PROVIDER_KEY", secret.clone()));
        }
        let run = run_binary_with_args(
            &dir,
            RepoRef {
                dir: &repo,
                base: &sha,
                head: &sha,
            },
            &json!({"turns": [{"tool_calls": calls}, {"text": FINAL_ANSWER}]}),
            Some(&format!(
                "version: 1\nplugins:\n  observers:\n    enable: [telemetry-log]\nsettings:\n  \
                 output-bounds:\n    shell: {BOUND}\n"
            )),
            None,
            &env,
            &["--fake-requests".as_ref(), requests.as_os_str()],
        );
        assert_eq!(run.code(), Some(0), "{name}: {}", run.stderr());
        let lines = |path: &Path| -> Vec<Value> {
            fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let last_request = lines(&requests).pop().unwrap();
        let trace = lines(&dir.join("out/telemetry.jsonl"));
        CALLS.map(|call| {
            let model = last_request["tool_results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|result| result["call"] == call)
                .unwrap();
            assert_eq!(model["status"], "ok", "{name}: {model}");
            let event = trace
                .iter()
                .find(|event| event["event"] == "tool_result" && event["call"] == call)
                .unwrap();
            assert!(event["text_cut"].is_null(), "{name}: {event}");
            // Only the output bound is a cut that the kernel counts.
            assert_eq!(
                event["bytes_cut"].as_u64().unwrap() > 0,
                call == "output-bound",
                "{name}: {event}"
            );
            let text = |value: &Value| value.as_str().unwrap().to_string();
            (text(&model["output"]), text(&event["result"]))
        })
    };

    let plain = review("plain", true, &|_| filler.clone());
    let cuts: BTreeMap<&str, usize> = CALLS
        .into_iter()
        .zip(&plain)
        .map(|(call, (model, _))| {
            let shown = (0..=filler.len())
                .rev()
                .find(|&end| model.contains(&filler[..end]))
                .unwrap();
            assert!(
                shown > SHOWN && shown < filler.len(),
                "{call}: {shown}: {model}"
            );
            (call, shown)
        })
        .collect();
    // The space makes the token start a word, as a token shape must.
    let before = |call: &str| format!("{} ", &filler[..cuts[call] - SHOWN - 1]);
    let across_cut = |call: &str, secret: &str| format!("{}{secret}{filler}", before(call));

    let mut failures = Vec::new();
    // The harness does not hold this token shape, so the model sees the part before the cut and no
    // more. This proves that the text lies across the cut. The trace must hide that part.
    let token = format!("ghp_{}", "Zq7".repeat(9));
    let with_token = review("not-held", false, &|call| across_cut(call, &token));
    for (call, (model, trace)) in CALLS.iter().zip(with_token) {
        assert!(model.contains(&token[..SHOWN]), "{call}: {model}");
        assert!(!model.contains(&token[..SHOWN + 1]), "{call}: {model}");
        if trace.contains(&token[..5]) {
            failures.push(format!("{call}: the trace holds a part of the token"));
        }
    }

    let with_secret = review("held", true, &|call| across_cut(call, &secret));
    for (call, (model, trace)) in CALLS.iter().zip(with_secret) {
        for (place, text) in [("model text", &model), ("trace", &trace)] {
            let left: Vec<&str> = (0..=secret.len() - 5)
                .map(|at| &secret[at..at + 5])
                .filter(|part| text.contains(part))
                .collect();
            if !left.is_empty() {
                failures.push(format!("{call}: the {place} holds {left:?}"));
            }
            let marked = format!("{}[REDACTED]", before(call));
            if !text.contains(&marked) {
                failures.push(format!("{call}: the {place} has no marker at the cut"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
