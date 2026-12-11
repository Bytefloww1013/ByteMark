# Plugin, extension and declarative-config precedents

Check date: 2026-12-10. Scope: this note describes how ten existing agent harnesses implement plugins, extensions and declarative configuration. It does not design the new Rust review harness.

Method: code read at pinned SHAs from local blobless clones under `~/dev/research-src/`. No harness code was run. Continue, gemini-cli and deepseek-harness had no local clone; their HEAD SHAs came from `gh api repos/<o>/<r>/commits/HEAD --jq .sha`, and new blobless shallow clones were made at `~/dev/research-src/{continue,gemini-cli,deepseek-harness}`.

Evidence labels: each claim ends with `[primary](...)` (source code) or `[secondary](...)` (README or docs page in the repo). "Not confirmed" marks what was not found.

## Pinned sources

| # | Harness | Repo | SHA read | Commit date |
|---|---|---|---|---|
| 1 | pi | https://github.com/earendil-works/pi | `2d39829e4ad0aaebe810b1fab7fe8aa6aa988058` | 2026-12-10T17:31:34+01:00 |
| 2 | opencode | https://github.com/anomalyco/opencode | `891bb1ba27226896e237752663fa4d9e5067ed1d` | 2026-12-04T22:23:13Z |
| 3 | goose | https://github.com/aaif-goose/goose | `1e8021b9d08d997240476e260dbf1ffa71e63626` | 2026-12-09T20:38:04Z |
| 4 | swe-agent | https://github.com/SWE-agent/SWE-agent | `3ea751c087f32b16e039a2233dd6eefecef325d5` | 2026-07-16T11:21:18-04:00 |
| 5 | open-max | https://github.com/Max17190/open-max | `c691b8ece386a280b49c6b42127e5716af12d4fc` | 2026-12-08T01:13:56Z |
| 6 | revera | https://github.com/VeraTools/revera | `445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364` | 2026-11-18T06:04:15-05:00 |
| 7 | continue | https://github.com/continuedev/continue | `5522c6f44ca0ac3528b37244818fbfa39b5af470` | 2026-07-21T04:00:09Z |
| 8 | gemini-cli | https://github.com/google-gemini/gemini-cli | `81ea1a3773fed80923b76216932029b870e5c81b` | 2026-12-10T16:10:55Z |
| 9 | deepseek-harness | https://github.com/deepseek-ai/deepseek-harness | `da0d9842537f4ce472691d53ad9467eaa5a0b0a8` | 2026-12-05T12:54:56Z |
| 10 | codex | https://github.com/openai/codex | `3ce49efb2151da65cd03d45b6ba46441b7edcfcd` | 2026-12-10T13:20:07Z |

Link check (2026-12-10): all 159 distinct file URLs cited below return HTTP 200 (`curl -s -o /dev/null -w '%{http_code}'` on each unique `blob/<sha>/<path>`). Every one of the 544 `#La-Lb` anchors falls inside the file's line count at the pinned SHA (checked with `git -C <clone> show <sha>:<path>`). Each fenced example was compared line by line with its cited range (all match; the goose example marks its cut with `...`). For each permalink in "Security problems seen", the cited lines were checked to contain the identifier the claim names. Other ranges were checked by hand while reading, not by a script.

## 1. pi

- Repo: https://github.com/earendil-works/pi (formerly badlogic/pi-mono). SHA read: `2d39829e4ad0aaebe810b1fab7fe8aa6aa988058` (commit date 2026-12-10T17:31:34+01:00, local clone `~/dev/research-src/pi`).

Short form: `P` = `https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058`. Every link below is written out in full.

### Plugin unit

- An extension is a TypeScript or JavaScript module whose default export is a factory function. Pi calls the factory with an `ExtensionAPI` object (`pi`), and the factory registers handlers and resources on it. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/extensions.md#L186-L213)
- Pi loads the module with `jiti` (TypeScript runs without a build step) and rejects a module that does not export a factory: "Extension does not export a valid factory function". [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/loader.ts#L594-L616), [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/loader.ts#L669-L691)
- A "Pi package" is a distribution unit, from npm, git or a local path. It bundles extensions, skills, prompts and themes, and declares them in conventional directories or in a `pi` field of `package.json`. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/packages.md#L46-L74)
- Pi's own MCP client, llama.cpp provider, codemode and tool-search features ship as built-in extensions, named `builtin:mcp`, `builtin:llama.cpp`, `builtin:codemode` and `builtin:tool-search`. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/settings.md#L167-L167), [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/package-manager.ts#L1074-L1088)

### Extension points

These are methods and events on `ExtensionAPI`. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1649-L1730)

- **Tools:** `registerTool` (LLM-callable tools with TypeBox schemas). [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1730-L1738) `getActiveTools`, `getAllTools` and `setActiveTools` read and change the active tool set. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1846-L1846)
- **Commands, shortcuts, CLI flags:** `registerCommand`, `registerShortcut`, `registerFlag`. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1739-L1760)
- **Providers and models:** `registerProvider`, `unregisterProvider`, `registerVirtualModel`. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1926-L1979)
- **MCP servers:** `registerMcpServer`, `unregisterMcpServer`, `getMcpServers`. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1962-L1962)
- **Before and after tool calls:** `tool_call` fires before execution. It can mutate `event.input` in place and can block with `{ block: true, reason?, terminate? }`. `tool_result` fires after execution. `tool_execution_start`, `tool_execution_update` and `tool_execution_end` observe execution. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/extensions.md#L973-L990), [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1488-L1500)
- **Prompt and context:** `before_agent_start`, `context`, `context_with_system`, `input`, `user_bash`. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1684-L1723)
- **Provider wire:** `before_provider_headers`, `before_provider_request`, `after_provider_response`, `provider_stream_event`, `cache_warming_decision`. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/extensions.md#L846-L930)
- **Lifecycle and session:** `project_trust`, `resources_discover`, `session_start`, `session_shutdown`, `session_before_compact`, `session_compact`, `session_before_fork`, `session_before_switch`, `session_before_tree`, `session_tree`, `agent_start`, `agent_end`, `turn_start`, `turn_end`, `message_start`, `message_update`, `message_end`, `model_select`, `thinking_level_select`. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1656-L1723)
- **Output and UI sinks:** `registerMessageRenderer`, `registerMarkdownTransformer`, `registerEntryRenderer`, `registerToolRenderer`, and TUI components through `ctx.ui`. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1774-L1786)
- **Persistence and side effects:** `appendEntry` (session state), `sendMessage`, `exec(command, args)` (runs a subprocess). [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1793-L1831)

### Discovery and loading

- **Auto-discovered locations:**
  - `~/.pi/agent/extensions/*.ts|*.js` (global)
  - `~/.pi/agent/extensions/*/index.ts`
  - `~/.pi/agent/extensions/*/package.json` with `pi.extensions`
  - the same layouts under the project's `.pi/extensions/`

  Discovery goes one level deep. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/extensions.md#L123-L136), [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/loader.ts#L775-L830)
- **Configured sources:** the `settings.json` keys `packages` (npm, git or local) and `extensions` (files or directories) add more sources. Pi loads resources from both the user and the project settings. The project settings override other user settings, and the resource lists are combined. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/settings.md#L1-L3), [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/settings.md#L152-L165)
- **Package precedence:** when the same package is in both personal and project settings, the project entry replaces the personal one. With `autoload: false`, the project entry instead filters the personal package. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/packages.md#L147-L151)
- **Trust step (yes):**
  - Project resources load only after project trust is granted. These are `.pi/settings.json`, `.pi/mcp.json`, `.pi/extensions`, `.pi/skills`, `.pi/prompts`, `.pi/themes`, `.pi/SYSTEM.md` and the project `.agents/skills`. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/security.md#L35-L57)
  - In code, a bootstrap pass first loads only user and CLI extensions, with project trust forced to false. It then resolves trust and reloads. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/resource-loader.ts#L541-L561)
  - The package manager adds `.pi/extensions` only `if (projectTrusted)`. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/package-manager.ts#L2704-L2737)
