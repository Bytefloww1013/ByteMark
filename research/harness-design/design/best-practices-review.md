# Best-practices review: setting up a plugin-based Rust review harness

This file reviews how to set up the project, not what the harness does. Each item gives the practice, why it matters for this project, and the check that proves it. Versions, dates and licences for the tools named here are in `notes/facts.md`, checked on 2026-12-10. Where that file corrects or does not confirm a tool, the item says so.

Date: 2026-12-10. Architecture: `architecture-review.md` and `adr-0001-plugin-kernel-shape.md`.

## 1. Workspace layout

- **Use one Cargo workspace with the crate split from ADR-0001.** `plugin-api` (traits, manifest types, `Finding`), `review-kernel` (loop, host, config, safety services), `plugins/<name>` (one crate per plugin), and one binary crate that wires the registry. Why: the dependency direction in ADR-0001 is only checkable when crates, not modules, carry the boundary. Check: FF-0001-2.
- **Put shared versions in `[workspace.dependencies]` and shared lints in `[workspace.lints]`.** Why: twenty plugin crates with their own versions of `serde` or `tokio` drift. Check: `cargo tree -d` shows no duplicate of a workspace dependency.
- **Pin the toolchain in `rust-toolchain.toml` and set `rust-version` (MSRV) in the workspace.** Why: `gix` needs 1.95 and the `grep-*` crates 1.96 (report §8.1), and they raise it often. Check: a CI job builds with the MSRV toolchain.
- **Keep `#![forbid(unsafe_code)]` in every crate that is not a binding.** revera does this. Check: the `unsafe_code = "forbid"` workspace lint.

## 2. Dependencies and supply chain

- **Run `cargo-deny` in CI for licences, advisories, bans and sources.** Why: ByteMark is MIT, so every dependency must be MIT-compatible (report §8). An advisory in an HTTP or TLS crate reaches every review. revera ships a `deny.toml`; see `notes/facts.md` E. Check: `cargo deny check` in CI.
- **Allow only crates.io and named git sources.** Why: copied code from pa-ai or the oh-my-pi crates must not arrive as a floating git dependency. Check: `[sources]` in `deny.toml`.
- **Record copied code in a ledger.** For each file taken from pa-ai, cupel, nachalnik, open-max or oh-my-pi, record the upstream repo, commit, licence and the reason for each local change, like open-interpreter's `FORK_DELTA.md`. Why: upstream fixes are then easy to find and apply. Check: a CI script fails if a file under `vendor/` or with a provenance header is missing from the ledger.
- **Embed the dependency list in the binary with `cargo-auditable`.** Why: a user can audit the shipped binary for advisories later. Check: `cargo audit bin <binary>` in the release job.
- **Consider `cargo-vet` once outside contributors arrive.** Not needed for a single maintainer.

## 3. Code rules

- **Libraries return typed errors; the binary adds context.** Use `thiserror` in `plugin-api`, `review-kernel` and plugins, and `anyhow` only in the binary. Why: the kernel must tell a provider error (try the next model) from a config error (stop) from a tool error (pass to the model, T7). Check: no `anyhow` in library crates' dependencies (FF-0001-2 script).
- **Make illegal states unrepresentable in the config and manifest types.** Effects, wire formats, severities and plugin kinds are enums, not strings. Use `#[serde(deny_unknown_fields)]`. Why: connascence rows 3 and 5 in ADR-0001. Check: FF-0001-8.
- **Put all bounds in one table of named constants per crate.** open-max does this. Why: a test can assert each bound, and a reviewer sees them in one place. Check: a unit test per bound.
- **Use `tracing` for logs, with JSON output in CI.** Why: the event bus and logs share one structured format, and O4 and O5 need token and error logs. Check: a test that a run with `--log-format json` emits valid JSON lines.

## 4. Configuration

