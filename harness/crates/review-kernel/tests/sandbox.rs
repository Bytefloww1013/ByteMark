//! Unit and fake-bwrap integration tests for `review_kernel::sandbox`.
//!
//! These tests run locally without `/usr/bin/bwrap` installed (and in CI), exercising bwrap
//! argument construction, protected-path and mount checks, clean environment scrubbing,
//! credential-free workspace copies, stubbed probe failure (`D64.4`), process-tree termination on
//! timeout (`D64.2`), timeout clamping (`D64.3`), and the kernel half of FF-0003-11.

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

use fake_bwrap::write_fake_bwrap;
use git_fixture::{commit, git, init, write_executable};
use plugin_api::{
    API_VERSION, BoxFuture, Effect, Event, Form, Level, Manifest, Observer, Plugin, PluginError,
    Provider, ProviderCtx, Request, Response, Review, RunEvent, SandboxError, SandboxExec,
    SendError, ShellDenial, ShellRequest, ShellState, Sink, SinkCtx, Tool, ToolCall, ToolCtx,
    ToolOutcome, ToolOutput, ToolStatus,
};
use review_kernel::config::{self, ModelCatalog, PluginIds, RepoLayer, Sources};
use review_kernel::sandbox::{
    GitLayout, HOST_ENV_NAMES, Mount, RUNNER_FILE_COMMAND_VARS, SHELL_HOME, SHELL_PASSTHROUGH_ENV,
    build_bwrap_args, build_bwrap_args_with_skills_root, build_shell_env, check_mount_sources,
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

#[test]
fn trusted_skills_dir_mounts_readonly_and_rejects_symlink_or_in_repo_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);
    let host_env = clean_host_env(&root);
    fs::create_dir_all(root.join("runner-temp")).unwrap();
    let scan_root = root.join("runner-temp/scan-home/.config/opencode/skills");
    fs::create_dir_all(scan_root.join("blast-radius/scan-results")).unwrap();
    fs::write(
        scan_root.join("blast-radius/scan-results/blast-scan.ndjson"),
        "{\"kind\":\"scan-result\"}\n",
    )
    .unwrap();

    let sandbox = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(host_env.clone())
            .with_trusted_skills_dir(&scan_root),
    )
    .expect("scan directory under a protected runner temp parent is approved read-only");
    let args: Vec<String> = sandbox
        .base_args()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let scan = scan_root.to_string_lossy().into_owned();
    assert!(
        args.windows(3)
            .any(|w| w == ["--ro-bind", scan.as_str(), scan.as_str()]),
        "missing read-only scan mount: {args:?}"
    );
    assert!(
        !args
            .windows(3)
            .any(|w| w == ["--bind", scan.as_str(), scan.as_str()]),
        "scan mount must not be writable: {args:?}"
    );

    // A symlinked parent outside the checkout is resolved, so a relocated RUNNER_TEMP works.
    let runner_link = root.join("runner-temp-link");
    std::os::unix::fs::symlink(root.join("runner-temp"), &runner_link).unwrap();
    let scan_via_link = runner_link.join("scan-home/.config/opencode/skills");
    let linked_sandbox = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(host_env.clone())
            .with_trusted_skills_dir(&scan_via_link),
    )
    .expect("scan directory through a symlinked parent is approved read-only");
    let linked_args: Vec<String> = linked_sandbox
        .base_args()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(
        linked_args
            .windows(3)
            .any(|w| w == ["--ro-bind", scan.as_str(), scan.as_str()]),
        "missing read-only scan mount through symlinked parent: {linked_args:?}"
    );

    // A symlinked scan directory is refused before any mount.
    let link = root.join("scan-link");
    std::os::unix::fs::symlink(&scan_root, &link).unwrap();
    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(host_env.clone())
            .with_trusted_skills_dir(&link),
    )
    .expect_err("symlink scan dir");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    assert!(err.message.contains("symlink"), "{err}");

    // A scan directory inside the reviewed checkout is refused as well.
    let in_repo = repo.join("scan-results");
    fs::create_dir_all(&in_repo).unwrap();
    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(host_env)
            .with_trusted_skills_dir(&in_repo),
    )
    .expect_err("in-repo scan dir");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    assert!(
        err.message
            .contains("inside the reviewed repository checkout"),
        "{err}"
    );

    // Default construction keeps the function's no-scan behavior.
    let runtime = runtime_mounts(&[]);
    let staging = root.join("staging");
    fs::create_dir_all(staging.join("workspace")).unwrap();
    let gitconfig = staging.join("gitconfig");
    fs::write(&gitconfig, "").unwrap();
    let plain = build_bwrap_args(&runtime, &repo, &staging.join("workspace"), &gitconfig);
    let with_scan = build_bwrap_args_with_skills_root(
        &runtime,
        &repo,
        &staging.join("workspace"),
        &gitconfig,
        Some(&scan_root),
    );
    assert!(!plain.iter().any(|arg| arg == scan_root.as_os_str()));
    assert!(with_scan.windows(3).any(|w| w[0] == "--ro-bind"
        && w[1] == scan_root.as_os_str()
        && w[2] == scan_root.as_os_str()));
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

/// Which setup stage an FF-0003-11 case makes fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stub {
    Nothing,
    Probe,
    PrivateCopy,
    Mounts,
    Budget,
}

/// One FF-0003-11 case: the config layers, the stub, and what the kernel must record.
struct ShellCase {
    name: &'static str,
    operator: Option<&'static str>,
    repo: Option<&'static str>,
    stub: Stub,
    expected: ShellState,
    failure: Option<SetupFailureKind>,
}

/// What an FF-0003-11 case observed.
struct ShellCaseRun {
    sink_states: Vec<ShellState>,
    host_state: ShellState,
    warnings: Vec<String>,
    bwrap_calls: usize,
    shell_calls: u32,
    sandboxed_commands: u32,
    shell_loaded: bool,
    outcomes: Vec<ToolOutcome>,
}

/// A built-in `shell` stand-in that runs its command through the kernel's sandbox handle, and
/// counts calls and sandboxed commands.
struct HandleShell {
    manifest: Manifest,
    calls: Arc<Mutex<u32>>,
    sandboxed: Arc<Mutex<u32>>,
}

