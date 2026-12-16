# ByteMark

ByteMark contains two products in one repository (see `docs/adr/0002-harness-repo-layout.md`): the **ByteMark Action** (Python, at the repository root) and the **harness** (Rust Cargo workspace under `harness/`).

## Repository layout

- `action.yml` — The only action metadata file in the repo (composite GitHub Action).
- `bytemark/` — Python package for PR routing, **scans**, **review engine** execution, result normalization, sandbox provisioning, and review posting. `bytemark/harness-pin.json` pins the released harness binary version and per-target SHA-256 digests.
- `scripts/bytemark.py` — CLI entry point invoked by `action.yml`.
- `agents/`, `skills/`, `workflows/`, `schemas/` — Shared assets: bundled **reviewers** (`agents/*.md`), **skills** (`skills/<name>/SKILL.md`), bundled **scans** run by the ByteMark Action (`skills/<name>/scans/*.py`), **review profiles** (`workflows/*.json`), and `schemas/review-result.schema.json`. The harness also tests loading bundled profiles, reviewers, and skills.
- `opencode-plugins/` — OpenCode runtime plugins for environment scrubbing and shell sandboxing.
- `harness/` — Cargo workspace (Rust 1.89+, edition 2024) containing `crates/plugin-api`, `crates/review-core` (I/O-free loop), `crates/review-kernel` (safety rules, host, config loader), `crates/plugins/*`, `crates/bytemark-review` (composition root binary), `schemas/review.schema.json`, and `scripts/`.
- `tests/` — Python `unittest` suite for routing, scans, hardening, layout, harness pin, crate graph, and binary compatibility.

## Build and test

Run the Python checks from the repository root (CI installs `PyYAML` and `jsonschema` first):

```bash
python3 -m compileall -q bytemark scripts skills tests .github/scripts harness/scripts
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests -t .
```

The harness `grep` tool invokes the `rg` (ripgrep) binary through the kernel's hardened search runner, so `rg` must be on `PATH` outside the repository. Under `engine: harness`, the Action's `ensure-rg` step installs `ripgrep` with apt-get on GitHub-hosted runners with passwordless sudo, or as root in container jobs, when `rg` is missing or sits outside the directories the shell sandbox mounts. When `rg` is on `PATH` outside those mounts and no install runs, the step warns that the sandboxed shell cannot see `rg` and exits 0. It exits 1 only when `PATH` holds no usable `rg`. When the harness binary runs directly without `rg`, the `grep` tool returns a structured error and the review continues.

Run the Rust harness checks when changing `harness/` or any shared path listed in `.github/scripts/harness_select.py`:

```bash
cargo fmt --manifest-path harness/Cargo.toml --all --check
cargo clippy --manifest-path harness/Cargo.toml --workspace --all-features --all-targets --locked -- -D warnings
cargo test --manifest-path harness/Cargo.toml --workspace --all-features --locked
cargo test --manifest-path harness/Cargo.toml -p bytemark-review --no-default-features --locked
```

Opt-in integration suites and release automation:

- `BYTEMARK_HARNESS_CARGO_TESTS=1 python3 -m unittest tests.test_harness_crate_graph tests.test_harness_engine.TestRealBinaryCompatibility -v`
- `BYTEMARK_REQUIRE_SANDBOX=1` fails sandbox tests instead of skipping when `bwrap` cannot start (used for `tests.test_shell_sandbox` and harness `FF-0003-10` / `FF-0003-11` tests).
- `python3 harness/scripts/release_harness.py --dry-run [--bump patch|minor|major | --version X.Y.Z] [--plugins <csv|default|none>] [--include-plugin <name>] [--exclude-plugin <name>]` plans or runs harness version bumps, `.github/workflows/harness-release.yml` dispatches, and pin-bump tracking; `--list-plugins` shows the selectable optional plugin features from `harness/crates/bytemark-review/Cargo.toml` (`default` includes all standard releasable plugins; `test-provider` and `test-support` stay strictly excluded from releases).

## Fitness-function gates

CI enforces these invariants across `.github/workflows/ci.yml`, `.github/workflows/harness-ff-0003-9.yml`, and `.github/workflows/harness-release.yml`:

- **Repo layout (`FF-0002-1`, `FF-0002-2`)**: `python3 .github/scripts/check_layout.py` verifies that root `action.yml` is the only tracked `action.yml`/`action.yaml`, and all tracked `.rs`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain`, and `rust-toolchain.toml` files stay under `harness/`.
- **Release tags and Latest (`FF-0002-3`, `FF-0002-4`)**: `git tag --list | python3 harness/scripts/check_release_tag.py --mode all-tags` checks tag names supplied on stdin (`vX.Y.Z` / moving `vX` with `X >= 1` for Action releases, `harness-vX.Y.Z` for harness releases; CI fetches tags first). `.github/workflows/harness-release.yml` refuses existing tags, publishes harness releases with `--latest=false`, and verifies release metadata with `check_release_tag.py --check-not-latest`.
- **Pinned harness binary (`FF-0002-5`)**: The ByteMark Action runs only the released harness binary pinned in `bytemark/harness-pin.json` after SHA-256 verification and never builds `harness/` during a review.
- **Shared-path CI selection (`FF-0002-6`)**: The `harness` job starts on every CI run and uses `.github/scripts/harness_select.py` to decide whether to run harness build/test steps (covering `harness/`, `agents/`, `skills/`, `workflows/`, shared Action files, and listed CI/test files; see `.github/scripts/harness_select.py` for the full list).
- **Crate graph (`FF-0003-2`, `FF-0003-3`)**: `python3 harness/scripts/check_crate_graph.py` rejects dependencies in either direction between plugin crates and `review-kernel` (`FF-0003-2`) and blocks forbidden HTTP, async runtime, and Git crates from `review-core`'s dependency tree (`FF-0003-3`). Separate `cargo tree` checks in `.github/workflows/ci.yml` verify that default `bytemark-review` builds do not link `plugin-fake-provider` or enable `review-kernel/test-support`.
- **Kernel review gate (`FF-0003-9`)**: `harness/scripts/check_kernel_review_label.py` requires the `kernel-reviewed` PR label when a PR both adds a plugin crate and modifies `harness/crates/review-kernel/`.
- **Kernel and sandbox invariants (`FF-0003-1`, `FF-0003-5`..`FF-0003-8`, `FF-0003-10`..`FF-0003-12`)**: Dedicated `cargo test` steps in `.github/workflows/ci.yml` check declared tool effects, base-commit config loading, no repo code execution in git service, plugin-off matrix, `harness/schemas/review.schema.json` parity, and `bwrap` shell isolation.

## Key references

- `GLOSSARY.md` — Read before writing docs, prompts, or user-facing strings; use canonical ByteMark terms and avoid listed synonyms.
- `docs/adr/0001-safe-by-default-operator-opt-in.md` — Read before changing security defaults or adding high-trust **operator** options.
- `docs/adr/0002-harness-repo-layout.md` — Read before changing repository layout, release workflows, tag shapes, or harness binary pinning.
- `docs/adr/0003-plugin-kernel-shape.md` — Read before adding harness plugins, changing `plugin-api` or `review-kernel` boundaries, or altering sandbox rules.
- `docs/harness-v1-spec.md` — Read when working on harness v1 config, sink format, `engine` input routing, or CI fitness functions.
