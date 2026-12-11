# Potential ideas for a ByteMark review harness

This file lists the harnesses discussed in this study and what each one offers a Rust harness built only for code review. It groups them three ways: bases to start from, ideas to adopt, and other parts worth reusing.

Date: 2026-12-10.

## Sources and evidence labels

The entries come from these files in `~/dev/research/bytemark-rust-harness/`:

- `harness-lens/A.md` and `harness-lens/B.md`: the survey of the 50 harnesses on the Hugging Face Space `harness-hub/harness-lens` at Space commit `90a08ac5c293e31cea6dc318ca0cb57e9dc07b14`.
- `report/report.md`: the viability study (sections 5 to 9), and `notes/R1.md` to `notes/R8.md`.
- `design/notes/plugin-precedents.md`: how each harness builds plugins and configuration. Section 4 of this file summarizes it.

Each claim carries one of these labels when it was not read in source in this study:

- **(Space only)**: taken from the Space's `harness.yaml`. Not re-read in source.
- **(not read)**: named in a source, but the code was not read.
- **(not confirmed)**: searched for, but neither found nor ruled out.

Links point at the commit the claim was read at. Line counts, licences and commit counts come from A.md, B.md and the report, which give the command for each number.

## How the entries are laid out

Each harness entry gives:

- the harness name, its GitHub link and the commit read;
- the recommended features, as a bullet list;
- how the harness works, in a short summary;
- how each recommended feature works.

Entries under "Possible bases" also give a **kernel and plugin split**. The split says which code would be the small fixed core of the new harness and which code would become plugins. The architecture policy needs this: every feature is a plugin, also when the harness starts from an existing base.

A harness can appear under more than one heading. Each heading lists only the features that belong to it.

---

## 1. Possible bases to start from

No harness in this study is a complete base. None of the 50 on harness-lens is built only for review, and none has native GitHub API tools. The bases below each cover one layer well. Section 1.9 compares them.

### 1.1 revera: review loop skeleton

