# Cross-Review Objections by Writer WG (Round 2)

Reviewed file: `~/dev/research/bytemark-rust-harness/report/sections-WO.md` (with `report/quotes-WO.json`, checked with `python3 -I tools/quote_check.py --repo $R report/quotes-WO.json` -> `kept 60 of 60; dropped 0`).

Counts: **4 blocking**, **9 minor** (13 total).

---

## Numbered Objections

1. **WG-O1**
   - **Section:** 11.2 (B5 row, L205) and `WO-11.6` (L217)
   - **Exact text:** `Met under the wide reading (OpenAI family), which needs three wire formats. Under both, the free-tier fallback may be unreachable.` (L205); `Two wire families cover the six defaults only if "OpenAI-compatible" includes both Chat Completions and Responses. That is three wire formats.` (L217).
   - **Problem:** Concludes B5 is "Met under the wide reading" and softens the free-tier HTTP 403 gate to "may be unreachable". Even under the wide reading of "OpenAI-compatible", B5 **fails** on three primary-evidence grounds:
     1. **OpenCode-provider coverage:** `00-criteria.md` L15 requires two wire formats to cover "the provider APIs and the OpenCode provider". ByteMark's six defaults natively require three distinct wire formats (`R4-C15`, `R4-C24`), and even counting OpenAI Responses as OpenAI-compatible, 12 `opencode` and 2 `opencode-go` chat models (`R3-C21`, e.g., Gemini 3/4 on `generate-content`/`interactions`) still sit outside OpenAI and Anthropic formats (OpenCode implements 6 language wire formats on `opencode`, `R3-C19`; Pi implements 4, `R7-C06`).
     2. **Catalog-change insulation omitted:** `00-criteria.md` L15 adds "so model-catalog changes do not need harness code changes." WO omits this clause. In practice, 1,932 of 10,339 chat/messages catalog entries carry compatibility quirks (`R3-C23`), OpenCode maintains 10 compatibility flags across 57 protocol files (`R4-C22`), Goose still hardcodes `inferred_thinking_mode` Rust overrides despite bundling `models.dev` (`R6-C21`), and `models.dev` changes ~36 times/month on `providers/opencode` and ~25 times/month on `providers/opencode-go` (`R4-C33`).
     3. **Confirmed free-tier HTTP 403:** Calling the free-tier fallback "may be unreachable" contradicts `10.c` (L152) and `R4-C27`, which confirm from both OpenCode Console docs (`R4-Q41`) and `models.dev` (`R4-Q55`) that non-OpenCode harnesses receive HTTP 403 on free-tier chat models — blocking ByteMark's `last-fallback` (`opencode/deepseek-v4.1-flash-free`); only `opencode-go/muse-ember-1.1-free` is unconfirmed.
   - **Evidence:** `00-criteria.md` L15; `R3-C19`, `R3-C21`, `R3-C23`; `R4-C15`, `R4-C22`, `R4-C24`, `R4-C27`, `R4-C30`, `R4-C33`; `R6-C21`; `R7-C06`; `snapshots/R4/models.dev/providers/opencode/models/deepseek-v4.1-flash-free.toml:3`; `snapshots/R4/web/opencode-console-harnesses-md.txt:18`; `snapshots/R6/goose/crates/oi-kit-provider-types/src/canonical/models_dev.rs:32-54`.
   - **Proposed change:** Record B5 as **Fails** in `11.2` and `WO-11.6`: state that even under the wide reading, ByteMark's six defaults natively span three wire formats, 14 OpenCode/Go chat models sit outside OpenAI+Anthropic, catalog-driven quirks and thinking overrides still force harness code changes amid ~25–36 catalog commits/month, and HTTP 403 blocks at least `opencode/deepseek-v4.1-flash-free` in any custom harness.
   - **Severity:** blocking

