---
api: 1
name: bug-design-review
description: Review a bug-fix PR for root-cause correctness, software design quality, likely bug hotspots in the diff, and downstream risks exposed by Blast Radius.
---

# Bug and software design review

Review bug-fix PRs by checking whether the fix addresses the root cause cleanly, hunting for likely bug locations inside the diff, and auditing every downstream area exposed by `blast-radius`.

## Steps

1. Read the precomputed bug hotspot scan and Blast Radius scan that ByteMark wrote before you started:

   - `<this-skill-dir>/scan-results/bug-hotspot-scan.ndjson`
   - `<skills-dir>/blast-radius/scan-results/blast-scan.ndjson`

   Each file holds one JSON object per line, with the ByteMark header on line 1. `bug-hotspot-scan.ndjson` lists `summary` (`code_files`, `test_files`, `tests_modified`), `error_path`, `concurrency`, `state_mutation`, `boundary_op`, and `high_churn_file` records, plus a `base_fallback` line if the base ref did not resolve and the scan ran on `HEAD~1..HEAD`.
   - Grade `partial`: review the listed records and add `"bug hotspot scan partial"` to `not_checked`.
   - Grade `failed`: inspect the diff directly and add `"bug hotspot scan failed"` to `not_checked`.

2. **Root cause versus symptom patch.**
   - Trace the reported failure back to the first place invalid state enters or an invariant breaks.
   - Flag defensive guards that silently hide invalid internal state instead of fixing the producer, unless the guarded state is genuinely valid at a system boundary.
   - Check whether the same bug pattern exists in sibling functions or callers surfaced in `blast-scan.ndjson`.

3. **Inspect likely bug hotspots in the diff.**
   - **Boundary and empty states:** off-by-one loops, empty lists/strings, zero/negative numbers, `null`/`undefined`, missing keys, Unicode/whitespace edge cases.
   - **Error and partial-failure paths:** early returns that skip cleanup, swallowed exceptions, stale state left behind after a failed write, non-idempotent retries.
   - **State transitions and ordering:** race conditions, async interleaving, stale closures, unguarded concurrent writes, mutation of shared objects.
   - **Boundary discipline and types:** unvalidated external input, unsafe casts/coercions, stringly-typed flags where illegal states can be represented.

4. **Regression test verification.**
   - Check whether the PR adds or updates a test that reproduces the exact failure mode.
   - Verify the test asserts observable behavior and would actually fail before the fix (not tautological mocks or weakened assertions).
   - Run the targeted test command if available to confirm it passes.

5. **Blast Radius spillover check.**
   - For every caller or consumer surfaced in `blast-scan.ndjson`, verify that the changed return value, error behavior, timing, or side effect does not break another code path that relied on the previous behavior.
