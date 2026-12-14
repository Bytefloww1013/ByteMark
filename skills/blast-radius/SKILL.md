---
api: 1
name: blast-radius
description: Find what a PR could break outside the diff and prove the key safety fact by running real code or tests. Supplies Blast Radius reach and proof level to Merge Risk.
---

# Blast radius for pull request reviews

Find what this PR can break outside the diff before it merges. Listing direct callers is only the starting point. Look for breakage that a plain symbol search misses: API JSON payloads, database columns, wire formats, config files, teardown timing, environment variables, and callers two or three hops downstream.

## Do not trust an unproven writeup

A blast-radius narrative sounds convincing whether it is true or false. Identify the one or two facts the change's safety depends on, push each fact as far down the proof scale as the CI environment allows, and state the exact step you reached.

### Proof scale

1. Claimed only. Worthless on its own.
2. Cited real code (`file:line` in this repo or installed dependency source).
3. Walked the failure path step by step and showed it cannot reach.
4. Executed real code, a test, or a small read-only repro command that fails loud if the assumption is wrong.
5. Verified end-to-end against the built artifact or running service.

## Steps

1. Read the precomputed Blast Radius scan that ByteMark wrote before you started:

   `<this-skill-dir>/scan-results/blast-scan.ndjson`

   Each line is one JSON object. Line 1 is the ByteMark header with the scan's grade. Subsequent lines carry `summary`, `contract_file`, `reference` (external callers outside the diff), and `symbol` records, plus a `base_fallback` line if the base ref did not resolve and the scan ran on `HEAD~1..HEAD`, and `scan-left-out` lines if any kind exceeded one read page.
   - Grade `partial`: review the listed records and add `"blast scan partial"` to `not_checked`.
   - Grade `failed`: inspect callers directly from the checkout and add `"blast scan failed"` to `not_checked`.

2. Read the diff and every external caller or contract consumer surfaced in `blast-scan.ndjson`. Look beyond symbol names: check JSON/SQL/schema contracts, CLI flags, env vars, event payloads, and cross-language readers.
3. Name the single key safety fact that makes the change safe (for example: "the removed field is no longer read by any server handler or migration, and older payloads ignore unknown keys").
4. Attempt to prove that safety fact at step 4 or 5 by running existing targeted tests or a read-only check command. Never edit repo files.
5. Classify reach:
   - `local`: confined to private implementation inside one file or module with no external contract change.
   - `cross-module`: affects callers or shared state in other modules within the repo.
   - `contract-or-data`: touches schemas, migrations, public APIs, CLI interfaces, wire formats, auth boundaries, or persisted state.
   - `system-wide`: changes build/deploy/runtime plumbing, shared middleware, global configuration, or cross-repo interfaces.
6. Door rule:
   - On a `one-way-door` PR, an unproven safety fact (proof step below 4 when runnable checks exist, or any unverified migration/rollback path) must be flagged clearly. It pushes Merge Risk to at least 4 when the shell is on, and to at least 3 when the shell is denied for the review.
   - On a `two-way-door` PR, if reach is `local` or `cross-module` with passing tests and no unverified contract break, record that clearly so Merge Risk stays low.

## What to include in your review

- **Safety fact** and exact proof step reached (1 to 5), with command output if you ran a test or check.
- **Confirmed downstream risks** with `file:line`, likelihood, and impact.
- **Cleared areas** that you inspected and verified safe.
- Populate the `blast_radius` object in `opencode-review-result` (`reach`, `safety_fact`, `proof_step`, `proven`).
