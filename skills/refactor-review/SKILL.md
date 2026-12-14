---
api: 1
name: refactor-review
description: Review a refactor PR for behavioral equivalence, legacy cleanup, reduced complexity, and preserved test invariants.
---

# Refactor pull request review

A refactor should simplify structure without silently altering behavior. Focus on catching accidental semantic changes, half-finished migrations, and weakened test coverage.

## Steps

1. **Behavioral equivalence check.**
   - Compare old and new execution paths line by line for edge cases: error types/exit codes, default values, ordering, null/empty handling, side effects, and logging/output formats.
   - Flag any silent behavior change that is not explicitly called out in the PR or linked issue.
2. **Caller migration and deletion.**
   - Check via `blast-radius` (`scan-results/blast-scan.ndjson`) that all callers moved to the new interface and dead legacy wrappers/helpers were deleted rather than left half-wired.
3. **Complexity and reader load.**
   - Confirm the refactor genuinely reduces indirection, mutable scope, or duplication rather than shuffling code into one-caller wrappers.
4. **Test integrity.**
   - Verify existing tests still protect the same behavioral invariants. Flag any test assertions that were relaxed or deleted to make the refactor pass without a sound justification.
