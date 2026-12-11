# ADR-0001: A small kernel owns the safety rules, and every review feature is a plugin behind one of nine traits

- Status: Proposed
- Date: 2026-12-10
- Decision type: Type 1
- Deciders: the ByteMark maintainer (repo owner); agent-drafted: yes
- Scope: `crates/review-core/**`, `crates/review-kernel/**`, `crates/plugin-api/**`, `crates/plugins/**`, `schemas/**`, `review.yaml` (planned paths; no code exists yet)
- Supersedes: none

## Context and forces

- The user requires every feature to be an independent plugin, loaded or removed without other code changes, also when the harness starts from an existing base (`potential-requirements.md` A1 to A3).
- The user requires a declarative YAML config that can enable, disable and load repo-specific plugins (A4, A5). The repo-owner override is intentional (A6, message 2).
- The harness reviews untrusted pull requests. The study found that the incumbent loads PR-head config and plugins above ByteMark's own config with no trust gate (report WO-3.14), gives the shell the provider keys (WO-3.12), and allows any shell command that seven patterns do not deny (WO-3.11).
- No existing base is a plugin host for review. revera is a single crate; nachalnik is a kernel with no tools (`potential-ideas.md` 1.1, 1.4).
- Rust has no stable ABI for dynamic libraries (`notes/facts.md` B6), so "load a plugin at run time" needs a process boundary, WASM or data.

Quality attribute scenarios:

| # | Source | Stimulus | Artifact | Environment | Response | Measure |
|---|---|---|---|---|---|---|
| Q1 Security | PR author | Adds or edits the repo review config to enable a process plugin | config loader | CI review of that PR | The loader reads the config from the base branch and ignores the PR-head copy | 0 PR-head config keys applied, on a fixture PR |
| Q2 Modifiability | harness maintainer | Adds a new read-only tool | plugin crates and registry | development | The change adds one plugin crate and one registry entry | 0 changed files under `crates/review-kernel/**` |
| Q3 Upkeep | model provider | Ships a model on a wire format the harness already speaks | `Catalog` data | production | A catalog refresh routes the model | 0 code changes. Refresh interval: TBD (owner: maintainer) |

## Decision

The harness has a kernel and plugins. These invariants hold:

1. The kernel owns the run lifecycle, the plugin host, the config loader, the `Finding` contract, the event bus and four safety rules: read-only tools, secret isolation, hardened git and bounded output. No config key turns off a safety rule. The kernel enforces the rules for built-in and declarative plugins. Process plugins are trusted, not enforced: only org config can enable them, and they get no tokens.
2. Every review feature is a plugin that implements exactly one of nine traits in `crates/plugin-api`: `Provider`, `Catalog`, `Tool`, `ContextPack`, `Profile`, `Guard`, `FindingFilter`, `Sink` and `Observer`.
3. Plugin crates depend on `plugin-api` only. They never depend on `review-kernel`, and `review-kernel` never depends on a plugin crate. Only the binary crate (the composition root) names concrete plugins.
4. The loop core is its own crate, `review-core`, and does no I/O. HTTP, git and file access live in `review-kernel` services that the loop calls through traits.
5. A plugin comes in one of three forms in v1: built-in (compiled in), declarative (a YAML or Markdown file read by a built-in plugin) or process (an MCP server over stdio, `Tool` only, org config only). WASM is a later form. Dynamic libraries are never a form.
6. Each plugin has a manifest with an `api` version and declared effects from a closed set. The kernel refuses to load a plugin that declares `write`, and refuses `exec` and `net` unless the org config grants them. For a process plugin this is a declaration check, not a sandbox.
7. Repo-level config and repo plugins load from the base branch at the base SHA the kernel resolved, never from the PR head.
8. The config has a JSON Schema generated from the Rust config types. Unknown keys are errors.

## Options considered

| Option | Pros | Cons | Why not chosen |
|---|---|---|---|
| A. Kernel with safety rules + nine traits + three forms (chosen) | Safety holds for every config; features add without kernel edits; repo plugins possible without running PR code | More up-front design; the nine traits become a public API | - |
| B. Everything a plugin, safety included | The policy reads literally | A config that drops the read-only or secret plugin removes a guarantee on untrusted PRs (conflict C1) | Fails Q1 and criterion B6 |
| C. Fork revera, add Cargo feature flags per feature | Fastest start; review loop already works | Features toggle at build time only, not from user YAML (fails A5); no repo plugins; a single crate, so features couple through shared modules | Fails A4 and A5 |
| D. Do nothing: keep OpenCode, add a Rust MCP tool server | Cheapest; the study's recommended path | Not the project the user wants (P3); OpenCode's plugins are TypeScript and load from the PR head | Kept as the baseline that A must beat on the replay set (R1) |

## Connascence across the boundaries

