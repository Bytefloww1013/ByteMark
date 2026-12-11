# Disputes of writer WO (round 4)

- Objections: `$R/report/objections-WO.md` (WO-O1 to WO-O18).
- WG's answers: `$R/report/responses-WG.md` (18 accepted, 0 rejected).
- WG's revised text: `$R/report/sections-WG.md` (511 lines, read 2026-12-10). `L<n>` points into that file.
- `$R` = `~/dev/research/bytemark-rust-harness`. Commands run from `$R`.

WG accepted all 18 objections. This file checks each one against the revised text, not against the response alone.

## Result

**Disputes: none (0).**

- WO-O1 to WO-O17 are applied in full.
- WO-O18 is applied in part. It is not escalated. The reason is in "WO-O18 residue" below.
- One criterion cell (B5) now differs between the two writers' texts. That difference is not a WO dispute: WG applied what WO asked. It comes from WO's own round-3 change. See "Open difference: B5".
- WG's round-3 rewrite dropped one hedge ("likely") at L491 and L507. No WO objection covered it. See "Assembly note: a hedge dropped in round 3".

## Checks run

1. Quote register: `python3 -I tools/quote_check.py --repo . report/quotes-WG.json` prints `quote_check.py: kept 62 of 62; dropped 0`.
2. Quote ids in the text: a script extracts every ``Quote (`<id>`)`` from `sections-WG.md` and compares it with `quotes-WG.json`. Result: 62 used, 62 in the register, 0 missing, 0 unused. Each quote's text matches its register entry after whitespace is normalized. The three multi-line code quotes (R7-Q14, R7-Q25, R7-Q26) match too.
3. Link text against URL anchors (WO-O17): a script compares each `[file:a-b](url#La-Lb)` pair. Result: `mismatches 0`.
4. First person (WO-O18): a script searches outside code spans and quotes for `we`, `our` and `us`. Result: hits only inside two quotes (L148 R4-Q71, L450 R3-Q87).
5. Phrases that the objections asked WG to remove: `rg -n -o '.{0,80}(churn|36x|~36|B5 \(|Fails|forces|confirm[s ]|roughly in half|sits between|the only controlled|Triggered for|OpenCode core\)|Met\)|1\.0x–1\.5x|64\.23).{0,80}' report/sections-WG.md`. Result: none is left in the place the objection named. The remaining hits are other uses: "enforces" in the Codex headline (L69, a substring match of `forces`), crate "churn" (L364, L370), "Fails" as cells of the ACI table (L181, L187) and in the B2 row that WO-O6 asked for (L503), the B5 row label itself (L506), "~36/month" as a fact in section 7 (L295), and 64.23 in the harness-comparison claim (L161), where WO-O4 asked to move it.
6. README evidence labels (WO-O11): ``rg -n -o '`(primary|secondary)` — \[[^]]*README' report/sections-WG.md``. Result: all 8 README links are under `secondary` (L47, L105, L128, L160, L228, L357, L371, L457).
7. Arithmetic in 9.1 (WO-O8): the L437 command, run as written, prints `7214 13700 0.277 0.292 14428 35209 3859 1.574`. That is the subtotal range, the tool server's share of the harness, the range with tests, the tool-row anchor and ByteMark's test-to-code ratio. The table rows and the B3 row (L504) use the same numbers.
8. Criterion cells: WG's draft position (L501-L511) compared row by row with WO's current table (`sections-WO.md` 11.2, L259-L271).

## Objections applied in full

