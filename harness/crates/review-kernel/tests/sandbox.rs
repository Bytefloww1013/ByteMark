//! Unit and fake-bwrap integration tests for `review_kernel::sandbox`.
//!
//! These tests run locally without `/usr/bin/bwrap` installed (and in CI), exercising bwrap
//! argument construction, protected-path and mount checks, clean environment scrubbing,
//! credential-free workspace copies, stubbed probe failure (`D64.4`), process-tree termination on
//! timeout (`D64.2`), and timeout clamping (`D64.3`).

#![cfg(unix)]

#[path = "support/fake_bwrap.rs"]
mod fake_bwrap;
#[path = "support/git_fixture.rs"]
mod git_fixture;

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fake_bwrap::{write_executable, write_fake_bwrap};
use git_fixture::{commit, git, init};
use plugin_api::{
    API_VERSION, BoxFuture, Effect, Event, Form, Level, Manifest, Observer, Plugin, PluginError,
    Provider, ProviderCtx, Request, Response, RunEvent, SandboxError, SandboxExec, SendError,
    ShellRequest, Tool, ToolCall, ToolCtx, ToolOutcome, ToolOutput, ToolStatus,
};
use review_kernel::sandbox::{
    GitLayout, HOST_ENV_NAMES, Mount, RUNNER_FILE_COMMAND_VARS, SHELL_HOME, SHELL_PASSTHROUGH_ENV,
    build_bwrap_args, build_shell_env, check_mount_sources,
    check_workspace_holds_no_protected_path, is_allowed_copy_config_key, is_shared_index_name,
    protected_paths, resolve_path, runtime_mounts,
};
use review_kernel::{
    Host, PluginSlot, Registered, Sandbox, SandboxConfig, Secrets, SetupFailureKind,
    prepare_shell_sandbox,
};

/// No operator credential binding.
const NO_CREDENTIALS: [&str; 0] = [];

