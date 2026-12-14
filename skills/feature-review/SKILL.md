---
api: 1
name: feature-review
description: Review a feature PR for requirement coverage against the linked issue, API and domain design, behavioral test quality, Blast Radius, and documentation drift.
---

# Feature pull request review

Evaluate whether the feature delivers what the linked issue asks for cleanly, safely, and with maintainable boundaries.

## Steps

1. **Requirement and scope check.**
   - Compare the diff against the linked closing issue(s) and PR title.
   - Flag missing acceptance criteria, unrequested scope creep, or silent behavior changes to existing paths.
2. **Design and boundary discipline.**
   - Check new public APIs, CLI flags, schemas, and config formats for clarity, input validation at system boundaries, and sensible defaults.
   - Check that illegal states are prevented by types/validation rather than scattered downstream checks.
   - Flag unnecessary abstraction layers or duplicated business logic.
3. **Behavioral test quality.**
   - Verify tests cover happy path, key failure paths, and edge cases through observable behavior rather than brittle internal mocks.
   - Run the repo's test/verify command when available to verify the feature executes cleanly.
4. **Blast Radius and docs.**
   - Follow `blast-radius` to check downstream callers and prove the safety fact.
   - If `docs-drift-review` is active for this run, verify that user-facing docs match the new behavior.