- **Trust decision order:**
  1. The `--approve` or `--no-approve` CLI flag.
  2. A user or CLI extension's `project_trust` handler. The first yes or no wins.
  3. A saved decision in `~/.pi/agent/trust.json`.
  4. The `defaultProjectTrust` setting: `"ask"` (default), `"always"` or `"never"`.

  [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/security.md#L59-L73), [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/extensions.md#L429-L444)
- **`defaultProjectTrust` is read only from global (agent-directory) settings**, so a repository cannot set it for itself. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/settings-manager.ts#L1026-L1029), [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/settings.md#L39-L39)
- **Headless runs (relevant to CI):** print, JSON and RPC modes cannot prompt. With `"ask"` or `"never"`, they skip the protected project resources. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/security.md#L75-L80)

### Enable/disable

- **Settings key `extensions`:** the array takes `!pattern` (glob exclude), `+path` (force include) and `-path` (force exclude). [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/package-manager.ts#L819-L836), [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/settings.md#L165-L165)
- **Built-in extensions:** they load by default. `"-builtin:mcp"` in `extensions` disables one, and a project `+builtin:` or `-builtin:` entry overrides the user setting. `--no-extensions` turns them all off. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/settings.md#L167-L167)
- **Per-package filters:** the object form of `packages` takes `{ "source": ..., "extensions": [...], "skills": [] }`. `[]` loads none of a type. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/packages.md#L118-L145)
- **Built-in tools:** `defaultTools` uses `+name` and `-name`. An empty array turns off the built-in tools only, not extension tools. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/settings.md#L45-L49)

### Isolation and capabilities

- **In-process, no sandbox:** "An extension runs inside the Pi process with the same operating-system permissions. It can inspect prompts, tool calls, files, credentials, and session history". [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/extensions.md#L5-L7)
- **No declared permissions or capability manifest:** the `pi` field of `package.json` lists only resource paths (`extensions`, `skills`, `prompts`, `themes`), plus gallery fields. Not confirmed: any capability check on extensions (none found by `rg -n -i 'capabilit|permission' packages/coding-agent/src/core/extensions/loader.ts`). [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/packages.md#L62-L74)
- **What an extension can reach:** the full environment, filesystem and network, and it can run subprocesses through `pi.exec`. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/types.ts#L1831-L1831)
- **Pi's own security model:** project trust "does not limit what tool calls can access". Pi does not treat the transcript, trust or change review as a security boundary. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/security.md#L3-L33)

### Declarative config format

- **Files:** `~/.pi/agent/settings.json` (user) and `.pi/settings.json` (project), JSON. Paths in project settings resolve from `.pi/`. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/settings.md#L152-L155)
- **Example:** verbatim from https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/extensions.md#L140-L151

```json
{
  "packages": [
    "npm:@foo/bar@1.0.0",
    "git:github.com/user/repo@v1"
  ],
  "extensions": [
    "/path/to/local/extension.ts",
    "/path/to/local/extension/dir"
  ]
}
```


### Patterns

- **The harness's own features are plugins:** MCP, codemode, tool-search and llama.cpp are `builtin:` extensions, and users turn them off with the same key they use for third-party extensions.
- **Two-pass trust:** Pi loads only user-scope code first. That code may vote on trust through `project_trust`, and Pi loads project code only after trust is decided.
- **Security-relevant settings only in user scope:** a repository cannot set `defaultProjectTrust`.
- **One override syntax for every resource list:** `!`, `+` and `-` work the same way for extensions, skills, prompts and themes.
- **Hooks can veto and mutate:** `tool_call` both blocks a call and changes its arguments, in a fixed handler order.

### Security problems

- **The public SDK function `discoverAndLoadExtensions` has no trust check.** It auto-loads `cwd/.pi/extensions` before the global extensions, and `packages/coding-agent/src/index.ts` exports it. An embedder that calls it on an untrusted checkout runs repository code. The CLI path does not use it: the CLI uses the trust-gated package manager. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/loader.ts#L863-L910), [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/index.ts#L210-L210)
- **Two project inputs bypass trust.** Pi reads the project `sessionDir` setting before trust is resolved. Context files (`AGENTS.md`, `CLAUDE.md`) load without trust, so they reach the model as prompt-injection input. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/security.md#L31-L31), [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/security.md#L57-L57)
- **A trusted extension gets the whole process.** Once loaded, an extension shares the process, its credentials and its environment. Pi has no per-extension capability boundary. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/extensions.md#L5-L7)
- **`defaultProjectTrust: "always"` in CI loads repository code.** If set in a CI runner's global settings, it loads `.pi/extensions` from a pull-request checkout with no prompt. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/security.md#L75-L80)

## 2. opencode

- Repo: https://github.com/anomalyco/opencode (formerly sst/opencode). SHA read: `891bb1ba27226896e237752663fa4d9e5067ed1d`, commit date 2026-12-04T22:23:13Z, tag v2.4.5. This is the version ByteMark pins. Local clone: `~/dev/research-src/opencode`.
- This is OpenCode **V2**. Its plugin API (`@opencode/plugin`) replaces the V1 `tool()` map and `tool.execute.before` hook object. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/build/plugins/migrate-v1.mdx#L250-L295)

### Plugin unit

- **A plugin is an npm package or a local directory or file** whose server part exports `Plugin.define({ id, setup(ctx) })` (Promise API) or `{ id, effect(ctx) }` (Effect API). [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/plugin.ts#L67-L74), [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/build/plugins/index.mdx#L1-L19)
- **A package can have four parts**, each an `exports` entry: server (`.`), `./tui`, `./gui-experimental` and `./rpc` (a typed contract between parts). [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/build/plugins/index.mdx#L22-L56)
- **OpenCode's own built-in tools and features are internal plugins.** They are registered as an ordered `pre` list: read, edit, glob, grep, shell, write, MCP, skills, providers, websearch and others. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/plugin/internal.ts#L204-L253)

### Extension points

- **The plugin `Context` exposes these domains:** `agent`, `aisdk`, `command`, `credential`, `event`, `integration`, `mcp`, `model`, `permission`, `plugin`, `provider`, `reference`, `rpc`, `session`, `shell`, `skill`, `storage`, `tool`, `vcs`, `websearch`, `worktree`, plus `experimental.{generate, artifact, automation, push, terminal}`. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/plugin.ts#L28-L65)
- **Two kinds of contribution:** transforms are replayable, synchronous edits to domain state (`ctx.tool.transform`, `ctx.agent.transform`, `ctx.provider.transform`, `ctx.model.transform`, and so on). Hooks intercept live operations, and later plugins see the changes made by earlier ones. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/build/plugins/server.mdx#L93-L96), [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/build/plugins/server.mdx#L1403-L1414)
- **Six domains have a `hook` method:**
  1. **tool:** `execute.before` (mutable `tool` and `input`; may fail with `Tool.Error` to reject the call) and `execute.after` (mutable `result` or `error`). [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/tool.ts#L25-L69)
  2. **permission:** `evaluate` (sees `action`, `resources` and `source`, and can set `effect` and `message`). [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/permission.ts#L10-L27)
  3. **shell:** `create.before` (mutable `command`, `cwd`, `timeout`, `shell`, `env`). [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/shell.ts#L3-L17)
  4. **session:** `fork`, `prompt`, `context`, `compaction`, `generate`, `title`, `experimental.model.resolve`, `model.request`, `http.request`, `http.response`, `experimental.ws.handshake`, `experimental.ws.send`, `experimental.ws.receive`, `retry`, `experimental.idle`. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/session.ts#L208-L224)
  5. **aisdk:** `sdk` and `language` (swap the AI SDK provider or language model). [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/aisdk.ts#L5-L22)
  6. **experimental.push:** `send` (edit or drop phone notifications). [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/push.ts#L33-L52)
- **Custom tools:**
  - V2 has no separate `.opencode/tool/` custom-tool directory. A tool is registered by a plugin through `ctx.tool.transform((editor) => editor.add({ name, description, input: <JSON Schema>, execute }))`. A later registration with the same name overrides an earlier one. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/build/plugins/server.mdx#L1005-L1050)
  - The only directory names that plugin discovery scans are `plugin` and `plugins`. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/plugin/source-directory.ts#L7-L33)
  - Not confirmed: whether V2 still reads a V1 `.opencode/tool(s)/` directory. `rg` found no such directory name in `packages/core/src/config`.
- **Other declarative resources:** `.opencode/agent(s)/` and `mode(s)/`, `command(s)/` and `skill(s)/` directories are loaded by internal config plugins. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/config/plugin/agent.ts#L27-L27), [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/config/plugin/command.ts#L120-L120)
- **MCP:** servers go under the config key `mcp.servers.<name>`, with `type: "local"` plus a `command` array, or a remote server. "Servers connect automatically". [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/mcp-servers.mdx#L31-L60)

### Discovery and loading

- **Plugin locations:**
  - OpenCode auto-loads direct `.ts` and `.js` files and package directories in every discovered `.opencode/plugins/`, and in `~/.config/opencode/plugins/` globally. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/plugins.mdx#L46-L72), [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/plugin/source-directory.ts#L9-L33)
  - The `plugins` array in `opencode.json(c)` adds packages or directories. Relative paths resolve from the config file that contains them.
  - Auto-discovered entries are applied first, and configured entries after them, so that config can remove discovered ones. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/config/plugin/source.ts#L126-L162)
- **Config file precedence (settings), lowest to highest:**
  1. global `~/.config/opencode/opencode.json(c)`
  2. direct project `opencode.json(c)` files, from the farthest ancestor to the closest
  3. `.opencode/opencode.json(c)` files, in the same order
  4. the system directory (`/etc/opencode`)
  5. macOS managed preferences

  [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/config.mdx#L29-L111)
- **Load order in code:** `below = [managedPolicies, integration docs, wellknown, global dir, explicit (OPENCODE_CONFIG), direct, project .opencode dirs]`, then the project overlay, then `above = [OPENCODE_CONFIG_CONTENT, managed settings]`. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/config.ts#L337-L415)
- **Environment variables:** `OPENCODE_CONFIG` (extra file), `OPENCODE_CONFIG_DIR`, `OPENCODE_CONFIG_CONTENT` (inline JSON) and `OPENCODE_DISABLE_PROJECT_CONFIG` (or `OPENCODE_CONFIG_PROJECT_DISABLE`, which skips project config). [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/cli/src/server-process.ts#L122-L134)
- **Plugin arrays accumulate:** the `plugins` arrays from all config files are applied from lowest to highest precedence instead of replacing one another. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/plugins.mdx#L36-L44)
- **Policies reverse the order:** for `policies`, broader config beats narrower config:
  1. managed preferences
  2. system
  3. Console
  4. global
  5. direct project files
  6. `.opencode`

  "A repository cannot re-enable a provider you deny globally". [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/policies.mdx#L270-L299)
- **Trust step: none found.**
  - Project config, `.opencode/plugins/` and project `mcp.servers` load as soon as OpenCode starts in the directory.
  - The only opt-out is `OPENCODE_DISABLE_PROJECT_CONFIG`, or the `project: false` option. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/config.ts#L77-L87)
  - Not confirmed: any trust prompt. `rg -n -i trust packages/core/src` found no project-trust gate.
- **Hot reload:** changes under watched config directories reload plugins automatically. Unpinned npm and git plugins update themselves at startup and every 24 hours. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/plugins.mdx#L110-L137)

### Enable/disable

- **`plugins` array, processed in order:**
  - `"-<id>"` disables a plugin.
  - `"*"` matches every plugin, and `"<prefix>.*"` matches an ID prefix.
  - A later ID re-enables a plugin.
  - Example: `"plugins": ["*", "-opencode.provider.*", "opencode.provider.openai", "-acme.reviewer"]`.

  [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/plugins.mdx#L74-L90), [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/config/plugin/source.ts#L117-L124)
- **Two built-in plugins ignore removals:** `opencode.config.policy` and `opencode.provider.opencode`, "so that a repository cannot switch off policy enforcement". [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/plugins.mdx#L87-L90)
- **Hard deny by policy:** `"policies": [{ "action": "plugin.use", "resource": "*", "effect": "deny" }]`. The loader checks `plugin.use` before it loads each plugin. `mcp.use` and `skill.use` work the same way. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/plugin/module.ts#L44-L56), [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/policies.mdx#L195-L247)
- **MCP:** `"disabled": true` on a server ("Use `disabled`, not an `enabled` field"). [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/mcp-servers.mdx#L47-L60)
- **Tools:** gated per action by `permissions` rules (`action`, `resource`, `effect`: allow, deny or ask) and by the `tool.use` policy. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/config.mdx#L191-L228)

### Isolation and capabilities

- **Server plugins run in-process,** in the OpenCode server (Bun or Node). The module is prepared and `import`ed by `createPluginSources`. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/plugin/module.ts#L20-L58)
- **No capability manifest:** a plugin can reach whatever the process can: environment, filesystem, network. Its `ctx` also grants session, credential activation, storage, shell hooks and others.
  - The only gate is the configuration-level `plugin.use` policy.
  - Not confirmed: any per-plugin permission declaration. None appears in `Plugin`. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/plugin.ts#L28-L74)
- **The shell hook sees the command environment:** `create.before` receives `env`. An earlier note (R1-C14) found that this environment includes the process environment, provider keys among it. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/shell.ts#L3-L9)
- **Local MCP servers are subprocesses** started from `command`. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/mcp-servers.mdx#L31-L60)

### Declarative config format

- **Files:** `opencode.json` or `opencode.jsonc` (JSON with comments, `$schema` `https://opencode.ai/config.json`), at global, project and `.opencode/` level. The TUI has a separate `cli.json`.
- **Example:** verbatim from https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/policies.mdx#L233-L239 and https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/plugins.mdx#L79-L83

```jsonc
{
  "policies": [
    { "action": "mcp.use", "resource": "*", "effect": "deny" },
    { "action": "skill.use", "resource": "*", "effect": "deny" },
    { "action": "plugin.use", "resource": "*", "effect": "deny" },
  ],
}
```

```jsonc title="opencode.jsonc"
{
  "plugins": ["*", "-opencode.provider.*", "opencode.provider.openai", "-acme.reviewer"]
}
```


### Patterns

- **Every feature is a plugin:** OpenCode's own tools (read, grep, shell and the rest), providers, MCP and skills are internal plugins in one ordered list, and users enable or disable them with the same `plugins` syntax.
- **Settings and policy precedence point in opposite directions.** For settings, the nearest config file wins. For policy, the broadest file wins. A repository can therefore add settings but cannot lift a global deny.
- **Some plugins cannot be removed:** `opencode.config.policy` ignores removal, so a repository cannot switch off enforcement.
- **Two contribution kinds:** transforms are idempotent state edits. Hooks intercept live operations in plugin order.
- **Tool gating is declarative:** `permissions` rules over `action` and `resource`, with an allow, deny or ask effect.

### Security problems

- **Project plugins load without a trust step.** OpenCode auto-imports `.opencode/plugins/*.ts` and `plugins` entries in the repository's `opencode.json(c)` into the server process. A pull-request checkout can therefore run arbitrary code at startup, unless `OPENCODE_DISABLE_PROJECT_CONFIG` is set or a global `plugin.use` deny policy exists. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/config/plugin/source.ts#L126-L162), [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/plugins.mdx#L46-L57)
- **Project MCP servers start without a trust step.** A local server in project config (`mcp.servers` with a `command`) is started automatically ("Servers connect automatically"), which runs a repository-chosen command. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/mcp-servers.mdx#L31-L47)
- **Project settings override global settings.** Nearest-wins precedence means project config can widen `permissions` (for example allow `shell`), unless a global `policies` entry denies the action. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/config.mdx#L99-L111)
- **Plugins share the server process.** They share its environment, credentials included, and the `shell` hook receives the command environment. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/shell.ts#L3-L9)
- **Some plugins update themselves.** A plugin declared with a range or branch (`name@latest`, `github:acme/plugin#main`) updates at startup and every 24 hours, so the code that runs can change without a config change. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/plugins.mdx#L110-L115)

## 3. goose

- Repo: https://github.com/aaif-goose/goose (formerly block/goose). SHA read: `1e8021b9d08d997240476e260dbf1ffa71e63626` (2026-12-09T20:38:04Z), local clone `~/dev/research-src/goose`.

### Plugin unit

- An "extension" is an MCP server, described by a serde-tagged `ExtensionConfig` enum (`#[serde(tag = "type")]`). Goose adds two kinds of its own, `builtin` ("part of the bundled goose MCP server") and `platform` ("direct access to the agent etc and run in the agent process"), and wraps the oi-kit transports as an untagged `External` variant. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/agents/extension_config.rs#L50-L88)
- The external transports are `stdio` (`cmd`, `args`, `envs`, `env_keys`, `cwd`, `timeout`, `available_tools`) and `streamable_http` (`uri`, `headers`, `envs`, `env_keys`, `socket`, OAuth `client_id`/`client_secret_key`/`scopes`). [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/extension.rs#L170-L240)
- At this SHA there is no `sse`, `frontend` or `inline_python` variant: `rg 'inline_python|"frontend"|rename = "sse"' crates` finds nothing, and the config doc says "Supported extension types are `builtin`, `platform`, `stdio`, and `streamable_http`. SSE is not supported". [secondary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/documentation/docs/guides/config-files.md#L147-L147)
- A platform extension is a Rust `PlatformExtensionDef` in a static `PLATFORM_EXTENSIONS` map (name, `default_enabled`, `unprefixed_tools`, `hidden`, `client_factory`). It is compiled in, and some are behind cargo features (for example `analyze` behind `tree-sitter`). [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/agents/platform_extensions/mod.rs#L37-L54)
- A "declarative provider" is a JSON file that defines an LLM provider by data alone (see below). [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-providers/src/declarative.rs#L164-L214)

### Extension points

- Tools (and other MCP capabilities) from any MCP server: builtin, platform, stdio or streamable_http. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/agents/extension_config.rs#L55-L88)
- Platform extensions get a `PlatformExtensionContext` with the provider manager, the session manager and an optional scheduler, so they can reach agent internals. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/agents/platform_extensions/mod.rs#L209-L213)
- Tool-call inspection: a `ToolInspector` trait (`inspect(session_id, tool_requests, messages, goose_mode)`, `is_enabled`). Implementations at this SHA: permission, security, adversary and egress inspectors. These are Rust code in the core, not user-configurable plugins. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/tool_inspection.rs#L34-L54)
- LLM providers: built-in JSON definitions plus user JSON files (`ProviderType::Declarative` and `ProviderType::Custom`). [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/declarative_providers.rs#L414-L429)
- Recipes: YAML files that carry `instructions`/`prompt` and an `extensions` list to enable for that run. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/recipe/mod.rs#L64-L66)
- Prompt context: hint files, by default `.goosehints` and `AGENTS.md`. The `CONTEXT_FILE_NAMES` config key overrides the list. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/hints/load_hints.rs#L10-L24)
- Skills: global `~/.agents/skills` and project `<project>/.agents/skills`. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/skills/mod.rs#L43-L52)
- Hooks before or after tool calls that a user can configure: not confirmed (only the compiled-in `ToolInspector` chain was found).

### Discovery and loading

- Config file stack, later entries winning: `/etc/goose/config.yaml`, then the files in `GOOSE_ADDITIONAL_CONFIG_FILES`, then `~/.config/goose/config.yaml` (where changes are written). [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/base.rs#L120-L124) [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/base.rs#L200-L207)
- Environment variables override the config file for each key; secrets come from env, then the system keyring, then `secrets.yaml`. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/base.rs#L84-L92)
- Extensions live under the `extensions` key of that merged config, as a map from key to entry. A malformed entry is skipped with a log line. A `platform` entry whose name is not in `PLATFORM_EXTENSIONS` is dropped. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/extensions.rs#L13-L72)
- No project-level `config.yaml` is in the config stack: not found in `base.rs`. Project-level inputs found instead are hint files (`.goosehints`, `AGENTS.md`), recipes in `./`, `./.goose/recipes`, `./.agents/recipes` and `GOOSE_RECIPE_PATH` [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/recipe/local_recipes.rs#L14-L38), and project skills in `.agents/skills`.
- Trust step for project-level hints, recipes or skills: none found. `rg -i 'trusted|trust_recipe|recipe_hash|untrusted'` over `crates/goose-cli/src` and `crates/goose/src` finds only scheduler tests, sigstore update checks and an inspector prompt. Recipes get a check for hidden Unicode tag characters in `instructions`, `prompt` and `activities` (`check_for_security_warnings`), not a trust prompt. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/recipe/mod.rs#L279-L296)
- Declarative providers: built-in definitions are embedded at compile time with `include_dir!` from `crates/oi-kit-providers/src/declarative/definitions/*.json` [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-providers/src/declarative.rs#L10-L10). User files are every `*.json` in `<goose config dir>/custom_providers/` [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/declarative_providers.rs#L22-L24) [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-providers/src/declarative.rs#L352-L368). Fixed providers register first, then custom ones. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/declarative_providers.rs#L414-L429)

### Enable/disable

- Each entry under `extensions:` is an `ExtensionEntry { enabled: bool, #[serde(flatten)] config }`. Config key: `extensions.<key>.enabled`. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/extensions.rs#L15-L20)
- `get_enabled_extensions()` keeps only entries with `enabled` true. `is_extension_enabled` returns false for a key with no entry. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/extensions.rs#L241-L263)
- Per-tool filtering inside an extension: `available_tools` (an empty list means all tools). [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/agents/extension_config.rs#L143-L153)
- Per-tool permission: `permission.yaml` in the config dir with `always_allow`, `ask_before` and `never_allow` lists. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/permission.rs#L28-L33). The global `GooseMode` defaults to `Auto` ("Automatically approve tool calls"). [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-provider-types/src/goose_mode.rs#L22-L32)
- An extension allowlist (`GOOSE_ALLOWLIST` or similar): not confirmed at this SHA. `rg 'GOOSE_ALLOWLIST|allowlist'` outside `ui/` matches only the `goose-roaming` peer trust list.

### Isolation and capabilities

- `stdio` extensions run out of process as child processes, or inside a Docker container with `docker exec -i` when a container is set. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/mcp/stdio.rs#L14-L57)
- `builtin` and `platform` extensions run in process. `builtin::connect` wires the bundled server over in-memory `tokio::io::duplex` pipes, or runs `goose mcp <name>` inside the container when one is set. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/agents/extension_manager/builtin.rs#L10-L44)
- Env filtering: `Envs::new` drops 31 keys (PATH, LD_PRELOAD, DYLD_*, PYTHONPATH, NODE_OPTIONS, CLASSPATH, TEMP and others) from an extension's configured `envs`, with a warning. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/extension.rs#L104-L167)
- The stdio spawn adds `envs` to the command with `command.args(args).envs(envs)` and never calls `env_clear`. A child therefore inherits goose's own process environment, including any provider API key exported to goose. The tokio default inherits the parent env, and `rg 'env_clear'` finds nothing on this path. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/mcp/stdio.rs#L34-L40)
- Malware check: before it spawns a stdio extension, goose asks OSV for `MAL-*` advisories on the package named in `npx`/`uvx`-style args. It fails open when the ecosystem or package is unknown. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/mcp/malware_check.rs#L31-L59) [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/mcp/stdio.rs#L22-L22)
- Declared per-extension permissions or capabilities (fs, network): not confirmed. No capability field exists in `ExtensionConfig`, so an extension can reach whatever its process can.
- A declarative provider can name an `auth.command` that goose runs directly, without a shell, to fetch a credential. This is a provider-level subprocess hook. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-providers/src/declarative.rs#L135-L158)

### Declarative config format

- Extensions: `~/.config/goose/config.yaml` (YAML), key `extensions`. Verbatim from the docs, except that `...` replaces the `computercontroller` entry and the last three `filesystem` keys: [secondary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/documentation/docs/guides/config-files.md#L152-L175)

```yaml
extensions:
  developer:
    type: builtin
    name: developer
    enabled: true
    bundled: true
    timeout: 300
  ...
  filesystem:
    type: stdio
    name: filesystem
    enabled: true
    cmd: npx
    args: ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
```

- Declarative provider: JSON, one file per provider. Fields: `name`, `engine` (`openai` | `ollama` | `anthropic`, with `*_compatible` aliases), `display_name`, `api_key_env`, `base_url`, `models[]`, `headers`, `env_vars[]`, `auth`, `supports_streaming` and others. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-providers/src/declarative.rs#L111-L120). Verbatim, first lines of `groq.json`: [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-providers/src/declarative/definitions/groq.json#L1-L13)

```json
{
  "name": "groq",
  "engine": "openai",
  "display_name": "Groq",
  "description": "Fast inference with Groq hardware",
  "api_key_env": "GROQ_API_KEY",
  "base_url": "https://api.groq.com/openai/v1/chat/completions",
  "models": [
    {
      "name": "openai/gpt-oss-120b",
      "context_limit": 131072,
      "max_tokens": 8192
    },
```


### Patterns

- One tagged enum for every plugin kind (`type: builtin|platform|stdio|streamable_http`), with an `enabled` flag kept beside the config in one map entry.
- A per-plugin tool allowlist (`available_tools`) separate from on/off.
- Providers as data: a JSON schema covers OpenAI, Anthropic and Ollama-compatible endpoints. Built-ins ship in the same format as user files.
- Fixed security filters in the core (env-key denylist, OSV malware lookup, `ToolInspector` chain), not in plugins.

### Security problems

- Stdio extensions inherit the parent's full environment. Only keys set in the extension's own `envs` are filtered, so provider keys in goose's env reach every child MCP server. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/mcp/stdio.rs#L34-L40)
- The OSV malware check fails open for unknown commands or unparseable args. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/mcp/malware_check.rs#L44-L58)
- Project-level prompt inputs (`.goosehints`, `AGENTS.md`, `.agents/skills`, `./.goose/recipes`) load from the working directory with no trust step. A recipe can list stdio extensions to start. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/recipe/local_recipes.rs#L22-L38) [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/recipe/mod.rs#L64-L66)
- The default `GooseMode` is `Auto`, which approves every tool call. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-provider-types/src/goose_mode.rs#L22-L25)
- Platform extensions run in process and can reach the provider and session managers. Only compiled-in code can be a platform extension, so the reach is limited to first-party code. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/config/extensions.rs#L24-L31)

## 4. swe-agent

- Repo: https://github.com/SWE-agent/SWE-agent, read at `3ea751c087f32b16e039a2233dd6eefecef325d5` (commit date 2026-07-16T11:21:18-04:00; local blobless clone `~/dev/research-src/swe-agent`, working tree clean).


### Plugin unit

- The unit is a **tool bundle**: a directory with `config.yaml`, a `bin/` folder of executables, and an optional `install.sh` (docs also list `README.md` and `pyproject.toml`). [secondary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/docs/config/tools.md#L17-L30)
- In code a bundle is the pydantic model `Bundle(path, hidden_tools)`. Its validator resolves the path, requires `<path>/config.yaml`, parses it with `yaml.safe_load` into `BundleConfig(tools: dict[str, dict], state_command: str | None)`, and rejects `hidden_tools` names that the bundle does not define. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/bundle.py#L12-L41)
- Each `tools.<name>` entry becomes a `Command` (fields include `name`, `docstring`, `signature`, `end_name`, `arguments`); tools listed in `hidden_tools` are dropped. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/bundle.py#L51-L57), [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/commands.py#L79-L100)
- The tool implementation is a subprocess: an executable in `bin/` that runs inside the sandbox shell. There is no Python plugin API for tools. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L292-L312)

### Extension points

- **Tools** (model-callable commands): `tools:` map in a bundle `config.yaml`. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/bundle.py#L12-L14)
- **State command**: `state_command` in a bundle; all bundles' state commands run after each action, write `/root/state.json`, and the parsed dict fills prompt template variables. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L158-L164), [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L337-L348), [secondary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/docs/config/tools.md#L46-L48)
- **Install hook**: `install.sh`, sourced in the container shell when the bundle is installed. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L297-L309)
- **Registry**: a JSON key-value file (`/root/.swe-agent-env`) that bundles read and write to share state between tool calls; the agent config seeds it with `registry_variables`. The `tools/registry` bundle supplies the `EnvRegistry` library and `_read_env`/`_write_env`. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/tools/registry/lib/registry.py#L7-L27), [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L256-L264)
- **Action filter** (blocklist policy): `tools.filter` with `blocklist` (prefix match), `blocklist_standalone` (exact match), `block_unless_regex`. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L29-L72), [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L353-L367)
- **Output parser**: `tools.parse_function.type`, a closed union of built-in parsers (`function_calling`, `thought_action`, `xml_function_calling`, `json`, `single_bash_code_block`, ...). Users pick one; they cannot add one from YAML. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/parsing.py#L609-L621)
- **Environment**: `tools.env_variables`, `tools.propagate_env_variables`, `tools.enable_bash_tool`, `tools.submit_command`, timeouts. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L75-L152)
- **History processors**: `agent.history_processors` list (a discriminated union of built-ins, for example `cache_control`). [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/agent/agents.py#L155-L155), [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/agent/history_processors.py#L390-L390)
- **Prompt templates**: `agent.templates.*` (Jinja-style `{{working_dir}}`, `{{problem_statement}}`, `{{observation}}`). [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/config/default.yaml#L4-L32)
- **Lifecycle hooks** (`on_step_start`, `on_actions_generated`, `on_action_executed`, `on_model_query`, `on_run_done`, ...): Python subclasses of `AbstractAgentHook`, registered in code with `add_hook`. No YAML key for these hooks was found (not confirmed that one exists). Environment hooks and run hooks (`apply_patch`, `open_pr`, `swe_bench_evaluate`) follow the same code-only pattern. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/agent/hooks/abstract.py#L10-L53), [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/agent/agents.py#L286-L287)
- **Environment setup commands**: `env.post_startup_commands`, run in the agent's shell before the agent starts. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/environment/swe_env.py#L35-L39)

### Discovery and loading

- No auto-discovery. The agent config lists bundles explicitly under `agent.tools.bundles: [{path: ...}]`. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/config/default.yaml#L41-L44)
- Relative bundle paths resolve against `SWE_AGENT_CONFIG_ROOT` or the SWE-agent install root (`REPO_ROOT`), not against the repository under test. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/utils/config.py#L42-L53)
- Config files: with no `--config`, `CONFIG_DIR/default.yaml` loads (`CONFIG_DIR` = `SWE_AGENT_CONFIG_DIR` or the package's `config/`). Each `--config` file loads in order and is deep-merged; a later file wins per key. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/__init__.py#L40-L40), [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/run/common.py#L288-L312)
- The deep merge recurses only into dicts. A list such as `bundles` from a later file **replaces** the earlier list; it does not append. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/utils/serialization.py#L36-L45)
- Remaining CLI arguments (`--agent.tools.…`) are applied last by pydantic-settings `CliApp.run`. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/run/common.py#L316-L323)
- Load order of tools: the built-in `bash` command first (if enabled), then each bundle's commands in list order. A tool name defined twice raises an error naming both sources. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L167-L191)
- Install: each bundle directory is uploaded to `/root/tools/<bundle>` in the sandbox, its `bin/` is prepended to `PATH`, `install.sh` is sourced, and every command name is checked with `which` inside the container. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L266-L312)
- Trust step: none. Config and bundles come from the operator (CLI flags and the install tree); SWE-agent does not read config or bundles from the repository under test, so there is no project-level plugin to trust. (No code path that reads bundles from the target repo was found.)

### Enable/disable

- Enable a bundle by listing it: `agent.tools.bundles: - path: tools/<name>`. Disable it by leaving it out (in a later `--config` file the whole `bundles` list must be restated, because lists replace). [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/config/default.yaml#L41-L44)
- Hide single tools of a bundle: `hidden_tools: [...]` on the bundle entry. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/bundle.py#L17-L19)
- Built-in bash tool: `enable_bash_tool: false` (allowed only with the `function_calling` or `json` parser). [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L206-L211)

### Isolation and capabilities

- Out of process **and** out of host: tools execute in the SWE-ReX deployment; the default deployment is a Docker container (`python:3.11`). [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/environment/swe_env.py#L27-L30)
- Inside the container a bundle has whatever the shell has: full container filesystem (it runs as `/root`), network as the deployment allows, and the env set by `env_variables` plus host variables named in `propagate_env_variables`. The source comments warn that propagated values appear in debug logs. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L86-L104)
- No per-bundle permissions or capability declarations exist in `BundleConfig` (only `tools` and `state_command`). [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/bundle.py#L12-L14)
- The only policy is the action blocklist, a string prefix/exact/regex check on the model's command, aimed at interactive programs (`vim`, `less`, `python` with no args). [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L29-L72)

### Declarative config format

Two YAML files. Bundle `tools/<name>/config.yaml` ([primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/tools/windowed/config.yaml#L1-L9)):

```yaml
tools:
  goto:
    signature: "goto <line_number>"
    docstring: "moves the window to show <line_number>"
    arguments:
      - name: line_number
        type: integer
        description: "the line number to move the window to"
        required: true
```

Agent config `config/default.yaml`, `agent.tools` section ([primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/config/default.yaml#L33-L46)):

```yaml
  tools:
    env_variables:
      PAGER: cat
      MANPAGER: cat
      LESS: -R
      PIP_PROGRESS_BAR: 'off'
      TQDM_DISABLE: '1'
      GIT_PAGER: cat
    bundles:
      - path: tools/registry
      - path: tools/edit_anthropic
      - path: tools/review_on_submit_m
    registry_variables:
      USE_FILEMAP: 'true'
```


### Patterns

- A plugin is a directory with a declarative manifest plus executables; the manifest gives the model-facing schema (name, signature, docstring, typed arguments) and the harness generates tool definitions from it.
- Explicit opt-in list in config, no directory scanning; duplicate tool names are a hard error.
- Config layering: default file, then ordered override files deep-merged, then CLI flags.
- Closed, typed unions for non-tool extension points (parsers, history processors) selected by a `type:` discriminator.
- Code-only lifecycle hooks (Python subclasses), separate from the declarative tool layer.

### Security problems

- `install.sh` from every listed bundle is `source`d in the agent's own shell with no checksum, signature or review step. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L302-L309)
- `propagate_env_variables` copies host secrets into the container env, where the model's `bash` tool can read them; the source notes they also land in debug logs. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L86-L92)
- The blocklist is a string prefix/exact match (for example `vim` is blocked but `env vim` is not), so it is not a security boundary; isolation rests on the container alone. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L353-L367)
- No read-only mode for tools: bundles such as `edit_anthropic` write files, and there is no capability flag that a config could use to forbid writes. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/bundle.py#L12-L14)

## 5. open-max

- Repo: https://github.com/Max17190/open-max, read at `c691b8ece386a280b49c6b42127e5716af12d4fc` (commit date 2026-12-08T01:13:56Z; local blobless clone `~/dev/research-src/open-max`, working tree clean). Rust (crates `core`, `tui`).


### Plugin unit

- Every extension is a plain file; there is no plugin API or dynamic library. Kinds: tool manifests, skills, prompt templates, hooks, permission rules, memories. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/design.md#L13-L13)
- **Tool**: one file per tool in `.openmax/tools/` or `~/.openmax/tools/`, either a `.toml`/`.json` manifest or a single-file `.py`/`.js`/`.mjs`/`.sh`/`.bash` script with a `# @openmax {...}` JSON header in its first 32 lines. The manifest names a `command` that is spawned as a subprocess. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/spec.rs#L63-L75)
- Manifest schema (serde, `deny_unknown_fields`): `name`, `description`, `params` (JSON Schema), `command`, `args`, `timeout_secs` (default 60), `mutating` (default false), `env` (forwarded var names), `protocol`, `isolate`, optional `[example]` (`args`, `expect_regex`). [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/registry.rs#L1983-L2019)
- Protocols: `oneshot` (JSON args on stdin, stdout returned), warm `python`/`node` workers (`run(**args)`), `ndjson`, and `mcp` (persistent JSON-RPC session). `isolate = true` forces a cold fork. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/spec.rs#L71-L75)
- **Skill**: `SKILL.md` with `---` frontmatter `name:` and `description:`; only those enter the prompt, the body loads on demand. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L39-L49), [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/skills.rs#L4-L16)
- **Who writes them**: the agent itself, with its `write_file`/`edit_file` tools. The README says "When it needs a new capability, the agent writes it as a file, such as a tool or a skill, and can call a tool it wrote on its very next step." The embedded `--spec tools` contract tells the model to run written scripts through an interpreter because `write_file` creates non-executable files. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/README.md#L25-L25), [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/spec.rs#L69-L69)

### Extension points

- **Tools** (external, model-callable; cannot shadow the seven built-ins). [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L7-L20)
- **Skills** (on-demand instructions). [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L39-L41)
- **Prompt templates** (`.agents/prompts/<name>.md`, invoked as `/<name>` with `$ARGUMENTS`, `$1`..`$9`). [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L72-L74)
- **Hooks** (`.openmax/hooks/<name>.toml`), events `pre_tool_use` (can block), `post_tool_use`, `user_prompt_submit` (can block), `session_start`, `compaction`, `turn_end` (blocking completion gate when `blocking = true`). [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L76-L97)
- **Permissions** (policy rules `allow`/`deny`/`ask` per tool with optional `arg_regex`; first match wins; call order `pre_tool_use` -> permissions -> `approval_mode` -> execute -> `post_tool_use`). [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L103-L118)
- **MCP**: no in-loop MCP host; an MCP stdio server is adopted as one proxy tool (`protocol = "mcp"`) plus one skill that lists its tools. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L51-L63), [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/spec.rs#L75-L75)
- **Memory** (`.openmax/memory/<name>.md`) and **providers** (`~/.openmax/providers.json`). [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L65-L69)
- **Self-test**: optional `[example]` per tool, run by `openmax --check --run-examples` through the real spawn path behind hooks, permission rules and approval mode. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/doctor.rs#L975-L987)

### Discovery and loading

- Two directories per kind: global data dir and project. Tools: `[data_dir/tools, <root>/.openmax/tools]`; skills: `[data_dir/skills, <root>/.agents/skills]`. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/registry.rs#L2118-L2120), [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/skills.rs#L14-L16)
- Precedence: project over global on name collision; within one dir `.toml` > `.json` > script; built-in names are ignored; cap of 64 tools, sorted by name (overflow reported). Skills cap 50 and a 3,000-byte index. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/spec.rs#L65-L65), [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/registry.rs#L28-L28)
- Validation: unknown keys rejected; `openmax --check` grades every surface `ok`/`warn`/`err`. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/registry.rs#L1983-L1985), [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L124-L127)
- Symlinks in `.openmax/tools` and `.agents/skills` that point outside are rejected (test "H-14"). [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/registry.rs#L4458-L4458)
- Freezing: the tools array and system prompt freeze at session start. Tools added mid-session are announced in a transcript note and become callable by name; `/reload` re-freezes. Each re-freeze emits a `refrozen` event and the TUI prints each added/changed tool's exact command. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L127-L134)
- **Trust step**: yes, for the whole project. `claim_session` refuses any turn unless the canonical project root is in `~/.openmax/trust.json`; re-freeze checks it too. Trust grants and approval-mode changes are refused when `OPENMAX_SESSION` is set, so an agent (or a tool it spawns) cannot trust a project. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/agent.rs#L142-L147), [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/refreeze.rs#L15-L15), [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/trust.rs#L47-L57)
- Trust is keyed by path prefix only (`projects: Vec<PathBuf>`, `covers` = `path.starts_with`); no hash of the extension files is recorded. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/trust.rs#L8-L20)

### Enable/disable

- No enable/disable config key for a tool, skill or hook was found (not confirmed that one exists; `settings.json` keys in `Config` cover provider, model, limits and `approval_mode` only). A tool is enabled by the presence of its file and disabled by deleting it. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/config.rs#L52-L86)
- A tool can be blocked by a permission rule: `[[rules]] effect = "deny"` with `tool = "<name>"` in `.openmax/permissions.toml` or `~/.openmax/permissions.toml`. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L105-L113)
- Global switch for writes: `approval_mode` `auto` | `ask` | `readonly`, saved per project in `trust.json` (fallback `settings.json` `approval_mode`). [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/configuration.md#L73-L81)

### Isolation and capabilities

- Out of process, but **not sandboxed**: tools are "native host process (unconfined filesystem/network)"; the docs state that permissions, approvals and `mutating` "govern dispatch, not OS isolation". [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L7-L7), [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/execution.md#L58-L58)
- Env capability: for external tools the child env is cleared and only `PATH`, `HOME`, `LANG`, `TERM` plus the manifest's `env` allowlist pass (loader variables such as `LD_PRELOAD`, `BASH_ENV` are always dropped); `OPENMAX_SESSION=1` is set. Without an allowlist (the inherited-env path) only the scrub list is removed. Docs say hooks run "with inherited env". [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/execution.rs#L898-L974), [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L78-L78)
- `mutating` is a self-declared manifest flag. Dispatch denies a call in `readonly` if `is_mutating(name)` or a rule says `ask`; in `ask` it needs approval if mutating or `ask` and not `allow`. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/batch.rs#L1987-L1992)
- Approval before a self-written tool runs: in `ask` mode the `write_file` that creates the manifest is mutating and shows an approval card with the full content; the card cannot be approved until the full command/content has been scrolled into view. In `auto` mode (the default for a new trust grant) no prompt appears; the agent can write a tool and call it on the next step. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/configuration.md#L79-L84)
- Commands run in the project root as the user, with a timeout (1..300 s), process-group tracking and a watcher that kills orphaned groups after `kill -9`. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/execution.md#L40-L54)

### Declarative config format

Tool manifest `.openmax/tools/<name>.toml` (TOML; JSON also accepted). Verbatim from the embedded `--spec tools` text ([primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/spec.rs#L78-L92)):

```toml
name = "todo_scan"
description = "List TODO/FIXME comments with file and line"
command = "sh"
args = ["./scripts/todo-scan.sh"]
timeout_secs = 30
mutating = false
[params]
type = "object"
required = ["path"]
[params.properties.path]
type = "string"
description = "Directory to scan"
[example]
args = { path = "src" }
expect_regex = "TODO|FIXME|^$"
```

Permission rules `.openmax/permissions.toml` ([secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L107-L113)):

```toml
# .openmax/permissions.toml
[[rules]]
effect = "deny"     # allow | deny | ask
tool = "bash"       # exact tool name, "*" wildcard, or tools = ["read_file", "write_file"]
arg_regex = "rm\\s+-rf"   # optional unanchored regex
```


### Patterns

- Global dir plus project dir, project wins on name collision, deterministic sort and hard caps on count and prompt bytes.
- Manifest gives the model-facing schema (name, description, JSON Schema params); the harness owns spawning, timeouts and env.
- Strict schema (`deny_unknown_fields`) and a `--check` validator that grades every extension surface.
- Hook events at pre/post tool use, prompt submit and turn end, with `pre_tool_use` and `turn_end` able to block (a "completion gate").
- Policy layered as hooks -> permission rules -> approval mode, with fail-closed behaviour on malformed files.
- MCP folded into the tool unit (a proxy tool with `protocol = "mcp"`) instead of a separate host.

### Security problems

- Trust is path-keyed, not content-keyed: once a checkout directory is trusted, any `.openmax/tools`, `.openmax/hooks` or `.openmax/permissions.toml` that a later branch or PR brings into that directory loads without a new prompt. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/trust.rs#L8-L20)
- `readonly` blocks only tools that declare `mutating = true`; a project tool that declares `mutating = false` runs in `readonly` mode as an unconfined host process. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/batch.rs#L1987-L1992), [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L16-L16)
- Project `allow` rules apply in `ask` mode, so a project file can pre-approve its own tools (only global `allow` rules are ignored outside `auto`). [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L116-L116)
- Hooks run with the inherited environment (provider keys included) and the bash path keeps the inherited env minus loader variables. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/extending.md#L78-L78), [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/execution.rs#L950-L961)
- New trust grants default to `auto`, in which a self-written tool runs with no human approval. [secondary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/docs/design.md#L12-L12)

## 6. revera

- Repo: https://github.com/VeraTools/revera, read at `445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364` (commit date 2026-11-18T06:04:15-05:00; `git -C ~/dev/research-src/revera log -1 --format='%H %cI'`). Local blobless clone `~/dev/research-src/revera`.
- What it is: a single Rust binary that reviews a PR (CLI, GitHub Action, or self-hosted GitHub App/dashboard). "Deterministic code owns everything that touches the pull request ... and the configured models do the reasoning." [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L3-L6)


### Plugin unit

revera has no code plugin system: no plugin trait, no dynamic loading, no MCP, no WASM. The units a user can add or replace are declarative:

- **Playbook skill (defect class)**: one Markdown file `skills/<name>.md` with YAML front matter (`name`, `description`, `enabled`) and a Markdown checklist body. Twelve are built in and compiled into the binary with `include_str!` (logic, contracts, state, errors, concurrency, security, filesystem, subprocess, resources, config, tests, docs). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L14-L36)
- **Reviewer method**: one Markdown file `reviewer.md` that replaces the built-in investigation method. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L274-L289)
- **YAML config** (`revera.yaml`) that selects strategy, models, thresholds, budgets, retrieval and web search; and named **profiles** inside it. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L573-L598)
- **Repository guidance** (opt-in): `REVIEW.md` / `AGENTS.md` / `CLAUDE.md` and repo agent skills under `.agents/skills`, `.claude/skills`, `.opencode/skills`, read from the base commit. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/guidance.rs#L38-L43), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/guidance.rs#L13-L14)

Internal seams that look like extension points but are closed enums/matches compiled into the binary:

- Model providers: `trait ModelClient { complete, complete_capped, route_label }` with five implementations (openai-chat, openai-responses, anthropic, gemini, scripted) chosen by a `match route.protocol`. A user cannot add a provider without changing source. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/provider/mod.rs#L262-L282), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/mod.rs#L78-L132)
- Strategies: `match strategy { Baseline, Delegated, Panel }`. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/mod.rs#L14-L22)
- Tools: a fixed `match name { "read_skill", "web_search", "web_read", "read_file", "grep_repo", "find_files", "list_changed_files", "diff_context", "vera_*" }`. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/tools.rs#L701-L760)
- Output sink: GitHub PR comments (inline + one managed summary) or dry-run, plus a JSON run report. No sink trait. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L209-L209), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L147-L152)

### Extension points

What a user can change without code, and what each slot affects:

- Reviewer method prompt (`reviewer.md`, max 16 KiB) - appended to the investigator/scout/lead system prompt. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L9-L12), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L366-L373)
- Defect-class checklists (`skills/<name>.md`, max 8 KiB each, 24 skills, 64 KiB enabled total) - replace a built-in class by name, add a new class, or disable one with `enabled: false`. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L282-L297)
- Finding category vocabulary - the enabled skill names become the `category` enum hint in the `submit_findings` tool schema; unknown categories are normalized to `other`. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/tools.rs#L116-L127), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L346-L353)
- Validator checklist selection - each candidate's `category` picks one enabled skill body for the validator's user message. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/validate.rs#L354-L356), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L14-L17)
- Panel lanes - `panel.focuses` entries are `general` or comma-separated skill names, so a custom skill can define a review lane. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/panel.rs#L39-L49), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L442-L452)
- Model routes per role (`investigator`, `validator`, `fixer`, `fix_verifier`, `lead`, `workers`, `scouts`) with ordered `fallback` lists. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L70-L78)
- Operator free-text `review.notes` (max 8000 chars) and `--notes-file`. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L74-L76), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L238-L239)
- Repository guidance mode `review.guidance` (`off` | `review` | `agents` | `skills`). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L70-L72)
- Retrieval add-on (`vera:` block, an external `vera` subprocess) and web evidence (`web_search:` block, Exa). [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L268-L271), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L348-L379)
- Profiles (`profiles:` map) that override selected `review` and `budget` keys. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L1533-L1545)
- Not available: hooks before/after tool calls, custom tools, custom output sinks, custom providers, custom pipeline stages (not confirmed in any source file; none found by `rg -n 'pub trait' src`).

### Discovery and loading

- **YAML config lookup**: `--config <path>` if given, else `./revera.yaml` in the working directory, else error "no config: pass --config <path> or create ./revera.yaml". No global/user-level config and no merge of several files. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L1094-L1103)
- **Event mode (Action, `--event`)**: a config path inside the checkout is read from the PR's base commit via `git` blob read (fetching the base SHA if the checkout is shallow), never from the PR head; a path outside the checkout is treated as operator-provided and read as-is. Symlinks that resolve into the checkout still count as inside. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/cli.rs#L252-L303), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/cli.rs#L226-L237)
- **GitHub App server**: uses the repository's base-commit `revera.yaml` when present, otherwise the server default `/data/revera.yaml`; the two are not merged. External public-PR reviews always use the server file. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L3-L11). In source, `runner::config` reads `revera.yaml` as a blob from the `base` revision and falls back to the server config file only when that blob is missing [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/server/runner.rs#L243-L268); the server then runs `revera review --repo ... --event`, so the CLI event-mode loading applies [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/server/runner.rs#L556-L559).
- **Env expansion**: `${VAR}` is expanded over the whole YAML text before parsing; an unset or missing variable is an error. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L1082-L1092), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L898-L925)
- **Strict schema**: every config struct uses `#[serde(deny_unknown_fields)]`, so unknown keys are errors. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L573-L575)
- **Precedence**: built-in defaults < YAML file < profile (`--profile`, Action `profile`, App quick/deep mode) < CLI flags (`--strategy`, `--guidance`, `--publish`, `--notes-file` appends). `--strategy` overrides both file and profile. A user profile named `quick` or `deep` replaces the built-in one. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L454-L501), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/cli.rs#L527-L533)
- **Playbook loading**: built-in playbook unless `--playbook-dir <DIR>` is passed. The directory may contain only `reviewer.md` and `skills/<name>.md`; files are read in sorted order; a built-in name replaces that class (origin `Override`), a new name adds one (origin `Custom`). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L68-L108), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L274-L297)
- **Playbook trust step**: in event mode `--playbook-dir` (and `--notes-file`) must resolve outside the checkout, checked both lexically and after canonicalization; otherwise the run exits with "in event mode --playbook-dir must be outside the checkout". [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/cli.rs#L486-L507). The loader rejects symlinked directories, symlinked or non-regular files (opens with `O_NOFOLLOW | O_NONBLOCK`), non-UTF-8, unexpected entries, and oversize files. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L184-L226). On the App, operator playbook files live in `<data_dir>/playbook` and are edited through `/api/playbook` with the same validation. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/server/playbook.rs#L22-L39)
- **Repository guidance trust step**: guidance and repo skills are read from "the immutable base commit, never the PR head, so a pull request cannot steer its own review"; the base must be a resolved object id or nothing loads. Per directory, the first existing of `REVIEW.md` > `AGENTS.md` > `CLAUDE.md` wins, and an unusable file still claims its directory. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/guidance.rs#L1-L4), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/guidance.rs#L272-L306)
- **Repo skill discovery** (`guidance: skills`): index of `.agents/skills/*/SKILL.md`, `.claude/skills/*/SKILL.md`, `.opencode/skills/*/SKILL.md` in that priority, deduplicated by name, capped at 80 skills / 8 KiB index; the model loads a body with `read_skill` (from the base commit). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/guidance.rs#L13-L14), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L226-L231)

### Enable/disable

- Defect class: front matter `enabled: false` in `skills/<name>.md` (default `true`). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L128-L138), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L43-L45)
- Validation: `review.validate: true|false` (evaluation-only; `false` is rejected with `publish: comment`). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L64-L69), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L1278-L1285)
- Publishing: `review.publish: dry-run | comment`. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L209-L209)
- Repository guidance: `review.guidance: off | review | agents | skills` (default `off`). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L80-L90)
- Semantic retrieval: presence of the `vera:` block enables it; `vera.enabled: false` disables it. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L270-L275)
- Web evidence: `web_search.enabled` (default off) plus `web_search.allow_private` for private/unknown repos. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L357-L379)
- Uncertain verdicts in summary: `review.publish_uncertain`. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L51-L52)
- Fork PRs: `github.allow_forks` (default `false`; fork PRs with `publish: comment` are skipped and reported `partial`). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/cli.rs#L546-L556)
- Strategy: `review.strategy: baseline | delegated | panel`. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L44-L46)

### Isolation and capabilities

- Everything runs in-process in one Rust binary, except `git` and the optional `vera` executable (subprocesses) and HTTP calls to model providers / Exa. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L264-L291)
- Review models are read-only by construction: they return results only through terminal tools (`submit_findings`, `submit_verdict`, `submit_plan`, `submit_worker_result`, `submit_groups`) and "never post comments, run shell commands or write files". The tool table contains no write or exec tool. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L108-L112), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/tools.rs#L378-L400)
- `read_file` reads blobs from the reviewed head commit via `git` (not the working tree) when a head is set, rejects absolute paths and `..`, and refuses excluded paths. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/tools.rs#L535-L555)
- Credential-bearing paths (`.env*`, `*.pem`, `*.key`, ...) are excluded from the index, lexical tools, `read_file` and the diff shown to models. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L314-L316), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/guidance.rs#L32-L36)
- Trust checks run before any credential is resolved: HTTPS endpoints (plain HTTP only for loopback in event mode), no userinfo in URLs, valid env var names, and `api_key_env` may not name the GitHub token (`GITHUB_TOKEN`, `ACTIONS_RUNTIME_TOKEN`, or `github.token_env`). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L1286-L1292), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L955-L988)
- In event mode `vera.executable` must be a bare command name or absolute path, not repository-relative ("PR content must never be executed"). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L1405-L1412)
- `--private` (server external jobs) forces dry-run, disables repository guidance, and requires an operator config outside the checkout. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/cli.rs#L515-L521)
- Publisher re-fetches the PR head and base before posting and refuses to publish if either moved. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/github/publish.rs#L148-L165)
- Only the opt-in App fix feature executes code: the fixer runs in a bubblewrap sandbox (`/usr/bin/bwrap --unshare-all ...`); the fix verifier is read-only; no GitHub token reaches either. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/fix/sandbox.rs#L74-L81), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L125-L134)
- Budgets: `budget.agent_max_tool_calls` (50), `agent_max_seconds` (900), `run_max_requests` (300), `run_max_seconds` (1800), `retries` (3); a breach marks the run `partial`. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L248-L259)

### Declarative config format

File `revera.yaml` (YAML, parsed with `serde_saphyr`, unknown keys rejected). Top-level keys: `review`, `budget`, `models` (required), `vera`, `web_search`, `github`, `delegated`, `panel`, `profiles`. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L573-L598)