fn clean_host_env(tmp: &Path) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(
        "PATH".into(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
    );
    env.insert(
        "HOME".into(),
        tmp.join("home").to_string_lossy().into_owned(),
    );
    env.insert(
        "RUNNER_TEMP".into(),
        tmp.join("runner-temp").to_string_lossy().into_owned(),
    );
    env.insert(
        "GITHUB_ENV".into(),
        tmp.join("runner-temp/github_env")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "GITHUB_PATH".into(),
        tmp.join("runner-temp/github_path")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "GITHUB_OUTPUT".into(),
        tmp.join("runner-temp/github_output")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "GITHUB_STATE".into(),
        tmp.join("runner-temp/github_state")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "GITHUB_STEP_SUMMARY".into(),
        tmp.join("runner-temp/github_summary")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert("USER".into(), "tester".into());
    env.insert("LANG".into(), "C.UTF-8".into());
    env.insert("ANTHROPIC_API_KEY".into(), "sk-secret-value".into());
    env.insert("GITHUB_TOKEN".into(), "ghp_secret_token".into());
    env
}

#[test]
fn bwrap_args_mounts_protected_paths_and_clean_env() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let checkout = root.join("repo");
    fs::create_dir_all(&checkout).unwrap();
    let staging = root.join("staging");
    let copy = staging.join("workspace");
    let gitconfig = staging.join("gitconfig");
    fs::create_dir_all(&copy).unwrap();
    fs::write(&gitconfig, "").unwrap();

    let runtime = runtime_mounts(&[]);
    let args: Vec<String> = build_bwrap_args(&runtime, &checkout, &copy, &gitconfig)
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    for flag in [
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-net",
        "--unshare-uts",
        "--die-with-parent",
        "--new-session",
    ] {
        assert!(args.iter().any(|a| a == flag), "missing {flag}: {args:?}");
    }

    let tmpfs_tmp = args
        .windows(2)
        .position(|w| w == ["--tmpfs", "/tmp"])
        .expect("--tmpfs /tmp");
    let tmpfs_run = args
        .windows(2)
        .position(|w| w == ["--tmpfs", "/run"])
        .expect("--tmpfs /run");
    let dir_home = args
        .windows(2)
        .position(|w| w == ["--dir", SHELL_HOME])
        .expect("--dir /tmp/bytemark-home");
    let bind_ws = args
        .windows(3)
        .position(|w| {
            w[0] == "--bind" && w[1] == copy.to_string_lossy() && w[2] == checkout.to_string_lossy()
        })
        .expect("--bind workspace_copy checkout");
    assert!(tmpfs_tmp < dir_home && tmpfs_run < bind_ws, "{args:?}");

    // Protected paths include all categories + harness private paths.
    let env = clean_host_env(&root);
    let out_dir = root.join("out");
    let op_cfg = root.join("operator.yaml");
    let ext_git = root.join("external-git-dir");
    let layout = GitLayout {
        toplevel: checkout.clone(),
        git_dir: ext_git.clone(),
        common_dir: ext_git.clone(),
    };
    let protected = protected_paths(
        &env,
        &checkout,
        Some(&layout),
        &[out_dir.clone(), op_cfg.clone(), staging.clone()],
    );
    for expected in [
        checkout.clone(),
        root.join("home"),
        root.join("runner-temp"),
        root.join("runner-temp/github_env"),
        root.join("runner-temp/github_path"),
        root.join("runner-temp/github_output"),
        root.join("runner-temp/github_state"),
        root.join("runner-temp/github_summary"),
        PathBuf::from("/run/user"),
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/docker.sock"),
        ext_git,
        out_dir.clone(),
        op_cfg,
        staging.clone(),
    ] {
        let resolved = resolve_path(&expected);
        assert!(
            protected.contains(&resolved),
            "missing protected path {}: {protected:?}",
            resolved.display()
        );
    }

    // Approved inner mounts pass; unapproved inner or containing mounts fail with ProtectedPath.
    assert!(
        check_mount_sources(
            &[
                Mount::bind(&copy, &checkout),
                Mount::ro_bind(&gitconfig, "/tmp/bytemark-home/.gitconfig")
            ],
            &protected,
            &[copy.clone(), gitconfig.clone()],
        )
        .is_ok()
    );
    let bad_unapproved =
        check_mount_sources(&[Mount::ro_bind(&out_dir, &out_dir)], &protected, &[]).unwrap_err();
    assert_eq!(bad_unapproved.kind, SetupFailureKind::ProtectedPath);
    let bad_parent =
        check_mount_sources(&[Mount::ro_bind(&root, &root)], &protected, &[]).unwrap_err();
    assert_eq!(bad_parent.kind, SetupFailureKind::ProtectedPath);

    // Workspace holding a protected path (like --out-dir inside checkout) is rejected.
    let inner_out = checkout.join("out-inside");
    let prot_inside = protected_paths(&env, &checkout, Some(&layout), &[inner_out]);
    let ws_err = check_workspace_holds_no_protected_path(&checkout, &prot_inside, Some(&layout))
        .unwrap_err();
    assert_eq!(ws_err.kind, SetupFailureKind::ProtectedPath);

    // Clean shell environment strips secrets, keeps passthrough + fixed + extra_env.
    let shell_env = build_shell_env(&env, &runtime, &[("RUST_LOG".into(), "info".into())], &[]);
    assert!(!shell_env.contains_key("ANTHROPIC_API_KEY"));
    assert!(!shell_env.contains_key("GITHUB_TOKEN"));
    assert_eq!(shell_env.get("HOME").map(String::as_str), Some(SHELL_HOME));
    assert_eq!(shell_env.get("TMPDIR").map(String::as_str), Some("/tmp"));
    assert_eq!(shell_env.get("USER").map(String::as_str), Some("tester"));
    assert_eq!(
        shell_env.get("GIT_CONFIG_NOSYSTEM").map(String::as_str),
        Some("1")
    );
    assert_eq!(shell_env.get("LANG").map(String::as_str), Some("C.UTF-8"));
    assert_eq!(shell_env.get("RUST_LOG").map(String::as_str), Some("info"));
    assert!(shell_env.get("PATH").unwrap().contains("/usr/bin"));
}

