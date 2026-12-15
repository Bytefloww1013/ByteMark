# Docs drift finder brief

Read the precomputed docs manifest at `<this-skill-dir>/scan-results/docs-manifest.ndjson` and compare every affected doc in the checkout against the PR diff and the current code in the working tree.

## What to look for

1. **Stale claims after this PR.** Flags, commands, env vars, file paths, API shapes, defaults, workflows, or behavioral statements in a doc that contradict code changed by this PR.
2. **Missing doc updates for new behavior.** New user-facing flags, labels, inputs, outputs, endpoints, or breaking behavior added by the PR when an existing doc explicitly enumerates that list.
3. **Internal doc contradictions.** Newly edited doc text that contradicts another section of the same doc or the repo's documented conventions.

## Reading order and evidence rules

- Start with docs that the PR edits directly and docs with exact `cites` matches, opening each file at the cited line numbers.
- Check docs that match only through `broad` references after exact matches, and only where the listed lines make a concrete claim the diff could invalidate.
- Copy every `doc.quote` and `code.quote` verbatim from the repository file starting at the exact 1-based `line` number.
- In the finding's `evidence` array, write each quote as `path:line: quote`, with the doc entry first and the code entry second. The harness sends only findings on `.md` or `.mdx` files that carry drift evidence to the refuter.
- A finding about a bug in a Markdown file, such as `SKILL.md` or a workflow doc, is not doc drift. Report it without drift `evidence`.
- Never quote from memory; `quote_check.py` drops any mismatch.
- Skip style nitpicks that do not affect factual accuracy.
- Classify each finding's severity honestly:
  - `high`: Wrong command, flag, security rule, or default that causes users or CI to fail.
  - `medium`: Stale behavior description, missing new option in an authoritative reference table, or broken file link.
  - `low`: Minor outdated detail with low practical impact.
