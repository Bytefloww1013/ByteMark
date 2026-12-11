# Potential requirements for a ByteMark review harness

This file lists the requirements found in this conversation for a Rust harness built only for code review. Each requirement has an ID, a source and a label:

- **Stated**: the user asked for it in words.
- **Derived**: it follows from a finding in the study, or from what ByteMark gets from OpenCode today.

Date: 2026-12-10. Study root: `~/dev/research/bytemark-rust-harness/`.

## Sources

| Key | Source |
|---|---|
| M1 | The original request: "Rust Code-Review Harness: Viability Study for ByteMark" |
| M2 | Message 2: answers to the four recommended steps |
| M3 | Message 3: "send a couple sub agents to look at all of these harnesses" |
| M4 | Message 4: this design request (architecture policy, deliverables, reviews, discussion) |
| M5 | Message 5: optional skill and tool tracing |
| M6 | Message 6: a CodeGraph-like tool; tracing and the code graph are not in the first version |
| WO-x, Rx-Cy | Claim IDs in `report/report.md` and `notes/Rx.md` |
| A, B | `harness-lens/A.md` and `harness-lens/B.md` |

## 1. Purpose and scope

| ID | Requirement | Source | Label |
|---|---|---|---|
| P1 | The harness does one job: ruthless code review of a pull request. It does not edit code or act as a general coding agent. | M1 | Stated |
| P2 | The harness is written in Rust. | M1 | Stated |
| P3 | The harness is a project of its own that can grow beyond ByteMark. Inferred from "Who knows what it could become?" | M3 | Derived |
| P4 | The study's verdict stays: do not replace ByteMark's runtime now. The harness runs beside OpenCode and replaces it only after it proves better on a measured test (R1 below). | report §11.1, A/B synthesis | Derived |

## 2. Plugin architecture and configuration

| ID | Requirement | Source | Label |
|---|---|---|---|
| A1 | Every feature is an independent plugin. | M4 policy 1 | Stated |
| A2 | Adding or removing a feature needs only loading or removing its plugin. No other code changes. | M4 policy 2 | Stated |
| A3 | The plugin architecture holds also when the harness starts from an existing harness. Code taken from a base is cut into plugins. | M4 policy 3 | Stated |
| A4 | ByteMark users configure the harness with a declarative file (YAML or an equal format). | M4 policy 4 | Stated |
| A5 | The config can enable a plugin, disable a plugin, and load a custom plugin that belongs to one repository. | M4 policy 5 | Stated |
| A6 | A repository owner can change the review's behavior from their own repo. This override is intentional. | M2 item 1 | Stated |
| A7 | Repo-level config and repo plugins load from a trusted git ref (the base branch), not from the PR head. A PR cannot change the rules that review it. This changes ByteMark's current behavior: `route.py` reads `.github/bytemark.json` from the checked-out PR. | WO-3.14, M2 answer 1, revera event mode, `route.py` L445-450 | Derived |
| A8 | The config has a schema. The harness rejects an unknown key or a bad value with an error that names the key. | ByteMark `bytemark.json` precedent, Boundary Discipline | Derived |

## 3. Providers and models

| ID | Requirement | Source | Label |
|---|---|---|---|
| PR1 | The harness accepts API keys for any OpenAI-compatible provider and any Anthropic-compatible provider. | M1 | Stated |
| PR2 | The harness supports the OpenCode provider: models named `opencode/...` and `opencode-go/...`, with the key in `OPENCODE_API_KEY`. | M1 | Stated |
| PR3 | The harness picks the wire format per model, not per provider. The OpenCode catalog at `e9b6e19` lists 70 `chat-completions`, 26 `messages`, 38 `responses`, 3 `generate-content`, 9 `interactions` and 1 `mistral-chat` models. | B §2.1, R3 | Derived |
| PR4 | At least three wire formats: Anthropic Messages, OpenAI Chat Completions and OpenAI Responses. Responses is needed because the default fallback model is Responses-only. | R3, R4, report §7.1 | Derived |
| PR5 | Model catalog data (endpoints, wire format per model, limits) is data, refreshed at run time, so a catalog change needs no code change. | report §9.2, OpenCode models.dev | Derived |
| PR6 | Signed or sealed reasoning is sent back to the provider unchanged. | revera `provider_state`, nachalnik | Derived |
| PR7 | A fallback chain moves to the next model on a provider error, a stream error or a bad result. ByteMark does this today in its wrapper. | WO-3.7, WO-3.9 | Derived |
| PR8 | A per-model reasoning effort setting, as ByteMark's `#variant` suffix gives today. | WO-3.6 | Derived |
| PR9 | Before the OpenCode base URLs are fixed, test them against the live API. `opencode.ai/zen/...` and `opencode.ai/inference/...` conflict between sources. | B §2.1 | Derived |