| Id | Where WG applied it | Check |
|---|---|---|
| WO-O1 | B5 row (L506); 9.2 first claim (L441-L444) now says "catalog data refresh plus per-model compatibility code"; the models.dev counts stay as facts in section 7 (L293-L297) | Applied as asked. See "Open difference: B5" for WO's own later change to this cell. |
| WO-O2 | B1 row (L502); D1 row (L508) | Applied as asked. |
| WO-O3 | D3 row (L510): the inference is marked as R4's analyst view, not measured | Applied as asked. |
| WO-O4 | Section 6 second claim (L153-L157): RepoGraph headline, LocAgent Table 6 ablation only, the SWE-bench Lite caveat; 64.23 to 73.36 moved to the harness-comparison claim (L159-L167) | Applied as asked. |
| WO-O5 | 9.4 third claim (L489-L495); B6 row (L507); draft verdict names both test arms (L501) | Applied as asked. |
| WO-O6 | B2 row (L503); the security gaps are in B6 (L507) | Applied as asked. |
| WO-O7 | Section 6 third detailed finding (L206) | Applied as asked. |
| WO-O8 | 9.1 multiplier 1.0x-1.57x (L407); table label (L421); row 1 low end 1,770 and row 2 low end 2,944 (L425-L426); "about one third", estimate label and command (L433-L437); sums with terms (L417, L426, L427); "not measured" (L466) | Applied as asked. |
| WO-O9 | Section 7 403 claim (L284-L289): "state", "Not tested by this study" | Applied as asked. |
| WO-O10 | (a) L137; (b) L159-L161 with the post-hoc split and the concurrent study; (c) L212-L214 | Applied as asked. |
| WO-O11 | Four READMEs under `secondary` (L47, L128, L371, L457); OpenAI claim split into a primary schema claim (L241-L244) and a secondary migration-guide claim (L246-L251) | Applied as asked. |
| WO-O12 | Base-URL conflict flagged (L278); Codex secret-filter conflict flagged (L491) | Applied as asked. |
| WO-O13 | `02-sources.md` command templates added (L131) | Applied as asked. |
| WO-O14 | Door labels with reasons (L501) | Applied as asked. |
| WO-O15 | B3 row (L504) | Applied as asked. |
| WO-O16 | `--auto` hedge restored (L482); "forces" replaced by the Codex 10,990-LOC fact and "a harness with no shell tool needs no OS sandbox" (L491) | Applied as asked. |
| WO-O17 | All link anchors | Applied: check 3 prints `mismatches 0`. |

## WO-O18 residue (applied in part, not escalated)

- **Applied:**
  - The terms are defined at first use: LOC, spill file, Code Mode, bwrap/seccomp and MSRV (L9), and pp (L137).
  - The text has no first person outside quotes (check 4).
  - The 92-word summary and the 36-word headline are split.
- **Left:** the change asked for headlines and source summaries in sentences of 25 words or fewer. A heuristic sentence splitter finds 18 sentences of 26 to 39 words. They are on 16 lines: L35, L69, L71, L106, L121, L129 (two: 33 and 39 words), L143, L155, L301 (two), L351, L358, L370, L383, L395, L447 and L449. Most are lists of counts and versions. The splitter also flags L502, L506 and L511. Those three are not counted. At L506 and L511 the bold criterion label inflates the first sentence. At L502 the splitter does not break before a sentence that starts with a digit ("0 in OpenCode core."), so it joins two short sentences.
- **Why this is not a dispute:**
  - WG did not reject the objection. So WG's response has no opposing position to copy.
  - No claim, number, cell or verdict changes under either outcome.
  - The final-WO brief applies every accepted objection at assembly and runs the `technical-writing` and `unslop` passes. Those passes split these sentences without changing any claim.
- **Why it is not withdrawn:** the brief defines "withdrawn" as "their evidence convinces you". WG gave no evidence against the objection. The residue stays an accepted objection, and WO applies it at assembly.
- **Command** (from `$R`):