Verbatim from `revera.example.yaml` [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/revera.example.yaml#L6-L16):

```yaml
models:
  # Reads the diff and repository and proposes candidate findings. Any
  # OpenAI-compatible chat endpoint works; `anthropic`, `gemini` and
  # `openai-responses` protocols are also supported.
  investigator:
    protocol: openai-chat
    base_url: https://api.example.com/v1
    api_key_env: REVIEW_API_KEY   # env var / Actions secret holding the key
    model: your-model-id
    # cache: true                  # explicit prompt-cache hints where supported (default true)
    # reasoning: medium           # none | minimal | low | medium | high | xhigh | max
```

Playbook skill (a "rule"), verbatim from `playbook/skills/security.md` [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/playbook/skills/security.md#L1-L14):

```markdown
---
name: security
description: "Trust boundaries: untrusted input, secrets, authorization and injection."
---
Applies when the change handles external input (requests, webhooks, PR content, files, environment, CLI arguments), credentials, permissions, or builds paths, URLs, shell commands, queries or HTML from data.

Check:
- Can attacker-controlled data reach a path, shell command, query, URL, template or HTML sink without validation or escaping?
- Was an authentication, authorization, signature or trust check removed, weakened, reordered after the use it protects, or made to fail open?
- Can a secret reach logs, error messages, reports, caches, models or responses, including through truncation that splits a redacted value?
- Can content the user does not control (PR text, fetched pages, repository files) gain instruction or configuration authority?
- Does an exclusion or deny list get applied in one code path but not in a parallel one?

Evidence: the source of the untrusted data, the sink, and the missing check, with `path:line` for each.
```

Custom profile example, verbatim [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L493-L498):

```yaml
profiles:
  custom-panel:
    review: { strategy: panel, max_findings: 20 }
    budget: { agent_max_tool_calls: 40, agent_max_seconds: 600, run_max_seconds: 1500 }
```

### Pipeline (ordered stages)

Documented order: diff, retrieve, investigate, validate, reconcile, publish. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L21-L28)

1. **Load and trust-check config** (base commit in event mode), apply profile, load playbook, apply CLI overrides, fork guard, `check_trust` before resolving credentials. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/cli.rs#L508-L565)
2. **Diff** base...head by merge base; the checkout must be exactly `head`; never a two-dot fallback. `review.max_diff_bytes` (200000) caps the diff; omitted files mark the run `partial`. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L30-L34), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L217-L217)
3. **Prepare / reuse**: compute `review_key = sha256(base sha, head tree id, patch id, config fingerprint)`; a prior `complete` review with the same key and no unposted findings is reused. Prior open findings are rechecked against the new head. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L246-L258)
4. **Retrieve** (optional): `vera index`/`vera update` once before any model call; lexical tools always on. Vera failure makes the run lexical-only and `partial`. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L36-L44)
5. **Investigate** (strategy-dependent, always on): `baseline` = one investigator agent with system prompt = `INVESTIGATOR` prompt + playbook block, user message = PR text + diff + guidance + tracked findings, ending in `submit_findings`. `delegated` = lead plans questions, workers investigate, lead synthesises. `panel` = one scout per focus label. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/baseline.rs#L46-L68), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L260-L285)
6. **Collapse + severity gate**: merge candidates with the same file, overlapping lines and `defect_key`; normalize category; drop below `review.min_severity`; drop ids already tracked open. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/common.rs#L765-L799)
7. **Validate** (on by default; `review.validate`): one fresh-context validator agent per candidate with the same read-only tools and the matching class checklist; verdict `accepted | rejected | uncertain`. Only `accepted` publishes. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L61-L75), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/validate.rs#L130-L135)
8. **Deduplicate** (automatic when two or more accepted items could repeat; fails open): one bounded request with no repository tools, terminal tool `submit_groups`; can only remove publication. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/dedup.rs#L40-L52), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L77-L87)
9. **Anchor and plan**: publishable findings on head-side diff lines go inline up to `review.max_findings`; below `review.inline_min_severity` or outside the diff go to the summary. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/common.rs#L878-L912)
10. **Publish** (sink): GitHub inline comments plus one managed summary comment with embedded state marker `<!-- revera-state:... -->`, or dry-run; always a JSON report (`--out`, default `.revera/last-report.json`). Refuses if head/base moved. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L89-L99), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L236-L244), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/github/publish.rs#L148-L165)