| # | Elements | Type | Locality | Degree | Verdict | Fix |
|---|---|---|---|---|---|---|
| 1 | plugin crates → `plugin-api` traits | Type | across crates, one repo | all plugins (~20 in v1) | OK | none |
| 2 | binary crate registry → concrete plugin constructors | Name | across crates | ~20 | OK | none |
| 3 | plugin manifest effect strings → kernel capability check | Meaning | across orgs (repo plugins) | every manifest | Fix | Closed enum in the manifest schema; unknown effect is a load error |
| 4 | user `review.yaml` plugin ids → registered plugin names | Name | across teams | every config | Watch | Ids are stable API; a rename keeps the old id as an alias for one major version |
| 5 | `Catalog` rows → `Provider` wire format ids | Meaning | across crates and data files | every catalog row | Fix | Wire format is an enum in `plugin-api`; catalog schema lists its values |
| 6 | `FindingFilter` order → config list order | Execution order | across modules | filters in a run (~4) | Watch | Config uses a list; schema documents that order is execution order; no filter reads another filter's private state |
| 7 | config loader, diff tool and git service → the base SHA | Value | across modules | 3 | Fix | The kernel resolves the base SHA once and passes it to each service; no service resolves its own |
| 8 | kernel output bound → plugin-requested bound | Value | across modules | every tool | OK | The kernel applies `min(kernel, plugin)`; a plugin cannot raise it |
| 9 | process plugin ↔ kernel over MCP | Type (JSON Schema per tool) | across processes | each process plugin | OK | MCP owns the protocol; the kernel validates each tool's input and output schema |
| 10 | event bus schema → observers and an outside scorer | Meaning | across processes (trace file, later) | observers + scorer | Watch | Version the event schema; the trace file carries `schema_version` |
| 11 | Rust config types → published JSON Schema | Value | across repos (users' editors) | 1 schema | Fix | Generate the schema from the types in CI and fail on drift |

Identity: tokens have one owner, the kernel's secret store, and plugins get origin-bound handles, not the token value. No shared mutable singletons cross a boundary.

## Information hiding

- `review-kernel` hides the loop's state machine and the safety rules.
- Each `Provider` hides one wire format. Each `Catalog` hides one vendor's endpoints and model quirks.
- Each `Tool` hides its library (`gix`, `grep-searcher`, `jaq`, `tree-sitter`).
- `github-review` (a `Sink`) hides the GitHub API and its posting fallbacks.
- The config loader hides the YAML library, which is a volatile choice (`notes/facts.md` A1).

## Dependency direction

`binary → {review-kernel, plugins/*} → plugin-api`, and `review-kernel → review-core → plugin-api`. The arrows point at `plugin-api`, the most stable crate. No cycles. The loop core has no I/O dependency. HTTP and git clients sit in kernel service modules or in plugins, not in the loop core. This is qualitative: no code exists to measure.

## Consequences

- Positive:
	- A config cannot remove a safety guarantee.
	- A new tool, provider, filter or sink is one new crate plus one registry line.
	- Repo owners can change prompts, rules and checks without running code from the PR.
	- The event bus gives tracing (backlog O6) a place to attach with no kernel change.
- Negative and costs we accept:
	- The nine traits and the manifest are a public API from the first outside plugin. Changing them needs a major version.
	- Process plugins cost a process start per run and need an environment allowlist.
	- Repo-supplied code waits for the WASM form. In v1 a repo can add data plugins only, which narrows policy A5 until then.
	- Base-branch config changes ByteMark's current behavior, where `route.py` reads the repo config from the checked-out PR.
- Trade-off points:
	- Number of traits: fewer traits make plugins coarser; more traits make the kernel harder to read.
	- Base-branch config: safer, but a repo owner tests a config change only after it merges.
	- Process plugins from org config only: safer, but a repo cannot bring its own tool in v1.

## Reversibility

Type 1. The plugin API, the manifest, the config format and the trust boundary become public once users write plugins and configs (Q2 table rows on public formats and trust boundaries). Evidence is missing: no prototype exists, and the study bans one in the study task. Cheapest path behind a thin port:

- Keep `plugin-api` at `0.x` and keep repo plugins and process plugins behind an experimental flag until two outside plugins exist.
- Evidence that settles it: the replay set (14 PRs, 33 known bugs) run on the harness beside ByteMark on OpenCode, and two plugins written by someone other than the kernel author. Date: TBD (owner: maintainer).

## Fitness functions

| ID | Invariant | Check | Runs in |
|---|---|---|---|
| FF-0001-1 | No built-in tool declares `write`, or `exec` or `net` without a grant | `const` assertion over the built-in tool table, plus a `cargo test` that loads every built-in manifest | CI |
| FF-0001-2 | Plugin crates never depend on `review-kernel`; `review-kernel` never depends on a plugin crate | `cargo metadata --format-version 1` read by a test script that walks the dependency graph and fails on a forbidden edge | CI |
| FF-0001-3 | The loop core has no HTTP or git crate in its dependency tree | Same script: fail if `review-core` depends on `reqwest`, `gix`, `git2` or `octocrab` | CI |
| FF-0001-4 | A process plugin's environment holds only allowlisted names and no token | Integration test with a fixture MCP server that reports its environment | CI |
| FF-0001-5 | Repo config comes from the base branch | Fixture repo whose PR head edits the config; the test asserts the base config was applied | CI |
| FF-0001-6 | git calls run no repository code | Fixture repo with a hook, a filter driver and `core.fsmonitor` set; the test asserts none ran | CI |
| FF-0001-7 | Turning off any one plugin leaves a working review | Test matrix: for each non-kernel plugin, run a review on the fake provider with that plugin disabled | CI |
| FF-0001-8 | The published JSON Schema matches the Rust config types | Generate the schema in CI and fail on a diff with `schemas/review.schema.json` | CI |
| FF-0001-9 | Adding a plugin does not edit the kernel | CI script: a PR that adds a crate under `crates/plugins/` and changes `crates/review-kernel/**` needs a reviewer label | CI |

## Revisit when

- The replay set shows the harness below ByteMark on OpenCode in known-bug recall.
- A needed feature fits none of the nine traits, twice.
- A repo needs to supply code (not data) before the WASM form exists.
- Rust gains a stable ABI for dynamic libraries.
