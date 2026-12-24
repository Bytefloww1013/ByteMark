![ByteMark Automated PR Review](assets/bytemark-banner.jpg)

# ByteMark

ByteMark is a self-contained GitHub Action powered by the harness, its Rust review engine, or by OpenCode with `engine: opencode`. The harness is the default from `v3.0.0`, and OpenCode is the `v2` default. ByteMark reads provider API keys from GitHub Secrets, routes each pull request to a workflow of bundled skills and agents based on linked issue labels, runs deterministic scans before the model starts, computes a **Merge Risk (1 to 5)** score anchored by Blast Radius, and adjusts re-reviews based on prior review severity.

## What ByteMark includes

- **Bundled skills, agents, and workflows.** Each release pins runner code, skills, agents, and workflow definitions together with no external skills checkout at runtime.
- **Python 3.10+ standard library runtime.** ByteMark runs on Python 3.10 or newer with zero third-party runtime packages and no `jq` dependency. If the runner lacks Python 3.10+, the action installs Python 3.12 with `actions/setup-python@v7`.
- **Label-driven workflow routing.** ByteMark queries closing issues via GraphQL `closingIssuesReferences`, merges issue and PR labels, and falls back to Conventional Commit PR titles.
- **Door labels.** First-class support for `one-way-door` and `two-way-door` labels across all workflows and the Merge Risk rubric.
- **Precomputed scans with visible scan grades.** ByteMark runs bundled scans before the review engine starts, bounds every result to one read page, and reports each scan grade directly in the review.
- **Merge Risk from 1 to 5.** Combines Blast Radius reach and proof level, finding severity, reversibility, test verification, and scope alignment. Fails commit status and requests changes when `merge_risk >= fail-on-risk` (`4` by default).
- **Severity-driven re-reviews.** Stores review state in a hidden HTML comment on the PR review so follow-up commits pick full re-review, delta re-review, or quick re-review automatically.
- **Isolated execution.** Under `engine: opencode`, ByteMark runs OpenCode inside an ephemeral `$RUNNER_TEMP` home with write, edit, question, and web tools denied, project config disabled, GitHub and runner tokens stripped, shell commands sandboxed with bubblewrap and their secrets scrubbed, and redacted run logs saved as artifacts.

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

      - uses: Bytefloww1013/ByteMark@v3
        env:
          ANTHROPIC_API_KEY: ${{ secrets.ANTHROPIC_API_KEY }}
          OPENCODE_API_KEY: ${{ secrets.OPENCODE_API_KEY }}
          # Optional extra providers:
          # OPENAI_API_KEY: ${{ secrets.OPENAI_API_KEY }}
          # Only with `engine: opencode`:
          # GEMINI_API_KEY: ${{ secrets.GEMINI_API_KEY }}
        with:
          fail-on-risk: "4"
          status-context: "bytemark/review"
