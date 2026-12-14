//! The git service and the choice of the repo config commit, through the kernel's public API.
//! FF-0003-5 starts here: repo files load from the base commit, and under
//! `repo-config-source: head` only the config file comes from the PR head, and only for a
//! trusted author on a same-repo pull request.

#![cfg(unix)]

#[path = "support/git_fixture.rs"]
mod git_fixture;

use std::fs;
use std::path::Path;

use git_fixture::{Fixture, commit, git, init};
use review_kernel::config::{
    self, Config, ConfigError, MAX_FILE_BYTES, ModelCatalog, PluginIds, PluginKind, PullRequest,
    RepoConfigSource, RepoLayer, Sources,
};
use review_kernel::git::{ReadError, RepoPath};
use review_kernel::{Git, Repo};

fn plugin_ids() -> PluginIds {
    let mut ids = PluginIds::default();
    ids.add(PluginKind::Tools, "shell");
    ids.add(PluginKind::Filters, "schema");
    ids.require(PluginKind::Filters, "schema");
    ids
}

fn repo(dir: &Path, base: &str, head: &str) -> Repo {
    Repo::resolve(Git::open(dir).unwrap(), base, head).unwrap()
}

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

fn operator(dir: &Path, text: Option<&str>) -> config::Operator {
    let file = text.map(|text| {
        let file = dir.join("operator.yaml");
        fs::write(&file, text).unwrap();
        file
    });
    config::read_operator(&Sources {
        operator_file: file,
        ..Sources::default()
    })
}

const HEAD_MODE: &str = "version: 1\nrepo-config-source: head\n";
const TRUSTED_SAME_REPO: PullRequest = PullRequest {
    trusted_author: true,
    same_repo: true,
};

/// Reads the repo layer and merges it. The layer's side, its warnings and the merged config.
fn select(
    fixture: &Fixture,
    head: &str,
    operator_text: Option<&str>,
    pull_request: PullRequest,
) -> Result<(RepoLayer, Config), ConfigError> {
    let repo = repo(&fixture.repo, &fixture.base, head);
    let operator = operator(&fixture.root, operator_text);
    let layer = operator.read_repo(&repo, &path("review.yaml"), pull_request)?;
    let config = operator.merge(&plugin_ids(), &ModelCatalog::empty(), Some(layer.clone()))?;
    Ok((layer, config))
}

