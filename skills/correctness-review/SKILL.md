---
api: 1
name: correctness-review
description: Default fallback PR review checking correctness, edge cases, regressions, security hygiene, and verification for unlabeled or chore/CI/test PRs.
---

# General correctness review

Fallback review skill when a PR has no specialized workflow label. Keep the review concise, high-signal, and grounded in diff evidence.

## Steps

1. Inspect `git diff --stat origin/<base_ref>...HEAD` and read every changed hunk (or prioritize logic, config, CI, and contract files on large diffs).
2. Check for real defects: broken control flow, unhandled errors, bad shell quoting or unguarded commands, leaked secrets or unsafe permissions, broken CI/build wiring, and missing edge cases.
3. Read the precomputed `blast-radius` scan (`scan-results/blast-scan.ndjson`) to spot any unexpected downstream caller or contract impact.
4. Confirm repo checks/tests cover the change; drop style-only nitpicks with no behavioral impact.