```

## How review data moves

ByteMark keeps PR-sized content out of command arguments and environment strings so large documents, diffs, comments, and prompts never hit Linux `MAX_ARG_STRLEN` (128 KiB) or `ARG_MAX` limits.

- **Stdin and files only.** ByteMark sends GraphQL queries, review payloads, and commit statuses to `gh api --input -`. Under `engine: opencode`, it sends the review prompt to `opencode run` on stdin. It reads prior reviews and diffs as streams. Only short identifiers (file paths, git refs, numbers, and enums) cross process arguments.
- **Isolated Python invocation.** Every action step runs `python3 -I scripts/bytemark.py <command>` so PR workspace files and `PYTHON*` environment variables cannot shadow ByteMark modules.
- **Precomputed scans run by ByteMark.** Before the review engine starts, ByteMark runs every routed bundled scan in a token-free environment (no `GH_TOKEN`, `GITHUB_TOKEN`, or provider API keys), capped by `scan-timeout-seconds` (default `120`) and a 64 MiB raw output limit. Bundled scans run even when `allow-bash` is `false`.
- **One read page per scan result.** ByteMark writes each scan output to `<isolated-skills>/<skill>/scan-results/<scan>.ndjson` bounded to at most 2,000 lines, 51,200 bytes, and 2,000 characters per line. Line 1 is the ByteMark header with the scan grade and counts; any omitted records are counted in `scan-left-out` lines.
- **Docs manifest without doc text.** The `docs-drift-review` scan emits a manifest listing affected docs, exact changed-file line citations, and broad folder or glob matches, with no embedded doc text. The model reads docs from the checkout and verifies quotes by piping candidate JSON to `quote_check.py` on stdin.
- **Fallback visibility.** If a base ref does not resolve and `HEAD~1` does, bundled scans fall back to `HEAD~1..HEAD`, emit a `base_fallback` record explaining the range, and grade `partial`. If neither resolves, the scan exits non-zero and grades `failed`.

## Scan grades in the review

Each posted review includes a **Scans** row in the summary table showing how many bundled scans finished `complete`, `partial`, or `failed`. When any scan is `partial` or `failed`, or when the scan step did not finish, ByteMark adds a **Scan grades** block listing each non-complete scan, its record counts, and its sanitized reason.

ByteMark renders the **Scans** row and **Scan grades** block strictly from step outputs recorded before OpenCode ran, never from model output or files on disk. A failed or partial scan does not change the Merge Risk score.

## Built-in workflows

| Workflow | Issue or PR labels | Title types | Agent | Skills | Model tier |
| --- | --- | --- | --- | --- | --- |
| `architecture` | `architecture`, `arch`, `breaking-change`, `migration`, `one-way-door` | none | `arch-reviewer` | `architecture-review`, `blast-radius`, `merge-risk` | `critical` |
| `bug` | `bug`, `bugfix`, `hotfix`, `defect` | `fix` | `bug-reviewer` | `bug-design-review`, `blast-radius`, `merge-risk` | `default` |
| `performance` | `performance`, `perf`, `optimization` | `perf` | `perf-reviewer` | `performance-review`, `blast-radius`, `merge-risk` | `default` |
| `feature` | `feature`, `enhancement`, `feat` | `feat` | `feature-reviewer` | `feature-review`, `blast-radius`, `merge-risk` | `default` |
| `refactor` | `refactor`, `cleanup`, `tech-debt` | `refactor` | `refactor-reviewer` | `refactor-review`, `blast-radius`, `merge-risk` | `default` |
| `docs` | `docs`, `documentation` | `docs` | `docs-reviewer` + `docs-refuter` | `docs-drift-review`, `merge-risk` | `light` |
| `default` | fallback when none match | `chore`, `ci`, `test` | `general-reviewer` | `correctness-review`, `blast-radius`, `merge-risk` | `default` |

When multiple workflow labels match on the same PR or its closing issues, the highest-priority workflow picks the primary agent and every matched workflow contributes its skills. Whenever a code PR modifies files cited by tracked Markdown docs (exact path, folder prefix, or glob), ByteMark adds `docs-drift-review` automatically.

### Door labels: `one-way-door` and `two-way-door`

- **`one-way-door`** marks a change that is hard or impossible to reverse. It escalates to the `critical` model tier, overlays `architecture-review` and `blast-radius`, requires a full re-review on follow-up commits, and sets a Merge Risk floor for an unproven Blast Radius safety fact. The floor is `4` with the shell on and `3` with the shell denied. The shell is denied when the operator sets `allow-bash: "false"`, when repo config turns the shell off (harness reviews only), or when the shell sandbox cannot start.
- **`two-way-door`** marks a reversible change. It keeps the standard model tier and signals high reversibility in the Merge Risk rubric so clean, verified changes score `1` or `2`.

## Merge Risk scale (1 to 5)

| Score | Level | Default behavior |
| --- | --- | --- |
| `1` | Trivial | Comment, status `success` |
| `2` | Low | Comment, status `success` |
| `3` | Moderate | Comment with checklist, status `success` |
| `4` | High | `REQUEST_CHANGES`, status `failure` |
| `5` | Critical | `REQUEST_CHANGES`, status `failure` |

Deterministic guardrails in `bytemark/run_opencode.py` enforce these floors:

- Any confirmed `critical` finding forces Merge Risk `5`.
- Any confirmed `high` finding forces Merge Risk at least `4`.
- Any `one-way-door` change with an unproven Blast Radius safety fact forces Merge Risk at least `4` with the shell on. When the shell is denied (`allow-bash: "false"`, repo config turned it off, or the sandbox could not start), the floor is `3` and a guardrail note says that the proof could not run.

GitHub keeps an approval or a change request in force until the same author posts another one or someone dismisses it. A later comment does not end it. After ByteMark posts a review, it dismisses its own earlier approvals and change requests that the new score does not repeat. For example, a pull request that goes from Merge Risk `4` to `1` no longer shows "Changes requested" from ByteMark. The dismissal message links the new review.

- **Reviews it dismisses.** ByteMark dismisses only an approval or a change request that is older than the new review, has the same author, and ends with ByteMark's hidden review state. It leaves reviews from people and other bots alone.
- **Several ByteMark workflows.** If two workflows run ByteMark on one pull request with the same token, each one can dismiss the other's decision.
- **Late runs.** If the pull request got a newer push while the run was in progress, the run dismisses nothing. It posts a comment where it would have posted an approval. It still requests changes, unless ByteMark has already reviewed the newer push and its last review of that push does not request changes. In that case, the late review is also a comment.
- **Token permission.** `pull-requests: write`, which ByteMark already needs to post a review, is enough. The exception is a branch protection rule that restricts who can dismiss reviews: GitHub can then refuse the call.
- **Failures.** If a dismissal fails, ByteMark shows a warning with a link to the review, and the review result does not change. You can then dismiss that review by hand.

## Severity-driven re-reviews

Each published PR review embeds a hidden `<!-- bytemark-state: {...} -->` JSON block containing the reviewed SHA, Merge Risk, max severity, and open findings. ByteMark reads prior state only from PR reviews authored by a Bot or by an `OWNER`, `MEMBER`, or `COLLABORATOR`. Issue comments are ignored.

Only ByteMark's own review can skip or narrow the next one. The login that ByteMark's token posts as must have posted that review, and the review must end with the hidden block. ByteMark uses the latest review that meets both conditions. If there is prior state but no such review, ByteMark runs `full-rereview`. This has three effects:

- **Changed token identity.** If ByteMark starts to post under another login, for example a GitHub App instead of `github-actions[bot]`, the next run on each open pull request that ByteMark already reviewed is one full review.
- **Unknown login or author.** If ByteMark cannot read its own login or the author of a review that ends with the block, it shows a warning and reviews the whole pull request.
- **Shared login.** Every workflow in the repository that uses the default `GITHUB_TOKEN` posts as `github-actions[bot]`. If another of these workflows posts a review that ends with a copied or forged block, ByteMark accepts that block as its own. To prevent this, give ByteMark its own GitHub App token, as [Bot identity and avatar](#bot-identity-and-avatar) describes.

On `synchronize` pushes:

- Prior Merge Risk `4` to `5`, `high` or `critical` findings, or `one-way-door`: runs `full-rereview` over `origin/<base>...HEAD` and checks every open finding.
- Prior Merge Risk `3` or `medium` findings: runs `delta-rereview` over `<prev_sha>..HEAD` and verifies prior medium findings.
- Prior Merge Risk `1` to `2` with `low` or no findings: runs `quick-rereview` over `<prev_sha>..HEAD` on the `light` tier. When `skip-clean-rereview` is `"true"`, ByteMark skips the review instead, but only if the prior Merge Risk is below `fail-on-risk`.
- Prior state without a readable Merge Risk: runs `full-rereview`.

### What a skip does to the commit status and the job

When ByteMark skips a pull request because of its own earlier review, it calls no model and posts no review. It reports the stored verdict against the current `fail-on-risk` and `fail-job-on-risk`:

| `skip-code` | Commit status on the head commit | Job result |
| --- | --- | --- |
| `same-sha` | `failure` when the stored Merge Risk is at or above `fail-on-risk`, otherwise `success`. The description starts with "From the earlier review of this commit". | Fails when the status is `failure` and `fail-job-on-risk` is `"true"` |
| `clean-rereview` | `success`. The description starts with "Carried over from" and the reviewed commit. | Passes |
| `draft`, `fork`, `bot`, `untrusted-author` | None, because no verdict exists | Passes |

- **Re-runs.** If you re-run a job that failed because of Merge Risk, it fails again. To get a new review of the same commit, set `force-rereview` to `"true"`. ByteMark then runs `full-rereview`.
- **Lost statuses.** If the first run posted its review but could not set the final commit status, a re-run sets it.
- **Refused statuses.** If the token cannot write commit statuses, ByteMark shows a warning. The job result still follows the stored Merge Risk.
- **Links.** The status links to the pull request, not to the earlier review.
- **Outputs.** `merge-risk`, `max-severity`, `verdict`, and `review-url` stay empty, because the run produced no review.
- **Invalid threshold.** If `fail-on-risk` is not a whole number, the commit status is `error` and the job fails.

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

Each key under `workflows` names a workflow. If a new workflow has no `name`, or its `name` is blank or not a string, ByteMark uses its key as the name.

ByteMark reads this file, or the file that `repo-config-path` names, from the commit that the `repo-config-source` input selects:

- `base` (the default): ByteMark reads the pull request's base commit, so a pull request that edits the file is routed with the copy it merges into. The checkout must contain the base commit, as `fetch-depth: 0` in the quick start does. With the `actions/checkout` default of `fetch-depth: 1`, the checkout lacks the base commit, and ByteMark routes the run without repo config. It prints a warning that says to set `fetch-depth: 0`, and prints nothing when the checkout has no file at that path either. Under `engine: harness`, the job then fails, with or without that file, because the harness needs the base commit too.
- `head`: ByteMark reads the checked-out pull request, but only for a trusted author on a same-repo pull request. Any other pull request gets the base commit's copy and a warning in the job log. ByteMark always skips fork pull requests, and it reviews an untrusted author only under `allow-untrusted: true`, or under `allow-bots: true` when the author is a bot. The rule changes behavior only for those two opt-ins.

Under `head`, when the head copy and the base commit's copy differ, ByteMark prints one warning that names the top-level keys that differ, never their values. If the checkout does not contain the base commit, ByteMark skips the comparison and prints nothing.

Reading repo config from the base commit does not protect the workflow file. GitHub runs a `pull_request` workflow from the copy of the workflow file in the pull request's merge commit, so a same-repo author with write access can change the ByteMark step, `repo-config-source` included, in the pull request itself. To make such an edit need review before it merges, list `.github/workflows/` in CODEOWNERS and turn on the ruleset rule that requires review from code owners. That rule gates the merge, and the pull request's own run already uses its edited workflow file. In a private or internal repository, a push ruleset that restricts the `.github/workflows/**/*` path blocks the push itself.

This input has no effect under `engine: harness`. There ByteMark reads `repo-config-path` from the base commit, and it warns in the job log and the step summary when you set `repo-config-source: head`. The Action does not pass this input to the harness, whose own `repo-config-source` key is set in the file that `operator-config-file` names. A value other than `head`, `base`, or empty fails the route step. With `allow-repo-config: false`, ByteMark reads no repo config and prints none of these warnings.

Pass additional options directly under `with:` in your workflow (see [action.yml](action.yml) for the complete input list):

- `custom-prompt` (OpenCode only): inline instructions appended to the review prompt. GitHub Actions passes step inputs through environment strings, so Linux caps `custom-prompt` at 128 KiB.
- `custom-prompt-file` (OpenCode only): repository-relative path to a prompt file of any size, appended to the review prompt.
- `scan-timeout-seconds`: maximum seconds allowed for each bundled skill scan (default `"120"`).
- `extra-skills`, `extra-skills-dir`, `extra-agents-dir`, `opencode-config-file`, and `agent` (OpenCode only).
- `workflow`, `model`, `bot-name`, `bot-avatar-url`, and `post-inline-comments`.

Under `engine: harness`, the harness ignores OpenCode-only inputs and warns about each one, as [Per-engine input warnings](#per-engine-input-warnings) describes.

### Invalid review settings

The route step checks three inputs. For each invalid value, ByteMark writes one warning to the job log and the step summary. The warning gives the input, the value, the allowed values, and what ByteMark does instead.

| Input | Allowed values | What ByteMark does with any other value |
| --- | --- | --- |
| `workflow` | A [built-in workflow](#built-in-workflows) or a workflow that repo config adds | Ignores it and chooses the workflow from the labels and the PR title |
| `review-event-mode` | `auto`, `comment`, `approve-clean` | Uses `comment`, so it never requests changes |
| `fail-on-risk` | A whole number from `1` to `5` | Uses the number as it is. Above `5`, no Merge Risk reaches it. Below `1`, every Merge Risk does. If the value is not a whole number, the job fails and posts no review |

Values are case-sensitive, so `Auto` is invalid. An empty value is valid and means the default. If ByteMark skips the PR before it reads repo config, for example because the PR is a draft, it does not check these inputs.

The next major release will make each of these invalid values an error. To prepare, fix every value that a warning names.

## Review engines (`opencode` and `harness`)

Use the `engine` input to choose which review engine runs:

- `harness` (default): downloads the pinned `bytemark-review` binary named in `bytemark/harness-pin.json` from its exact `harness-vX.Y.Z` GitHub Release, verifies its SHA-256 digest before executing it, normalizes its result through the shared Merge Risk normalizer, and posts with the same review poster. The Action never builds the harness from source.
- `opencode`: installs and runs OpenCode. Before `v3.0.0`, `opencode` is the default.

To keep OpenCode, set `engine: opencode`:

```yaml
- uses: Bytefloww1013/ByteMark@v3
  with:
    engine: opencode
