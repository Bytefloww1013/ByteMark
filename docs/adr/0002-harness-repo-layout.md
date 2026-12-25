---
description: ADR-0002 deciding the two-product repository layout for the ByteMark Action and Rust harness.
---

# Harness repo layout: two products in one repo

- Status: Accepted, 2026-12-11. The door is two-way while the conditions under [Why the door stays two-way](#why-the-door-stays-two-way) hold. Amended on 2026-12-11: see [Amendment 2026-12-11: the harness is the goal](#amendment-2026-12-11-the-harness-is-the-goal). Follow-up on 2026-12-12: see [Follow-up 2026-12-12: #23 is a sequencing gate](#follow-up-2026-12-12-23-is-a-sequencing-gate). Second follow-up on 2026-12-12: see [Follow-up 2026-12-12: the harness v1 spec](#follow-up-2026-12-12-the-harness-v1-spec). Third follow-up on 2026-12-12: see [Follow-up 2026-12-12: the maintainer refines the switch condition](#follow-up-2026-12-12-the-maintainer-refines-the-switch-condition). Fourth follow-up on 2026-12-12: see [Follow-up 2026-12-12: the maintainer sets the final switch condition](#follow-up-2026-12-12-the-maintainer-sets-the-final-switch-condition). Follow-up on 2026-12-21: see [Follow-up 2026-12-21: the harness meets the switch condition](#follow-up-2026-12-21-the-harness-meets-the-switch-condition).
- Decides: [Which repo layout holds the harness?](https://github.com/Bytefloww1013/ByteMark/issues/16), part of [Harness v1: chart the way to a build-ready spec](https://github.com/Bytefloww1013/ByteMark/issues/12).
- Scope: `action.yml`, `harness/**`, `.github/workflows/**`, release tags and GitHub releases.

The **harness** lives in this repo as a second product. It is a Cargo workspace under `harness/` with its own `harness-vX.Y.Z` tags. The **ByteMark Action** stays at the repo root: `action.yml`, the Python `bytemark/` package, and the `vX.Y.Z` and moving `vX` tags. The ByteMark Action runs the harness only as a released binary. It pins that binary by version and one SHA-256 per target, and it checks the SHA-256 for the runner's target before each run.

This ADR decides where the harness lives, not when or in what order it is built. [#23](https://github.com/Bytefloww1013/ByteMark/issues/23#issuecomment-7639583435) set that order on 2026-12-12: harness v1 first ([#26](https://github.com/Bytefloww1013/ByteMark/issues/26)). Tailored Rust tools as an MCP server inside OpenCode ([#25](https://github.com/Bytefloww1013/ByteMark/issues/25)) stay a separate two-way door for the OpenCode review engine. The harness is the target **review engine** of the ByteMark Action. OpenCode is the interim review engine and the baseline. The ByteMark Action switches its review engine to the harness once the harness meets the [switch condition](#amendment-2026-12-11-the-harness-is-the-goal).

## Context

These facts decide the layout. Each count and live fact below was checked on 2026-12-11 with the command beside it. The requirements and the port estimate come from the harness study on the `research/harness-design` branch.

- **Marketplace needs one action metadata file at the repo root.** GitHub's publishing rules say: "Each repository must contain a single action metadata file (`action.yml` or `action.yaml`) at the root." ByteMark's file is `action.yml`. A metadata file in a sub-folder works but is "not automatically listed in the marketplace" ([publish in GitHub Marketplace](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/how-tos/create-and-publish-actions/publish-in-github-marketplace.md#L28-L34)). The same page asks that a Marketplace repo hold only "the metadata file, code, and files necessary for the action". The listing URL `https://github.com/marketplace/actions/bytemark` returned HTTP 404 (`curl -s -o /dev/null -w '%{http_code}' <URL>`).
- **A sub-folder action works with `uses:`.** The syntax is `{owner}/{repo}/{path}@{ref}` ([workflow syntax](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/reference/workflows-and-actions/workflow-syntax.md#L737-L748)).
- **Callers reference the root action.** `README.md` recommends a major-tag pin, `Bytefloww1013/ByteMark@v2`. A root reference also resolves with a full commit SHA. A `uses:` reference reads the metadata file at its ref. A commit pin keeps working while that commit stays in the repo and holds the metadata file at the referenced path. A release-tag pin also needs the tag, still pointing at such a commit. A moving tag such as `v2` must stay available and point only to commits with the root `action.yml`. A harness binary pin needs its `harness-vX.Y.Z` release and the asset it names. `git ls-remote --tags --refs origin` lists `v0.1.0`, `v1`, `v2` and `v2.0.0`, and `gh release list` shows one release, `v2.0.0`. GitHub's guidance is to move the major tag to each release and to start a new major tag "for changes that will break existing workflows, such as changing an action's inputs" ([manage custom actions](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/how-tos/create-and-publish-actions/manage-custom-actions.md#L56-L61)).
- **Tags are repo-wide.** Two release streams in one repo need two tag shapes. `release-plz` names tags `{{ package }}-v{{ version }}` in a workspace with more than one public package, and `v{{ version }}` otherwise ([release-plz config](https://github.com/release-plz/release-plz/blob/c0f12c7ca21c034120b13c350c222bdae542847b/website/docs/config.md#L401-L410)). A harness workspace with one public package would get `v0.1.0` by default, and that tag already exists here. A harness tag is also a valid ref for the root action, so `uses: Bytefloww1013/ByteMark@harness-v0.1.0` would run the root action at that tag's commit.
- **The "Latest" release mark needs care with two streams.** Unless the publisher passes `--latest`, `gh release create` leaves the mark "automatic based on date and version" (`gh release create --help`). Other publishing tools have their own defaults, so invariant 4 sets the mark explicitly whatever tool publishes. `github/codeql-action` runs two streams in one repo (`v4.x.y` and `codeql-bundle-v2.x`). `gh api repos/github/codeql-action/releases/latest` returns `codeql-bundle-v2.27.6`, published 2026-11-24. `gh api repos/github/codeql-action/releases/tags/v4.39.6` shows that `v4.39.6` was published later, on 2026-12-09.
- **The harness has two requirements that pull apart.** P3: the harness is a project of its own that can grow beyond ByteMark. P4, as the maintainer amended it on 2026-12-11: the harness is the target review engine of the ByteMark Action, and the Action switches its review engine to the harness once the harness meets the switch condition. The linked [requirements](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md) still state the earlier P4, which the [amendment](#amendment-2026-12-11-the-harness-is-the-goal) replaces.
- **Porting the ByteMark Action to Rust is large.** At commit `f05b204`, `bytemark/` holds 4,712 lines of Python (`git archive f05b204 -- 'bytemark/*.py' | tar -xO | wc -l`) and `action.yml` declares 46 inputs (`git show f05b204:action.yml | python3 -c "import sys, yaml; print(len(yaml.safe_load(sys.stdin)['inputs']))"`). The study's v1 scope estimates that a Rust port of routing, scans and posting adds 3,000 to 4,500 production lines.
- **The harness and the ByteMark Action will share files.** In the v1 scope, the harness's `markdown` plugin (the study's `Profile` plugin kind) reads the reviewer files `agents/*.md` and the skills in `skills/`. The Action picks the reviewer and the skills for each review from the review profiles in `workflows/*.json` (`bytemark/route.py:281`, `bytemark/prepare_config.py:153`). The harness's `json-file` sink writes a result file for `bytemark/post_review.py`. The harness must supply two review outputs: the result through `RESULT_FILE` and the review body through `REVIEW_BODY_FILE`. The poster also needs `ROUTE_FILE`, which the Action's routing step already passes (`action.yml:384`). The poster stops with an error if any of the three is missing (`bytemark/post_review.py:717`).

## Decision

Invariants 1 to 4 hold from the moment this ADR is accepted, whatever order #23 sets. Invariants 5 and 6 hold from the first harness pull request.

1. `action.yml` at the repo root is the only action metadata file. No other file named `action.yml` or `action.yaml` exists anywhere in the repo.
2. Harness source lives only under `harness/`. That covers every `.rs` file and every file named `Cargo.toml`, `Cargo.lock`, `rust-toolchain` or `rust-toolchain.toml`.
3. Each product may publish only the following tags.
	- Harness releases: `harness-vX.Y.Z`, set explicitly in the release configuration, never left to a tool default. Neither `release-plz` default is safe. The single-package default `vX.Y.Z` collides with Action tags. The multi-package default `<package>-vX.Y.Z` gives `harness-vX.Y.Z` only while the publishing package is named `harness` and the workspace has more than one public package. If the harness uses `release-plz`, one crate owns the harness tag, and no other crate creates a git tag.
	- ByteMark Action releases: `vX.Y.Z`, and the moving major tag `vX`.
	- Each publisher checks its proposed tag against its own shapes before it creates the tag or the release. A harness publisher therefore cannot create `v0.1.1`, even though that name is a valid Action shape. [#50](https://github.com/Bytefloww1013/ByteMark/issues/50#issuecomment-7641207861) decided on no moving harness tag. Adding one later amends this invariant and FF-0002-3.
4. Each publisher sets the "Latest" mark explicitly, so no tool default decides it. The harness publisher sets it to false. The ByteMark Action publisher sets it to true for each stable Action release, with one exception. When it finishes a release whose version tag is already on `origin`, and a higher version of any major is tagged there, it sets the mark to false.
5. The ByteMark Action runs the harness only from a released binary:
	- One harness version and one SHA-256 for each binary target are pinned in one file of the ByteMark Action, read at the Action's own commit.
	- Before it runs the harness, the Action downloads the asset for the runner's target that the pin names from that exact `harness-vX.Y.Z` release, and checks it against that target's SHA-256.
	- If the SHA-256 does not match, or the release or asset is missing, the Action does not run the harness. Source under `harness/` in the checkout does not change that.
	- The ByteMark Action never builds `harness/` while a review runs. The OpenCode path stays available.
6. Harness CI must pass against the pull request's current base before a change to the harness or a shared file can merge.
	- The shared paths are `harness/**`, the reviewer files `agents/**` and the skills `skills/**` that the harness reads, the review profiles `workflows/**` that pick a reviewer and skills for each review, `bytemark/post_review.py`, the normalizer in `bytemark/run_opencode.py`, and `schemas/review-result.schema.json`.
	- Harness CI is a required check. It must run again when the pull request changes base branches, even if the head commit stays the same. A previous pass against a different base does not count.
	- Harness CI may skip its checks only when the full list of changes contains no affected path. If the list is empty or unavailable, run the checks. Always run them on pushes to `main`.
	- The harness `markdown` plugin must load every review profile in `workflows/*.json` and resolve its reviewer and skills. It must also load every `agents/*.md` and `skills/<name>/SKILL.md`. A missing or unreadable input fails the checks. Changes to scan scripts and support files under `skills/` also require harness CI, even though the plugin does not load them.
	- General pull request CI checks the entire repo for misplaced action metadata and Rust files (FF-0002-1 and FF-0002-2).

## Considered Options

- **Two products in one repo (chosen).** The ByteMark Action stays at the root on `vX` tags, and the harness gets `harness/` and `harness-vX.Y.Z` tags. Every current `uses:` reference keeps working, the harness gets its own version for P3, and the shared reviewer, skill and review profile files change in one pull request with the result format.
- **A `harness/` folder that shares the ByteMark Action's version.** The layout is the same, and only the tags differ. One version stream ties the two release cadences and version policies together:
	- Each harness release is also an Action release. Whether `@v2` callers receive it depends on the policy for moving `v2`. A harness change forces `v3` only if it breaks an input or output that the Action exposes, but the maintainer must make that call for each harness release.
	- If the Action pins the binary's checksum at its own commit, the release tag lands on the pin commit, after the build. A release attestation can still record the build commit, which is one more step to run.
	- P3 gets harder, because a version number that counts Action releases says little to a user outside ByteMark.
- **One Rust project that ports routing, scans and posting in v1.** This option deletes the Python runtime and re-implements the 46 inputs of `action.yml` at `f05b204` in v1, which is a one-way door. It also replaces OpenCode before the replay set has measured anything and before the harness has met the switch condition. A staged port stays possible later with its own ADR.
- **A separate repo for the harness.** This option fits P3 best. While v1 is built, though, the reviewer and skill files and the result format change on both sides at once. Two repos would need cross-repo CI and a compatible, staged release on each side for each change. The chosen layout can still get there later, as [Why the door stays two-way](#why-the-door-stays-two-way) describes.
- **Do nothing yet.** The #12 spec cannot be build-ready without a layout, and its release and tag item stays blocked. Waiting gains no evidence, because the facts above are already checked.

## Coupling across the boundary

Each row names a place where the ByteMark Action and the harness must change together, and what keeps that change safe.

| # | Elements | Type | Degree | Verdict | Fix |
|---|---|---|---|---|---|
| 1 | Harness version and one SHA-256 per target pinned in the ByteMark Action, and the release assets they name | Value | 3 values, 1 place: the version and a SHA-256 for each of Linux x64 and Linux arm64 | Fix | One pin file, a check of the target's SHA-256 before each run (invariant 5), and FF-0002-5 |
| 2 | Harness output, and `bytemark/post_review.py` reading `RESULT_FILE` and `REVIEW_BODY_FILE` | Meaning | 2 review outputs | Fix | A versioned schema for the result file, and a contract test that passes harness output through the current poster in a stubbed run. The test supplies `ROUTE_FILE` from an existing routing fixture, as `tests/test_run_and_post.py` does. [#49](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7641549312) decided the format: the harness writes today's result block with `schema_version`, and it writes the body file itself. One new Action step checks `schema_version`, runs the Action's normalizer with the route's door and the shell state that the harness recorded, and writes `RESULT_FILE`. See the [sink format in the harness v1 spec](../harness-v1-spec.md#sink-format-and-merge-risk). |
| 3 | Harness `markdown` plugin, the reviewer files `agents/*.md` and the skills in `skills/` that it reads, and the review profiles in `workflows/*.json` that pick them for the Action | Meaning | 8 reviewers, 9 skills, 7 review profiles (`ls agents/*.md \| wc -l`, `ls -d skills/*/ \| wc -l`, `ls workflows/*.json \| wc -l`) | Watch | Harness CI checks every change to those paths before it merges, and loads each profile, reviewer file and `SKILL.md` through the plugin (invariant 6, FF-0002-6) |
| 4 | Action tags and harness tags in one repo-wide namespace | Meaning | 2 streams | Fix | The tag shapes and the publisher check in invariant 3, and FF-0002-3 |
| 5 | The "Latest" release mark | Meaning | 2 streams | Fix | The explicit setting in invariant 4, and FF-0002-4 |

With one shared version, row 1 would become Name coupling, because the binary and the Action would share one tag. That is the one real gain of sharing a version. It does not outweigh tying every harness release to the Action's release cadence.

## Why the door stays two-way

To undo the layout, move the harness to its own repo in this order:

1. Export `harness/` with its history, with `git subtree split --prefix=harness` or `git filter-repo`. The export holds only `harness/`. The release workflow, the shared reviewer, skill and review profile files, and the posting contract tests live outside it.
2. In the new repo, recreate the harness publisher with its tag and "Latest" checks. Give it a versioned copy of the reviewer, skill and review profile files and the contract fixtures, or a pinned source for them.
3. Publish a harness release from the new repo, and check its asset and SHA-256.
4. Change the ByteMark Action's pin to that asset in a normal Action release.
5. Keep the `harness-v*` releases and assets in this repo. Older Action commits still download them.

Callers of `Bytefloww1013/ByteMark@v2` see no change, because `v2` keeps moving to commits that hold the root `action.yml`. If immutable releases are on, a released tag is locked while its release exists. If the release is deleted, the tag can be deleted too, but its name can never be reused ([immutable releases](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/code-security/concepts/supply-chain-security/immutable-releases.md#L22)).

A split must preserve what each caller uses.

- A commit pin needs that commit, holding the metadata file at the referenced path.
- A release-tag pin also needs the tag, still pointing at such a commit.
- A moving tag such as `v2` must remain available. Every commit it points to must hold the root `action.yml`.
- A harness binary pin needs its `harness-vX.Y.Z` release and the asset it names.

The door turns one-way if a split would remove a supported ref or move it to a commit without the referenced metadata file. For example, removing a subfolder action from `main` would leave callers pinned to an earlier commit unaffected. Callers on a moving tag would lose that action if the tag advanced to the new commit. Invariant 1 rules out a second action here.

## Consequences

- Positive: no current `uses:` reference changes. The harness can release `harness-v0.x` as often as it needs without an Action release. Shared files change in one pull request.
- Costs we accept: two release streams to run, each with its own tag and "Latest" checks, and a Rust toolchain in a Python repo's CI. Harness CI must track the shared paths. If ByteMark is ever listed on Marketplace, the Rust workspace conflicts with the guidance that a Marketplace repo holds only the files the action needs.
- Three later decisions stay separate. The layout decision makes none of them, but the amendment sets the switch condition that the #26 exit test uses:
	- #23 set the order: harness v1 first (#26). Until the first harness pull request, `harness/` does not exist, and FF-0002-1 to FF-0002-4 still apply to the layout and the tags.
	- [#26](https://github.com/Bytefloww1013/ByteMark/issues/26) holds the v1 exit test. The maintainer's [amendment](#amendment-2026-12-11-the-harness-is-the-goal) makes it the switch condition: "On the replay set, the harness's recall is no more than 5 percentage points lower than that of the ByteMark Action on OpenCode, and its false findings are no more than 10% higher." On 2026-12-12 the maintainer set the final form of that condition, which replaces the 5-point band: see [Follow-up 2026-12-12: the maintainer sets the final switch condition](#follow-up-2026-12-12-the-maintainer-sets-the-final-switch-condition).
	- Removing the OpenCode path after the switch is a later decision, with its own ADR. The engine switch itself follows the switch condition.
- For #12's release and tag item: the tag shapes, the publisher tag check and the explicit "Latest" setting are fixed here. [#50](https://github.com/Bytefloww1013/ByteMark/issues/50#issuecomment-7641207861) decided the rest: a hand-written release workflow, static musl binaries for Linux x64 and arm64, immutable releases, no moving harness tag, and a pin-bump pull request. See the [release scheme in the harness v1 spec](../harness-v1-spec.md#release-scheme).
- For #12's `engine` item: the ByteMark Action keeps its root `action.yml`, so the choice of **review engine** ships as a new optional input with OpenCode as its default. [#51](https://github.com/Bytefloww1013/ByteMark/issues/51#issuecomment-7641540278) decided its design, and the [maintainer's answers](https://github.com/Bytefloww1013/ByteMark/issues/51#issuecomment-7642009310) settled the default flip, routing config and pin-bump releases. See the [`engine` input in the harness v1 spec](../harness-v1-spec.md#the-engine-input).
- For #12's CI item: FF-0002-1 to FF-0002-6 add to the list of checks. [#46](https://github.com/Bytefloww1013/ByteMark/issues/46#issuecomment-7640618300) decided which of the kernel checks FF-0003-1 to FF-0003-9 in [ADR-0003](0003-plugin-kernel-shape.md) run in CI. Its decision does not cover FF-0003-10 to FF-0003-12, which the [ADR-0003 shell amendment](0003-plugin-kernel-shape.md#fitness-functions) added later. That amendment places FF-0003-10 to FF-0003-12 in Harness CI, with FF-0003-10 on a GitHub-hosted runner. The [harness v1 spec](../harness-v1-spec.md#fitness-functions-in-ci) sets when each of the three starts and that each blocks merge.
- For #26, which #23 put first: the v1 build goes in `harness/`, with CI on the paths in invariant 6. Its first release takes the tag `harness-v0.1.0`.
- The kernel ADR for [#20](https://github.com/Bytefloww1013/ByteMark/issues/20) is [ADR-0003](0003-plugin-kernel-shape.md), accepted on 2026-12-12.

## Fitness functions

Issue #37 tracks the commands, fixtures and edge cases. See [Implementation status](#implementation-status) for the checks that run in CI.

| ID | Invariant | Check | Runs |
|---|---|---|---|
| FF-0002-1 | Only the root action metadata file exists | Verify that the root `action.yml` is the only tracked file named `action.yml` or `action.yaml`, at any depth | General pull request CI |
| FF-0002-2 | Rust lives only under `harness/` | Verify that no tracked `.rs` file, and no tracked file named `Cargo.toml`, `Cargo.lock`, `rust-toolchain` or `rust-toolchain.toml`, lies outside `harness/` | General pull request CI |
| FF-0002-3 | Each product publishes only its own tag shapes | Verify that each publisher creates only its own tag shapes, and that every tag in the repo matches one of the three shapes | Each release workflow, before it publishes |
| FF-0002-4 | Harness releases never take "Latest" | Verify that each publisher sets "Latest" explicitly, and that a harness release never holds it | Each release workflow at publication and afterward |
| FF-0002-5 | The ByteMark Action runs only a pinned, released harness | Verify that reviews run only the pinned asset after SHA-256 verification and never build the harness | A required check from the first pull request that lets the Action run the harness, and on each Action release after it |
| FF-0002-6 | Harness CI cannot skip a relevant change | Verify that CI covers every shared change against the current base and loads all profiles, reviewers and skills through the plugin | Pull request CI and the harness job from the first harness pull request |

## Revisit when

- The harness meets the switch condition, and the ByteMark Action switches its review engine to it. Removing the OpenCode path then returns as a one-way door with its own ADR, and the one-project option returns with it.
- The harness gains a user outside ByteMark. Move it to its own repo before more outside pins point at this repo.
- ByteMark is listed on Marketplace, and the listing objects to the Rust workspace.
- Harness CI slows ByteMark Action pull requests beyond a limit the maintainer sets (TBD, owner: maintainer).

## Amendment 2026-12-11: the harness is the goal

On 2026-12-11 the maintainer decided that the harness is the goal, not a side project. The harness is the target **review engine** of the **ByteMark Action**. OpenCode is the interim review engine and the baseline. The ByteMark Action switches its review engine to the harness once the harness performs within an acceptable deviation of the ByteMark Action on OpenCode. The switch condition sets that deviation:

> On the replay set, the harness's recall is no more than 5 percentage points lower than that of the ByteMark Action on OpenCode, and its false findings are no more than 10% higher.

The switch condition replaces two earlier statements:

- Derived requirement P4 in the [requirements](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md): the harness runs beside OpenCode and replaces it only after it proves better on a measured test.
- The earlier v1 exit test: on the replay set, recall at least that of the ByteMark Action on OpenCode, and no more false findings.

The amendment changes the Status line, the lead paragraph, the P4 bullet under Context, the one-project option under Considered Options, the #26 and OpenCode retirement items under Consequences, and Revisit when.

The layout decision, invariants 1 to 6 and FF-0002-1 to FF-0002-6 do not change. A review run reframed the question in #23 after this amendment: see [Follow-up 2026-12-12: #23 is a sequencing gate](#follow-up-2026-12-12-23-is-a-sequencing-gate). #12 and #26 record the same decision.

## Follow-up 2026-12-12: #23 is a sequencing gate

On 2026-12-11 the maintainer delegated the remaining open choices about the harness to a review run. The review run made the changes in this follow-up.

#23 is a sequencing gate under the harness goal. It decides when and how the harness is built, not whether. It has two options, and this ADR does not pick one:

- Build harness v1 first ([#26](https://github.com/Bytefloww1013/ByteMark/issues/26)).
- Build tailored Rust tools as an MCP server inside OpenCode first ([#25](https://github.com/Bytefloww1013/ByteMark/issues/25)), as a step toward the harness. This option is a two-way door.

The review run dropped the earlier option to stop. The follow-up changes the Status line, the lead paragraph, the sentence before the invariants under Decision, the one-project option under Considered Options, and three passages under Consequences: the "Three later decisions" item, its #23 sub-item and the "For #26" item. It also changes the amendment's sentence on #23.

The review run reads the switch condition as follows. This reading is the review run's interpretation, not the maintainer's words, and the maintainer's sentence in the amendment is unchanged.

- Recall: "5 percentage points" is an absolute difference. If the ByteMark Action on OpenCode has 80% recall on the replay set, the harness needs at least 75%.
- False findings: "no more than 10% higher" is a relative rise in the count of false findings on the same replay set, measured against the ByteMark Action on OpenCode. If OpenCode gives 20 false findings, the harness may give at most 22.

The layout decision, invariants 1 to 6 and FF-0002-1 to FF-0002-6 do not change.

## Follow-up 2026-12-12: the harness v1 spec

A review run added the [harness v1 spec](../harness-v1-spec.md) and updated the text of this ADR that later decisions made stale.

- [#23](https://github.com/Bytefloww1013/ByteMark/issues/23#issuecomment-7639583435) decided that harness v1 comes first. The lead paragraph, the #23 sub-item and the "For #26" item under Consequences now say so.
- [#50](https://github.com/Bytefloww1013/ByteMark/issues/50#issuecomment-7641207861) decided the release scheme. The maintainer confirmed there that the pin holds one SHA-256 for each binary target. Invariant 5 now says "one SHA-256 for each binary target". Coupling row 1 now names one SHA-256 per target, and its degree is 3 values. This is a wording update that follows #50, and the intent of invariant 5 does not change. Invariant 3 now records that #50 chose no moving harness tag, and the release item under Consequences points at the spec.
- [#49](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7641549312) decided the result format and who writes the body file. Coupling row 2 now points at the spec.
- [#51](https://github.com/Bytefloww1013/ByteMark/issues/51#issuecomment-7641540278) decided the `engine` input. The `engine` item under Consequences now points at the spec.
- The CI item under Consequences now says what the ADR-0003 shell amendment says: FF-0003-10 to FF-0003-12 run in Harness CI, with FF-0003-10 on a GitHub-hosted runner. The [#46 decision](https://github.com/Bytefloww1013/ByteMark/issues/46#issuecomment-7640618300) did not cover them. The item also says that the spec sets when each starts and that each blocks merge.

The layout decision, the intent of invariants 1 to 6 and FF-0002-1 to FF-0002-6 do not change. The two dated sections above stay as they were written.

## Follow-up 2026-12-12: the maintainer refines the switch condition

The maintainer's [final switch condition](#follow-up-2026-12-12-the-maintainer-sets-the-final-switch-condition) replaced this refinement later on 2026-12-12. The text below stays as history.

On 2026-12-12 the maintainer refined the switch condition, after the [#22 baseline](https://github.com/Bytefloww1013/ByteMark/issues/22#issuecomment-7641559768) came in very low. This section is the record of the maintainer's decision. The maintainer's sentence in the [amendment](#amendment-2026-12-11-the-harness-is-the-goal) stays as written. While the OpenCode baseline's strict-pair recall is below 20%, the refinement governs recall in its place.

- **Recall.** Recall gates on both pair sets of the replay set: the strict pairs and all pairs. While the baseline is this low, the harness's recall on each pair set must be at least that of the ByteMark Action on OpenCode. No drop is allowed. The band of "no more than 5 percentage points lower" applies once the baseline's strict-pair recall reaches 20% or more.
- **False findings.** The false-finding count is the number of verified false findings over the same design of 25 heads with 3 runs each. Findings that a scorer traces to the replay setup do not count. The #22 baseline is 4: 7 scored false findings, minus the 3 on one head that the replay setup caused. 10% more than 4 rounds to 4, so the harness may have at most 4.

The review run's reading in [Follow-up 2026-12-12: #23 is a sequencing gate](#follow-up-2026-12-12-23-is-a-sequencing-gate) still applies: the 5-point band is an absolute difference in recall, and the 10% is a relative rise in the false-finding count. The [harness v1 spec](../harness-v1-spec.md#the-replay-set-exit-test) states the exit test with these numbers.

A review run recorded this follow-up. It changes the Status line and the #26 item under Consequences. The layout decision, invariants 1 to 6 and FF-0002-1 to FF-0002-6 do not change. The dated sections above stay as they were written.

## Follow-up 2026-12-12: the maintainer sets the final switch condition

On 2026-12-12 the maintainer set the final form of the switch condition. This section is the record of the maintainer's decision. It replaces [Follow-up 2026-12-12: the maintainer refines the switch condition](#follow-up-2026-12-12-the-maintainer-refines-the-switch-condition) and its band of "no more than 5 percentage points lower". That section stays above as history. The maintainer's sentence in the [amendment](#amendment-2026-12-11-the-harness-is-the-goal) stays as written.

- **Same setup.** The harness and the ByteMark Action on OpenCode run with the same model on the same pull requests of the replay set.
- **Recall.** Recall compares the average over the 3 runs per head, as the [#22 results](https://github.com/Bytefloww1013/ByteMark/issues/22#issuecomment-7641559768) report it. The harness's average count of known bugs found must be at least 80% of OpenCode's. The maintainer calls this band "within 20%". It is relative to OpenCode's count, not a difference in percentage points.
- **Low baseline.** While OpenCode's strict-pair recall is low, the harness must match OpenCode's count instead. No drop is allowed. The maintainer confirmed on 2026-12-12 that "low" means OpenCode's strict-pair recall is under 20%.
- **Pair sets.** The maintainer confirmed on 2026-12-12 that the rule applies to both pair sets, the strict pairs and all pairs.
- **False findings.** These do not change. The count is the number of verified false findings over the same design of 25 heads with 3 runs each. Findings that a scorer traces to the replay setup do not count. The baseline is 4. 10% more than 4 rounds to 4, so the harness may have at most 4.

A review run first stated these two points to the maintainer. The maintainer confirmed both on 2026-12-12.

Applied to the #22 baseline, arm A1 found on average 0.67 of 40 strict pairs (1.7%) and 5.67 of all 53 pairs (10.7%). A1's strict-pair recall is under 20%, so the low-baseline rule applies today. The harness needs on average at least 0.67 strict pairs and at least 5.67 of all pairs. It may have at most 4 false findings. The 80% band applies once OpenCode's strict-pair recall reaches 20%. The [harness v1 spec](../harness-v1-spec.md#the-replay-set-exit-test) states the exit test with these numbers.

The review run's reading in [Follow-up 2026-12-12: #23 is a sequencing gate](#follow-up-2026-12-12-23-is-a-sequencing-gate) still applies to false findings: the 10% is a relative rise in the count. Its reading of the 5-point band no longer applies, because the final condition has no such band.

A review run recorded this follow-up. It changes the Status line and the #26 item under Consequences. It also adds one line under the heading of the earlier refinement section, and that section's body does not change. The layout decision, invariants 1 to 6 and FF-0002-1 to FF-0002-6 do not change. The other dated sections above stay as they were written.

## Follow-up 2026-12-21: the harness meets the switch condition

The first condition under [Revisit when](#revisit-when) has come: the harness meets the switch condition, and the ByteMark Action switches its review engine to it. The [maintainer's answer on #224](https://github.com/Bytefloww1013/ByteMark/pull/224#issuecomment-7927272243) asked for this record.

- **The exit test.** The [#70](https://github.com/Bytefloww1013/ByteMark/issues/70) rerun ran `harness-v0.2.2` on the same 25 heads, with 3 runs each, as the #22 baseline. The harness found on average 1.33 strict pairs and 6.67 of all pairs. It needed at least 0.67 and 5.67. It had 0 verified false findings, and the limit is 4. The [#26 results comment](https://github.com/Bytefloww1013/ByteMark/issues/26#issuecomment-7884061883) reports the result.
- **The partial rerun.** A rerun on `harness-v0.2.3`, the release that the Action pinned then, covered 7 of the 25 heads with 3 runs each. With those heads put in place of the same heads in the `harness-v0.2.2` data, the harness found on average 1.33 strict pairs and 6.33 of all pairs, with 0 false findings. The [#218 rerun comment](https://github.com/Bytefloww1013/ByteMark/issues/218#issuecomment-7889581431) reports the result.
- **The switch.** [#218](https://github.com/Bytefloww1013/ByteMark/issues/218) changes the default of the `engine` input to `harness`. The change is for `v3.0.0`, a major release. Until then, `v2` releases keep `opencode` as the default, and a CI check reports a `v2` tag whose `action.yml` defaults `engine` to `harness`.

These points stay in force:

- `engine: opencode` stays an option. An operator sets it to keep OpenCode, and OpenCode stays the baseline on the replay set.
- Removing the OpenCode path is still a one-way door with its own ADR, as [Revisit when](#revisit-when) says. The one-project option returns with that ADR.
- The layout decision, invariants 1 to 6 and FF-0002-1 to FF-0002-6 do not change.

An implementation run for #218 recorded this follow-up. It changes the Status line. The dated sections above stay as they were written.

## Implementation status

This section tracks which fitness functions run. It changes no decision above.

- **FF-0002-1 and FF-0002-2** run since #57 in the `verify` job of `.github/workflows/ci.yml`, on every pull request, through `.github/scripts/check_layout.py`. `tests/test_repo_layout.py` covers the #37 fixtures.
- **FF-0002-3 and FF-0002-4** started in #94 through `harness/scripts/check_release_tag.py`, `.github/workflows/ci.yml` (all-tags audit after fetching remote tags), and `.github/workflows/harness-release.yml` (tag-shape validation, explicit `--latest=false`, and post-publish paginated GraphQL `isLatest` checks); #37 added `publish` job concurrency serialization, pre-publish and post-publish `--expected-latest` Latest-retention checks, and `isDraft`/`isPrerelease` validation, tested in `tests/test_release_tag.py` and `tests/test_harness_release.py`. Action-side publisher workflow checks wait for a dedicated ByteMark Action release workflow (Action releases are currently manual).
- **FF-0002-5** runs since #95 in `tests/test_harness_engine.py` (`TestFF0002_5HarnessRun`), executed on every pull request in the required `verify (3.10)` and `verify (3.12)` jobs (and real-binary compatibility in `harness`).
- **FF-0002-6** runs since #57 (selector and workflow-value checks in `.github/scripts/harness_select.py` and `tests/test_harness_ci.py`) and #92 (bundled review profile, reviewer, and skill loader check `ff_0002_6_loads_every_bundled_profile_reviewer_and_skill` in `harness/crates/bytemark-review/tests/route.rs`, run in `.github/workflows/ci.yml`'s `harness` job). Repository ruleset `29413285` (`Require harness and repository layout checks on main`, active since 2026-12-13) requires `harness`, `verify (3.10)`, and `verify (3.12)` with `strict_required_status_checks_policy: true`. It also requires the FF-0003-9 check, `Require kernel-reviewed label for new plugin + kernel changes (FF-0003-9)`, since #276.