/// Setup reads only `HOST_ENV_NAMES`, so that list must hold every name that setup uses. A name
/// added to another list but not to this one would pass every `with_host_env` test yet never be
/// read in production.
#[test]
fn host_env_names_cover_every_name_setup_uses() {
    let fixed = [
        "HOME",
        "RUNNER_TEMP",
        "RUNNER_TOOL_CACHE",
        "PATH",
        "USER",
        "LOGNAME",
    ];
    for name in SHELL_PASSTHROUGH_ENV
        .iter()
        .chain(RUNNER_FILE_COMMAND_VARS)
        .chain(fixed.iter())
    {
        assert!(HOST_ENV_NAMES.contains(name), "{name} is not read");
    }
}

/// A bound credential name never supplies a sandbox value, even when it is a passthrough name
/// (`CI`), the user name source or `PATH`, or an operator `extra_env` grant.
#[test]
fn bound_credential_names_never_enter_the_shell_environment() {
    let host: BTreeMap<String, String> = [
        ("CI", "bound-ci-value"),
        ("LANG", "C.UTF-8"),
        ("USER", "bound-user-value"),
        ("LOGNAME", "login-name"),
        ("PATH", "/usr/bin/bound-path-entry:/usr/bin"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let bound: Vec<String> = ["CI", "USER", "PATH", "GRANTED"]
        .into_iter()
        .map(String::from)
        .collect();
    let env = build_shell_env(
        &host,
        &runtime_mounts(&[]),
        &[("GRANTED".into(), "granted-value".into())],
        &bound,
    );
    assert!(!env.contains_key("CI"), "{env:?}");
    assert!(!env.contains_key("GRANTED"), "{env:?}");
    assert_eq!(env.get("USER").map(String::as_str), Some("login-name"));
    assert_eq!(
        env.get("PATH").map(String::as_str),
        Some("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
    );
    assert_eq!(env.get("LANG").map(String::as_str), Some("C.UTF-8"));
    for val in env.values() {
        assert!(!val.contains("bound-"), "{env:?}");
    }

    // The same check inside the shell, through setup and a fake bwrap.
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);
    let mut host_env = clean_host_env(&root);
    host_env.insert("CI".into(), "bound-ci-value".into());
    let probe = r#"if [ -n "${CI+x}" ]; then echo CI:PRESENT; else echo CI:ABSENT; fi"#;
    for (credentials, expected) in [(vec!["CI"], "CI:ABSENT"), (vec![], "CI:PRESENT")] {
        let sandbox = Sandbox::setup(
            SandboxConfig::new(&repo, credentials.clone())
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(host_env.clone()),
        )
        .unwrap();
        let res = sandbox.exec(&ShellRequest::new(probe)).unwrap();
        assert_eq!(res.output.trim(), expected, "credentials {credentials:?}");
    }
}

/// Path checks resolve each symlink before the `..` that follows it, as the kernel does when it
/// opens the path, and follow a dangling symlink to the place a new file would land.
#[test]
fn protected_path_checks_resolve_symlinks_before_parent_components() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    fs::create_dir_all(repo.join("sub")).unwrap();
    std::os::unix::fs::symlink(repo.join("sub"), root.join("link")).unwrap();
    fs::write(repo.join("present"), "marker").unwrap();

    // `link/..` is `repo`, not `root`, for a missing leaf and for an existing one.
    assert_eq!(
        resolve_path(&root.join("link/../private")),
        repo.join("private")
    );
    assert_eq!(
        resolve_path(&root.join("link/../present")),
        repo.join("present")
    );
    // A dangling symlink resolves to where a file created through it would land.
    std::os::unix::fs::symlink(repo.join("not-yet"), root.join("dangling")).unwrap();
    assert_eq!(
        resolve_path(&root.join("dangling/result.json")),
        repo.join("not-yet/result.json")
    );
    // A relative link target resolves against the link's own directory.
    std::os::unix::fs::symlink("repo/sub", root.join("rel-link")).unwrap();
    assert_eq!(resolve_path(&root.join("rel-link/../x")), repo.join("x"));

    // The workspace check refuses a protected path that reaches the checkout through a link.
    let env = BTreeMap::<String, String>::new();
    for private in ["link/../private", "dangling/result.json"] {
        let prot = protected_paths(&env, &repo, None, &[root.join(private)]);
        let err = check_workspace_holds_no_protected_path(&repo, &prot, None).expect_err(private);
        assert_eq!(
            err.kind,
            SetupFailureKind::ProtectedPath,
            "{private}: {err}"
        );
    }

    // Setup refuses it too, so the private copy never carries the file.
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);
    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(clean_host_env(&root))
            .with_harness_private_paths([root.join("link/../private")]),
    )
    .unwrap_err();
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
}

