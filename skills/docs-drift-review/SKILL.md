---
name: docs-drift-review
description: Catch documentation drift on a PR when code or docs change, using pure-Bash bundling, word-for-word quote verification, and an independent refuter pass.
---

# Documentation drift review (PR-adapted)

Verify documentation claims against the code they describe, with special focus on **catching drift whenever new code changes are added**. Only verified drift that survives both exact quote verification and an independent refutation check reaches the final PR review.

## Steps

1. Run the bundled pure-Bash doc bundler from the repository root:

   ```bash
   SCRATCH="$(mktemp -d)"
   bash "<this-skill-dir>/scripts/docs-bundle.sh" --repo . --base "origin/<base_ref>" > "${SCRATCH}/bundle.json"
   ```

   Inspect `${SCRATCH}/bundle.json`. It lists:
   - Every doc directly edited in the PR.
   - Every existing doc that references a file modified by the PR (via YAML frontmatter `sources:`, inline backticked repo paths, or Markdown links).
   - Repo doc conventions (`AGENTS.md`, `CLAUDE.md`, `docs/README.md`, `docs/directives/writing-docs.md`) when present.

   If `docs` in the bundle is empty, note "No affected documentation files found for this PR" under Cleared and stop this skill cleanly.

2. Check repo doc/lint checks first (for example `scripts/verify.sh` or documented doc validators in `AGENTS.md`). Report a failing repo check once as its own output rather than duplicating it manually.

3. **Finder pass.** Read `<this-skill-dir>/references/finder.md` and inspect each doc in `bundle.json` alongside its changed source files and `git diff origin/<base_ref>...HEAD`.
   Write candidate drift items to `${SCRATCH}/candidates.json` as a JSON array where each item has exact quotes copied verbatim from the files:

   ```json
   [
     {
       "doc": { "file": "docs/example.md", "line": 14, "quote": "exact text from doc" },
       "code": { "file": "src/example.ts", "line": 42, "quote": "exact text from code" },
       "severity": "medium",
       "cause": "stale-after-pr | wrong-on-base | missing-update",
       "why": "Concise explanation of the contradiction"
     }
   ]
   ```

4. **Word-for-word quote check (Bash).** Drop any candidate whose quotes do not match the actual repository files:

   ```bash
   bash "<this-skill-dir>/scripts/quote-check.sh" --repo . "${SCRATCH}/candidates.json" > "${SCRATCH}/quoted.json"
   ```

   Keep the stderr summary (`kept N of M; dropped K`) for your report. Never manually re-add a dropped item without fixing the exact quote and re-running `quote-check.sh`.

5. **Independent refuter pass.** If `${SCRATCH}/quoted.json` is non-empty, delegate to the `docs-refuter` subagent (or run a clean second pass if subagent delegation is unavailable, and state that explicitly in the report). Give the refuter `<this-skill-dir>/references/refuter.md` and ONLY the `doc` and `code` quotes and file/line locations from `${SCRATCH}/quoted.json`. Never pass the finder's `why` rationale.
   Drop every candidate the refuter disproves with another supported code path or valid reading.

6. **Report only surviving drift.** Include the one-line summary (`docs-drift-review: <docs> docs checked, <raised> candidates, <quote_dropped> dropped by quote check, <refuted> refuted, <upheld> upheld`) and include every upheld item in the PR review findings with exact `file:line` citations.
