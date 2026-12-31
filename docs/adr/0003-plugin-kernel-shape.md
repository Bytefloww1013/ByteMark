---
description: ADR-0003 deciding the harness kernel-plus-plugins architecture and safety boundaries.
---

# A small kernel owns the safety rules, and every review feature is a plugin behind one of nine traits

- Status: Accepted, 2026-12-12. Amended on 2026-12-12: see [Amendment 2026-12-12: a sandboxed shell tool](#amendment-2026-12-12-a-sandboxed-shell-tool). Amended again on 2026-12-14: see [Amendment 2026-12-14: kernel-owned ripgrep search for the grep tool](#amendment-2026-12-14-kernel-owned-ripgrep-search-for-the-grep-tool). Amended again on 2026-12-15: see [Amendment 2026-12-15: kernel-owned scan results handle and mount](#amendment-2026-12-15-kernel-owned-scan-results-handle-and-mount), [Amendment 2026-12-15: Action-provisioned `rg` and bounded snapshots](#amendment-2026-12-15-action-provisioned-rg-and-bounded-snapshots), and [Amendment 2026-12-15: a read-only mount for the bundled skills directory](#amendment-2026-12-15-a-read-only-mount-for-the-bundled-skills-directory). Amended again on 2026-12-21: see [Amendment 2026-12-21: shared leaf crates](#amendment-2026-12-21-shared-leaf-crates). Amended again on 2026-12-22: see [Amendment 2026-12-22: rules for shared leaf crates](#amendment-2026-12-22-rules-for-shared-leaf-crates).
- Decides: [Accept the kernel-plus-plugins shape?](https://github.com/Bytefloww1013/ByteMark/issues/20), part of [Harness v1: chart the way to a build-ready spec](https://github.com/Bytefloww1013/ByteMark/issues/12).
- Decision type: Type 1
- Deciders: the ByteMark maintainer delegated this decision to the 2026-12-12 review run, which took it following the [recommendation on #20](https://github.com/Bytefloww1013/ByteMark/issues/20#issuecomment-7637957369); agent-drafted: yes
- Scope: `harness/crates/review-core/**`, `harness/crates/review-kernel/**`, `harness/crates/plugin-api/**`, `harness/crates/plugins/**`, `harness/crates/shared/**`, `harness/schemas/**` and the user config file `review.yaml`. These are planned paths in the Cargo workspace under `harness/` that [ADR-0002](0002-harness-repo-layout.md) sets up, and no code exists yet. This ADR does not fix the exact crate paths. The #12 spec places them.
- Supersedes: none

## Context and forces

The design documents linked below live on the `research/harness-design` branch, which never merges, so each link points at commit `ffad906`.

- The user requires every feature to be an independent plugin, loaded or removed without other code changes, also when the harness starts from an existing base ([`potential-requirements.md`](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md#L36-L38) A1 to A3).
- The user requires a declarative YAML config that can enable, disable and load repo-specific plugins ([A4, A5](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md#L39-L40)). The repo-owner override is intentional ([A6](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md#L41), message 2).
- The harness reviews untrusted pull requests. The study found that the incumbent loads PR-head config and plugins above ByteMark's own config with no trust gate (report WO-3.14), gives the shell the provider keys (WO-3.12), and allows any shell command that seven patterns do not deny (WO-3.11).
- No existing base is a plugin host for review. revera is a single crate; nachalnik is a kernel with no tools ([`potential-ideas.md`](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-ideas.md) 1.1, 1.4).
- Rust has no stable ABI for dynamic libraries ([`notes/facts.md`](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/notes/facts.md#L102) B6), so "load a plugin at run time" needs a process boundary, WASM or data.

Quality attribute scenarios:

| # | Source | Stimulus | Artifact | Environment | Response | Measure |
|---|---|---|---|---|---|---|
| Q1 Security | PR author | Adds or edits the repo review config to enable a process plugin | config loader | CI review of that PR | By default, the loader reads the config from the base commit and ignores the PR-head copy. Under `head`, it does the same unless the author is trusted and the PR comes from the same repo. No repo config key enables a process plugin from either source. The loader refuses the declaration with an error that names the key and the file | 0 PR-head config keys applied on a fixture PR by default, or for a fork or untrusted author under `head`; and, for a trusted same-repo author under `head`, a PR-head config file that names a process plugin fails with that error and activates no process plugin |
| Q2 Modifiability | harness maintainer | Adds a new read-only tool | plugin crates and registry | development | The change adds one plugin crate and one registry entry | 0 changed files under `harness/crates/review-kernel/**` |
| Q3 Upkeep | model provider | Ships a model on a wire format the harness already speaks | `Catalog` data | production | A catalog refresh routes the model | 0 code changes. Refresh interval: each harness release. Before the version bump, `harness/scripts/check_model_catalog.py` compares the `opencode` and `opencode-go` rows with models.dev, and a difference stops the release until the maintainer fixes the rows or accepts the finding ([#249](https://github.com/Bytefloww1013/ByteMark/pull/249)) |

## Decision

The harness has a kernel and plugins. These invariants hold:

1. The kernel owns the run lifecycle, the plugin host, the config loader, the `Finding` contract, the event bus and four safety rules: read-only tools, secret isolation, hardened git and bounded output. Every safety rule is on by default. Only a named, narrow operator grant relaxes one. No blanket switch exists. The v1 grants are environment allowlist extensions (non-secret names by default) and per-tool output bound adjustments. A grant leaves that list only by an explicit amendment to #13. Repo config, caller-owned plugins, PR-head content and model output can only tighten a rule. Each active grant logs a warning in the job log and the step summary that names the relaxed rule and its trade-off. Untrusted PR content cannot activate, widen or suppress a grant or its warning. The kernel enforces the rules for built-in and declarative plugins. Only the built-in `shell` Tool gives the model a shell, and every command runs in the kernel's sandbox, which keeps all four rules. The shell is on by default. The operator can turn it off, and so can repo config ([amendment](#amendment-2026-12-12-a-sandboxed-shell-tool)).
2. Every review feature is a plugin that implements exactly one of nine traits in the `plugin-api` crate: `Provider`, `Catalog`, `Tool`, `ContextPack`, `Profile`, `Guard`, `FindingFilter`, `Sink` and `Observer`.
3. Plugin crates depend on `plugin-api` and on shared leaf crates only. A plugin crate never depends on another plugin crate or on `review-kernel`, and `review-kernel` never depends on a plugin crate. A shared leaf crate sits under `harness/crates/shared/`. It depends on no in-repo crate other than another shared leaf crate, so not on a plugin crate, `review-kernel` or `plugin-api`. It does no I/O and declares no tool ([amendment](#amendment-2026-12-21-shared-leaf-crates)). Neither `review-kernel` nor `review-core` depends on a shared leaf crate. No plugin crate, shared leaf crate, `review-kernel` or `review-core` depends on a crate with a git source ([amendment](#amendment-2026-12-22-rules-for-shared-leaf-crates)). Only the binary crate (the composition root) names concrete plugins.
4. The loop core is its own crate, `review-core`, and does no I/O. HTTP, git and file access live in `review-kernel` services that the loop calls through traits.
5. A plugin comes in one of two forms in v1: built-in (compiled in) or declarative (a YAML or Markdown file read by a built-in plugin). Process (an MCP server over stdio, `Tool` only) is a later form. It needs a named operator grant for the plugin artifact and its effects. It also needs a boundary verified to enforce the approved effects and to keep provider and GitHub credentials out of the process's reach. WASM is a later form. Dynamic libraries are never a form.
6. Each plugin has a manifest with an `api` version and declared effects from a closed set. The kernel refuses to load a plugin that declares `write`, and refuses `exec` and `net` unless a named operator grant allows them. No v1 grant allows `exec` or `net`. The kernel accepts the effect `sandboxed-exec` only from the built-in `shell` plugin, and only when sandbox setup, the probe included, passed in that run. Any other plugin that declares `sandboxed-exec` fails to load. When sandbox setup fails, the kernel does not load the `shell` plugin for that run, and the review runs without it. The declared-effect check applies to every plugin form.
7. The kernel resolves one base SHA. By default, repo-level config, repo-supplied review profiles and prompts, and repo plugins load from the base commit at that SHA, never from the PR head. An operator can set `repo-config-source: head`. It applies only to trusted authors on same-repo PRs, and it takes only the repo config file from the PR head. Profiles, prompts and plugins still load from the base commit. The review then warns that repo config came from the PR head and lists the keys that differ from the base commit.
8. The config has a JSON Schema generated from the Rust config types. Unknown keys are errors.
9. Repo config is data only, from either config source. The config loader refuses a declaration that names a process plugin or a dynamic library, or that registers or invokes a command. The error names the key and the file. Repo config cannot add a provider origin.

The resolution of #13 listed two more v1 grants. Under the maintainer's delegation, the 2026-12-12 review run moved both past v1 by an [amendment to #13](https://github.com/Bytefloww1013/ByteMark/issues/13#issuecomment-7639706748):

- **`exec` and `net` for an operator-enabled process plugin.** Invariant 5 states what the later process form needs.
- **`exec` for a token-free pre-loop test step.** The step was [declined on 2026-12-21](https://github.com/Bytefloww1013/ByteMark/issues/210#issuecomment-7927272281). If #210 reopens, the step needs an operator `exec` grant and a separate job, or an independently verified equivalent boundary, as section 3 of the [recommendation on #17](https://github.com/Bytefloww1013/ByteMark/issues/17#issuecomment-7632931432) proposes. Its extension point would be a `ContextPack`. The model runs tests itself through the sandboxed `shell` Tool. The shell is not this test step and needs no grant, because it relaxes no safety rule.

## Options considered

| Option | Pros | Cons | Why not chosen |
|---|---|---|---|
| A. Kernel with safety rules + nine traits + two v1 forms (chosen) | Safety rules are on by default, and only named operator grants can relax them; features add without kernel edits; repo plugins possible without the plugin host running PR code (the sandboxed shell runs PR code by design) | More up-front design; the nine traits become a public API | - |
| B. Everything a plugin, safety included | The policy reads literally | A config that drops the read-only or secret plugin removes a guarantee on untrusted PRs ([conflict C1](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md#L131)) | Fails Q1 and criterion B6 |
| C. Fork revera, add Cargo feature flags per feature | Fastest start; review loop already works | Features toggle at build time only, not from user YAML (fails A5); no repo plugins; a single crate, so features couple through shared modules | Fails A4 and A5 |
| D. Do nothing: keep OpenCode, add a Rust MCP tool server | Cheapest; the study's recommended path | Not the project the user wants ([P3](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md#L29)); OpenCode's plugins are TypeScript and load from the PR head | Kept as the interim review engine and the baseline until the harness meets the [switch condition](0002-harness-repo-layout.md#amendment-2026-12-11-the-harness-is-the-goal) |

## Connascence across the boundaries

| # | Elements | Type | Locality | Degree | Verdict | Fix |
|---|---|---|---|---|---|---|
| 1 | plugin crates → `plugin-api` traits | Type | across crates, one repo | all plugins (~20 in v1) | OK | none |
| 2 | binary crate registry → concrete plugin constructors | Name | across crates | ~20 | OK | none |
| 3 | plugin manifest effect strings → kernel capability check | Meaning | across orgs (repo plugins) | every manifest | Fix | Closed enum in the manifest schema; unknown effect is a load error. The enum includes `sandboxed-exec`, which only the built-in `shell` plugin may declare (row 12) |
| 4 | user `review.yaml` plugin ids → registered plugin names | Name | across teams | every config | Watch | Ids are stable API; a rename keeps the old id as an alias for one major version |
| 5 | `Catalog` rows → `Provider` wire format ids | Meaning | across crates and data files | every catalog row | Fix | Wire format is an enum in `plugin-api`; catalog schema lists its values |
| 6 | `FindingFilter` order → config list order | Execution order | across modules | filters in a run (~4) | Watch | Config uses a list; schema documents that order is execution order; no filter reads another filter's private state |
| 7 | config loader, diff tool and git service → the base SHA | Value | across modules | 3 | Fix | The kernel resolves the base SHA once and passes it to each service; no service resolves its own |
| 8 | kernel output bound → plugin-requested bound | Value | across modules | every tool | OK | The kernel applies `min(kernel, plugin)`; a plugin cannot raise it |
| 9 | process plugin ↔ kernel over MCP (applies once the later process form ships) | Type (JSON Schema per tool) | across processes | each process plugin | OK | MCP owns the protocol; the kernel validates each tool's input and output schema |
| 10 | event bus schema → observers and an outside scorer | Meaning | across processes (trace file, later) | observers + scorer | Watch | Version the event schema; the trace file carries `schema_version` |
| 11 | Rust config types → published JSON Schema | Value | across repos (users' editors) | 1 schema | Fix | Generate the schema from the types in CI and fail on drift |
| 12 | kernel `sandboxed-exec` check → the built-in `shell` plugin | Identity | across crates | 1 plugin | Fix | The binary crate's registry gives each plugin its form. The kernel accepts `sandboxed-exec` only from form built-in with id `shell`, and the `shell` plugin reaches the sandbox only through a handle in its `ToolCtx`, whose trait lives in `plugin-api`. FF-0003-12 checks both halves |
| 13 | kernel shell state (on, or denied by the operator, by repo config or by a sandbox setup failure) → sinks | Value | across modules | every sink | Watch | The kernel records the state once per run and passes it to sinks. No sink reads it from model output. Under the #49 decision, the `json-file` sink writes it beside `schema_version`, and the build ticket names the key (FF-0003-11) |
| 14 | kernel hardened `rg` search handle → the built-in `grep` tool | Identity | across crates | 1 plugin | Fix | The binary crate's registry gives each plugin its form. The kernel accepts no new effect for `grep`: it injects the typed `TextSearch` handle into `ToolCtx` only for form built-in with id `grep`. A host test checks both halves (amendment 2026-12-14) |
| 15 | kernel read-only scan-files handle → the built-in `scan-read` tool | Identity | across crates | 1 plugin | Fix | The binary crate's registry gives each plugin its form. The kernel accepts no new effect for `scan-read`: it injects the typed `ScanFiles` handle into `ToolCtx` only for form built-in with id `scan-read`. A host test checks both halves (amendment 2026-12-15) |
| 16 | plugin crates → a shared leaf crate's exports and Cargo features | Type and Name | across crates | the plugin crates that use each leaf crate (1 in v1: `outline` uses `shared-syntax`) | Watch | Cargo merges the features of a leaf crate across one build, so a grammar that one plugin turns on in `shared-syntax` is there for every plugin that uses the crate (amendment 2026-12-21) |

Identity: tokens have one owner, the kernel's secret store, and plugins get origin-bound handles, not the token value. No shared mutable singletons cross a boundary.

## Information hiding

- `review-kernel` hides the loop's state machine and the safety rules.
- The kernel's sandbox service hides bwrap: the namespaces, the mounts, the protected paths and the environment list. The `shell` Tool knows none of these, so a different sandbox changes only the service.
- Each `Provider` hides one wire format. Each `Catalog` hides one vendor's endpoints and model quirks.
- Each `Tool` hides its library (`gix`, `grep-searcher`, `jaq`, `tree-sitter`).
- No crate in the review harness posts to GitHub. This covers `bytemark-review`, `review-kernel`, `review-core` and the plugin crates. The Action-side `harness/crates/action-github/` crate is the exception: it holds the Action's GitHub access through `gh` and stays outside the review harness binary, `review-kernel`, `review-core` and the plugin crates. The Action's `bytemark/post_review.py` still hides the GitHub API and its posting fallbacks for the Python path. The planned `github-review` `Sink` was [declined](https://github.com/Bytefloww1013/ByteMark/issues/212#issuecomment-7927272215).
- The config loader hides the YAML library, which is a volatile choice ([`notes/facts.md`](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/notes/facts.md#L24) A1).

## Dependency direction

`binary → {review-kernel, plugins/*}`, `plugins/* → {plugin-api, shared/*}`, and `review-kernel → review-core → plugin-api`. The arrows point at `plugin-api`, the most stable crate, and at the shared leaf crates. A shared leaf crate points at no workspace crate other than another shared leaf crate. No cycles, no arrow between two plugin crates, and no arrow from `review-kernel` or `review-core` to a shared leaf crate. The loop core and the shared leaf crates have no I/O dependency. HTTP and git clients sit in kernel service modules or in plugins, not in the loop core or a shared leaf crate. The sandbox adds no arrow: its handle trait lives in `plugin-api`, `review-kernel` implements it, and the `shell` plugin uses it. This is qualitative: no code exists to measure.

## Consequences

- Positive:
	- Repo config, plugins and PR content cannot relax a safety rule. Only a named operator grant from #13's list can, and it logs a warning.
	- A new tool, provider, filter or sink is one new crate plus one registry line.
	- Repo owners can change prompts, rules and checks without the plugin host running code from the PR. Only the sandboxed `shell` Tool runs PR code.
	- The event bus gives tracing ([backlog O6](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md#L98)) a place to attach with no kernel change.
- Negative and costs we accept:
	- The nine traits and the manifest are a public API from the first outside plugin. Changing them needs a major version.
	- The later process form will cost a process start per run and need an environment allowlist.
	- Repo-supplied code waits for a later WASM decision. In v1 a repo can add data plugins only, which narrows policy A5 until then. An operator's route to repo-supplied plugin code is the later process form.
	- In v1 the model runs tests through the sandboxed shell, and no test step runs before the loop. The study's weakness S4 ([R7](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/architecture-review.md#L178-L186)) comes back only on runs where the operator, repo config or a sandbox setup failure denies the shell, and for tests that need the network or dependencies that trusted steps did not install before the review.
	- The shell runs only on Linux runners where bwrap can start, because bwrap needs unprivileged user namespaces. On other runners, every run is a shell-denied run.
	- Each shell command waits for the sandbox to start. No measurement of that wait exists yet. Limit: TBD (owner: maintainer).
	- With the shell on, the harness runs PR code on every review. The sandbox keeps that code away from secrets, the checkout and the network, so the main risk that remains is a sandbox escape. PR code can also use CPU, memory and disk inside the job until the #12 spec sets the time limit for one command.
	- Under `repo-config-source: head`, a trusted author's same-repo pull request can turn its own shell off. If it makes a `one-way-door` change with an unproven safety fact, it can so lower its own Merge Risk from 4 to 3. The maintainer accepted that cost on 2026-12-12 ([decision on #49](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7642008085)). Under the default `base`, repo config comes from the base commit, so a pull request cannot do this to itself.
	- Base-commit config changes ByteMark's current behavior, where `route.py` reads the repo config from the checked-out PR. The ByteMark Action keeps `head` as its `v2.x.x` default and flips to `base` in `v3.0.0`, as #14 decided.
- Trade-off points:
	- Number of traits: fewer traits make plugins coarser; more traits make the kernel harder to read.
	- Base-commit config by default: safer, and a config change takes effect after it merges. An operator's `head` override lets trusted authors on same-repo PRs test the config file before merge.
	- No MCP process form in v1: safer, but no repo or operator can add an outside process tool in v1. Built-in and declarative plugins, including declarative structural rules, stay in v1.

## Reversibility

Type 1. The plugin API, the manifest, the config format and the trust boundary become public once users write plugins and configs (Q2 table rows on public formats and trust boundaries). Evidence is missing: no prototype exists, and the study bans one in the study task. Cheapest path behind a thin port:

- Keep `plugin-api` at `0.x` and keep repo plugins behind an experimental flag until two outside plugins exist. When the process form ships, it starts behind the same flag.
- Evidence that settles it: the replay set (14 PRs, 33 known bugs) run on the harness and checked against the [switch condition](0002-harness-repo-layout.md#amendment-2026-12-11-the-harness-is-the-goal), and two plugins written by someone other than the kernel author. Date: TBD (owner: maintainer).
- The default-on shell from the [amendment](#amendment-2026-12-12-a-sandboxed-shell-tool) is Type 1 too. Repos and prompts will come to rely on the model running tests, and `sandboxed-exec` is public in the manifest. The `ToolCtx` handle is the thin port: the sandbox can change without a plugin change. Evidence that settles it: the replay set run with the shell on and off, and FF-0003-10 passing on GitHub-hosted runners. Date: TBD (owner: maintainer).

## Fitness functions

| ID | Invariant | Check | Runs in |
|---|---|---|---|
| FF-0003-1 | No built-in tool declares `write`. No built-in tool declares `exec` or `net` without a named operator grant, and no v1 grant allows them. Only the built-in `shell` tool declares `sandboxed-exec`; only the built-in `grep` tool receives the kernel-owned ripgrep search handle, and only the built-in `scan-read` tool receives the kernel-owned read-only scan-files handle | `const` assertion over the built-in tool table, plus a `cargo test` that loads every built-in manifest and host tests asserting only built-in `grep` receives the search handle and `only_built_in_scan_read_receives_scan_files_handle` | CI |
| FF-0003-2 | A plugin crate depends on no in-repo crate other than `plugin-api` and shared leaf crates. A shared leaf crate depends on no in-repo crate other than another shared leaf crate, and at least one plugin crate uses it. `review-kernel` never depends on a plugin crate, and neither `review-kernel` nor `review-core` depends on a shared leaf crate. None of these four kinds of crate depends on a crate with a git source | `cargo metadata --format-version 1` read by a test script that walks the dependency graph and fails on a forbidden edge, direct or through other crates. An in-repo crate is any crate without a registry or git source, workspace member or not. The script finds plugin and shared leaf crates by folder, at any depth (amendments 2026-12-21 and 2026-12-22) | CI |
| FF-0003-3 | Neither the loop core nor a shared leaf crate has an HTTP, git or async crate in its dependency tree, and neither uses `std::fs`, `std::net` or `std::process` | Same script: fail if `review-core` or a shared leaf crate depends on `reqwest`, `ureq`, `hyper`, `tokio`, `gix`, `git2` or `octocrab`. Clippy, configured by `harness/crates/shared/clippy.toml`: fail on a function, type or trait of the three modules (amendment 2026-12-22) | CI |
| FF-0003-4 | Applies once the later process form ships. A process plugin's environment holds only allowlisted names and no token | Integration test with a fixture MCP server that reports its environment | CI |
| FF-0003-5 | Repo config, profiles, prompts and repo plugins come from the base commit. `head` takes only the config file from the PR head, and only for trusted same-repo authors | Fixture repo whose PR head edits the config, a profile and a plugin file. By default, the test asserts that every base copy applies. Under `head` with a trusted same-repo author, it asserts that only the config file comes from the PR head and that the warning lists the differing keys. For a fork or untrusted author, it asserts that the base config applies | CI |
| FF-0003-6 | The kernel's git service runs no repository code. The `shell` Tool runs repository code inside the sandbox by design, and FF-0003-10 covers it | Fixture repo with a hook, a filter driver and `core.fsmonitor` set; the test asserts none ran | CI |
| FF-0003-7 | Turning off any one plugin leaves a working review | Test matrix: for each non-kernel plugin, run a review on the fake provider with that plugin disabled | CI |
| FF-0003-8 | The published JSON Schema matches the Rust config types | Generate the schema in CI and fail on a diff with `harness/schemas/review.schema.json` | CI |
| FF-0003-9 | Adding a plugin does not edit the kernel | CI script: a PR that adds a crate under `harness/crates/plugins/` and changes `harness/crates/review-kernel/**` needs a reviewer label | CI |
| FF-0003-10 | The sandbox's environment holds no provider key or other secret, the sandbox cannot see protected paths, no write reaches the checkout, and the sandbox has no network | Integration test: set a dummy provider key and a dummy GitHub token in the parent process, and write a marker into each protected path on the host. Through the `shell` Tool, run `env`, a read of each marker, a write of a sentinel file in the workspace, a later read of that file, and a connection to a host the runner reaches directly, such as `github.com` on port 443. Assert that both dummy values are absent, that every marker read fails, that the later read finds the sentinel in the private copy, that the host checkout has no sentinel and that the connection fails. Positive controls: a child process that runs outside the sandbox sees both dummy values and makes the same connection. The protected paths follow the categories of `protected_paths` in `bytemark/sandbox.py` at `e90df19`: `HOME`, the runner temp directory, the runner file-command files (`GITHUB_ENV`, `GITHUB_PATH`, `GITHUB_OUTPUT`, `GITHUB_STATE`, `GITHUB_STEP_SUMMARY`), the host IPC paths (`/run/user` and the Docker socket) and any git directory of the checkout that sits outside it. The #12 spec adds the harness's own private paths. The private copy is mounted at the checkout's own path, so the sentinel assertions cover the host checkout | Harness CI on a GitHub-hosted runner, because bwrap needs user namespaces |
| FF-0003-11 | An operator disable wins over a repo enable. A repo disable denies the shell. A failed sandbox setup denies the shell for the run with no fallback. Sinks get the kernel's shell state and reason, never the model's claim | Config fixture with the operator layer disabling `shell` and the repo layer enabling it: assert that no `shell` Tool loads and that the recorded state is denied with the operator reason. Config fixture with the repo layer disabling `shell` and no operator setting: assert that no `shell` Tool loads and that the recorded state is denied with the repo-config reason. Setup stubs that fail at the probe, at the private copy and at the mounts: assert one warning, no `shell` Tool and no command run outside the sandbox, a recorded state of denied with the setup reason, and that the review completes. In each case and in a run with the shell on, a fixture sink receives that state and reason, the `json-file` output carries it beside `schema_version`, and fake model output that claims the opposite state does not change it | Harness CI |
| FF-0003-12 | A plugin other than the built-in `shell` that declares `sandboxed-exec` fails to load, and no other tool reaches the sandbox handle | `cargo test` with a declarative fixture plugin that declares the effect: assert a load error that names the effect. `cargo test` with a built-in fixture tool that does not declare it: assert that its `ToolCtx` holds no sandbox handle | Harness CI |

[#46](https://github.com/Bytefloww1013/ByteMark/issues/46#issuecomment-7640618300) decided which of FF-0003-1 to FF-0003-9 run in CI before FF-0003-10 to FF-0003-12 existed. Its list does not cover the new checks. This amendment places FF-0003-10 to FF-0003-12 in Harness CI, with FF-0003-10 on a GitHub-hosted runner. A follow-up decision sets when each of them starts and whether it blocks a merge.

## Revisit when

- The harness fails the [switch condition](0002-harness-repo-layout.md#amendment-2026-12-11-the-harness-is-the-goal) on the replay set.
- A needed feature fits none of the nine traits, twice.
- A repo needs to supply code (not data) before the WASM form exists.
- Rust gains a stable ABI for dynamic libraries.
- A supported runner cannot start bwrap, for example because it does not allow unprivileged user namespaces.
- Tests that need the network, or dependencies that trusted steps do not install, account for most of the bugs the harness misses on the replay set.
- A command escapes the sandbox, or a secret becomes visible inside it.
- An operator needs a shell without the sandbox. That needs a named operator grant through an amendment to #13.

## Amendment 2026-12-12: a sandboxed shell tool

On 2026-12-12 the maintainer decided that the harness gives the model a shell as a tool. This overrides the delegated [decision on #17](https://github.com/Bytefloww1013/ByteMark/issues/17#issuecomment-7639716081) that "the model loop gets no shell". The maintainer set these defaults, which follow the ByteMark Action's shell sandbox from #34:

- A built-in `shell` Tool. Every command runs in a bubblewrap sandbox with the rules that the README states at commit `e90df19` under [OpenCode hardening and log artifacts](https://github.com/Bytefloww1013/ByteMark/blob/e90df19dd71d0f07d391e0127d1b609659514e11/README.md#L149-L151) and [Upgrading within v2: the shell sandbox](https://github.com/Bytefloww1013/ByteMark/blob/e90df19dd71d0f07d391e0127d1b609659514e11/README.md#L215). The sandbox holds no provider key or other secret. It has a read-only runtime, an empty `/tmp`, a private copy of the checkout with credential-free git metadata ([`bytemark/sandbox.py`](https://github.com/Bytefloww1013/ByteMark/blob/e90df19dd71d0f07d391e0127d1b609659514e11/bytemark/sandbox.py#L5) at the same commit), and no network. The per-tool output bound applies to its output.
- The shell is on by default, as the ByteMark Action's `allow-bash: "true"` is. The operator can turn it off. Repo config cannot turn it on after the operator turned it off.
- v1 has no unsandboxed mode. If the sandbox cannot start, the kernel denies the shell for that run with a warning, as the ByteMark Action does.
- The pre-loop test step stays deferred. The model can run tests itself through the shell.

### The sandbox keeps the four safety rules

A review run chose the mechanism below. It compared it with a named operator grant for `exec` that is on by default. A grant relaxes a safety rule, so a grant that is on by default relaxes a rule by default. That breaks invariant 1, the [amendment to #13](https://github.com/Bytefloww1013/ByteMark/issues/13#issuecomment-7639706748) and [ADR-0001](0001-safe-by-default-operator-opt-in.md). The sandbox keeps all four rules, so the shell needs no grant:

- **Read-only tools.** A command writes only to the private copy and to the sandbox's tmpfs mounts (`/tmp` and `/run`, as in the Action). No write reaches the checkout, the repo or GitHub. For the shell, "read-only" means no write outside the sandbox.
- **Secret isolation.** The kernel's secret store passes no provider key or GitHub token into the sandbox. The sandbox's environment starts from a fixed list of non-secret names, and the sandbox cannot see protected paths.
- **Hardened git.** The kernel's git service does not change. The copy's git metadata holds no credentials.
- **Bounded output.** The per-tool output bound applies to the output of every command.

### How the kernel provides the shell

1. The kernel (`review-kernel`) owns the sandbox service. The service sets up the sandbox and spawns bwrap. Setup builds the private copy, the mounts and the environment, checks that no mount shows a protected path, and runs the probe. When building the private copy, setup refuses symlinks at `.git` and anywhere inside copied git metadata, refuses working-tree symlinks that resolve to a protected path or protected file inode, opens regular files with `O_NOFOLLOW | O_NONBLOCK` to check `(dev, ino)` on the open descriptor before copying bytes for raw file copies, and extracts allowlisted Git config keys from a verified 256 KiB-bounded snapshot read from the same checked descriptor after confirming the source config does not alias any independently protected path. The built-in `shell` Tool reaches the service only through a handle in its `ToolCtx`. The handle's trait lives in `plugin-api`, so invariant 3 holds.
2. The `shell` manifest declares the effect `sandboxed-exec`. The kernel accepts it only from the plugin that the binary crate's registry lists as the built-in `shell`, and only when sandbox setup passed. Any other plugin that declares it fails to load. `exec` and `net` stay refused, and no v1 grant allows them.
3. If any setup step fails, the kernel does not load the `shell` Tool for that run, records the shell as denied by a sandbox setup failure, and logs a warning. A failed private copy or a mount that would show a protected path counts the same as a failed probe, as in [`bytemark/sandbox.py`](https://github.com/Bytefloww1013/ByteMark/blob/e90df19dd71d0f07d391e0127d1b609659514e11/bytemark/sandbox.py#L608-L617) at `e90df19`. The review runs without the shell. Nothing falls back to a shell outside the sandbox.
4. An operator disable wins over a repo enable. Repo config can disable `shell`, but it cannot enable `shell` again. A repo disable denies the shell for the run, and the kernel records repo config as the reason (item 5). The switch only tightens, so it is not a grant and logs no grant warning. Repo config stays data only (invariant 9), and it cannot widen what the operator set. The [#48 decision](https://github.com/Bytefloww1013/ByteMark/issues/48#issuecomment-7641195445) took option A, under which "a disable from any layer wins over an enable from a later one". The mechanism needs no new key, because each plugin kind has an enable set and a disable set. In the #48 sketch's names, `plugins.tools.disable: [shell]` in the operator layer turns the shell off. Those names are a sketch. The build ticket fixes the exact key names when it commits the config schema, and it adds `shell` to the built-in tools that are on by default. In the ByteMark Action, `allow-bash: "false"` maps to that operator-layer disable.
5. The kernel records the run's shell state and passes it to sinks. The state is on, or denied with one of three reasons: the operator turned the shell off, repo config turned it off, or sandbox setup failed (item 3). A run where repo config turned the shell off is a shell-denied run, and its recorded reason says repo config. A sink never takes the shell state from the model's output. [#49](https://github.com/Bytefloww1013/ByteMark/issues/49) decides how the result carries that state. The `json-file` sink writes it beside `schema_version`, and the build ticket names the key. #49 also gives all three denied cases the same floor ([decision](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7641549312), [repo-config case](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7642008085)). An unproven safety fact on a `one-way-door` change floors Merge Risk at 3, not 4.

### Remaining limits of the private workspace copy

- **Concurrent host-side TOCTOU:** opening regular files with `O_NOFOLLOW` and checking `fstat` on the open descriptor closes symlink-swap races on individual raw file copies and verified-snapshot Git config extraction, but another trusted process running on the host concurrently with setup can still swap directories during traversal or link a protected file after the protected-directory inode scan. The threat model assumes workflow steps before the harness are trusted and only the sandboxed shell runs untrusted PR code.
- **Filesystem inode identity and scan bounds:** hard-link detection depends on Unix `(dev, ino)` and `nlink` metadata. Filesystems without stable inode identity (and non-Unix hosts, where the bwrap sandbox is already unavailable) do not provide inode-based hard-link matching. Lazy scanning of protected directories is bounded by an entry cap and the run deadline so a large local `HOME` cannot stall setup; if protected-directory enumeration cannot complete (for example due to unreadable directories, stat errors, or hitting the entry cap), setup fails closed and refuses the copy rather than authorizing it.

### What the shell means for a review

- The shell runs PR code inside the sandbox by design. FF-0003-6 covers the kernel's git service, not the shell.
- The sandbox has no network. Dependencies that tests need come from trusted steps before the review.
- "No unsandboxed mode" is v1 scope, not a lock. A later unsandboxed mode would be a named operator grant with its warning, added by an amendment to #13, as ADR-0001 expects.
- The #12 spec decides three open points: whether the environment allowlist grant reaches the sandbox, which step installs bwrap on the runner, and the time limit for one command.

The amendment changes the Status line, the last two sentences of invariant 1, invariant 6, the test-step bullet under Decision, connascence row 3, Information hiding, Dependency direction, the positive item on repo owners and the S4 item under Consequences, Reversibility, FF-0003-1, FF-0003-6 and Revisit when. It adds connascence rows 12 and 13, four costs under Consequences, FF-0003-10 to FF-0003-12 and the placement sentence below the fitness functions table. It also qualifies the chosen option's Pros cell and the repo-supplied code item under Consequences. Invariants 2 to 5 and 7 to 9, the rest of the options table, and FF-0003-2 to FF-0003-5 and FF-0003-7 to FF-0003-9 do not change. The maintainer decided the shell and its defaults, and the floor for a run where repo config turned the shell off. The review run chose the mechanism.

## Amendment 2026-12-14: kernel-owned ripgrep search for the grep tool

On 2026-12-14, [#108](https://github.com/Bytefloww1013/ByteMark/issues/108) changed the built-in `grep` tool from an in-process `grep-searcher`/`grep-regex` loop to the `rg` (ripgrep) binary so reviews use ripgrep's native walker, ignore handling, and CLI flags. This amendment records the kernel boundary for that change. It changes no safety default, adds no operator grant, and adds no effect to any manifest.

### Why `grep` runs a kernel-owned `rg` process

The `grep` Tool stays a plugin behind the `Tool` trait. It validates model arguments and formats results, and it never spawns a process: `plugin-grep` still depends on `plugin-api` only and declares no effect (`EFFECTS` stays empty). `FF-0003-2` and `FF-0003-3` are unchanged. The process spawn lives in `review-kernel`'s hardened search service, `HeadSearch`, exposed to plugins through a new typed `plugin_api::TextSearch` handle on `ToolCtx`, in the same shape as `RepoFiles`, `RepoHistory` and `SandboxExec`.

The kernel injects the search handle only into the `ToolCtx` of the built-in plugin with id `grep`. Every other built-in tool, and a declarative plugin that reuses the id, gets `None`. This follows connascence row 14 and the same identity check as `shell` in connascence row 12.

### Why this is not an `Effect::Exec` declaration

Invariant 6 refuses `Effect::Exec` for every plugin in v1 and no v1 grant allows it. Declaring `exec` for `grep` would either refuse the tool at load or need a new blanket grant, and it would misdescribe the capability: `grep` chooses none of the program, arguments, environment, working directory, target tree, or limits. The `TextSearch` capability is strictly narrower than `exec`:

- the program is resolved once by the kernel from an absolute `PATH` directory outside the repository, mirroring `find_git` in `review-kernel`: empty or relative entries and entries or symlinks that enter the repository are dropped, so a repository cannot plant or redirect `rg`;
- the plugin passes only typed fields (`pattern`, validated `path`, validated `glob`, `case_insensitive`, `fixed_strings`, `max_matches`, output cap); it cannot pass raw flags;
- the kernel runs `rg` over a private temp snapshot of the pinned PR head tree built through the hardened `RepoFiles` handle: regular files only, so symbolic links, submodules, binary files and oversized blobs are skipped, and the working tree, repository config, hooks and filters are never read;
- the kernel always passes the fixed read-only flags `--no-config`, `--no-follow`, `--no-pre`, `--no-search-zip`, `--no-binary`, `--color=never`, `--no-heading`, `--with-filename`, `--line-number`, `--null`, `--hidden`, `--no-ignore`, `--sort=path`, then only validated `--fixed-strings`, `--ignore-case` and `--glob=<value>` when requested, and always `--` before the pattern and path; no raw, `--pre`, `--search-zip`, or `--unrestricted` flag can be passed;
- the child starts with `env_clear()`, a sanitized `PATH` outside the repository, `LC_ALL=C`, `RIPGREP_CONFIG_PATH=/dev/null`, and no held secret; `--no-config` also stops any `.ripgreprc` or `RIPGREP_CONFIG_PATH` preprocessor, and `--no-follow` plus the snapshot block symlink escapes;
- a missing `rg` binary is an explicit structured `grep` tool error (`SearchError::Unavailable`), and the review continues; nothing falls back to per-file in-process search or to any repo-supplied binary.

`FF-0003-1` keeps its rule: no built-in tool declares `write`, `exec` or `net`, no v1 grant allows `exec` or `net`, and only the built-in `shell` tool declares `sandboxed-exec`. Only the built-in `grep` tool receives the kernel search handle, and `grep` itself declares no effect. No other built-in tool gains `Exec`, `Write` or `Net`.

### Bounds and redaction

The kernel enforces the match cap (default 50, maximum 200), an output-byte cap clamped to the smaller of the tool's effective bound and the kernel ceiling, and a 10-second timeout that kills the process group. Standard output and standard error are read with `Secrets::capture_read_cap` and finalized with `Secrets::finalize_bounded_bytes`, including the #83 lookahead rule for a secret cut by a byte cap and the incomplete-stream rule on timeout, before any result or error reaches the plugin. The snapshot is built through the secret-redacting `RepoFiles` handle, so file contents are redacted before `rg` sees them, and path names and error text are redacted by the output finalization.

### What changes

This amendment adds the `TextSearch` handle to `plugin-api`, the `HeadSearch` service in `review-kernel`, and the search handle wiring for built-in `grep`. It changes the `FF-0003-1` row to mention the grep handle check, adds connascence row 14, and updates `docs/harness-v1-spec.md`, `README.md`, `action.yml`, `AGENTS.md` and CI to document or provide `rg`. The earlier invariants, the shell amendment, and `FF-0003-2`, `FF-0003-3`, `FF-0003-6` and `FF-0003-10` to `FF-0003-12` stay unchanged.

### Remaining limit

`rg` runs as a direct kernel child process rather than inside bwrap. It is an allowlisted runner binary outside the repository, runs with a clean secret-free environment, reads only a redacted pinned-HEAD snapshot, cannot spawn a preprocessor or other command, and receives no model-chosen flags. The threat model trusts runner-installed binaries such as `git` and `rg`; a repository cannot replace or configure them.

## Amendment 2026-12-15: kernel-owned scan results handle and mount

On 2026-12-15, [#131](https://github.com/Bytefloww1013/ByteMark/issues/131) forwarded precomputed scan results into harness reviews. The ByteMark Action runs bundled scans before the harness starts and forwards bounded scan metadata and the isolated skills root to the harness. This amendment records the handle and sandbox boundaries for that change. It changes no safety default, adds no operator grant, and adds no effect to any manifest.

### Why `scan-read` gets a handle from the kernel

`scan-read` stays a built-in `Tool` plugin behind the `Tool` trait. It validates model arguments and formats line-numbered pages, and it never reads the host filesystem itself: `plugin-scan-read` depends on `plugin-api` only and declares no effect. `review-kernel` owns the read path in `ScanStore`, exposed through a new typed `plugin_api::ScanFiles` handle on `ToolCtx`, in the same shape as `TextSearch`, `RepoFiles`, `RepoHistory` and `SandboxExec`.

The kernel injects the scan handle only into the `ToolCtx` of the built-in plugin with id `scan-read`. Every other built-in tool, and a declarative plugin that reuses the id, gets `None`. This follows connascence row 15 and the same identity check as `shell` in row 12 and `grep` in row 14. `harness/crates/review-kernel/tests/host.rs::only_built_in_scan_read_receives_scan_files_handle` checks both halves.

`ScanStore` resolves every requested path to `<skill>/scan-results/<scan>.ndjson`, opens each directory component with `O_PATH | O_NOFOLLOW | O_DIRECTORY` and the file with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, checks the opened descriptor is a regular file no larger than 256 KiB, and redacts secrets before returning text. The path resolution accepts symlinks in parent components outside the checkout, so a relocated `RUNNER_TEMP` works, but refuses a symlink at the final scan directory, a symlink inside the skills root, and any path that resolves into the reviewed checkout.

### The read-only mount of the isolated skills root

Under `engine: harness`, the mount source is the isolated skills root at `<ISOLATED_HOME>/.config/opencode/skills`. The root holds only the routed bundled skills, copied without their `scans/` folders, and the `scan-results/*.ndjson` files published by the Action. It holds no provider token, GitHub token, auth file, or other content from the isolated home. The sandbox mounts it read-only at the same host path, so a shell command can read the files named in the scan summary but cannot write them. `SandboxConfig.trusted_skills_dir` and `build_bwrap_args_with_skills_root` carry the path.

The mount source sits under `RUNNER_TEMP`, a protected category under `FF-0003-10`. This amendment approves that one resolved directory as an exception. The sandbox still cannot see `RUNNER_TEMP` apart from this approved read-only directory, and `check_mount_sources` refuses any path that resolves inside the reviewed checkout.

### What changes

This amendment adds the `ScanFiles` handle to `plugin-api`, the `ScanStore` service and scan metadata parsing to `review-kernel`, the built-in `scan-read` tool, the scan context wiring in the host and prompt, and the read-only skills-root mount in the sandbox. It changes the `FF-0003-1` row to mention the scan handle check, adds connascence row 15, and updates `docs/harness-v1-spec.md` and `README.md`. The earlier invariants, the shell and grep amendments, and `FF-0003-2` to `FF-0003-12` stay unchanged.

## Amendment 2026-12-15: Action-provisioned `rg` and bounded snapshots

On 2026-12-15, [#133](https://github.com/Bytefloww1013/ByteMark/issues/133) fixed `grep` availability on GitHub-hosted Ubuntu runners and removed the snapshot limits of 500 files and 16 MiB. It adds a bounded partial snapshot and an explicit total byte budget. It changes no safety default, operator grant, effect or fitness function.

- **Runner provisioning.** Under `engine: harness`, the Action runs the `ensure-rg` dispatch step, which calls `sandbox.ensure_ripgrep`. The helper uses the same gate and command shape as bubblewrap provisioning. It calls `can_provision` (GitHub-hosted with passwordless sudo) before the `sudo -n apt-get` branch, keeps a root `apt-get` branch for container jobs, and resolves `apt-get` and `sudo` through the fixed `PATH` of `_quiet_run` with the noninteractive environment. `install_ripgrep` shares one 300-second deadline across its install, update and install calls, and each call gets the time that remains. It installs `ripgrep` when `rg` is missing or when every `rg` on `PATH` sits outside the directories the shell sandbox mounts (`/usr`, `/bin`, or the runner tool cache). When `apt-get update` fails, the helper still checks the final result and the step emits the same clear `::error::` line. When `PATH` holds an absolute `rg` outside the checkout but no mount-visible one, and no install runs, the step warns that the sandboxed shell cannot see `rg` and exits 0. It exits 1 only when `PATH` holds no usable `rg`. A self-hosted runner that does not run as root is probed only. A job running as root installs `ripgrep` with `apt-get` on any runner. A self-hosted job that does not run as root with no usable `rg` now fails before the review instead of returning a structured `grep` error during it.
- **CI probe.** A `probe-rg` job in `.github/workflows/ci.yml` runs on `ubuntu-latest` and `ubuntu-24.04` with a 20-minute timeout. It uses the shared harness selector and runs its build and probe steps only when the selector reports `run == 'true'`. It builds `bytemark-review` with `test-provider`, runs `.github/scripts/probe_rg.py`, and records `command -v rg` outside and inside the Rust shell sandbox that the harness uses under `engine: harness`, both before and after `ensure_ripgrep`. The probe fails when the sandbox cannot start or `rg` is missing inside it, appends the last 300 characters of the binary's stderr on a failure after the binary runs, and writes the output to the step log and job summary.
- **Bounded partial snapshots.** `HeadSearch` no longer stops building a snapshot at 500 files or 16 MiB. It reads candidates in chunks of at most 256 files or 32 MiB and writes each chunk before reading the next, so memory stays bounded by one chunk. Each snapshot has a 512 MiB total byte budget and a 10-second timeout that reserves a quarter of the budget for `rg`. When the time or byte limit stops the build, the snapshot keeps the files already written and searches them, then reports `scan_capped` with the reason and `files_scanned`, which counts files written or sniffed. An empty snapshot returns an empty result with the cap note without starting `rg`. The cache holds at most four scopes and 512 MiB of snapshots, evicts scoped snapshots before the whole-repository snapshot, and uses up to 1 GiB of disk with the snapshot under construction. Failed and empty snapshots are not cached. Secret redaction, symlink and repo-planted binary protection, and the `FF-0003-1`, `FF-0003-2`, `FF-0003-3`, `FF-0003-10` and `FF-0003-11` checks stay unchanged.

When the harness binary runs without `rg` on `PATH` (for example outside the Action), `grep` still returns the structured `SearchError::Unavailable` error and the review continues.

## Amendment 2026-12-15: a read-only mount for the bundled skills directory

On 2026-12-15, [#130](https://github.com/Bytefloww1013/ByteMark/issues/130) added a read-only mount for the trusted Action bundle's `skills/` directory so a bundled skill script such as `skills/docs-drift-review/scripts/quote_check.py` can run inside the shell sandbox. Skill text resolves `<this-skill-dir>` to the skill directory, so the script is unreachable inside the sandbox without that mount. The resolver rewrites `<this-skill-dir>/scan-results/<scan>.ndjson` to the relative `<skill>/scan-results/<scan>.ndjson` path that the scan summary and `scan-read` use.

The mount keeps the four safety rules. It goes through `check_mount_sources`, and the approved mount sources include the bundled skills directory only when it is a resolved real directory outside the checkout, outside `RUNNER_TEMP`, and outside every harness private path. A symlinked path is refused. The mount uses `--ro-bind` with the same source and destination, so a command cannot write to the mounted directory and the host bundle stays unchanged. The path comes from the trusted bundle that the binary loads, never from repo config or pull request content. A bundle loaded from the base commit has no on-disk skills root and adds no mount. When the binary finds the bundled skills directory inside `RUNNER_TEMP` or a harness private path, it skips the mount and prints one warning when it builds a sandbox configuration, saying that bundled skill scripts such as `quote_check.py` cannot run in the shell. The kernel still refuses such a directory when the configuration names it directly. The mount adds no operator grant and no plugin effect. In `SandboxConfig`, the field is `bundled_skills_dir` and the builder is `with_bundled_skills_dir`.

The FF-0003-10 CI step runs `ff_0003_10_bundled_skills_mount_runs_quote_check_and_denies_writes` with real bwrap. The test runs `quote_check.py` through the mount and checks that a write to the mounted copy fails.

This amendment records this mount. It changes no earlier invariant, no connascence row, and no fitness function.

## Amendment 2026-12-21: shared leaf crates

On 2026-12-21 the maintainer [decided on #223](https://github.com/Bytefloww1013/ByteMark/issues/223#issuecomment-7926801931) that plugin crates may share a leaf crate that holds no plugin code. The first case is the tree-sitter parser of the `outline` tool. The planned `code-graph` tool (#205) needs the same parser, and invariant 3 let a plugin crate depend on `plugin-api` only. This amendment changes no safety default, adds no operator grant, and adds no effect to any manifest.

### What a shared leaf crate is

A crate under `harness/crates/shared/` is a shared leaf crate, in the same way that a crate under `harness/crates/plugins/` is a plugin crate. It holds code that plugins share, and no plugin code:

- It depends on no in-repo crate other than another shared leaf crate, so not on a plugin crate, `review-kernel` or `plugin-api`. Without `plugin-api` it cannot implement a plugin trait, so it declares no tool.
- It does no I/O. A plugin passes it data and gets data back.
- A plugin crate still never depends on another plugin crate.

The first shared leaf crate is `shared-syntax`, at `harness/crates/shared/syntax`. It holds the parser that was `harness/crates/plugins/outline/src/syntax.rs`, and it exports only what `outline` needs. `plugin-outline` depends on it and forwards its grammar features. The output of the `outline` tool does not change.

Cargo merges the features of `shared-syntax` across one build. A grammar that one plugin turns on is there for every plugin in the build that uses the crate, so a plugin cannot leave out a grammar that another plugin turns on. A build leaves a grammar out only when no crate in it turns that grammar on. Connascence row 16 records this coupling.

### What the crate-graph check enforces

`harness/scripts/check_crate_graph.py` reads `cargo metadata` with every feature on. An in-repo crate is any crate without a registry or git source, whether or not it is a workspace member. A crate whose `Cargo.toml` sits in a folder at any depth under `harness/crates/plugins/` is a plugin crate. One under `harness/crates/shared/` is a shared leaf crate. `harness/scripts/check_kernel_review_label.py` uses the same rule.

The check reports these dependencies, direct or through other crates, and prints the dependency chain of each:

- FF-0003-2: a plugin crate that reaches an in-repo crate other than `plugin-api` and shared leaf crates. The message names `review-kernel` or another plugin crate when that is the crate reached.
- FF-0003-2: a shared leaf crate that reaches an in-repo crate that is not a shared leaf crate. The message names a plugin crate, `review-kernel` or `plugin-api` when that is the crate reached.
- FF-0003-2: `review-kernel` that reaches a plugin crate.
- FF-0003-3: `review-core` or a shared leaf crate that reaches `reqwest`, `ureq`, `hyper`, `tokio`, `gix`, `git2` or `octocrab`.

In each chain, the check reports the edge into the first in-repo crate that breaks a rule. It reports that edge once, however many crates reach it, and does not report the crates behind it. A plugin crate's chain stops at a shared leaf crate, because the check tests each shared leaf crate on its own.

A crate's own normal, build and dev-dependencies count. For the crates it reaches, normal and build dependencies count, and dev-dependencies do not, because Cargo does not build them for it. The check used the same rule before #223. A workspace with no shared leaf crate passes.

The check reads only the dependency graph. It cannot see a call to `std::fs`, `std::net` or `std::process`. When this amendment was accepted, no lint or test looked for one, so review alone kept such calls out of a shared leaf crate. Since the [2026-12-22 amendment](#amendment-2026-12-22-rules-for-shared-leaf-crates), clippy looks for them.

### What changes

This amendment changes the Status line, the Scope line, invariant 3, Dependency direction, FF-0003-2, FF-0003-3 and the FF-0003-2 and FF-0003-3 item under Implementation status. It adds connascence row 16. It also updates `docs/harness-v1-spec.md`, `docs/verification.md` and `AGENTS.md`. Invariants 1, 2 and 4 to 9, connascence rows 1 to 15 and the other fitness functions do not change. The maintainer decided the rule.

## Amendment 2026-12-22: rules for shared leaf crates

On 2026-12-22 the maintainer accepted both suggested answers on [#232](https://github.com/Bytefloww1013/ByteMark/issues/232). The first says that the kernel uses no shared leaf crate. The second says what a crate needs to go into `harness/crates/shared/`. The same issue adds a check for I/O calls and a check for git sources. This amendment changes no safety default, adds no operator grant, and adds no effect to any manifest.

### The kernel uses no shared leaf crate

`review-kernel` and `review-core` may not use a shared leaf crate, directly or through another crate, until a real case exists. The maintainer's decision has two reasons:

- The `kernel-reviewed` label check (FF-0003-9) looks only at the `harness/crates/review-kernel/` folder. A kernel change made in a shared leaf crate would skip that review.
- Cargo merges features across a build. A plugin crate could turn on a feature that changes code compiled into the kernel.

`review-core` depends on `plugin-api`, so the rule also stops `plugin-api` from using a shared leaf crate, except as a dev-dependency.

### What a crate needs to go into `shared/`

A crate goes into `harness/crates/shared/` only when it meets all of these conditions:

1. It has one named purpose. `shared-syntax` parses one source file and lists its symbols. A general helper crate has no such purpose.
2. At least one plugin crate uses it, directly or through another shared leaf crate. A plugin crate's dev-dependency counts as a use.
3. It has no mutable global state. With such state, one plugin could change what another plugin gets. A cache that is written once from constants is not mutable global state, so `shared-syntax` may keep its compiled queries in `OnceLock` statics.

The crate-graph check enforces the second condition. A reviewer checks the first and the third, because no cheap script can decide them reliably.

### What CI enforces

`harness/scripts/check_crate_graph.py` also reports these cases under FF-0003-2. Each kind of dependency counts as the [2026-12-21 amendment](#what-the-crate-graph-check-enforces) says.

- A plugin crate, a shared leaf crate, `review-kernel` or `review-core` that reaches a crate with a git source. The check takes such a crate for an outside crate, so without this rule a plugin crate could depend on `review-kernel`, or the kernel on a shared leaf crate, through the git URL of this repository.
- `review-kernel` or `review-core` that reaches a shared leaf crate.
- A shared leaf crate that no plugin crate uses.

FF-0003-3 now covers I/O calls too. Clippy fails when `review-core` or a crate under `harness/crates/shared/` uses a function, type or trait of `std::fs`, `std::net` or `std::process`. For each crate, clippy looks for a configuration file in the crate's folder and then in each folder above it, and reads only the first one it finds. `harness/crates/shared/clippy.toml` therefore covers every shared leaf crate, a new one included. `harness/crates/review-core/clippy.toml` is a symbolic link to it. No other crate gets the rule. A test fails when a second configuration file under `harness/crates/shared/` would replace the first one.

The clippy step of the `harness` job and of `scripts/verify.sh` runs the rule on libraries, tests and build scripts. Tests need no exception, because a caller passes these crates their data. Build scripts need none either, because a build script that reads files or starts a process makes the build depend on the computer it runs on.

The rule covers whole modules, so it also refuses types that do no I/O, such as `std::net::IpAddr`. The one item it allows is `std::process::ExitCode`, because the `main` function that rustc generates for unit tests returns it.

### What a reviewer still checks

Clippy does not report these cases in `review-core` or in a shared leaf crate:

- I/O outside the three modules: methods of `std::path::Path` such as `exists`, `std::io::stdin`, `println!`, `std::env`, and the items under `std::os`, such as `UnixStream`.
- I/O inside a crate from a registry, apart from the crates that FF-0003-3 names.
- Code that is compiled only for another platform, or only when a feature is off.
- Code that clippy is told to skip. That is an `allow` attribute or a `[lints]` entry in `Cargo.toml` for `clippy::disallowed_methods`, `clippy::disallowed_types` or a group that holds them (`clippy::style`, `clippy::all`, `warnings`), `#[cfg(not(clippy))]`, and a build script that sets `CLIPPY_CONF_DIR`. No crate has one today.
- Doctests.
- A function or type that a Rust version after 1.100 adds, until someone adds it to `harness/crates/shared/clippy.toml`.
- A crate that the workspace manifest excludes. The crate-graph check still covers it.

### What changes

This amendment changes the Status line, invariant 3, Dependency direction, FF-0003-2, FF-0003-3, the last paragraph of [What the crate-graph check enforces](#what-the-crate-graph-check-enforces) and the FF-0003-2 and FF-0003-3 item under Implementation status. It also updates `docs/verification.md`. The other invariants, the connascence rows and the other fitness functions do not change.

## Implementation status

This section tracks which fitness functions run. It changes no decision above.

- **FF-0003-2 and FF-0003-3** run since #57 in the `harness` job through `harness/scripts/check_crate_graph.py`, which reads `cargo metadata`. `tests/test_harness_crate_graph.py` plants each forbidden edge in a copy of the workspace. Since #223, FF-0003-2 checks plugin crates and the shared leaf crates under `harness/crates/shared/` against the lists of allowed in-repo crates in the [amendment](#what-the-crate-graph-check-enforces), and FF-0003-3 also checks shared leaf crates. Since #232, FF-0003-2 also checks for git sources, for a kernel crate that uses a shared leaf crate and for a shared leaf crate that no plugin crate uses, and FF-0003-3 has a clippy rule for I/O calls ([amendment](#amendment-2026-12-22-rules-for-shared-leaf-crates)). `tests/test_harness_crate_graph.py` plants an I/O call of each kind in a copy of the workspace.
- **FF-0003-12** has its manifest half since #57. `harness/crates/review-kernel/tests/host.rs` loads a declarative fixture plugin that declares `sandboxed-exec` and checks that the error names the effect. No sandbox service exists yet, so the kernel refuses every `sandboxed-exec` declaration. The `ToolCtx` half starts with the `shell` Tool.
- **FF-0003-1 grep handle check** runs since #108: `harness/crates/review-kernel/tests/host.rs` asserts that only the built-in `grep` tool receives `ctx.search()`, while every other built-in tool and any declarative plugin named `"grep"` receive `None`. `harness/crates/review-kernel/tests/search.rs` and `harness/crates/bytemark-review/tests/tools.rs` cover the hardened `rg` boundary.
- **FF-0003-1 scan handle check** runs since #131: `harness/crates/review-kernel/tests/host.rs` asserts that only the built-in `scan-read` tool receives `ctx.scan_files()`, while other built-in tools and any declarative plugin named `"scan-read"` receive `None`. `harness/crates/review-kernel/src/scan.rs` and `harness/crates/bytemark-review/tests/scan_results.rs` cover the read path and prompt summary.
- The other checks start with the code they guard.
