//! Sandbox setup against the real process environment, with no `with_host_env` snapshot.
//!
//! This file is its own test binary, so it can change the process environment without racing the
//! other sandbox tests. Unix allows environment values that are not UTF-8: setup must neither
//! panic on one nor stop protecting a path whose name is not UTF-8.

#![cfg(unix)]

#[path = "support/fake_bwrap.rs"]
mod fake_bwrap;
#[path = "support/git_fixture.rs"]
mod git_fixture;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use fake_bwrap::write_fake_bwrap;
use git_fixture::{commit, init};
use plugin_api::{SandboxExec, ShellRequest};
use review_kernel::{Sandbox, SandboxConfig, SetupFailureKind};

const NO_CREDENTIALS: [&str; 0] = [];

#[test]
fn setup_reads_non_utf8_environment_without_panic_and_protects_non_utf8_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    init(&repo);
    commit(&repo, &[("a.txt", Some("hi\n"))], "init");
    let fake_bwrap = root.join("fake-bwrap");
    write_fake_bwrap(&fake_bwrap, None);
    let staging = root.join("staging");
    fs::create_dir_all(&staging).unwrap();
    let config = || {
        SandboxConfig::new(&repo, NO_CREDENTIALS)
            .with_bwrap_path(&fake_bwrap)
            .with_staging_parent(&staging)
    };

    // An unrelated variable whose value is not UTF-8 must not stop setup.
    // SAFETY: this test binary holds one test, so no other thread reads the environment.
    unsafe {
        std::env::set_var("BYTEMARK_TEST_NOT_UTF8", OsStr::from_bytes(b"caf\xe9"));
        std::env::set_var("LANG", OsStr::from_bytes(b"C.\xff"));
    }
    let sandbox = Sandbox::setup(config()).expect("setup must succeed with a non-UTF-8 variable");
    let res = sandbox
        .exec(&ShellRequest::new("printf '%s' \"${LANG-unset}\""))
        .unwrap();
    assert_eq!(
        res.output, "unset",
        "a passthrough value that is not UTF-8 is left out of the sandbox"
    );
    drop(sandbox);

    // A protected path whose name is not UTF-8 stays protected: here `RUNNER_TEMP` points inside
    // the checkout, so setup must refuse the checkout.
    let runner_temp = PathBuf::from(OsStr::from_bytes(
        &[repo.as_os_str().as_bytes(), b"/runner-\xfe"].concat(),
    ));
    fs::create_dir_all(&runner_temp).unwrap();
    // SAFETY: as above.
    unsafe {
        std::env::set_var("RUNNER_TEMP", runner_temp.as_os_str());
    }
    let err = Sandbox::setup(config()).expect_err("a non-UTF-8 RUNNER_TEMP inside the checkout");
    assert_eq!(err.kind, SetupFailureKind::ProtectedPath, "{err}");
}