/// The private copy takes `objects`, `refs` and other git metadata whole. Setup must refuse a
/// protected path inside any of those sources, in an ordinary checkout and in a linked one whose
/// common dir sits outside the checkout, and a source that a symlink points outside the git dir.
#[test]
fn git_metadata_copy_refuses_protected_paths_in_copied_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);
    let setup = |checkout: &Path, private: &Path| {
        Sandbox::setup(
            SandboxConfig::new(checkout, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(clean_host_env(&root))
                .with_harness_private_paths([private.to_path_buf()]),
        )
    };

    // 1. Ordinary checkout with a private marker under `.git/objects`.
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    let marker = repo.join(".git/objects/private-marker");
    fs::write(&marker, "private marker").unwrap();
    let err = setup(&repo, &marker).expect_err("marker under .git/objects");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    fs::remove_file(&marker).unwrap();

    // 2. Linked checkout with a private marker under the external common dir's `refs`.
    let wt = root.join("linked-wt");
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
    );
    let common_marker = repo.join(".git/refs/private-marker");
    fs::write(&common_marker, "private marker").unwrap();
    let err = setup(&wt, &common_marker).expect_err("marker under the common dir");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    fs::remove_file(&common_marker).unwrap();

    // 3. `packed-refs` is a symlink to a protected file outside the git dir.
    let secret_dir = root.join("operator-secrets");
    fs::create_dir_all(&secret_dir).unwrap();
    let secret = secret_dir.join("token");
    fs::write(&secret, "private marker").unwrap();
    let packed = repo.join(".git/packed-refs");
    let _ = fs::remove_file(&packed);
    std::os::unix::fs::symlink(&secret, &packed).unwrap();
    let err = setup(&repo, &secret).expect_err("packed-refs links to a protected file");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    fs::remove_file(&packed).unwrap();

    // 4. `packed-refs` links to a file outside the git dir that is not itself protected.
    let outside = root.join("outside-refs");
    fs::write(&outside, "not git metadata").unwrap();
    std::os::unix::fs::symlink(&outside, &packed).unwrap();
    let err = setup(&repo, &secret).expect_err("packed-refs links outside the git dir");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    assert!(err.message.contains("outside the git directory"), "{err}");
    fs::remove_file(&packed).unwrap();

    // 5. `objects` is a directory symlink to a place outside the git dir.
    let objects = repo.join(".git/objects");
    let moved = root.join("moved-objects");
    fs::rename(&objects, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &objects).unwrap();
    let err = setup(&repo, &secret).expect_err("objects links outside the git dir");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    fs::remove_file(&objects).unwrap();
    fs::rename(&moved, &objects).unwrap();

    // Controls: without the markers both checkouts set up, and git history and status work in
    // the copy.
    for checkout in [&repo, &wt] {
        let sandbox = setup(checkout, &secret).expect("clean checkout sets up");
        let res = sandbox
            .exec(&ShellRequest::new(
                "git log -1 --format=%s && git status --porcelain && echo OK",
            ))
            .unwrap();
        assert_eq!(res.exit_code, Some(0), "{}", res.output);
        assert!(res.output.contains("OK"), "{}", res.output);
        assert!(!res.output.contains("private marker"), "{}", res.output);
    }
}

