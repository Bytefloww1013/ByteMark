# v1 scope and repository layout

Date: 2026-12-10. Architecture: `adr-0001-plugin-kernel-shape.md`. Requirement IDs refer to `potential-requirements.md`. Size ranges come from report §9.1 and are estimates derived from measured reference cores, not measurements of this harness.

## 1. v1 scope

v1 has one goal: run beside ByteMark on OpenCode and score at least as well on the replay set (R1: 14 PRs, 33 known bugs, about 3 runs per PR). Everything not needed for that goal waits.

### 1.1 Kernel (not plugins)

| Part | Crate | Report §9.1 row | Estimate |
|---|---|---|---|
| Loop state machine, no I/O | `review-core` | Agent loop | 1,770 to 2,600 lines, shared with the subagent runner below |
| Plugin host, config loader and schema, safety rules, git service, secret store, event bus, bounds | `review-kernel` | CLI, config and result stream | 500 to 1,500 lines, plus the plugin host (not estimated) |

### 1.2 Plugins

Must means v1 cannot reach its goal without it. Later means after the first replay-set run.

| Extension point | Plugin | v1 | Why |
|---|---|---|---|
| `Provider` | `anthropic-messages` | Must | PR1, PR4 |
| `Provider` | `openai-chat` | Must | PR1, PR4 |
| `Provider` | `openai-responses` | Must | PR4: the default fallback model is Responses-only |
| `Catalog` | `opencode`, `opencode-go` | Must | PR2; test the live endpoint first (PR9) |
| `Catalog` | `custom` (rows from config for any compatible provider) | Must | PR1 |
| `Catalog` | `models-dev` (run-time refresh) | Later | PR5; a compiled table plus config rows is enough for the replay set |
| `Tool` | `read` (head tree, paged) | Must | T8, T9 |
| `Tool` | `grep` (`grep-searcher`, match caps, next-step messages) | Must | T3, T5, T6 |
| `Tool` | `find` | Must | T6 |
| `Tool` | `diff` (changed files, hunk context) | Must | P1 |
| `Tool` | `git-log`, `git-blame` | Must | T1 |
| `Tool` | `github-pr` (read-only: PR body, comments, check runs) | Must | T2; era-A reviews read CI status (WO-4.12) |
| `Tool` | `jq` (`jaq` with limits) | Must | T3, T10 |
| `Tool` | `outline` (tree-sitter) | Later | Not a fixed requirement; first candidate for v1.1 |
| `Tool` | `code-graph` | Later (backlog) | T13 |
| `ContextPack` | `pr-context` (diff stats, merge base, labels) | Must | Codex merge-base idea |
| `ContextPack` | `bytemark-scans` | Later | Scans stay in ByteMark's Python step in v1 |
| `ContextPack` | `test-run` (pre-loop, token-free) | Later | Architecture review R7 |
| `Profile` | `markdown` (ByteMark `agents/*.md` and `skills/`) | Must | T12, parity with OpenCode |
| `Profile` | subagent runner (for `docs-refuter`) | Must if the docs workflow is in the replay set; otherwise Later | T11 |
| `Guard` | `budget` (turns, time, tokens) | Must | R3 |
| `Guard` | `spin-loop` | Later | grounded-harness idea |
| `FindingFilter` | `schema` (one repair turn) | Must | O2 |
| `FindingFilter` | `in-diff` | Must | O1 |
| `FindingFilter` | `refuter` | Later | swival idea |
| `Sink` | `json-file` (ByteMark's result block format) | Must | ByteMark's `post_review.py` keeps posting in v1 |
| `Sink` | `github-review` | Later | Only if option 3 below is chosen, or after v1 |
| `Observer` | `usage-log` (tokens, cost, errors) | Must | O4, O5 |
| `Observer` | `trace` | Later (backlog) | O6 to O10 |

Plugin forms in v1: built-in and declarative. Process plugins (MCP) and WASM are later.

Estimate for the v1 plugins: providers 2,944 to 5,600 lines; read-only tools 2,000 to 4,000 lines (report §9.1). With the kernel: about 7,214 to 13,700 production lines, before tests.

### 1.3 Exit criterion for v1

- ByteMark gains an input that picks the engine: OpenCode (default) or the new harness.
- The replay set runs on both engines with the same models and profiles.
- v1 is done when the harness's known-bug recall is at least ByteMark-on-OpenCode's, with false findings no higher. Fail either, and ByteMark stays on OpenCode (P4).

## 2. Repository layout

### 2.1 What each option means

1. **Harness inside the ByteMark repo.** A Cargo workspace under `harness/` beside the Python `bytemark/` package. One repo, one release stream, one `action.yml` at the root.
2. **Monorepo with the bot and the harness as two products.** One repo with two peers: the ByteMark Action (Python and `action.yml`) and the harness (Rust workspace), each with its own version, tags and changelog.
3. **One project.** The harness absorbs ByteMark: routing, scans and posting become Rust plugins, the Python wrapper goes away, and ByteMark is the harness plus its config and profiles.

### 2.2 Facts that constrain the choice

- GitHub Marketplace lists only an `action.yml` at the repo root. Actions in subfolders work with `uses: owner/repo/path@ref` but are not listed (`notes/facts.md` C9, C10). ByteMark's `action.yml` is at the root today. Whether ByteMark is listed on Marketplace is not confirmed.
- Git tags are repo-wide. Two release streams need prefixed tags, as `release-plz` does by default for workspaces (`{{ package }}-v{{ version }}`) and as `github/codeql-action` does (`notes/facts.md` C11).
- Users reference the action as `Bytefloww1013/ByteMark@<ref>`. home-repo pins it. Moving `action.yml` breaks those references.
- Report §9.1: porting ByteMark's routing, posting and scans to Rust adds 3,000 to 4,500 production lines.

### 2.3 Comparison

| | Option 1: inside ByteMark | Option 2: two products in one repo | Option 3: one project |
|---|---|---|---|
| Fits "run beside OpenCode" (P4) | Yes | Yes | No: replaces the runtime |
| Harness as its own product (P3) | Weak: versioned with ByteMark | Yes | No: the harness is ByteMark |
| Release streams | One | Two, with prefixed tags | One |
| `action.yml` | Root, unchanged | Root, unchanged, if the bot stays at the root | Root, but every input may change |
| Extra code | None | None | +3,000 to 4,500 lines (wrapper port) |
| CI | Python and Rust jobs in one workflow set | Path-filtered jobs per product | Rust only |
| Door | Two-way: the harness folder can be split out later with its history | Two-way if the bot stays at the root; One-way if the bot moves to a subfolder | One-way: deletes the Python runtime and changes the action's contract |

### 2.4 Recommendation

Option 2, with the ByteMark Action left at the repo root and the harness in `harness/` with its own `harness-v0.x` tags. It keeps every current `uses:` reference working, gives the harness its own version for P3, and stays a Two-way door: if the harness outgrows ByteMark, `git subtree split` or `git filter-repo` moves `harness/` to its own repo. Option 1 is the same layout with one version number, which ties harness releases to Action releases for no gain. Option 3 is the end state only if the harness wins on the replay set, and it can be reached from option 2 later.