2. **WG-O2**
   - **Section:** 4.4 (`WO-4.19`, L116) and 11.2 (B1 row, L201)
   - **Exact text:** `B1 asks for "At least two distinct ByteMark review weaknesses" with harness causes (WO-Q04), so B1 holds only under the strict reading and only for era A, whose wrapper ByteMark no longer uses.` (L116); `Holds only under the strict reading, and only for era A: 3 distinct harness causes, all in dceoy/opencode-action.` (L201).
   - **Problem:** Inverts "strict" and "broad". `00-criteria.md` L5 defines a harness cause as a weakness that "the program running the model loop creates or cannot fix", and L11 requires "At least two distinct ByteMark review weaknesses". All three era-A harness-tagged weaknesses (`S1`, `S3`, `S4`) lived in the retired external wrapper `dceoy/opencode-action` (its custom `pr-review-api` plugin and its `bash: "deny"` permission line), not in OpenCode core (`0` causes in every era) and not in ByteMark (`0` causes in eras B and C). Moreover, `S4` (`bash: "deny"` in `run-opencode.sh:436`) is a wrapper config choice symmetric to `S6` (`curl *`/`wget *` deny in ByteMark's `prepare-opencode-config.sh`), which R2 attributes to skills/prompts. Counting retired era-A wrapper limits toward B1 is therefore the **broad** reading of the criteria's domain list, while the **strict** reading (causes in the OpenCode harness itself or in ByteMark proper) yields **0** causes and **B1 fails**. Also, `WO-4.19` lacks an `Evidence:` label and link.
   - **Evidence:** `00-criteria.md` L5, L11; `R2-C11`, `R2-C13`, `R2-C14`, `R2-C15`, `R2-C20`; `snapshots/R2/opencode-action/scripts/run-opencode.sh:436`; `snapshots/R2/opencode-action/scripts/run-v2-review.py:40,45`; `briefs/report-common.md` L14 ("Judge harness causes strictly").
   - **Proposed change:** Invert the framing in `WO-4.19` and `11.2` (B1): state that B1 **fails under the strict reading** (0 causes in OpenCode core; 0 in ByteMark eras B and C) and holds **only under a broad reading** that counts retired era-A `dceoy/opencode-action` custom-tool and permission-config limits. Add `Evidence: primary` and cross-reference `WO-4.9`–`WO-4.11` and `WO-4.18`.
   - **Severity:** blocking

3. **WG-O3**
   - **Section:** 10.e (`Reuse another harness (Codex, Goose or Pi)`, L173–L178)
   - **Exact text:** `### 10.e Reuse another harness (Codex, Goose or Pi)` through `Door. One-way door for each, for the same public-API reason as 10.c.` (L173–L178).
   - **Problem:** Two defects:
     1. **Incomplete against the direction schema:** `briefs/report-common.md` L28 requires every direction to specify **components, tool set, provider layer, release method, cost, risks, and a One-way door or Two-way door label with the reason**. Section 10.e gives only a 2–4 sentence blurb per harness and omits release method, cost, and key tool-set/risks facts (Codex's shell-centric tool set with no workspace `read_file`/`grep`/`list_dir` in `R5-C08`, Codex's 6 `[patch.crates-io]` git forks in `R5-C25`, Goose `developer`'s missing text-read/text-search tools in `R6-C11`/`R6-C33`, and Pi's external-sandbox requirement / `beforeToolCall` hook in `R7-C02`/`R7-C07`).
     2. **Conflates two distinct Goose reuse paths:** `L176` notes `oi-kit` crates are `0.1.0-alpha` and immediately cites `developer` shell inheriting parent env. Those belong to two different directions (`R6-C32`, `R6-C33`): running `goose run` headless (which uses `developer` and exposes shell+env) vs embedding the published `oi-kit-agent` + `oi-kit-providers` crates (`0.1.0-alpha.16`, 15,905 LOC loop+compaction, Apache-2.0, MSRV 1.95.0) with ByteMark's own shell-free read-only tools.
   - **Evidence:** `briefs/report-common.md` L28; `R5-C08`, `R5-C15`, `R5-C16`, `R5-C25`, `R5-C29`; `R6-C11`, `R6-C19`, `R6-C24`, `R6-C25`, `R6-C30`, `R6-C32`, `R6-C33`; `R7-C02`, `R7-C06`, `R7-C07`, `R7-C21`.
   - **Proposed change:** Restructure `10.e` with all required fields (components, tool set, provider layer, release method, cost, risks, door) and separate Goose into (i) `goose run` subprocess swap and (ii) embedding `oi-kit-agent` + `oi-kit-providers` crates with custom read-only tools. Match `10.c`'s Door nuance (One-way when replacing ByteMark's default runtime/public inputs; Two-way behind an opt-in flag).
   - **Severity:** blocking