impl Plugin for HandleShell {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for HandleShell {
    fn call<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
        *self.calls.lock().unwrap() += 1;
        let output = match ctx.sandbox() {
            Some(sandbox) => {
                *self.sandboxed.lock().unwrap() += 1;
                match sandbox.exec(&ShellRequest::new("echo ff-0003-11-sandboxed")) {
                    Ok(result) => ToolOutput::ok(result.output),
                    Err(error) => ToolOutput::error(error.to_string()),
                }
            }
            None => ToolOutput::error("no sandbox handle"),
        };
        Box::pin(async move { Ok(output) })
    }
}

/// A provider that plans one `shell` call, then answers with `answer`.
struct ShellCallingProvider {
    manifest: Manifest,
    responses: Mutex<VecDeque<Response>>,
    seen: Arc<Mutex<Vec<Vec<ToolOutcome>>>>,
}

impl Plugin for ShellCallingProvider {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Provider for ShellCallingProvider {
    fn send<'a>(
        &'a self,
        _ctx: &'a ProviderCtx,
        req: &'a Request,
    ) -> BoxFuture<'a, Result<Response, SendError>> {
        self.seen.lock().unwrap().push(req.tool_results.clone());
        let next = self.responses.lock().unwrap().pop_front().unwrap();
        Box::pin(async move { Ok(next) })
    }
}

/// A fixture sink that records the shell state from its `SinkCtx`.
struct StateSink {
    manifest: Manifest,
    seen: Arc<Mutex<Vec<ShellState>>>,
}

impl Plugin for StateSink {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Sink for StateSink {
    fn write<'a>(
        &'a self,
        ctx: &'a SinkCtx,
        _review: &'a Review,
    ) -> BoxFuture<'a, Result<(), PluginError>> {
        self.seen.lock().unwrap().push(ctx.shell());
        Box::pin(async { Ok(()) })
    }
}

/// The opposite claim that the fake model writes in its block and its body.
fn opposite_claim(expected: ShellState) -> &'static str {
    match expected {
        ShellState::On => r#"{"state": "denied", "reason": "operator"}"#,
        _ => r#"{"state": "on"}"#,
    }
}