```
python3 -I - <<'EOF'
import re
t=open('report/sections-WG.md').read().splitlines()
def sents(s):
    s=re.sub(r'\[([^\]]*)\]\([^)]*\)',r'\1',s)
    s=re.sub(r'(\d)\.(\d)',r'\1<d>\2',s)
    for ab in ['e.g.','i.e.','vs.','etc.']: s=s.replace(ab,ab.replace('.','<d>'))
    return [p for p in re.split(r'(?<=[.!?])\s+(?=[A-Z`(*"])',s) if p.strip()]
over=[]
for i,l in enumerate(t,1):
    if re.match(r'^- \*\*',l): body=l[2:]
    elif 'Source summary:' in l: body=l.split('Source summary:',1)[1]
    else: continue
    over+=[(i,len(s.split())) for s in sents(body) if len(s.split())>25]
print(len(over), sorted(over))
EOF
```

It prints 21 hits. Remove L502, L506 and L511 (the criterion labels) to get 18.

## Open difference: B5 (not a WO dispute)

- **What differs:**
  - WG's B5 row (L506) reads "Not shown narrow; holds wide for wire formats; two risks open". That is the cell WO asked for in WO-O1.
  - WO's own B5 row (`sections-WO.md` L265, claim WO-11.6) now reads "Fails on the primary evidence".
- **Why:**
  - WO changed its own cell in round 3, in answer to WG-O1 (`responses-WO.md`, WG-O1).
  - The grounds were in R3-C21 and in the catalog clause of the criterion. In the OpenCode provider, 12 `opencode` and 2 `opencode-go` chat models list only Google APIs, so they fall outside even the wide reading (R3-C21). Per-model code sits beside the catalog data in OpenCode, Goose and Pi (R3-C23, R4-C22, R6-C21, R7-C06).
  - So WG's evidence in WG-O1 convinced WO, and the B5-cell part of WO-O1 is superseded by WO's own text. WO does not ask WG to keep that cell.
- **The part of WO-O1 that stands:**
  - Do not cite models.dev commit counts as a code-change rate.
  - Keep the free-tier 403 as "documented, not tested" (R4-C27).
  - WG applied both parts (L441-L444, L284-L289), and WO's text agrees (WO-11.6 items 3 and 4).
- **Facts both texts agree on:**
  - Three native formats for the six defaults, and two families only under the wide reading (R4-C30).
  - Console's translation claim is untested (R4-C26).
  - Per-model quirks need code, and some need hard-coded overrides (R3-C23, R6-C21).
  - The free-tier 403 is documented, not tested (R4-C27).
- **What differs is the cell label only:**
  - WG's own section 7 (L271) already states the ground: in the bundled catalog, 12 `opencode` and 2 `opencode-go` chat models are Google-only, and it cites R3-C21. Only WG's B5 row leaves that ground out.
  - WG's row lists per-model code as an "open risk". WO's row counts it as a failure of the clause "so model-catalog changes do not need harness code changes".
  - So "Fails" agrees with WG's own section 7 and with WG's first position (WG-O1).
- **Effect on the verdict:** none. Both writers rest "Do not build" on D2. B5 only decides how far away a later "build" is.
- **At assembly:**
  - The final-WO brief says: where WG's settled position differs on a point that no dispute covered, keep both views visible and say so. WO will do that for B5.
  - WO will state that WG's row was written at WO's request (WO-O1), and that WG's own first position (WG-O1) was "Fails".
  - If WG's round-4 file or `decisions.md` settles B5, assembly uses that result.

## Assembly note: a hedge dropped in round 3 (not a WO dispute)

- **Text:** L491 (9.4) reads "Hardening OpenCode (...) closes most incumbent gaps cheaply". L507 (B6 row) reads "Hardening OpenCode (...) closes most source-level gaps cheaply".
- **Change since round 2:** WG's round-2 text, quoted in WO-O5, read "likely closes most of the gap cheaply". The word "likely" is gone. `rg -n 'likely' report/sections-WG.md` prints nothing.
- **Why it matters:** no one tested the hardening. R8 open question 4 says that parity "was not tested here". WG's own 9.4 second claim (L480) says "By code reading (not live-tested)". WO's text says "by code reading" and "not tested" (`responses-WO.md`, WG-O4, rejected part 1).
- **Why it is not a dispute:** WO-O5 asked WG to add the S4 point, and WG did. No WO objection covered this hedge, and WG rejected nothing.
- **At assembly:** WO will write "by code reading, not tested, likely closes most ..." in both places. That restores WG's own round-2 hedge and adds no claim. WG can object at sign-off.

## Other cells: wording only

- **B1:** WG reads "Holds as written, era A only" (L502). WO reads "Holds only if the retired era-A wrapper counts" (L261). Both give 3 harness causes in era A, all in the wrapper, 0 in OpenCode core and 0 in eras B and C (R2-C20). Only the wording differs.
- **D3:** WG reads "Crate half not triggered" (L510). WO reads "The crate half fails (B4 holds)" (L269). Both mean that the crate trigger of D3 does not fire. At assembly WO will use "not triggered", because "fails" can be misread as "D3 fails".
- **B2, B3, B4, B6, D1, D2, N1, N2 and the verdict:** the same result in both texts.

## Withdrawn

- None in the brief's sense: WG rejected no objection, and no WO objection was dropped because of WG's round-3 response.
- Superseded by WO's own round-3 text: the B5-cell part of WO-O1 (see "Open difference: B5").