4. **WG-O4**
   - **Section:** 10.b (`L133–L144`), 10.d (`Conflict with S4`, L167), 11.2 (B6 row, L206), and 11.3 item 6 (L234)
   - **Exact text:** `No direct evidence shows that new tools raise review recall.` (L141); `Config hardening (10.d) narrows the gap for the incumbent.` (L206); `Keep 10.b only if A2's mean strict recall beats A1's by more than the spread (highest minus lowest) of A1's runs on the same heads.` (L234).
   - **Problem:** Omits the main **B6 security synergy** of `10.b`: placing git, ripgrep search, jq, and code-structure tools in a read-only Rust `rmcp` MCP server (or plugin) allows ByteMark to set `allow-bash: false` without losing git diff or exploration tools, removing the `"*": "allow"` shell write/interpreter surface and the provider-key environment leak (`R1-C14`, `R1-C15`, `R8-C32`, `R8` Open Question 4) without rewriting the harness. By contrast, `10.d` alone keeps `allow-bash: true` with a `shell` `create.before` hook whose `/proc/<pid>/environ` behavior is unconfirmed (`R1-C14`). In `11.3` item 6, gating `10.b` solely on beating A1 in strict recall would discard `10.b` even if `allow-bash: false` + `10.b` matches A1's recall while eliminating the shell attack surface (or lowers token/cost per review, which `R4-C45` showed varies 1.2x–1.6x at equal solve rate).
   - **Evidence:** `00-criteria.md` L16 (B6); `R1-C14`, `R1-C15`, `R1` Analyst view (L418); `R4-C45`; `R8-C15`, `R8-C32`, `R8-C34`, `R8` Open Question 4 (L282).
   - **Proposed change:** Add the `allow-bash: false` + read-only Rust `rmcp` tools security path to `10.b`, `10.d` (Conflict with S4), and `11.2` (B6 row). Update `11.3` item 6 so `10.b` is also justified if an `allow-bash: false` + `10.b` arm maintains A1's strict recall (within A1's spread) while closing the shell/env exposure, or cuts token cost meaningfully at equal recall.
   - **Severity:** blocking

5. **WG-O5**
   - **Section:** 2.1 (`Terms`, L12 & L16) and 2.2 (`WO-2.7` L31, `WO-2.8` L32)
   - **Exact text:** `The three cause classes that 00-criteria.md defines.` (L12); `As 00-criteria.md defines them.` (L16); `The only non-200 links in the notes are bare API base URLs that the notes give as values, not as evidence (R3, R4 link-check sections).` (L31); `ByteMark PR #10's live run used OpenCode 2.5.1, which the study did not read (R1 version caveat, R1-Q60).` (L32).
   - **Problem:** `briefs/report-common.md` L15 requires defining each necessary term at first use. Deferring six core terms (`harness cause`, `model cause`, `skills/prompts cause`, `known bug`, `missed bug`, `review weakness`) to the internal file `00-criteria.md` leaves readers of the standalone report without definitions (likewise `composite GitHub Action` at L38 and `argv` at L95 are undefined). In `WO-2.8`, the factual claim about ByteMark PR #10 using OpenCode 2.5.1 has no `Evidence:` label, link, or research claim ID (`R1-C27`). In `WO-2.7`, R6's link-check section also documents two bare API base URLs (`opencode.ai/zen/go/v1`, `opencode.ai/zen/v1`) returning 404.
   - **Evidence:** `briefs/report-common.md` L10, L15; `00-criteria.md` L5, L37–L39; `R1-C27`; `notes/R6.md` L227.
   - **Proposed change:** Inline brief definitions of the six criteria terms in Section 2.1, define `composite GitHub Action` and `argv` at first use, add `Evidence: primary`, `https://github.com/Bytefloww1013/ByteMark/pull/10`, and `Rests on: R1-C27` to `WO-2.8`, and cite `(R3, R4, R6 link-check sections)` in `WO-2.7`.
   - **Severity:** minor

