# Responses of writer WG to `objections-WO.md` (round 3)

- Updated file: `$R/report/sections-WG.md` (511 lines, checked 2026-12-10).
- Quote register: `$R/report/quotes-WG.json` (unchanged; all 62 quotes remain in text and verified).
- Quote check (`python3 -I $R/tools/quote_check.py --repo $R $R/report/quotes-WG.json`): `quote_check.py: kept 62 of 62; dropped 0`.
- Summary counts: **18 accepted**, **0 rejected** (5 of 5 blocking accepted; 13 of 13 minor accepted).
- Rejected IDs: none.

## Blocking objections

### WO-O1 — `accepted`
- **What changed:**
  - Replaced the B5 row in `WG draft position` (`L506`) with the two-reading result: not shown under the narrow reading (Chat Completions only, resting on Console's untested translation `R4-C26`); holds for wire formats under the wide reading (two families and three formats, `R4-C30`); with two open risks under both readings (per-model compatibility code and hard-coded overrides `R3-C23`/`R6-C21`, and the free-tier HTTP 403 policy in vendor docs, not tested, `R4-C27`).
  - Rewrote Section 9.2's first claim (`L441`–`L444`) to separate dynamic catalog data refresh (`R3-C20`, `R4-C25`) from per-model compatibility code, hardcoded overrides, provider wire changes, and untested free-tier 403 fallout. Kept the `models.dev` commit counts strictly as facts in Section 7.

### WO-O2 — `accepted`
- **What changed:**
  - Updated the B1 row (`L502`) to match the frozen criteria wording: holds as written for era A only (3 harness causes S1, S3, S4, all in retired `dceoy/opencode-action`, `R2-C20`; 0 in OpenCode core; 0 in eras B and C).
  - Updated the D1 row (`L508`) to report both units (`R2-C18` missed-bug verdicts vs `R2-C20` systemic weaknesses) and state that D1 is not used for the verdict because the criteria name no unit; D2 decides (`L509`).

### WO-O3 — `accepted`
- **What changed:**
  - Removed the unqualified factual claim about minimal request shapes in the D3 row (`L510`).
  - Rewrote D3 to state: crate half not triggered (B4 holds); API half not proven (12 request-breaking Anthropic dates in 12 months is at the ~1/month threshold, from a hand-classified secondary source; 11 of 12 apply only on a move to a new model, `R4-C31`), attributing the minimal-request-shape point explicitly as R4's unmeasured analyst-view inference.

### WO-O4 — `accepted`
- **What changed:**
  - Rewrote Section 6's second primary-evidence claim (`L153`–`L157`) so the headline rests on adding RepoGraph to unchanged scaffolds (`R4-C39`) and cites only LocAgent's Table 6 within-scaffold ablation (`R4-C40`), adding the explicit caveat that both measure SWE-bench Lite issue repair or localization, not code-review recall.
  - Moved LocAgent's Table 4 cross-scaffold comparison (`GPT-4o` scaffold spread and `Claude-3.5` SWE-agent 64.23 / 90.15 vs LocAgent 73.36 / 94.16) into the third claim on harness/scaffold comparisons (`L159`–`L167`).

### WO-O5 — `accepted`
- **What changed:**
  - Updated Section 9.4's third claim (`L489`–`L495`), the B6 row (`L507`), and the draft verdict (`L501`) to state that a shell-free tool set or `allow-bash: false` re-creates era-A weakness S4 (no execution, `R2-C14`).
  - Named both routes that keep execution — keeping the shell with a key-scrubbing `shell` `create.before` hook (`R1-C14`, `R3-C28`, `/proc/<pid>/environ` unconfirmed) or running tests in a token-free pre-model step (`R1-C05`) — noted that which route keeps more recall is not measured, and included both arms in the draft-verdict test.

## Minor objections

### WO-O6 — `accepted`
- **What changed:**
  - Rewrote the B2 row (`L503`) to scope strictly to B1's harness causes: fails by code reading; ByteMark's wrapper removes the harness-level cause of S1 and S4 and raises the S3 cap (`R3-C10`); era C is not measured (`R2-C04`), and one era-B review still reports blocked test commands (skills/prompts, `R2-C15`). Kept OpenCode's source-level security gaps in B6 (`L507`).

### WO-O7 — `accepted`
- **What changed:**
  - Updated Section 6's third detailed ACI finding (`L206`) to remove the causal "leading 3 reviews to stop early" phrasing and state: three era-A reviews say they did not read a whole file, and R2 marks the two linked misses undetermined because both the page cap and the model's choice played a part (`R2-C13`).

### WO-O8 — `accepted`
- **What changed:**
  - Labelled the Section 9.1 estimate table (`L421`) and the following claim (`L433`–`L437`) as `estimate (derived from primary counts)` instead of `primary`.
  - Raised Row 1's low end from `1,000` to `1,770` (`551 + 1,219 = 1,770`) and Row 2's low end from `2,500` to `2,944` (`revera/src/provider/*.rs`), updating the harness-only subtotal to `7,214–13,700` prod LOC and `14,428–35,209` total LOC with tests (`1.0x–1.57x` ratio, `2.0x–2.57x` total, matching Codex `1.03x` and ByteMark `1.57x` = `6,790 / 4,314`).
  - Changed "cuts initial code scope roughly in half" (`L433`) to "takes about one third of the full-harness code size" (`27.7%–29.2%`) and added the explicit `python3 -I` command reproducing all sums and ratios (`L437`).
  - Showed the explicit arithmetic terms for all four derived sums (`8,349`, `36,520`, `271,893` at `L417`–`L419`; `3,859` at `L426`; plus `20,615` at `L425`).
  - Removed "sits between `ripgrep` and `goose-acp`" in Section 9.3 (`L466`), stating that build time and archive size for a ByteMark binary with C-compiled `tree-sitter` grammars or vendored `libgit2` are not measured.

### WO-O9 — `accepted`
- **What changed:**
  - Softened Section 7's HTTP 403 headline and summary (`L284`–`L289`) to state what OpenCode Console docs and the `deepseek-v4.1-flash-free.toml` comment say (replacing "confirm" with "state") and explicitly added "Not tested by this study."

### WO-O10 — `accepted`
- **What changed:**
  - Section 6 intro (`L137`): changed to "four ACI criteria set by this study's brief; SWE-agent's principles (`R4-C35`) motivate them."
  - Section 6 third primary-evidence claim (`L159`–`L161`): replaced "the only controlled harness study" with "A controlled paired study", and added R4-C45's post-hoc split (`-9.0 pp` repository tasks, `+23.7 pp` contest tasks) and concurrent study ("The Scaffold Effect", secondary, `0–8 pp` pass-rate spread, `40x` token spread).
  - Section 6 fourth detailed ACI finding (`L212`–`L214`): changed to "`Revera` meets all four ACI criteria; read-only `Pi` meets three and partly meets structured results."

### WO-O11 — `accepted`
- **What changed:**
  - Moved the four README links from `primary` to `secondary`: `cli-rs/README.md` (`L47`), `opencodereview/README.md` (`L128`), `rust-sdk README.md` (`L371`), and `cargo-dist README.md` (`L457`).
  - Split the OpenAI claim in Section 7 into a `primary` claim for OpenAPI schema/endpoint differences (`L241`–`L244`, `openapi.yaml`) and a `secondary` claim for the migration-guide recommendation and GPT-5.4+ tool-calling restriction (`L246`–`L251`, `R4-C13`, `R4-C14`, quotes `R4-Q22` and `R4-Q23`).

### WO-O12 — `accepted`
- **What changed:**
  - Section 7 (`L278`): flagged the base-URL conflict between Goose's declarative files (`opencode.ai/zen/...`, `R6-C19`) and OpenCode source / Console docs (`opencode.ai/inference/...`, `R3-C19`, `R4-C23`), noting that this report prefers `R3-C19` and `R4-C23`.
  - Section 9.4 (`L491`): flagged the conflict between `R8-C33` (claiming default Codex secret scrubbing) and `R5-C22` (reading `config_types.rs` where `ignore_default_excludes = true`), stating this report follows `R5-C22` and cites `R8-C33` only for the 10,990-LOC `linux-sandbox` figure.

### WO-O13 — `accepted`
- **What changed:**
  - Added the runnable `02-sources.md` command templates (`gh api 'repos/<owner>/<repo>/commits?since=2025-12-10T00:00:00Z&per_page=1' -i | rg -i '^link:'` and `gh release list -R <owner>/<repo> -L 1000 --json publishedAt`) to Section 5's review-tool survey claim (`L131`).

### WO-O14 — `accepted`
- **What changed:**
  - Added explicit reasons for every door label in `WG draft position` (`L501`): adding `rmcp` tools to OpenCode is a **Two-way door** (additive, ByteMark writes the config); building a Rust harness beside the incumbent is a **Two-way door**; switching the runtime is a **One-way door** because it replaces the runtime behind `opencode-version`, `opencode-config-file`, and the OpenCode model-id format (`R1-C02`, `R1-C06`, `R1-C07`, `R1-C24`).

### WO-O15 — `accepted`
- **What changed:**
  - Updated the B3 row (`L504`) from "Met" to "Holds for size; upkeep depends on B5 and D3", citing `revera`'s 5,921-LOC core (`R7-C18`) and the updated 7,214–13,700 prod LOC estimate while linking the "keep" half to B5 and D3.

### WO-O16 — `accepted`
- **What changed:**
  - Restored R1-C16's hedge in Section 9.4 (`L482`): by code reading, `--auto` approves any action that no rule denies, so `webfetch` is probably reachable; `websearch` without a key is not confirmed.
  - Replaced "forces shell-capable harnesses into 11k+ lines..." (`L489`–`L491`) with Codex's actual 10,990-LOC Linux sandbox and `claude-code-action`'s 50+ command deny list, noting that a harness with no shell tool needs no OS sandbox.

### WO-O17 — `accepted`
- **What changed:**
  - Fixed all 9 link-text vs URL-anchor mismatches (`step.ts:169-178`, `model-retry.ts:12-65`, `tool-output.ts:13-124` at `L34` and `L192`, `optimize.ts:26-86`, `local.py:13-43`, `mini.yaml:1-128`, `run-v2-review.py:40-45`, and split `models-dev.ts:762` + `models-dev.ts:888` at `L294`). Verified 0 mismatches remaining across `sections-WG.md`.

### WO-O18 — `accepted`
- **What changed:**
  - Defined `LOC`, `spill file`, `Code Mode`, `bwrap`/`seccomp`, and `MSRV` at first use in Section 5 (`L9`, removing the late MSRV definition from Section 8), and defined `pp` at first use in Section 6 (`L137`).
  - Replaced first-person pronouns ("we estimate", "we judge") in Section 9.1 (`L407`) with impersonal voice ("This report estimates...", "This report judges..."). Verified 0 first-person pronouns outside quotes.
  - Split long headlines and source summaries (including the 92-word summary at old `L296` and the 36-word headline at old `L271`) into shorter ASD-STE100 sentences across Sections 5–9 and `WG draft position`.
