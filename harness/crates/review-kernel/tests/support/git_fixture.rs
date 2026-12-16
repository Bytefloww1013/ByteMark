//! Disposable git repositories for the git service tests, FF-0003-5 and FF-0003-6. The kernel's
//! tests and the binary's tests both include this file.
//!
//! Plain git builds each repository with an isolated config and no inherited `GIT_*` variable,
//! so the developer's or the runner's git config cannot change the fixture.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Plain git in `dir`, with an isolated config, a fixed author and no inherited `GIT_*`
/// variable. Nothing hardens it: the positive control of FF-0003-6 uses it.
pub fn plain_git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(&name);
        }
    }
    command
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    command
}

/// Runs plain git in `dir` and returns its trimmed output. A failure fails the test.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = plain_git(dir).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end()
        .to_string()
}

/// A new repository at `dir`, on the branch `main`.
pub fn init(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
}

/// Writes an executable script through a child process, so no writable descriptor exists
/// in the test process when another test thread forks.
pub fn write_executable(path: &Path, text: &str) {
    use std::io::Write;
    use std::process::Stdio;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(
        child.wait().unwrap().success(),
        "failed to write {}",
        path.display()
    );
}

/// Writes each `(path, text)`, removes each path whose text is `None`, commits everything and
/// returns the commit id.
pub fn commit(dir: &Path, files: &[(&str, Option<&str>)], message: &str) -> String {
    for (path, text) in files {
        let path = dir.join(path);
        match text {
            Some(text) => {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, text).unwrap();
            }
            None => {
                let _ = fs::remove_file(&path);
            }
        }
    }
    git(dir, &["add", "-A", "."]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

/// The repo config at the base commit.
pub const BASE_CONFIG: &str = "version: 1\nmodels: {retry: {resends-per-request: 1}}\n";
/// The repo config at the PR head: one changed key and one added key.
pub const HEAD_CONFIG: &str =
    "version: 1\nmodels: {retry: {resends-per-request: 0}}\nplugins: {tools: {disable: [shell]}}\n";
/// A PR head config that names a process plugin.
pub const INVALID_CONFIG: &str = "version: 1\nplugins: {load: [{process: data-only}]}\n";
/// The repo files besides the config that the PR head edits.
pub const OTHER_FILES: [&str; 3] = ["profile.md", "plugin.yml", "prompt.md"];

/// The FF-0003-5 and FF-0003-6 repository. `main` holds the base commit. The branch `topic`
/// holds the PR head, which edits the config, a profile, a plugin file and a prompt, and then a
/// commit whose config names a process plugin. The work tree's config differs from every
/// commit. The path of the repository has a space in it.
pub struct Fixture {
    pub root: PathBuf,
    pub repo: PathBuf,
    /// Each hook, filter or `core.fsmonitor` run appends a line here.
    pub marker: PathBuf,
    pub base: String,
    pub head: String,
    /// A commit with the same tree and parent as `head`, carrying a synthetic `gpgsig` header so
    /// `log.showSignature=true` runs `gpg.program` unless `--no-show-signature` is passed.
    pub signed: String,
    pub invalid: String,
}

impl Fixture {
    pub fn new(root: &Path) -> Fixture {
        let root = fs::canonicalize(root).unwrap();
        let repo = root.join("test repo");
        init(&repo);
        let files = |name: &'static str, config: &'static str| {
            let mut files = vec![("review.yaml", Some(config))];
            for path in OTHER_FILES {
                files.push((path, Some(name)));
            }
            files
        };
        fs::write(repo.join(".gitattributes"), "*.yaml filter=record\n").unwrap();
        let base = commit(&repo, &files("base\n", BASE_CONFIG), "base");
        git(&repo, &["switch", "-qc", "topic"]);
        let head = commit(&repo, &files("head\n", HEAD_CONFIG), "head");
        let signed = make_signed_commit(&repo, &head);
        let invalid = commit(&repo, &files("invalid\n", INVALID_CONFIG), "invalid");
        fs::write(repo.join("review.yaml"), "version: 100\n").unwrap();
        Fixture {
            marker: root.join("git-activity"),
            root,
            repo,
            base,
            head,
            signed,
            invalid,
        }
    }

    /// Sets hooks for many events, a filter and textconv driver for `*.yaml` (in
    /// `.git/info/attributes`), `core.fsmonitor`, `diff.external`, and `log.showSignature=true`
    /// with `gpg.program`. Each appends a line to [`Fixture::marker`] when it runs.
    /// Set after the commits, so building the repository runs none of them.
    pub fn arm(&self) {
        let record = self.root.join("record");
        write_executable(
            &record,
            &format!(
                "#!/bin/sh\necho \"$0 $1\" >> {}\nif [ \"$1\" = input ]; then cat; fi\n",
                quote(&self.marker)
            ),
        );
        let ext_diff = self.root.join("ext-diff");
        write_executable(
            &ext_diff,
            &format!(
                "#!/bin/sh\necho \"ext-diff $1\" >> {}\n",
                quote(&self.marker)
            ),
        );
        let textconv = self.root.join("textconv");
        write_executable(
            &textconv,
            &format!(
                "#!/bin/sh\necho \"textconv $1\" >> {}\ncat \"$1\"\n",
                quote(&self.marker)
            ),
        );
        let gpg = self.root.join("gpg");
        write_executable(
            &gpg,
            &format!(
                "#!/bin/sh\necho \"gpg $1\" >> {}\nexit 0\n",
                quote(&self.marker)
            ),
        );
        #[cfg(unix)]
        {
            let hooks = self.root.join("hooks");
            fs::create_dir_all(&hooks).unwrap();
            for hook in [
                "post-checkout",
                "post-merge",
                "post-index-change",
                "pre-commit",
                "reference-transaction",
                "pre-auto-gc",
            ] {
                std::os::unix::fs::symlink(&record, hooks.join(hook)).unwrap();
            }
            let hooks = hooks.to_str().unwrap();
            git(&self.repo, &["config", "core.hooksPath", hooks]);
        }
        // The repository's own attributes file applies wherever git runs, unlike the work
        // tree's `.gitattributes`.
        let info = self.repo.join(".git/info");
        fs::create_dir_all(&info).unwrap();
        fs::write(
            info.join("attributes"),
            "*.yaml filter=record diff=record\n",
        )
        .unwrap();
        let filter = format!("{} input", quote(&record));
        for op in ["clean", "smudge"] {
            git(
                &self.repo,
                &["config", &format!("filter.record.{op}"), &filter],
            );
        }
        git(&self.repo, &["config", "filter.record.required", "true"]);
        git(
            &self.repo,
            &["config", "core.fsmonitor", record.to_str().unwrap()],
        );
        git(
            &self.repo,
            &["config", "diff.external", ext_diff.to_str().unwrap()],
        );
        git(
            &self.repo,
            &["config", "diff.record.textconv", textconv.to_str().unwrap()],
        );
        git(&self.repo, &["config", "log.showSignature", "true"]);
        git(
            &self.repo,
            &["config", "gpg.program", gpg.to_str().unwrap()],
        );
        assert!(!self.marker.exists(), "arming the fixture ran a trap");
    }

    /// The lines that the traps wrote, or none.
    pub fn activity(&self) -> String {
        fs::read_to_string(&self.marker).unwrap_or_default()
    }
}

/// Quotes `path` for `sh`.
fn quote(path: &Path) -> String {
    let text = path.to_str().unwrap();
    assert!(!text.contains('\''), "a fixture path holds a quote: {text}");
    format!("'{text}'")
}

/// Creates a commit object identical to `rev` plus a synthetic `gpgsig` header, without invoking
/// external `gpg`.
fn make_signed_commit(dir: &Path, rev: &str) -> String {
    use std::io::Write;
    use std::process::Stdio;

    let raw = plain_git(dir)
        .args(["cat-file", "commit", rev])
        .output()
        .unwrap();
    assert!(raw.status.success());
    let text = String::from_utf8(raw.stdout).unwrap();
    let (header, msg) = text.split_once("\n\n").unwrap();
    let signed = format!(
        "{header}\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n fake\n -----END PGP SIGNATURE-----\n\n{msg}"
    );
    let mut child = plain_git(dir)
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(signed.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "hash-object: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end()
        .to_string()
}