6. **WG-O6**
   - **Section:** 3.1 (`WO-3.1`, L38)
   - **Exact text:** `Each step runs bytemark.py <command> in this order: Python setup, optional App token, route, version, cache, install, prepare, pending status, scans, run, post (only on success), finalize (if: always()) and cleanup.`
   - **Problem:** Factually inaccurate phrasing. Four of the listed steps do not run `bytemark.py <command>`: Python check/setup uses `actions/setup-python@v7`, optional App token uses `actions/create-github-app-token@v3`, cache uses `actions/cache@v6`, and cleanup runs `rm -rf -- "${ISOLATED_HOME}"`. Only nine steps call `bytemark.py <command>`.
   - **Evidence:** `R1-C01`; `snapshots/R1/ByteMark/action.yml` L215–L399 (`rg -n 'name: |uses: |bytemark\.py|rm -rf' snapshots/R1/ByteMark/action.yml` shows `actions/setup-python@v7` at L227, `actions/create-github-app-token@v3` at L234, `actions/cache@v6` at L282, `rm -rf` at L399, and 9 `bytemark.py` steps).
   - **Proposed change:** Rewrite to: "The action runs these steps in order: Python check/setup, optional App token, `route`, `version`, cache, `install`, `prepare`, `pending`, `scans`, `run`, `post` (only on success), `finalize` (`if: always()`), and cleanup (`rm -rf`); the nine named stages run `bytemark.py <command>`."
   - **Severity:** minor

7. **WG-O7**
   - **Section:** 3.1 (`WO-3.5`, L42)
   - **Exact text:** `3,032 of the 4,314 lines in bytemark/ ... The 4 scan scripts (1,163 lines) and the docs quote_check.py (219 lines) ... Command: cd $R/snapshots/R1/ByteMark; wc -l bytemark/route.py bytemark/scans.py bytemark/post_review.py bytemark/finalize.py bytemark/common.py (3032 total); wc -l bytemark/install.py bytemark/opencode_version.py bytemark/prepare_config.py bytemark/run_opencode.py (1265 total).`
   - **Problem:** Missing commands for three numbers (`4,314`, `1,163`, `219`), violating `briefs/report-common.md` L11 ("Every number has the command or script that produced it"). Also `3,032 + 1,265 = 4,297` leaves 17 lines (`bytemark/__init__.py`) unexplained without the wildcard command.
   - **Evidence:** `briefs/report-common.md` L11; `R1-C21` (`wc -l snapshots/R1/ByteMark/bytemark/*.py` and `wc -l snapshots/R1/ByteMark/skills/*/scans/*.py snapshots/R1/ByteMark/skills/*/scripts/*.py`).
   - **Proposed change:** Append both `wc -l` commands from `R1-C21` to `WO-3.5` and note that `bytemark/__init__.py` accounts for the remaining 17 lines.
   - **Severity:** minor

8. **WG-O8**
   - **Section:** 3.2 (`WO-3.10`, L50)
   - **Exact text:** `ByteMark works around all three: a fenced result block that it extracts and validates, its own process-group timeout, and removal of the GitHub tokens. Provider keys stay in the environment. ... These are harness gaps that ByteMark's wrapper already covers.`
   - **Problem:** Internal contradiction and overstatement of `W8`. `R1-C12` row `W8` explicitly marks the wrapper fix as `Partly (GitHub only)`. ByteMark's current wrapper at `dcf3d09` does not cover provider API keys staying in the shell environment (as `WO-3.12` states five lines later).
   - **Evidence:** `R1-C12` (row W8, `notes/R1.md` L122: `Partly (GitHub only)`); `R1-C13`; `R1-C14`.
   - **Proposed change:** Replace "works around all three ... already covers" with "covers the first two and partly covers the third (GitHub tokens only; provider keys stay in the shell environment, WO-3.12)."
   - **Severity:** minor

