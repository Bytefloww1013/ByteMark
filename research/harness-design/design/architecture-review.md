# Architecture review: a plugin-based Rust review harness

This file has two parts. Part 1 sketches an architecture that meets the policy in `potential-requirements.md` section 2. Part 2 reviews that sketch: it names each decision, the options, a recommendation, and whether the decision is a One-way door or a Two-way door.

Date: 2026-12-10. Requirement IDs (A1, S2, C1, ...) refer to `potential-requirements.md`. Library facts refer to `notes/facts.md`. Plugin precedents refer to `notes/plugin-precedents.md`.

---

## Part 1. Architecture sketch

### 1.1 Shape in one paragraph

A small **kernel** runs one review. It loads the config, builds a registry of plugins, runs the review loop, enforces the safety rules, and hands the final findings to output plugins. Every review feature is a **plugin** that fills one of nine extension points. A plugin comes in one of three forms: compiled into the binary, declared in a file, or run as a separate process. The kernel owns the four safety rules, so no plugin and no config can turn them off.

### 1.2 What the kernel owns

The kernel holds only what every review needs and what must not be removable.

1. **Run lifecycle.** A state machine like nachalnik's: `Prepare → Request → Decide → Gate → Execute → Finish`. In `Gate`, every planned tool call is known and none has run. Guard plugins and the capability check act here.
2. **Plugin host.** It reads plugin manifests, checks each declared capability against the policy, and registers each plugin under one extension point. It refuses a duplicate name.
3. **Config loader.** It reads the layered config, checks it against a schema, and refuses unknown keys.
4. **Finding contract.** The `Finding` type (file, line range, severity, confidence, title, body, evidence) and the final-result schema. Plugins produce and consume findings. They do not change the type.
5. **Event bus.** The kernel emits an event for each step: plugin loaded, skill loaded, request sent, tool called, tool result, finding produced, run finished. Observers subscribe. With no observer, an event costs one check.
6. **The four safety rules** (section 1.5).

### 1.3 Extension points

Each extension point is one Rust trait. A plugin implements one trait.

| # | Extension point | What a plugin of this kind does | v1 examples |
|---|---|---|---|
| 1 | `Provider` | Speaks one wire format | `anthropic-messages`, `openai-chat`, `openai-responses` |
| 2 | `Catalog` | Maps a model name to wire format, base URL, key name, limits and quirks | `opencode`, `opencode-go`, `models-dev`, a user's own rows |
| 3 | `Tool` | Gives the model one tool, with declared effects and output bounds | `read`, `grep`, `find`, `git-log`, `git-blame`, `github-pr`, `jq`, `outline` |
| 4 | `ContextPack` | Runs before the loop, with no model, and adds text to the prompt | `diff`, ByteMark's scans, `repo-map` (later) |
| 5 | `Profile` | A review pass: system prompt, skills, tool allowlist, budget, model tier | ByteMark's `agents/*.md` and `skills/` |
| 6 | `Guard` | Inspects planned calls at `Gate` and can refuse one | `spin-loop`, `budget` |
| 7 | `FindingFilter` | Checks, drops or merges findings after the loop | `in-diff`, `schema`, `dedupe`, `refuter` |
| 8 | `Sink` | Writes the result somewhere | `github-review`, `json-file`, `step-summary` |
| 9 | `Observer` | Reads the event bus | `usage-log` (tokens and cost), `trace` (later) |

Skills belong to `Profile`. A skill is text and files the profile loads. The kernel emits a `skill_loaded` event, which the later tracing plugin needs.

### 1.4 Plugin forms

| Form | What it is | Extension points it can fill | Who can supply it |
|---|---|---|---|
| Built-in | Rust code compiled into the binary, listed in the binary crate's registry function, turned on or off in config | all | the harness project |
| Declarative | A YAML or Markdown file that a built-in plugin interprets | `Catalog`, `Profile`, `FindingFilter` rules, `Tool` of kind "structural rule" | harness, org, repo |
| Process | An MCP server over stdio, started by the kernel | `Tool` only | harness, org; repo only if allowed |
| WASM (later) | A WebAssembly component run in-process with no file or network access unless granted | `Tool`, `FindingFilter`, `ContextPack` | org, repo |