#[test]
fn ff_0003_5_repo_files_and_config_come_from_the_base_commit() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path());
    let resends = |config: &Config| config.retry.resends_per_request.value;
    let shell_off = |config: &Config| !config.is_active(PluginKind::Tools, "shell");

    // Profiles, prompts and plugins: the one reader that other services get reads the base.
    let pinned = repo(&fixture.repo, "main", "topic");
    assert_eq!(pinned.base().as_str(), fixture.base);
    assert_eq!(pinned.head().as_str(), fixture.invalid);
    for file in git_fixture::OTHER_FILES {
        let text = pinned.read_base_file(&path(file), MAX_FILE_BYTES).unwrap();
        assert_eq!(text.as_deref(), Some(&b"base\n"[..]), "{file}");
    }

    // By default, the base copy applies, whoever the author is.
    for pr in [PullRequest::default(), TRUSTED_SAME_REPO] {
        let (layer, config) = select(&fixture, &fixture.head, None, pr).unwrap();
        assert_eq!(layer.side(), RepoConfigSource::Base);
        assert_eq!(resends(&config), 1);
        assert!(!shell_off(&config));
        assert!(layer.notes().is_empty(), "{:?}", layer.notes());
    }

    // Under `head`, a trusted same-repo author gets the head copy, and a warning lists the keys
    // that differ: one changed and one added, never a value.
    let (layer, config) =
        select(&fixture, &fixture.head, Some(HEAD_MODE), TRUSTED_SAME_REPO).unwrap();
    assert_eq!(layer.side(), RepoConfigSource::Head);
    assert_eq!(resends(&config), 0);
    assert!(shell_off(&config));
    let [note] = layer.notes() else {
        panic!("{:?}", layer.notes())
    };
    let short = |sha: &str| sha[..12].to_string();
    for part in [
        format!("PR head commit {}", short(&fixture.head)),
        format!(
            "the keys that differ from the base commit {}: models.retry.resends-per-request, plugins.tools.disable",
            short(&fixture.base)
        ),
    ] {
        assert!(note.contains(&part), "`{note}` lacks `{part}`");
    }
    assert!(config.warnings().contains(note));

    // For a fork or an untrusted author, the base config applies, with a warning that says why.
    for (pr, reason) in [
        (
            PullRequest {
                trusted_author: true,
                same_repo: false,
            },
            "the pull request is from a fork",
        ),
        (
            PullRequest {
                trusted_author: false,
                same_repo: true,
            },
            "the author is not trusted",
        ),
        (
            PullRequest::default(),
            "the author is not trusted and the pull request is from a fork",
        ),
    ] {
        let (layer, config) = select(&fixture, &fixture.head, Some(HEAD_MODE), pr).unwrap();
        assert_eq!(layer.side(), RepoConfigSource::Base, "{reason}");
        assert_eq!(resends(&config), 1, "{reason}");
        assert!(!shell_off(&config), "{reason}");
        let [note] = layer.notes() else {
            panic!("{:?}", layer.notes())
        };
        assert!(note.contains(reason), "`{note}` lacks `{reason}`");
    }

    // Under `head`, a PR head config that names a process plugin fails with the key and the file.
    let e = select(
        &fixture,
        &fixture.invalid,
        Some(HEAD_MODE),
        TRUSTED_SAME_REPO,
    )
    .unwrap_err();
    assert_eq!(e.path.as_deref(), Some("plugins.load[0].process"), "{e}");
    assert_eq!(e.source.file(), Some(Path::new("review.yaml")), "{e}");
    assert!(e.message.contains("names a process plugin"), "{e}");
    assert!(e.message.contains("in the PR head commit"), "{e}");
    // The same file in the base commit fails the same way under the default.
    let invalid_base = repo(&fixture.repo, &fixture.invalid, &fixture.invalid);
    let e = operator(&fixture.root, None)
        .read_repo(&invalid_base, &path("review.yaml"), PullRequest::default())
        .and_then(|layer| {
            operator(&fixture.root, None).merge(&plugin_ids(), &ModelCatalog::empty(), Some(layer))
        })
        .unwrap_err();
    assert_eq!(e.path.as_deref(), Some("plugins.load[0].process"), "{e}");
    assert!(e.message.contains("names a process plugin"), "{e}");

    // Adding or removing an empty mapping is reported in the changed-key warning.
    let empty_dir = tempfile::tempdir().unwrap();
    let empty_root = fs::canonicalize(empty_dir.path()).unwrap();
    let empty_repo = empty_root.join("repo");
    init(&empty_repo);
    let plain = commit(
        &empty_repo,
        &[("review.yaml", Some("version: 1\n"))],
        "plain",
    );
    let empty_map = commit(
        &empty_repo,
        &[("review.yaml", Some("version: 1\nmodels: {retry: {}}\n"))],
        "empty map",
    );
    for (label, base, head) in [("add", &plain, &empty_map), ("remove", &empty_map, &plain)] {
        let pinned = repo(&empty_repo, base, head);
        let op = operator(&empty_root, Some(HEAD_MODE));
        let layer = op
            .read_repo(&pinned, &path("review.yaml"), TRUSTED_SAME_REPO)
            .unwrap();
        let config = op
            .merge(&plugin_ids(), &ModelCatalog::empty(), Some(layer.clone()))
            .unwrap();
        let [note] = layer.notes() else {
            panic!("{label}: {:?}", layer.notes())
        };
        let want = format!(
            "the keys that differ from the base commit {}: models.retry",
            short(base)
        );
        assert!(note.ends_with(&want), "{label}: `{note}` lacks `{want}`");
        assert!(config.warnings().contains(note), "{label}");
    }

    // FF-0003-5 profile and prompt extension (66.R12, 66.D10): PR-head edits to a repo profile,
    // prompt, or skill file do not apply under either `base` (default) or `repo-config-source: head`,
    // and a head-only profile path fails to load from the base commit.
    let prof_dir = tempfile::tempdir().unwrap();
    let prof_root = fs::canonicalize(prof_dir.path()).unwrap();
    let prof_repo = prof_root.join("prof-repo");
    init(&prof_repo);
    let base_sha = commit(
        &prof_repo,
        &[
            (
                "review.yaml",
                Some(
                    "version: 1\nmodels: {retry: {resends-per-request: 1}}\nplugins:\n  load:\n    - profile: profiles/custom.json\n    - skill: skills/custom/SKILL.md\n",
                ),
            ),
            (
                "profiles/custom.json",
                Some(
                    r#"{"api": 1, "name": "default", "prompt": "prompts/reviewer.md", "focus": "BASE-PROFILE-FOCUS"}"#,
                ),
            ),
            (
                "prompts/reviewer.md",
                Some("---\napi: 1\n---\nBASE-PROMPT-BODY\n"),
            ),
            (
                "skills/custom/SKILL.md",
                Some("---\napi: 1\nname: custom\n---\nBASE-SKILL-BODY\n"),
            ),
        ],
        "base profile and prompt",
    );
    let head_sha = commit(
        &prof_repo,
        &[
            (
                "review.yaml",
                Some(
                    "version: 1\nmodels: {retry: {resends-per-request: 0}}\nplugins:\n  load:\n    - profile: profiles/custom.json\n    - skill: skills/custom/SKILL.md\n",
                ),
            ),
            (
                "profiles/custom.json",
                Some(
                    r#"{"api": 1, "name": "default", "prompt": "prompts/reviewer.md", "focus": "HEAD-PROFILE-FOCUS"}"#,
                ),
            ),
            (
                "prompts/reviewer.md",
                Some("---\napi: 1\n---\nHEAD-PROMPT-BODY\n"),
            ),
            (
                "skills/custom/SKILL.md",
                Some("---\napi: 1\nname: custom\n---\nHEAD-SKILL-BODY\n"),
            ),
        ],
        "head edits profile, prompt, and skill",
    );
    let head_only_sha = commit(
        &prof_repo,
        &[
            (
                "review.yaml",
                Some("version: 1\nplugins:\n  load:\n    - profile: profiles/head-only.json\n"),
            ),
            (
                "profiles/head-only.json",
                Some(r#"{"api": 1, "name": "default", "focus": "HEAD-ONLY"}"#),
            ),
        ],
        "head-only profile",
    );

    for (mode, op_text) in [("base", None), ("head", Some(HEAD_MODE))] {
        let pinned = repo(&prof_repo, &base_sha, &head_sha);
        let op = operator(&prof_root, op_text);
        let layer = op
            .read_repo(&pinned, &path("review.yaml"), TRUSTED_SAME_REPO)
            .unwrap();
        let config = op
            .merge(&plugin_ids(), &ModelCatalog::empty(), Some(layer))
            .unwrap();
        let loaded = config.read_declarative_entries(Some(&pinned)).unwrap();
        assert_eq!(loaded.len(), 2, "{mode}: {loaded:?}");
        assert_eq!(loaded[0].sha.as_deref(), Some(base_sha.as_str()), "{mode}");
        assert!(loaded[0].text.contains("BASE-PROFILE-FOCUS"), "{mode}");
        assert!(!loaded[0].text.contains("HEAD-PROFILE-FOCUS"), "{mode}");
        let companion =
            config::read_declarative_companion(&loaded[0], "prompts/reviewer.md", Some(&pinned))
                .unwrap()
                .unwrap();
        assert!(
            companion.contains("BASE-PROMPT-BODY"),
            "{mode}: {companion}"
        );
        assert!(
            !companion.contains("HEAD-PROMPT-BODY"),
            "{mode}: {companion}"
        );
        assert!(loaded[1].text.contains("BASE-SKILL-BODY"), "{mode}");
        assert!(!loaded[1].text.contains("HEAD-SKILL-BODY"), "{mode}");
    }

    // Under `head`, pointing `plugins.load` at a file that exists only in the PR head fails.
    let pinned_only = repo(&prof_repo, &base_sha, &head_only_sha);
    let op = operator(&prof_root, Some(HEAD_MODE));
    let layer = op
        .read_repo(&pinned_only, &path("review.yaml"), TRUSTED_SAME_REPO)
        .unwrap();
    let config = op
        .merge(&plugin_ids(), &ModelCatalog::empty(), Some(layer))
        .unwrap();
    let err = config
        .read_declarative_entries(Some(&pinned_only))
        .unwrap_err();
    assert_eq!(
        err.path.as_deref(),
        Some("plugins.load[0].profile"),
        "{err}"
    );
    assert!(
        err.message.contains("was not found in the base commit"),
        "{err}"
    );
}