#[test]
fn config_key_allowlist_and_shared_index_match_python_contract() {
    for allowed in [
        "core.repositoryformatversion",
        "core.filemode",
        "core.ignorecase",
        "core.precomposeunicode",
        "core.symlinks",
        "core.logallrefupdates",
        "extensions.objectformat",
        "extensions.refstorage",
    ] {
        assert!(is_allowed_copy_config_key(allowed), "{allowed}");
    }
    for blocked in [
        "http.extraheader",
        "http.https://github.com/.extraheader",
        "remote.origin.url",
        "core.hookspath",
        "core.fsmonitor",
        "core.sshcommand",
        "filter.lfs.clean",
        "include.path",
        "extensions.worktreeconfig",
        "extensions.",
        "alias.st",
    ] {
        assert!(!is_allowed_copy_config_key(blocked), "{blocked}");
    }
    assert!(is_shared_index_name(&format!(
        "sharedindex.{}",
        "a".repeat(40)
    )));
    assert!(!is_shared_index_name("sharedindex.short"));
    assert!(!is_shared_index_name(&format!(
        "sharedindex.{}",
        "A".repeat(40)
    )));
}

#[test]
fn private_workspace_copy_strips_credentials_preserves_symlinks_handles_worktree_and_refuses_alternates()
 {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);

    // 1. Main repo with dangerous git config, symlink, and linked worktree.
    let repo = root.join("main-repo");
    init(&repo);
    commit(&repo, &[("hello.txt", Some("hello\n"))], "initial");
    std::os::unix::fs::symlink("/etc/hostname", repo.join("link-outside")).unwrap();
    git(
        &repo,
        &[
            "config",
            "http.https://github.com/.extraheader",
            "AUTHORIZATION: basic SUPERSECRET",
        ],
    );
    git(
        &repo,
        &[
            "config",
            "remote.origin.url",
            "https://x-access-token:ghp_secret@github.com/org/repo.git",
        ],
    );
    git(&repo, &["config", "core.hooksPath", "/tmp/evil-hooks"]);
    git(&repo, &["config", "core.fsmonitor", "/tmp/evil-fsmon"]);

    // Add a linked worktree so git_dir != common_dir.
    let wt = root.join("linked-wt");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-branch",
            wt.to_str().unwrap(),
        ],
    );
    assert!(
        wt.join(".git").is_file(),
        "linked worktree must use a gitfile"
    );

    let env = clean_host_env(&root);
    let staging_parent = root.join("staging-root");
    fs::create_dir_all(&staging_parent).unwrap();
    let cfg = SandboxConfig::new(&wt, NO_CREDENTIALS)
        .with_bwrap_path(&fake_bwrap)
        .with_host_env(env.clone())
        .with_staging_parent(&staging_parent);
    let sandbox = Sandbox::setup(cfg).expect("linked worktree sandbox setup must succeed");

    // Verify private copy stripped all credentials/hooks and set core.bare=false.
    let res = sandbox
        .exec(&ShellRequest::new(
            "cat .git/config && echo --- && git status --porcelain && echo OK",
        ))
        .unwrap();
    assert_eq!(res.exit_code, Some(0), "{}", res.output);
    assert!(!res.output.contains("SUPERSECRET"), "{}", res.output);
    assert!(!res.output.contains("ghp_secret"), "{}", res.output);
    assert!(!res.output.contains("evil-hooks"), "{}", res.output);
    assert!(!res.output.contains("evil-fsmon"), "{}", res.output);
    assert!(res.output.contains("bare = false"), "{}", res.output);

    // Dropping sandbox deletes its private staging directory.
    let entries_before: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
    assert_eq!(entries_before.len(), 1);
    drop(sandbox);
    let entries_after: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
    assert_eq!(
        entries_after.len(),
        0,
        "staging dir must be deleted on Drop"
    );

    // Symlink in main repo is preserved as a symlink (not dereferenced) in private copy.
    let main_sandbox = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(env.clone())
            .with_staging_parent(&staging_parent),
    )
    .unwrap();
    let sym = main_sandbox
        .exec(&ShellRequest::new("readlink link-outside"))
        .unwrap();
    assert_eq!(sym.exit_code, Some(0), "{}", sym.output);
    assert_eq!(sym.output.trim(), "/etc/hostname");
    drop(main_sandbox);

    // 2. Alternates repo is refused with SetupFailureKind::GitLayout.
    let alt_repo = root.join("alt-repo");
    init(&alt_repo);
    commit(&alt_repo, &[("a.txt", Some("a\n"))], "init");
    let alternates = alt_repo.join(".git/objects/info/alternates");
    fs::create_dir_all(alternates.parent().unwrap()).unwrap();
    fs::write(&alternates, "/some/other/objects\n").unwrap();

    let err = Sandbox::setup(
        SandboxConfig::new(&alt_repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(env)
            .with_staging_parent(&staging_parent),
    )
    .unwrap_err();
    assert_eq!(err.kind, SetupFailureKind::GitLayout);
    assert!(err.message.contains("alternates"), "{err}");
}