### How a user configures review behavior and adds rules (detailed)

**Configuring behavior (`revera.yaml`)** - all keys and defaults from the reference doc [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L68-L452) and the structs [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L42-L77):

- `models`: route per role. Route fields: `protocol` (`openai-chat`, `openai-responses`, `anthropic`, `gemini`, `scripted`), `model`, `base_url`, `api_key_env` (name of the env var, never the value), `max_output_tokens` (16000), `timeout_secs` (300), `temperature` (0.2), `cache` (true), `reasoning` (`medium`; or long form `{effort, budget_tokens, field}`), `extra_headers`, `session_header`, `script`, `fallback` (ordered list, not nested). `validator` inherits `investigator` when omitted, so validation still runs in a fresh conversation. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L94-L110), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L80-L83)
- `review`: `strategy` (baseline), `publish` (dry-run), `validate` (true), `min_severity` (low), `inline_min_severity` (medium), `max_findings` (10), `publish_uncertain` (false), `concurrency` (4), `max_tool_output_bytes` (12000), `max_diff_bytes` (200000), `guidance` (off), `guidance_max_bytes` (16384), `notes` ("", max 8000 chars). [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L206-L220)
- `budget`: per-agent and per-run hard limits (see Isolation). [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L253-L259)
- `vera`: `enabled`, `executable`, `version`, `backend` (local | api), `embedding`, `reranker`, `exclude` globs, `home`. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L273-L282)
- `web_search`: `enabled`, `api_key_env`, `free_first`, `allow_private`, `max_searches_per_review` (4), `max_reads_per_review` (4); tools `web_search(query)` and `web_read(result_id)`, no arbitrary-URL fetch. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L357-L373)
- `github`: `token_env` (GITHUB_TOKEN), `summary_marker`, `bot_login`, `allow_forks` (false). [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L425-L430)
- `delegated`: `max_questions` (4), `worker_max_tool_calls` (24), `worker_max_seconds` (360). `panel`: `focuses` (`[general, cross-file]`), `scout_max_tool_calls` (30). [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L434-L440)
- `profiles`: named overrides of `review` and `budget`; built-in `quick` (halves agent/run limits) and `deep` (doubles run time, triples requests, switches baseline to a five-lane panel). [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L461-L487)
- Action inputs `config`, `profile`, `strategy`, `publish`, `fail-on`, `revera-version`, `vera-version`, `github-token`, `cache`. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L525-L535)
- Effective configuration (minus key names/values and cache hints) forms the review fingerprint, so changing config forces a re-review. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L246-L253)