#[test]
fn a_head_config_that_adds_or_removes_the_file_lists_every_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let empty = commit(&repo_dir, &[], "empty");
    let added = commit(
        &repo_dir,
        &[("review.yaml", Some(git_fixture::BASE_CONFIG))],
        "add",
    );
    let removed = commit(&repo_dir, &[("review.yaml", None)], "remove");
    let read = |base: &str, head: &str| {
        let repo = repo(&repo_dir, base, head);
        operator(&root, Some(HEAD_MODE))
            .read_repo(&repo, &path("review.yaml"), TRUSTED_SAME_REPO)
            .unwrap()
    };
    let keys = "models.retry.resends-per-request, version";
    let layer = read(&empty, &added);
    assert!(layer.has_file());
    assert!(layer.notes()[0].ends_with(keys), "{:?}", layer.notes());
    let layer = read(&added, &removed);
    assert!(!layer.has_file());
    assert!(layer.notes()[0].ends_with(keys), "{:?}", layer.notes());
    let layer = read(&added, &added);
    assert!(
        layer.notes()[0].ends_with("no key differs from the base commit"),
        "{:?}",
        layer.notes()
    );
    // With no file at the base commit, the default run has no repo config.
    let pinned = repo(&repo_dir, &empty, &added);
    let layer = operator(&root, None)
        .read_repo(&pinned, &path("review.yaml"), TRUSTED_SAME_REPO)
        .unwrap();
    assert!(!layer.has_file());
}