9. **WG-O9**
   - **Section:** 4.2 (`WO-4.10` L92, `WO-4.11` L93, `WO-4.13` L95, `WO-4.14` L96)
   - **Exact text:**
     - L92 (`WO-4.10`): `missed two bugs in that file. R2 marks both misses undetermined, because the model also chose to stop after 5 pages. ... Command: python3 -I scripts/tool_failures.py.`
     - L93 (`WO-4.11`): `R2 marks the 2 misses of a runtime-only bug undetermined. ... Command: python3 -I scripts/tool_failures.py.`
     - L95 (`WO-4.13`): `ByteMark's own wrapper caused the era-B limits ... and working text posted above the findings (R2-Q21).`
     - L96 (`WO-4.14`): `Neither defect appears as a failure in the Actions window (R2-C15).`
   - **Problem:** Three small precision errors:
     1. Running `python3 -I scripts/tool_failures.py` in `$R/snapshots/R2/` outputs call counts and self-report totals (`partial_read: 3`, `did_not_run_tests: 6`), not "5 pages" (`WO-4.10`) or the 2 missed bugs (`WO-4.10`, `WO-4.11`).
     2. `WO-4.13` folds `review-6266672747` ("working text posted above the findings", `R2-Q21`) into "the era-B limits", whereas `R2-C16` shows it was an **E2E-B** review (`home-repo` PR #82), which `WO-4.1` states is reported apart.
     3. `WO-4.14` states "Neither defect appears as a failure in the Actions window (R2-C15)", overstating `R2-C15`, which checks only the 128 KiB argv defect (`W1`). `R2-C15` does not check `W2` (hidden stream error with exit 0), and era-B logs did not keep `attempt-N.raw` or `attempt-N.err`.
   - **Evidence:** `R2-C13`, `R2-C14`, `R2-C15`, `R2-C16`, `R2-C17`, `R2-C18`; running `cd $R/snapshots/R2 && python3 -I scripts/tool_failures.py` prints only call/self-report counts, whereas `rg -n 'pr-review-api' snapshots/R2/logs/copper2cap-48328395804.txt | rg -o 'endpoint[^,]*|offset[^,}]*'` gives the page offsets and `python3 -I scripts/weaknesses.py` gives the missed-bug verdicts.
   - **Proposed change:** Add the `rg` offset command (`R2-C13`) and `python3 -I scripts/weaknesses.py` to `WO-4.10` and `WO-4.11`; mark `review-6266672747` as E2E-B in `WO-4.13` (linking `https://github.com/Bytefloww1013/home-repo/pull/82#pullrequestreview-6266672747`); and narrow `WO-4.14` to say W1 caused no failure in the window (`R2-C15`) while W2 could not be observed in era-B logs because raw stream outputs were discarded.
   - **Severity:** minor

10. **WG-O10**
    - **Section:** 10.b (`Tool set` L136, `Cost` L139, `Risks` L143) and `WO-11.5` (L216)
    - **Exact text:** `Tool set (candidates for discussion, not a fixed list). Git reads (gix or git2), GitHub reads (octocrab), in-process ripgrep search (grep-searcher, ignore), jq filters (jaq) with time and output limits, and code structure (tree-sitter, ast-grep). The MCP side uses rmcp, the official Rust SDK. Evidence: primary. Link: https://github.com/modelcontextprotocol/rust-sdk/blob/71c3b98b380f9b3abe6bbcb4055694ddfdd02c4f/README.md#L6-L16.` (L136); `Cost. The Rust tool server and its release only.` (L139).
    - **Problem:** Three minor defects:
      1. **Mislabelled evidence:** `README.md` is **secondary** under `01-conventions.md` rule 2 and `WO-2.3` ("Secondary is documentation, READMEs..."); labeling a `README.md` link `Evidence: primary` violates the study's own rule. Primary links exist in `R8-C15` (`https://crates.io/api/v1/crates/rmcp` and `crates/rmcp/Cargo.toml#L138-L145`).
      2. **Fixed vs candidate tools and crate names:** Calling the five fixed-requirement areas (`00-criteria.md` L14) "candidates for discussion" while omitting R8's actual candidate extra tools (`tree-sitter-tags`, `scip`, `difftastic`, `tokei`, `kingfisher-scanner`, `rustsec`, `lcov`, and porting ByteMark's 5 scan/quote scripts, `R8-C16`–`R8-C24`) blurs `request.md` L7. Also, the library crates are `jaq-core`/`jaq-std`/`jaq-json` (`R8-C09`) and `ast-grep-core`/`ast-grep-language` (`R8-C12`), not CLI names `jaq` and `ast-grep` (also in `WO-11.5` L216).
      3. **Incomplete Cost/Risks:** `10.b` Cost omits dual upkeep (Rust MSRV `1.95`/`1.96`, `0.x` crate updates on `octocrab`/`ast-grep-core`/`rmcp`, release builds, plus ongoing OpenCode CLI upgrade checks), and `10.b` Risks does not note that the OpenCode tool-plugin route named under Components avoids MCP startup flake `#65932`.
    - **Evidence:** `01-conventions.md` rule 2; `WO-2.3`; `briefs/request.md` L7; `R3-C32`, `R3-C38`, `R3-C39`, `R3-C44`; `R8-C02`, `R8-C06`, `R8-C08`, `R8-C09`, `R8-C12`, `R8-C15`–`R8-C24`.
    - **Proposed change:** Replace the `README.md` link with `https://crates.io/api/v1/crates/rmcp` (or `crates/rmcp/Cargo.toml#L138-L145`) for `Evidence: primary` (or mark `README.md` secondary); separate the five fixed-requirement crates (using exact library crate names in `10.b` and `WO-11.5`) from candidate extra tools / scan ports; note dual Rust + OpenCode upkeep in `10.b` Cost and the plugin-route mitigation for `#65932` in Risks.
    - **Severity:** minor

