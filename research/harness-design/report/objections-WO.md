# Objections of writer WO to `sections-WG.md` (round 2)

Reviewed file: `$R/report/sections-WG.md` (502 lines, read 2026-12-10). `$R` = `~/dev/research/bytemark-rust-harness`. Line numbers (`L<n>`) point into that file. Commands run from `$R` unless they say otherwise.

Checks run first:
- `python3 -I tools/quote_check.py --repo $R report/quotes-WG.json` gives `kept 62 of 62; dropped 0`. Every quote id used in the text is in the register.
- Counts, licenses and versions in the section 5 table and the section 8 crate table match the notes (R3-C36 to R3-C41, R5-C24, R5-C26, R6 commit counts, R7-C08, R7-C18, R8-C01 to R8-C15). I found no wrong number there.

Both drafts reach the same verdict: **Do not build** now, through D2, with **Not yet** (N1 for eras B and C, N2) as the fallback label. The objections below are about criterion cells, evidence labels, attribution and wording. They do not change the verdict.

## Blocking

### WO-O1 B5 result rests on catalog data churn, not harness code changes
- **Section:** WG draft position (B5 row); 9.2 first claim.
- **Text:** L499 "**B5 (Fails):** ... `models.dev` changes ~36x/month on `opencode`, and OpenCode Console returns HTTP 403 ..."; L434 "A custom Rust harness transfers high-frequency model-catalog churn ...".
- **Problem:** B5 asks whether "model-catalog changes do not need harness code changes". A models.dev commit is a change to catalog data. The incumbent reads protocol choice and the `reasoning_content` quirk from that data, so a commit count does not measure harness code changes. R4-C30 states the B5 result under two readings, and neither reading is "Fails". The 403 is a separate access limit. It is stated by vendor docs, it was not tested, and it is confirmed for one model only. (R4's analyst view, `notes/R4.md` L494, uses the 36-a-month figure the same way WG does. That section is opinion, so it does not support the cell either.)
- **Evidence:**
  - R4-C25: "Protocol choice and the `reasoning_content` quirk are data-driven in the incumbent, not hard-coded per model."
  - R3-C20: OpenCode refreshes the catalog from `models.opencode.ai` every 5 minutes.
  - R4-C30: under the wide reading, "Two wire families ... cover all six defaults natively" (three formats). Under the narrow reading, coverage rests only on Console's untested translation (R4-C26).
  - R4-C27: the 403 applies to `opencode/deepseek-v4.1-flash-free`. It is not confirmed for `muse-ember-1.1-free`, and how the gate tells clients apart is not confirmed.
  - The evidence that does bear on harness code: R3-C23 (1,932 chat-completions catalog entries carry `compatibility` quirks, which a harness must implement), R6-C21 (Goose keeps hard-coded `inferred_thinking_mode` overrides, primary), R4-C31 (12 Anthropic request-breaking dates, secondary, hand-classified) and R4-C34 (432 protocol commits, not classified).
- **Change:** Replace the B5 cell with: "Not shown under the narrow reading (Chat Completions only), because it rests on Console's untested translation (R4-C26). Met for wire formats under the wide reading: two families and three formats (R4-C30). Under both readings, two risks stay open: per-model quirks need code that reads them, and some need hard-coded overrides (R3-C23, R6-C21); and the free-tier fallback may be unreachable from another harness (R4-C27, vendor docs, not tested)." In 9.2, change "model-catalog churn" to "catalog data refresh plus per-model compatibility code". Keep the models.dev counts as facts in section 7, but do not cite them as a code-change rate.
- **Severity:** blocking.

### WO-O2 B1 and D1 are re-scoped to "OpenCode core", which the frozen criteria do not do
- **Section:** WG draft position (B1 and D1 rows).
- **Text:** L495 "**B1 (Not met for OpenCode core):**"; L501 "**D1 (Triggered for OpenCode core)**".
- **Problem:** `00-criteria.md` is frozen. B1 asks for "At least two distinct ByteMark review weaknesses ... attributed to harness causes", and it has no OpenCode-core scope. Era A counts as Input 2 evidence ("All three eras run the OpenCode harness"). As written, B1 holds for era A. Where a cause sits (wrapper or OpenCode core) is the question for B2 and D2. D1's result depends on the unit, and WG's added scope hides that.
- **Evidence:**
  - R2-C20: "the harness count is 3 under the criteria wording and 0 in OpenCode core."
  - R2-C18: 27 of 32 missed-bug verdicts are model and 5 are undetermined. R2-C20: 7 of 10 attributed systemic weaknesses are skills/prompts and 3 are harness. So D1 is "nearly all" by one unit and 70% by the other.
  - Command: `python3 -I scripts/weaknesses.py` (run in `snapshots/R2/`).
- **Change:**
  - B1: "Holds as written, for era A only: 3 harness causes (S1, S3, S4), all in the retired `dceoy/opencode-action` wrapper. 0 in OpenCode core. 0 in eras B and C."
  - D1: "Depends on the unit (missed-bug verdicts or systemic weaknesses). The criteria name no unit, so D1 is not used for the verdict. D2 decides." This matches WO-4.19, WO-11.8 and the WO table.
- **Severity:** blocking.

### WO-O3 The D3 cell states an R4 inference as a fact
- **Section:** WG draft position (D3 row).
- **Text:** L501 "minimal request shapes keep wire breaks below D3's threshold."
- **Problem:** No claim id supports this sentence. Its only source is R4's analyst view, which marks it as an unmeasured inference. R4-C31 is itself secondary and hand-classified.
- **Evidence:** `sed -n 500p notes/R4.md` prints "... would have needed few of the 12 code changes. This is an inference, not measured." It sits under "## Analyst view (opinion)" (`notes/R4.md` L488).
- **Change:** Remove the sentence, or rewrite it as "R4's analyst view infers (not measured) that a harness with minimal request shapes would have needed few of the 12 changes." The D3 cell then reads: "Crate half not triggered (B4 holds). API half not proven: 12 request-breaking Anthropic dates in 12 months is at the threshold, from a hand-classified secondary source; 11 of 12 apply only on a move to a new model (R4-C31)."
- **Severity:** blocking.

### WO-O4 LocAgent numbers compare two scaffolds, not tools added to one harness
- **Section:** 6, "Primary evidence on ACI and harness effects", second claim.
- **Text:** L153 "**Adding code-structure tools to an existing harness improves localization and solve rates without replacing the harness.**" and L155 "LocAgent's graph tools ... raised Claude-3.5 function Acc@5 from 64.23% to 73.36% ...".
- **Problem:** 64.23 is the SWE-agent scaffold and 73.36 is the LocAgent scaffold. That is a harness comparison. The common rules say to keep "value of the tools" apart from "value of the harness", and this claim backs direction 10.b. Only RepoGraph (R4-C39) adds a tool to unchanged scaffolds. Both papers measure issue repair or localization on SWE-bench Lite, not code review, and the claim leaves out that caveat.
- **Evidence:**
  - R4-C40: "At fixed GPT-4o, function-level Acc@5 differs by scaffold: SWE-agent 45.99, MoatlessTools 57.30, OpenHands 49.64. At fixed Claude-3.5 the gap narrows: SWE-agent function Acc@5 64.23 ...; LocAgent 73.36". Its within-scaffold evidence is the ablation: "removing any tool ... lowers accuracy (Table 6)".
  - R4-C39: RepoGraph is a "plug-in to existing scaffolds, model unchanged".
- **Change:**
  - Base the headline on RepoGraph only.
  - For LocAgent, cite only the Table 6 ablation as a within-harness tool effect, and move 64.23 to 73.36 into the harness comparison.
  - Add: "Both are issue-repair or localization results on SWE-bench Lite, not code-review recall."
  - WO's own 10.b risk bullet lists LocAgent as a tool study. WO will make the same change there.
- **Severity:** blocking.

### WO-O5 Shell-free designs re-create S4, one of R2's three harness causes, and WG does not say so
- **Section:** 9.4 third claim; WG draft position (verdict line and B6 row).
- **Text:** L484 "hardening OpenCode (... `allow-bash: false` + read-only `rmcp` server ...) likely closes most of the gap cheaply"; L494 "a hardened OpenCode + Rust `rmcp` tools test"; L500 "A shell-free Rust harness beats ByteMark's default ...".
- **Problem:** S4 ("no execution") is one of the three harness causes in R2. A shell-free harness and `allow-bash: false` both bring it back: the model cannot run tests. The B6 cell is right on security. But the hardening proposal and the test that the draft verdict names do not count this recall cost, so the attribution and the direction are incomplete. WO's own 10.c (tool set) has the same gap, and WO will add the same sentence there.
- **Evidence:**
  - R2-C14: the era-A permission map denied `bash`. Six era-A reviews say they did not run the tests, and R2 marks 2 misses (K11) **undetermined** because "only a runtime check would have shown that bug".
  - R2-C20 lists S4 among the 3 harness causes.
  - Options that keep execution: R1-C14 and R3-C28 (a `shell` `create.before` hook strips keys; `/proc/<pid>/environ` not confirmed), or a token-free pre-model test step like the scans (R1-C05).
- **Change:** Add to 9.4 and to the B6 note: "A shell-free tool set re-creates S4 (R2-C14). Execution can be kept by one of two routes: keep the shell and strip keys in a `create.before` hook (R1-C14, R3-C28), or run tests in a token-free step before the model (R1-C05). Which route keeps more recall is not measured." Name both arms in the draft-verdict test.
- **Severity:** blocking.

## Minor

### WO-O6 The B2 cell mixes in security gaps and overstates "replaced"
- **Section:** WG draft position (B2 row).
- **Text:** L496 "Era-A weaknesses were replaced in era B, and OpenCode's source-level security/tool gaps have cheaper config, plugin, wrapper, or `rmcp` MCP fixes."
- **Problem:**
  - B2 concerns only "those harness causes" from B1 (S1, S3, S4). The security gaps are not R2 review weaknesses.
  - "Replaced" is shown only by code reading, and era C has no runs. S3's cap is raised, not removed: OpenCode still pages at 2,000 lines or 50 KiB.
  - An era-B review still says test commands were blocked. R2 gives that skills/prompts causes.
- **Evidence:** R2-C04 (era C has 0 runs); R3-C10 (read pages); R2-C15 with R2-Q18 ("The `gh`, `curl`, and test commands were blocked.").
- **Change:** "Fails, by code reading. ByteMark's wrapper removes the harness-level cause of S1 and S4 and raises the S3 cap. Era C is not measured, and one era-B review still reports blocked test commands (skills/prompts, R2-C15)." Move the security gaps to B6.
- **Severity:** minor.

### WO-O7 Section 6 gives the page cap as the cause of early stops that R2 marks undetermined
- **Section:** 6, detailed ACI findings, third claim.
- **Text:** L206 "capped responses at 4,096 characters with no local checkout (leading 3 reviews to stop early on large files)".
- **Problem:** R2 says only that 3 reviews said they did not read a whole file. R2 marks the linked misses **undetermined**, because "stopping after 5 pages was the model's choice".
- **Evidence:** R2-C13; R2 Open questions "K01 and K02 (partial read)".
- **Change:** "3 era-A reviews say they did not read a whole file. R2 marks the two linked misses undetermined: the page cap and the model's choice both played a part."
- **Severity:** minor.

### WO-O8 The cost estimates are WG's own derivation, but they carry a primary label, and some numbers do not fit their anchors
- **Section:** 9.1 (estimate table and the claim at L426); 9.3 second claim.
- **Text:** L426 "cuts initial code scope roughly in half"; L427 "Evidence: `primary` — Derived directly ..."; L402 "1.0x–1.5x test-to-code multiplier observed in `Codex` (1.03x) and `ByteMark` (1.57x)"; L459 "a ByteMark binary ... (unmeasured) sits between `ripgrep` and `goose-acp`".
- **Problem:**
  - A derivation is not primary evidence.
  - WG's own table gives the tool server about a third of the harness, not half.
  - Two low ends of the table sit below their own anchors.
  - The stated multiplier stops below the observed 1.57x.
  - Four derived sums appear with no arithmetic.
  - L459 says "unmeasured" and then states a result.
- **Evidence:** `python3 -I -c "print(round(2000/6000,3), round(4000/13700,3)); print(551+1219, 2944); print(163314+36030+72549, 15905+13207+4515+2893, 2549+1672+4128, 1163+1263+(7354-5921)); print(round(6790/4314,3))"` prints:
  - `0.333 0.292` (tool server as a share of the harness).
  - `1770 2944`: the row 1 anchors sum to 1,770, above its low end of 1,000. Revera's provider layer is 2,944, above the row 2 low end of 2,500.
  - `271893 36520 8349 3859`: the sums reconcile with the R5 line-count table, R6-C20, R7-C09 and R7-C18.
  - `1.574` (ByteMark's test-to-code ratio).
- **Change:**
  - Label the 9.1 table and L426 as "estimate (derived from primary counts)".
  - Change "roughly in half" to "about one third of the full-harness size".
  - Raise the row 1 and row 2 low ends to their anchors, or say why they sit below.
  - Use 1.0x–1.57x.
  - Show each sum with its terms.
  - At L459, say "not measured" and remove "sits between".
- **Severity:** minor.

### WO-O9 The 403 headline is stronger than its evidence
- **Section:** 7, last claim under "Dialect quirks".
- **Text:** L279 "OpenCode Console returns HTTP 403 to non-OpenCode harnesses on free-tier chat models, blocking ByteMark's `last-fallback` model in any custom Rust harness."; L281 "Both Console docs and `deepseek-v4.1-flash-free.toml` confirm ...".
- **Problem:** No one tested this. The primary part is a catalog comment that says the model "wasn't probed", so it does not confirm a 403. WG's B5 cell leans on this claim, so the claim must not read as tested fact.
- **Evidence:** R4-C27 (evidence secondary, plus a catalog comment; the gate mechanism is not confirmed); R4-Q55 "the free tier itself only serves OpenCode clients, so it wasn't probed."
- **Change:** "OpenCode Console docs state that free-tier chat models return HTTP 403 to other harnesses. A models.dev comment agrees for `deepseek-v4.1-flash-free`. Not tested by this study." Change "confirm" to "state".
- **Severity:** minor.

### WO-O10 Three accuracy points in section 6
- **Section:** 6 intro, third evidence claim, fourth detailed finding.
- **Text:** L137 "four ACI criteria from SWE-agent"; L159 "the only controlled harness study finds no average solve-rate gain"; L212 "`Revera` and read-only `Pi` show how bounded typed tools meet all four ACI criteria".
- **Problem:**
  - (a) The four criteria come from the study brief (outline item 6). SWE-agent's four principles are different.
  - (b) R4-C45 names a second, concurrent study, and R4-C46 is also a controlled study of one harness change. The claim also leaves out R4-C45's post-hoc split.
  - (c) WG's own table rates Pi "Partial" on criterion (3).
- **Evidence:**
  - R4-C35 (the four SWE-agent principles, word for word).
  - R4-C45: "The Scaffold Effect", 0-8 pp differences and a 40x token spread (secondary through the paper), and "-9.0 pp on repository tasks, +23.7 pp on contest tasks".
  - WG L184, Pi row: "Partial (compact text for model, no line numbers in `read` ...)".
- **Change:**
  - (a) "four ACI criteria set by this study's brief; SWE-agent's principles (R4-C35) motivate them".
  - (b) Replace "the only" with "a controlled paired study", and add the post-hoc split and the concurrent study.
  - (c) Say "Revera meets all four. Read-only Pi meets three and partly meets structured results."
- **Severity:** minor.

### WO-O11 Evidence labels
- **Section:** 5 (OpenCode claim, review-tools claim), 7 (OpenAI claim), 8 (HTTP/MCP claim), 9.3 (first claim).
- **Text:**
  - L47: `cli-rs/README.md` under `primary`.
  - L128: `opencodereview/README.md` under `primary`.
  - L366: `rust-sdk README.md` under `primary`.
  - L450: `cargo-dist README.md` under `primary`.
  - L242: the GPT-5.4 claim labelled `primary` first.
- **Problem:**
  - `01-conventions.md` rule 2 makes a README secondary. WG already labels the Pi and jaq READMEs secondary (L105, L352). The notes carry the same wrong label (R3-C41, R8-C15, R8-C25), so this is inherited. WO's 10.b has the same error for the rust-sdk README, and WO will fix it.
  - The GPT-5.4 tool-calling limit rests on R4-C14 alone, and R4-C14 is secondary (a migration guide). The openapi.yaml links support only the schema differences.
- **Evidence:** `01-conventions.md` L18; R4-C14 "Evidence (secondary): .../migrate-to-responses.md".
- **Change:**
  - Move the four READMEs to `secondary`.
  - Split the L241 claim: put the schema differences under primary (openapi.yaml) and the GPT-5.4 limit under secondary (R4-C14).
  - None of these is load-bearing for the verdict.
- **Severity:** minor.

### WO-O12 Two conflicts between notes are cited without a flag
- **Section:** 7 (Goose counter-example claim); 9.4 (shell claim).
- **Text:** L273 "Goose defines `opencode_go` (52 lines, `opencode.ai/zen/go/v1` ...)"; L487 cites `R8-C33`, while L18 and L69-73 use R5-C22 ("secret filter off by default").
- **Problem:**
  - R6-C19 gives `opencode.ai/zen/...` base URLs and one `openai` engine. R3-C19 and R4-C23 give `opencode.ai/inference/...` with four API paths.
  - R8-C33 says Codex scrubs `*KEY*`, `*SECRET*` and `*TOKEN*` by default. R5-C22 reads the code and says it does not.
  - WG cites both sides of each pair and flags neither conflict.
- **Evidence:** `rg -n 'zen/go/v1' notes/R6.md` (L109); R4-C23 (`opencode.ai/inference/go`); R8-C33 at `notes/R8.md` L265 against R5-C22 at `notes/R5.md` L128.
- **Change:** Flag both conflicts. Prefer R3-C19 and R4-C23 for base URLs, and R5-C22 (code) for Codex. Cite R8-C33 only for the 10,990 LOC sandbox figure. WO §11.4 does the same.
- **Severity:** minor.

### WO-O13 The review-tool survey numbers have no command
- **Section:** 5, "Open-source review tools split into three patterns".
- **Text:** L129, for example "`aptu` (1,222 / 82), `argus` (233 / 100) ... `kodus-ai` (9,459 / 247)"; L131 "(plus `gh api` commit/release counts recorded in R7 on 2026-12-10)".
- **Problem:** That last phrase is not a command. The R7 table says only "verified 2026-12-10 via `gh api`".
- **Evidence:** `rg -n 'Surveyed repositories table' notes/R7.md` (L165) has no command beside it.
- **Change:** Give the template from `02-sources.md` once, with `<owner>/<repo>` in place of each repo:
  - `gh api 'repos/<owner>/<repo>/commits?since=2025-12-10T00:00:00Z&per_page=1' -i | rg -i '^link:'`
  - `gh release list -R <owner>/<repo> -L 1000 --json publishedAt`
  Or drop the counts that the argument does not need.
- **Severity:** minor.

### WO-O14 The door labels have no reasons
- **Section:** WG draft position (verdict line).
- **Text:** L494 "(a **Two-way door**, unlike owning a custom provider stack)".
- **Problem:** The brief asks for each door label with its reason. WG implies that a custom provider stack is a One-way door, but gives no reason. Building beside the incumbent is easy to undo. The switch is the step that is hard to walk back.
- **Evidence:** `snapshots/WO/home-repo/GLOSSARY.md` L27-L33 (the one-way door example is "public API"); R1-C02, R1-C06, R1-C07 and R1-C24 (ByteMark's public inputs and model-id format).
- **Change:** "Two-way door: the tools are additive, and ByteMark writes the config itself. A Rust harness is a Two-way door while it is built beside the incumbent. The switch is a One-way door, because it replaces the runtime behind the public inputs `opencode-version` and `opencode-config-file` and the OpenCode model-id format." This is the WO §10 wording.
- **Severity:** minor.

### WO-O15 B3 "Met" does not fit B5 "Fails"
- **Section:** WG draft position (B3 row).
- **Text:** L497 "**B3 (Met):** ... fits in ~6k–13.7k prod LOC".
- **Problem:** B3 asks for a build that one maintainer can "finish and keep". WG says upkeep is not bounded (B5, 9.2) and still marks B3 met.
- **Evidence:** `00-criteria.md` B3 wording.
- **Change:** "Holds for size: revera's review core is 5,921 lines (R7-C18). The 'keep' half depends on B5 and D3." This matches the WO table.
- **Severity:** minor.

### WO-O16 Hedges from the notes are dropped
- **Section:** 9.4 second and third claims.
- **Text:** L475 "(3) `--auto` auto-approves unconfigured actions (`webfetch`, `websearch`, `question`)"; L482 "the attack surface that forces shell-capable harnesses into 11k+ lines of OS sandboxing or fragile command deny lists".
- **Problem:**
  - R1-C16 says only that webfetch is "probably reachable", and that websearch without a key is "not confirmed".
  - "Forces" is wrong. WG's own table shows OpenCode, Goose, Pi and mini-swe-agent running a shell with no OS sandbox. Only Codex chose to build one.
- **Evidence:** R1-C16; WG L17, L19, L20, L21 (permission column: "no OS sandbox" or "None built in").
- **Change:** "(3) by code reading, `--auto` approves any action that no rule denies, so webfetch is probably reachable. Websearch without a key is not confirmed." For L482: "Codex spends 10,990 LOC on a Linux sandbox to confine its shell. A harness with no shell tool does not need one."
- **Severity:** minor.

### WO-O17 Link text and URL anchors disagree
- **Section:** 5, 6, 7.
- **Text:** for example L28 "[step.ts:169-178](...step.ts#L169)" and "[model-retry.ts:12-65](...#L22)".
- **Problem:** The visible range does not match the anchor in 9 links, so a reader lands on a different span than the text names.
- **Evidence:** A Python script that compares each `[file:a-b](url#La-Lb)` pair in `report/sections-WG.md` lists these mismatches:
  - L28: `step.ts:169-178` points to `#L169`, and `model-retry.ts:12-65` points to `#L22`.
  - L34 and L192: `tool-output.ts:13-124` points to `#L13-L14`.
  - L40: `optimize.ts:26-86` points to `#L26-L51`.
  - L112: `local.py:13-43` points to `#L13-L31`, and `mini.yaml:1-128` points to `#L1-L100`.
  - L205: `run-v2-review.py:40-45` points to `#L40`.
  - L289: `models-dev.ts:762-888` points to `#L762`.
- **Change:** Make each link text match its anchor, or the anchor match its text.
- **Severity:** minor.

### WO-O18 Tone and term definitions
- **Section:** 5-9.
- **Text:** L296 has a source summary of one 92-word sentence. L271 is a 36-word headline with a "but" clause.
- **Problem:**
  - ASD-STE100 asks for short sentences.
  - Several terms appear with no definition, or before their definition: "Code Mode" (L17, never defined), "LOC" (L17), "spill" (L17), "bwrap" (L18), "pp" (L143), and "MSRV" (L96, defined only at L304).
  - L402 uses "we" in WG's own voice ("we estimate").
- **Evidence:** `rg -n -F 'MSRV' report/sections-WG.md | head -1` prints L96. `python3 -I -c "t=open('report/sections-WG.md').read().splitlines(); print(len(t[295].split('Source summary:')[1].split()))"` prints `92`.
- **Change:**
  - Split headlines and summaries into sentences of 25 words or fewer.
  - Define Code Mode, LOC, spill file, bwrap/seccomp and pp at first use, and move the MSRV definition to L96.
  - Use the impersonal form ("This report estimates ...").
- **Severity:** minor.

## Draft verdicts compared

| Criterion | WG | WO | Objection |
|---|---|---|---|
| Verdict | Do not build now; Not yet on revisit | Do not build (D2); Not yet if code reading is not accepted | agree |
| B1 | Not met for OpenCode core | Holds as written, era A only; 0 in core | WO-O2 |
| B2 | Fails | Fails, by code reading | WO-O6 (wording) |
| B3 | Met | Holds for size; "keep" depends on B5 and D3 | WO-O15 |
| B4 | Met | Holds | agree |
| B5 | Fails | Not shown (narrow); met for wire formats (wide); free tier at risk | WO-O1 |
| B6 | Met | Holds in design, by code reading | agree (S4 note: WO-O5) |
| D1 | Triggered for OpenCode core | Depends on unit; not used | WO-O2 |
| D2 | Triggered | Holds, by code reading | agree |
| D3 | Not on crates; borderline on churn | Not proven; at threshold | WO-O3 (unsupported sentence; the cell result agrees) |
| N1 | Holds for eras B and C | Same | agree |
| N2 | Holds | Same | agree |

## Agreed sections

I accept the substance of these sections as they are. WO-O17 (link anchors) and WO-O18 (tone and terms) still apply at the lines they name, some of which fall inside these sections.
- 5: the comparison table (L15-L23), including all counts and licenses.
- 5: "OpenAI Codex CLI (Rust)", all three claims.
- 5: "Goose (Rust, AAIF)", all three claims.
- 5: "Pi and mini-swe-agent", both claims.
- 5: the revera claim at L119-L125.
- 6: the cross-harness ACI comparison table (L175-L187).
- 6: the SWE-agent ablation claim (L141-L151) and the industrial field-study claim (L169-L173).
- 6: the OpenCode ACI finding (L191-L196) and the ByteMark scans finding (L198-L202).
- 7: the ByteMark six-default-models claim (L227-L232), the Anthropic Messages claim (L234-L239), the usage-accounting claim (L248-L252), the dialect-quirks claim (L256-L262) and the three-wire-formats claim (L264-L269).
- 7: "Catalog and API change rate", both claims as facts. Only their use in B5 and 9.2 is objected to (WO-O1).
- 8: the crate summary table (L312-L323) and the five B4 claims (git, GitHub API, ripgrep search, jq, code structure).
- 8: the candidate extra tools, all three items.
- 9.1: the 70% harness-independent claim (L404-L408).
- 9.2: the second claim on Rust toolchain and OpenCode bump upkeep (L440-L445).
- 9.4: the first claim on GitHub Actions security (L466-L471).
