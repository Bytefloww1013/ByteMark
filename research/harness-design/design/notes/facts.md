# Facts check: Rust code-review harness design review

- Checked on: 2026-12-10 (all items, unless a line says otherwise)
- Scope: facts only, no design recommendations. Text in quotes is the source's own words.
- Evidence labels: **primary** = source code at a commit SHA, crates.io API, official docs (or the docs source repo at a SHA). **secondary** = third-party READMEs, blogs, search summaries.
- Every link and number below is primary unless its bullet says secondary. A project's own README counts as primary for that project; a README of a different project counts as secondary.

## Methods (commands behind every number)

- M1, crate metadata, one call per crate:
  - `curl -s -H "User-Agent: research-script" https://crates.io/api/v1/crates/<name> -o <name>.json`
- M2, the numbers: max_stable_version, its created_at, license, repository, and the count of versions with `created_at >= 2025-12-10T00:00:00Z` (the 12-month window; the count includes pre-releases and backport patches):
  - `python3 -I -c "import json,sys,datetime as D; d=json.load(open(sys.argv[1])); c=d['crate']; v=[x for x in d['versions'] if x['num']==c['max_stable_version']][0]; cut=D.datetime(2025,12,10,tzinfo=D.timezone.utc); n=sum(D.datetime.fromisoformat(x['created_at'].replace('Z','+00:00'))>=cut for x in d['versions']); print(c['max_stable_version'], v['created_at'][:10], n, v['license'], c['repository'])" <name>.json`
  - Test run of this one-liner on 2026-12-10 gives 94 (wasmtime), 0 (wiremock), 1 (tracing), the same as the counts in this file.
  - The count does not filter out yanked versions.
- M3, repo state: `gh api repos/<o>/<r> --jq '[.archived,.pushed_at,.license.spdx_id]|@tsv'`
- M4, dependencies of a version: `curl -s -H "User-Agent: research-script" https://crates.io/api/v1/crates/<name>/<ver>/dependencies`
- M5, features of a version: `curl -s -H "User-Agent: research-script" https://crates.io/api/v1/crates/<name>/<ver>` then read `.version.features`
- M6, RustSec: `gh api "repos/rustsec/advisory-db/contents/crates/<crate>?ref=b6bd079d7ce4e1ea314929f0f34728f9a4bef488" --jq '.[].name'`
- "Maintained" criterion used below: repo not archived AND at least one crates.io release in the 12-month window. Where it fails, the dates are given instead of yes/no.

## A. YAML and config in Rust

### A1. serde_yaml and the alternatives

- **serde_yaml (dtolnay)**: status **confirmed** (deprecated and archived)
  - max_stable_version `0.9.34+deprecated`, created 2024-03-25; 0 versions in 12 months (M1, M2). License MIT OR Apache-2.0.
  - Repo dtolnay/serde-yaml: archived=true, pushed_at 2024-03-25 (M3).
  - README: "_(This project is no longer maintained.)_" — primary: https://github.com/dtolnay/serde-yaml/blob/2009506d33767dfc88e979d6bc0d53d09f941c94/README.md#L9-L10
  - Its C-port backend `unsafe-libyaml` (dtolnay): 0.2.11, updated 2024-03-17; repo archived=true (M1, M3).
  - RustSec: only RUSTSEC-2018-0005 (fixed in >= 0.8.4); no unmaintained advisory (M6).
- **serde_yaml_ng**: status **corrected** (fork exists; no release in 12 months)
  - 0.10.0, created 2024-05-26; 0 versions in 12 months; license MIT; repo acatton/serde-yaml-ng archived=false, pushed_at 2025-09-14 (M1–M3). Fails the "maintained" criterion.
  - Depends on `unsafe-libyaml ^0.2.11`, whose repo is archived (M4).
  - README: a fork of dtolnay's last commit, YAML 1.1 only — primary: https://github.com/acatton/serde-yaml-ng/blob/3628102977f3ec9e02b95ef32fcec30b3df91390/README.md
- **serde_norway**: status **corrected** (fork exists; no release in 12 months)
  - 0.9.42, created 2024-12-21; 0 versions in 12 months; license MIT OR Apache-2.0; repo cafkafk/serde-norway archived=false, pushed_at 2025-08-04 (M1–M3). Fails the "maintained" criterion.
  - Depends on `unsafe-libyaml-norway ^0.2.13` (0.2.15, updated 2024-12-21) (M4, M1).