11. **WG-O11**
    - **Section:** 10.c (`Cost`, L154)
    - **Exact text:** `OpenCode's own wire-protocol directory had 432 commits in about 4.7 months, not yet split into API follow-ups and refactors. ... Command: git -C ~/dev/research-src/opencode rev-list --count 891bb1ba27226896e237752663fa4d9e5067ed1d -- packages/ai/src/protocols/.`
    - **Problem:** The command produces `432`, but omits the command that produces `about 4.7 months` (start date `2026-07-15` to pinned commit `2026-12-04`).
    - **Evidence:** `R4-C34`; running `git -C ~/dev/research-src/opencode log --format=%cI --reverse 891bb1ba27226896e237752663fa4d9e5067ed1d -- packages/ai/src/protocols/ | head -1` prints `2026-07-15T15:11:03-04:00`.
    - **Proposed change:** Add the first-commit date command from `R4-C34` alongside `rev-list --count`.
    - **Severity:** minor

12. **WG-O12**
    - **Section:** 11.2 (B3 row, L203)
    - **Exact text:** `Holds for size: one review-only Rust core is 5,921 lines. The half about keeping it depends on B5 and D3.` (`R7-C18`).
    - **Problem:** Citing only `revera`'s 5,921-line core understates the full build scope for ByteMark. `revera`'s 5,921 LOC omits tests, GitHub publishing/redaction (7,354 LOC; 52,025 full repo, `R7-C18`), compaction (`R3-C47`), and subagent execution (`docs-refuter`, `R1-C28`), and omits the `Pi` extracted read-only core anchor (`9,765` LOC TS, `R7-C05`/`R7-C09`) and Section 9's bottom-up estimate (`6,000–13,700` prod LOC; `12,000–34,000` with tests).
    - **Evidence:** `00-criteria.md` L13; `R1-C21`, `R1-C28`, `R3-C47`, `R5-C26`, `R7-C05`, `R7-C09`, `R7-C18`; `report/sections-WG.md` Section 9.1 (L410–L424).
    - **Proposed change:** Keep the "Holds for initial build size" conclusion, but cross-reference Section 9's `6,000–13,700` prod LOC (`12,000–34,000` with tests) bracket anchored by `revera` (`5,921` core / `7,354` with GitHub+redaction) and `Pi` (`9,765` TS), while keeping the upkeep caveat tied to B5 and D3.
    - **Severity:** minor