## 4. Tools

| ID | Requirement | Source | Label |
|---|---|---|---|
| T1 | Native git support, in the binary. | M1 | Stated |
| T2 | Native GitHub support, in the binary. | M1 | Stated |
| T3 | Bundled exploration tools, including ripgrep and jq. | M1 | Stated |
| T4 | More tools are proposed for discussion. The final list is not fixed. | M1 | Stated |
| T5 | Every tool result is bounded. When a tool cuts output, it says how much it cut and what to do next. | ACI criteria, WO-3.8, kamchatka, SWE-agent | Derived |
| T6 | Search before read: search tools return enough to choose what to read, at a low token cost. | ACI criteria, open-max | Derived |
| T7 | Tool errors are passed to the model with their reason. Weakness S1 came from a tool that hid its error. | WO-4.9 | Derived |
| T8 | A tool can read a whole large file in pages. Weakness S3 came from a 4,096-character page cap. | WO-4.10 | Derived |
| T9 | File reads come from the git tree of the reviewed commit. | revera | Derived |
| T10 | jq runs with limits on time, memory and recursion. `jaq` has none of its own. | report §8.2 | Derived |
| T11 | A subagent or second pass, as ByteMark's `docs-refuter` needs today. | WO-3.6, R1-C28 | Derived |
| T12 | Skills and agent prompts load from files, as ByteMark's `agents/` and `skills/` do with OpenCode today. | WO-3.6, WO-3.18 | Derived |
| T13 | A code graph tool, like CodeGraph: an index of symbols, references and call paths over the repo and the diff, so the agent finds code faster than with search alone. Not in v1. | M6 | Stated |

## 5. Security

| ID | Requirement | Source | Label |
|---|---|---|---|
| S1 | The review cannot write to the repo, push, or post to GitHub through a model tool. Only the harness posts the final review. | M1 "single purpose", B6 | Derived |
| S2 | Model and GitHub tokens never reach a tool's environment or the model. Any child process gets an environment built from an allowlist. | WO-3.12, fly-swe, exo | Derived |
| S3 | No network access from tools, other than the harness's own calls to the provider and to GitHub. | WO-3.13, swival | Derived |
| S4 | git calls on PR content cannot run repository code: no hooks, no fsmonitor, no external diff or textconv, no filter or merge drivers. | io-harness | Derived |
| S5 | The safety guarantees in S1 to S4 hold whatever plugins the config enables. See conflict C1. | M4 policy plus B6 | Derived |
| S6 | The harness takes a position on running tests. A review with no execution re-creates weakness S4 (no execution). A shell re-opens the token and write risks. | WO-4.11, report §9.4 | Derived |
| S7 | Untrusted authors and fork PRs keep the skip rules that ByteMark's `route.py` applies today. | WO-3.2 | Derived |

## 6. Output and observability

| ID | Requirement | Source | Label |
|---|---|---|---|
| O1 | Findings are typed: file, line range, severity, confidence, title and body. The harness checks each finding against the diff before it accepts the answer. | Codex, agent8088, ByteMark result block | Derived |
| O2 | The run ends only through a structured final result. One repair turn is allowed if the result fails its schema. | revera, grounded-harness | Derived |
| O3 | The model's working text never reaches the posted review. | WO-4.13 (E2E-B review) | Derived |
| O4 | The harness logs tokens and cost for each run. No ByteMark log has them today. | WO-4.5, M2 answer 2 | Derived |
| O5 | The harness keeps its own error output and prints it on failure or fallback. ByteMark hid OpenCode's stderr. | WO-4.5, WO-4.8 | Derived |
| O6 | Optional tracing of skills and tools, turned on and off in config. When on, the trace shows which skills loaded and which tools ran, with their arguments, results and timing. Not in v1 (M6), but v1 must leave the hook points it needs. | M5, M6 | Stated |
| O7 | The trace lets a user check that a skill or function they asked for ran the way they asked. | M5 | Stated |
| O8 | The trace supports performance tests and comparisons with other harnesses and other review methods. | M5 | Stated |
| O9 | The trace uses a stable, documented format, so the same scorer reads traces from this harness and from OpenCode's `--format json` event stream. | M5, M2 answer 2 | Derived |
| O10 | Tracing does not change review behavior, and it redacts secrets. With tracing off, the cost is close to zero. | M5, S2 | Derived |