- **serde-saphyr**: status **confirmed** (maintained, serde-compatible); premise **corrected** on its relation to saphyr
  - 3.0.0, created 2026-12-06; 33 versions in 12 months; license MIT OR Apache-2.0; repo bourumir-wyngs/serde-saphyr archived=false, pushed_at 2026-12-10 (M1–M3).
  - Built on `granit-parser` (same author; 3.0.1, 2026-12-06; 22 versions in 12 months), not on saphyr. README: "It is also not part of the saphyr project … granit-parser it's currently using is the fork of Saphyr parser." README: "The library build is configured to deny `unsafe` code. This does not extend to transitive dependencies." Primary: https://github.com/bourumir-wyngs/serde-saphyr/blob/01a7478c2f85dce774ee6a1dd45fba3a4b705e96/README.md#L20-L24 and #L64 ; Cargo.toml https://github.com/bourumir-wyngs/serde-saphyr/blob/01a7478c2f85dce774ee6a1dd45fba3a4b705e96/Cargo.toml#L16-L46
  - Has optional `figment ^0.10` and `figment2 ^0.11` integrations (M4).
- **saphyr**: status **corrected** (maintained YAML 1.2 library, but NOT serde-compatible)
  - 0.4.1, created 2026-11-25; 19 versions in 12 months; license MIT OR Apache-2.0; repo saphyr-rs/saphyr archived=false, pushed_at 2026-12-08 (M1–M3).
  - Dependencies have no serde (`hashlink, ordered-float, saphyr-parser, thiserror, encoding_rs`) (M4). `saphyr-serde` on crates.io is a 0.0.0 placeholder, description "tmp", 2024-04-02 (M1).