#[test]
fn an_invalid_base_copy_with_operator_key_fails_in_both_modes() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let grants_base = commit(
        &repo_dir,
        &[("review.yaml", Some("version: 1\ngrants: {}\n"))],
        "grants base",
    );
    let unknown_plugin_base = commit(
        &repo_dir,
        &[(
            "review.yaml",
            Some("version: 1\nplugins: {tools: {disable: [unknown]}}\n"),
        )],
        "unknown plugin base",
    );
    let valid_base = commit(
        &repo_dir,
        &[("review.yaml", Some(git_fixture::BASE_CONFIG))],
        "valid base",
    );
    let head = commit(
        &repo_dir,
        &[("review.yaml", Some("version: 1\n"))],
        "valid head",
    );
    let run = |base: &str, op_text: Option<&str>| {
        let pinned = repo(&repo_dir, base, &head);
        let op = operator(&root, op_text);
        let layer = op.read_repo(&pinned, &path("review.yaml"), TRUSTED_SAME_REPO)?;
        op.merge(&plugin_ids(), &ModelCatalog::empty(), Some(layer))
    };
    for (base, want_path, want_msg) in [
        (
            &grants_base,
            "grants",
            "only the operator layer may set this key",
        ),
        (&unknown_plugin_base, "plugins.tools.disable[0]", "unknown"),
    ] {
        let default_err = run(base, None).unwrap_err();
        assert_eq!(
            default_err.path.as_deref(),
            Some(want_path),
            "{default_err}"
        );
        assert!(default_err.message.contains(want_msg), "{default_err}");
        let head_err = run(base, Some(HEAD_MODE)).unwrap_err();
        assert_eq!(head_err.path.as_deref(), Some(want_path), "{head_err}");
        assert!(head_err.message.contains(want_msg), "{head_err}");
        assert!(
            head_err.message.contains("in the base commit's copy"),
            "{head_err}"
        );
    }
    // Validating the base copy discards its merged config: only the head copy applies.
    let merged = run(&valid_base, Some(HEAD_MODE)).unwrap();
    assert_eq!(merged.retry.resends_per_request.value, 2);
}

