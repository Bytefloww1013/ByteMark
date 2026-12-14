# ByteMark

ByteMark contains two products in one repository (see `docs/adr/0002-harness-repo-layout.md`): the **ByteMark Action** (Python, at the repository root) and the **harness** (Rust Cargo workspace under `harness/`).

## Repository layout

- `action.yml` — The only action metadata file in the repo (composite GitHub Action).
- `bytemark/` — Python package for PR routing, **scans**, **review engine** execution, result normalization, sandbox provisioning, and review posting. `bytemark/harness-pin.json` pins the released harness binary version and per-target SHA-256 digests.
- `scripts/bytemark.py` — CLI entry point invoked by `action.yml`.
- `agents/`, `skills/`, `workflows/`, `schemas/` — Shared assets read by both the ByteMark Action and the harness: **bundled** **reviewers** (`agents/*.md`), **skills** and bundled scans (`skills/<name>/SKILL.md`), **review profiles** (`workflows/*.json`), and `schemas/review-result.schema.json`.
- `opencode-plugins/` — OpenCode runtime plugins for environment scrubbing and shell sandboxing.
- `harness/` — Cargo workspace (Rust 1.89+, edition 2024) containing `crates/plugin-api`, `crates/review-core` (I/O-free loop), `crates/review-kernel` (safety rules, host, config loader), `crates/plugins/*`, `crates/bytemark-review` (composition root binary), `schemas/review.schema.json`, and `scripts/`.
- `tests/` — Python `unittest` suite for routing, scans, hardening, layout, harness pin, crate graph, and binary compatibility.

## Build and test

Run the Python checks from the repository root:

```bash
python3 -m compileall -q bytemark scripts skills tests .github/scripts harness/scripts
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests -t .
```

Run the Rust harness checks when changing `harness/` or any shared path listed in `.github/scripts/harness_select.py`:

```bash
cargo fmt --manifest-path harness/Cargo.toml --all --check
cargo clippy --manifest-path harness/Cargo.toml --workspace --all-features --all-targets --locked -- -D warnings
cargo test --manifest-path harness/Cargo.toml --workspace --all-features --locked
```

Opt-in integration suites used by CI:

- `BYTEMARK_HARNESS_CARGO_TESTS=1 python3 -m unittest tests.test_harness_crate_graph tests.test_harness_engine.TestRealBinaryCompatibility -v`
- `BYTEMARK_REQUIRE_SANDBOX=1` fails sandbox tests instead of skipping when `bwrap` cannot start (used for `tests.test_shell_sandbox` and harness `FF-0003-10` / `FF-0003-11` tests).

## Fitness-function gates

CI enforces these invariants across `.github/workflows/ci.yml`, `.github/workflows/harness-ff-0003-9.yml`, and `.github/workflows/harness-release.yml`:

- **Repo layout (`FF-0002-1`, `FF-0002-2`)**: `python3 .github/scripts/check_layout.py` verifies that root `action.yml` is the only tracked `action.yml`/`action.yaml`, and all tracked `.rs`, `Cargo.toml`, `Cargo.lock`, and `rust-toolchain*` files stay under `harness/`.
- **Release tags and Latest (`FF-0002-3`, `FF-0002-4`)**: `git tag --list | python3 harness/scripts/check_release_tag.py --mode all-tags` enforces `vX.Y.Z` / moving `vX` for Action releases and immutable `harness-vX.Y.Z` (never marked Latest) for harness releases.
- **Pinned harness binary (`FF-0002-5`)**: The ByteMark Action runs only the released harness binary pinned in `bytemark/harness-pin.json` after SHA-256 verification and never builds `harness/` during a review.
- **Shared-path CI selection (`FF-0002-6`)**: `.github/scripts/harness_select.py` triggers the `harness` job for changes under `harness/`, `agents/`, `skills/`, `workflows/`, or shared Action files (`action.yml`, `schemas/review-result.schema.json`, and core `bytemark/` modules).
- **Crate graph (`FF-0003-2`, `FF-0003-3`)**: `python3 harness/scripts/check_crate_graph.py` enforces that plugin crates depend only on `plugin-api`, `review-kernel` depends on no plugin crate, and only `bytemark-review` names concrete plugins. Default `bytemark-review` builds must not link `plugin-fake-provider` or enable `review-kernel/test-support`.
- **Kernel review gate (`FF-0003-9`)**: `harness/scripts/check_kernel_review_label.py` requires the `kernel-reviewed` PR label when a PR both adds a plugin crate and modifies `harness/crates/review-kernel/`.
- **Kernel and sandbox invariants (`FF-0003-1`, `FF-0003-5`..`FF-0003-8`, `FF-0003-10`..`FF-0003-12`)**: Dedicated `cargo test` steps in `.github/workflows/ci.yml` check declared tool effects, base-commit config loading, no repo code execution in git service, plugin-off matrix, `harness/schemas/review.schema.json` parity, and `bwrap` shell isolation.

## Key references

- `GLOSSARY.md` — Read before writing docs, prompts, or user-facing strings; use canonical ByteMark terms and avoid listed synonyms.
- `docs/adr/0001-safe-by-default-operator-opt-in.md` — Read before changing security defaults or adding high-trust **operator** options.
- `docs/adr/0002-harness-repo-layout.md` — Read before changing repository layout, release workflows, tag shapes, or harness binary pinning.
- `docs/adr/0003-plugin-kernel-shape.md` — Read before adding harness plugins, changing `plugin-api` or `review-kernel` boundaries, or altering sandbox rules.
- `docs/harness-v1-spec.md` — Read when working on harness v1 config, sink format, `engine` input routing, or CI fitness functions.