```

### What the harness needs

Check your workflow against this list before you move from `@v2`. If your workflow does not meet one of these five needs, the job fails and posts no review. Meet the need, or set `engine: opencode`:

- **Runner:** Linux x64 or Linux arm64.
- **Models:** Every model input names an `anthropic/` model, an `openai/` model, or an `opencode/` or `opencode-go/` model that the harness lists. Any other model, such as a `google/` or `openrouter/` model, fails every run, even if the run does not use that model's tier. The lists are in `harness/crates/plugins/opencode/src/lib.rs` and `harness/crates/plugins/opencode-go/src/lib.rs`, at the release tag that `bytemark/harness-pin.json` names. To use another OpenAI-compatible or Anthropic-compatible provider, set it up in an [operator config file](#operator-config-file-operator-config-file).
- **Base commit:** The checkout contains the pull request's base commit, as `fetch-depth: 0` in the quick start does. The `actions/checkout` default, `fetch-depth: 1`, leaves it out.
- **Checkout owner:** The user that runs ByteMark owns the checkout. In a `container:` job, the owner can be a different user. Git's `safe.directory` setting does not help, because the harness ignores it.
- **ripgrep:** `rg` is on `PATH`, outside the checkout. If it is missing, ByteMark installs it with `apt-get`, but only as root or on a GitHub-hosted runner with passwordless `sudo`.

These parts work differently from OpenCode:

- **Repo config:** ByteMark reads `.github/bytemark.json`, or the file that `repo-config-path` names, from the pull request's base commit. `repo-config-source` has no effect, and setting it to `head` logs a warning.
- **OpenCode-only inputs:** They have no effect, and ByteMark warns about each one that you set. See [Per-engine input warnings](#per-engine-input-warnings).
- **Time limit:** `timeout-minutes` limits the whole run, not each model attempt, and must be a whole number above 0. ByteMark ignores any other value, and the harness then uses its own default of 30 minutes. `0` turns the limit off only under `engine: opencode`.
- **Outputs:** `opencode-version` is empty.

### Platform support and fail-closed verification

- **Supported targets:** Linux x64 (`linux-x64`) and Linux arm64 (`linux-arm64`).
- **Unsupported platforms:** On any other runner OS or architecture (for example macOS or Windows), the job fails immediately with an error naming the platform and pointing to `engine: opencode`. If the runner has no `rg`, the `ensure-rg` step fails first, with an error that names ripgrep.
- **No silent fallback:** A SHA-256 mismatch, an unpinned or empty digest, or a missing release or asset fails the job immediately without executing the binary and without falling back to OpenCode. A failed harness run writes no result and posts no review.
- **Base-commit routing:** Under `engine: harness`, ByteMark reads `.github/bytemark.json` (or `repo-config-path`) from the pull request's base commit so routing and the harness evaluate the same commit.
- **Precomputed scans:** Under `engine: harness`, ByteMark forwards each scan's outcome and record counts, the scan phase, and the trusted skills directory that holds `scan-results/*.ndjson` to the harness. The prompt shows each scan grade and file path as untrusted data. The model reads the files with the `scan-read` tool when the shell is disabled, or through the read-only sandbox mount when the shell is on. ByteMark runs `bytemark-review --help` on the pinned binary and forwards scan results only when two things hold. The command must exit 0. The help text must also have a line whose first word is `--skills-root` and another whose first word is `--scan-metadata`, and each of those lines must start with exactly two spaces. The options list indents each flag by two spaces. Other lines, such as the synopsis and wrapped descriptions, start with other text or with more indentation, so they do not count. If either line is missing, the run continues without forwarded scan results and logs a notice. If `--help` exits non-zero, times out, or cannot start, the probe reports `probe-failed` and the run continues without forwarded scan results and logs a warning.
- **Sandbox provisioning:** When `allow-bash` is `"true"`, ByteMark provisions `bubblewrap` before starting the harness binary even if `allow-unsandboxed-bash` is `"true"`.
- **Ripgrep runner:** Under `engine: harness`, the `grep` tool invokes the `rg` (ripgrep) binary through the kernel's hardened search runner. ByteMark resolves `rg` from an absolute `PATH` directory outside the reviewed repository, runs it with fixed read-only flags and a secret-free environment over a private snapshot of the pinned PR head tree, and redacts and bounds its output. The snapshot is built in chunks with a 512 MiB byte budget and a 10-second timeout. A time or byte limit keeps the partial snapshot and searches it, then reports the cap and file count. A capped result is marked as a partial search and tells the model to narrow `path` to search the rest. Empty snapshots are not cached or passed to `rg`. On GitHub-hosted runners with passwordless sudo, or as root in container jobs, the Action installs `ripgrep` through the shared apt provisioning helper when `rg` is missing or outside a shell-mounted directory (`/usr`, `/bin`, or the tool cache). When `rg` is on `PATH` outside those mounts and no install runs, the step warns that the sandboxed shell cannot see `rg` and continues. It fails only when `PATH` holds no usable `rg`. When the harness binary runs without `rg`, the `grep` tool returns a structured error and the review continues.

### Operator config file (`operator-config-file`)

Under `engine: harness`, set `operator-config-file` to pass an operator `review.yaml` to the harness binary:

```yaml
- uses: Bytefloww1013/ByteMark@v3
  with:
    engine: harness
    operator-config-file: .github/operator-review.yaml
```

- **Engine scope:** `operator-config-file` applies only under `engine: harness`. Setting it under `engine: opencode` emits a `::warning::` in the job log and adds a warning to the step summary.
- **Trust boundary:** Repo-relative paths and workspace-absolute paths are read strictly from the pull request's pinned immutable base commit SHA via Git regular-blob lookup (`100644`/`100755`, no symlinks) and staged into a fresh `0700` private directory outside the workspace (files `0600`), so pull request head edits cannot alter the operator file. Outside-workspace absolute paths (for example a file generated under `$RUNNER_TEMP`) must be readable regular files that do not symlink into the workspace and are read from the validated file descriptor and snapshotted into the same private staging directory before launch.
- **Size limits and `plugins.load` companions:** The main operator config, `catalog`, and `rules` files are bounded to 16 KiB; declarative `profile`, `skill` (including a skill directory resolved to `SKILL.md`), and profile companion `prompt` files are bounded to 128 KiB (matching the harness loader). Relative companions and profile prompts are staged with their relative directory layout preserved in the private directory—strictly from the pinned base commit SHA for in-repo configs (never falling back to the pull request checkout) and strictly from validated outside-workspace regular files for external configs. Absolute companion or prompt paths that resolve inside the repository workspace are rejected.
- **Fail closed on invalid inputs or unsafe staging:** If the file is missing, unreadable, larger than its size limit, uses malformed or unsupported YAML (such as anchors, aliases, merge keys, tags, or multi-document streams), exceeds the 32-entry `plugins.load` cap, is a symlink or non-regular entry, uses a non-SHA base ref, or if any staging or run directory resolves inside the repository workspace, the job fails before downloading or launching the harness with an error naming both `operator-config-file` and the path you passed.
- **Precedence inside the operator layer:**
  1. The operator file wins over Action inputs for any key it sets (including model chains and plugin enable/require lists).
  2. Action inputs fill only keys that the operator file leaves unset (for example `timeout-minutes` filling `settings.budget.run-time`).
  3. `allow-bash: "false"` unions `shell` into `plugins.tools.disable`, so the shell stays off even when the operator file sets `plugins.tools.disable` without `shell`.
  4. Each run prints the merged config with the source of every value (`operator layer, operator file` vs `operator layer, Action inputs`).

### Run telemetry (`telemetry-log`)

The harness has an opt-in `telemetry-log` observer that writes one redacted JSON Lines trace per review run for model behavior analysis. It is off by default, so normal reviews pay no event-formatting or disk cost. Only the operator layer can opt in: enable it in the operator `review.yaml` (or pass `--telemetry-log <file>` on the CLI). Repo config cannot enable it and may only disable it:

```yaml
version: 1
plugins:
  observers:
    enable: [telemetry-log]
```

The default trace path is `<out-dir>/telemetry.jsonl`. It records skill loads, provider requests and responses, tool calls and results, findings, and run totals. The kernel removes held credentials and bounds text fields, and the observer redacts known token shapes again before it writes them. Under `settings.telemetry-log`, `level: summary` leaves out tool and finding text, and `max-file-bytes` caps the file (default 20 MiB). At the default `full` level the trace can still hold source code, model output, and pull request text, so opt in only for debugging or model comparison and treat the file as sensitive. `python3 -m bytemark.run_trace` converts an OpenCode `--format json` run to the same format and scores either trace. A path inside the reviewed checkout or an existing file or symlink is refused, and write errors only warn. See [Run telemetry](docs/run-telemetry.md) for the schema and analysis notes.

`settings.telemetry-log`, the redaction of token shapes and the size cap need `harness-v0.3.0` or later, which Action `v3.1.0` is the first to run. Under `engine: harness`, older versions reject the setting, and the job fails. [Run telemetry](docs/run-telemetry.md#what-older-harness-releases-do-differently) lists the differences.

### Symbol outline (`outline`)

The `outline` tool needs `harness-v0.3.0` or later, which Action `v3.1.0` is the first to run. Under `engine: harness`, older versions reject the config, and the job fails.

The harness has an opt-in `outline` tool. It lists the symbols of one file in the PR head tree: the line range, kind and name of each function, method, type and module, parsed with tree-sitter. It parses Go, JavaScript, Python, Rust, TypeScript and TSX files. For any other file type, it returns a tool error that tells the model to use `read`. Its output stays inside the tool output bound. When the symbols do not fit, the output ends with a note that gives the line where the missing symbols start. If parsing and listing one file take longer than 2 seconds, the tool stops and returns a tool error that tells the model to use `read`.

The tree-sitter grammars are C code. When `outline` is on, they parse files that the PR author controls, inside the review process, which holds the provider key and, for a PR review, the GitHub token. An operator who enables `outline` accepts that exposure.

The tool stays off by default until it runs in a process without the provider key and the GitHub token, because its C grammars parse files the PR author controls ([#209](https://github.com/Bytefloww1013/ByteMark/issues/209), [ADR-0003](docs/adr/0003-plugin-kernel-shape.md#decision) invariant 5). Only the operator layer can turn it on. Enable it in the operator `review.yaml`. Repo config cannot enable it and may only disable it:

```yaml
version: 1
plugins:
  tools:
    enable: [outline]
```

### Repeated tool calls (`spin-loop`)

The `spin-loop` guard needs `harness-v0.3.0` or later, which Action `v3.1.0` is the first to run. Under `engine: harness`, older versions reject the config, and the job fails.

The harness has an opt-in `spin-loop` guard. It refuses a tool call when the same tool, with the same argument text, was already called `settings.spin-loop.max-identical-calls` times in one model pass. The default limit is 3, so the guard refuses the fourth identical call. The harness compares the argument text byte for byte, so other arguments, or the same JSON with other spacing, count separately. A call counts once the guards allow it, also when the tool fails, is unknown, or is not in the review profile. A call that a guard refused does not count. Each model pass counts from zero. So does a follow-up pass, such as the refuter pass, and the next model in a chain.

A refusal does not stop the run. The model gets a tool result with status `refused`. It names the tool and the count, says that the result is already in the conversation, and tells the model to use that result, call the tool with other arguments, or give its answer. The `tool_result` event names `spin-loop` in `refused_by`. The required `budget` guard runs first, so the run still reports a spent budget as `budget`.

The guard stays off by default, because a refused call can change what a review reports. Only the operator layer can turn it on. Repo config cannot enable it and may only disable it. Setting the limit does not turn the guard on. Repo config may only lower the limit, and the limit must be a whole number of at least 1:

```yaml
version: 1
plugins:
  guards:
    enable: [spin-loop]
settings:
  spin-loop:
    max-identical-calls: 3
```

### Refuter pass (`settings.refuter`)

This setting needs `harness-v0.3.0` or later, which Action `v3.1.0` is the first to run. Under `engine: harness`, older versions reject the config, and the job fails.

The harness has an opt-in `refuter` pass that checks the findings of every review profile. After the passes of the review profile, one more model pass tries to disprove each finding against the code. The harness removes each finding that the pass does not uphold and logs each removal as a `finding_dropped` event. The pass shares the run-time deadline of the review and has its own `max-turns` limit. If it stops on a budget limit, or its provider or model gives no valid answer, the harness keeps the review. It adds `refuter did not finish (budget)` or `refuter did not finish (no valid answer)` to `not_checked` and logs the error on stderr. The harness cuts long titles, summaries and evidence before it sends the findings. If the findings are still over 50 KiB, the pass does not run, and the harness keeps the review with `refuter did not finish (candidates too large)`. It is off by default, and only the operator layer can turn it on. Repo config cannot set the key:

```yaml
version: 1
settings:
  refuter: true
```

The pass applies only under `engine: harness`. See [The opt-in refuter pass](docs/harness-v1-spec.md#the-opt-in-refuter-pass) for what the pass receives and how the kernel combines its answer with the review.

### Per-engine input warnings

Shared inputs (including `allow-bash`, `upload-logs`, `log-retention-days`, `log-artifact-name`, `timeout-minutes`, the model inputs, routing inputs, and posting inputs) apply to both engines.

- Under `engine: harness`, setting any OpenCode-only input to a non-default value emits a `::warning::` in the job log and adds a warning to the step summary. OpenCode-only inputs are `opencode-version`, `minimum-release-age`, `install-method`, `agent`, `extra-skills`, `extra-skills-dir`, `extra-agents-dir`, `opencode-config-file`, `custom-prompt`, `custom-prompt-file`, `allow-unsandboxed-bash`, `allow-web-tools`, and `trust-pr-opencode-config`.
- Under `engine: opencode`, setting any harness-only input (`operator-config-file`) to a non-default value triggers the same warning in the job log and the step summary.

## OpenCode hardening and log artifacts

ByteMark hardens the OpenCode review environment by default while keeping explicit operator opt-ins (with warnings) when a repository needs higher-trust behavior:

- **Denied tools by default.** `edit`, `write`, `question`, `webfetch`, `websearch`, and `external_directory` (outside the isolated skills folder) are denied in the generated `opencode.json`, including when a custom `opencode-config-file` supplies native `permissions` rules. Set `allow-web-tools: "true"` to allow `webfetch` and `websearch`.
- **Untrusted PR config ignored.** ByteMark sets `OPENCODE_DISABLE_PROJECT_CONFIG=1`, `OPENCODE_CONFIG_PROJECT_DISABLE=1`, and `OPENCODE_DISABLE_CLAUDE_CODE=1` and strips `OPENCODE_CONFIG_DIR`, `OPENCODE_CONFIG_CONTENT`, and GitHub Actions runtime/OIDC tokens (`ACTIONS_RUNTIME_TOKEN`, `ACTIONS_ID_TOKEN_REQUEST_*`) from the OpenCode environment. Set `trust-pr-opencode-config: "true"` to opt in to loading project config and Claude Code instructions from the checked-out PR.
- **Shell environment scrubbing.** ByteMark installs `opencode-plugins/bytemark-scrub-env.js` into the isolated OpenCode home so shell tool subprocesses do not inherit provider API keys or secret environment variables: names ending in `_KEY` or `_KEY_ID`, or with a `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `PAT`, `CREDENTIAL(S)` or `AUTH` part. The plugin writes a marker to OpenCode's stderr once its hook is registered, and ByteMark warns when the marker is missing.
- **Shell sandbox.** When `allow-bash` is `"true"`, OpenCode runs every shell command inside bubblewrap (`/usr/bin/bwrap`), in new user, PID, IPC, network, and UTS namespaces. The command sees a read-only `/usr`, `/etc`, and runner tool cache, an empty `/tmp`, and a private copy of the checkout with its git history. It cannot see the OpenCode process or its environment, the isolated OpenCode home, `$RUNNER_TEMP`, or the runner's home, so it cannot read the provider API key. Its environment holds only `PATH`, `HOME`, `TMPDIR`, `USER`, `GIT_CONFIG_NOSYSTEM`, `LANG`, `LC_ALL`, `TERM`, and `CI`. Files the command changes stay in the copy and never reach the checkout.
- **No network in the sandbox.** Shell commands have no network, so they cannot reach the OpenCode server port either. Install what the review's commands need, such as test dependencies, in trusted workflow steps before ByteMark runs.
- **Sandbox setup.** On GitHub-hosted runners, ByteMark installs `bubblewrap` with `apt-get` and loads its AppArmor profile when Ubuntu restricts unprivileged user namespaces. ByteMark then runs a test command through the sandbox. If the sandbox cannot start, ByteMark denies bash and the native shell with a `::warning::`, and the review still runs. Set `allow-unsandboxed-bash: "true"` to run shell commands without the sandbox, as before. Shell commands can then read the provider API keys of their parent processes. `allow-bash: "false"` always wins.
- **No launch without the shell wrapper.** Prepare fails when it cannot install the wrapper that refuses shell commands. The run step does not start OpenCode unless prepare recorded the shell mode, the wrapper for that mode can run, and the wrapper's SHA-256 matches the digest prepare recorded when it installed the wrapper. `allow-unsandboxed-bash: "true"` needs no wrapper.
- **Reviews without bash.** When bash is denied, prepare copies up to 512 KiB of the PR patch (`git diff origin/<base>...HEAD`) into the skills directory, and the prompt tells the model to read it with the read tool. A cut patch ends with a line that says so, and the prompt tells the model to list the rest of the diff as not checked. A re-review reads the full PR patch. With no patch or an empty one, the prompt tells the model to say that it could not read the diff. A review without bash runs no code, so ByteMark caps its Blast Radius proof at step 3 and never counts it as proven.
- **Custom plugins ignored in the sandbox.** While the sandbox is on, ByteMark drops `plugin` and `plugins` from a custom `opencode-config-file` with a warning, so no plugin can move the shell out of the sandbox.
- **Trusted diff for inline comments.** Before OpenCode starts, ByteMark saves `git diff origin/<base>...<head SHA>` with git hooks, fsmonitor, external diff tools, and textconv off. It also saves the diff between the head commit and the checked-out commit. OpenCode reports line numbers from the checked-out files, so the post step uses that second diff to find each line in the head commit. The post step reads the saved files and never runs git in the checkout after the model's shell commands.
- **Not covered by the sandbox.** Custom MCP servers from an `opencode-config-file` run outside the sandbox with OpenCode's environment, which holds the provider key. Adding one is an operator opt-in. ByteMark has no Landlock tier for runners that do not allow user namespaces. Those runners deny bash unless `allow-unsandboxed-bash` is `"true"`.
- **Config paths inside the checkout follow the PR.** `opencode-config-file`, `extra-skills-dir` and `extra-agents-dir` that point inside the PR checkout are read from the PR head, so a PR can change them. Point them outside the checkout, or at files on the base branch, when PR authors are not trusted. ByteMark always ends the generated `permissions` list with its own denies, so a custom `permission` or `permissions` entry cannot reopen them.
- **Redacted log artifacts.** After every non-skipped review (including failed runs), ByteMark collects `attempt-*.raw`, `attempt-*.err`, `attempts.jsonl`, `validate-*.err`, `result.json`, `attempt-summary.md`, `harness.err`, `harness.out`, and the harness `out/review-body.md` and `out/telemetry.jsonl` when they exist (never `prompt.md` or the isolated home), redacts secret env var values, known token shapes (such as GitHub, AWS, Google, Slack and `sk-` keys, and `Bearer` tokens) and private keys, and uploads them with `actions/upload-artifact@v7` (`continue-on-error: true`). `harness.err` and `harness.out` hold what the harness wrote to stderr and stdout. ByteMark also prints that output, redacted, in the job log while the review runs. If GitHub cancels the job or the job times out, both files hold the output up to that point. A log can stop in the middle of a secret, for example after a cancel or on a full disk. So when the last line has no line break, or the log ends inside a private key or a secret value with several lines, ByteMark leaves that end out and writes `[bytemark: incomplete end of log removed]` in its place. During the run, the unredacted output is in `harness.err.raw` and `harness.out.raw` in the run folder, which only the runner's user can read. ByteMark never uploads these two files and removes them at the end of the job, also with `upload-logs: "false"`. If the whole runner is killed, no step runs and the two files stay on its disk, so clear the runner's temp folder on a self-hosted runner. The harness writes `out/telemetry.jsonl` only when the operator enables `telemetry-log`. Control log uploads with `upload-logs` (default `"true"`), `log-retention-days` (default `"7"`), and `log-artifact-name` (default auto-generated per PR, job, and attempt).

## Model tiers and reasoning effort

Each tier tries its models in order. ByteMark skips a model when its provider key is missing and moves to the next model when a run fails or emits a stream error event.

| Input | Default | Tried by |
| --- | --- | --- |
| `critical-model` | `anthropic/claude-opus-5-5#high` | critical |
| `default-model` | `anthropic/claude-sonnet-5-5#high` | default, light (after `default-fallback-model`) |
| `light-model` | `opencode-go/deepseek-v4.1-flash#max` | light |
| `critical-fallback-model` | `opencode-go/deepseek-v4.1-flash#max` | critical |
| `default-fallback-model` | `opencode-go/deepseek-v4.1-flash#max` | all tiers |
| `last-fallback-model` | `opencode/deepseek-v4.1-flash-free#max` under `engine: opencode`, none under `engine: harness` | all tiers |

Under `engine: harness`, the default chain has no last fallback, because OpenCode serves its free `opencode/` models only to the OpenCode program. A `last-fallback-model` that you set applies under both engines. Do not set a free `opencode/` model under `engine: harness`, because OpenCode does not serve it to the harness.

The text after `#` sets the reasoning effort (OpenCode calls it the model variant). Leave it out to use the provider's default effort. A model accepts only the variants listed in the OpenCode catalog for that model. For example, `opencode-go/glm-5.3` accepts `low`, `high`, and `max`, not `xhigh`. OpenCode rejects an unlisted variant with `Variant unavailable`, and ByteMark moves to the next model.

## Bot identity and avatar

By default, ByteMark posts with `GITHUB_TOKEN` and renders the ByteMark logo (`assets/bytemark-avatar.jpg`) beside `ByteMark bot` in every review heading.

GitHub does not allow overriding the `github-actions[bot]` author name or sidebar avatar when using `GITHUB_TOKEN`. To post natively as **ByteMark bot** with `assets/bytemark-avatar.jpg` as the GitHub avatar:

1. Create a GitHub App named `ByteMark bot` with **Contents (read)**, **Issues (read)**, **Pull requests (write)**, and **Commit statuses (write)** permissions, and upload `assets/bytemark-avatar.jpg` as its avatar.
2. Install the App on your target repositories and save its App ID and private key as repository or organization secrets.
3. Pass them to `Bytefloww1013/ByteMark@v3`:

```yaml
- uses: Bytefloww1013/ByteMark@v3
  with:
    github-app-id: ${{ secrets.BYTEMARK_APP_ID }}
    github-app-private-key: ${{ secrets.BYTEMARK_APP_PRIVATE_KEY }}
```

## Review style and inline comments

Reviews follow ASD-STE100 writing rules: active voice, short sentences, plain words, concrete action items, and a five-dimension score summary.

When `post-inline-comments` is `"true"` (default), confirmed findings whose `file` and `line` fall on changed PR lines are attached as inline diff comments. The line numbers are those of the pull request's head commit, even when the checkout is the merge commit. If the checkout does not contain the head commit, ByteMark logs a warning and posts the review without inline comments. If building inline comments fails or GitHub rejects an inline comment mapping, ByteMark logs a warning and posts the body-only review. A finalizer step runs under `if: always()` so a failed or interrupted run never leaves the commit status stuck at `pending`.

## Upgrading from v1

Change your workflow pin from `Bytefloww1013/ByteMark@v1` to `Bytefloww1013/ByteMark@v2`. Existing workflow files keep working with no breaking input or output changes.

What changed in v2:

- **Existing contracts stay intact.** Every v1 input, output, default, commit status context, and `<!-- bytemark-state: {...} -->` block keeps working.
- **New inputs.** Add `custom-prompt-file` when custom instructions exceed 128 KiB, and `scan-timeout-seconds` (default `"120"`) to adjust the per-scan time limit.
- **Python 3.10+ runtime.** ByteMark now runs on the Python 3.10+ standard library and installs Python 3.12 automatically when the runner lacks it. `jq` is no longer required.
- **Precomputed scans.** Bundled scans now run in a dedicated step before OpenCode starts (including when `allow-bash` is `"false"`), and models read bounded NDJSON files under `scan-results/`. If you maintain custom prompts or caller-owned skills that told the model to execute removed v1 scan scripts (`docs-bundle.sh`, `blast-scan.sh`, `erosion-scan.sh`, `bug-hotspot-scan.sh`, or `quote-check.sh`), update them to read `scan-results/` and call `quote_check.py`.
- **Trusted prior reviews only.** Re-review state is now read only from PR reviews authored by a Bot or by an `OWNER`, `MEMBER`, or `COLLABORATOR`. Issue comments are no longer inspected for prior state.
- **Caller-owned `scans/` folders are not executed.** ByteMark runs bundled scans only and logs a notice naming any `scans/` directory found inside `extra-skills-dir`.

## Upgrading within v2: the shell sandbox

Callers on the moving `@v2` tag get these changes without editing their workflow:

- **`allow-bash: "true"` now runs the shell in a sandbox.** Each shell command runs inside bubblewrap without provider keys in its environment. When no working sandbox is available, ByteMark denies the shell tool and logs a warning instead of running commands unsandboxed. Set `allow-unsandboxed-bash: "true"` to restore the old behavior and accept the key exposure.
- **Plugins in a custom `opencode-config-file` are dropped while the sandbox is on.** Their `plugin` and `plugins` entries could set the shell back after ByteMark's hook runs. ByteMark logs a warning for each key it ignores.
- **The post step uses a saved diff.** It reads the PR diff saved before OpenCode starts instead of running Git after the model ran.

## Upgrading from v2

Change your workflow pin from `Bytefloww1013/ByteMark@v2` to `Bytefloww1013/ByteMark@v3`. A workflow that stays on `@v2` keeps its behavior. `v3.0.0` has breaking changes, so read this section before you change the pin.

### The harness is the default engine

`v3.0.0` changes the default of `engine` from `opencode` to `harness`. A workflow that does not set `engine` now runs the harness instead of OpenCode.

Some workflows that work on OpenCode fail on the harness. The most common causes are a `google/` or `openrouter/` model, a checkout without `fetch-depth: 0`, and a `container:` job whose user does not own the checkout. Before you change the pin, check your workflow against [What the harness needs](#what-the-harness-needs). That list also covers the whole-run time limit and the inputs that have no effect. If your workflow depends on one of those inputs, such as `custom-prompt` or `opencode-config-file`, keep OpenCode.

To keep OpenCode, set `engine: opencode`. [Review engines](#review-engines-opencode-and-harness) shows the setting.

### `review-mode` is empty when ByteMark skips a PR

`v3.0.0` removes the skip values `skip`, `skip-same-sha`, and `skip-clean` from the `review-mode` output. When `skipped` is `"true"`, `review-mode` is now empty. `review-mode` holds only an active review mode: `initial`, `full-rereview`, `delta-rereview`, or `quick-rereview`.

This affects a workflow that compares `review-mode` with a skip value. That comparison now gives the same result for every PR. For example, `review-mode != 'skip'` is always true. Comparisons with an active mode, such as `review-mode == 'quick-rereview'`, keep working.

Read `skip-code` instead. It is empty when `skipped` is `"false"`. `v2.2.0` and later `v2` releases set it too, so on one of those you can change your workflow before you upgrade. This table gives the code for each removed value:

| v2 `review-mode` value | Why ByteMark skipped the PR | `skip-code` | `skip-reason` (example) |
| --- | --- | --- | --- |
| `skip` | The PR is a draft. | `draft` | `draft PR` |
| `skip` | The PR comes from a fork. | `fork` | `PR from a fork: GitHub Actions withholds secrets and untrusted fork code is not executed` |
| `skip` | A bot opened the PR. | `bot` | `PR opened by a bot` |
| `skip` | The author association is not trusted. | `untrusted-author` | `author association NONE is not trusted` |
| `skip-same-sha` | ByteMark already reviewed the head commit. | `same-sha` | `HEAD abc1234 was already reviewed` |
| `skip-clean` | The prior review was low risk and `skip-clean-rereview` is `"true"`. | `clean-rereview` | `prior review was low risk and skip-clean-rereview is enabled` |

These examples use `bytemark` as the `id` of the ByteMark step:

- Replace `steps.bytemark.outputs.review-mode == 'skip-same-sha'` with `steps.bytemark.outputs.skip-code == 'same-sha'`.
- To detect any skip, test `steps.bytemark.outputs.skipped == 'true'` instead of `startsWith(steps.bytemark.outputs.review-mode, 'skip')`.

### Repo config comes from the base commit

`v3.0.0` changes the default of `repo-config-source` from `head` to `base`. ByteMark now reads `.github/bytemark.json`, or the file that `repo-config-path` names, from the pull request's base commit. Two kinds of repositories notice:

- **Repositories that rely on a pull request's own config edits.** A pull request that changes the file is routed with the copy it merges into, not with its own edits.
- **Repositories with repo config and a shallow checkout.** The `actions/checkout` default of `fetch-depth: 1` leaves out the base commit. Under `engine: opencode`, ByteMark then routes without repo config and prints a warning on each run. Under `engine: harness`, the job fails, even in a repository without repo config. [What the harness needs](#what-the-harness-needs) lists its other requirements.

To fix a shallow checkout, set `fetch-depth: 0` on the `actions/checkout` step, as the quick start does. `repo-config-source: head` works only under `engine: opencode` and has no effect under `engine: harness`, so keeping the `v2` behavior takes both `engine: opencode` and `repo-config-source: head`. A workflow that already set `engine: harness` read the base commit in `v2` as well, and its repo config source does not change.

## Local verification

With no flag, `bash scripts/verify.sh` runs the first four commands below, with `--locked` on the crate-graph check, plus the `bytemark-review` test without default features and the repository contract, layout and lint checks. It adds the last command, the planted-edge test, only when `BYTEMARK_HARNESS_CARGO_TESTS=1` is set in its environment. [Verification](docs/verification.md) describes its modes, the PyYAML and jsonschema packages that some tests need, single-test commands, and where each CI fitness function runs.

Run the compile check and full Python test suite:

```bash
python3 -m compileall -q bytemark scripts skills tests .github/scripts harness/scripts
python3 -m unittest discover -s tests -t .
```

Run the harness tests, including the reviews on the test-only fake provider, and the crate-graph check:

```bash
cargo test --manifest-path harness/Cargo.toml --workspace --all-features --locked
python3 harness/scripts/check_crate_graph.py
BYTEMARK_HARNESS_CARGO_TESTS=1 python3 -m unittest tests.test_harness_crate_graph
```