## 7. Release and operation

| ID | Requirement | Source | Label |
|---|---|---|---|
| R1 | The harness is scored on the replay set: 14 PRs with 33 known bugs (`snapshots/R2/known-bugs.json`), about 3 runs per PR, side by side with ByteMark on OpenCode. It replaces OpenCode only if it finds more known bugs. | M2 answer 3, report §11.3 | Derived |
| R2 | The harness ships as a GitHub Action that downloads a prebuilt static binary, with signed build provenance. | report §9.3 | Derived |
| R3 | The run has a time limit and kills its children on timeout. ByteMark does this today. | WO-3.7 | Derived |
| R4 | The harness runs on Linux runners. Other runner OSes are not required (not stated). | report §9.3 | Derived |
| R5 | One maintainer can build and keep it. The full-harness estimate is 7,214 to 13,700 production lines. | B3, report §9.1 | Derived |

## 8. Method requirements for this design work

| ID | Requirement | Source | Label |
|---|---|---|---|
| W1 | External claims carry permalinks at pinned SHAs, a check date, a primary or secondary label, and the command for every number. | M1 | Stated |
| W2 | No prototype and no benchmark in the study task. | M1 | Stated |
| W3 | Directions are labelled One-way door or Two-way door. | M1 | Stated |

## 9. Backlog: after v1, research first

The user asked for these after v1 and asked for research when time allows.

- [ ] **Tracing plugin (O6 to O10).** Research: what OpenCode's `--format json` events already hold (`step_finish` tokens, tool events), so one scorer reads both harnesses; trace formats in other harnesses (tardigrade's replayable journal, mirror's `ToolOutput` metadata, nachalnik's request preview, OpenTelemetry GenAI conventions); how to prove a skill was applied, not only loaded.
- [ ] **Code graph tool (T13).** Research: CodeGraph's design (SQLite graph of symbols, edges and files; one call returns source plus call paths); Rust options from the study (`tree-sitter-tags`, `scip`, `ast-grep-core`, `omp-ast`, aider's PageRank repo map); index build time on a CI runner; whether to index the base once and patch it with the diff; cache across runs with `actions/cache`.

## 10. Conflicts

- **C1. Every feature a plugin (A1, A2) against safety guarantees (S1 to S5).** If read-only enforcement, secret isolation, git hardening and output bounds are plugins, a config that removes one also removes a guarantee. Proposed resolution: these four are kernel rules, not features, and no config can turn them off. The user decides.
- **C2. Repo plugins (A5, A6) against untrusted PRs (A7, S5).** A plugin read from the PR head is code from the PR author, running next to the model keys. Proposed resolution: load repo config and plugins from the base branch only, and limit repo plugins to declarative kinds (prompts, rules, checks) or to sandboxed code with declared capabilities.
- **C3. Compile-time proof against run-time loading (S1, A2).** A Rust build can prove at compile time that no built-in tool writes or runs code. A plugin loaded at run time escapes that proof. The kernel must check each plugin's declared capabilities at load time and refuse any write or exec effect.
- **C4. No execution against recall (S6).** A harness with no shell meets B6 by design but re-creates weakness S4. Running tests in a separate step before the model, with no tokens in its environment, keeps both. Which route keeps more recall is not measured.
- **C5. Tracing detail against secrets and size (O6, O10).** Full tool arguments and results make the best trace and the largest leak risk. Proposed resolution: trace levels (summary, full), redaction in the trace writer, and output bounds on the trace itself.
- **C6. Build now (P3) against the study verdict (P4).** The study said "do not build now" for replacing ByteMark's runtime. A separate project that runs beside OpenCode is a Two-way door and does not conflict, as long as ByteMark switches only on R1.
