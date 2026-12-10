![ByteMark Automated PR Review](assets/bytemark-banner.jpg)

# ByteMark

A self-contained, Bash-first GitHub Action powered by OpenCode that reads provider API keys from GitHub Secrets, routes each PR to a workflow of bundled skills and agents based on linked issue labels, computes a **Merge Risk (1 to 5)** score anchored by Blast Radius, and adjusts re-reviews based on prior review severity.

## Features

- **Bundled skills, agents, and workflows.** No external skills repository clone required at runtime. Each release pins runner scripts, skills, agents, and workflow definitions together.
- **Pure-Bash runtime.** Uses `bash`, `jq`, `awk`, `git`, and `gh` with no Python dependency.
- **Label-driven workflow routing.** Queries the PR's closing issues via GraphQL `closingIssuesReferences`, combines issue and PR labels, and falls back to Conventional Commit PR titles.
- **Door labels.** First-class support for `one-way-door` and `two-way-door` labels across all workflows and the Merge Risk rubric.
- **Merge Risk from 1 to 5.** Combines Blast Radius reach and proof level, finding severity, reversibility, test verification, and scope alignment. Fails commit status and requests changes at `merge_risk >= fail-on-risk` (`4` by default).
- **Severity-driven re-reviews.** Persists review state in a hidden HTML comment on the PR review so follow-up commits automatically choose between full re-review, delta re-review, and quick re-review.
- **Isolated execution.** Runs OpenCode inside an ephemeral `$RUNNER_TEMP` home with write/edit tools denied and GitHub write tokens removed from the agent environment.

## Quick start

```yaml
name: ByteMark PR review

on:
  pull_request:
    types: [opened, reopened, synchronize, ready_for_review]

permissions: {}

jobs:
  review:
    runs-on: ubuntu-latest
    concurrency:
      group: bytemark-${{ github.repository }}-${{ github.event.pull_request.number }}
      cancel-in-progress: true
    permissions:
      contents: read
      issues: read
      pull-requests: write
      statuses: write
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
          persist-credentials: false

      - uses: Bytefloww1013/ByteMark@v1
        env:
          ANTHROPIC_API_KEY: ${{ secrets.ANTHROPIC_API_KEY }}
          OPENCODE_API_KEY: ${{ secrets.OPENCODE_API_KEY }}
          # Optional extra providers:
          # OPENAI_API_KEY: ${{ secrets.OPENAI_API_KEY }}
          # GEMINI_API_KEY: ${{ secrets.GEMINI_API_KEY }}
        with:
          fail-on-risk: "4"
          status-context: "bytemark/review"
```

## Built-in workflows

| Workflow | Issue / PR labels | Title types | Agent | Skills | Model tier |
| --- | --- | --- | --- | --- | --- |
| `architecture` | `architecture`, `arch`, `breaking-change`, `migration`, `one-way-door` | none | `arch-reviewer` | `architecture-review`, `blast-radius`, `merge-risk` | `critical` |
| `bug` | `bug`, `bugfix`, `hotfix`, `defect` | `fix` | `bug-reviewer` | `bug-design-review`, `blast-radius`, `merge-risk` | `default` |
| `performance` | `performance`, `perf`, `optimization` | `perf` | `perf-reviewer` | `performance-review`, `blast-radius`, `merge-risk` | `default` |
| `feature` | `feature`, `enhancement`, `feat` | `feat` | `feature-reviewer` | `feature-review`, `blast-radius`, `merge-risk` | `default` |
| `refactor` | `refactor`, `cleanup`, `tech-debt` | `refactor` | `refactor-reviewer` | `refactor-review`, `blast-radius`, `merge-risk` | `default` |
| `docs` | `docs`, `documentation` | `docs` | `docs-reviewer` + `docs-refuter` | `docs-drift-review`, `merge-risk` | `light` |
| `default` | fallback when none match | `chore`, `ci`, `test` | `general-reviewer` | `correctness-review`, `blast-radius`, `merge-risk` | `default` |

When multiple workflow labels match on the same PR or its closing issues, the highest-priority workflow picks the primary agent and all matched workflows contribute their skills. Whenever a code PR modifies files referenced by tracked Markdown docs, `docs-drift-review` is automatically added to catch documentation drift.

### Door labels: `one-way-door` and `two-way-door`

- **`one-way-door`** marks an issue or PR that is hard or impossible to reverse. It escalates to the `critical` model tier, overlays `architecture-review` and `blast-radius`, requires a full re-review on follow-up commits, and enforces a Merge Risk floor of `4` whenever the Blast Radius safety fact is unproven.
- **`two-way-door`** marks a reversible change. It keeps the standard model tier and signals high reversibility in the Merge Risk rubric so clean, well-tested changes score `1` or `2`.

