---
schema-version: 1
kind: playbooks
key: sliced-port-with-oracle.md
use-when: Port or rewrite ByteMark's action runtime, or a large part of it, in another language while keeping every action input, default, output and behavior.
managed-by: byte-stack/capture
content-sha256: 066fef404a2335b1c401244309b2e590bf1084e3e193a55c2a5c2859fd1368db
---

# Port the action runtime in slices against the old one

## Prerequisites

- An issue that lists each defect to fix, with a repro, and the behaviors the port must keep.
- The current runtime still runs, so it can act as the oracle until the last slice.
- A run folder under tmp/ (gitignored) for the brief, reports and gate scripts.

## Steps

1. Write tmp/<run>/brief.md: the invariants (no PR content in argv or environment strings, bounded result files, a scan never fails a step, token-free scan environment, caller scans never run, the finalizer closes the commit status), each defect with its repro, and every decision on a changed behavior.
2. Write a contract script that loads action.yml with PyYAML and compares every input, default and output against the base commit. Run it at every gate.
3. Slice A, the launcher and routing: build them in the new language beside the old code. Write a diff script that runs both on the same fixtures and lists each match and each difference. Every difference must be a listed defect fix.
4. Slice B, the scans: port each scan and diff it against the old scan in the same way. Run scans with python3 -I and a minimal environment. Add one repro script per defect.
5. Before you delete the old runtime, record the diff results at that commit. Diff scripts need the old code, so rerun them at that commit if parity must be checked again.
6. Slice C: point action.yml at the new runtime, delete the old runtime, update README and docs (including an upgrade section), and run CI on the oldest and newest supported Python.
7. Gate each slice yourself before you commit it: the implementer's report check, python3 -m unittest, python3 -m compileall, the contract script, the diff scripts and the defect repros.
8. Have models other than the implementer review the whole branch. Fix each finding with a test that fails first and passes after the fix, then re-review until a review is clean.
9. Run a live review: a bare local remote, a synthetic pull_request event, a fake gh first on PATH that logs argv and stdin, and a real OpenCode model on a doc larger than 131,072 bytes.
10. Run pr-erosion-check against the issue. Reject a finding that contradicts a decision in the brief only when a test proves that decision.
11. Run the home repo's scripts/public_scan.py on the diff and the PR body. Open the PR with a breaking-change title (type!:) for a new major version, and squash-merge it when CI and pr_review_status.py are green.
12. Release: create annotated tags vN.0.0 and vN on the merge commit, push them, and publish a GitHub release whose notes pass public_scan.py.

## Verification

- The contract script reports every action.yml input, default and output unchanged against the base commit.
- Before the old runtime is deleted, the diff scripts show only matches and listed defect fixes.
- Each defect repro fails at the base commit and passes on the branch.
- Tests and compileall pass in CI on the oldest and newest supported Python.
- The live run passes: the large doc is read, the stale line is found, the review is posted, and no doc text reaches gh arguments.
- Reverting a fix makes its test fail, and the last re-review is clean.

## Guardrails

- ByteMark is public: keep private repo names, private doc sizes and home paths out of code, fixtures, commits, PR text and release notes.
- Never drop an existing behavior silently. Record each changed behavior as a decision in the brief and cover it with a test.
- Use different models to implement and to review, so the reviews stay independent.
- Keep PR content out of command arguments and environment strings: Linux limits each one to 131,072 bytes.
