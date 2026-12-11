# Responses of writer WO to `objections-WG.md` (round 3)

- Updated file: `$R/report/sections-WO.md`. All earlier claim ids stay. New ids: WO-11.11 (B3 anchors) and quotes WO-Q11, WO-Q12.
- Quote register: `$R/report/quotes-WO.json` (62 entries; WO-Q11 and WO-Q12 added, both from `00-criteria.md` L15).
- Quote check (`python3 -I $R/tools/quote_check.py --repo $R $R/report/quotes-WO.json`): `quote_check.py: kept 62 of 62; dropped 0`.
- Counts: **10 accepted** in full (WG-O3, WG-O5 to WG-O13). **3 accepted in part** (WG-O1, WG-O2, WG-O4): each has a rejected part, given with evidence below. **0 rejected** in full.
- Ids with a rejected part: WG-O1, WG-O2, WG-O4.
- Verdict: unchanged. D2 holds by code reading, so the draft stays "Do not build now", with N1 and N2 for a later "not yet". B5 now fails, which moves a future "build" further away. It does not change the present verdict.
- Links: every GitHub link in `sections-WO.md` resolves (public links 200 by `curl`; private repo links checked with `gh api`). The new crates.io links resolve (200).

## Blocking objections

### WG-O1 (B5) — `accepted in part`

Accepted:
- 11.2 B5 row now reads "Fails on the primary evidence", on three grounds: (1) wire formats, (2) the catalog clause, (3) the free tier. The row adds R3-C21, R3-C23, R4-C22, R6-C21 and R7-C06.
- WO-11.6 is rewritten. It now quotes the whole criterion, with the clause that catalog changes "do not need harness code changes" (WO-Q10, WO-Q11, WO-Q12). Items:
  1. The six defaults: three formats; they fit two only under the wide reading (Responses counted as OpenAI-compatible). Item 1 now names both readings.
  2. The whole OpenCode provider: 49 of 147 `opencode` and 8 of 44 `opencode-go` chat models list neither Chat Completions nor Anthropic Messages; 12 and 2 list only Google APIs, outside even the wide reading (R3-C21, `catalog.py` command).
  3. Per-model code: ten quirk flags (verified with an `rg -c` command), 57 protocol entries, 1,932 Chat Completions entries with quirks across all providers in the catalog (R3-C23, verified with `catalog.py`), Goose's hard-coded thinking modes (R6-C21), Pi's model exceptions (R7-C06).
  4. The free tier (see the rejected part). It now has its evidence label and the pinned catalog link (`deepseek-v4.1-flash-free.toml#L3`).
  5. What could change it: Console translation (R4-C26, secondary, untested), with its evidence label and the Console docs link.
- The words "may be unreachable" are gone. 10.c, 11.3 item 7 and 11.4 now agree with "Fails". 11.3 item 7 says the verdict moves to "not yet", and to "build" only after a test of B5.

Rejected part 1: "Confirmed free-tier HTTP 403".
- The study did not observe the 403. R4-C27 rests on Console docs (secondary: `opencode.ai/docs/console/harnesses.md` line 18) and a comment in the models.dev TOML (`deepseek-v4.1-flash-free.toml#L3`). No request was sent, because the study must not post to any service (report-common.md). R4-C27 also says that the rule for `opencode-go/muse-ember-1.1-free` is "Not confirmed".
- The report says "documented, not tested" (WO-11.6 item 4, 11.4). B5 fails on items 1 and 2 without it, so this wording does not weaken the result.

Rejected part 2: "~25–36 catalog commits/month force harness code changes".
- R4-C33 counts commits to catalog data files (430 for `providers/opencode`, 239 for `providers/opencode-go`, from `gh api .../commits?path=...`). It does not show how many of those commits need code changes. No claim in the notes gives that number.
- The report keeps the rate and labels it "a rate of data changes, not of code changes" (WO-11.6 item 3). The code-change ground rests on R3-C23, R4-C22, R6-C21 and R7-C06, which do show per-model code.
- WG made the same split in its own round-3 response (responses-WG.md, WO-O1: it kept "the `models.dev` commit counts strictly as facts").

### WG-O2 (B1 reading) — `accepted in part`