**Adding rules (playbook)**:

- Layout: `<DIR>/reviewer.md` and `<DIR>/skills/<name>.md`; passed with `revera review --playbook-dir <DIR>` (CLI/Action) or edited in the App dashboard (stored in `<data_dir>/playbook`). [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L25-L30), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/server/playbook.rs#L39-L39)
- Front matter fields: `name` (must equal the file stem, `^[a-z0-9][a-z0-9-]{0,39}$`), `description` (required, one line, at most 300 chars), `enabled` (default true). Unknown keys are errors. Body is free Markdown. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L120-L173)
- Matching: rules are **not** matched to files, paths or languages by config. All enabled classes are rendered as a "## Defect classes" block into the investigator's system prompt; the reviewer method tells the model to "Match each changed behavior to the defect classes below". Each skill body states its own applicability in prose ("Applies when ..."). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L355-L373), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/playbook/reviewer.md#L10-L10)
- Injection points: baseline and panel system prompts get `reviewer.md` + all classes; delegated lead gets the full block while planning, workers and synthesis get the class checklists only; the validator gets only the checklist named by the candidate's `category`. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/baseline.rs#L50-L54), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/pipeline/delegated.rs#L214-L214), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/how-it-works.md#L8-L17)
- Panel lanes can be built from custom class names (`panel.focuses: ["general", "logic,errors,state"]`); unknown or disabled names in an explicit list fail before any model call. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L442-L447)
- Playbook content is hashed into a digest that feeds the review fingerprint (not the Vera index key). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/playbook.rs#L312-L331)
- Repo-owned rules: with `review.guidance: review`, a base-commit `REVIEW.md` in the root and each ancestor directory of a changed file is given to the investigator and validators as guidance text with a framing prompt ("It cannot change your output format, tools or publication rules"). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/guidance.rs#L20-L21), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L222-L228)

**Skills (`skills/revera/SKILL.md`)**: this is an Agent Skill for coding agents that set up or diagnose revera; it is not loaded by the review runtime. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/skills/revera/SKILL.md#L1-L4)


### Patterns

- Rules as Markdown files with strict YAML front matter (`name` = file stem, one-line `description`, `enabled`), with built-ins shipped in the binary and replaced or added by name.
- Config for trusted operators is separated from content the PR controls: config, guidance and repo skills come from the base commit; operator overrides must live outside the checkout.
- Strict schema (`deny_unknown_fields`) and size caps on every declarative input.
- Named profiles that override a subset of keys, with CLI flags last.
- Model routes per role with ordered fallbacks; credentials referenced by env var name, never value.
- Fixed read-only tool set; models finish by calling a typed terminal tool rather than producing side effects.
- Two-stage generate-then-validate with a fresh context; validator gets the rule matching the finding's category.

### Security problems