#[test]
fn an_invalid_base_copy_fails_under_head_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[("review.yaml", Some(git_fixture::INVALID_CONFIG))],
        "base",
    );
    let head = commit(
        &repo_dir,
        &[("review.yaml", Some(git_fixture::BASE_CONFIG))],
        "head",
    );
    let e = operator(&root, Some(HEAD_MODE))
        .read_repo(
            &repo(&repo_dir, &base, &head),
            &path("review.yaml"),
            TRUSTED_SAME_REPO,
        )
        .unwrap_err();
    assert_eq!(e.path.as_deref(), Some("plugins.load[0].process"), "{e}");
    assert!(e.message.contains("names a process plugin"), "{e}");
    assert!(e.message.contains("in the base commit's copy"), "{e}");
}

#[test]
fn an_oversized_or_non_utf8_copy_names_its_commit() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let good = commit(
        &repo_dir,
        &[("review.yaml", Some(git_fixture::BASE_CONFIG))],
        "good",
    );
    let big = commit(
        &repo_dir,
        &[(
            "review.yaml",
            Some(&"#".repeat(MAX_FILE_BYTES as usize + 1)),
        )],
        "big",
    );
    fs::write(repo_dir.join("review.yaml"), b"version: 1\n# \xff\n").unwrap();
    let binary = commit(&repo_dir, &[], "binary");
    let short = |sha: &str| sha[..12].to_string();
    let too_large = format!("is larger than the {MAX_FILE_BYTES}-byte cap");
    let cases = [
        (
            &big,
            &good,
            format!("the copy in the base commit {} {too_large}", short(&big)),
        ),
        (
            &good,
            &big,
            format!("the copy in the PR head commit {} {too_large}", short(&big)),
        ),
        (
            &binary,
            &good,
            format!(
                "the copy in the base commit {} is not valid UTF-8",
                short(&binary)
            ),
        ),
        (
            &good,
            &binary,
            format!(
                "the copy in the PR head commit {} is not valid UTF-8",
                short(&binary)
            ),
        ),
    ];
    for (base, head, want) in cases {
        let e = operator(&root, Some(HEAD_MODE))
            .read_repo(
                &repo(&repo_dir, base, head),
                &path("review.yaml"),
                TRUSTED_SAME_REPO,
            )
            .unwrap_err();
        assert_eq!(e.message, want, "{e}");
    }
}

#[test]
fn the_service_reads_one_exact_regular_file_under_the_size_cap() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let big = "#".repeat(MAX_FILE_BYTES as usize + 1);
    let sha = commit(
        &repo_dir,
        &[
            ("dir/file.md", Some("text\n")),
            ("big.yaml", Some(&big)),
            ("-dash.md", Some("dash\n")),
        ],
        "files",
    );
    std::os::unix::fs::symlink("dir/file.md", repo_dir.join("link.md")).unwrap();
    let sha_link = commit(&repo_dir, &[], "link");
    let pinned = repo(&repo_dir, &sha, &sha_link);
    let read = |p: &str| pinned.read_base_file(&path(p), MAX_FILE_BYTES);
    assert_eq!(
        read("dir/file.md").unwrap().as_deref(),
        Some(&b"text\n"[..])
    );
    assert_eq!(read("-dash.md").unwrap().as_deref(), Some(&b"dash\n"[..]));
    assert_eq!(read("missing.md").unwrap(), None);
    // A pattern matches nothing: the path is literal.
    assert_eq!(read("dir/*.md").unwrap(), None);
    assert_eq!(read("dir").unwrap_err(), ReadError::NotAFile("a directory"));
    assert_eq!(
        read("big.yaml").unwrap_err(),
        ReadError::TooLarge {
            cap: MAX_FILE_BYTES
        }
    );
    let linked = Repo::resolve(Git::open(&repo_dir).unwrap(), &sha_link, &sha_link).unwrap();
    assert_eq!(
        linked
            .read_base_file(&path("link.md"), MAX_FILE_BYTES)
            .unwrap_err(),
        ReadError::NotAFile("a symbolic link")
    );
}

