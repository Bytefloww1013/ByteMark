---
api: 1
name: docs-drift-review
description: Catch documentation drift on a PR when code or docs change, using a precomputed docs manifest, word-for-word quote verification, and an independent refuter pass.
---

# Documentation drift review (PR-adapted)

Verify documentation claims against the code they describe, with focus on catching drift whenever code changes. Only verified drift that survives both exact quote verification and an independent refuter check reaches the final PR review.

## Steps

1. Read the docs manifest that ByteMark wrote before you started:

   `<this-skill-dir>/scan-results/docs-manifest.ndjson`

   Each line is one JSON object. Line 1 is the ByteMark header with the scan's grade.
   A `doc` line names an affected doc with its byte size, line count, and whether the PR edits it directly. Its `cites` field lists each changed source file the doc names, with the line numbers where it names it. Its `broad` field lists folder or pattern references that cover changed files, with their line numbers. A `convention` line names a repository doc-convention file. A `base_fallback` line appears when the base ref did not resolve and the scan ran on `HEAD~1..HEAD` instead. The manifest has no doc text.
   Read each affected doc from the checkout, starting at the `cites` lines. Check a doc that has only `broad` references after the others, and only where those lines make a claim the diff could change.
   - Grade `complete` and no `doc` line: note "No affected documentation files found for this PR" under Cleared and stop.
   - Grade `partial`: review the listed docs and add `"docs manifest partial"` to `not_checked`.
   - Grade `failed`: check only the docs that the PR edits and add `"docs manifest failed"` to `not_checked`.

2. Check repo doc or lint checks first (for example `scripts/verify.sh` or documented doc validators in `AGENTS.md`). Report a failing repo check once as its own output rather than duplicating it manually.

3. **Finder pass.** Read `<this-skill-dir>/references/finder.md` and inspect each affected doc from the checkout alongside its changed source files and `git diff origin/<base_ref>...HEAD`.
   Prepare candidate drift items as a JSON array where each item has exact quotes copied verbatim from the repository files:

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

4. **Word-for-word quote check.** Drop any candidate whose quotes do not match the repository files by piping candidates to `quote_check.py` on stdin:

   ```bash
   python3 -I "<this-skill-dir>/scripts/quote_check.py" --repo . <<'CANDIDATES'
   [ { "doc": {"file": "docs/example.md", "line": 14, "quote": "..."}, "code": {"file": "src/example.ts", "line": 42, "quote": "..."} } ]
   CANDIDATES
   ```

   `quote_check.py` prints one compact JSON line per kept candidate, one `{"dropped": <index>, "reason": "..."}` line per dropped candidate, and a final `{"summary": {"total": N, "kept": K, "dropped": D}}` line.
   Keep the summary counts for your report. Never re-add a dropped item without fixing the exact quote and re-running `quote_check.py`.

5. **Independent refuter pass.** If any candidates survived `quote_check.py`, delegate to the `docs-refuter` subagent (or run a clean second pass if subagent delegation is unavailable, and state that explicitly in the report). Give the refuter `<this-skill-dir>/references/refuter.md` and ONLY the kept `doc` and `code` quotes and file/line locations. Never pass the finder's `why` rationale.
   Drop every candidate the refuter disproves with another supported code path or valid reading.

6. **Report only surviving drift.** Include the one-line summary (`docs-drift-review: <docs> docs checked, <raised> candidates, <quote_dropped> dropped by quote check, <refuted> refuted, <upheld> upheld`) and include every upheld item in the PR review findings with exact `file:line` citations.
