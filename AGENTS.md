# ByteMark

ByteMark contains two products in one repository (see `docs/adr/0002-harness-repo-layout.md`): the **ByteMark Action** (Python, at the repository root) and the **harness** (Rust Cargo workspace under `harness/`).

## Repository layout

- `action.yml` — The only action metadata file in the repo (composite GitHub Action).
- `bytemark/` — Python package for PR routing, **scans**, **review engine** execution, result normalization, sandbox provisioning, and review posting. `bytemark/harness-pin.json` pins the released harness binary version and per-target SHA-256 digests.
- `scripts/bytemark.py` — CLI entry point invoked by `action.yml`.
- `agents/`, `skills/`, `workflows/`, `schemas/` — Shared assets: bundled **reviewers** (`agents/*.md`), **skills** (`skills/<name>/SKILL.md`), bundled **scans** run by the ByteMark Action (`skills/<name>/scans/*.py`), **review profiles** (`workflows/*.json`), and `schemas/review-result.schema.json`. The harness also tests loading bundled profiles, reviewers, and skills.
- `opencode-plugins/` — OpenCode runtime plugins for environment scrubbing and shell sandboxing.
- `harness/` — Cargo workspace (Rust 1.89+, edition 2024) containing `crates/plugin-api`, `crates/review-core` (I/O-free loop), `crates/review-kernel` (safety rules, host, config loader), `crates/plugins/*`, `crates/shared/*` (shared leaf crates that plugins use, with no I/O, no tool and no dependency on an in-repo crate other than another shared leaf crate), `crates/bytemark-review` (composition root binary), `crates/action-github` (Action-side GitHub access through `gh`, outside the review harness binary and review loop), `schemas/review.schema.json`, and `scripts/`.
- `tests/` — Python `unittest` suite for routing, scans, hardening, layout, harness pin, crate graph, and binary compatibility.

## Build and test

Run `bash scripts/verify.sh` from the repository root before you push. With no flag, it runs the contract, layout and crate-graph checks, `compileall`, the Python tests, and the four cargo commands below. The CI `verify` job runs it with `--python-only`, which leaves out the cargo steps. The tests need `PyYAML` and `jsonschema`, which CI installs first.

Run the Rust harness checks when changing `harness/` or any shared path listed in `.github/scripts/harness_select.py`:

```bash
cargo fmt --manifest-path harness/Cargo.toml --all --check
cargo clippy --manifest-path harness/Cargo.toml --workspace --all-features --all-targets --locked -- -D warnings
cargo test --manifest-path harness/Cargo.toml --workspace --all-features --locked
cargo test --manifest-path harness/Cargo.toml -p bytemark-review --no-default-features --locked
```

`docs/verification.md` covers the script's modes, installing the test dependencies, single-test commands, opt-in suites, `ensure-rg`, the CI fitness functions and the `scripts/verify/check_repo.py` rules. Read it before you change CI or a verify script, or when a check fails.

The harness `grep` tool needs `rg` (ripgrep) on `PATH`, in a directory outside the repository.

Some rules run only in CI. The fitness-function table in `docs/verification.md` lists every one, including these two:

- A PR that adds a plugin crate and changes `harness/crates/review-kernel/` needs the `kernel-reviewed` label (FF-0003-9).
- Release tags take only the shapes `vX.Y.Z`, the moving `vX` with X of 1 or more, and `harness-vX.Y.Z` (FF-0002-3).

Release automation: `python3 harness/scripts/release_harness.py --dry-run [--bump patch|minor|major | --version X.Y.Z] [--plugins <csv|default|none>] [--include-plugin <name>] [--exclude-plugin <name>]` plans or runs harness version bumps, `.github/workflows/harness-release.yml` dispatches, and pin-bump tracking; `--list-plugins` shows the selectable optional plugin features from `harness/crates/bytemark-review/Cargo.toml` (`default` includes all standard releasable plugins; `test-provider` and `test-support` stay strictly excluded from releases). Before the bump stage opens the version PR, it runs `harness/scripts/check_model_catalog.py`, which compares the `opencode` and `opencode-go` catalog rows and the Action's default models with models.dev. A finding, or no answer from models.dev, stops the release: fix the rows, or pass `--accept-catalog-findings` to go on and list the findings in the PR text. The flag does not accept a check that could not compare every row for another reason, such as a row that it cannot read. The check runs only at release time; a review fetches nothing.

## CodeGraph

When `.codegraph/` exists at the repo root, use the `codegraph_explore` MCP tool (or `codegraph explore "<query>"` via shell) before `rg`/grep or reading files to locate symbols, trace call paths, check callers/blast radius, or read line-numbered symbol/file source. Fall back to direct file reads for non-indexed files (Markdown, JSON, YAML) and `rg` for literal text strings.

## Key references

- `GLOSSARY.md` — Read before writing docs, prompts, or user-facing strings; use canonical ByteMark terms and avoid listed synonyms.
- `docs/adr/0001-safe-by-default-operator-opt-in.md` — Read before changing security defaults or adding high-trust **operator** options.
- `docs/adr/0002-harness-repo-layout.md` — Read before changing repository layout, release workflows, tag shapes, or harness binary pinning.
- `docs/adr/0003-plugin-kernel-shape.md` — Read before adding harness plugins, changing `plugin-api` or `review-kernel` boundaries, or altering sandbox rules.
- `docs/adr/0004-run-event-schema.md` — Read before changing run events, the `telemetry-log` trace and its redaction, the token rules in `bytemark/token_shapes.py`, or the `bytemark/run_trace.py` converter and scorer.
- `docs/harness-v1-spec.md` — Read when working on harness v1 config, sink format, `engine` input routing, or CI fitness functions.
- `.byte-stack/playbooks/sliced-port-with-oracle.md` — Follow when porting or rewriting the ByteMark Action runtime in another language.