"Load or remove a plugin" (A2) means:

- For a built-in plugin, a config key turns it on or off. A Cargo feature can also leave it out of the build.
- For a declarative plugin, adding or deleting the file, or a config entry that points at it.
- For a process plugin, a config entry with the command.

### 1.5 The four safety rules

The kernel enforces these for every plugin. They are not features and have no config switch (conflict C1).

1. **Read-only.** Every tool declares its effects. The kernel refuses to load any tool that declares a write, exec or network effect outside the allowed set. For built-in and declarative plugins, the kernel enforces this: a compile-time assertion over the tool table proves it for built-in tools, and declarative plugins are data. A process plugin is different. The kernel checks its manifest and gives it no tokens, but without an OS sandbox it cannot stop the process from writing or using the network. Process plugins are therefore trusted, not enforced, and only org config can enable them. A WASM plugin (later) is enforced by the runtime.
2. **Secret isolation.** Tokens live only in the kernel. Providers and the GitHub sink get them through a handle that the kernel binds to one origin. A child process gets an environment built from an allowlist.
3. **Hardened git.** All git access goes through one kernel service with io-harness's settings: no hooks, no fsmonitor, no external diff or textconv, refusal of filter and merge drivers.
4. **Bounded output.** Every tool result passes through one bounding function. A plugin can set a lower bound, never a higher one than the kernel's.

### 1.6 Configuration

A YAML file, checked against a published JSON Schema. Example (illustrative, not final):

```yaml
version: 1
models:
  - opencode/claude-sonnet-5-5#high
  - opencode-go/kimi-k3
plugins:
  tools:
    enable: [read, grep, find, git-log, git-blame, github-pr, jq]
    disable: [outline]
  filters:
    enable: [in-diff, schema, refuter]
  sinks:
    enable: [github-review, step-summary]
  observers:
    enable: [usage-log]
profiles:
  - path: .github/review/profiles/security.md
rules:
  - path: .github/review/rules/no-unwrap.yml   # declarative ast-grep rule, read from the base branch
```

Layers, lowest first. A later layer overrides an earlier one, except where the policy says it can only tighten:

1. Built-in defaults in the binary.
2. Action inputs, which ByteMark sets.
3. Org or ByteMark config passed by path.
4. Repo config, read from the **base branch** with `git show <base>:<path>`, never from the PR head.

### 1.7 Trust boundary

```
 ┌──────────── kernel (holds tokens) ─────────────┐
 │ config loader ── plugin host ── capability check│
 │ run loop ── Gate ── event bus ── git service    │
 │ providers (origin-bound keys)   github sink     │
 └──────┬──────────────┬──────────────┬────────────┘
        │ in-process   │ stdio (MCP)  │ WASM (later)
   built-in plugins  process plugins  wasm plugins
   (reviewed code)   (no tokens,      (no fs or net
                      env allowlist)   unless granted)
        ▲
        │ read only
   PR content: head tree, diff (untrusted)
   repo config and plugins: base branch only
```

---

## Part 2. Review

Each finding gives the problem, the options, a recommendation and the door type. Severity: **High** blocks the design, **Medium** changes it, **Low** improves it.

### R1. Kernel or plugin: the safety rules (High, decision for the user)

- **Problem.** Policy A1 says every feature is a plugin. If read-only enforcement, secret isolation, git hardening and output bounds were plugins, a config that leaves one out would remove a guarantee (C1). For a tool that runs on untrusted PRs, that is a security switch in a YAML file.
- **Options.**
  1. Kernel rules, no switch. Plugins cannot weaken them.
  2. Plugins that the kernel requires to be present, and that the config cannot disable.
  3. Plugins like any other.
- **Recommendation.** Option 1. Call them rules, not features, so A1 still holds for every feature. Option 2 reaches the same result with more moving parts.
- **Door.** One-way. Loosening a rule after users depend on it is easy. Tightening it later breaks their configs and plugins.