- **Pick a maintained YAML crate, and hide it behind the config loader.** `notes/facts.md` A1 and A2 found:
	- `serde_yaml` is archived.
	- `serde_yml` has advisory RUSTSEC-2025-0068 (unsound) and an archived repo. Do not use it.
	- `serde_yaml_ng` and `serde_norway` had no release in 12 months.
	- `serde-saphyr` (3.0.0, 2026-12-06, MIT OR Apache-2.0, 33 releases in 12 months) and `yaml_serde` (the YAML organization's fork, 0.10.7, 2026-08-18) are maintained.
	- `figment` had no crates.io release since 2024-05-17, and its YAML feature still uses `serde_yaml`. Write the small layering code instead.

	The YAML crate is a volatile choice, so only the config loader names it (ADR-0001, information hiding). A later switch is then one module.
- **Generate a JSON Schema from the config types and publish it.** Use `schemars`. Why: users get editor checks on `review.yaml`, and the schema cannot drift from the code. Check: FF-0001-8.
- **Print the merged config at the start of each run, with secrets removed.** Why: a user can see which layer set each value. Check: a snapshot test of the printed config.
- **Version the config.** A `version: 1` key, and a clear error for an unknown version.

## 5. Testing

- **Keep the loop free of I/O and drive it with a fake provider.** pa-ai's `faux/` and mistral-vibe's step protocol show the shape. Why: a whole review runs in a unit test, with no network and no key. Check: the test suite passes with networking off.
- **Record provider streams and replay them.** nachalnik's conformance suite does this over a real socket. An HTTP mock server crate can serve the recordings. `wiremock` works but had no release in the 12 months to 2026-12-10 (`notes/facts.md` D13), so a small replay server written for the conformance suite may be the better long-term choice. Why: a wire-format change breaks a test, not a user's review. Check: one recorded stream per wire format per provider family.
- **Snapshot tool outputs and prompts with `insta`.** Why: a change to a bound, a truncation message or a prompt shows as a reviewed diff. Check: `cargo insta test` in CI with no pending snapshots.
- **Property-test the parsers.** Use `proptest` for the diff parser, the finding parser (tolerant parse, Codex-style) and the config loader. Why: these read untrusted input. Check: proptest suites in CI.
- **Use security fixtures for the safety rules.** FF-0001-4 to FF-0001-6. Why: these are the guarantees that make the harness safe on untrusted PRs.
- **Run tests with `cargo-nextest`.** Why: faster runs and per-test timeouts for the process-plugin tests. Optional.
- **Run the replay set on a schedule, not on every PR.** 14 PRs, about 3 runs each, against ByteMark on OpenCode. Why: it costs tokens and time. It is the test that decides R1. Check: a scheduled workflow that writes recall per run to an artifact.

## 6. Release

- **Build static musl binaries for Linux x86-64 and arm64.** Why: a composite action that downloads a binary needs no Docker, Python or Node at review time (report §9.3). Check: the release job runs the binary on a clean runner.
- **Use `cargo-dist` or `taiki-e/upload-rust-binary-action` to build release assets.** Both are active (report §9.3). Pick one and keep it. The tool's crate is still `cargo-dist` (0.34.0); the crates.io crate named `dist` is an unrelated 2016 placeholder (`notes/facts.md` summary item 6).
- **Sign build provenance with `actions/attest-build-provenance`, and turn on immutable releases.** An immutable release locks its assets and tag after publication (`notes/facts.md` C11). The action checks the downloaded binary against a checksum pinned in `action.yml` at the action's commit, not against a checksum file from the same release. revera fetches its `.sha256` from the same release as the binary (`notes/facts.md` E), so a replaced release would replace both. Why: the action runs with the user's `GITHUB_TOKEN` and model keys in reach. Check: a test workflow that tampers with the binary and expects failure.
- **Automate versions and the changelog with `release-plz`, and check API breaks with `cargo-semver-checks`.** Why: `plugin-api` is a public API once outside plugins exist (ADR-0001, reversibility). Check: `cargo semver-checks` on `plugin-api` in CI.
- **Tag scheme.** Git tags are repo-wide. If the harness and the action share a repo, use prefixed tags for the crates and plain tags for the action. `release-plz` already names tags `{{ package }}-v{{ version }}` in a workspace with more than one public package. `github/codeql-action` runs two streams in one repo this way (`v4.x.y` and `codeql-bundle-v2.x`). No GitHub doc covers two streams (`notes/facts.md` C11).

## 7. GitHub Actions hygiene

- **Pin every third-party action to a full commit SHA.** Why: a moved tag can run new code with the review's secrets. Check: `zizmor` in CI.
- **Set least-privilege `permissions` per job.** The review job needs `contents: read` and `pull-requests: write`, and nothing else unless a sink needs it. Check: `zizmor`.
- **Use `persist-credentials: false` on `actions/checkout`.** The default is `true`. Since v6 the token sits in a file under `$RUNNER_TEMP`, not in `.git/config`, but it is still on disk for any later step (`notes/facts.md` C12).
- **Keep `pull_request`, not `pull_request_target`, for untrusted code.** ByteMark already does this (report §9.4).

## 8. Documentation and decisions

- **Keep ADRs in `docs/adr/` from the first commit.** ADR-0001 moves there when the repo exists. Why: each One-way door gets a record that the next agent reads before it "cleans up" a deliberate choice.
- **Write a threat model page.** Assets (model keys, GitHub token, the review verdict), attackers (PR author, compromised dependency, repo plugin author), and which safety rule stops each attack. Why: R1 and R2 in the architecture review rest on it.
- **Write one page per extension point,** with a minimal plugin example that CI compiles. Why: A2 says a feature is one plugin; the docs must show how small a plugin is. Check: the example crate builds in CI.
- **Add `SECURITY.md` and a `GLOSSARY.md`** with terms such as kernel, plugin, extension point, profile, sink and safety rule.

## 9. Findings in priority order

| # | Item | Severity | Why |
|---|---|---|---|
| 1 | Security fixtures and `zizmor` before the first public release | High | The harness runs on untrusted PRs with secrets in reach |
| 2 | Crate split and dependency-direction check from the first commit | High | The plugin policy is unenforceable inside one crate |
| 3 | Fake provider and recorded streams before the second wire format | High | Provider upkeep was the study's largest cost (report §9.2) |
| 4 | Signed provenance and checksum check in the action | Medium | The action downloads a binary at run time |
| 5 | Copied-code ledger | Medium | pa-ai, cupel and nachalnik have one main maintainer each |
| 6 | JSON Schema for the config | Medium | User configs are the most-used public format |
| 7 | `cargo-semver-checks` on `plugin-api` | Low until outside plugins exist | |