#[test]
fn stubbed_probe_failure_logs_one_warning_drops_shell_and_completes_review() {
    struct ScriptedProvider {
        manifest: Manifest,
        responses: Mutex<VecDeque<Response>>,
        seen_outcomes: Arc<Mutex<Vec<Vec<ToolOutcome>>>>,
    }

    impl Plugin for ScriptedProvider {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Provider for ScriptedProvider {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.seen_outcomes
                .lock()
                .unwrap()
                .push(req.tool_results.clone());
            let next = self.responses.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { Ok(next) })
        }
    }

    struct DummyShellTool {
        manifest: Manifest,
        calls: Arc<Mutex<u32>>,
    }

    impl Plugin for DummyShellTool {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Tool for DummyShellTool {
        fn call<'a>(
            &'a self,
            _ctx: &'a ToolCtx,
            _call: &'a ToolCall,
        ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
            *self.calls.lock().unwrap() += 1;
            Box::pin(async { Ok(ToolOutput::ok("should never run")) })
        }
    }

    struct EventCollector {
        manifest: Manifest,
        events: Arc<Mutex<Vec<RunEvent>>>,
    }

    impl Plugin for EventCollector {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Observer for EventCollector {
        fn level(&self) -> Level {
            Level::Full
        }

        fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");

    let invoke_log = root.join("bwrap-invocations.log");
    let failing_bwrap = root.join("failing-bwrap");
    write_executable(
        &failing_bwrap,
        &format!(
            "#!/bin/bash\necho invoked >> '{}'\necho 'bwrap: simulated probe error' >&2\nexit 1\n",
            invoke_log.display()
        ),
    );

    let shell_calls = Arc::new(Mutex::new(0u32));
    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let answer = "## Summary\nDone.\n\n```opencode-review-result\n{\"merge_risk\": 1}\n```\n";
    let provider = ScriptedProvider {
        manifest: Manifest::new("fake", API_VERSION, []),
        responses: Mutex::new(VecDeque::from([
            Response::new("").with_tool_calls(vec![ToolCall::new(
                "c1",
                "shell",
                r#"{"command":"echo should-not-run"}"#,
            )]),
            Response::new(answer),
        ])),
        seen_outcomes: Arc::clone(&seen_outcomes),
    };

    let mut registry = vec![
        Registered::new(Form::BuiltIn, PluginSlot::Provider(Box::new(provider))),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(DummyShellTool {
                manifest: Manifest::new("shell", API_VERSION, [Effect::SandboxedExec]),
                calls: Arc::clone(&shell_calls),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Observer(Box::new(EventCollector {
                manifest: Manifest::new("collector", API_VERSION, []),
                events: Arc::clone(&events),
            })),
        ),
    ];

    let mut log = Vec::new();
    let cfg = SandboxConfig::new(&repo, NO_CREDENTIALS)
        .with_bwrap_path(&failing_bwrap)
        .with_host_env(clean_host_env(&root));
    let err =
        prepare_shell_sandbox(&mut registry, Some(cfg), &Secrets::default(), &mut log).unwrap_err();
    assert_eq!(err.kind, SetupFailureKind::Probe);

    // Exactly one warning logged.
    let log_text = String::from_utf8(log).unwrap();
    let warning_lines: Vec<&str> = log_text
        .lines()
        .filter(|l| l.starts_with("bytemark-review: warning: "))
        .collect();
    assert_eq!(warning_lines.len(), 1, "{log_text}");
    assert!(
        warning_lines[0].contains("the shell tool is off for this run"),
        "{log_text}"
    );

    // Probe invoked failing_bwrap once; zero further invocations occur during the review.
    let probe_invocations = fs::read_to_string(&invoke_log).unwrap().lines().count();
    assert_eq!(probe_invocations, 1);

    // Host loads cleanly without `shell` and completes the review.
    let host = Host::load_with_sandbox(registry, None).unwrap();
    let result = host
        .review("fake", &Request::default(), Path::new("unused"))
        .unwrap();
    assert_eq!(result.merge_risk, 1);
    assert_eq!(*shell_calls.lock().unwrap(), 0, "shell tool must not run");
    assert_eq!(
        fs::read_to_string(&invoke_log).unwrap().lines().count(),
        1,
        "no command may run after probe failure"
    );

    // `shell` was never loaded in plugin_loaded events, and the tool call saw "no tool named `shell`".
    let loaded_shell = events
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(&e.event, Event::PluginLoaded { plugin, .. } if plugin == "shell"));
    assert!(!loaded_shell, "shell must not be in plugin_loaded events");
    let outcomes = &seen_outcomes.lock().unwrap()[1];
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, ToolStatus::Error);
    assert!(
        outcomes[0]
            .output
            .contains("no tool named `shell` is available"),
        "{}",
        outcomes[0].output
    );
}