## Merge Risk scale (1 to 5)

| Score | Level | Default behavior |
| --- | --- | --- |
| `1` | Trivial | Comment, status `success` |
| `2` | Low | Comment, status `success` |
| `3` | Moderate | Comment with checklist, status `success` |
| `4` | High | `REQUEST_CHANGES`, status `failure` |
| `5` | Critical | `REQUEST_CHANGES`, status `failure` |

Deterministic guardrails in `scripts/run-opencode.sh` enforce:
- Any confirmed `critical` finding forces Merge Risk `5`.
- Any confirmed `high` finding forces Merge Risk at least `4`.
- Any `one-way-door` change with an unproven Blast Radius safety fact forces Merge Risk at least `4`.

## Severity-driven re-reviews

Each published PR review embeds a hidden `<!-- bytemark-state: {...} -->` JSON block containing the reviewed SHA, Merge Risk, max severity, and open findings. On `synchronize` pushes:

- Prior Merge Risk `4` to `5`, `high`/`critical` findings, or `one-way-door`: runs `full-rereview` over `origin/<base>...HEAD` and checks every open finding.
- Prior Merge Risk `3` or `medium` findings: runs `delta-rereview` over `<prev_sha>..HEAD` plus verification of prior medium findings.
- Prior Merge Risk `1` to `2` with `low`/`none` findings: runs `quick-rereview` on `<prev_sha>..HEAD` on the light tier, or skips when `skip-clean-rereview: "true"`.

## Per-repo customization

Add an optional `.github/bytemark.json` in a target repository to extend or override workflows without modifying the action:

```json
{
  "workflows": {
    "feature": {
      "labels": ["feature", "enhancement", "product"],
      "skills": ["feature-review", "blast-radius"]
    }
  }
}
```

You can also pass `extra-skills`, `extra-skills-dir`, `extra-agents-dir`, `opencode-config-file`, `custom-prompt`, `workflow`, `agent`, `model`, `bot-name`, `bot-avatar-url`, and `post-inline-comments` directly via `with:` inputs in `action.yml`.

## Model tiers and reasoning effort

Each tier tries its models in order. ByteMark skips a model when its provider key is missing and moves to the next model when a run fails.

| Input | Default | Tried by |
| --- | --- | --- |
| `critical-model` | `anthropic/claude-opus-5-5#high` | critical |
| `default-model` | `anthropic/claude-sonnet-5-5#high` | default, light (third) |
| `light-model` | `opencode-go/muse-ember-1.1-free#max` | light |
| `critical-fallback-model` | `opencode-go/glm-5.3#max` | critical |
| `default-fallback-model` | `opencode-go/muse-spark-1.3-contributor#xhigh` | all tiers |
| `last-fallback-model` | `opencode/deepseek-v4.1-flash-free#max` | all tiers |

The text after `#` sets the reasoning effort (OpenCode calls it the model variant). Leave it out to use the provider's default effort. A model accepts only the variants that the OpenCode catalog lists for it. For example, `opencode-go/glm-5.3` takes `low`, `high` and `max` but not `xhigh`. OpenCode rejects an unlisted variant with `Variant unavailable`, and ByteMark then moves to the next model.

## Bot identity and avatar

- By default, ByteMark posts with `GITHUB_TOKEN` and renders the ByteMark logo (`assets/bytemark-avatar.jpg`) beside `ByteMark bot` in every review heading.
- GitHub does not allow overriding the `github-actions[bot]` author name or GitHub sidebar avatar for `GITHUB_TOKEN`. To post natively as **ByteMark bot** with `assets/bytemark-avatar.jpg` as the GitHub avatar:
  1. Create a GitHub App named `ByteMark bot` with **Contents (read)**, **Issues (read)**, **Pull requests (write)**, and **Commit statuses (write)** permissions, and upload `assets/bytemark-avatar.jpg` as its avatar.
  2. Install the App on your target repositories and save its App ID and private key as repository or organization secrets.
  3. Pass them to `Bytefloww1013/ByteMark@v1`:

```yaml
- uses: Bytefloww1013/ByteMark@v1
  with:
    github-app-id: ${{ secrets.BYTEMARK_APP_ID }}
    github-app-private-key: ${{ secrets.BYTEMARK_APP_PRIVATE_KEY }}
```

## Review style and inline comments

- Reviews use ASD-STE100 writing rules: active voice, short sentences, plain words (jargon only when necessary), concrete action items, and a compact five-dimension score summary.
- When `post-inline-comments` is `true` (default), confirmed findings whose `file` and `line` fall on changed PR lines are also attached as inline diff comments. If GitHub rejects an inline comment mapping, the action retries as a body-only review.

## Local verification

```bash
bash tests/run-all.sh
```