- **serde_yml**: status **confirmed** (unsound advisory exists; repo archived; now a deprecated shim)
  - RUSTSEC-2025-0068, dated 2025-09-11, `informational = "unsound"`, `patched = []`, title "serde_yml crate is unsound and unmaintained"; also GHSA-hhw4-xg65-fp2x. Primary: https://github.com/rustsec/advisory-db/blob/b6bd079d7ce4e1ea314929f0f34728f9a4bef488/crates/serde_yml/RUSTSEC-2025-0068.md
  - Advisory's own "Recommended alternatives": `serde_norway`, `serde_yaml_ng`; "Incomplete pure Rust alternatives": `serde_yaml2`, `yaml-peg` (advisory wording, dated 2025-09; see the release dates above).
  - Companion RUSTSEC-2025-0067 for its backend `libyml` (unsound, `patched = []`).
  - 0.0.13, created 2026-05-27; 1 version in 12 months; repo sebastienrousseau/serde_yml archived=true, pushed_at 2026-05-28 (M1–M3).
  - crates.io description: "DEPRECATED — `serde_yml` is unmaintained. This release is a thin compatibility shim that forwards every call to `noyalib`". Depends on `noyalib ^0.0.5` (M4).
  - Conflict, not resolved: the README claims "Security: RUSTSEC-2025-0068 fixed in 0.0.13" (maintainer's own claim, secondary-weight), while the advisory at the pinned SHA still lists `patched = []` (primary). README: https://github.com/sebastienrousseau/serde_yml/blob/5caeeec0512296f985135502d36cd08e8ffb23d1/README.md
- Additional crates found while checking (not in the original list):
  - **yaml_serde** ("serde_yaml maintained by The YAML Organization"): 0.10.7, created 2026-08-18; 7 versions in 12 months; MIT OR Apache-2.0; repo yaml/yaml-serde archived=false, pushed_at 2026-08-18; depends on `libyaml-rs ^0.3` (M1–M4). README: "This is the actively maintained fork of …" and supports `serde_yaml = { package = "yaml_serde", version = "0.10" }` — primary: https://github.com/yaml/yaml-serde/blob/22a7009e918620b523ea06e54ca75275eabe8027/README.md#L9-L45 . rmcp 3.13.0 uses it as an optional dep (M4).
  - **noyalib** (serde_yml author, target of the shim): 0.0.65, 2026-12-08, 62 versions in 12 months, MIT OR Apache-2.0 (M1, M2).
  - **serde_yaml2**: 0.1.3, 2025-05-12, 0 versions in 12 months (M1, M2).

### A2. figment and config

- **figment**: layered support **confirmed**; "maintained" **corrected** (active repo, no release)
  - 0.10.19, created 2024-05-17; 0 versions in 12 months; MIT OR Apache-2.0; repo SergioBenitez/Figment archived=false, pushed_at 2026-11-21 (M1–M3).
  - Features: `env, json, parse-value, test, yaml` (M5). The `yaml` feature depends on deprecated `serde_yaml ^0.9` (M4).
  - Unreleased on main: commit "Use 'serde-saphyr' for YAML. Closes #129." dated 2026-11-20 — https://github.com/SergioBenitez/Figment/commit/fbe628edf6 (primary; `gh api "repos/SergioBenitez/Figment/commits?per_page=5"`).
  - Layering, file + env: `.merge(Toml::file("Cargo.toml")).merge(Env::prefixed("CARGO_"))…join(Json::file(...))` — primary: https://github.com/SergioBenitez/Figment/blob/02d975d151fb1a9d132d98273401ebd5c623e0a9/README.md#L34-L37
  - Fork **figment2** ("Remaintained fork of figment"): 0.11.5, 2026-04-20, 2 versions in 12 months (M1, M2).
- **config (config-rs)**: status **confirmed** (maintained, layered)
  - 0.15.27, created 2026-09-30; 8 versions in 12 months; MIT OR Apache-2.0; repo rust-cli/config-rs archived=false, pushed_at 2026-12-01 (M1–M3).
  - Features include `yaml` (via `yaml-rust2 ^0.11`), `toml`, `json`, `json5`, `ini`, `ron`, `corn` (M4, M5).
  - README: "Layered configuration system for Rust applications"; "Read from JSON, TOML, YAML, INI, RON, JSON5, CORN files"; "Read from environment" — primary: https://github.com/rust-cli/config-rs/blob/6a2736b7195bae9e5c2bde58cca97bef6910734e/README.md#L3-L14

### A3. schemars

- Status **confirmed**.
- 1.2.3, created 2026-10-12; 4 versions in 12 months; license MIT; repo GREsau/schemars archived=false, pushed_at 2026-10-12 (M1–M3).
- Generates JSON Schema with `#[derive(JsonSchema)]` + `schema_for!`, and reads `#[serde(...)]` attributes "and adjust[s] the generated schema accordingly" — primary: https://github.com/GREsau/schemars/blob/4791bb7352555d339e45658ca09c092ed9fa1f5d/README.md#L106-L108
- Default output is JSON Schema 2020-12; `SchemaSettings::draft07()` and `openapi3()` exist — primary: https://github.com/GREsau/schemars/blob/4791bb7352555d339e45658ca09c092ed9fa1f5d/schemars/src/generate.rs#L66-L124
- Editor side: yaml-language-server README: "Schema validation supports JSON Schema `draft-04`, `draft-07`, `2019-09`, and `2020-12`", schemas bound by `# yaml-language-server: $schema=...` modeline — secondary (third-party README): https://github.com/redhat-developer/yaml-language-server/blob/2c00ba1ddb009180f9657c5eab5aff85a3a36e26/README.md#L9

## B. Plugin mechanisms in Rust

### B4. wasmtime

- Version/license: **confirmed**. max_stable_version 51.0.1, created 2026-12-04; newest 52.0.0-rc.1 (2026-12-05); 94 versions in 12 months (includes rc and backport patches); license `Apache-2.0 WITH LLVM-exception`; repo archived=false, pushed_at 2026-12-10 (M1–M3). Tag v51.0.1 = commit af889753ac9218cb98eb0ed3ffd5e26ee8650c3e.
- Cadence: **confirmed**. 12 major (`X.0.0`) releases in the window, 40.0.0 (2025-12-22) to 51.0.0 (2026-11-20) (M1 + filter `num.endswith('.0.0')`). Policy: "A new major version … on the 20th of each month"; multiples of 12 are LTS "supported for 24 months. Other releases are supported for 2 months." — primary: https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/docs/stability-release.md#L9-L12
- Component Model + WIT bindgen: **confirmed**. `component-model` (and `component-model-async`) are default features (https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasmtime/Cargo.toml#L130-L155); `pub use wasmtime_component_macro::bindgen;` in `wasmtime::component` (https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasmtime/src/runtime/component/mod.rs#L586). Primary.
- Fuel: **confirmed**. `Config::consume_fuel` (default `false`), `Store::set_fuel` — https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasmtime/src/config.rs#L640-L657 , https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasmtime/src/runtime/store.rs#L1054 . Doc note: fuel accounting "is not precise when WebAssembly traps".
- Epoch interruption: **confirmed**. `Config::epoch_interruption`, `Store::set_epoch_deadline`, `Store::epoch_deadline_trap` — https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasmtime/src/config.rs#L799 , https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasmtime/src/runtime/store.rs#L1129-L1160
- Memory limits: **confirmed** with caveats. `trait ResourceLimiter`, `StoreLimitsBuilder::{memory_size, instances, tables, memories}`, `Store::limiter` — https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasmtime/src/runtime/limits.rs#L20-L32 , #L232-L327 ; https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasmtime/src/runtime/store.rs#L968
  - Caveat 1: `memory_size` applies "to each linear memory individually"; default "will not be limited".
  - Caveat 2: ResourceLimiter "does not limit 100% of memory allocated via a Store … only limits resources allocated by a WebAssembly instance itself."
- WASI optional: **confirmed**. WASI lives in the separate crate `wasmtime-wasi`; `wasmtime`'s Cargo.toml has no WASI dependency (`gh api "repos/bytecodealliance/wasmtime/contents/crates/wasmtime/Cargo.toml?ref=af889753ac9218cb98eb0ed3ffd5e26ee8650c3e" --jq .content | base64 -d > wasmtime-Cargo.toml; rg -n "wasmtime-wasi|wasi" wasmtime-Cargo.toml` → no hits). Security doc: "the only thing a WebAssembly instance can do is what is available through interfaces it has been explicitly linked with" — https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/docs/security.md#L40-L43 (primary).
  - When WASI is linked, `WasiCtxBuilder::new()` defaults: no preopens, no env, no args, stdin closed — https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasi/src/ctx.rs#L48-L61 ; "By default WebAssembly does not have access to the filesystem because there are no preopened directories" — same file #L273-L279.
  - Network default: the doc comment at ctx.rs#L60 says "TCP/UDP are allowed but all addresses are denied", but `allow_tcp`/`allow_udp` say "By default this is disabled" (ctx.rs#L436-L450). Source settles it: `AllowedNetworkUses` derives `Default` (all `false`) and `SocketAddrCheck::default()` returns `false` for every address — https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/wasi/src/sockets/mod.rs#L95-L100 and #L176-L180 . So TCP, UDP and name lookup are off, and no address is reachable, by default.
- RustSec counts: advisory-db lists 91 wasmtime advisory files (`gh api "repos/rustsec/advisory-db/contents/crates/wasmtime?ref=b6bd079d7ce4e1ea314929f0f34728f9a4bef488" --jq '[.[].name]|length'`), 68 of them with RUSTSEC-2026 IDs (same call with `--jq '.[].name' | rg -c "RUSTSEC-2026"`).

### B5. extism (Rust host SDK)

- Status **confirmed** (maintained).
- 1.42.0, created 2026-12-07; 5 versions in 12 months; license BSD-3-Clause; repo extism/extism archived=false, pushed_at 2026-12-05 (M1–M3).
- 1.42.0 depends on `wasmtime ^50.0.4` and `wasmtime-wasi ^50.0.4`, one major behind wasmtime 51 (M4).

### B6. abi_stable, libloading, Rust ABI

- **abi_stable**: status **corrected** (not maintained by the criterion)
  - 0.11.3, created 2023-10-12; 0 versions in 12 months; MIT/Apache-2.0; repo rodrimati1992/abi_stable_crates archived=false, pushed_at 2023-10-12 (M1–M3).
  - RUSTSEC-2020-0105 (memory corruption, patched >= 0.9.1) (M6).
- **libloading**: status **confirmed**. 0.9.1, created 2026-11-13; 1 version in 12 months; license ISC; repo nagisa/rust_libloading archived=false, pushed_at 2026-11-13 (M1–M3). No RustSec entry (M6 → 404).
- **No stable Rust ABI**: status **confirmed** (primary, official).
  - Reference, external blocks: "`unsafe extern "Rust"` — The native calling convention for Rust functions and closures. … The Rust ABI offers no stability guarantees." — https://github.com/rust-lang/reference/blob/86b7d3db4a21018b3584f7b2f40858174020ebe8/src/items/external-blocks.md#L347
  - Reference, type layout: "Type layout can be changed with each compilation." — https://github.com/rust-lang/reference/blob/86b7d3db4a21018b3584f7b2f40858174020ebe8/src/type-layout.md#L8
  - Nomicon: Rust "does not currently guarantee" field ordering/padding across types — https://github.com/rust-lang/nomicon/blob/b0bb569883a3e65ab19d4f1adf1b8dbc1629d0a6/src/repr-rust.md#L84-L86
  - Experimental `crabi` ABI: tracking issue rust-lang/rust#111423 is open, feature gate `#![feature(crabi)]` (nightly only) — https://github.com/rust-lang/rust/issues/111423

### B7. inventory and linkme

- Premise **corrected**: neither is "compile-time registration". `inventory` registers at runtime before `main`; `linkme` gathers entries at link time.
- **inventory**: 0.3.25, created 2026-10-07; 4 versions in 12 months; MIT OR Apache-2.0; repo dtolnay/inventory archived=false, pushed_at 2026-11-16 (M1–M3). "Typed distributed plugin registration"; "built on runtime initialization functions similar to `__attribute__((constructor))` … registration happens dynamically as part of life-before-main for statically linked elements. Elements brought in by a dynamically loaded library are registered at the time that dlopen occurs." — primary: https://github.com/dtolnay/inventory/blob/517a518c07133a397f3d0f91e6cb95064ff05e0a/README.md#L93-L108
- **linkme**: 0.3.38, created 2026-11-09; 3 versions in 12 months; MIT OR Apache-2.0; repo dtolnay/linkme archived=false, pushed_at 2026-11-16 (M1–M3). Distributed slice: "static elements that are gathered into a contiguous section of the binary by the linker … does not involve life-before-main or any other runtime initialization" — primary: https://github.com/dtolnay/linkme/blob/2a63c08e8a3794a0922bc88db4b816cb0ddb4588/README.md#L26-L32
- Neither crate loads code itself. inventory also picks up entries from a library that something else loads with dlopen (README above). The linkme README lines read here do not mention dynamic libraries: **not confirmed** for linkme.

### B8. rmcp

- Status **confirmed** (client and server roles).
- 3.13.0, created 2026-12-09; 47 versions in 12 months; crates.io license Apache-2.0; repo modelcontextprotocol/rust-sdk archived=false, pushed_at 2026-12-10, GitHub license NOASSERTION (M1–M3).
  - Repo LICENSE describes a transition from MIT to Apache-2.0; contributions without relicensing consent "remain licensed under the MIT License" — https://github.com/modelcontextprotocol/rust-sdk/blob/b13a7011774466e8fc347486ea187eb0b86aa03a/LICENSE
- Features `client` and `server`; `default = ["base64", "chrono", "macros", "server"]`, so `client` is opt-in; `transport-child-process` and `transport-io` exist — primary: https://github.com/modelcontextprotocol/rust-sdk/blob/b13a7011774466e8fc347486ea187eb0b86aa03a/crates/rmcp/Cargo.toml#L139-L192
- README has "Build a Client" (spawns an MCP server with `TokioChildProcess`) and "Build a Server" sections — https://github.com/modelcontextprotocol/rust-sdk/blob/b13a7011774466e8fc347486ea187eb0b86aa03a/README.md#L75-L160

## C. GitHub Actions rules

Docs source pinned at github/docs commit e43a105eb84144fe80372af4121f633069a54327 (primary).

### C9. action.yml in a subdirectory

- Status **confirmed**. Syntax `{owner}/{repo}/{path}@{ref}`: "A subdirectory in a public GitHub repository at a specific branch, ref, or SHA." Example `uses: actions/aws/ec2@main`.
  - Official: https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax#example-using-a-public-action-in-a-subdirectory
  - Source: https://github.com/github/docs/blob/e43a105eb84144fe80372af4121f633069a54327/content/actions/reference/workflows-and-actions/workflow-syntax.md#L737-L755
- Same page also documents a self-repository reference `$/path/to/action` that "resolves to that repository at the running commit" and is called "the recommended way to reference an action within its own repository" (same lines).

### C10. GitHub Marketplace publishing rules

- Metadata at root: **confirmed**. "Each repository must contain a single action metadata file (`action.yml` or `action.yaml`) at the root." / "Repositories may include other actions metadata files in sub-folders, but they will not be automatically listed in the marketplace."
- One action per repo: **confirmed** in effect: one root metadata file is listed; sub-folder actions are not listed automatically. Docs also say "you'll need to ensure that the repository only includes the metadata file, code, and files necessary for the action."
- Other rules: public repository; unique `name` (not an existing action, user/org, or category name); accept the Marketplace Developer Agreement; 2FA to publish.
- Workflow files: premise **corrected**. The rule "Each repository must _not_ contain any workflow files." was removed from the docs in commit 0130d0a7137856e71667ad9eecc7e3a814cc1e05 ("Remove no workflow files prerequisite", 2026-05-25) — https://github.com/github/docs/commit/0130d0a7137856e71667ad9eecc7e3a814cc1e05 . The rule is absent at e43a105 and on the live page (WebFetch, 2026-12-10). A web-search summary still quoting the rule is stale (secondary). Only the docs text is confirmed; whether the Marketplace UI still enforces it was **not confirmed**.
- Official: https://docs.github.com/en/actions/how-tos/create-and-publish-actions/publish-in-github-marketplace ; source: https://github.com/github/docs/blob/e43a105eb84144fe80372af4121f633069a54327/content/actions/how-tos/create-and-publish-actions/publish-in-github-marketplace.md#L28-L38

### C11. Tags, two release streams, immutable releases

- Tags are repository-wide: **confirmed**. Each tag is one ref per repo (REST `repos/<o>/<r>/git/ref/tags/<name>`, as used for codeql-action below). Immutable-releases docs also say a tag name cannot be reused within the repo (see below). GitHub docs point to https://git-scm.com/book/en/v2/Git-Basics-Tagging (not opened).
- GitHub docs on two release streams in one repo: **not confirmed**. No GitHub doc found that covers it. GitHub docs cover only one stream: semver release tag (`v1.0.1`) plus a movable major tag (`v1`) — https://github.com/github/docs/blob/e43a105eb84144fe80372af4121f633069a54327/content/actions/how-tos/create-and-publish-actions/manage-custom-actions.md#L56-L61
- Well-known example: **confirmed** (primary, GitHub API). `github/codeql-action` publishes `v4.x.y`/`v3.x.y` releases and `codeql-bundle-v2.27.x` releases in one repo; the 30 most recent releases all have `immutable=true`. The moving `v4` is an annotated tag object (89716f1c…) that points to commit 819595899d1cfe1cc8699600736abce75d59edb3, and it has no GitHub release (404).
  - Commands: `gh api "repos/github/codeql-action/releases?per_page=30" --jq '.[]|[.tag_name,.published_at[:10],.immutable]|@tsv'`; `gh api repos/github/codeql-action/git/ref/tags/v4`; `gh api repos/github/codeql-action/git/tags/89716f1c7b395d312f59b6b513cd0a36c87abca5`; `gh api repos/github/codeql-action/releases/tags/v4` → 404.
- Tool convention: release-plz default `git_tag_name` is `"{{ package }}-v{{ version }}"` for workspaces with more than one public package, else `"v{{ version }}"` — primary: https://github.com/release-plz/release-plz/blob/c0f12c7ca21c034120b13c350c222bdae542847b/website/docs/config.md#L401-L410
- Immutable releases: **confirmed**.
  - What it does: "assets and associated Git tag cannot be changed after publication"; tag "cannot be changed, and cannot be deleted while the release exists"; after deleting the release "you cannot reuse the same tag name"; assets cannot be modified or deleted; title/notes stay editable; creates a "release attestation"; protects against "repository resurrection attacks". Enabled per repo or org setting and "will only apply to future releases".
    - Official: https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases ; source: https://github.com/github/docs/blob/e43a105eb84144fe80372af4121f633069a54327/content/code-security/concepts/supply-chain-security/immutable-releases.md#L14-L30 ; enable: https://github.com/github/docs/blob/e43a105eb84144fe80372af4121f633069a54327/content/code-security/how-tos/secure-your-supply-chain/establish-provenance-and-integrity/prevent-release-changes.md#L15-L26
  - Actions-specific guidance: create releases for fixed tags (`v1.0.0`); keep movable `v1`/`v1.1` as plain git tags with no release — https://github.com/github/docs/blob/e43a105eb84144fe80372af4121f633069a54327/content/actions/how-tos/create-and-publish-actions/using-immutable-releases-and-tags-to-manage-your-actions-releases.md#L12-L30
  - Status: GA. GitHub changelog "Immutable releases are now generally available", dated 2025-10-28 (WebFetch, primary: https://github.blog/changelog/2025-10-28-immutable-releases-are-now-generally-available/). Public preview was 2025-08-26 (web search result only, secondary). Docs feature flag: fpt, ghec, ghes >= 3.20 (`data/features/immutable-releases.yml` at e43a105).

### C12. Security hardening

- Pin to full-length SHA: **confirmed**. "Pin actions to a full-length commit SHA … they would need to generate a SHA-1 collision" — https://docs.github.com/en/actions/reference/security/secure-use ; source https://github.com/github/docs/blob/e43a105eb84144fe80372af4121f633069a54327/content/actions/reference/security/secure-use.md#L143-L145
- Least-privilege `permissions`: **confirmed**. "make sure that the `GITHUB_TOKEN` is granted the minimum required permissions … set the default permission … to read access only for repository contents" — same file #L32-L34
- `persist-credentials: false`: **confirmed**. checkout README: "The auth token is persisted in the local git config … Set `persist-credentials: false` to opt-out."; input default `true` — primary: https://github.com/actions/checkout/blob/f548e57e544e1ff5a4c46bf1e1b8685f8e4a348a/README.md#L33 and #L112-L114 (f548e57… is `main` HEAD on 2026-12-10, not the v7.0.1 tag)
  - v6 change: credentials now stored "in a separate file under `$RUNNER_TEMP` instead of directly in `.git/config`" (#L16). v7: refuses fork PR checkout under `pull_request_target`/`workflow_run` unless `allow-unsafe-pr-checkout: true` (#L7-L8).
  - Latest release v7.0.1, 2026-07-20, tag → commit 3d3c42e5aac5ba805825da76410c181273ba90b1 (`gh api repos/actions/checkout/releases/latest`; `gh api repos/actions/checkout/git/ref/tags/v7.0.1`).
- zizmor: **confirmed**. Latest GitHub release v1.33.1, 2026-11-22 (`gh api repos/zizmorcore/zizmor/releases/latest`); 34 GitHub releases since 2025-12-10 (`gh api "repos/zizmorcore/zizmor/releases?per_page=100" --jq '[.[]|select(.published_at>="2025-12-10")]|length'`); crates.io zizmor 1.33.1, 31 versions in 12 months, license MIT; repo archived=false, pushed_at 2026-12-10 (M1–M3).

## D. Rust project and release tools

All bullets: M1–M3, checked 2026-12-10. Links: `https://crates.io/api/v1/crates/<name>`.

- **cargo-deny**: 0.22.3, created 2026-12-03; 18 versions in 12 months; license MIT OR Apache-2.0; repo github.com/EmbarkStudios/cargo-deny, archived / pushed_at = false / 2026-12-08; maintained: yes
- **cargo-vet**: 0.10.4, created 2026-12-08; 3 versions in 12 months; license Apache-2.0/MIT; repo github.com/mozilla/cargo-vet, archived / pushed_at = false / 2026-12-09; maintained: yes
- **cargo-auditable**: 0.7.8, created 2026-11-25; 6 versions in 12 months; license MIT OR Apache-2.0; repo github.com/rust-secure-code/cargo-auditable, archived / pushed_at = false / 2026-11-25; maintained: yes
- **cargo-semver-checks**: 0.52.0, created 2026-12-02; 7 versions in 12 months; license Apache-2.0 OR MIT; repo github.com/obi1kenobi/cargo-semver-checks, archived / pushed_at = false / 2026-12-05; maintained: yes
- **release-plz**: 0.5.0, created 2026-12-03; 29 versions in 12 months; license MIT OR Apache-2.0; repo github.com/release-plz/release-plz, archived / pushed_at = false / 2026-12-10; maintained: yes
- **cargo-dist (dist)**: 0.34.0, created 2026-11-02; 6 versions in 12 months; license MIT OR Apache-2.0; repo github.com/axodotdev/cargo-dist, archived / pushed_at = false / 2026-12-10; maintained: yes
- **cargo-nextest**: 0.9.152, created 2026-11-13; 44 versions in 12 months; license Apache-2.0 OR MIT; repo github.com/nextest-rs/nextest, archived / pushed_at = false / 2026-12-10; maintained: yes
- **insta**: 1.49.0, created 2026-10-03; 11 versions in 12 months; license Apache-2.0; repo github.com/mitsuhiko/insta, archived / pushed_at = false / 2026-12-07; maintained: yes
- **wiremock**: 0.6.5, created 2025-08-24; 0 versions in 12 months; license MIT/Apache-2.0; repo github.com/LukeMathWalker/wiremock-rs, archived / pushed_at = false / 2025-08-24; maintained: no release since 2025-08-24 (fails criterion)
- **proptest**: 1.12.0, created 2026-10-10; 3 versions in 12 months; license MIT OR Apache-2.0; repo github.com/proptest-rs/proptest, archived / pushed_at = false / 2026-10-10; maintained: yes
- **cargo-mutants**: 27.1.0, created 2026-06-02; 6 versions in 12 months; license MIT; repo github.com/sourcefrog/cargo-mutants, archived / pushed_at = false / 2026-10-19; maintained: yes
- **tracing**: 0.1.44, created 2025-12-18; 1 version in 12 months; license MIT; repo github.com/tokio-rs/tracing, archived / pushed_at = false / 2026-11-12; maintained: yes (1 release, 2025-12-18)
- **tracing-subscriber**: 0.3.23, created 2026-03-13; 1 version in 12 months; license MIT; repo github.com/tokio-rs/tracing, archived / pushed_at = false / 2026-11-12; maintained: yes (1 release)

- `dist` rename: premise **corrected**. The crates.io crate `dist` is an unrelated 2016 placeholder (0.0.0, "ALPHA: Crate for working with distributions…") (M1). The tool is still published as `cargo-dist`; README title "`dist` (formerly known as `cargo-dist`)" — primary: https://github.com/axodotdev/cargo-dist/blob/96b686daf95ec7cefa58e1a4a83d3772ccbe4f91/README.md#L3 ; GitHub release v0.34.0, 2026-11-02 (`gh api repos/axodotdev/cargo-dist/releases/latest`).
- tracing-subscriber JSON: **confirmed**. Feature `json` (M5); `SubscriberBuilder::json()` behind `#[cfg(feature = "json")]` — primary: https://github.com/tokio-rs/tracing/blob/54ede4d5d85a536aed5485c5213011d9ec961935/tracing-subscriber/src/fmt/mod.rs#L783-L797 (tag `tracing-subscriber-0.3.23` → commit 54ede4d5…, `gh api repos/tokio-rs/tracing/git/ref/tags/tracing-subscriber-0.3.23 --jq .object.type` = commit).

## E. Local reference: revera at 445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364

Local clone `~/dev/research-src/revera`, HEAD confirmed = 445c106b… (`git rev-parse HEAD`). Read only.

- `deny.toml` — https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/deny.toml#L1-L23
  - `[graph] targets` = x86_64-unknown-linux-gnu, x86_64-unknown-linux-musl, aarch64-unknown-linux-musl (L1-L2)
  - `[advisories] yanked = "deny"` (L4-L5)
  - `[licenses] allow` = MIT, Apache-2.0, BSD-3-Clause, ISC, Unicode-3.0, CDLA-Permissive-2.0 (L7-L15)
  - `[bans] multiple-versions = "allow"`, `wildcards = "deny"` (L17-L19)
  - `[sources] unknown-registry = "deny"`, `unknown-git = "deny"` (L21-L23)
- `rust-toolchain.toml`: `[toolchain] channel = "stable"` only, no pinned version, components or targets — https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/rust-toolchain.toml#L1-L2
- `Cargo.toml`:
  - edition 2024, `rust-version = "1.89"`, license MIT — https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/Cargo.toml#L1-L11
  - YAML crate: `serde-saphyr = "2"` (L17); `tracing-subscriber` with `env-filter` only (L23)
  - `[profile.release]`: **absent** (`rg -n profile Cargo.toml` → no hits). `.cargo/config.toml` holds only `[env]` test variables.
  - `[lints.rust] unsafe_code = "forbid"`; `[lints.clippy] dbg_macro, todo, unimplemented = "deny"` — https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/Cargo.toml#L50-L56
- `action.yml`: a **composite** action that **downloads** a prebuilt binary; it does not build from source or use Docker (a `Dockerfile` exists in the repo but action.yml does not use it).
  - Linux x86_64 runners only (L50-L56); `revera-version` input default "0.12.6" (L24-L26) — https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/action.yml#L47-L78
  - Install step runs `$ACTION_PATH/scripts/install-revera.sh "$REVERA_VERSION" "$RUNNER_TEMP/bin"` and appends that dir to `GITHUB_PATH` (L68-L78).
  - `install-revera.sh` curls `revera-<arch>-unknown-linux-musl.tar.gz` and its `.sha256` from `https://github.com/VeraTools/revera/releases/download/v<version>` (base can be overridden by `REVERA_DOWNLOAD_BASE`), checks it with `sha256sum -c`, extracts, runs `--version`. The checksum comes from the same release, not from a value pinned in the action — https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/scripts/install-revera.sh#L6-L31
  - Third-party actions pinned by SHA: `actions/cache/restore@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0` and `actions/cache/save@…` (L119, L181).
  - Uses `env:` indirection for inputs and has a `# zizmor: ignore[github-env]` comment (L73-L74).

## Summary: corrected or not confirmed

1. serde_yaml_ng (last release 2024-05-26) and serde_norway (2024-12-21) have had no release in 12 months; serde_yaml_ng also depends on archived unsafe-libyaml.
2. saphyr is not serde-compatible (saphyr-serde is a 0.0.0 "tmp" placeholder); serde-saphyr is a separate project built on granit-parser.
3. serde_yml: RUSTSEC-2025-0068 (unsound, patched = []) and archived repo confirmed; README claims a fix in 0.0.13 (shim to noyalib). This conflict is not resolved.
4. figment has had no crates.io release since 2024-05-17, and its yaml feature uses deprecated serde_yaml; the serde-saphyr switch is unreleased. yaml_serde (YAML org fork) is an extra maintained option.
5. inventory registers at runtime (life-before-main) and linkme at link time, so neither is "compile-time" registration.
6. The crates.io crate `dist` is an unrelated 2016 placeholder; the tool still ships as `cargo-dist` 0.34.0.
7. abi_stable (2023-10-12) and wiremock (2025-08-24) have had no release in 12 months.
8. The Marketplace "no workflow files" rule was removed from GitHub docs on 2026-05-25; whether the publish UI still enforces it is not confirmed.
9. No GitHub doc covers two release streams in one repo (not confirmed); github/codeql-action (v4.x + codeql-bundle-v2.x) is the confirmed example.
10. wasmtime-wasi docs contradict themselves on TCP/UDP defaults (source: disabled, no address allowed); revera has no [profile.release], and its checksum comes from the same release.