- Repo: [VeraTools/revera](https://github.com/VeraTools/revera/tree/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364) at `445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364`. Rust, MIT. 239 commits and 30 releases in the 12 months to 2026-12-10. Not on harness-lens; read in R7.
- Role: the closest match in purpose. It is the reference for the review loop and the read-only tool box.

**Recommended features**

- A read-only tool box with no shell tool.
- File reads from the immutable git tree of the reviewed head commit.
- A terminal `submit_findings` tool with a schema check and one bounded repair round.
- A second model that validates findings.
- A provider layer with four wire formats and an opaque `provider_state` for reasoning replay.
- GitHub publishing and secret redaction in separate modules.
- Repo config, guidance and skills read from the PR's base commit, never from the PR head (section 4.4).
- Review rules as Markdown skill files, one per defect class, with `enabled: false` in front matter to turn one off.
- `#![forbid(unsafe_code)]`.

**How it works**

Revera runs one agent loop per review. The loop gives the model a fixed tool box and ends when the model calls `submit_findings`. The review core is 5,921 lines of Rust: a 551-line loop in `src/agent.rs`, a 1,163-line tool box in `src/tools.rs`, 2,944 lines of providers in `src/provider/`, and 1,263 lines of git and diff code. GitHub publishing (`src/github/`) and redaction (`src/redact.rs`) bring it to 7,354 lines. The whole repo is 52,025 lines because it also holds a web server, a dashboard and a fix mode. The repo also ships an `action.yml`, a `deny.toml`, a `revera.example.yaml` config, and `playbook/` and `skills/` folders. Section 4 describes the config.

**How each feature works**

- **Read-only tool box.** The tools are `read_file`, `list_changed_files`, `diff_context`, `grep_repo`, `find_files`, optional `vera_*` index tools and `submit_findings` ([tools.rs L59-85](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/tools.rs#L59-L85)). There is no bash or write tool, so the review cannot change the repo or run its code. `read_file` stops at 400 lines and `grep_repo` at 40 files or 200 matches.
- **Reads from the head tree.** `read_file` reads tracked regular files from the git tree of the reviewed commit, not from the working directory. A file the PR adds outside git, or a symlink trick in the checkout, does not reach the model.
- **Terminal tool.** The loop accepts a final answer only through `submit_findings`. If the findings fail the schema, the model gets one repair round ([agent.rs L163-250](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/agent.rs#L163-L250)).
- **Provider layer.** `src/provider/` has `anthropic`, `openai_chat`, `openai_responses`, `gemini`, `http`, `fallback` and `probe` modules ([provider/mod.rs L1-46](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/provider/mod.rs#L1-L46)). `provider_state` on each message carries signed reasoning back to the provider unchanged.

**Kernel and plugin split**

- Kernel: the loop in `agent.rs`, the `submit_findings` contract, and the head-tree file reader.
- Plugins: each tool in `tools.rs`, each provider module, GitHub publishing, redaction, and the validator model.
- Work needed: revera is a single crate with modules, not a plugin host. Each tool and provider must move behind a trait and a registry.

**Caveats**

- One organisation maintains it.
- The OpenCode provider (`opencode/...` and `opencode-go/...`) is not confirmed in revera.

### 1.2 prime-agent `crates/pa-ai`: provider layer

- Repo: [PrimeIntellect-ai/prime-agent](https://github.com/PrimeIntellect-ai/prime-agent/tree/04c031cc2f4178bf41842f3635ca6b644316f4b6) at `04c031cc2f4178bf41842f3635ca6b644316f4b6`. Rust, MIT (GitHub shows NOASSERTION because of an added port notice). 4,813 commits in 12 months.
- Role: the strongest provider layer found. It already handles the OpenCode provider.

**Recommended features**

- Separate modules per wire format: Anthropic Messages, OpenAI Responses and OpenAI Chat Completions.
- Built-in `opencode` and `opencode-go` providers that read `OPENCODE_API_KEY`.
- A wire format chosen per model, not per provider.
- A cross-provider history transform (`transform_messages.rs`).
- A fake provider for tests (`faux/`).

**How it works**

prime-agent is a Rust port of pi. Its agent is an RLM agent whose one tool is a Python REPL, which a review harness would not use. Its `pa-ai` crate is about 40.8k non-test lines. The crate's only workspace dependency is `pa-types`. Its other dependencies are reqwest with rustls, tokio, serde and tungstenite ([Cargo.toml](https://github.com/PrimeIntellect-ai/prime-agent/blob/04c031cc2f4178bf41842f3635ca6b644316f4b6/crates/pa-ai/Cargo.toml)).

**How each feature works**

- **Wire formats.** Each format is its own module: `anthropic/`, `openai_responses*.rs`, `openai_completions/`, `openai_codex_responses/`, `google*`, `mistral/` and `bedrock/`. A review harness keeps the first three.
- **OpenCode providers.** `opencode` and `opencode-go` both read `OPENCODE_API_KEY` ([env_api_keys.rs L32](https://github.com/PrimeIntellect-ai/prime-agent/blob/04c031cc2f4178bf41842f3635ca6b644316f4b6/crates/pa-ai/src/env_api_keys.rs#L32)). A session header is added to each request ([opencode_headers.rs L1-21](https://github.com/PrimeIntellect-ai/prime-agent/blob/04c031cc2f4178bf41842f3635ca6b644316f4b6/crates/pa-ai/src/providers/opencode_headers.rs#L1-L21)).
- **Per-model routing.** Each model row carries its own `api` and `base_url`. For `opencode-go`, the table uses `openai-completions` and `openai-responses` at `https://opencode.ai/zen/go/v1`, and `anthropic-messages` at `https://opencode.ai/zen/go` ([models_generated.rs L770-839](https://github.com/PrimeIntellect-ai/prime-agent/blob/04c031cc2f4178bf41842f3635ca6b644316f4b6/crates/pa-ai/src/models_generated.rs#L770-L839)). The compiled table is a fallback. The full catalog is fetched at run time.
- **History transform.** `transform_messages.rs` converts a conversation recorded in one wire format into another, so a fallback to a model on a different format can continue the same review.
- **Fake provider.** `faux/` is a test double. Tests can drive the loop with no network.

**Kernel and plugin split**

- Kernel: the shared message types (`types.rs`), the event stream (`event_stream.rs`), and the provider trait.
- Plugins: one plugin per wire format. The OpenCode provider is a plugin made of catalog rows and a header rule.
- Delete: `bedrock/` (5.1k lines), `google_vertex`, `azure_*`, `openai_codex_responses/`, `oauth/`, and probably `mistral/`.

**Caveats**

- **Endpoint conflict (not confirmed).** pa-ai calls `opencode.ai/zen/...`. OpenCode's own provider at `e9b6e19` calls `https://opencode.ai/inference/openai/v1`, `.../inference/anthropic/v1` and `.../inference/google/v1beta` ([opencode.ts L24-76](https://github.com/anomalyco/opencode/blob/e9b6e19e117a8ac483cc5ab90974ee1c802ba29a/packages/ai/src/providers/opencode.ts#L24-L76)). Test both against the live API before relying on either.
- Whether `pa-ai` is published on crates.io is not confirmed. If it is not, the code is vendored.

### 1.3 cupel: small provider layer and loop

- Repo: [rommeld/cupel](https://github.com/rommeld/cupel/tree/e214afaa4af225d55a120f969703dd199208b018) at `e214afaa4af225d55a120f969703dd199208b018`. Rust, MIT. 946 commits in 12 months. Single author, 5 stars.
- Role: a smaller alternative to pa-ai plus a loop. It is pi-style.

**Recommended features**

- Own HTTP clients for `anthropic-messages`, `openai-responses` and `openai-completions`, with no SDK.
- `api` and `baseUrl` per model row in `models.json`.
- Project `models.json` ignored until the project is trusted. Keys in project settings always ignored.
- A ranked grep.
- Read observation ids that later tools can require.
- Compaction with a fixed token reserve.

**How it works**

`cupel-core` (providers and types) and `cupel-agent` (loop and compaction) total about 19.8k lines with tests. `cupel-coding-agent` (39.5k lines) holds tools, settings, MCP and undo. `cupel-tui` and `cupel-acp` hold the user interfaces. The agent has four tools: read, bash, apply_patch and grep.

**How each feature works**

- **Clients.** The API ids are in [types.rs L20-22](https://github.com/rommeld/cupel/blob/e214afaa4af225d55a120f969703dd199208b018/crates/cupel-core/src/types.rs#L20-L22). The clients build the URL from the row's base URL: `{base_url}/responses` and `{base_url}/v1/messages` ([openai_responses.rs L178](https://github.com/rommeld/cupel/blob/e214afaa4af225d55a120f969703dd199208b018/crates/cupel-core/src/providers/openai_responses.rs#L178), [anthropic.rs L178](https://github.com/rommeld/cupel/blob/e214afaa4af225d55a120f969703dd199208b018/crates/cupel-core/src/providers/anthropic.rs#L178)). An OpenCode model should fit as a row with a custom base URL (not confirmed against the live endpoint).
- **Trust gate on project files.** A `models.json` in the project is ignored until the user trusts the project. Keys found in project settings are never used. This is the rule ByteMark needs for config read from a PR.
- **Ranked grep.** In `files` mode, grep ranks definitions of the searched name first and tests last, and caps match density at 10. The author measured mean reciprocal rank 0.455 against 0.32 for plain ripgrep ([grep_rank.rs L1-22](https://github.com/rommeld/cupel/blob/e214afaa4af225d55a120f969703dd199208b018/crates/cupel-coding-agent/src/tools/grep_rank.rs#L1-L22)). That figure is the author's and was not re-measured.
- **Observation ids.** Each read returns an id. An edit can require that id, so the model cannot edit a file it has not read. For review, the same id can tie a finding to a read.
- **Compaction.** A 16,384-token reserve and tail, capped at a quarter of the window ([compaction.rs L42-50](https://github.com/rommeld/cupel/blob/e214afaa4af225d55a120f969703dd199208b018/crates/cupel-agent/src/compaction.rs#L42-L50)).

**Kernel and plugin split**

- Kernel: `cupel-agent`'s loop and the core types.
- Plugins: each client in `cupel-core`, grep with its ranking, and read.
- Delete: bash, apply_patch, undo, spinoff, the TUI, ACP, MCP and OAuth.

**Caveats**

- Single maintainer.
- No permissions beyond a regex bash denylist and project trust. No native git tools.
- HEAD has MCP code that the Space snapshot (v0.38.2) did not have, so the Space data is stale for this repo.

### 1.4 nachalnik: gated loop runtime

- Repo: [ljedrz/nachalnik](https://github.com/ljedrz/nachalnik/tree/95c553873e62175f6ba7634b91f121224ee94e79) at `95c553873e62175f6ba7634b91f121224ee94e79`. Rust, MIT. 3,174 commits in 12 months. 12 stars, one main author. Listed on harness-lens as `kamchatka`, the terminal agent built on it.
- Role: a library runtime with a loop that a host can stop before any tool runs.

**Recommended features**

- A loop written as an explicit state machine.
- A `Ready` state where every tool call is decided and none has run.
- Request preview before sending.
- Four provider dialects with a runtime base URL.
- A provider conformance suite that replays recorded stream shapes.
- Context management with no LLM summary.
- Permission rules by capability, not by tool name.

**How it works**

`nachalnik/src` (10.9k lines) is a runtime with no tools, prompt or network of its own. `nachalnik-providers/src` (12.8k lines) holds the clients. The host program supplies tools and prompts.

**How each feature works**

- **State machine.** The loop moves `Idle → Requesting → Deciding → Ready → Executing → Finished` ([kernel/mod.rs L74-90](https://github.com/ljedrz/nachalnik/blob/95c553873e62175f6ba7634b91f121224ee94e79/nachalnik/src/kernel/mod.rs#L74-L90)). In `Ready`, the host sees every planned call before any runs. It can refuse or rewrite a call by plain code, with no model in the decision. A review harness uses this point to block any call whose effect is not read-only.
- **Request preview.** `preview_request` and `preview_payload` show the exact request before it is sent. Tests and logs can record it.
- **Dialects.** Chat completions (the default), Responses, Anthropic and Gemini. The OpenAI-family client takes `base_url` at [openai/mod.rs L112-120](https://github.com/ljedrz/nachalnik/blob/95c553873e62175f6ba7634b91f121224ee94e79/nachalnik-providers/src/openai/mod.rs#L112-L120). The Anthropic client takes it at [anthropic.rs L138-144](https://github.com/ljedrz/nachalnik/blob/95c553873e62175f6ba7634b91f121224ee94e79/nachalnik-providers/src/anthropic.rs#L138-L144). Signed reasoning is sent back in order.
- **Conformance suite.** It replays recorded server streams over a real socket ([conformance.rs L1-25](https://github.com/ljedrz/nachalnik/blob/95c553873e62175f6ba7634b91f121224ee94e79/nachalnik-providers/src/conformance.rs#L1-L25)). A provider change that breaks parsing fails a test, not a review.
- **Context.** Read results are cut to markers once used. The oldest exchanges are dropped at 80% of the window. Every step can be undone. The 0.8 default was re-read ([kamchatka config.rs L60-61](https://github.com/ljedrz/nachalnik/blob/95c553873e62175f6ba7634b91f121224ee94e79/kamchatka/src/config.rs#L60-L61)). The rest is (Space only).
- **Capability rules.** Rules name capabilities such as `fs:read` and `exec:run`. The shell is confined with Landlock and seccomp, so it builds on Linux only.

**Kernel and plugin split**

- Kernel: the `nachalnik` state machine. It is already a kernel with no tools, which fits the plugin policy best of all the bases.
- Plugins: each dialect in `nachalnik-providers`, and every tool, written new.
- Delete: kamchatka's TUI, web and remote layers (about 130k lines).

**Caveats**

- One main author.
- No git or GitHub code.
- The OpenCode provider is not built in. It needs catalog rows like pa-ai's.

### 1.5 open-max: loop and bounded read and search tools

- Repo: [Max17190/open-max](https://github.com/Max17190/open-max/tree/c691b8ece386a280b49c6b42127e5716af12d4fc) at `c691b8ece386a280b49c6b42127e5716af12d4fc`. Rust, MIT, MSRV 1.89. 934 commits in 12 months.
- Role: a base candidate for the read and search tools. Too large to take whole.

**Recommended features**

- One block of named output limits.
- Grep that returns whole code blocks when hits are few.
- A repeat read that returns "unchanged since earlier read".
- An unranged read of a large file returns an outline.
- A headless `--print --json` mode and a `Readonly` approval mode.
- An environment allowlist mode that clears the child environment.

**How it works**

The workspace is 169k lines with tests. The core crate is about 87.6k non-test lines, and `tools.rs` alone is 20.7k lines. The provider layer is `WireApi { ChatCompletions, Responses, Anthropic }` with per-provider `CompatFlags` and `api_key_env` ([providers.rs L10-48](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/providers.rs#L10-L48)). No `opencode` provider was found.

**How each feature works**

- **Named limits.** Grep stops at 100 results, 16 per file and 24 KB. Read returns 500 lines by default, 1,500 at most and 16 KB. Lines are cut at 2,000 characters ([tools.rs L70-102](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/tools.rs#L70-L102)). All limits sit in one place, so a test can assert each one.
- **Block grep.** With 10 or fewer hits in 6 or fewer files, grep returns each hit's whole enclosing symbol, capped at 35 lines ([tools.rs L9765-9805](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/tools.rs#L9765-L9805)). With more hits it returns a dense list and the next step, "narrow with path or glob" ([tools.rs L10306](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/tools.rs#L10306)).
- **Unchanged re-read.** A second read of the same lines returns "[lines a-b unchanged since earlier read]" ([tools.rs L1324](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/tools.rs#L1324)) and costs almost no tokens.
- **Environment allowlist.** The default child scrub removes only `OPENMAX_API_KEY` and loader variables. An allowlist mode calls `env_clear()` and adds back only listed names ([execution.rs L898-960](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/execution.rs#L898-L960)).

**Kernel and plugin split**

- Kernel: none worth taking. The loop is tied to the TUI and to self-extension.
- Plugins: read, grep and ls from `tools.rs`, and the three clients.
- Delete: the TUI, `hooks.rs`, `notes.rs`, `recall`, `refreeze`, self-extension (TOML tools and skills), `chatgpt`, `batch.rs`, `worker.rs`, and most of `compaction.rs` (8.2k lines).

**Caveats**

- Its "structure" is a brace and indent heuristic (`scan_structural_symbols`, [tools.rs L4277](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/tools.rs#L4277)), not tree-sitter.
- No git or GitHub tools.
- The README says "minimal". The core is not.

### 1.6 mirror: runner-up

- Repo: [reflection-oss/mirror](https://github.com/reflection-oss/mirror/tree/8a5ae99d6b50d6d2515b937082fda1a32c00df65) at `8a5ae99d6b50d6d2515b937082fda1a32c00df65`. Rust with a Python CLI, Apache-2.0. 17 commits in 12 months.
- Role: a second-choice base. Its read-only shell check is in section 2.

**Recommended features**

- Ripgrep bundled at build time behind a Cargo feature.
- A hermetic ripgrep run with a timeout.
- Bash output over 30k characters written to a spill file.
- Seven provider modules.

**How it works**

`mirror-agent` is about 55.7k non-test lines. The daemon, sandbox, sandboxd and transcript crates add about 27.5k. The agent runs behind an HTTP and RPC daemon with worktree sessions and an optional microVM.

**How each feature works**

- **Bundled ripgrep.** The `bundled-ripgrep` feature and `MIRROR_BUNDLED_RG` put a ripgrep binary in the build. The run excludes VCS and cache folders and stops after 30 seconds ([ripgrep.rs L17-33](https://github.com/reflection-oss/mirror/blob/8a5ae99d6b50d6d2515b937082fda1a32c00df65/mirror-agent/src/tools/search/ripgrep.rs#L17-L33)). Grep defaults to `head_limit` 250 and caps results at 20k characters ([grep_tool.rs L399-407](https://github.com/reflection-oss/mirror/blob/8a5ae99d6b50d6d2515b937082fda1a32c00df65/mirror-agent/src/tools/search/grep_tool.rs#L399-L407)).
- **Spill file.** Bash output over 30k characters goes to `/tmp/tool-results`, and the model gets the path ([bash_tool.rs L46-51](https://github.com/reflection-oss/mirror/blob/8a5ae99d6b50d6d2515b937082fda1a32c00df65/mirror-agent/src/tools/bash/bash_tool.rs#L46-L51)).
- **Providers.** `anthropic_messages.rs`, `chat_completions.rs`, `responses.rs`, `responses_websocket.rs`, `codex_responses.rs`, `gemini.rs` and `llama_cpp.rs`.

**Kernel and plugin split**

- Kernel: not a good fit. The agent assumes the daemon.
- Plugins: the search tools and the read-only command check.

**Caveats**

- Headless only as `mirror-agent serve`. No one-shot CLI was found.
- `REMOVED_ENVIRONMENT` lists 9 provider and search keys and no `GITHUB_TOKEN` or `GH_TOKEN` ([bash_tool.rs L236-255](https://github.com/reflection-oss/mirror/blob/8a5ae99d6b50d6d2515b937082fda1a32c00df65/mirror-agent/src/tools/bash/bash_tool.rs#L236-L255)).
- No GitHub API code. Low commit count.

### 1.7 goose `oi-kit-providers`: provider crate only

- Repo: [aaif-goose/goose](https://github.com/aaif-goose/goose/tree/1e8021b9d08d997240476e260dbf1ffa71e63626) at `1e8021b9d08d997240476e260dbf1ffa71e63626`. Rust, Apache-2.0. 3,270 commits and 76 releases in 12 months.
- Role: a partial base for providers. The rest of goose is too large.

**Recommended features**

- Declarative provider definitions in JSON.
- OpenCode Zen and Go definitions that already ship.
- A rule that routes some OpenAI models to Responses.
- Large tool results written to a temp file.
- JSON-schema checked final output (`FinalOutputOperation`).

**How it works**

`crates/oi-kit-providers` is about 19k lines, plus `oi-kit-provider-types` at 35.6k. Its only path dependencies are `oi-kit-provider-types` and the optional `oi-kit-local-inference`, so it does not pull in goose itself. The published `oi-kit` crates are pre-1.0 alpha (`0.1.0-alpha.17` in A.md).

**How each feature works**

- **Declarative providers.** A provider is a JSON file whose `engine` is `openai_compatible`, `anthropic_compatible` or `ollama_compatible` ([declarative.rs L113](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-providers/src/declarative.rs#L113)). Goose ships 57 such files. Adding a compatible provider needs no Rust code.
- **OpenCode definitions.** Zen points at `https://opencode.ai/zen/v1`. Go points at `https://opencode.ai/zen/go/v1` with an `x-opencode-session` header ([opencode_go.json](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-providers/src/declarative/definitions/opencode_go.json)).
- **Responses routing.** The OpenAI engine sends a model to Responses when its name matches `o\d+|gpt-(5|6)` ([openai.rs L1974-1980](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-provider-types/src/formats/openai.rs#L1974-L1980)). A name regex is fragile. Whether it matches OpenCode's own routing is (not confirmed).
- **Large results.** Output over 200k characters goes to a temp file and the model gets the path ([large_response_handler.rs L5-45](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/agents/large_response_handler.rs#L5-L45)).

**Kernel and plugin split**

- Kernel: nothing from goose.
- Plugins: the declarative provider format becomes the config format for compatible providers. The two OpenCode files become catalog data.

**Caveats**

- Alpha API. Depend on it only if its API holds still. Otherwise copy the definitions and the routing rule.

### 1.8 Start a new workspace

This is not a harness, but it is a real option and the one A.md and B.md lean to. Write a new Cargo workspace with a small kernel. Copy or depend on the parts above under their MIT or Apache-2.0 licences. Keep a ledger of what was copied and why (see open-interpreter in section 2).

### 1.9 Comparison of the bases

| Base | Layer it covers | Size taken | Licence | Maintainers | OpenCode provider | Main gap |
|---|---|---|---|---|---|---|
| revera | review loop, read-only tools, git, GitHub posting | about 7.4k lines | MIT | one organisation | not confirmed | not a plugin host |
| pa-ai | providers | about 40.8k lines, less after deletes | MIT | Prime Intellect | built in, endpoint conflict | crates.io not confirmed |
| cupel | providers and loop | about 19.8k lines | MIT | one author | by base URL, not confirmed | no git, one author |
| nachalnik | loop runtime and providers | about 23.7k lines | MIT | one main author | no | no tools at all |
| open-max | read and search tools | parts of 20.7k-line `tools.rs` | MIT | one author (not confirmed) | no | heuristic structure, no git |
| mirror | search tools | parts | Apache-2.0 | low activity | no | daemon only |
| goose oi-kit | provider definitions | JSON files and one rule | Apache-2.0 | AAIF | Zen and Go files | alpha API |

---

## 2. Potential ideas

These harnesses are not bases. Each has one or more ideas worth adopting as a plugin or as a kernel rule.

### 2.1 io-harness: safe git on untrusted code

- Repo: [initorigin/io-harness](https://github.com/initorigin/io-harness/tree/5155515013705a8891d2a49a0a4b91b0ed65b0d0) at `5155515013705a8891d2a49a0a4b91b0ed65b0d0` (core of `io-cli`). Rust, Apache-2.0. 125k lines of `src`, too large to fork.

**Recommended features**

- A hardened git subprocess.
- A conservative POSIX-subset shell parser.
- A layered policy where each layer can only tighten.
- Deterministic verification gates.
- Feature-gated Cargo crates that keep the default build small.

**How it works and how each feature works**

io-harness holds the loop, policy, sandbox, git tools and providers for io-cli, which is a terminal UI only.

- **Hardened git.** The git tools build their own argument list, so the model cannot reach push or a history rewrite ([git.rs L58-131](https://github.com/initorigin/io-harness/blob/5155515013705a8891d2a49a0a4b91b0ed65b0d0/src/tools/git.rs#L58-L131)). The child runs with a fixed environment: `GIT_PAGER=cat`, `LC_ALL=C`, `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_GLOBAL=/dev/null` and `GIT_ATTR_NOSYSTEM`. It passes `-c core.hooksPath=/dev/null`, turns `core.fsmonitor` off, and adds `--no-ext-diff --no-textconv`. It refuses a repo whose `.git/config` defines a `filter.*` or `merge.*` driver, and it removes credentials from the child environment. Each of these blocks a way for repository content to run code during a git call.
- **Shell parser.** The parser accepts a POSIX subset. No host shell runs after the parse. Each stage's argument list is checked against the policy, and anything outside the subset is refused by name ([shell.rs L1-40](https://github.com/initorigin/io-harness/blob/5155515013705a8891d2a49a0a4b91b0ed65b0d0/src/tools/shell.rs#L1-L40)).
- **Layered policy.** Read, write, exec and net rules stack in layers. A later layer can remove rights but never add them. A `read-only` posture exists.
- **Verification gates.** Deterministic checks run before a result is accepted ([verify.rs L1-28](https://github.com/initorigin/io-harness/blob/5155515013705a8891d2a49a0a4b91b0ed65b0d0/src/verify.rs#L1-L28)).

Caveat: no OpenAI Responses client was found in `src/provider` (absence not confirmed beyond that search).

### 2.2 agentty: tool effects checked at compile time

- Repo: [agentty-org/agentty](https://github.com/agentty-org/agentty/tree/9b5edd43ac8a516f57364a9a5c5638ac4512e217) at the Space's SHA `9b5edd43ac8a516f57364a9a5c5638ac4512e217`. C++, MIT.

**Recommended features**

- An effect catalog: each tool declares its effects, timeout, output cap and cut strategy.
- Static assertions that check the policy against the catalog.
- A read-only `reviewer` subagent role with a fixed allowlist and a 32-turn cap (Space only).
- Structural tools in `agentty-org/mcp-cpp`: `search_structural`, `outline`, `repo_map` and `find_definition` (Space only).

**How it works and how each feature works**

agentty is a static C++ binary with about 45 tools and the claybin sandbox.

- **Effect catalog.** Each `ToolSpec` row lists the tool's effects (ReadFs, WriteFs, Exec, Net), its timeout, its output cap in characters and a cut strategy (Head, Tail or HeadTail). Read is capped at 80,000 characters with Head and grep at 30,000 with HeadTail ([spec.hpp L176-186](https://github.com/agentty-org/agentty/blob/9b5edd43ac8a516f57364a9a5c5638ac4512e217/include/agentty/tool/spec.hpp#L176-L186)).
- **Static checks.** `static_assert`s compare the policy with the catalog at build time ([spec.hpp L630-645](https://github.com/agentty-org/agentty/blob/9b5edd43ac8a516f57364a9a5c5638ac4512e217/include/agentty/tool/spec.hpp#L630-L645)). In Rust, a `const` assertion over a tool table can prove that a build has no WriteFs or Exec tool. That proof holds only for plugins compiled into the binary. Plugins loaded at run time need a run-time check of declared effects.

### 2.3 mirror: read-only command check and tool metadata

- Repo: see section 1.6.

**Recommended features**

- A classifier that passes a shell command only if it is read-only.
- Tool output that carries metadata the model does not see.

**How each feature works**

- **Read-only command check.** A command is auto-approved only if every simple command is on a program allowlist. Git subcommands are limited to `blame`, `diff`, `grep`, `log`, `ls-files`, `rev-parse`, `show` and `status`, and `--ext-diff`, `--output` and `--textconv` are refused. `find` and `rg` flags that run code are refused. Every path argument must resolve inside the allowed roots ([read_only_command.rs L1-37](https://github.com/reflection-oss/mirror/blob/8a5ae99d6b50d6d2515b937082fda1a32c00df65/mirror-agent/src/tools/bash/read_only_command.rs#L1-L37), hook at [bash_tool.rs L126-132](https://github.com/reflection-oss/mirror/blob/8a5ae99d6b50d6d2515b937082fda1a32c00df65/mirror-agent/src/tools/bash/bash_tool.rs#L126-L132)). For review, use this check to refuse a command, not only to skip a prompt.
- **Tool metadata.** `ToolOutput` keeps `touched`, `exit_code`, `timed_out` and `duration` beside the content ([tool_output.rs L1-26](https://github.com/reflection-oss/mirror/blob/8a5ae99d6b50d6d2515b937082fda1a32c00df65/mirror-agent/src/tools/tool_output.rs#L1-L26)). The harness can log it and attach it to findings as evidence without spending model tokens.

### 2.4 kamchatka: search that says when it stopped

- Repo: [ljedrz/nachalnik](https://github.com/ljedrz/nachalnik/tree/95c553873e62175f6ba7634b91f121224ee94e79), `kamchatka/`.

**Recommended features**

- Search capped by match count, not by bytes.
- A clamped argument reported to the model.
- Errors that name the two ways out.

**How each feature works**

- **Match caps.** Grep stops at 100 matches, glob at 200 paths, and lines are cut at 200 characters. The tool says that it stopped and how many results it did not show ([search.rs L42-68](https://github.com/ljedrz/nachalnik/blob/95c553873e62175f6ba7634b91f121224ee94e79/kamchatka/src/tools/search.rs#L42-L68)). The model knows the result is partial, which a byte cut in the middle of a line does not tell it.
- **Clamped arguments.** When the tool lowers an argument the model asked for, the result says so.
- **Errors with a next step.** Each error names two ways to continue ([search.rs L856-901](https://github.com/ljedrz/nachalnik/blob/95c553873e62175f6ba7634b91f121224ee94e79/kamchatka/src/tools/search.rs#L856-L901)).

### 2.5 open-max: cheap search before read

- Repo: see section 1.5. The block grep, the unchanged re-read and the large-file outline are described there. Swap its brace heuristic for tree-sitter blocks from `omp-ast` (section 3.1).

### 2.6 aider: repo map ranked with PageRank

- Repo: [Aider-AI/aider](https://github.com/Aider-AI/aider/tree/5dc9490bb35f9729ef2c95d00a19ccd30c26339c) at `5dc9490bb35f9729ef2c95d00a19ccd30c26339c`. Python, Apache-2.0.

**Recommended features**

- A repo map built from tree-sitter tags and ranked with personalized PageRank.
- A binary search that fits the map into a token budget.

**How it works and how each feature works**

aider has no tool loop. It parses its edit format from the reply text.

- **Ranking.** Tree-sitter tags give definitions and references. They form a graph of identifiers between files, and personalized PageRank ranks the files ([repomap.py L365-525](https://github.com/Aider-AI/aider/blob/5dc9490bb35f9729ef2c95d00a19ccd30c26339c/aider/repomap.py#L365-L525)). For review, seed the personalization with the files and identifiers in the diff, so the map shows the code the change touches first.
- **Token fit.** A binary search picks the largest map that fits the budget ([repomap.py L629-700](https://github.com/Aider-AI/aider/blob/5dc9490bb35f9729ef2c95d00a19ccd30c26339c/aider/repomap.py#L629-L700)).

### 2.7 Codex: review rubric and typed findings

- Repo: [openai/codex](https://github.com/openai/codex/tree/3ce49efb2151da65cd03d45b6ba46441b7edcfcd) at `3ce49efb2151da65cd03d45b6ba46441b7edcfcd`. Rust, Apache-2.0. 6,467 `.rs` files. Responses-only provider layer, no Anthropic support.

**Recommended features**

- A review rubric.
- Typed findings with priority, confidence and a code location.
- A review subagent with most tools turned off.
- A three-step tolerant parse of the model's output.
- The merge-base SHA computed before the run and put in the prompt.

**How each feature works**

- **Rubric.** Flag only bugs the change introduced. Name the affected code instead of guessing. Write one paragraph per finding. Keep line ranges to 5 to 10 lines. Tag each finding P0 to P3, and give an `overall_correctness` verdict ([rubric.md L1-95](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/prompts/templates/review/rubric.md#L1-L95)).
- **Typed findings.** `ReviewOutputEvent` and `ReviewFinding` hold title, body, `confidence_score`, priority and `code_location{absolute_file_path, line_range}` ([protocol.rs L4041-4081](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/protocol/src/protocol.rs#L4041-L4081)).
- **Locked-down subagent.** The review task turns off web search, collaboration and multi-agent tools, and pins the approval policy to Never ([tasks/review.rs L98-120](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L98-L120)).
- **Tolerant parse.** Parse the whole output as JSON. If that fails, parse the first `{…}` substring. If that fails, keep the text as a plain fallback ([review.rs L187-209](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L187-L209)).
- **Merge base.** The harness, not the model, computes the merge-base SHA ([review_request.rs L20-32](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/prompts/src/review_request.rs#L20-L32)).

### 2.8 swival: a refuter pass and provider-only network

- Repo: [Swival/swival](https://github.com/Swival/swival/tree/65c57ebc92d60dda0c60927c3682238f775cd656) at `65c57ebc92d60dda0c60927c3682238f775cd656`. Python, MIT.

**Recommended features**

- A read-only reviewer agent that must end with `VERDICT: ACCEPT` or `VERDICT: RETRY`.
- Network access limited to the model provider.
- Tool-call repair and a compaction ladder for small models (not read).

**How each feature works**

- **Refuter.** A second agent gets only `read_file`, `read_multiple_files`, `list_files`, `grep`, `outline`, `think` and `todo`. It is told not to trust the first agent's claims, and it must end with one of two verdicts ([reviewer.py L20-44](https://github.com/Swival/swival/blob/65c57ebc92d60dda0c60927c3682238f775cd656/swival/reviewer.py#L20-L44), [worktree.py L482-492](https://github.com/Swival/swival/blob/65c57ebc92d60dda0c60927c3682238f775cd656/swival/worktree.py#L482-L492)). For review, run each finding through such a refuter before posting. ByteMark's `docs-refuter` agent already does this for docs.
- **Provider-only network.** `network="provider-only"` runs agent subprocesses in a jail that blocks the network ([session.py L446-455](https://github.com/Swival/swival/blob/65c57ebc92d60dda0c60927c3682238f775cd656/swival/session.py#L446-L455)). If the harness keeps any process tool, deny it the network.

### 2.9 SWE-agent: the ACI rules

- Repo: [SWE-agent/SWE-agent](https://github.com/SWE-agent/SWE-agent/tree/3ea751c087f32b16e039a2233dd6eefecef325d5) at `3ea751c087f32b16e039a2233dd6eefecef325d5`. Python, MIT. The original agent-computer interface (ACI) harness.

**Recommended features**

- Truncation messages that say how much was cut and what to run instead.
- Search that refuses too-wide queries with "Please narrow your search".
- A file map that hides long function bodies.
- History processors that elide old observations.
- A staged submit gate and a `RetryAgent` with a reviewer and a chooser.
- Tools grouped in YAML bundles (section 4).

**How each feature works**

- **Truncation messages.** [agents.py L69-79](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/agent/agents.py#L69-L79).
- **Narrow your search.** `search_dir` refuses more than 100 files ([search_dir L29-31](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/tools/search/bin/search_dir#L29-L31)).
- **File map.** `filemap` uses tree-sitter to elide long function bodies ([filemap L25-45](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/tools/filemap/bin/filemap#L25-L45)).
- **Old observations.** `LastNObservations` keeps the last N tool results in full and elides the rest ([history_processors.py L85](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/agent/history_processors.py#L85)).
- **Submit gate.** The submit tool returns review messages before it accepts a submission ([submit L33-45](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/tools/review_on_submit_m/bin/submit#L33-L45)). `RetryAgent` runs attempts and lets a reviewer and a chooser pick one ([reviewer.py L91-144](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/agent/reviewer.py#L91-L144)).

### 2.10 oh-my-pi: line anchors tied to a file snapshot

- Repo: [can1357/oh-my-pi](https://github.com/can1357/oh-my-pi/tree/6db4edd21a3df136a0609e4f59028674f1f761f3) at `6db4edd21a3df136a0609e4f59028674f1f761f3`. TypeScript with Rust crates, MIT. Its crates are in section 3.1.

**Recommended features**

- Hashline: read and grep results carry `[PATH#TAG]` with a 4-hex snapshot hash.
- `reviewer` and `security-reviewer` subagents (Space only).

**How each feature works**

- **Hashline.** An edit that cites a stale tag is refused ([docs/tools/edit.md L55](https://github.com/can1357/oh-my-pi/blob/6db4edd21a3df136a0609e4f59028674f1f761f3/docs/tools/edit.md#L55)). The mechanism comes from the doc and the Space; the code was (not read). For review, each finding cites `path#tag:line`, and a verifier rejects a finding whose tag does not match the reviewed commit.

### 2.11 grounded-harness: loop guards

- Repo: [kruschdev/grounded-harness](https://github.com/kruschdev/grounded-harness/tree/53b8fd5021bdeabdab1262f73e1482a860ec2c4a) at `53b8fd5021bdeabdab1262f73e1482a860ec2c4a`. JavaScript, MIT. A harness-control library and MCP server.

**Recommended features**

- A spin-loop blocker for repeated calls.
- A memoized result for repeated reads.
- A stop gate that repairs the final answer once, only for objective defects.

**How each feature works**

- **Spin-loop blocker.** Call arguments are hashed after comments and whitespace are normalized ([grounded-session-engine.js L343](https://github.com/kruschdev/grounded-harness/blob/53b8fd5021bdeabdab1262f73e1482a860ec2c4a/src/grounded-session-engine.js#L343)). A repeated failing call returns `BLOCK_SPIN_LOOP` ([L3266-3277](https://github.com/kruschdev/grounded-harness/blob/53b8fd5021bdeabdab1262f73e1482a860ec2c4a/src/grounded-session-engine.js#L3266-L3277)).
- **Memoized reads.** A repeat read returns `MEMOIZED_PRIOR_READ` ([L3629](https://github.com/kruschdev/grounded-harness/blob/53b8fd5021bdeabdab1262f73e1482a860ec2c4a/src/grounded-session-engine.js#L3629)).
- **Defect-only repair.** `inspectOutputDefects` checks the final answer for objective defects and allows one repair ([L653](https://github.com/kruschdev/grounded-harness/blob/53b8fd5021bdeabdab1262f73e1482a860ec2c4a/src/grounded-session-engine.js#L653)). For review: one repair turn only when the findings JSON fails the schema, and no "are you sure?" nudges.

### 2.12 continue: one rule file, one bounded worker

- Repo: [continuedev/continue](https://github.com/continuedev/continue/tree/5522c6f44ca0ac3528b37244818fbfa39b5af470) at `5522c6f44ca0ac3528b37244818fbfa39b5af470`. TypeScript, Apache-2.0.

**Recommended features**

- Review agents defined as Markdown files in the repo.
- One forked worker per review agent, each in its own worktree.
- A worker prompt that keeps to changed lines and says when the diff was cut.

**How each feature works**

- **Agent files.** `cn review` resolves review agents from `--agent` flags, then the Hub, then local `.continue/agents/*.md` and `.continue/checks/*.md` ([resolveReviews.ts L13-20](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/resolveReviews.ts#L13-L20)). A repo adds a review check by adding a file, which is the shape the plugin policy asks for.
- **Forked workers.** Each agent runs in a forked process in its own worktree ([review.ts L30-60](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review.ts#L30-L60)). The harness merges the results.
- **Changed lines only.** [reviewWorker.ts L49-80](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/reviewWorker.ts#L49-L80).

### 2.13 agent8088: checks before "done"

- Repo: [palindrome-rl/AGENT8088](https://github.com/palindrome-rl/AGENT8088/tree/32ad2e7b0e79914f040aefe9aec9bed00763c25b) at `32ad2e7b0e79914f040aefe9aec9bed00763c25b`. Python, MIT.

**Recommended features**

- Deterministic checks on any reply that has no tool call, with a fixed continuation budget.

**How it works**

When the model replies with no tool call, the harness runs checks and refuses a "done" that the evidence does not support ([completion.py L1-12](https://github.com/palindrome-rl/AGENT8088/blob/32ad2e7b0e79914f040aefe9aec9bed00763c25b/src/agent8088/completion.py#L1-L12)). For review: reject a finding whose file or line is missing or outside the diff before the final answer is accepted.

### 2.14 fly-swe: build the environment from an allowlist

- Repo: [stateway-io/fly-swe](https://github.com/stateway-io/fly-swe/tree/9d5e5a4f01843f54cafb6d32c30f744b7cc59123) at `9d5e5a4f01843f54cafb6d32c30f744b7cc59123`. Python, **AGPL-3.0**: take the idea only, not the code.

**Recommended features**

- The agent environment built from an allowlist.
- The harness alone owns git.

**How it works**

A webhook service runs mini-swe-agent on labelled issues. It builds the agent's environment from an allowlist, because a list of known secrets is never complete ([environment.py L24-115](https://github.com/stateway-io/fly-swe/blob/9d5e5a4f01843f54cafb6d32c30f744b7cc59123/src/issue_agent/runner/environment.py#L24-L115)). ByteMark's scan step already does this (`minimal_scan_env`). Its model step does not (report WO-3.12).

### 2.15 exo: tokens outside the agent

- Repo: [exoharness/exo](https://github.com/exoharness/exo/tree/1737d65da372c6dc4c83a4f489b199e292867168) at `1737d65da372c6dc4c83a4f489b199e292867168`. Rust, MIT. 147k lines.

**Recommended features**

- An egress proxy that adds credentials outside the sandbox.

**How it works**

The agent never holds a token. The proxy adds it to outgoing requests for allowed origins ([egress/mod.rs L1-6](https://github.com/exoharness/exo/blob/1737d65da372c6dc4c83a4f489b199e292867168/crates/exoharness/src/egress/mod.rs#L1-L6), [credential_policy.rs](https://github.com/exoharness/exo/blob/1737d65da372c6dc4c83a4f489b199e292867168/crates/exoharness/src/credential_policy.rs)). A harness with no shell needs less than this. The rule it confirms: GitHub and model tokens live only in the host process, bound to one origin each.

### 2.16 mistral-vibe: a core with no I/O

- Repo: [mistralai/mistral-vibe](https://github.com/mistralai/mistral-vibe/tree/56f94359c8eceeb1480aed507d18c181400fbfb8) at `56f94359c8eceeb1480aed507d18c181400fbfb8`. Python CLI on a Rust core, Apache-2.0.

**Recommended features**

- A deterministic core that emits actions, and a separate runtime that executes them.

**How it works**

The core is a state machine that emits actions (`CompletionActionKind::{Agent, Compaction}`) with time and seed passed in. The runtime runs each action and feeds the result back ([action.rs L1-40](https://github.com/mistralai/mistral-vibe/blob/56f94359c8eceeb1480aed507d18c181400fbfb8/harness/core/src/core/step_protocol/action.rs#L1-L40), [ADR 0002](https://github.com/mistralai/mistral-vibe/blob/56f94359c8eceeb1480aed507d18c181400fbfb8/docs/adr/0002-core-engine-and-delivery-surfaces.md)). Tests can replay a whole review with no network.

Anti-pattern to avoid: its `action.yml` passes `MISTRAL_API_KEY` as an environment variable to an agent that has a shell ([action.yml L50-57](https://github.com/mistralai/mistral-vibe/blob/56f94359c8eceeb1480aed507d18c181400fbfb8/action.yml#L50-L57)).

### 2.17 open-interpreter: a ledger for forked code

- Repo: [openinterpreter/openinterpreter](https://github.com/openinterpreter/openinterpreter/tree/95fba1197093e999e29109ed7646ee67fcc5d1ed) at `95fba1197093e999e29109ed7646ee67fcc5d1ed`. A Codex fork in Rust, Apache-2.0, 145 crates.

**Recommended features**

- A fork-delta ledger.
- Chat and Messages adapters in a separate crate.

**How it works**

[FORK_DELTA.md](https://github.com/openinterpreter/openinterpreter/blob/95fba1197093e999e29109ed7646ee67fcc5d1ed/FORK_DELTA.md) gives one reason for each upstream path the fork changes. The added wire formats live in [chat-wire-compat](https://github.com/openinterpreter/openinterpreter/blob/95fba1197093e999e29109ed7646ee67fcc5d1ed/codex-rs/chat-wire-compat/README.md), apart from the upstream code. If pa-ai or the oh-my-pi crates are copied in, keep a ledger like this one.

### 2.18 cupel: ranked search and read ids

- Repo: see section 1.3. The ranked grep, the observation ids and the trust gate on project files are ideas to take even if cupel is not the base.

### 2.19 pi: hooks around tool calls and a read-only tool set

- Repo: [earendil-works/pi](https://github.com/earendil-works/pi/tree/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058) at `2d39829e4ad0aaebe810b1fab7fe8aa6aa988058`. TypeScript, MIT. 11,257 commits and 263 releases in 12 months.

**Recommended features**

- `beforeToolCall` and `afterToolCall` hooks.
- `createReadOnlyTools`: `read`, `grep`, `find` and `ls`, with no shell.
- A loop that refuses tool calls when the model stopped for length.
- An extension-first design (section 4).

**How each feature works**

- **Hooks.** The loop in `agent-loop.ts` (952 lines) calls `beforeToolCall` and `afterToolCall` around each call, and supports steering and follow-up hooks ([agent-loop.ts L172-330](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/agent/src/agent-loop.ts#L172-L330)). This is the same gate as nachalnik's `Ready` state, written as a hook.
- **Read-only tools.** `createReadOnlyTools` builds the four tools ([tools/index.ts L95-211](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/tools/index.ts#L95-L211)). Output stops at 2,000 lines or 50 KB, grep at 100 matches, find at 1,000 and ls at 500.
- **Length stop.** When `stopReason === "length"`, the loop does not run the cut-off tool calls.

Pi has no permission system. Its README says it "runs with the permissions of the user and process that launched it."

### 2.20 goose: schema-checked final output

- Repo: see section 1.7.

**Recommended features**

- `FinalOutputOperation`: the run ends only with JSON that passes a schema.
- MCP extensions (section 4).

**How it works**

Goose's loop is an operation list of 25 or more steps in `oi-kit-agent`. `FinalOutputOperation` checks the final output against a JSON schema ([machine.rs L169-273](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/machine.rs#L169-L273)). The `developer` extension's shell inherits the full parent environment, which a review harness must not copy.

### 2.21 OpenCode: the incumbent

- Repo: [anomalyco/opencode](https://github.com/anomalyco/opencode/tree/891bb1ba27226896e237752663fa4d9e5067ed1d) at `891bb1ba27226896e237752663fa4d9e5067ed1d` (v2.4.5). TypeScript, MIT.

**Recommended features**

- Every built-in tool registered as an internal plugin.
- One output limit for all tools, with the full output in a spill file.
- Plugin hooks in six domains, including a hook that can reject a tool call.
- A model catalog from models.dev, refreshed at run time.
- A non-interactive NDJSON event stream with token counts in `step_finish`.

**How each feature works**

- **Tools as internal plugins.** `read`, `grep`, `glob`, `shell`, `edit`, `write`, `patch`, `webfetch`, `websearch`, `subagent`, `skill`, MCP and Code Mode are all internal plugins ([internal.ts L205-253](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/plugin/internal.ts#L205-L253)). This is the policy the new harness asks for, already used by the incumbent.
- **Output limit.** Every tool result stops at 2,000 lines or 50 KiB, and the full output goes to a file ([tool-output.ts L13-124](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/tool-output.ts#L13-L124)).
- **Hooks.** Six domains: aisdk, session, permission, push, shell and tool. `execute.before` can reject a call ([hooks.ts L15-20](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/plugin/hooks.ts#L15-L20)).
- **Catalog.** A models.dev snapshot (332 providers, 10,662 models) refreshed every 5 minutes. Pure data changes need no code change.

Lesson to carry over: OpenCode loads `opencode.json`, `.opencode` plugins and `.claude` skills from the checked-out PR and ranks them above ByteMark's config, with no trust gate (report WO-3.14). A new harness that loads repo plugins must decide which git ref they come from.

### 2.22 mini-swe-agent: the smallest loop

- Repo: [SWE-agent/mini-swe-agent](https://github.com/SWE-agent/mini-swe-agent/tree/04d809ceab9df28f9adaed044884180159172930) at `04d809ceab9df28f9adaed044884180159172930`. Python, MIT.

**Recommended features**

- Exit conditions for step count, cost and wall time.
- The whole agent configured from one YAML file.

**How it works**

`DefaultAgent` is a 190-line `while True` loop with one bash tool. It ends on a submit marker, `step_limit`, `cost_limit`, `wall_time_limit_seconds` or three format errors ([default.py L88-157](https://github.com/SWE-agent/mini-swe-agent/blob/04d809ceab9df28f9adaed044884180159172930/src/minisweagent/agents/default.py#L88-L157)). Prompts and limits live in `mini.yaml` ([mini.yaml L1-128](https://github.com/SWE-agent/mini-swe-agent/blob/04d809ceab9df28f9adaed044884180159172930/src/minisweagent/config/mini.yaml#L1-L128)). Its bash tool inherits `os.environ`, so it is a size reference only.

### 2.23 Review bots from the first study (R7)

These are not harnesses on harness-lens. Report section 5.6 surveyed them.

- **PR-Agent** ([The-PR-Agent/pr-agent](https://github.com/The-PR-Agent/pr-agent/tree/c5af43a14fc9830574e37edce3b7a85a31d68555), MIT). No tool loop. It packs the diff and context into a token budget (`AttemptTokenBudget`) before the call, parses YAML output into a Pydantic `PRReview`, and switches models on `FallbackEligibleError` ([pr_reviewer.py L1985-2025](https://github.com/The-PR-Agent/pr-agent/blob/c5af43a14fc9830574e37edce3b7a85a31d68555/pr_agent/commands/pr_reviewer.py#L1985-L2025)). Idea: a deterministic context pack is a plugin that runs before the loop, like ByteMark's scans.
- **claude-code-action** ([anthropics/claude-code-action](https://github.com/anthropics/claude-code-action/tree/d305b0f28abc435c6c13fb5a49abec683fbfc74f)). It blocks 50 or more commands on untrusted PRs and its own comment says the list "cannot cover every command, for example a repository's own scripts" ([untrusted-pr.ts L10-78](https://github.com/anthropics/claude-code-action/blob/d305b0f28abc435c6c13fb5a49abec683fbfc74f/src/github/validation/untrusted-pr.ts#L10-L78)). Lesson: leave the shell out rather than deny parts of it.
- **codex-action** ([openai/codex-action](https://github.com/openai/codex-action/tree/7c536bb5d85a1862fb9196883f1e73ac7f857114)). An API-key proxy and a `drop-sudo` step ([action.yml L59-120](https://github.com/openai/codex-action/blob/7c536bb5d85a1862fb9196883f1e73ac7f857114/action.yml#L59-L120)). Idea: keep the key in a proxy the agent cannot read.
- **baloo-bear** ([bluebear-io/baloo-bear](https://github.com/bluebear-io/baloo-bear/tree/4b1db7a57efe24dc5a6d10fa80430dbb5895fafe)). Runs pi in read-only RPC mode ([pi_runtime.py L1-10](https://github.com/bluebear-io/baloo-bear/blob/4b1db7a57efe24dc5a6d10fa80430dbb5895fafe/baloo/agent/pi_runtime.py#L1-L10)).
- **argus** ([Meru143/argus](https://github.com/Meru143/argus/tree/da1f842de2aa151e67d8887023525b2bc841da75)). A prompt pipeline on Rust analysis crates, with an `argus-mcp` server. Idea: the same analysis code serves the pipeline and an MCP server.

### 2.24 Ideas seen only in the Space data

These were not read in source. Check them before relying on them.

- **mastracode** ([mastra-ai/mastra](https://github.com/mastra-ai/mastra), `mastracode/`). A judge-gated `/goal` loop. The judge prompt is at [objective.ts L55](https://github.com/mastra-ai/mastra/blob/aa82a4a7858c637f654be24391ff306dcb568c00/packages/core/src/agent/goal/objective.ts#L55). The anchor was checked; the loop was not read. Modes are set by tool allowlists.
- **tardigrade** ([clavia-labs/tardigrade](https://github.com/clavia-labs/tardigrade)). Every tool call is journaled and can be replayed.
- **crush** ([charmbracelet/crush](https://github.com/charmbracelet/crush)). Eight LSP tools and a read-only task agent. Licence FSL-1.1-MIT. Source (not read).
- **gemini-cli** ([google-gemini/gemini-cli](https://github.com/google-gemini/gemini-cli)). A TOML policy engine. Section 4 covers it.
- **deepseek-harness** ([deepseek-ai/deepseek-harness](https://github.com/deepseek-ai/deepseek-harness)). "Everything is a plugin" on the Cordis framework. Section 4 covers it.

---

## 3. Other useful components

These are parts, not harnesses or ideas: crates and files to depend on or copy.

### 3.1 oh-my-pi `crates/ast` and `crates/vcs`

- Repo: [can1357/oh-my-pi](https://github.com/can1357/oh-my-pi/tree/6db4edd21a3df136a0609e4f59028674f1f761f3) at `6db4edd21a3df136a0609e4f59028674f1f761f3`. MIT ([crates/ast/LICENSE](https://github.com/can1357/oh-my-pi/blob/6db4edd21a3df136a0609e4f59028674f1f761f3/crates/ast/LICENSE)). The repo is about 950 MB; files were read with `gh api`.

**Recommended features**

- `omp-ast`: ast-grep and tree-sitter with 17 linked grammars, and `outline`, `search`, `block`, `summary` and `parse_cache` modules.
- `omp-vcs`: git through `gix`, with a git CLI fallback, and capped read functions.

**How each feature works**

- **omp-ast.** It depends on `ast-grep-core` and `tree-sitter` with 17 linked grammars. A `wasm` feature, on by default, loads more grammars through wasmtime ([crates/ast/Cargo.toml](https://github.com/can1357/oh-my-pi/blob/6db4edd21a3df136a0609e4f59028674f1f761f3/crates/ast/Cargo.toml)). `pub fn outline(source, lang)` returns a file's symbol outline ([outline.rs L149](https://github.com/can1357/oh-my-pi/blob/6db4edd21a3df136a0609e4f59028674f1f761f3/crates/ast/src/outline.rs#L149)). A review tool can use `outline` for the large-file case and `block` for open-max-style block grep. Turn off `wasm` to drop wasmtime. It depends on `omp-xfs` and `omp-vfs`, which must be copied or replaced.
- **omp-vcs.** `git/read.rs` has head, branches, `log_subjects`, `log_onelines`, `merge_base`, `ls_tree`, `ls_files` and `commit_details`, with byte caps ([crates/vcs/Cargo.toml](https://github.com/can1357/oh-my-pi/blob/6db4edd21a3df136a0609e4f59028674f1f761f3/crates/vcs/Cargo.toml)). It also depends on `jj-lib`. Delete `mutate.rs` (173 KB) and `jj/`. It depends on `omp-iso` and `xutf`.

**Caveats**

- A `blame` function was not found in `read.rs`. Read-at-revision is (not confirmed). Add both on `gix` directly.
- `diff.rs` (82 KB) and `patch.rs` were (not read) in depth.

### 3.2 Provider parts

- **goose OpenCode definitions**: `opencode_go.json` and `opencode_zen.json` in [oi-kit-providers definitions](https://github.com/aaif-goose/goose/tree/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-providers/src/declarative/definitions). Use them as catalog data.
- **pa-ai `faux/` and `transform_messages.rs`**: a fake provider for tests and a history transform between wire formats (section 1.2).
- **nachalnik-providers conformance suite**: recorded stream replays for each dialect (section 1.4).
- **OpenCode's catalog file** [catalog/opencode.json](https://github.com/anomalyco/opencode/blob/e9b6e19e117a8ac483cc5ab90974ee1c802ba29a/packages/ai/src/providers/catalog/opencode.json): at `e9b6e19` it lists 70 `chat-completions`, 26 `messages`, 38 `responses`, 3 `generate-content`, 9 `interactions` and 1 `mistral-chat` models. It is the reference for which wire format each OpenCode model needs.

### 3.3 Search parts

- **mirror's bundled ripgrep** (section 1.6): a Cargo feature that ships the `rg` binary.
- **agentty's `mcp-cpp`** structural tools (Space only), at `agentty-org/mcp-cpp` @ `1bc38fb84959e224996a602dfa0792b33cb8af99`.

### 3.4 Crates named in the study

Report section 8.1 checked these on crates.io on 2026-12-10. The report gives versions, release counts and licences.

- Git: `gix` (pure Rust; no unified text patch, no rename blame) and `git2` (libgit2).
- GitHub API: `octocrab`.
- Search: `grep-searcher`, `grep-regex`, `grep-matcher`, `grep-printer` and `ignore`.
- jq: `jaq-core`, `jaq-std` and `jaq-json`. They need caller-enforced time, memory and stack limits.
- Code structure: `tree-sitter`, `tree-sitter-tags`, `ast-grep-core` and `ast-grep-language`.
- HTTP and streams: `reqwest`, `tokio` and `eventsource-stream`.
- MCP: `rmcp`.
- Candidate extra tools (report 8.3): `scip`, `tokei`, `kingfisher-scanner` (secrets), `rustsec` and `lcov`. `difftastic` is a binary only.

### 3.5 ByteMark's own parts

The incumbent is also a source of components. 3,032 of the 4,314 lines in `bytemark/` do not depend on the harness (report WO-3.5):

- `route.py`: label routing, model tiers, and the skip rules for drafts, forks, bots and untrusted authors.
- `scans.py` and the four scan scripts: deterministic scans run before the model in a token-free environment.
- `post_review.py`: posting with bounded fields, inline comments only on new hunk lines, and a fallback from inline to body-only to a plain comment.
- `skills/docs-drift-review/scripts/quote_check.py`: the word-for-word quote check.
- `agents/*.md`, `skills/`, `workflows/*.json`: the review prompts, skills and routing data. Each is a candidate plugin of the "prompt pack" kind.

---

## 4. Plugin and configuration precedents

This section summarizes `design/notes/plugin-precedents.md`. That file holds the evidence and permalinks.

### 4.1 How ten harnesses build plugins

| Harness | Plugin unit | In or out of process | Config format | Trust gate for project plugins | How a user turns one on or off |
|---|---|---|---|---|---|
| pi | TS or JS module that exports a factory; packages bundle extensions, skills and prompts | in | JSON `settings.json`, user and project | yes: `.pi/*` loads after a trust decision (default "ask") | `extensions` list with `-builtin:<name>`, `+path`, `-path` |
| opencode | TS or JS module (`Plugin.define`); built-in tools are internal plugins | in | JSON or JSONC `opencode.json` at several levels | none: `.opencode/plugins/` loads unless `OPENCODE_DISABLE_PROJECT_CONFIG` is set | `plugins` array (`-id`, `*`), `policies` `plugin.use` |
| goose | MCP server (builtin, platform, stdio, HTTP); a provider is a JSON file | both | YAML `config.yaml`; JSON custom providers | none found | `extensions.<key>.enabled`, `available_tools` |
| SWE-agent | tool bundle folder: `config.yaml`, `bin/` scripts, `install.sh` | out (in a Docker sandbox) | YAML | not needed: bundles come from operator config | list entry in `agent.tools.bundles` |
| open-max | one file per tool: TOML or JSON manifest, or a script with a header | out, not sandboxed | TOML, Markdown front matter | yes: project path in `~/.openmax/trust.json` | file presence; deny rules |
| revera | no code plugins: Markdown skill files per defect class, a playbook, one YAML config | in | YAML `revera.yaml` with profiles | yes: in Action mode, config, guidance and repo skills come from the PR base commit | `enabled: false` in skill front matter; `review.*` keys |
| continue | one Markdown file per check | out (forked worker, no sandbox) | Markdown with YAML front matter | none: read from the PR checkout | file presence |
| gemini-cli | TOML policy rules; extensions with MCP servers, commands, hooks | rules in, MCP out | TOML, JSON | folder trust plus a policy hash | `gemini extensions disable` |
| deepseek-harness | Cordis plugin (TS module with `apply(ctx)`), shipped in bundles | in | layered YAML `cordis.patch.yml` | none found | `disabled: true` per row `id` |
| Codex | MCP server, `SKILL.md` skill, marketplace plugin | MCP out, review in | TOML `config.toml` at several levels | yes: `trust_level` per project path | `mcp_servers.<n>.enabled`, `enabled_tools`, `[[skills.config]] enabled` |

Evidence and permalinks for each row are in `notes/plugin-precedents.md`.

### 4.2 Patterns seen in more than one harness

- **Built-in features use the same plugin switch as outside ones.** pi, opencode, goose and deepseek-harness all do this. It is the shape policy A1 asks for.
- **A manifest declares the tool's schema, and the harness runs it.** SWE-agent bundles, open-max TOML manifests and MCP servers.
- **Rules and checks are Markdown files with YAML front matter.** revera skills, continue checks and `SKILL.md` in Codex, open-max, pi and deepseek-harness. ByteMark's `agents/*.md` and `skills/` already have this shape.
- **Layered config where a later layer wins.** SWE-agent, revera, Codex, deepseek-harness and opencode.
- **Security settings resolve the other way.** In opencode the broadest `policies` file wins, and a repo cannot lift a global deny. gemini-cli tiers never let a lower tier outrank a higher one. Codex and pi keep trust settings in user config only. The new harness needs the same rule: a repo layer can change behavior but cannot loosen a safety setting.
- **A trust gate before repo config loads.** pi, Codex, open-max and gemini-cli store a trust decision. revera reads repo content from the base commit instead, which fits CI, where there is no person to ask.

### 4.3 Security problems seen

- opencode, goose, continue and deepseek-harness load project plugins, checks or skills with no trust step.
- The continue review worker allows all tools, including bash and writes.
- goose's default mode approves every tool call.
- open-max's read-only mode blocks only tools that declare `mutating = true`, so an undeclared tool passes.
- SWE-agent bundles have no read-only flag.

### 4.4 What this means for the new harness

revera's event mode is the closest precedent for requirement A7. `ConfigOrigin::Base` reads a config path inside the checkout from "the immutable base revision, never the PR head" ([cli.rs L228-236](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/cli.rs#L228-L236)). Guidance and repo skills come from the "immutable base commit, never the PR head" ([guidance.rs L1-3](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/guidance.rs#L1-L3)). Repo skills are discovered under `.agents/skills`, `.claude/skills` and `.opencode/skills`, capped at 80 skills.

---

## 5. Harnesses set aside

A.md and B.md read these and found nothing to adopt for a review harness. The reason is given for each.

| Harness | Reason |
|---|---|
| atc | Scala, code-as-action through one `run_scala` tool |
| claude-code | Closed source |
| cline | General agent across SDK, IDE and CLI |
| codealta | .NET desktop and TUI first |
| copilot-vscode | IDE only |
| cuga-agent | Enterprise CodeAct agent |
| deepagents | LangChain middleware stack |
| grok-build | About 2.0M lines; doom-loop signals come from the Grok server |
| hermes-agent | General agent with memory and messaging gateways |
| kilo-code | OpenCode fork |
| kimi-code | DI-scoped engine with a 128-way swarm |
| krusch-coding-harness | Built around edits |
| leon | Personal assistant |
| letta-code | Bound to a Letta server |
| mercury-cli | About 60 tools and 85 providers; too large |
| minimax-code | Claude-Code-style tools on a copied pi loop |
| nodecode | Common Lisp image whose one tool is `eval` |
| openclaw | Personal assistant with messaging channels |
| openhands | Event-sourced SDK with Docker workspaces |
| qwen-code | Gemini CLI fork |
| tau | Python port of pi |
| zcode | GLM agent that tracks Claude Code |