fn run_shell_case(root: &Path, case: &ShellCase) -> ShellCaseRun {
    let dir = root.join(case.name);
    let repo = dir.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");

    let mut host_env = clean_host_env(&dir);
    match case.stub {
        // A FIFO in the checkout is a special file that the private copy refuses.
        Stub::PrivateCopy => {
            let status = std::process::Command::new("mkfifo")
                .arg(repo.join("pipe"))
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
        }
        // A protected path inside the checkout means the checkout mount would show it.
        Stub::Mounts => {
            let inside = repo.join("runner-temp");
            fs::create_dir_all(&inside).unwrap();
            host_env.insert("RUNNER_TEMP".into(), inside.to_string_lossy().into_owned());
        }
        Stub::Nothing | Stub::Probe | Stub::Budget => {}
    }

    let invoke_log = dir.join("bwrap-invocations.log");
    fs::write(&invoke_log, "").unwrap();
    let bwrap = dir.join("bwrap");
    if case.stub == Stub::Probe {
        write_executable(
            &bwrap,
            &format!(
                "#!/bin/bash\necho invoked >> '{}'\necho 'bwrap: simulated probe error' >&2\nexit 1\n",
                invoke_log.display()
            ),
        );
    } else {
        write_fake_bwrap(&bwrap, Some(&invoke_log));
    }

    let claim = opposite_claim(case.expected);
    let answer = format!(
        "## Summary\nThe shell state was {claim}.\n\n```opencode-review-result\n{{\"merge_risk\": 1, \"shell\": {claim}}}\n```\n"
    );
    let seen_outcomes = Arc::new(Mutex::new(Vec::new()));
    let shell_calls = Arc::new(Mutex::new(0u32));
    let sandboxed = Arc::new(Mutex::new(0u32));
    let sink_states = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let registry = vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Provider(Box::new(ShellCallingProvider {
                manifest: Manifest::new("fake", API_VERSION, []),
                responses: Mutex::new(VecDeque::from([
                    Response::new("").with_tool_calls(vec![ToolCall::new(
                        "c1",
                        "shell",
                        r#"{"command":"echo ff-0003-11"}"#,
                    )]),
                    Response::new(answer),
                ])),
                seen: Arc::clone(&seen_outcomes),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(HandleShell {
                manifest: Manifest::new("shell", API_VERSION, [Effect::SandboxedExec]),
                calls: Arc::clone(&shell_calls),
                sandboxed: Arc::clone(&sandboxed),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Sink(Box::new(StateSink {
                manifest: Manifest::new("state-sink", API_VERSION, []),
                seen: Arc::clone(&sink_states),
            })),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Observer(Box::new(CollectingObserver {
                manifest: Manifest::new("collector", API_VERSION, []),
                events: Arc::clone(&events),
            })),
        ),
    ];

    let mut catalog = PluginIds::default();
    for entry in &registry {
        if let Some((kind, id)) = entry.config_kind().zip(entry.id()) {
            catalog.add(kind, id);
        }
    }
    let operator_file = case.operator.map(|text| {
        let path = dir.join("operator.yaml");
        fs::write(&path, text).unwrap();
        path
    });
    let sources = Sources {
        operator_file,
        ..Sources::default()
    };
    let repo_layer = case
        .repo
        .map(|text| RepoLayer::from_text("review.yaml", text));
    let config = config::load(&sources, repo_layer, &catalog, &ModelCatalog::empty())
        .config
        .unwrap_or_else(|e| panic!("{}: {e}", case.name));

    // The same order as the binary: the config filter, then sandbox setup, then the load.
    let mut registry = review_kernel::active(registry, &config);
    let mut sandbox_config = SandboxConfig::new(&repo, NO_CREDENTIALS)
        .with_bwrap_path(&bwrap)
        .with_host_env(host_env);
    // A run deadline already past: setup fails on the run budget before any bwrap call.
    if case.stub == Stub::Budget {
        sandbox_config = sandbox_config.with_run_deadline(Instant::now() - Duration::from_secs(1));
    }
    let mut log = Vec::new();
    let prepared = prepare_shell_sandbox(
        &mut registry,
        Some(sandbox_config),
        &Secrets::default(),
        &mut log,
    );
    match (case.failure, &prepared) {
        (Some(kind), Err(error)) => assert_eq!(error.kind, kind, "{}: {error}", case.name),
        (None, Ok(_)) => {}
        (want, got) => panic!("{}: wanted failure {want:?}, got {got:?}", case.name),
    }
    let sandbox = prepared
        .ok()
        .flatten()
        .map(|sandbox| sandbox as Arc<dyn SandboxExec>);
    let host = Host::load_with_sandbox(registry, sandbox)
        .unwrap()
        .with_shell_config(&config);
    let result = host
        .review("fake", &Request::default(), &dir.join("out"))
        .unwrap_or_else(|e| panic!("{}: the review did not complete: {e}", case.name));
    assert_eq!(result.merge_risk, 1, "{}", case.name);

    let shell_loaded = events.lock().unwrap().iter().any(
        |e: &RunEvent| matches!(&e.event, Event::PluginLoaded { plugin, .. } if plugin == "shell"),
    );
    let outcomes = seen_outcomes.lock().unwrap()[1].clone();
    let log_text = String::from_utf8(log).unwrap();
    ShellCaseRun {
        sink_states: sink_states.lock().unwrap().clone(),
        host_state: host.shell_state(),
        warnings: log_text
            .lines()
            .filter(|l| l.starts_with("bytemark-review: warning: "))
            .map(str::to_string)
            .collect(),
        bwrap_calls: fs::read_to_string(&invoke_log).unwrap().lines().count(),
        shell_calls: *shell_calls.lock().unwrap(),
        sandboxed_commands: *sandboxed.lock().unwrap(),
        shell_loaded,
        outcomes,
    }
}

/// An observer that keeps every event.
struct CollectingObserver {
    manifest: Manifest,
    events: Arc<Mutex<Vec<RunEvent>>>,
}

impl Plugin for CollectingObserver {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Observer for CollectingObserver {
    fn level(&self) -> Level {
        Level::Summary
    }

    fn on_event(&self, event: &RunEvent) -> Result<(), PluginError> {
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

/// FF-0003-11, kernel half: an operator disable wins over a repo enable, a repo disable records
/// repo config, both disables record the operator, and a setup that fails at the probe, the
/// private copy, the mounts or the run budget denies the shell for the run with one warning and
/// no fallback.
/// In every case and with the shell on, the fixture sink gets the kernel's state, never the
/// model's opposite claim.
#[test]
fn ff_0003_11_the_kernel_records_the_shell_state_for_every_sink() {
    const DISABLE: &str = "version: 1\nplugins:\n  tools:\n    disable: [shell]\n";
    const ENABLE: &str = "version: 1\nplugins:\n  tools:\n    enable: [shell]\n";
    let cases = [
        ShellCase {
            name: "operator-disable-repo-enable",
            operator: Some(DISABLE),
            repo: Some(ENABLE),
            stub: Stub::Nothing,
            expected: ShellState::Denied(ShellDenial::Operator),
            failure: None,
        },
        ShellCase {
            name: "repo-disable",
            operator: None,
            repo: Some(DISABLE),
            stub: Stub::Nothing,
            expected: ShellState::Denied(ShellDenial::RepoConfig),
            failure: None,
        },
        ShellCase {
            name: "operator-and-repo-disable",
            operator: Some(DISABLE),
            repo: Some(DISABLE),
            stub: Stub::Nothing,
            expected: ShellState::Denied(ShellDenial::Operator),
            failure: None,
        },
        ShellCase {
            name: "probe-fails",
            operator: None,
            repo: None,
            stub: Stub::Probe,
            expected: ShellState::Denied(ShellDenial::Sandbox),
            failure: Some(SetupFailureKind::Probe),
        },
        ShellCase {
            name: "private-copy-fails",
            operator: None,
            repo: None,
            stub: Stub::PrivateCopy,
            expected: ShellState::Denied(ShellDenial::Sandbox),
            failure: Some(SetupFailureKind::WorkspaceCopy),
        },
        ShellCase {
            name: "mounts-show-a-protected-path",
            operator: None,
            repo: None,
            stub: Stub::Mounts,
            expected: ShellState::Denied(ShellDenial::Sandbox),
            failure: Some(SetupFailureKind::ProtectedPath),
        },
        ShellCase {
            name: "run-budget-spent",
            operator: None,
            repo: None,
            stub: Stub::Budget,
            expected: ShellState::Denied(ShellDenial::Sandbox),
            failure: Some(SetupFailureKind::Budget),
        },
        ShellCase {
            name: "shell-on",
            operator: None,
            repo: None,
            stub: Stub::Nothing,
            expected: ShellState::On,
            failure: None,
        },
    ];

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    for case in &cases {
        let run = run_shell_case(&root, case);
        let name = case.name;
        assert_eq!(run.sink_states, [case.expected], "{name}: sink state");
        assert_eq!(run.host_state, case.expected, "{name}: host state");

        match (case.expected, case.stub) {
            (ShellState::On, _) => {
                assert!(run.warnings.is_empty(), "{name}: {:?}", run.warnings);
                assert!(run.shell_loaded, "{name}: shell must load");
                assert_eq!(run.shell_calls, 1, "{name}");
                assert_eq!(run.sandboxed_commands, 1, "{name}");
                // The probe, then the one command, both through bwrap.
                assert_eq!(run.bwrap_calls, 2, "{name}");
                assert_eq!(run.outcomes[0].status, ToolStatus::Ok, "{name}");
                assert!(
                    run.outcomes[0].output.contains("ff-0003-11-sandboxed"),
                    "{name}: {}",
                    run.outcomes[0].output
                );
            }
            (_, stub) => {
                // A denied shell never loads and runs no command, in or out of the sandbox.
                assert!(!run.shell_loaded, "{name}: shell must not load");
                assert_eq!(run.shell_calls, 0, "{name}: shell must not run");
                assert_eq!(run.sandboxed_commands, 0, "{name}");
                assert_eq!(run.outcomes[0].status, ToolStatus::Error, "{name}");
                assert!(
                    run.outcomes[0]
                        .output
                        .contains("no tool named `shell` is available"),
                    "{name}: {}",
                    run.outcomes[0].output
                );
                let (warnings, bwrap_calls) = match stub {
                    // A config switch only tightens: no setup, no warning.
                    Stub::Nothing => (0, 0),
                    // The probe is the one bwrap call.
                    Stub::Probe => (1, 1),
                    // Setup stops before any bwrap call.
                    Stub::PrivateCopy | Stub::Mounts | Stub::Budget => (1, 0),
                };
                assert_eq!(run.warnings.len(), warnings, "{name}: {:?}", run.warnings);
                for warning in &run.warnings {
                    assert!(
                        warning.contains("the shell tool is off for this run"),
                        "{name}: {warning}"
                    );
                }
                assert_eq!(run.bwrap_calls, bwrap_calls, "{name}: bwrap calls");
            }
        }
    }
}

/// Issue #85: sandbox setup must refuse hard links and symlinks to protected files in both
/// `.git/objects` and the working tree, as well as top-level git symlinks (such as
/// `.git/packed-refs -> config` and `.git -> ...`), while allowing benign working-tree files and
/// repo-internal symlinks.
#[test]
fn sandbox_copy_refuses_linked_protected_files_and_git_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);

    let env = clean_host_env(&root);
    let home_dir = PathBuf::from(env.get("HOME").unwrap());
    fs::create_dir_all(&home_dir).unwrap();
    let home_secret = home_dir.join("home-secret.txt");
    fs::write(&home_secret, "HOME_SECRET_ISSUE85").unwrap();

    let operator_secret = root.join("operator-secret.yaml");
    fs::write(&operator_secret, "OPERATOR_SECRET_ISSUE85").unwrap();

    let staging_parent = root.join("staging-root");
    fs::create_dir_all(&staging_parent).unwrap();

    let make_repo = |name: &str| {
        let repo = root.join(name);
        init(&repo);
        commit(&repo, &[("a.txt", Some("benign\n"))], "init");
        repo
    };

    let run_setup = |repo: &Path| {
        Sandbox::setup(
            SandboxConfig::new(repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(env.clone())
                .with_harness_private_paths([operator_secret.clone()])
                .with_staging_parent(&staging_parent),
        )
    };

    let assert_refused = |label: &str, repo: &Path| {
        let err = run_setup(repo).expect_err(label);
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{label}: {err}");
        let leftover: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
        assert!(
            leftover.is_empty(),
            "{label}: staging dir must be empty after refusal"
        );
    };

    // 1. Hard link to explicit protected file inside `.git/objects/...`.
    {
        let repo = make_repo("hl-git-objects-explicit");
        let obj_dir = repo.join(".git/objects/aa");
        fs::create_dir_all(&obj_dir).unwrap();
        fs::hard_link(&operator_secret, obj_dir.join("linked-secret")).unwrap();
        assert_refused("hard link to operator secret in .git/objects", &repo);
    }

    // 2. Hard link to a file inside a protected directory (`HOME`) inside `.git/objects/...`.
    {
        let repo = make_repo("hl-git-objects-home");
        let obj_dir = repo.join(".git/objects/bb");
        fs::create_dir_all(&obj_dir).unwrap();
        fs::hard_link(&home_secret, obj_dir.join("linked-home-secret")).unwrap();
        assert_refused("hard link to HOME secret in .git/objects", &repo);
    }

    // 3. Hard link to `.git/config` inside `.git/objects/...`.
    {
        let repo = make_repo("hl-git-objects-config");
        let obj_dir = repo.join(".git/objects/cc");
        fs::create_dir_all(&obj_dir).unwrap();
        fs::hard_link(repo.join(".git/config"), obj_dir.join("linked-config")).unwrap();
        assert_refused("hard link to .git/config in .git/objects", &repo);
    }

    // 4. Hard link to explicit protected file inside the working tree.
    {
        let repo = make_repo("hl-worktree-explicit");
        fs::hard_link(&operator_secret, repo.join("linked-secret.txt")).unwrap();
        assert_refused("hard link to operator secret in working tree", &repo);
    }

    // 5. Hard link to a file inside a protected directory (`HOME`) inside the working tree.
    {
        let repo = make_repo("hl-worktree-home");
        fs::hard_link(&home_secret, repo.join("linked-home.txt")).unwrap();
        assert_refused("hard link to HOME secret in working tree", &repo);
    }

    // 6. Hard link to `.git/config` inside the working tree.
    {
        let repo = make_repo("hl-worktree-config");
        fs::hard_link(repo.join(".git/config"), repo.join("linked-config.txt")).unwrap();
        assert_refused("hard link to .git/config in working tree", &repo);
    }

    // 7. Symlink to a protected file inside `.git/objects/...`.
    {
        let repo = make_repo("sym-git-objects");
        let obj_dir = repo.join(".git/objects/dd");
        fs::create_dir_all(&obj_dir).unwrap();
        std::os::unix::fs::symlink(&operator_secret, obj_dir.join("sym-secret")).unwrap();
        assert_refused("symlink to protected file in .git/objects", &repo);
    }

    // 8. Top-level git symlink pointing inside `.git/` (`.git/packed-refs -> config`).
    {
        let repo = make_repo("sym-packed-refs-config");
        let packed = repo.join(".git/packed-refs");
        let _ = fs::remove_file(&packed);
        std::os::unix::fs::symlink("config", &packed).unwrap();
        assert_refused("top-level .git/packed-refs -> config symlink", &repo);
    }

    // 9. Top-level `.git` itself is a symlink.
    {
        let repo = make_repo("sym-dot-git");
        let moved_git = root.join("moved-dot-git");
        fs::rename(repo.join(".git"), &moved_git).unwrap();
        std::os::unix::fs::symlink(&moved_git, repo.join(".git")).unwrap();
        assert_refused("top-level .git symlink", &repo);
    }

    // 10. Symlink to a protected file inside the working tree.
    {
        let repo = make_repo("sym-worktree-file");
        std::os::unix::fs::symlink(&operator_secret, repo.join("sym-secret.txt")).unwrap();
        assert_refused("symlink to protected file in working tree", &repo);
    }

    // 11. Symlink to a protected directory (`HOME`) inside the working tree.
    {
        let repo = make_repo("sym-worktree-dir");
        std::os::unix::fs::symlink(&home_dir, repo.join("sym-home")).unwrap();
        assert_refused("symlink to protected dir in working tree", &repo);
    }

    // 12. Symlink to `.git/config` inside the working tree.
    {
        let repo = make_repo("sym-worktree-git-config");
        std::os::unix::fs::symlink(".git/config", repo.join("sym-git-config")).unwrap();
        assert_refused("symlink to .git/config in working tree", &repo);
    }

    // 13. Control: benign working-tree file and benign repo-internal symlink succeed.
    {
        let repo = make_repo("control-benign");
        fs::create_dir_all(repo.join("docs")).unwrap();
        std::os::unix::fs::symlink("../a.txt", repo.join("docs/a-link.txt")).unwrap();
        let sandbox = run_setup(&repo).expect("benign checkout must set up cleanly");
        let res = sandbox
            .exec(&ShellRequest::new(
                "cat a.txt && readlink docs/a-link.txt && cat docs/a-link.txt",
            ))
            .unwrap();
        assert_eq!(res.exit_code, Some(0), "{}", res.output);
        assert!(res.output.contains("benign"), "{}", res.output);
        assert!(res.output.contains("../a.txt"), "{}", res.output);
    }
}

/// Guard that restores directory permissions on drop so `TempDir` cleanup always succeeds even if
/// an assertion panics.
struct RestorePermissions {
    path: PathBuf,
    mode: u32,
}

impl Drop for RestorePermissions {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
}

/// Issue #85 (finding 1): exhausting the protected-directory scan entry cap must fail closed and
/// clean up the staging directory rather than authorizing the copy.
#[test]
fn sandbox_copy_fails_closed_when_protected_scan_hits_entry_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);

    let env = clean_host_env(&root);
    let home_dir = PathBuf::from(env.get("HOME").unwrap());
    fs::create_dir_all(&home_dir).unwrap();
    for i in 0..12 {
        fs::write(home_dir.join(format!("entry-{i:02}.txt")), "noise").unwrap();
    }

    let staging_parent = root.join("staging-root");
    fs::create_dir_all(&staging_parent).unwrap();

    let repo = root.join("repo-scan-cap");
    init(&repo);
    commit(&repo, &[("a.txt", Some("benign\n"))], "init");

    // Hard-link a hook file into the working tree so `nlink > 1` triggers the lazy protected scan.
    let hooks_dir = repo.join(".git/hooks");
    fs::create_dir_all(&hooks_dir).unwrap();
    let hook_file = hooks_dir.join("synthetic-hook");
    fs::write(&hook_file, "HOOK_SECRET_MARKER").unwrap();
    fs::hard_link(&hook_file, repo.join("linked-hook.txt")).unwrap();

    let ipc_dir = root.join("ipc");
    fs::create_dir_all(&ipc_dir).unwrap();

    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(env)
            .with_ipc_paths([&ipc_dir])
            .with_staging_parent(&staging_parent)
            .with_protected_scan_limit(4),
    )
    .expect_err("scan cap exhaustion must fail closed");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    assert!(
        err.message.contains("exceeded limit"),
        "error should explain scan cap exhaustion: {err}"
    );
    let leftover: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
    assert!(
        leftover.is_empty(),
        "staging dir must be empty after scan-cap refusal"
    );
}

/// Issue #85 (finding 1): an unreadable protected directory (hooks or protected root subdir) must
/// fail closed and clean up the staging directory rather than silently skipping it.
#[test]
fn sandbox_copy_fails_closed_when_protected_dir_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: `geteuid` has no preconditions and is thread-safe.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);

    let env = clean_host_env(&root);
    let home_dir = PathBuf::from(env.get("HOME").unwrap());
    fs::create_dir_all(&home_dir).unwrap();

    let staging_parent = root.join("staging-root");
    fs::create_dir_all(&staging_parent).unwrap();
    let ipc_dir = root.join("ipc");
    fs::create_dir_all(&ipc_dir).unwrap();

    // Case A: `.git/hooks` is unreadable (`0o000`), and a hook file is hard-linked into the tree.
    {
        let repo = root.join("repo-unreadable-hooks");
        init(&repo);
        commit(&repo, &[("a.txt", Some("benign\n"))], "init");

        let hooks_dir = repo.join(".git/hooks");
        fs::create_dir_all(&hooks_dir).unwrap();
        let hook_file = hooks_dir.join("secret-hook");
        fs::write(&hook_file, "UNREADABLE_HOOK_SECRET").unwrap();
        fs::hard_link(&hook_file, repo.join("linked-hook.txt")).unwrap();

        fs::set_permissions(&hooks_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = RestorePermissions {
            path: hooks_dir.clone(),
            mode: 0o700,
        };

        let err = Sandbox::setup(
            SandboxConfig::new(&repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(env.clone())
                .with_ipc_paths([&ipc_dir])
                .with_staging_parent(&staging_parent),
        )
        .expect_err("unreadable .git/hooks must fail closed");
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
        assert!(
            err.message.contains("cannot scan protected directory")
                && err.message.contains("hooks"),
            "error must cite unreadable .git/hooks rather than unrelated host path: {err}"
        );
        let leftover: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
        assert!(
            leftover.is_empty(),
            "staging dir must be empty after unreadable-hooks refusal"
        );
    }

    // Case B: a subdirectory under protected `HOME` is unreadable (`0o000`).
    {
        let repo = root.join("repo-unreadable-home");
        init(&repo);
        commit(&repo, &[("a.txt", Some("benign\n"))], "init");

        let locked_dir = home_dir.join("locked");
        fs::create_dir_all(&locked_dir).unwrap();
        let secret = locked_dir.join("secret.txt");
        fs::write(&secret, "UNREADABLE_HOME_SECRET").unwrap();
        fs::hard_link(&secret, repo.join("linked-locked.txt")).unwrap();

        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = RestorePermissions {
            path: locked_dir.clone(),
            mode: 0o700,
        };

        let err = Sandbox::setup(
            SandboxConfig::new(&repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(env)
                .with_ipc_paths([&ipc_dir])
                .with_staging_parent(&staging_parent),
        )
        .expect_err("unreadable protected HOME subdir must fail closed");
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
        assert!(
            err.message.contains("cannot scan protected directory")
                && err.message.contains("locked"),
            "error must cite unreadable HOME/locked dir rather than unrelated host path: {err}"
        );
        let leftover: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
        assert!(
            leftover.is_empty(),
            "staging dir must be empty after unreadable-HOME refusal"
        );
    }
}

/// Issue #85 (finding 2): in a linked worktree where `git_dir/index` is copied, the main
/// checkout's distinct `common_dir/index` must remain protected and a working-tree hard link to it
/// must be refused.
#[test]
fn sandbox_copy_protects_non_selected_common_dir_index_in_linked_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);

    let env = clean_host_env(&root);
    let home_dir = PathBuf::from(env.get("HOME").unwrap());
    fs::create_dir_all(&home_dir).unwrap();

    let staging_parent = root.join("staging-root");
    fs::create_dir_all(&staging_parent).unwrap();
    let ipc_dir = root.join("ipc");
    fs::create_dir_all(&ipc_dir).unwrap();

    let main_repo = root.join("main-repo");
    init(&main_repo);
    commit(&main_repo, &[("a.txt", Some("main\n"))], "init");

    let wt_repo = root.join("linked-wt");
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "wt-branch",
            wt_repo.to_str().unwrap(),
        ],
    );
    commit(&wt_repo, &[("wt.txt", Some("worktree\n"))], "wt commit");

    let common_index = main_repo.join(".git/index");
    assert!(common_index.is_file(), "main checkout must have .git/index");

    // Control: a benign multiply-linked file inside the linked worktree exercises the full
    // protected-directory inode scan and must still set up cleanly.
    let benign_peer = root.join("benign-unprotected-peer.txt");
    fs::write(&benign_peer, "benign\n").unwrap();
    fs::hard_link(&benign_peer, wt_repo.join("benign-hardlink.txt")).unwrap();
    {
        let sandbox = Sandbox::setup(
            SandboxConfig::new(&wt_repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(env.clone())
                .with_ipc_paths([&ipc_dir])
                .with_staging_parent(&staging_parent),
        )
        .expect("linked worktree with benign multiply-linked file must set up");
        drop(sandbox);
    }

    // Attack: hard-link the non-selected `common_dir/index` into the linked worktree.
    fs::hard_link(&common_index, wt_repo.join("linked-main-index")).unwrap();
    let err = Sandbox::setup(
        SandboxConfig::new(&wt_repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(env)
            .with_ipc_paths([&ipc_dir])
            .with_staging_parent(&staging_parent),
    )
    .expect_err("hard link to non-selected common_dir/index must be refused");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
    assert!(
        err.message.contains("linked-main-index")
            && err.message.contains("is linked to a protected file"),
        "error must identify the non-selected index hard link: {err}"
    );
    let leftover: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
    assert!(
        leftover.is_empty(),
        "staging dir must be empty after linked-worktree index refusal"
    );
}

/// Issue #85 (finding 3): `.git/config` must be checked against independently protected paths
/// (explicit symlinked operator inputs and protected git/HOME directories) before extracting
/// allowlisted keys from a verified snapshot, while benign multiply-linked configs still succeed
/// and oversized config snapshots are rejected cleanly.
#[test]
fn sandbox_copy_refuses_hard_linked_git_config_to_protected_input() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);

    let env = clean_host_env(&root);
    let home_dir = PathBuf::from(env.get("HOME").unwrap());
    fs::create_dir_all(&home_dir).unwrap();

    let staging_parent = root.join("staging-root");
    fs::create_dir_all(&staging_parent).unwrap();
    let ipc_dir = root.join("ipc");
    fs::create_dir_all(&ipc_dir).unwrap();

    // Control: `.git/config` hard-linked to an unprotected peer file triggers the lazy scan and
    // must still succeed with deterministic IPC roots.
    {
        let repo = root.join("repo-config-benign-hl");
        init(&repo);
        commit(&repo, &[("a.txt", Some("benign\n"))], "init");

        let benign_config = root.join("benign-config-peer.ini");
        fs::write(
            &benign_config,
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n[extensions]\n\tfixture = BENIGN_MARKER\n",
        )
        .unwrap();
        let dot_git_config = repo.join(".git/config");
        fs::remove_file(&dot_git_config).unwrap();
        fs::hard_link(&benign_config, &dot_git_config).unwrap();

        let sandbox = Sandbox::setup(
            SandboxConfig::new(&repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(env.clone())
                .with_ipc_paths([&ipc_dir])
                .with_staging_parent(&staging_parent),
        )
        .expect("benign multiply-linked .git/config must set up");
        drop(sandbox);
    }

    // Case A: symlinked protected operator input points to a synthetic Git-format file
    // hard-linked as `.git/config` with an allowlisted key (`extensions.fixture`).
    {
        let target_file = root.join("real-operator-config.ini");
        fs::write(
            &target_file,
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n[extensions]\n\tfixture = OPERATOR_CONFIG_MARKER\n",
        )
        .unwrap();
        let symlinked_input = root.join("operator-input-link.yaml");
        std::os::unix::fs::symlink(&target_file, &symlinked_input).unwrap();

        let repo = root.join("repo-config-operator-hl");
        init(&repo);
        commit(&repo, &[("a.txt", Some("benign\n"))], "init");

        let dot_git_config = repo.join(".git/config");
        fs::remove_file(&dot_git_config).unwrap();
        fs::hard_link(&target_file, &dot_git_config).unwrap();

        let err = Sandbox::setup(
            SandboxConfig::new(&repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(env.clone())
                .with_ipc_paths([&ipc_dir])
                .with_harness_private_paths([symlinked_input])
                .with_staging_parent(&staging_parent),
        )
        .expect_err(".git/config hard-linked to symlinked protected input must be refused");
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
        assert!(
            err.message.contains("config") && err.message.contains("is linked to a protected file"),
            "error must cite the hard-linked git config: {err}"
        );
        let leftover: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
        assert!(
            leftover.is_empty(),
            "staging dir must be empty after config-source refusal"
        );
    }

    // Case B: `.git/config` hard-linked to a file inside `.git/hooks/` (discovered via lazy scan).
    {
        let repo = root.join("repo-config-hooks-hl");
        init(&repo);
        commit(&repo, &[("a.txt", Some("benign\n"))], "init");

        let hooks_dir = repo.join(".git/hooks");
        fs::create_dir_all(&hooks_dir).unwrap();
        let hook_config = hooks_dir.join("secret-config");
        fs::write(
            &hook_config,
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n[extensions]\n\tfixture = HOOK_CONFIG_MARKER\n",
        )
        .unwrap();

        let dot_git_config = repo.join(".git/config");
        fs::remove_file(&dot_git_config).unwrap();
        fs::hard_link(&hook_config, &dot_git_config).unwrap();

        let err = Sandbox::setup(
            SandboxConfig::new(&repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(env.clone())
                .with_ipc_paths([&ipc_dir])
                .with_staging_parent(&staging_parent),
        )
        .expect_err(".git/config hard-linked to .git/hooks file must be refused");
        assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
        assert!(
            err.message.contains("config") && err.message.contains("is linked to a protected file"),
            "error must cite the hard-linked git config: {err}"
        );
        let leftover: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
        assert!(
            leftover.is_empty(),
            "staging dir must be empty after hook-config refusal"
        );
    }

    // Case C: comment-heavy `.git/config` at the 256 KiB snapshot limit succeeds, and 1 byte over
    // the limit fails closed with staging cleanup.
    {
        const LIMIT: usize = 256 * 1024;
        let repo = root.join("repo-config-size-limit");
        init(&repo);
        commit(&repo, &[("a.txt", Some("benign\n"))], "init");

        let header = "[core]\n\trepositoryformatversion = 0\n\tbare = false\n# ";
        let mut at_limit = String::with_capacity(LIMIT);
        at_limit.push_str(header);
        while at_limit.len() + 1 < LIMIT {
            at_limit.push('c');
        }
        at_limit.push('\n');
        assert_eq!(at_limit.len(), LIMIT);

        let dot_git_config = repo.join(".git/config");
        fs::write(&dot_git_config, &at_limit).unwrap();
        let sandbox = Sandbox::setup(
            SandboxConfig::new(&repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(env.clone())
                .with_ipc_paths([&ipc_dir])
                .with_staging_parent(&staging_parent),
        )
        .expect("256 KiB comment-heavy .git/config must set up");
        drop(sandbox);

        let mut over_limit = at_limit;
        over_limit.push('x');
        assert_eq!(over_limit.len(), LIMIT + 1);
        fs::write(&dot_git_config, &over_limit).unwrap();
        let err = Sandbox::setup(
            SandboxConfig::new(&repo, NO_CREDENTIALS)
                .with_bwrap_path(&fake_bwrap)
                .with_host_env(env)
                .with_ipc_paths([&ipc_dir])
                .with_staging_parent(&staging_parent),
        )
        .expect_err("256 KiB + 1 .git/config must be rejected before parsing");
        assert_eq!(err.kind, SetupFailureKind::WorkspaceCopy, "{err}");
        assert!(
            err.message.contains("snapshot limit"),
            "error must report snapshot limit: {err}"
        );
        let leftover: Vec<_> = fs::read_dir(&staging_parent).unwrap().collect();
        assert!(
            leftover.is_empty(),
            "staging dir must be empty after oversized config rejection"
        );
    }
}

#[test]
fn issue_83_sandbox_redacts_timeout_prefixes_and_lossy_utf8_across_cap() {
    use review_kernel::{REDACTED, Secrets};

    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");

    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);

    let token = "PLANTED_TOKEN_END".to_string();
    let big_secret = format!("PLANTED-{}", "Q".repeat(7_000));
    let lossy_secret = "PRELUDE\u{FFFD}tail".to_string();
    let secrets = Secrets::new([token.clone(), big_secret.clone(), lossy_secret]);

    // 1. H3: Timeout suppresses trailing proper secret prefixes on both stdout and stderr while
    //    preserving unrelated partial output.
    let cfg = SandboxConfig::new(&repo, NO_CREDENTIALS)
        .with_bwrap_path(&fake_bwrap)
        .with_host_env(clean_host_env(&root))
        .with_timeouts(Duration::from_secs(1), Duration::from_secs(5))
        .with_secrets(secrets.clone());
    let sandbox = Sandbox::setup(cfg).unwrap();

    // stdout partial token at timeout
    let stdout_timeout = sandbox
        .exec(&ShellRequest::new(
            "printf 'ok-stdout\\nPLANTED_'; sleep 5; printf 'TOKEN_END'",
        ))
        .unwrap();
    assert!(stdout_timeout.timed_out, "{stdout_timeout:?}");
    assert!(
        stdout_timeout.output.contains("ok-stdout"),
        "unrelated stdout partial output must be preserved: {:?}",
        stdout_timeout.output
    );
    assert!(
        !stdout_timeout.output.contains("PLANTED"),
        "leaked stdout timeout prefix: {:?}",
        stdout_timeout.output
    );

    // stderr partial token at timeout
    let stderr_timeout = sandbox
        .exec(&ShellRequest::new(
            "printf 'ok-stderr\\nPLANTED_' >&2; sleep 5; printf 'TOKEN_END' >&2",
        ))
        .unwrap();
    assert!(stderr_timeout.timed_out, "{stderr_timeout:?}");
    assert!(
        stderr_timeout.output.contains("ok-stderr"),
        "unrelated stderr partial output must be preserved: {:?}",
        stderr_timeout.output
    );
    assert!(
        !stderr_timeout.output.contains("PLANTED"),
        "leaked stderr timeout prefix: {:?}",
        stderr_timeout.output
    );

    // Unrelated partial output at timeout stays intact.
    let unrelated = sandbox
        .exec(&ShellRequest::new(
            "printf 'unrelated partial output\\n'; sleep 5",
        ))
        .unwrap();
    assert!(unrelated.timed_out, "{unrelated:?}");
    assert_eq!(unrelated.output, "unrelated partial output\n");
    assert!(!unrelated.output_truncated, "{unrelated:?}");

    // The read cap can cut the output of a command that then times out.
    let capped_timeout = sandbox
        .exec(&ShellRequest::new(
            "head -c 400000 /dev/zero | tr '\\000' x; sleep 5",
        ))
        .unwrap();
    assert!(capped_timeout.timed_out);
    assert!(
        capped_timeout.output_truncated,
        "{}",
        capped_timeout.output.len()
    );

    // Lossy UTF-8 secret prefix at timeout (`ok\n\xffPRELUDE\xff` before `tail`).
    let lossy_timeout = sandbox
        .exec(&ShellRequest::new(
            "printf 'ok\\n\\377PRELUDE\\377'; sleep 5; printf 'tail'",
        ))
        .unwrap();
    assert!(lossy_timeout.timed_out, "{lossy_timeout:?}");
    assert!(
        lossy_timeout.output.starts_with("ok\n"),
        "{:?}",
        lossy_timeout.output
    );
    assert!(
        !lossy_timeout.output.contains("PRELU"),
        "leaked lossy timeout prefix: {:?}",
        lossy_timeout.output
    );

    // 2. M2 & M4: Normal exit with small output_cap covering straddling 7,008-byte secret AND
    //    lossy UTF-8 secret with invalid bytes on both sides of the cut.
    for cap in [128usize, 129, 133] {
        let mut cfg = SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(clean_host_env(&root))
            .with_timeouts(Duration::from_secs(5), Duration::from_secs(10))
            .with_secrets(secrets.clone());
        cfg.output_cap = cap;
        let capped_sandbox = Sandbox::setup(cfg).unwrap();

        // 122 bytes of 'a' + 0xff + "PRELUDE" + 0xff + "tail" -> cuts inside PRELUDE at 128/129
        // and after PRELUDE\xff at 133.
        let lossy_cmd = format!("printf '%s\\377PRELUDE\\377tail' '{}'", "a".repeat(122));
        let res = capped_sandbox.exec(&ShellRequest::new(lossy_cmd)).unwrap();
        assert!(!res.timed_out);
        assert_eq!(res.exit_code, Some(0));
        assert!(
            res.output.len() <= cap,
            "cap={cap}, len={}",
            res.output.len()
        );
        assert!(
            !res.output.contains("PRELU"),
            "cap={cap}: leaked lossy prefix in {:?}",
            res.output
        );

        // Straddling 7,008-byte secret across `cap`.
        let big_cmd = format!("printf '%s%s-end' '{}' '{}'", "b".repeat(120), big_secret);
        let res = capped_sandbox.exec(&ShellRequest::new(big_cmd)).unwrap();
        assert!(!res.timed_out);
        assert_eq!(res.exit_code, Some(0));
        assert!(
            res.output.len() <= cap,
            "cap={cap}, len={}",
            res.output.len()
        );
        assert!(
            !res.output.contains("PLANTED"),
            "cap={cap}: leaked big secret prefix in {:?}",
            res.output
        );
        assert!(
            res.output.contains("[RE") || res.output.contains(REDACTED),
            "cap={cap}: expected redaction marker in {:?}",
            res.output
        );
        assert!(res.output_truncated, "cap={cap}: {:?}", res.output);

        let whole = capped_sandbox
            .exec(&ShellRequest::new("printf 'whole'"))
            .unwrap();
        assert!(!whole.output_truncated, "cap={cap}: {:?}", whole.output);

        // A signal, or a background process that keeps the output open, can end it early.
        for command in ["printf 'early'; kill -KILL $$", "sleep 1 & printf 'early'"] {
            let early = capped_sandbox.exec(&ShellRequest::new(command)).unwrap();
            assert!(!early.timed_out, "{command}");
            assert!(early.output_truncated, "{command}: {early:?}");
        }
    }
}

#[test]
fn bundled_skills_dir_mounts_read_only_and_rejects_inside_checkout_or_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);
    let env = clean_host_env(&root);

    // Skills directory inside protected HOME is approved because it is mounted read-only.
    let skills = root.join("home/bytemark-skills");
    fs::create_dir_all(skills.join("docs-drift-review/scripts")).unwrap();
    fs::write(
        skills.join("docs-drift-review/scripts/quote_check.py"),
        "print('ok')\n",
    )
    .unwrap();
    let sandbox = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(env.clone())
            .with_bundled_skills_dir(&skills),
    )
    .expect("bundled skills directory must mount read-only");
    let args: Vec<String> = sandbox
        .base_args()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let skills_str = skills.to_string_lossy().into_owned();
    assert!(
        args.windows(3).any(|window| window[0] == "--ro-bind"
            && window[1] == skills_str
            && window[2] == skills_str),
        "missing read-only skills mount: {args:?}"
    );
    assert!(
        !args
            .windows(3)
            .any(|window| window[0] == "--bind" && window[1] == skills_str),
        "skills directory must never be mounted writable: {args:?}"
    );

    // A skills directory inside the checkout is refused.
    let inner = repo.join("skills");
    fs::create_dir_all(&inner).unwrap();
    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(env.clone())
            .with_bundled_skills_dir(&inner),
    )
    .expect_err("skills directory inside the checkout must be refused");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");

    // A symlinked skills path is refused.
    let link = root.join("skills-link");
    std::os::unix::fs::symlink(&skills, &link).unwrap();
    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(env.clone())
            .with_bundled_skills_dir(&link),
    )
    .expect_err("symlinked skills directory must be refused");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");

    // A skills directory inside RUNNER_TEMP is refused.
    let in_runner_temp = root.join("runner-temp/skills");
    fs::create_dir_all(&in_runner_temp).unwrap();
    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(env.clone())
            .with_bundled_skills_dir(&in_runner_temp),
    )
    .expect_err("skills directory inside RUNNER_TEMP must be refused");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");

    // A skills directory inside a harness private path is refused.
    let private_root = root.join("private");
    let in_private = private_root.join("skills");
    fs::create_dir_all(&in_private).unwrap();
    let err = Sandbox::setup(
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_host_env(env)
            .with_harness_private_paths([private_root])
            .with_bundled_skills_dir(&in_private),
    )
    .expect_err("skills directory inside a harness private path must be refused");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
}