#[test]
fn replace_refs_cannot_swap_the_base_copy() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(&repo_dir, &[("review.yaml", Some("base\n"))], "base");
    let original = git(&repo_dir, &["rev-parse", "HEAD:review.yaml"]);
    fs::write(root.join("swap"), "swapped\n").unwrap();
    let swap = git(&repo_dir, &["hash-object", "-w", "../swap"]);
    git(&repo_dir, &["replace", &original, &swap]);
    // Plain git follows the replace ref.
    assert_eq!(git(&repo_dir, &["cat-file", "blob", &original]), "swapped");
    let pinned = repo(&repo_dir, &base, &base);
    assert_eq!(
        pinned
            .read_base_file(&path("review.yaml"), MAX_FILE_BYTES)
            .unwrap()
            .as_deref(),
        Some(&b"base\n"[..])
    );
}

#[test]
fn open_and_resolve_refuse_what_they_cannot_pin() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let sha = commit(&repo_dir, &[("a.md", Some("a\n"))], "a");
    // A directory inside the work tree is not the repository.
    fs::create_dir_all(repo_dir.join("sub")).unwrap();
    assert!(Git::open(&repo_dir.join("sub")).is_err());
    assert!(Git::open(&root.join("missing")).is_err());
    let git = Git::open(&repo_dir).unwrap();
    for bad in [
        "",
        "nope",
        "--all",
        "a.md",
        &format!("{sha}:a.md"),
        "main\n",
    ] {
        let e = Repo::resolve(git.clone(), bad, "main").unwrap_err();
        assert!(
            e.to_string().starts_with("the base revision"),
            "{bad:?}: {e}"
        );
    }
    let tree = git_fixture::git(&repo_dir, &["rev-parse", "HEAD^{tree}"]);
    assert!(Repo::resolve(git.clone(), "main", &tree).is_err());
    let repo = Repo::resolve(git, "main", "HEAD").unwrap();
    assert_eq!((repo.base().as_str(), repo.head().as_str()), (&*sha, &*sha));
}

