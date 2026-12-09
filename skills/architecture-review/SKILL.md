---
name: architecture-review
description: Check a PR for architecture erosion, boundary bypasses, contract breaks, ADR violations, scope drift, and one-way-door reversibility risks using pure-Bash scanning and hunk confirmation.
---

# Architecture review (PR-adapted)

Find structural damage in a PR before it merges. Bundled Bash scripts gather candidates; you confirm every candidate by reading the actual hunk and surrounding code. Only confirmed findings enter the review.

## Core rule

Every finding must quote the diff hunk (`file:line`) and name the structural principle, contract, or repo rule it breaks. Drop pattern matches that turn out benign when read in context.

## Steps

1. Run the bundled Bash erosion scanner from the repository root:

   ```bash
   bash "<this-skill-dir>/scripts/erosion-scan.sh" --repo . --base "origin/<base_ref>"
   ```

2. Run the repo's own fitness functions first if available (for example lint boundary rules, typecheck, schema check, or `scripts/verify.sh`). Report a failing repo check once as its own output rather than duplicating it manually.
3. Review every candidate flagged by `erosion-scan.sh`:
   - **Swallowed errors and broad catches.** Check what the caller does with the fallback value; hiding a failed write or invariant break is a finding.
   - **New lint/type suppressions.** Flag unexplained `@ts-ignore`, `@ts-expect-error`, `eslint-disable`, `noqa`, `#[allow(...)]`, or `//nolint` additions.
   - **Weakened or skipped tests.** Compare changed test assertions against the base branch and check whether the test would still catch the old bug.
   - **Boundary bypasses.** Flag imports reaching across module boundaries into private internals or closing new circular dependencies.
4. Perform the structural checks no script can automate:
   - **Cross-boundary connascence.** Check new calls, shared payloads, database tables, or magic constants between modules. Anything stronger than Name or Type across a module boundary is a finding.
   - **Contract evolution.** Flag removed/renamed fields, narrowed types, changed semantics under the same name, or destructive schema migrations lacking expand-and-contract safety.
   - **ADR and directive invariants.** Read every accepted ADR or `[judgment]` directive listed by `erosion-scan.sh` and verify the diff respects it.
   - **Duplication of business rules.** Search the repo for duplicated domain rules introduced by the PR.
   - **Scope against linked issue.** Confirm each touched code area serves the linked issue (excluding needed tests, exports, or doc updates).
5. **Door reversibility check.**
   - On `one-way-door` PRs, verify there is a safe rollback or forward-fix path and pair with `blast-radius` to prove the safety fact.
   - On `two-way-door` PRs, focus on structural invariants and real boundary violations rather than speculative future-proofing.

## Filter out non-findings

- Pre-existing issues on the base branch that this PR does not worsen.
- Pure style or naming preferences with no structural effect.
- Diff size by itself (size governs reading depth, never a finding).
- Unwritten architecture preferences that do not appear in an ADR, `ARCHITECTURE.md`, `AGENTS.md`, or `CLAUDE.md` (note those as questions under Not checked or notes).