#[test]
fn timeout_kills_whole_process_tree_and_names_applied_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");

    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);

    let cfg = SandboxConfig::new(&repo, NO_CREDENTIALS)
        .with_bwrap_path(&fake_bwrap)
        .with_host_env(clean_host_env(&root))
        .with_timeouts(Duration::from_secs(1), Duration::from_secs(5));
    let sandbox = Sandbox::setup(cfg).unwrap();

    // Command prints partial output, spawns a background grandchild `sleep 60 &`, records both
    // PIDs in a file, and blocks in `sleep 60`.
    let pidfile = root.join("tree.pids");
    let cmd = format!(
        "echo before-timeout; sleep 60 & gpid=$!; printf '%s\\n%s\\n' \"$$\" \"$gpid\" > '{}'; sleep 60",
        pidfile.display()
    );
    let started = Instant::now();
    let res = sandbox.exec(&ShellRequest::new(cmd)).unwrap();
    let elapsed = started.elapsed();

    assert!(res.timed_out, "command must time out: {res:?}");
    assert_eq!(res.exit_code, None);
    assert_eq!(res.timeout, Duration::from_secs(1));
    assert!(
        res.output.contains("before-timeout"),
        "partial output before timeout must be preserved: {:?}",
        res.output
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "timeout must kill promptly, took {elapsed:?}"
    );

    // Every PID in the spawned tree (shell + background grandchild) must be dead.
    let pids: Vec<libc::pid_t> = fs::read_to_string(&pidfile)
        .expect("pidfile written before timeout")
        .lines()
        .map(|l| l.trim().parse().unwrap())
        .collect();
    assert_eq!(
        pids.len(),
        2,
        "expected shell and grandchild pids: {pids:?}"
    );
    // Allow a brief scheduling window for kernel cleanup of SIGKILLed grandchild.
    for pid in pids {
        let mut alive = true;
        for _ in 0..40 {
            // SAFETY: signal 0 checks process existence without sending a signal.
            let rc = unsafe { libc::kill(pid, 0) };
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                alive = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!alive, "process {pid} survived timeout kill");
    }
}