#[test]
fn repo_files_handle_lists_and_reads_head_tree_only() {
    use plugin_api::{RepoEntryKind, RepoReadError};

    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);
    let base = commit(
        &repo_dir,
        &[
            ("src/shared.rs", Some("base version\n")),
            ("src/base_only.rs", Some("deleted in head\n")),
        ],
        "base",
    );
    let head = commit(
        &repo_dir,
        &[
            ("src/shared.rs", Some("head version\n")),
            ("src/base_only.rs", None),
            ("src/added_in_head.rs", Some("new file in head\n")),
        ],
        "head",
    );
    std::os::unix::fs::symlink("src/shared.rs", repo_dir.join("src/link.rs")).unwrap();
    let head_with_link = commit(&repo_dir, &[], "add symlink");
    // Uncommitted dirty edit in the work tree must never be seen by RepoFiles.
    fs::write(repo_dir.join("src/added_in_head.rs"), "DIRTY WORK TREE\n").unwrap();
    fs::write(repo_dir.join("src/untracked.rs"), "UNTRACKED\n").unwrap();

    let pinned = repo(&repo_dir, &base, &head_with_link);
    let head_files = pinned.head_files();
    assert_eq!(head_files.base_sha(), base);
    assert_eq!(head_files.head_sha(), head_with_link);
    assert_ne!(head, head_with_link);

    // Base read still reads the base commit, while the head-tree handle reads the PR head tree.
    assert_eq!(
        pinned
            .read_base_file(&path("src/shared.rs"), 1024)
            .unwrap()
            .as_deref(),
        Some(&b"base version\n"[..])
    );
    assert_eq!(
        pinned
            .read_base_file(&path("src/base_only.rs"), 1024)
            .unwrap()
            .as_deref(),
        Some(&b"deleted in head\n"[..])
    );
    assert_eq!(
        head_files
            .read_file(&path("src/shared.rs"), 1024)
            .unwrap()
            .as_deref(),
        Some(&b"head version\n"[..])
    );
    assert_eq!(
        head_files
            .read_file(&path("src/added_in_head.rs"), 1024)
            .unwrap()
            .as_deref(),
        Some(&b"new file in head\n"[..])
    );
    assert_eq!(
        head_files
            .read_file(&path("src/untracked.rs"), 1024)
            .unwrap(),
        None
    );
    // Negative test: a base-only blob deleted in head cannot be read through the head-tree handle.
    assert_eq!(
        head_files
            .read_file(&path("src/base_only.rs"), 1024)
            .unwrap(),
        None
    );
    // Negative test: a symlink blob cannot be read through the head-tree handle.
    assert!(matches!(
        head_files.read_file(&path("src/link.rs"), 1024),
        Err(RepoReadError::NotAFile(what)) if what.contains("symbolic link")
    ));
    // Negative test: a directory entry cannot be read as a regular file.
    assert!(matches!(
        head_files.read_file(&path("src"), 1024),
        Err(RepoReadError::NotAFile(what)) if what.contains("directory")
    ));

    let listing = head_files.list_tree(Some(&path("src"))).unwrap();
    assert!(!listing.truncated);
    let summary: Vec<(&str, RepoEntryKind)> = listing
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e.kind))
        .collect();
    assert_eq!(
        summary,
        [
            ("src/added_in_head.rs", RepoEntryKind::File),
            ("src/link.rs", RepoEntryKind::Symlink),
            ("src/shared.rs", RepoEntryKind::File),
        ]
    );
}

#[test]
fn repo_history_handle_reads_merge_base_diff_log_blame_and_truncates_on_utf8_boundary() {
    use plugin_api::RepoReadError;

    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo_dir = root.join("repo");
    init(&repo_dir);

    let base = commit(
        &repo_dir,
        &[("src/utf8.txt", Some("café line 1\n"))],
        "base utf8",
    );
    let head_text = "café line 1\n".to_string() + &"é".repeat(500) + "\n";
    let _head = commit(
        &repo_dir,
        &[("src/utf8.txt", Some(&head_text))],
        "head utf8",
    );
    std::os::unix::fs::symlink("src/utf8.txt", repo_dir.join("src/link.txt")).unwrap();
    let head = commit(&repo_dir, &[], "add symlink");

    let pinned = repo(&repo_dir, &base, &head);
    let history = pinned.history();
    assert_eq!(history.merge_base().unwrap(), base);

    let numstat = history.diff_numstat(4096).unwrap();
    assert!(!numstat.truncated);
    assert!(numstat.text.contains("src/utf8.txt"), "{}", numstat.text);

    // Small cap cuts mid-multibyte character cleanly without invalid UTF-8 or replacement chars.
    let cut_diff = history.diff(Some(&path("src/utf8.txt")), 3, 180).unwrap();
    assert!(cut_diff.truncated);
    assert!(cut_diff.text.len() <= 180);
    assert!(!cut_diff.text.contains('\u{FFFD}'), "{}", cut_diff.text);

    let log = history.log(Some(&path("src/utf8.txt")), 10, 4096).unwrap();
    assert!(!log.truncated);
    assert!(log.text.contains("head utf8"), "{}", log.text);
    assert!(log.text.contains("base utf8"), "{}", log.text);

    let blame = history
        .blame(&path("src/utf8.txt"), Some((1, 1)), 4096)
        .unwrap();
    assert!(!blame.truncated);
    assert!(blame.text.contains("\tcafé line 1"), "{}", blame.text);

    assert!(matches!(
        history.blame(&path("src/link.txt"), None, 4096),
        Err(RepoReadError::NotAFile(what)) if what.contains("symbolic link")
    ));
}