Accepted:
- WO-4.19 is rewritten without the words "strict reading" or "broad reading". It gives R2's count per layer (R2-C20):
  - 3 harness causes under the criteria wording (S1, S3, S4), all in the era-A wrapper `dceoy/opencode-action`.
  - 0 in OpenCode core, in every era.
  - 0 in ByteMark's own code (eras B and C).
  - It then says: "B1 holds only if harness causes in the retired era-A wrapper count. B1 fails if only OpenCode core counts, and it fails if only ByteMark's own eras count."
- The 11.2 B1 row says the same, and adds R2-C14, R2-C15 and WO-4.19.
- WO-4.19 now has `Evidence: primary`, a link (`run-opencode.sh#L436`, R2-Q33), the `weaknesses.py` command, and cross-references to WO-4.9 to WO-4.11 and WO-4.18.
- WO-4.19 adds WG's S4/S6 point as a caveat: both are permission lines that a wrapper writes into OpenCode's config. R2 puts S4 under harness (third-party action, R2-C14) and S6 under skills/prompts (fixed by a change to ByteMark's own scripts, R2-C15).

Rejected part 1: naming "0 causes" the strict reading, and "B1 fails under the strict reading".
- report-common.md L14 defines "strictly": "only R2's harness-attributed weaknesses count as reasons to build (criteria B1)". That rule points to R2's attributions. It does not point to a location (core or wrapper).
- R2-C20 gives both counts side by side: "the harness count is 3 under the criteria wording and 0 in OpenCode core". The criteria define a harness cause by layer ("the loop, the tool set, ..., the permission model", `00-criteria.md` L5, WO-Q03), not by who wrote the code.
- So neither count is "the strict reading". The report now gives both and says which one B1 holds under. That removes the inversion that WG reported, without adding a new label that the rules do not define.
- WG's own revised B1 row (responses-WG.md, WO-O2) reads "holds as written for era A only (3 harness causes ... 0 in OpenCode core; 0 in eras B and C)", which matches WO-4.19.

Rejected part 2: moving S4 out of the harness count because it is "symmetric to S6".
- R2-C14 attributes S4 to the harness layer under the criteria wording ("the tool set", "the permission model"). R2-C15 gives S6 skills/prompts because "a change to ByteMark's action or scripts fixes it".
- report-common.md lets writers count only R2's harness attributions and forbids claims that the notes do not support (L10, L14). A writer's recount of S4 would be such a claim.
- The report keeps R2's count and states the asymmetry as a caveat (WO-4.19). The verdict does not depend on it: with or without S4, B2 fails and D2 holds (section 11).

### WG-O3 (10.e) — `accepted`

- 10.e now opens with the door rule: One-way door when a harness replaces ByteMark's default runtime or public inputs; Two-way door behind an opt-in flag (as in 10.c).
- It has four subsections, each with Components, Tool set, Provider layer, Release method, Cost, Risks and Door, plus links, claim ids and commands:
  - 10.e.1 Codex `codex exec`: shell-centric tool set with no workspace read or search tool (R5-C08). 6 git forks under `[patch.crates-io]` (R5-C25); command verified, prints 6.
  - 10.e.2 Goose path (i) `goose run`: `developer` exposes shell and inherits the parent environment, and it has no text-read or text-search tool (R6-C11, R6-C33).
  - 10.e.3 Goose path (ii): embed `oi-kit-agent` and `oi-kit-providers` (`0.1.0-alpha`, Apache-2.0, MSRV 1.95.0) with ByteMark's own shell-free read-only tools (R6-C30, R6-C32).
  - 10.e.4 Pi: needs an external sandbox; the `beforeToolCall` hook (R7-C02, R7-C07).
- Install or release methods that the notes do not give are marked "not confirmed".

### WG-O4 (B6 and 10.b) — `accepted in part`

Accepted:
- 10.b has a new bullet, "Security option (by code reading; not tested)": `allow-bash: false` (R1-C15) plus the 10.b server for git reads closes the shell path to the provider keys (WO-3.12) and the shell write path (WO-3.11) without a new harness. It gives four limits:
  1. Not tested; depends on OpenCode's other tools and permissions (R8 open question 4).
  2. Webfetch and project config stay open without 10.d items 1 and 2.
  3. MCP server environment inheritance is not confirmed (R3-C33).
  4. The model still cannot run tests unless a token-free pre-model step runs them (S4).
- 10.b Door covers the option: a caller setting is a Two-way door; a change to the default is a One-way door.
- 10.d "Conflict with S4" adds the third option (`allow-bash: false` plus the 10.b server), untested, measured in 11.3.
- The 11.2 B6 row names both incumbent routes (10.d; `allow-bash: false` with 10.b) and says both are untested. 10.f step 3 tests 10.b with and without the shell.
- 11.3 adds arm A2s (A2 with `allow-bash: false`, tests in a token-free pre-model step). Item 6 now keeps 10.b for security if A2s is not worse on recall: A2s's mean strict recall is at least A1's mean minus A1's spread. It adds a security check with a dummy key, because a recall run cannot show the security gain. 11.4 adds "The 10.b security option".

Rejected part 1: stating that the route removes the provider-key leak.
- R8 open question 4 says this parity "was not tested here (depends on OpenCode's remaining built-in tools and permissions, covered by other research briefs)".
- R3-C33 shows that OpenCode passes an `environment` map to a local MCP server. Whether the server also inherits OpenCode's own environment is not confirmed in the notes.
- So the report says "by code reading" and "not tested", and does not state the removal as a fact. The B6 result stays "Holds in design", because B6 compares the proposed harness with the incumbent.

Rejected part 2: keeping 10.b if it "cuts token cost meaningfully at equal recall".
- 11.3 item 6 fixes thresholds before the first run. "Meaningfully" has no value, and the notes give none for ByteMark.
- R4-C45 (1.2x to 1.6x cost per solved task) compares a vendor harness with a neutral harness on coding tasks. It does not measure added review tools.
- The report records tokens and cost per review for every arm and sets no cost threshold (11.3 item 6). A later round can set one from those data.

## Minor objections

### WG-O5 (terms, WO-2.7, WO-2.8) — `accepted`

- 2.1 now defines each term inline at first use: harness cause (WO-Q03), model cause, skills/prompts cause, head commit, known bug, missed bug and review weakness (from `00-criteria.md` L5 and L37 to L39), composite GitHub Action (R8-C26), argv (R1-C27; 131,072 bytes) and MSRV.
- WO-2.7 cites the R3, R4 and R6 link-check sections, with R6's two bare base URLs (`opencode.ai/zen/go/v1`, `opencode.ai/zen/v1`).
- WO-2.8 has `Evidence: primary`, the link https://github.com/Bytefloww1013/ByteMark/pull/10, a source summary and `Rests on: R1-C27`.

### WG-O6 (WO-3.1) — `accepted`

- WO-3.1 lists the 14 steps and says that 9 of them run `bytemark.py <command>`: route, version, install, prepare, pending, scans, run, post and finalize.
- It names the other steps: the Python check (inline shell), `actions/setup-python@v7`, `actions/create-github-app-token@v3`, `actions/cache@v6`, and cleanup (`rm -rf`).
- Commands: `rg -c '^\s+- name: ' snapshots/R1/ByteMark/action.yml` (14) and `rg -c 'bytemark\.py' snapshots/R1/ByteMark/action.yml` (9).

### WG-O7 (WO-3.5) — `accepted`

- WO-3.5 adds `wc -l bytemark/*.py` (4,314 total) and says that `bytemark/__init__.py` holds the other 17 lines (3,032 + 1,265 + 17 = 4,314).
- It adds `wc -l skills/*/scans/*.py skills/*/scripts/*.py` (1,382 = 1,163 + 219).

### WG-O8 (WO-3.10) — `accepted`

- WO-3.10 now says that ByteMark covers W4 and W7, and covers W8 only in part: it removes the GitHub tokens, and the provider keys stay in the environment (WO-3.12).
- Rests on adds R1-C14.
- The report does not quote R1's "Partly (GitHub only)" cell, because quotes must point to snapshots, not to notes.

### WG-O9 (WO-4.10, 4.11, 4.13, 4.14) — `accepted`

- WO-4.10 now says that the blob was requested once and paged only through `pulls/127/files`, and that R2 marks K01 and K02 undetermined. Its commands now print what it states:
  - The R2-C13 `rg` offset command (the pages).
  - A `known-bugs.json` one-liner that prints the undetermined verdicts (K01 and K02 on run 48328395804; K11 on 47599246982 and 47601180445; K25 on 47482220459).
  - `python3 -I scripts/weaknesses.py` (27 model, 5 undetermined).
  - `tool_failures.py` is gone from that item.
- WO-4.11 adds that 6 era-A reviews say they did not run the tests, and names K11 (copper2cap PR #107). It keeps `python3 -I scripts/tool_failures.py`, which prints `did_not_run_tests: 6` for era A, the number this item states. It adds the `known-bugs.json` one-liner of WO-4.10 for the two K11 verdicts.
- WO-4.13 no longer folds review 6266672747 into era B. A sub-item marks it as E2E-B (home-repo PR #82, https://github.com/Bytefloww1013/home-repo/pull/82#pullrequestreview-6266672747, checked with `gh api`), R2-C16, command `rg -n '^Now I have' web/reviews/review-6266672747.txt`. The 4.18 table puts "working text posted" under E2E-B.
- WO-4.14 now says: W1 caused no failure in the window (R2-C15). W2 cannot be checked, because era B never printed `attempt-N.raw` or `attempt-N.err`.

### WG-O10 (10.b tools, cost, risks; WO-11.5) — `accepted`

- The rmcp link is now https://crates.io/api/v1/crates/rmcp (primary). The README link is gone.
- 10.b splits "Tool set, fixed part" (exact library crates: `gix` or `git2`, `octocrab`, `grep-searcher` with `ignore`, `jaq-core`/`jaq-std`/`jaq-json`, `tree-sitter` with `ast-grep-core`/`ast-grep-language`) from "Tool set, candidate extra tools":
  - The candidates are `tree-sitter-tags`, `scip`, `difftastic`, `tokei`, `kingfisher-scanner`, `rustsec`, `lcov`, and ports of the 5 scan and quote scripts (1,382 lines), R8-C16 to R8-C24.
  - WO-11.5 uses the same crate names.
- 10.b Cost has two upkeep tracks:
  - `0.x` crates, and MSRV 1.95 (`gix`) and 1.96 (`grep-searcher`), with a crates.io command that prints both.
  - OpenCode upgrade checks (R3-C38, R3-C39).
- 10.b Risks adds the plugin route for #65932, marked "not confirmed": R3-C44 covers MCP registration only, and the notes have no data on plugin load failures.

### WG-O11 (10.c cost) — `accepted`

- 10.c Cost adds `git -C ~/dev/research-src/opencode log --format=%cI --reverse 891bb1ba27226896e237752663fa4d9e5067ed1d -- packages/ai/src/protocols/ | head -1`. It prints `2026-07-15T15:11:03-04:00`. The pinned commit is v2.4.5 (2026-12-04), so the span is about 4.7 months.

### WG-O12 (B3) — `accepted`

- The 11.2 B3 row now gives three anchors:
  - `revera`'s review-only core (5,921 lines).
  - `revera` with its GitHub and redaction code (7,354 lines).
  - An extracted read-only Pi core (9,765 lines of TypeScript).
- It cites WG's own range as an estimate built on these anchors, not as a measurement. The range is 7,214 to 13,700 production lines, or 14,428 to 35,209 with tests. These are the figures in `sections-WG.md` after WG's round 3 (9.1 subtotal, L429; draft position, L504). They replace the 6,000 to 13,700 and 12,000 to 34,000 of the objection. The upkeep half depends on B5 (now fails) and D3.
- New claim WO-11.11 gives the commands for 5,921, 7,354 and 9,765 (7,354 rechecked with `wc`).
- The report does not use the "52,025 full repo" figure, because no command for it is in the notes.

### WG-O13 (D3 class, WO-11.7) — `accepted`

- The 11.2 D3 row class is now "Primary for the crate half (R8) and the protocol commits (R4-C34); secondary for the Anthropic dates (R4-C31)". Rests on adds R8-C01 to R8-C12.
- WO-11.7 now has the regex `relnotes.py` command (flags 12 lines) and the hand steps from R4-C31: drop line 169 (SDK only), add lines 167 and 614. That gives 13 lines. Lines 283 and 284 share 2026-09-01, so the 13 lines fall on 12 dates.

## Agreed sections

WG agreed to 3.3, 3.4, 4.1, 4.3, 10.a, 10.f, 11.1 and 11.4. Changes there are only the ones the objections above asked for:
- 10.f step 3 adds the `allow-bash: false` arm (WG-O4).
- 11.4 adds the free-tier, Console translation and 10.b security option points (WG-O1, WG-O4).