/// Setup spends no time past the run deadline: an expired deadline stops it before bwrap runs,
/// and a slow smoke probe is cut off at the deadline instead of its own 60-second limit.
#[test]
fn setup_stops_at_the_run_deadline_and_caps_the_probe() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    let log = root.join("bwrap.log");
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, Some(&log));
    let slow_bwrap = root.join("slow-bwrap");
    write_executable(
        &slow_bwrap,
        &format!(
            "#!/bin/bash\nsleep 5\nexec '{}' \"$@\"\n",
            fake_bwrap.display()
        ),
    );

    // An expired deadline: setup fails at once and never starts bwrap.
    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(clean_host_env(&root))
            .with_run_deadline(Instant::now() - Duration::from_secs(1)),
    )
    .unwrap_err();
    assert_eq!(err.kind, SetupFailureKind::Budget, "{err}");
    assert!(!log.exists(), "bwrap ran after the deadline");

    // A probe that would take 5 seconds stops at a deadline 1 second away.
    let started = Instant::now();
    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&slow_bwrap)
            .with_host_env(clean_host_env(&root))
            .with_run_deadline(Instant::now() + Duration::from_secs(1)),
    )
    .unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(err.kind, SetupFailureKind::Budget, "{err}");
    assert!(
        elapsed < Duration::from_millis(3500),
        "the probe ran past the run deadline: {elapsed:?}"
    );
}

#[test]
fn timeout_clamps_requested_limit_and_respects_run_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");

    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);

    // Default max is 600s: requesting 900s gets clamped to 600s; default request gets 120s.
    let sandbox = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(clean_host_env(&root)),
    )
    .unwrap();
    let res_over = sandbox
        .exec(&ShellRequest::new("echo ok").with_timeout_secs(900))
        .unwrap();
    assert_eq!(res_over.exit_code, Some(0));
    assert_eq!(res_over.timeout, Duration::from_secs(600));

    let res_default = sandbox.exec(&ShellRequest::new("echo ok")).unwrap();
    assert_eq!(res_default.timeout, Duration::from_secs(120));

    let res_custom = sandbox
        .exec(&ShellRequest::new("echo ok").with_timeout_secs(45))
        .unwrap();
    assert_eq!(res_custom.timeout, Duration::from_secs(45));

    // A run budget that runs out after setup refuses to run the command. Setup must finish before
    // the deadline, and how long it takes depends on the runner, so a budget that setup outruns
    // is doubled and setup tried again. Only a `Budget` failure may cause a retry.
    let mut budget = Duration::from_secs(2);
    let (expired, deadline) = loop {
        let deadline = Instant::now() + budget;
        match Sandbox::setup(
            SandboxConfig::new(&repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(clean_host_env(&root))
                .with_run_deadline(deadline),
        ) {
            Ok(sandbox) => break (sandbox, deadline),
            Err(err) => {
                assert_eq!(err.kind, SetupFailureKind::Budget, "{err}");
                assert!(
                    budget < Duration::from_secs(64),
                    "setup did not finish within a {budget:?} run budget: {err}"
                );
                budget *= 2;
            }
        }
    };
    std::thread::sleep(
        deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(20),
    );
    assert_eq!(
        expired.exec(&ShellRequest::new("echo never")).unwrap_err(),
        SandboxError::BudgetExhausted
    );

    // Tight remaining run budget caps the command's applied timeout.
    let capped = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(clean_host_env(&root))
            .with_run_deadline(Instant::now() + Duration::from_secs(10)),
    )
    .unwrap();
    let res_capped = capped
        .exec(&ShellRequest::new("echo fast").with_timeout_secs(600))
        .unwrap();
    // The remaining budget is a fraction of a second under 10s, and that is the reported limit.
    assert!(
        res_capped.timeout < Duration::from_secs(10) && res_capped.timeout > Duration::from_secs(5),
        "expected timeout capped by the run budget below 10s, got {:?}",
        res_capped.timeout
    );
}

/// The reported limit is the applied one, also for a limit that is not a whole second: config
/// takes milliseconds, and the remaining run budget is rarely a whole second.
#[test]
fn timeout_reports_the_applied_fractional_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);
    for ms in [100, 1900] {
        let sandbox = Sandbox::setup(
            SandboxConfig::new(&repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(clean_host_env(&root))
                .with_timeouts(Duration::from_millis(ms), Duration::from_secs(5)),
        )
        .unwrap();
        let res = sandbox.exec(&ShellRequest::new("sleep 5")).unwrap();
        assert!(res.timed_out, "{res:?}");
        assert_eq!(res.timeout, Duration::from_millis(ms));
    }
}
