---
api: 1
name: merge-risk
description: Compute a calibrated Merge Risk score from 1 to 5 for every PR using Blast Radius, finding severity, reversibility (one-way-door vs two-way-door), verification strength, and scope alignment.
---

# Merge risk scoring (1 to 5)

Every pull request review ends with a single integer `merge_risk` from `1` to `5`, backed by a five-dimension `risk_breakdown`.

## Five scoring criteria (each rated 1 to 5)

1. **`blast_radius`** (anchored by the `blast-radius` skill):
   - `1`: Local change with no external callers or contract effects, or safety fact proven at step 4 to 5.
   - `2`: Narrow cross-module reach with safety fact proven or trivially verified at step 3 to 4.
   - `3`: Moderate cross-module reach or contract-adjacent change with safety fact only at step 2 to 3.
   - `4`: Wide cross-module, schema, wire-format, or system-wide reach with unproven safety fact or confirmed downstream hazard.
   - `5`: Unmitigated breaking change, data corruption path, or systemic failure mode.

2. **`finding_severity`**:
   - `1`: No confirmed findings (`none`).
   - `2`: Only `low` findings.
   - `3`: Confirmed `medium` finding(s).
   - `4`: Confirmed `high` finding(s).
   - `5`: Confirmed `critical` finding(s).

3. **`reversibility`** (incorporates `one-way-door` and `two-way-door` labels):
   - `1`: `two-way-door` or trivial isolated edit that reverts cleanly with `git revert`.
   - `2`: Easily reversible code change with minor state or config impact.
   - `3`: Moderately sticky change (shared config, cache keys, public helper signature).
   - `4`: `one-way-door` or hard-to-reverse change (DB migration, persistent data format, public API contract, auth/security boundary) with a clear mitigation/rollback plan.
   - `5`: Irreversible destructive migration, security exposure, or contract break with no safe rollback path.

4. **`verification`**:
   - `1`: Automated tests or verification commands ran and passed on the changed behavior, covering edge cases.
   - `2`: Existing checks cover the change well, minor edge cases untested.
   - `3`: Limited test coverage or tests could not be run in CI; manual verification advised.
   - `4`: Missing tests for risky logic, failing repo check, or weakened assertions without justification.
   - `5`: Confirmed broken behavior or tests explicitly bypassed/disabled to hide a failure.

5. **`scope_alignment`**:
   - `1`: Tightly scoped to the linked issue and referenced docs are in sync.
   - `2`: Minor supporting edits or minor doc lag.
   - `3`: Unexplained edits outside the linked issue or notable doc drift.
   - `4`: Significant unrelated changes mixed in, or undocumented breaking behavior.
   - `5`: Severe scope/spec mismatch or conflicting behavior against accepted ADRs.

## Overall Merge Risk rules

Start from the weighted synthesis of the five dimensions, with these hard floors:

- Any confirmed `critical` finding -> `merge_risk` MUST be `5` (`BLOCK`).
- Any confirmed `high` finding -> `merge_risk` MUST be at least `4` (`FIX_BEFORE_MERGE`).
- A `one-way-door` PR whose Blast Radius safety fact is unproven (`proven: false`) -> `merge_risk` MUST be at least `4` when the shell is on, and at least `3` when the shell is denied for the review.
- A `two-way-door` PR with no confirmed `medium`+ findings, local/clear Blast Radius, and passing checks should score `1` or `2`.

## Scale summary

- **1 (Trivial)**: Docs, chore, or isolated reversible change; no findings.
- **2 (Low)**: Scoped change, safety fact clear or proven, at most low-severity notes.
- **3 (Moderate)**: Medium findings, moderate blast radius, or unproven safety fact needing human attention.
- **4 (High)**: High finding, wide unproven blast radius, or sensitive `one-way-door` contract/migration risk.
- **5 (Critical)**: Critical bug, security flaw, data-loss risk, or broken invariant; blocks merge.