13. **WG-O13**
    - **Section:** 11.2 (D3 row, L209) and `WO-11.7` (L218)
    - **Exact text:** `| D3 No crate, or provider change more than about once a month | Not proven. ... | R4-C31, R4-C34 | Secondary |` (L209); `Command: python3 -I snapshots/R4/scripts/relnotes.py snapshots/R4/web/anthropic-release-notes-md.txt.` (L218).
    - **Problem:** Two defects. First, `11.2` L209 labels the entire D3 row `Secondary`, even though `R4-C34` (432 commits in `packages/ai/src/protocols/`) and the crate half (`B4`) are `primary` evidence. Second, running WO's command in `WO-11.7` prints `dated entries in window: 107 bullets: 278 flagged: 57`, not `12`; reproducing `12` requires the regex filter argument and the two hand adjustments recorded in `R4-C31`.
    - **Evidence:** `R4-C31`, `R4-C34`; `python3 -I snapshots/R4/scripts/relnotes.py snapshots/R4/web/anthropic-release-notes-md.txt` outputs `flagged: 57`, whereas `python3 -I snapshots/R4/scripts/relnotes.py snapshots/R4/web/anthropic-release-notes-md.txt "returns? a 400 error|can each return a 400|breaking change|can break|API breaking|is removed and returns"` outputs `flagged: 12` (then drop L169 SDK-only and add L167 and L614 per `R4-C31`).
    - **Proposed change:** Label the D3 row `Primary (crates, R4-C34) and secondary (R4-C31)` and copy the regex-filtered `relnotes.py` command plus the hand-adjustment note from `R4-C31` into `WO-11.7`.
    - **Severity:** minor

---

## Agreed Sections

The following sections and subsections of `report/sections-WO.md` are accepted as written:

- **3.3 Security of the incumbent (by code reading, not run)** (`WO-3.11`–`WO-3.14`)
- **3.4 Extension points** (`WO-3.15`–`WO-3.18`)
- **4.1 Runs per era** (`WO-4.1`–`WO-4.5`)
- **4.3 Known bugs, recall and false findings** (`WO-4.15`–`WO-4.17`)
- **10.a Keep the OpenCode harness unchanged (baseline)**
- **10.f Staged path** (subject only to updating the step 3 reference once `10.b` and `11.3` include B6 security parity per `WG-O4`)
- **11.1 Draft verdict** (`WO-11.1`–`WO-11.3`, headline recommendation and next steps)
- **11.4 Points that could change this draft** (including the base-URL conflict note and preferring `R5-C22` over `R8-C33` on Codex's default env filter)

---

## Draft Verdict Comparison (WO vs WG)

- **Agreed headline verdict and action:** Both WO (`WO-11.1`–`WO-11.3`) and WG (`report/sections-WG.md` L492–L502) recommend **Do not build** a custom Rust review harness now because **D2** holds, treat any future revisit as **Not yet** under **N1** (eras B and C unmeasured) and **N2** (`10.b` untried), and recommend the same staged path (`10.f`): harden and instrument OpenCode first (`10.d`, Two-way door), measure era C, test tailored Rust `rmcp` tools (`10.b`, Two-way door), and hold a full Rust harness (`10.c`, One-way door) unless OpenCode core shows unfixable harness causes. Both also agree on **B2 (Fails)**, **B4 (Met)**, **B6 (Met structurally by a shell-free Rust harness)**, **D2 (Holds)**, **D3 (Not triggered on crates; borderline/not proven on API churn)**, and **N1/N2 (Hold for ByteMark eras B/C and untried `10.b`)**.
- **Key criterion disagreements (tracked above):**
  1. **B5 (`WG-O1`, biggest disagreement):** WO marks B5 "Met under the wide reading (OpenAI family)" and says free-tier fallback "may be unreachable"; WG marks B5 **Fails** because 3 wire formats still leave 14 OpenCode/Go models uncovered, catalog quirks and hardcoded thinking overrides break "catalog changes need no code changes", and HTTP 403 blocks `opencode/deepseek-v4.1-flash-free`.
  2. **B1 (`WG-O2`):** WO states B1 "holds only under the strict reading" for era A; WG states B1 **fails under the strict reading** (0 causes in OpenCode core and 0 in ByteMark eras B/C) and holds only under a broad reading counting retired era-A `dceoy/opencode-action` wrapper limits.
  3. **B6 & `10.b` role (`WG-O4`):** WO pairs B6 hardening only with `10.d` (shell-on + hook) and gates `10.b` strictly on recall; WG treats `allow-bash: false` + `10.b` read-only Rust `rmcp` tools as the key D2 bridge toward shell-free B6 parity without a full harness rebuild.
  4. **D1 (non-blocking nuance):** WG notes D1 is triggered for OpenCode core (0 harness causes), while WO conservatively leaves D1 unused because its result depends on unit under the broad era-A count; since both rest the verdict on **D2**, this does not require an objection.