### R2. Where repo config and repo plugins come from (High)

- **Problem.** A5 and A6 let a repo change the review. Read from the PR head, a repo plugin is code from the PR author, running next to the model keys. OpenCode does this today with `opencode.json` and `.opencode/plugins` (WO-3.14). Policy A6 makes the override intentional; it does not make the PR author the one who sets it.
- **Options.**
  1. Read repo config and plugins from the base branch only.
  2. Read them from the PR head only for trusted authors.
  3. Read them from the PR head always.
- **Recommendation.** Option 1. revera already does this in its Action mode: config, guidance and repo skills come from the PR base commit (`potential-ideas.md` 4.4). A repo owner changes the review by merging a change to the config, as with any other CI rule. A PR that edits the config shows the edit in its own diff, and the reviewed config is the old one. The ByteMark wrapper can do the same today for OpenCode (M2 answer 1). This is a behavior change for current ByteMark users: `route.py` reads `.github/bytemark.json` from the checked-out PR when `allow-repo-config` is true ([route.py L445-450](https://github.com/Bytefloww1013/ByteMark/blob/dcf3d09bb76fa9fa5f634b78e5c5e89a8efc2edb/bytemark/route.py#L445-L450)), so a trusted author's PR applies its own config edit today.
- **Door.** One-way. Once users put config on feature branches and expect it to apply, a switch to base-only breaks them.

### R3. Plugin mechanism in Rust (High)

- **Problem.** Rust has no stable ABI for dynamic libraries (facts.md B6), so "load a plugin" cannot mean "load a `.so`" without a fragile layer such as `abi_stable`. The four forms in section 1.4 differ in safety, cost and who can write them.
- **Options compared.**

| Form | Load or remove | Safety on untrusted repos | Cost to build | Who writes plugins |
|---|---|---|---|---|
| Built-in, compile-time registry | config switch, Cargo feature | High: reviewed code, compile-time effect check | Low | harness maintainers |
| Declarative (YAML, Markdown) | add or delete a file | High: data, not code | Low to medium: one interpreter per kind | anyone |
| Process (MCP over stdio, `rmcp`) | config entry | Medium: separate process, env allowlist, but it can read files and, unless jailed, use the network | Medium | anyone, any language |
| WASM component (`wasmtime`) | config entry | High: no file or network access unless granted, fuel and memory limits | High: WIT interface, host functions | Rust, others that target WASM |
| Dynamic library | drop a file | Low: full process access, no stable ABI | High | Rust only, same compiler |

- **Recommendation.** v1 has built-in and declarative plugins, plus process plugins for `Tool` only, and only from org config, not from repo config. WASM is the later route for repo-supplied code. No dynamic libraries.
- **Door.** Two-way for the set of forms, because each form sits behind the same traits. The trait shapes themselves are R5.

### R4. Capability checks for plugins loaded at run time (High)

- **Problem.** A compile-time assertion proves the built-in tool table is read-only. A process or WASM plugin escapes that proof (C3).
- **Recommendation.** Every plugin has a manifest with declared effects: `read-repo`, `read-github`, `exec`, `net`, `write`. The kernel refuses `write` always, and refuses `exec` and `net` unless the org config grants them. A process plugin starts with an environment built from an allowlist, a read-only view of the repo where the OS allows it, and no tokens. A test fails the build if any built-in tool declares a refused effect.
- **Door.** One-way for the effect names, because plugin manifests carry them.

### R5. Plugin API stability (Medium)

- **Problem.** Built-in plugins change with the kernel. Declarative files and process plugins live in users' repos. A trait or manifest change breaks them.
- **Recommendation.** Version the plugin API apart from the binary: an `api: 1` field in each manifest and in the config `version`. Keep the nine traits in one `plugin-api` crate. Process plugins speak MCP, whose schema the harness does not own. Declarative formats get a JSON Schema each.
- **Door.** One-way once outside users write plugins. Two-way before that, so keep repo plugins behind a flag until the API settles.

### R6. Too many plugins (Medium)

- **Problem.** "Every feature a plugin" can grow into dozens of tiny traits, each with one implementation. Every layer between a question and its answer costs a reader time.
- **Recommendation.** Keep the nine extension points. A new feature fits one of them, or it waits until two features need the same new point. Inside a plugin, plain functions, not more traits.
- **Door.** Two-way.

### R7. Running tests (Medium, decision for the user)

- **Problem.** No shell meets the read-only rule by design, but re-creates weakness S4: the reviewer cannot run tests (WO-4.11). A shell re-opens the token and write risks that the study found in the incumbent (WO-3.11, WO-3.12).
- **Options.**
  1. No execution in v1.
  2. A `ContextPack` plugin that runs the repo's tests before the loop, in a step with no tokens in its environment, as ByteMark's scans run now. The model sees the results, not a shell.
  3. A shell tool behind mirror's read-only command check.
- **Recommendation.** Option 2 for the cases that need it, off by default. It keeps the loop read-only and gives the model test output. Option 3 lets the model run commands the check misses.
- **Door.** Two-way, because each option is one plugin.

### R8. Plugin order and conflicts (Medium)

- **Problem.** Two plugins can claim the same tool name, two guards can disagree, and two filters can depend on order.
- **Recommendation.** The kernel refuses duplicate names at load time. Guards run in config order, and any refusal wins. Filters run in config order, and the config lists them in a list, not a map. Document the order in the schema.
- **Door.** Two-way.

### R9. Provider routing as data (Medium)

- **Problem.** The OpenCode provider serves six wire formats chosen per model (PR3). Routing by model name, as goose does with a regex, breaks when a new model arrives.
- **Recommendation.** `Catalog` plugins carry the wire format per model row, as pa-ai and cupel do. A model with no row fails with an error that names the model and the catalog. Refresh the catalog at run time. Keep a compiled fallback copy.
- **Door.** Two-way.

### R10. Event bus for observers (Low)

- **Problem.** Tracing (O6) and the code graph (T13) are later. If v1 has no event points, adding tracing later means editing the loop.
- **Recommendation.** Put the event bus in the kernel in v1, with the `usage-log` observer as its first user. The `trace` observer later subscribes without kernel changes. Use one event schema for the bus and the trace file, and map OpenCode's NDJSON events onto it for comparisons (O9).
- **Door.** Two-way inside the binary. The trace file format becomes One-way once a scorer depends on it.

### R11. Testing the loop with no network (Low)

- **Recommendation.** Keep the loop free of I/O, like mistral-vibe's core: it emits requests and takes results. Add a fake provider (pa-ai `faux/`) and recorded stream replays (nachalnik's conformance suite). Then a whole review replays in a unit test.
- **Door.** Two-way.

### R12. Config errors (Low)

- **Recommendation.** Reject unknown keys. Name the key, the file and the layer in each error. Publish the JSON Schema with each release, so editors can check the YAML. Print the merged config, with secrets removed, at the start of each run.
- **Door.** Two-way.

## Fitness functions

These checks keep the architecture true as the code changes. Each runs in CI.

| Check | What fails it |
|---|---|
| Effect table test | A built-in tool that declares `write`, or `exec` or `net` without a grant |
| Environment test | A child process environment that holds a name outside the allowlist, or any token |
| Base-ref test | A review that applies config or plugins from the PR head |
| git hardening test | A fixture repo with a hook, a filter driver or `core.fsmonitor` that runs code during review |
| Bound test | A tool result over the kernel's bound |
| Plugin removal test | Turning off any one non-kernel plugin makes the build or a review fail, other than the loss of that feature |
| Replay set (later, scheduled) | Known-bug recall below ByteMark on OpenCode on the same 14 PRs |

## Decisions for the user

1. R1: the safety rules are kernel rules with no switch. Confirm.
2. R2: repo config and plugins load from the base branch only. Confirm.
3. R7: test execution as a pre-loop step, off by default, or none in v1.
4. R3: in v1 a repo can supply data plugins (profiles, rules, checks) but not code. Repo-supplied code waits for the WASM form. This narrows policy 5 for now. Confirm.