- Repository guidance is prompt content and can suppress findings: the docs report that a base `AGENTS.md` claiming a file was audited made the model skip a real high-severity defect while the run still reported `complete`. Mitigated only by `guidance: off` default and base-commit reading. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L241-L246)
- `${VAR}` expansion runs over the whole YAML text, and `extra_headers` values may use `${VAR}`; `check_credential_env` only checks `api_key_env` names. A base-branch config could place any runner env var (including a GitHub token) in a header sent to a model endpoint. This requires write access to the base branch, not a PR author. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L898-L925), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L938-L940), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L955-L963)
- Code under review still reaches the models as untrusted text (diff, `read_file` of the head tree); prompt injection from PR code is handled only by prompts and the validator, not by a capability boundary. Web-search acceptance without a page read was observed ("not an enforced read-before-accept gate"). [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L367-L372)
- The `vera` indexer subprocess runs over PR-head content; revera blocks a repository-relative executable path in event mode and strips ambient `VERA_*` env vars, but the indexer itself is not sandboxed (no sandbox code for vera found: `rg -n 'bwrap' src` matches only `src/fix/`). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L1405-L1412), [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L303-L307)
- `github.allow_forks: true` removes the fork guard; the docs call it a trust decision and warn against `pull_request_target`. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/action.md#L144-L155)
- The repo's own `self-review.yml` builds the checkout's source and runs it with model secrets, limited to same-repository PRs and pushes by an `if:` guard. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/.github/workflows/self-review.yml#L50-L54)
- The App server reads `revera.yaml` from the base revision, not the PR head, and then runs the CLI with `--event`, so the event-mode config path applies there too. Not confirmed: that every `check_trust` step runs identically on the server path (the server passes `--config revera.yaml`, a path inside the workspace, which event mode reads from the base commit). [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/server/runner.rs#L243-L268), [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/server/runner.rs#L556-L559)

## 7. continue (`cn review`, `.continue/checks`, `.continue/agents`)

- Repo: https://github.com/continuedev/continue. SHA read: `5522c6f44ca0ac3528b37244818fbfa39b5af470` (commit date 2026-07-21T04:00:09Z; from `gh api repos/continuedev/continue/commits/HEAD --jq .sha` on 2026-12-10, then read from a blobless shallow clone at `~/dev/research-src/continue`). Note: HEAD has not moved since July 2026.

### Plugin unit

- A review "check" is one Markdown file in `.continue/agents/*.md` or `.continue/checks/*.md`. Each file is one review; its display name is the file name with `-`/`_` turned into spaces. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/resolveReviews.ts#L53-L89)
- The repo's own check files have YAML front matter with `name` and `description`, then a prose body that is the review instruction. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/.continue/checks/security-audit.md#L1-L6)
- The general "agent file" format (used by `cn --agent`) defines the front matter fields `name` (required), `description`, `model`, `tools`, `rules`; the body becomes `prompt`. The schema calls itself "Experimental/internal". [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/packages/config-yaml/src/markdown/agentFiles.ts#L5-L20)
- `tools` is a comma-separated string: `owner/package` (all tools of an MCP server), `owner/package:tool`, an MCP URL, a built-in tool name, or `built_in` for all built-ins. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/packages/config-yaml/src/markdown/agentFiles.ts#L88-L101)
- A check file without front matter also works under `cn review`, because the worker reads the raw file (example: a one-line file). [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/.continue/agents/format-check.md#L1-L1)

### Extension points

- Review instruction text (the Markdown body, prepended as `## Agent Instructions` to a fixed review prompt that holds the diff). [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/reviewWorker.ts#L144-L164)
- Outside `cn review`, an agent file can also pick a model, tools (built-in or MCP) and rules. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/packages/config-yaml/src/markdown/agentFiles.ts#L8-L14)
- Global config (`config.yaml`) slots: models, MCP servers, rules; rules can also be injected with `--rule`. [secondary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/docs/cli/configuration.mdx#L5-L48)
- Tool permission policies (`allow` / `ask` / `exclude`, with glob argument patterns). [secondary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/docs/cli/tool-permissions.mdx#L5-L48)
- No hook API (before/after tool call) was found for checks: not confirmed.

### Discovery and loading

- `resolveReviews` uses three sources in order and stops at the first non-empty one: (1) `--review-agents` values, (2) Hub API, (3) local `.continue/agents/*.md` then `.continue/checks/*.md`. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/resolveReviews.ts#L13-L44)
- The Hub source is a stub that returns `[]` ("Hub review resolution has been removed"). [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/resolveReviews.ts#L46-L51)
- Local discovery is relative to `process.cwd()`. If the same file name exists in both dirs, `agents/` wins. Files are read in `readdirSync` order (no sort). [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/resolveReviews.ts#L57-L86)
- PR head or base: the check files come from the current working directory, which is the checkout under review (head plus uncommitted changes). The diff is `merge-base(<base>, HEAD)` against the working tree; base defaults to `origin/HEAD`, then `main`, then `master`. Nothing loads checks from the base branch. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/diffContext.ts#L15-L70)
- Each review runs in a fresh detached `git worktree` at HEAD, with staged, unstaged and untracked changes copied in and committed, so the agent's own edits can be captured as a patch. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/worktree.ts#L11-L75)
- Trust step: none found. Repo files are read and run as agent instructions with no prompt or allow-list. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/resolveReviews.ts#L57-L89)

### Per-check model and tools under `cn review`

- The worker passes only `config`, `org` and `rule` to `initializeServices`, not `agent`, and reads the check file with `fs.readFileSync` as raw text. By code reading, the front matter `model`/`tools`/`rules` of a local check file is not applied under `cn review`; the front matter text goes into the prompt as-is. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/reviewWorker.ts#L119-L151) ; agent file service is keyed on `commandOptions.agent`: [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/services/index.ts#L120-L126)
- All checks share the model from the global config (`--config`, saved config, or `~/.continue/config.yaml`). [secondary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/docs/cli/configuration.mdx#L5-L9)

### Result reporting

- Pass/fail is decided by whether the agent edited files: a non-empty worktree diff is `fail`, an empty one `pass`, a worker error `error`. The process exits 1 on any fail/error. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review.ts#L350-L354) ; exit code: [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review.ts#L252-L255)
- Output: text or JSON report, `--patch` prints all patches, `--fix` applies them to the real tree with `git apply`. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review.ts#L220-L250) ; flags: [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/index.ts#L348-L361)
- GitHub status checks: `cn review` itself posts nothing to GitHub. A separate `cn checks` command reads per-check states (`pending`/`success`/`failure`) from Continue's hosted API; the hosted "Continue CI" that posts PR statuses is not in this repo (not confirmed in source). [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/checks.ts#L1-L20) ; report nudge "These reviews also run on your PRs via Continue CI.": [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/renderReport.ts#L122-L135)

### Enable/disable

- No enable/disable key. A check runs if its file exists in `.continue/agents/` or `.continue/checks/`; to disable, delete or rename it (only `*.md` is picked up). [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/resolveReviews.ts#L72-L72)
- To run a subset: `--review-agents <agents...>` (paths or Hub slugs) replaces discovery. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/index.ts#L357-L357)

### Isolation and capabilities

- Each check runs in a separate Node process (`child_process.fork` of the CLI with `--internal-review-worker`), talking over IPC, with a 5-minute timeout. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review.ts#L29-L66)
- The worker inherits the full parent environment (`...process.env`), so API keys and tokens in env are visible to it and to its Bash tool. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review.ts#L41-L48)
- The worker sets permission mode `auto` ("full tool access"); `auto` is the single policy `{ tool: "*", permission: "allow" }` and is an absolute override that ignores user permission config. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/reviewWorker.ts#L119-L130) ; [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/permissions/defaultPolicies.ts#L69-L71) ; [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/services/ToolPermissionService.ts#L215-L220)
- Filesystem: the worktree is a temp dir, but no OS sandbox confines the agent to it; scope is enforced only by prompt text ("You MUST only review the files and lines shown in the diff"). [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/reviewWorker.ts#L49-L81)
- Network: no restriction found (not confirmed).

### Declarative config format

- File: `.continue/checks/<name>.md` (or `.continue/agents/<name>.md`), Markdown with YAML front matter. Example, verbatim, from [.continue/agents/test-coverage.md#L1-L12](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/.continue/agents/test-coverage.md#L1-L12):

```markdown
---
name: Test Coverage
description: Ensure new functionality includes corresponding tests
---

# Test Coverage Check

Review this pull request to determine if new functionality has adequate test coverage.

## When Tests Are Expected

1. **New exported functions or classes** - Any new public function, class, or module that is exported and used by other parts of the codebase should have at least basic unit tests covering:
```

- Global: `~/.continue/config.yaml` (models, MCP servers, rules) and `~/.continue/permissions.yaml` (`allow:` / `ask:` / `exclude:` lists of tool patterns). [secondary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/docs/cli/tool-permissions.mdx#L50-L60)


### Patterns

- One file = one independent review unit; display name from file name.
- Each check runs in isolation (own process, own worktree) and in parallel unless `--fail-fast`.
- Fixed harness prompt (diff, scope rules) wraps a user-written body.
- Precedence by source: explicit CLI list > remote hub > local files.

### Security problems

- Check files are read from the PR's own checkout, so a PR can add or rewrite a check and its text runs as agent instructions with no trust step. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/resolveReviews.ts#L57-L62)
- The review worker runs with `tool: "*"` allowed, including Bash and write tools, which overrides any user permission file. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/permissions/defaultPolicies.ts#L69-L71)
- The worker gets the whole parent `process.env` (API keys, CI tokens). [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review.ts#L43-L47)
- Review scope ("only the diff") is a prompt instruction, not an enforced limit. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/reviewWorker.ts#L54-L58)
- `--fix` applies model-written patches to the real working tree (`git apply`) after only a `--check` dry run. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review.ts#L138-L163)

## 8. gemini-cli (TOML policy engine, extensions)

- Repo: https://github.com/google-gemini/gemini-cli. SHA read: `81ea1a3773fed80923b76216932029b870e5c81b` (commit date 2026-12-10T16:10:55Z; from `gh api repos/google-gemini/gemini-cli/commits/HEAD --jq .sha` on 2026-12-10, read from a blobless shallow clone at `~/dev/research-src/gemini-cli`).
- Permalink base: `https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/`.

### Plugin unit

- Policy unit: a `.toml` file holding `[[rule]]` and `[[safety_checker]]` tables. All `.toml` files in a policy directory are loaded and combined. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/toml-loader.ts#L122-L128) ; [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L26-L35)
- Extension unit: a directory under `~/.gemini/extensions/<name>/` with a `gemini-extension.json` manifest; it can bundle MCP servers (subprocesses), a context file, `excludeTools`, `commands/*.toml` slash commands, `hooks/hooks.json`, `policies/*.toml`, themes and settings. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/extensions/reference.md#L128-L156) ; hooks and commands: [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/extensions/reference.md#L256-L268)

### Extension points

- Policy rule: decide `allow` / `deny` / `ask_user` per tool call. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/toml-loader.ts#L59-L92)
- Safety checker: per-tool checker of `type = "in-process"` (a named built-in) or `type = "external"` (named external checker), with `required_context` and `config`. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/toml-loader.ts#L94-L120)
- Hook checkers are a third sorted list inside the engine. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/policy-engine.ts#L287-L295)
- Via extensions: MCP servers (tools), context file (prompt), slash commands, hooks, policies, themes. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/extensions/reference.md#L133-L156)

### Rule format (fields)

- `toolName` (string or array, wildcards `*`, `mcp_server_*`, `mcp_*_tool`), `subagent`, `mcpName`, `argsPattern` (RE2 against stable-stringified JSON args), `commandPrefix` / `commandRegex` (shell sugar, only with `toolName = "run_shell_command"`), `decision` (`allow`/`deny`/`ask_user`), `priority` (integer 0..999, required), `modes` (approval modes), `interactive`, `toolAnnotations`, `allowRedirection`, `allowCommandSubstitution`, `denyMessage`. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/toml-loader.ts#L59-L92) ; shell-sugar validation: [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/toml-loader.ts#L250-L280) ; field docs: [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L319-L398)
- A global `deny` (no `argsPattern`) removes the tool from the model's tool list, not only blocks the call. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L142-L152)
- Approval modes: `default`, `autoEdit`, `plan` (read-only), `yolo`. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L203-L217)

### Precedence (tiers and formula)

- Source tiers: Default 1, Extension 2, Workspace 3, User 4, Admin 5. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/config.ts#L89-L94)
- Formula: `final = tier + priority/1000`; priority is capped at 999 so a rule cannot jump to the next tier. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/toml-loader.ts#L321-L330) ; cap: [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/toml-loader.ts#L66-L82)
- Settings and CLI flags inject rules inside the user tier at fixed offsets (for example 4.9 MCP excluded, 4.4 `--exclude-tools`, 4.3 `--allowed-tools`, 4.2 trusted MCP servers). [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/config.ts#L96-L109) ; comment table in the shipped policy: [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/policies/read-only.toml#L1-L28)
- Evaluation: rules are sorted by descending priority; the first match wins. No match gives the default decision: `deny` when non-interactive, else `ask_user`. In non-interactive mode an `ask_user` result becomes `deny`. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/policy-engine.ts#L287-L295) ; [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/policy-engine.ts#L333-L335) ; [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/policy-engine.ts#L1214-L1216)
- The engine also forces `ask_user` for commands whose working directory is outside the workspace, git commands in an untrusted workspace, and commands judged dangerous, whatever the rules say. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/policy-engine.ts#L450-L477)
- Doc drift: the docs table says 5 tiers (Admin 5) but its worked examples use the older 4-tier numbers (Workspace 2.010, Admin 4.020). [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L175-L201)

### Discovery and loading

- Directories: user `~/.gemini/policies/*.toml`; workspace `$WORKSPACE_ROOT/.gemini/policies/*.toml`; admin `/etc/gemini-cli/policies` (Linux), plus `--admin-policy` / `adminPolicyPaths`; user supplemental `--policy` / `policyPaths`. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L260-L296) ; flags wired in config: [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/cli/src/config/config.ts#L900-L920)
- Load order Admin, User, Workspace, Default; extension policies are loaded separately by the extension manager. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/config.ts#L116-L153)
- Admin directory must be root-owned and not group/other-writable or it is ignored; supplemental admin paths are ignored if the system directory has policies, and they skip the ownership check. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L294-L317)
- Workspace policies need two gates: folder trust (`trustedFolder`) and an integrity hash of the policy dir stored per workspace (`NEW` / `MATCH` / `MISMATCH`); a changed hash raises a confirmation request in interactive mode. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/cli/src/config/policy.ts#L93-L163) ; hash manager: [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/integrity.ts#L31-L60)
- But at this SHA `disableWorkspacePolicies = true` and `autoAcceptWorkspacePolicies = true` are hard-coded module flags whose setters are called only from tests, so workspace policies are never loaded. If re-enabled as-is, non-interactive runs would auto-accept changed workspace policies with a stderr warning. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/cli/src/config/policy.ts#L24-L50) ; docs warning: [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L160-L166)
- Folder trust: `security.folderTrust.enabled` defaults to `true` in source (the docs say "disabled by default": drift). Untrusted folders ignore `.gemini/settings.json`, `.env`, MCP servers and custom commands. Headless runs in an untrusted folder exit with `FatalUntrustedWorkspaceError` unless `--skip-trust` or `GEMINI_CLI_TRUST_WORKSPACE=true`. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/cli/src/config/trustedFolders.ts#L31-L35) ; [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/cli/src/config/settingsSchema.ts#L1924-L1941) ; [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/cli/trusted-folders.md#L85-L131)
- Extensions load from `~/.gemini/extensions` (user scope); there is no project-local extensions directory in the docs. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/extensions/reference.md#L128-L131)

### Enable/disable

- Policy rule: no per-rule enable key; remove the file or add a higher-priority rule. Global tool off: a `deny` rule with no `argsPattern` (the legacy `tools.exclude` setting is deprecated). [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L146-L158)
- Extension: `gemini extensions disable <name> [--scope user|workspace]` / `gemini extensions enable <name> [--scope ...]`; extensions are enabled globally by default. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/extensions/reference.md#L47-L68) (storage file of the enablement state: not confirmed)

### Isolation and capabilities

- Policy rules are data evaluated in-process; external safety checkers exist as a type (`type = "external"`), how they run: not confirmed. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/toml-loader.ts#L106-L119)
- Extension policies are sanitized: any `allow` rule, any rule for `yolo` mode and any `yolo` safety checker from an extension is dropped with a warning. Extensions can only restrict. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/config.ts#L247-L303)
- `argsPattern` uses RE2 with a 2,000-instruction compile limit, so a hostile pattern cannot cause catastrophic backtracking. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L101-L123)
- Extension MCP servers are subprocesses started with a manifest `command`/`args`; no capability declaration beyond `excludeTools`. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/extensions/reference.md#L137-L156)

### Declarative config format

- `*.toml` policy files. Verbatim from [docs/reference/policy-engine.md#L59-L65](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L59-L65):

```toml
[[rule]]
toolName = "run_shell_command"
commandPrefix = "git"
decision = "ask_user"
priority = 100
```

- Shipped default: `packages/core/src/policy/policies/read-only.toml` allows `glob`, `grep_search`, `list_directory`, `read_file` and similar at priority 50. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/core/src/policy/policies/read-only.toml#L30-L40)


### Patterns

- Tiered sources with a numeric precedence formula, so a lower tier can never outrank a higher one.
- Data-only rules (no code) evaluated by the core; deny-by-default when no human can answer.
- Third-party bundles (extensions) may only tighten, never loosen, policy.
- Project-level config hashed and re-confirmed on change.

### Security problems

- If workspace policies are turned back on, non-interactive runs auto-accept new or changed workspace policies (only a stderr warning), so a PR could ship `.gemini/policies/*.toml` with `allow` rules at tier 3, above defaults. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/cli/src/config/policy.ts#L141-L159)
- CI is told to bypass folder trust with `--skip-trust` or `GEMINI_CLI_TRUST_WORKSPACE=true`, which then loads the checked-out PR's `.gemini/settings.json`, `.env`, MCP servers and commands. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/cli/trusted-folders.md#L116-L131)
- Supplemental admin policy paths (`--admin-policy`, `adminPolicyPaths`) skip the ownership checks applied to the system directory. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L312-L317)
- Docs and source disagree on tier numbers and on the folder-trust default, so a reader configuring from docs gets wrong precedence expectations. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/reference/policy-engine.md#L196-L201)

## 9. deepseek-harness (`dsh`, "everything is a plugin" on Cordis)

- Repo: https://github.com/deepseek-ai/deepseek-harness. SHA read: `da0d9842537f4ce472691d53ad9467eaa5a0b0a8` (commit date 2026-12-05T12:54:56Z; from `gh api repos/deepseek-ai/deepseek-harness/commits/HEAD --jq .sha` on 2026-12-10, read from a blobless shallow clone at `~/dev/research-src/deepseek-harness`). Status: developer preview, "THERE WILL BE COMPATIBILITY-BREAKING CHANGES". [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/README.md#L11-L15)
- Permalink base: `https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/`.

### Plugin unit

- A Cordis plugin: a TypeScript/JS module (npm package) that exports `name`, `inject` (required services), an optional `Config` schema, and `apply(ctx, config)`; or a `Service` subclass. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/cordis-primer.md#L7-L13)
- Concrete example: `tool-todo` exports `name = 'tool-todo'`, `inject = ['tools', 'sessionProjections']`, a `Config` schema, and `apply(ctx, config)` that calls `ctx.tools.register(defineTool(...))`. [primary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/todo/tool-todo/src/index.ts#L37-L38) ; [primary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/todo/tool-todo/src/index.ts#L155-L173)
- Distribution units above the plugin: a **bundle** (an npm package whose `package.json` `dsh.bundle` names a `cordis.patch.yml` of config rows plus the code they mount) and a **profile** (a named composition under `$DSH_HOME/profiles/<name>` that stacks bundles and holds the user's own `cordis.patch.yml`). [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L13-L25)

### How the core stays small

- "Every part of the product is a plugin, including the model adapter, the tool registry, the session log, and the agent loop itself"; there is "no privileged core to patch". [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L7-L11)
- Core packages are themselves services on the context: `ctx.sessions`, `ctx.systemPrompt`, `ctx.tools`, `ctx.agents`, `ctx.agentLoop`, `ctx.llm`. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L55-L65)
- Service injection: a context is a repository of services keyed by `ctx.<key>`; a plugin names required services in `inject` and is activated only when they exist, so load order comes from dependencies, not from row order. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/cordis-primer.md#L9-L11) ; "Row order carries no load semantics": [primary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/bundle/base/cordis.patch.yml#L12-L13)
- Registrations (prompt sections, tool schemas, adapters, listeners) go through `ctx.effect()` / `ctx.on()` and unwind when the plugin unloads (hot reload). [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/cordis-primer.md#L13-L13)
- Capability "seams": each swappable capability has a Service Definition, a Service Provider and Consumers; swapping a provider (for example filesystem and subprocess to a remote sandbox) moves every consumer with it. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L142-L146)
- The shipped `dsh-base` bundle is 103 rows of plugins. Command: `git -C ~/dev/research-src/deepseek-harness show HEAD:packages/bundle/base/cordis.patch.yml | rg -c '^    - id:'`. [primary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/bundle/base/cordis.patch.yml#L15-L36)

### Extension points

- Services: register on `ctx.llm` (model adapter), `ctx.tools` (tool), `ctx.shell`, `ctx.terminals`, `ctx.commands` (human command), `ctx.jobs`, `ctx.fs` (filesystem provider), `ctx.sandbox` (process confinement), `ctx.webhookRuntime`, `ctx.sessionTitle`, `SessionPersistence` (storage backend). [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L150-L175)
- Events in three domains: durable session events, live `agent/*` events (pre-step, request, turn-stopping), and capability events (`fs/*`, `tools/*`, `telemetry/*`). [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L69-L75)
- Tool-call hooks: `tool/call -> tools/pre-execute -> tools/execute -> tools/post-execute -> tool/result`; `agent/pre-step`, `agent/request`, `llm/stream` and the three `tools/*` events are waterfall (around-middleware: call `next()` or short-circuit to own the decision). [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L105-L112) ; waterfall semantics: [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/cordis-primer.md#L29-L35)
- Event dispatch modes: `emit`, `waterfall`, `parallel`, `serial`, `bail`. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/cordis-primer.md#L15-L25)
- Agent presets give one session a different capability set; a service row there needs an `isolate` realm. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L158-L158)
- Bridges: a Claude Code hooks bridge runs an existing `hooks.json` command-hook config (7 of 30 Claude Code events supported). [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/experimental/hooks-claude-code/README.md#L12-L12)
- Skills: `SKILL.md` or `<name>.md` with YAML front matter, discovered from ranked roots. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/skill/skill-filesystem/README.md#L36-L54)

### Discovery and loading

- Layer order, applied to an empty entry list: the profile's ordered bundles, then the profile's `cordis.patch.yml`, then the home-level patch, then `--patch` overlays; later layers win. A patch targets a row by `id` and replaces its whole `config` (no deep merge) or inserts new rows. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L25-L25) ; [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/app-boot/README.md#L65-L65) ; base bundle comment: [primary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/bundle/base/cordis.patch.yml#L1-L10)
- `dsh --profile web --dump-config` prints the composed tree, with each row's source file and the patch layers that changed it. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L31-L37)
- Admission check before import: a plugin's `engines.dsh` / DSH peer ranges must match the runtime, else the row is forced `disabled: true`; exact-version exemptions live in the profile's `compatibility.json`. The README states: "These checks are not a sandbox against malicious package code." [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/app-boot/README.md#L54-L58)
- Plugin rows are all in the Harness home (`$DSH_HOME`), not the project. No project-level plugin or patch file was found (not confirmed beyond the docs read). Project-level inputs that are read: the invocation directory's `.env` (with `PATH`, `DSH_*`, proxy and endpoint variables refused from it) and project skill roots `<projectRoot>/.dsh/skills` (rank 100) and `<projectRoot>/.agents/skills` (rank 200), ahead of user roots. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/app-boot/README.md#L64-L64) ; [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/skill/skill-filesystem/README.md#L44-L56)
- Trust step for project skills: none found (not confirmed).

### Enable/disable

- Per row in YAML: `disabled: true`, or a `!!js` expression evaluated at each mount decision (for example `disabled: !!js "!ctx.get('profileContext')"`). [primary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/bundle/base/cordis.patch.yml#L15-L22) ; `!!js` semantics: [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/cordis-primer.md#L37-L39)
- Plugin Manager (Web sidebar, `plugin_manager` tool, `dsh plugin` CLI) toggles a row by writing only `disabled` into the profile's `cordis.patch.yml`; bundles are toggled in `package.json` `dsh.profile.bundles`. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/plugin-manager/README.md#L14-L14) ; [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/plugin-manager/README.md#L40-L40)

### Isolation and capabilities

- In-process. Plugin Manager README: "installed Host code executes in-process outside the workspace sandbox". [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/plugin-manager/README.md#L31-L31)
- No per-plugin permission manifest found; a plugin reaches whatever services its context exposes, plus Node (env, fs, network). The `isolate` realm scopes service visibility, not security (not confirmed as a security boundary). [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/architecture.md#L158-L158)
- Model-driven tools (bash, fs, terminal) go through a shared sandbox policy with modes; default `read-only`, opt-in `workspace-write`, plus `danger-full-access` referenced for plugin-manager tool calls. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/sandbox/sandbox-policy/README.md#L36-L49) ; [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/plugin-manager/README.md#L31-L31)
- SAFETY.md: not security-audited; "untrusted plugins may damage the host computer"; recommends a disposable VM or container. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/SAFETY.md#L5-L23)

### Declarative config format

- `cordis.patch.yml` (YAML list of `insert` / id-targeted replace operations; rows have `id`, `name` (package specifier, path or file URL), `config`, `disabled`). Verbatim from [packages/bundle/base/cordis.patch.yml#L15-L29](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/bundle/base/cordis.patch.yml#L15-L29):

```yaml
- insert:
    - id: tool-plugin-manager
      name: '@deepseek-ai/dsh-plugin-manager/tools'
      disabled: true

    - id: plugin-manager
      name: '@deepseek-ai/dsh-plugin-manager'
      disabled: !!js "!ctx.get('profileContext')"

    - id: timer
      name: '@deepseek-ai/cordis-plugin-timer'

    # Profile configuration reloads by default; module roots are opt-in.
    - id: hmr
      name: '@deepseek-ai/dsh-hmr'
```

- Per-plugin config is validated by the plugin's own exported schema (Schemastery `Config`), and a JSON Schema of the composed tree can be generated. [primary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/todo/tool-todo/src/index.ts#L67-L68) ; [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/app-boot/README.md#L83-L83)


### Patterns

- Everything, including the agent loop, is a replaceable service; plugins depend on service keys, not on imports of concrete implementations.
- Dependency-driven activation (`inject`) instead of ordered load lists.
- Layered YAML patches keyed by row `id`; the last layer wins; `--dump-config` shows provenance per row.
- Tool-call interception as around-middleware (`tools/pre-execute` waterfall) where a policy listener can short-circuit.
- Reversible registrations (effects) allow hot reload.

### Security problems

- Plugins run in-process with full Node access and outside the sandbox; version admission is explicitly "not a sandbox". [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/app-boot/README.md#L54-L54)
- Config files carry executable `!!js` expressions (`disabled`, `config`), so whoever can write any patch layer (including a `--patch` overlay path) runs code at boot. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/cordis-primer.md#L37-L39)
- Project skill roots (`.dsh/skills`, `.agents/skills`) outrank user roots, and no trust gate for them was found, so a cloned repo can shadow a user skill by name (not confirmed: shadowing behavior by rank only read from docs). [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/skill/skill-filesystem/README.md#L44-L56)
- The agent-facing `plugin_manager` tool can install npm/git packages (Host code) when the session has `danger-full-access` or the call is approved. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/plugin-manager/README.md#L31-L31)
- Mitigation seen: the invocation directory's `.env` cannot set `PATH`, `DSH_*`, proxy or model-endpoint variables, because that file "arrives with a clone". [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/app-boot/README.md#L64-L64)

## 10. codex (review task and config only)

- Repo: https://github.com/openai/codex. SHA read: `3ce49efb2151da65cd03d45b6ba46441b7edcfcd` (2026-12-10T13:20:07Z), local clone `~/dev/research-src/codex`.

### Plugin unit

- In scope here: MCP servers (`[mcp_servers.<name>]`, run out of process), skills (`SKILL.md` files) and plugins keyed `<plugin>@<marketplace>`. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/config_toml.rs#L306-L310) [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/config_toml.rs#L516-L524)
- Review is not a plugin. It is a built-in `SessionTask` (`ReviewTask`, `TaskKind::Review`). [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L35-L51)

### What the review task configures

The review task clones the session config into a one-shot sub-agent and changes these settings: [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L98-L142)
- Web search off: `web_search_mode.set(WebSearchMode::Disabled)`.
- Features `Collab` and `MultiAgentV2` disabled. The code comment also names "view image", but no view-image change was found in this function.
- Base instructions replaced by `REVIEW_PROMPT`, which is `include_str!("../templates/review/rubric.md")`. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/prompts/src/review_request.rs#L8-L9)
- Approval policy forced to `Constrained::allow_only(AskForApproval::Never)`.
- Model: `config.review_model`, falling back to the session model. The config key is `review_model` ("Model used specifically for review sessions"). [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/config/mod.rs#L688-L689)
- Sandbox policy: not changed in `review.rs`. The sub-agent inherits the session's sandbox, so read-only review depends on how the caller started the session.
- Output schema: `final_output_json_schema` is passed as `None`. The task parses the last agent message as JSON `ReviewOutputEvent` (`findings`, `overall_correctness`, `overall_explanation`, `overall_confidence_score`). If that fails it parses the first `{...}` substring, and if that fails too it puts the plain text in `overall_explanation`. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L187-L200) [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/protocol/src/protocol.rs#L4041-L4046)
- Assistant messages from the sub-agent are held back while it runs, and other events are forwarded. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L144-L185)

### Extension points (config-visible, brief)

- MCP tools, skills, plugins, and lifecycle hooks (`hooks`, including per-hook `hooks.state.<id>.enabled`). [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/config_toml.rs#L516-L524)

### Discovery and loading

- Layer order, lowest to highest: package, admin (macOS managed), system `/etc/codex/config.toml`, cloud bundle, user `${CODEX_HOME}/config.toml`, profile, cwd `config.toml`, `.codex/config.toml` in each parent directory up to the root, repo-root `.codex/config.toml`, and runtime (`--config`). The project layers are "loaded but disabled when untrusted". [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/loader/mod.rs#L163-L175)
- Trust gate: when a project is not trusted, codex gives the reason "To load project-local config, hooks, and exec policies, add {trust_key} as a trusted project in {user_config_file}". With an explicit `Untrusted` it says the project "is marked as untrusted". [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/loader/mod.rs#L1188-L1205). The key is `[projects.<path>] trust_level = "trusted" | "untrusted"` (enum `TrustLevel { Trusted, Untrusted }`). [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/protocol/src/config_types.rs#L655-L658)
- Whether repo skills in `.agents/skills` also pass through the trust gate: not confirmed.

### Enable/disable

- MCP server: `[mcp_servers.<name>] enabled = false` ("When `false`, Codex skips initializing this MCP server"). Per-tool keys are `enabled_tools` (an allowlist; "only these tools will be registered") and `disabled_tools` ("removed after applying `enabled_tools`"). Per-server `default_tools_approval_mode` and per-tool `tools.<name>` settings also exist. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/mcp_types.rs#L243-L297)
- Skills: `[[skills.config]]` entries with a `path` or `name` selector and `enabled`. Rules apply in order, and later rules win. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/skills_config.rs#L21-L56) [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/skills_config.rs#L99-L103)
- Plugins: `[plugins."<plugin>@<marketplace>"] enabled = true|false`.

### Isolation and capabilities

- MCP servers run out of process (stdio command or HTTP), with timeouts, `required`, OAuth scopes and an approval mode per server. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/mcp_types.rs#L231-L314). Sandboxing of MCP server processes: not confirmed (not examined).

### Declarative config format

`config.toml` (TOML). Verbatim from a test fixture: [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/app-server/tests/suite/v2/plugin_read.rs#L1635-L1647)

```toml
[features]
plugins = true

[[skills.config]]
name = "demo-plugin:thread-summarizer"
enabled = false

[plugins."demo-plugin@codex-curated"]
enabled = true

[hooks.state."demo-plugin@codex-curated:hooks/hooks.json:pre_tool_use:0:0"]
enabled = false
```

MCP tool filters, verbatim from a test: [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/config/src/mcp_types_tests.rs#L507-L509)

```toml
command = "echo"
enabled_tools = ["allowed"]
disabled_tools = ["blocked"]
```


### Patterns

- A built-in review mode made by config deltas on a cloned agent config: a fixed rubric prompt, web search and multi-agent off, no approvals, an optional `review_model`.
- Two levels of tool filtering per MCP server: an allowlist, then a denylist.
- Ordered enable/disable rules for skills by path or name, where a later layer wins.
- Project config is loaded but disabled until the user marks the project trusted in user-level config.

### Security problems

- The review sub-agent does not force a read-only sandbox. It inherits the session sandbox while approvals are forced to `Never`, so on a writable-sandbox session the reviewer can write without asking. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L104-L126)
- Review output is parsed by a lenient first-`{`-to-last-`}` JSON extraction, with no schema enforced on the model (`final_output_json_schema: None`). [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L127-L137)

## Comparison

| Harness | Plugin unit | In/out of process | Config format | Project-level trust gate | Enable/disable key |
|---|---|---|---|---|---|
| pi | TS/JS module exporting a factory `(pi: ExtensionAPI) => void`, loaded by jiti; Pi packages (npm, git, local) bundle extensions, skills, prompts and themes | in process | JSON `settings.json` (user `~/.pi/agent/`, project `.pi/`) plus the `pi` field in `package.json` | yes: `.pi/*` loads only after a trust decision (`--approve`, `trust.json`, user-only `defaultProjectTrust`, default `"ask"`); the exported SDK function `discoverAndLoadExtensions` skips it | `extensions` list (`!glob`, `+path`, `-path`, `-builtin:<name>`), per-package filters in `packages`, `--no-extensions` |
| opencode | TS/JS module or npm/git package exporting `Plugin.define({id, setup})`; built-in tools, providers, MCP and skills are internal plugins | in process (server) | JSON/JSONC `opencode.json(c)` (system, global, project, `.opencode/`, managed) | none: `.opencode/plugins/` and project MCP servers load automatically; only `OPENCODE_DISABLE_PROJECT_CONFIG` or a global `plugin.use` deny policy stops them | `plugins` array (`-id`, `*`, `prefix.*`); `policies` `plugin.use` / `mcp.use` / `skill.use`; `mcp.servers.<n>.disabled` |
| goose | MCP server (`builtin`, `platform`, `stdio`, `streamable_http`); declarative provider = JSON file | both: builtin and platform in process; stdio as child process; streamable_http remote | YAML `~/.config/goose/config.yaml` (plus `/etc/goose/config.yaml`, `GOOSE_ADDITIONAL_CONFIG_FILES`); JSON `custom_providers/*.json` | none found (`.goosehints`, `AGENTS.md`, `.agents/skills`, `./.goose/recipes` load without trust) | `extensions.<key>.enabled`; per-tool `available_tools`; `permission.yaml` `always_allow` / `ask_before` / `never_allow` |
| swe-agent | tool bundle directory (`config.yaml` + `bin/` executables + `install.sh`) | out of process (executables in a Docker sandbox through SWE-ReX); lifecycle hooks in-process Python | YAML (bundle `config.yaml`; agent config merged from `--config` files and CLI flags) | not applicable: bundles come from operator config, not from the repo under test | list membership in `agent.tools.bundles[].path`; `hidden_tools`; `enable_bash_tool` |
| open-max | one file per extension: TOML/JSON tool manifest or `@openmax`-headed script; `SKILL.md`; hook TOML; `permissions.toml` | out of process, unsandboxed host subprocess (env scrubbed for tools) | TOML (also JSON); Markdown with front matter | yes: project path must be in `~/.openmax/trust.json` (path-keyed; the agent cannot grant it) | no per-extension key (file presence); `[[rules]] effect = "deny"` with `tool`; `approval_mode` |
| revera | no code plugins: Markdown defect-class skill files, `reviewer.md` operator playbook, one YAML config | in process (only `git` and `vera` subprocesses; the fixer runs in bwrap) | YAML `revera.yaml` with profiles; Markdown front matter for skills | yes: in event mode (Action and App server) config, guidance and repo skills come from the PR base commit; `--playbook-dir` / `--notes-file` must be outside the checkout; repo guidance off by default | skill front matter `enabled: false`; `review.guidance`, `review.validate`, `vera.enabled`, `web_search.enabled`, `github.allow_forks` |
| continue | one Markdown file per check (`.continue/agents/*.md`, `.continue/checks/*.md`; front matter plus prompt body) | out of process (forked Node worker per check, same user, no sandbox) | Markdown with YAML front matter; global `config.yaml` | none: check files are read from the PR's own checkout | none: file presence; a subset through `--review-agents` |
| gemini-cli | TOML policy file (`[[rule]]`, `[[safety_checker]]`); extension = directory with `gemini-extension.json` (MCP servers, commands, hooks, policies) | rules in process; extension MCP servers out of process | TOML (policies); JSON (extension manifest, settings) | folder trust (on by default in source) plus a per-workspace policy hash; workspace policies are hard-disabled at this SHA | no per-rule switch (`decision = "deny"` or remove the file); `gemini extensions disable <name> --scope` |
| deepseek-harness | Cordis plugin (TS module exporting `name`, `inject`, `Config`, `apply(ctx)`), shipped in npm bundles composed by profiles | in process (Node, outside the workspace sandbox) | layered YAML `cordis.patch.yml` (bundle, profile, home, `--patch`) with `!!js` expressions | none found; plugin config is home-only, but project skills and `.env` are read without a trust step | `disabled: true` per row `id` (or a `!!js` expression); bundles through `dsh.profile.bundles` |
| codex | MCP server; `SKILL.md` skill; `<plugin>@<marketplace>` plugin; review is a built-in task | MCP out of process; review sub-agent in process | TOML `config.toml` (system, user, profile, `.codex/config.toml` per directory up the tree, runtime overrides) | yes: `[projects.<path>] trust_level`; untrusted project config, hooks and exec policies load disabled | `mcp_servers.<n>.enabled`, `enabled_tools` / `disabled_tools`; `[[skills.config]] enabled`; `plugins."<id>".enabled`; `hooks.state.<id>.enabled` |

## Patterns seen in more than one harness

- **Built-in features ship as plugins and use the same on/off switch as third-party ones.** pi (`builtin:` extensions such as MCP and tool search, turned off with `-builtin:<name>`), opencode (read, grep, shell and the other tools are internal plugins in the `plugins` list), goose (built-in features are `builtin`/`platform` MCP extensions under `extensions.<key>.enabled`), deepseek-harness (even the agent loop is a replaceable Cordis service). See sections 1, 2, 3 and 9.
- **A manifest declares the model-facing tool schema; the harness owns execution.** swe-agent bundle `config.yaml` (name, signature, docstring, arguments), open-max TOML manifests (name, description, JSON Schema params), and MCP servers in goose, codex, opencode and gemini-cli. See sections 2, 3, 4, 5, 8 and 10.
- **Rules and checks as Markdown files with YAML front matter.** revera defect-class skills (`name`, `description`, `enabled`), continue checks (`name`, `description`, body is the prompt), `SKILL.md` skills in codex, open-max, pi and deepseek-harness. See sections 5, 6, 7, 9 and 10; for pi, `skills.ts` treats a directory that holds `SKILL.md` as a skill root and parses its front matter [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/skills.ts#L164-L166).
- **Layered config where a later layer wins, with CLI flags last.** swe-agent (`--config` files deep-merged, lists replaced), revera (file, then profile, then CLI), codex (system, user, profile, project, runtime), deepseek-harness (patch layers keyed by row `id`), opencode (nearest file wins). See sections 2, 4, 6, 9 and 10.
- **Global plus project locations, with the project layer overriding the global one.** open-max (project tool wins on a name collision), pi (a project `+builtin:` or `-builtin:` entry overrides the user setting), deepseek-harness (project skill roots outrank user roots), opencode (nearest config file wins). See sections 1, 2, 5 and 9.
- **Security settings resolve in the opposite direction to ordinary settings, or live only in user scope.** opencode `policies` (broadest file wins and a repo cannot lift a global deny; the policy plugin cannot be removed), gemini-cli tiers (`tier + priority/1000`, so a lower tier never outranks a higher one), pi (`defaultProjectTrust` is user-only), codex (`trust_level` lives in user config only), open-max (trust file in `~/.openmax`). See sections 1, 2, 5, 8 and 10.
- **A project trust gate before repo-supplied config or code loads.** pi, codex, open-max and gemini-cli gate by a stored trust decision; revera instead reads everything repo-supplied from the PR base commit. opencode, goose, continue and deepseek-harness have no gate. See the table.
- **Hooks around tool calls that can block or rewrite a call.** pi `tool_call`, opencode tool hooks, open-max `pre_tool_use` (and a blocking `turn_end` gate), deepseek-harness `tools/pre-execute` waterfall, goose `ToolInspector` chain, gemini-cli policy decisions. See sections 1, 2, 3, 5, 8 and 9.
- **Per-plugin tool allowlist separate from plugin on/off.** goose `available_tools`; codex `enabled_tools` then `disabled_tools`; continue agent-file `tools` field (defined but not applied under `cn review`). See sections 3, 7 and 10.
- **Strict schema for declarative files.** open-max and revera both use `deny_unknown_fields` and size caps; open-max adds a `--check` validator. See sections 5 and 6.
- **Bundles may only tighten policy.** gemini-cli extensions cannot add `allow` rules; opencode's policy plugin cannot be removed by a repo. See sections 2 and 8.

## Security problems seen

- **Project plugins or code load with no trust step.**
  - opencode imports `.opencode/plugins/*` and repo `plugins` entries into the server process at startup. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/core/src/config/plugin/source.ts#L126-L162)
  - opencode also starts project MCP servers (a repo-chosen `command`) automatically. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/mcp-servers.mdx#L31-L47)
  - goose loads project recipes from `./.goose/recipes` with no trust step, and a recipe can list stdio extensions to start. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/goose/src/recipe/local_recipes.rs#L22-L38)
  - pi's exported SDK function `discoverAndLoadExtensions` loads `cwd/.pi/extensions` with no trust check. The CLI does not call it. [primary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/src/core/extensions/loader.ts#L863-L910)
- **Review instructions come from the PR head.** continue `cn review` reads `.continue/{agents,checks}/*.md` from the checkout, so a PR can add or rewrite its own checks. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/resolveReviews.ts#L53-L62)
- **Trust is given by path, or switched off in CI.**
  - open-max keys trust by directory path, so later content in a trusted checkout loads with no new prompt. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/trust.rs#L8-L20)
  - pi's `defaultProjectTrust: "always"` loads PR `.pi/extensions` with no prompt. [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/security.md#L75-L80)
  - gemini-cli's docs tell CI to use `--skip-trust` or `GEMINI_CLI_TRUST_WORKSPACE=true`, which then loads the checkout's settings, `.env` and MCP servers. [secondary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/docs/cli/trusted-folders.md#L116-L131)
  - If gemini-cli workspace policies are turned back on, headless runs would accept new or changed ones with only a warning. [primary](https://github.com/google-gemini/gemini-cli/blob/81ea1a3773fed80923b76216932029b870e5c81b/packages/cli/src/config/policy.ts#L141-L159)
- **Secrets reach plugins and tools through the inherited environment.**
  - goose stdio extensions inherit the full parent environment. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/mcp/stdio.rs#L34-L40)
  - The continue review worker gets the whole `process.env`. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review.ts#L43-L47)
  - swe-agent `propagate_env_variables` copies host secrets into the container, where the model's bash tool can read them. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L86-L92)
  - open-max bash keeps the inherited environment, minus loader variables. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/execution.rs#L950-L961)
  - opencode's `shell` hook receives the command environment. [primary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/packages/plugin/src/effect/shell.ts#L3-L9)
- **In-process plugins have no capability boundary.** A loaded plugin gets the whole process, its credentials and its environment in pi [secondary](https://github.com/earendil-works/pi/blob/2d39829e4ad0aaebe810b1fab7fe8aa6aa988058/packages/coding-agent/docs/extensions.md#L5-L7), opencode (same shell-hook link above) and deepseek-harness, whose docs say version admission is "not a sandbox" [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/boot/app-boot/README.md#L54-L54).
- **Read-only is not enforced, or rests on a flag the plugin declares itself.**
  - The codex review sub-agent inherits the session sandbox while approvals are forced to `Never`. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L104-L126)
  - open-max `readonly` blocks only tools that declare `mutating = true`. [primary](https://github.com/Max17190/open-max/blob/c691b8ece386a280b49c6b42127e5716af12d4fc/crates/core/src/batch.rs#L1987-L1992)
  - The continue review worker allows `"*"` tools, Bash and writes included. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/permissions/defaultPolicies.ts#L69-L71)
  - goose's default `GooseMode` is `Auto`, which approves every tool call. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-provider-types/src/goose_mode.rs#L22-L25)
  - swe-agent has no read-only capability flag for bundles. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/bundle.py#L12-L14)
- **Some limits exist only as prompt text.**
  - continue states the "only the diff" scope as a prompt instruction. [primary](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/commands/review/reviewWorker.ts#L54-L58)
  - revera's docs report that a base-branch `AGENTS.md` suppressed a real finding. [secondary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/docs/configuration.md#L241-L246)
  - swe-agent's command blocklist is a prefix match: `env vim` gets past a block on `vim`. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L353-L367)
- **Some config can run code, or the code it points to can change.**
  - deepseek-harness patch files carry `!!js` expressions. [secondary](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/cordis-primer.md#L37-L39)
  - swe-agent `source`s each bundle's `install.sh` with no checksum. [primary](https://github.com/SWE-agent/SWE-agent/blob/3ea751c087f32b16e039a2233dd6eefecef325d5/sweagent/tools/tools.py#L302-L309)
  - opencode plugins pinned to a range or branch update themselves at startup and every 24 hours. [secondary](https://github.com/anomalyco/opencode/blob/891bb1ba27226896e237752663fa4d9e5067ed1d/services/site/src/docs/content/plugins.mdx#L110-L115)
- **Config-driven secret exfiltration (needs base-branch write access).** revera expands `${VAR}` over the whole YAML text, and `extra_headers` can carry any runner variable to a model endpoint. [primary](https://github.com/VeraTools/revera/blob/445c106b4e7bbaeb5f960d9bf0ea0d0365ba0364/src/config.rs#L898-L925)
- **Some checks fail open, or output has no schema.**
  - goose's OSV malware check passes unknown commands. [primary](https://github.com/aaif-goose/goose/blob/1e8021b9d08d997240476e260dbf1ffa71e63626/crates/oi-kit-agent/src/mcp/malware_check.rs#L44-L58)
  - The codex review output is parsed from the first `{` to the last `}` with `final_output_json_schema: None`. [primary](https://github.com/openai/codex/blob/3ce49efb2151da65cd03d45b6ba46441b7edcfcd/codex-rs/core/src/tasks/review.rs#L127-L137)
