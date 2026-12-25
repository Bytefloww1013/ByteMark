---
description: How ByteMark checks a change locally with scripts/verify.sh and in CI, plus ensure-rg and the repository contract rules in scripts/verify/check_repo.py.
---

# Verification

`scripts/verify.sh` is the one local entry point for checking a ByteMark change. The CI `verify` job in `.github/workflows/ci.yml` runs it with `--python-only` on Python 3.10 and 3.12. This page lists what each mode runs, the tools the tests need, how to run one test, and where each fitness function runs.

## Run `scripts/verify.sh`

The script changes to the repository root before its first step, so it runs from any directory.

```bash
bash scripts/verify.sh
bash scripts/verify.sh --python-only
bash scripts/verify.sh --fast
bash scripts/verify.sh --help
```

Every mode runs these steps:

- Each Python script in `scripts/verify/`, which holds only `check_repo.py`. [Repository contract rules](#repository-contract-rules) describes it.
- `python3 -m compileall` over the Python folders.
- The layout check, `.github/scripts/check_layout.py`.
- The crate-graph check, `harness/scripts/check_crate_graph.py --locked`. It reads `cargo metadata`, so `--python-only` also needs `cargo` on `PATH`.

The flags choose the rest:

| Mode | Python unit tests | `cargo fmt` and `cargo clippy` | Both `cargo test` runs |
| --- | --- | --- | --- |
| No flag | Yes | Yes | Yes |
| `--python-only` | Yes | No | No |
| `--fast` | No | Yes | No |
| Both flags | No | No | No |

With no flag, the script runs the same four cargo commands as the lint and test steps of the CI `harness` job. That job runs them on every push to `main`. On a pull request, `.github/scripts/harness_select.py` can skip them when the diff names no shared path, such as `harness/`, `agents/`, `skills/` or `workflows/`. Its docstring lists every condition for a skip. Use the full mode when your change touches a shared path. `--python-only` covers every other change.

The script stops at the first step that fails. When every step passes, it prints `verify: all steps passed`. `bash scripts/verify.sh --help` gives the exact steps of each mode and the steps of `.github/workflows/ci.yml` that the script leaves out.

## Install the test dependencies

The CI `verify` job installs PyYAML and jsonschema before it runs the tests:

```bash
python -m pip install --quiet pyyaml jsonschema
```

Some test modules import these packages when they load and fail without them. Others skip their YAML tests. If your system Python refuses `pip install` (PEP 668), install the packages in a virtual environment outside the checkout. Inside the checkout, a folder that git does not ignore fails the structure rule of `check_repo.py`.

```bash
python3 -m venv "$HOME/.venvs/bytemark"
"$HOME/.venvs/bytemark/bin/python" -m pip install pyyaml jsonschema
. "$HOME/.venvs/bytemark/bin/activate"
bash scripts/verify.sh --python-only
```

The tests also call these tools:

- `strace`: on Linux, four tests in `TestFF0002_5HarnessRun` (`tests/test_harness_engine.py`) run the ByteMark Action steps under `strace`. They fail when `strace` is not on `PATH`.
- `bwrap`: the shell sandbox tests skip when bubblewrap cannot start, unless `BYTEMARK_REQUIRE_SANDBOX=1` is set.
- `rg`: the harness cargo tests for the `grep` tool look it up on `PATH`. See [`ensure-rg`](#ensure-rg).

## Run one test

To run one Python test module or one test, give `unittest` its dotted name from the repository root:

```bash
python3 -m unittest tests.test_result_schema -v
python3 -m unittest tests.test_result_schema.TestResultSchema.test_schema_rejects_a_missing_merge_risk -v
```

To run one Rust test, name its package, its test target and its full name with `--exact`:

```bash
cargo test --manifest-path harness/Cargo.toml -p review-kernel --locked --test review_schema -- --exact ff_0003_8_the_committed_schema_matches_the_config_types
```

A test inside the `bytemark-review` binary takes `--bin bytemark-review` in place of `--test <target>`, and its name starts with the module path. Some tests also need `--features test-provider`. Each named step of the CI `harness` job shows the flags for its fitness-function test.

## Turn on the opt-in suites

These environment variables add tests that a plain run skips:

- `BYTEMARK_HARNESS_CARGO_TESTS=1` adds the crate-edge suite and the real-binary suite. Both call cargo, and the real-binary suite builds `bytemark-review` in `CARGO_TARGET_DIR`, or in `harness/target` when that variable is unset. To run only these suites:

  ```bash
  BYTEMARK_HARNESS_CARGO_TESTS=1 python3 -m unittest tests.test_harness_crate_graph tests.test_harness_engine.TestRealBinaryCompatibility -v
  ```

- `BYTEMARK_PINNED_HARNESS_TESTS=1` adds the pinned-release suite. It downloads the harness release that `bytemark/harness-pin.json` names, checks its SHA-256 digest, and runs it with settings that stop it at start. The suite needs a network connection but no API key, and a failed download fails it. The CI `verify` job sets this variable, so every pull request runs the suite, a pin-bump pull request included. To run only this suite:

  ```bash
  BYTEMARK_PINNED_HARNESS_TESTS=1 python3 -m unittest tests.test_harness_engine.TestPinnedReleaseStartFailures -v
  ```

- `BYTEMARK_REQUIRE_SANDBOX=1` makes the sandbox tests fail, not skip, when `bwrap` cannot start. It applies to `tests.test_shell_sandbox` and to the harness tests for FF-0003-10 and FF-0003-11.
- `BYTEMARK_OPENCODE_BIN` names an OpenCode binary. The live tests in `tests.test_hardening` and `tests.test_shell_sandbox` run only when it is set. The CI `live-opencode` job sets it after it installs OpenCode at the default pin from `action.yml`.

## Where each fitness function runs

Some fitness functions also run in `scripts/verify.sh`. The others run only in CI. `bash scripts/verify.sh --help` lists the steps of `.github/workflows/ci.yml` that the script does not run.

[ADR-0002](adr/0002-harness-repo-layout.md#fitness-functions), [ADR-0003](adr/0003-plugin-kernel-shape.md#fitness-functions) and [ADR-0004](adr/0004-run-event-schema.md#fitness-functions) define the fitness functions. The [harness v1 spec](harness-v1-spec.md#fitness-functions-in-ci) sets when each one starts. The table lists where each fitness function runs:

| Fitness function | Where it runs and what it checks |
| --- | --- |
| FF-0002-1, FF-0002-2 | `python3 .github/scripts/check_layout.py`, in every `scripts/verify.sh` mode. The root `action.yml` is the only tracked `action.yml` or `action.yaml`, and every tracked `.rs`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain` and `rust-toolchain.toml` file is under `harness/`. |
| FF-0002-3 | The CI `verify` job fetches the tags from `origin` and pipes `git tag --list` into `python harness/scripts/check_release_tag.py --mode all-tags`. Tags take three shapes: `harness-vX.Y.Z`, `vX.Y.Z`, and the moving `vX` with X of 1 or more. `.github/workflows/harness-release.yml` also checks the new harness tag with `check_release_tag.py --mode harness`. It stops when that tag already exists, unless `pin_bump_only` is on, which needs an existing tag with a published release. |
| FF-0002-4 | `.github/workflows/harness-release.yml` publishes each harness release with `--latest=false`, then checks the release list with `check_release_tag.py --check-not-latest`. |
| FF-0002-5 | `TestFF0002_5HarnessRun` in `tests/test_harness_engine.py`, part of the Python unit tests. A review runs only the pinned harness release after its SHA-256 check, and never builds `harness/`. |
| FF-0002-6 | The CI `harness` job. `.github/scripts/harness_select.py` decides whether its later steps run, and the step "Load every bundled review profile, reviewer and skill (FF-0002-6)" runs one named cargo test. |
| FF-0003-1, FF-0003-5 to FF-0003-8, FF-0003-10 to FF-0003-12 | One named step each in the CI `harness` job, with one or more `cargo test` runs. A step fails unless the output of each run holds `test result: ok. 1 passed`, so a renamed test cannot pass by running nothing. The FF-0003-10 and FF-0003-11 steps set `BYTEMARK_REQUIRE_SANDBOX=1`. |
| FF-0003-2, FF-0003-3 | `harness/scripts/check_crate_graph.py`, in every `scripts/verify.sh` mode with `--locked` and in the CI `harness` job without it. An in-repo crate is any crate in `cargo metadata` without a registry or git source, workspace member or not. A plugin crate has its `Cargo.toml` in a folder at any depth under `harness/crates/plugins/`, and a shared leaf crate in one under `harness/crates/shared/`. FF-0003-2 rejects these dependencies, direct or through other crates: a plugin crate on an in-repo crate other than `plugin-api` and shared leaf crates, a shared leaf crate on an in-repo crate that is not a shared leaf crate, `review-kernel` on a plugin crate, `review-kernel` or `review-core` on a shared leaf crate, and any of these four kinds of crate on a crate with a git source. It also rejects a shared leaf crate that no plugin crate uses. FF-0003-3 rejects `reqwest`, `ureq`, `hyper`, `tokio`, `gix`, `git2` and `octocrab` anywhere in the dependency tree of `review-core` or of a shared leaf crate. The `cargo clippy` step runs the other half of FF-0003-3: `harness/crates/shared/clippy.toml` rejects the functions, types and traits of `std::fs`, `std::net` and `std::process` in `review-core` and in shared leaf crates, tests and build scripts included. [ADR-0003](adr/0003-plugin-kernel-shape.md#what-a-reviewer-still-checks) lists the I/O that clippy does not report. The `harness` job also runs `tests.test_harness_crate_graph` with `BYTEMARK_HARNESS_CARGO_TESTS=1`, which plants forbidden crate edges and I/O calls. Two separate `cargo tree` steps in that job fail when a default `bytemark-review` build links `plugin-fake-provider` or turns on the `test-support` feature of `review-kernel`. |
| FF-0003-4 | No check yet. The harness v1 spec defers it. |
| FF-0003-9 | `.github/workflows/harness-ff-0003-9.yml` runs `harness/scripts/check_kernel_review_label.py`. A PR that adds a plugin crate and changes `harness/crates/review-kernel/` needs the `kernel-reviewed` label. The label covers the kernel files at the head when it was added. If a later push changes them, review the kernel again, then remove the label and add it again. Merging a kernel change from `main`, reopening the PR or changing its base branch also needs the label again. The ruleset for `main` requires this check, so the workflow has no branch or path filter. |
| ADR-0004, each fitness function | No named step. The tests run in the cargo tests of the CI `harness` job (`harness/crates/bytemark-review/tests/telemetry.rs` and the `telemetry-log` unit tests) and in the Python unit tests (`tests/test_run_trace.py`, and `tests/test_log_redaction.py` for uploaded logs). `scripts/verify.sh` with no flag runs both. `SHARED_FILES` in `.github/scripts/harness_select.py` lists `bytemark/run_trace.py`, `bytemark/token_shapes.py`, `bytemark/run_opencode.py` and `tests/fixtures/run_trace/redaction-cases.json`, so a change to one of them also runs the `harness` job. |

## `ensure-rg`

The harness `grep` tool runs the `rg` (ripgrep) binary through the kernel's hardened search runner. The kernel takes `rg` only from an absolute `PATH` directory outside the repository. When it finds none, the `grep` tool returns a structured error and the review continues.

`python3 scripts/bytemark.py ensure-rg` makes `rg` visible to the shell sandbox. The ByteMark Action runs it under `engine: harness`, and the CI `harness` job runs it before its cargo steps. When `rg` is missing, or is outside the directories that the shell sandbox mounts, the command installs the `ripgrep` package with `apt-get`. It installs only when it runs as root, or on a GitHub-hosted runner with passwordless `sudo`. The [harness v1 spec](harness-v1-spec.md#the-grep-tool-invokes-a-kernel-owned-rg-runner) gives the mounted directories and the install time limit.

The command ends in one of three ways:

- When the shell sandbox can see `rg`, the command prints the `rg` path and version, and exits 0.
- When the sandbox cannot see `rg`, but `PATH` holds an executable `rg` in an absolute directory outside the checkout (`GITHUB_WORKSPACE`), the command warns that the sandboxed shell cannot see `rg`, and exits 0. The `grep` tool still uses that `rg`.
- When `PATH` holds no such `rg`, the command prints an error and exits 1.

## Repository contract rules

`scripts/verify/check_repo.py` enforces the repository contract. To run it alone:

```bash
python3 scripts/verify/check_repo.py
```

It prints one line per error, then `check_repo (minimal): <N> error(s)`. It exits 0 when there are no errors and 1 otherwise. It reads the files that git tracks, plus the untracked files that git does not ignore. `project_structure.json` sets the profile to `minimal`, which turns off the rule that `AGENTS.md` links `docs/README.md`. Two more rules run only when their file exists: the script rows in `docs/references/scripts.md` and the skills registry in `.agents/registry.json`. Neither file exists in this repository.

| Rule | Function | What fails it |
| --- | --- | --- |
| Structure | `check_structure` | A top-level entry missing from `allowed_top_level` in `project_structure.json`. Also a missing `required` path, a missing declared directory, or a file that matches `forbidden_globs`. |
| JSON | `check_json` | A `.json` file that does not parse. The three truncated provider fixtures listed in `MALFORMED_JSON_FIXTURES` are exempt. Also a `project_structure.json` that breaks `schemas/project_structure.schema.json`. |
| Agent files | `check_agent_files` | No `AGENTS.md`, a `CLAUDE.md` that holds anything but `@AGENTS.md`, or an `AGENTS.md` longer than 60 lines. |
| Links | `check_links` | A relative Markdown link, outside code, that leaves the repository or names a missing file or heading anchor. |
| Doc headers | `check_doc_headers` | A `.md` file under `docs/` with no front matter, or with front matter that has no `description:` line. |
| Duplicates | `check_duplicates` | The same paragraph or list item in two Markdown files, when it is 60 characters or longer after the check lowercases it and drops punctuation. Fenced code, headings and table rows do not count. Files in an `adr/` folder and files named `CHANGELOG.md` are exempt. |
| Workflows | `check_workflows` | A file in `.github/workflows/` with no top-level `permissions:`. Also a `uses:` value not pinned to a 40-character commit SHA (`./` and `docker://` values are exempt), or a `scripts/` or `.github/` path that the workflow names but the repository does not have. |
| `.gitignore` | `check_gitignore` | A `.gitignore` that lacks any of the lines `.env`, `.env.*`, `!.env.example` and `*.local.json`. |
| Script help | `check_scripts` | An executable `.sh`, `.py`, `.ts`, `.mjs`, `.js` or `.go` file under `scripts/`, or an executable file under `.githooks/`, whose `--help` does not exit 0 within 10 seconds. Files in a `fixtures` folder and names that start with `.` are exempt. |
