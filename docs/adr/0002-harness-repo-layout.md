# Harness repo layout: two products in one repo

- Status: Accepted, 2026-12-11. Two-way door while the conditions under [Why the door stays two-way](#why-the-door-stays-two-way) hold.
- Decides: [Which repo layout holds the harness?](https://github.com/Bytefloww1013/ByteMark/issues/16), part of [Harness v1: chart the way to a build-ready spec](https://github.com/Bytefloww1013/ByteMark/issues/12).
- Scope: `action.yml`, `harness/**`, `.github/workflows/**`, release tags and GitHub releases.

The **harness** lives in this repo as a second product. It is a Cargo workspace under `harness/` with its own `harness-vX.Y.Z` tags. The **ByteMark Action** stays at the repo root: `action.yml`, the Python `bytemark/` package, and the `vX.Y.Z` and moving `vX` tags that callers pin today. The ByteMark Action runs the harness only as a released binary that it pins by version and checksum. Until the replay-set gate says otherwise, the harness runs beside OpenCode and replaces nothing.

## Context

These facts decide the layout. The first five, and the line and input counts for `bytemark/` and `action.yml`, were checked on 2026-12-11. The requirements, the port estimate and the shared files come from the study and its v1 scope.

- **Marketplace lists only a root `action.yml`.** GitHub's publishing rules say: "Each repository must contain a single action metadata file (`action.yml` or `action.yaml`) at the root." A metadata file in a sub-folder works but is "not automatically listed in the marketplace" ([publish in GitHub Marketplace](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/how-tos/create-and-publish-actions/publish-in-github-marketplace.md#L28-L34)). The same page asks that a Marketplace repo hold only "the metadata file, code, and files necessary for the action". No listing exists at `github.com/marketplace/actions/bytemark` (HTTP 404 on 2026-12-11).
- **A sub-folder action works with `uses:`.** The syntax is `{owner}/{repo}/{path}@{ref}` ([workflow syntax](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/reference/workflows-and-actions/workflow-syntax.md#L737-L748)).
- **Callers pin the root action by major tag.** `README.md` tells callers to use `Bytefloww1013/ByteMark@v2`. The repo has the tags `v0.1.0`, `v1`, `v2` and `v2.0.0`, and one release, `v2.0.0`. GitHub's guidance is to move the major tag to each release and to start a new major tag "for changes that will break existing workflows, such as changing an action's inputs" ([manage custom actions](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/how-tos/create-and-publish-actions/manage-custom-actions.md#L56-L61)).
- **Tags are repo-wide.** Two release streams in one repo need two tag shapes. `release-plz` names tags `{{ package }}-v{{ version }}` in a workspace with more than one public package, and `v{{ version }}` otherwise ([release-plz config](https://github.com/release-plz/release-plz/blob/c0f12c7ca21c034120b13c350c222bdae542847b/website/docs/config.md#L401-L410)). A harness workspace with one public package would get `v0.1.0` by default, and that tag already exists here.
- **The "Latest" release mark needs care with two streams.** Unless a release sets it, GitHub picks "Latest" automatically "based on date and version" (`gh release create --help`). `github/codeql-action` runs two streams in one repo (`v4.x.y` and `codeql-bundle-v2.x`). Its latest release is `codeql-bundle-v2.27.6`, published 2026-11-24, although `v4.39.6` was published on 2026-12-09.
- **The harness has two requirements that pull apart.** P3: the harness is a project of its own that can grow beyond ByteMark. P4: the harness runs beside OpenCode and replaces it only after it proves better on the replay set ([requirements](https://github.com/Bytefloww1013/ByteMark/blob/research/harness-design/research/harness-design/design/potential-requirements.md)).
- **Porting the ByteMark Action to Rust is large.** The ByteMark Action is about 4,700 lines of Python in `bytemark/` behind 46 inputs in `action.yml`. The study estimates that a Rust port of routing, scans and posting adds 3,000 to 4,500 production lines ([v1 scope and layout, section 2](https://github.com/Bytefloww1013/ByteMark/blob/research/harness-design/research/harness-design/design/v1-scope-and-layout.md#2-repository-layout)).
- **The harness and the ByteMark Action will share files.** In the v1 scope, the harness's `markdown` profile plugin reads `agents/*.md` and `skills/`. Its `json-file` sink writes the result file that `bytemark/post_review.py` reads through `RESULT_FILE` today.

## Decision

These invariants hold from the first harness pull request:

1. `action.yml` at the repo root is the only action metadata file. No `action.yml` or `action.yaml` goes under `harness/`.
2. Harness source lives only under `harness/`. That covers every `.rs` file, `Cargo.toml`, `Cargo.lock` and `rust-toolchain.toml`.
3. Harness tags have the shape `harness-vX.Y.Z`, set explicitly in the release configuration, never left to a tool default. The `release-plz` defaults (`<crate>-vX.Y.Z` or `vX.Y.Z`) both break this rule. ByteMark Action tags keep the shapes `vX.Y.Z` and `vX`. No other tag shape exists. A moving harness tag, if the release ticket adds one, amends this invariant and FF-0002-3.
4. Harness releases never take the "Latest" mark. ByteMark Action releases keep it.
5. The ByteMark Action runs the harness only from a released binary. One harness version and its SHA-256 checksum are pinned in one place in the ByteMark Action, at the Action's own commit. The ByteMark Action never builds `harness/` while a review runs.
6. Harness CI runs on changes to `harness/**` and on changes to the files the harness shares with the ByteMark Action: `agents/**` and `skills/**`, which it reads, and `bytemark/post_review.py`, which reads its output.

## Considered Options

- **Two products in one repo (chosen).** The ByteMark Action stays at the root on `vX` tags, and the harness gets `harness/` and `harness-vX.Y.Z` tags. Every current `uses:` reference keeps working, the harness gets its own version for P3, and the shared profile files and result format change in one pull request.
- **A `harness/` folder that shares the ByteMark Action's version.** The layout is the same, and only the tags differ. One version stream costs more than it saves:
  - The stability promises mix. `@v2` promises callers compatible inputs. The harness is pre-1.0, and its plugin API will change. Each experimental harness release becomes a `v2.x` release that every `@v2` caller receives, and a harness break either waits or forces `v3` on every caller.
  - The tagged commit is not the build commit. The ByteMark Action pins the binary's checksum at its own commit, so each release builds the binary, commits the checksum, and tags that second commit. That works, but the tag no longer names the commit the binary came from.
  - P3 fails, because the harness version means nothing outside ByteMark.
- **One Rust project that ports routing, scans and posting.** This option deletes the Python runtime and re-implements the 46 inputs of `action.yml`, which is a one-way door. It also replaces OpenCode before the replay set has measured anything, against P4 and the gate in [#23](https://github.com/Bytefloww1013/ByteMark/issues/23). The chosen layout can still reach it later with its own ADR.
- **A separate repo for the harness.** This option fits P3 best. While v1 is built, though, the profile files and the result format change on both sides at once, and two repos would need cross-repo CI for each change. The chosen layout can still get there later, because `git subtree split --prefix=harness` moves `harness/` with its history.
- **Do nothing yet.** The #12 spec cannot be build-ready without a layout, and its release and tag item stays blocked. Waiting gains no evidence, because the facts above are already checked.

## Coupling across the boundary

Each row names a place where the ByteMark Action and the harness must change together, and what keeps that change safe.

| # | Elements | Type | Degree | Verdict | Fix |
|---|---|---|---|---|---|
| 1 | Harness version and checksum pinned in the ByteMark Action, and the release asset they name | Value | 2 values, 1 place | Watch | One pin location, and a CI check that the pin matches a `harness-v*` release (FF-0002-5) |
| 2 | Harness `json-file` sink output, and `bytemark/post_review.py` reading `RESULT_FILE` | Meaning | 1 file format | Fix | A versioned schema with a contract test in both CIs. The format itself is open in #12. |
| 3 | Harness `markdown` profile plugin, and `agents/*.md` and `skills/` | Meaning | 8 agents, 9 skills | Watch | Harness CI loads every profile on each change to those paths (invariant 6) |
| 4 | Action tags and harness tags in one repo-wide namespace | Meaning | 2 streams | Fix | The tag shapes in invariant 3, checked by FF-0002-3 |
| 5 | The "Latest" release mark | Meaning | 2 streams | Fix | Invariant 4, checked by FF-0002-4 |

With one shared version, row 1 would become Name coupling, because the binary and the Action would share one tag. That is the one real gain of sharing a version. It does not outweigh putting every harness release in front of `@v2` callers.

## Why the door stays two-way

To undo the layout, split `harness/` into its own repo with `git subtree split --prefix=harness` or `git filter-repo`, then change the ByteMark Action's pin to download from the new repo. Callers of `Bytefloww1013/ByteMark@v2` see no change. Published `harness-v*` tags and releases stay here as history. If immutable releases are on, a released tag cannot be deleted, and its name cannot be reused.

The door turns one-way if any of these happens:

- An action metadata file under `harness/` gains `uses:` callers.
- Users outside this repo pin `harness-v*` release downloads from this repo.
- The ByteMark Action's own tags or `action.yml` move away from the root.

## Consequences

- Positive: no current `uses:` reference changes. The harness can release `harness-v0.x` as often as it needs without an Action release. Shared files change in one pull request.
- Costs we accept: two release streams to run, and a Rust toolchain in a Python repo's CI. Harness CI must track the shared paths. If ByteMark is ever listed on Marketplace, the Rust workspace conflicts with the guidance that a Marketplace repo holds only the files the action needs.
- For #12's release and tag item: the tag shapes are fixed. The release tooling, the binary assets, immutable releases and the moving harness tag, if any, stay open.
- For #12's `engine` item: the ByteMark Action keeps its root `action.yml`, so the choice of **review engine** can ship as a new optional input with OpenCode as its default. Its design stays open.
- For [#26](https://github.com/Bytefloww1013/ByteMark/issues/26): the v1 build goes in `harness/` with path-filtered CI, and its first release takes the tag `harness-v0.1.0`.
- The draft kernel ADR ([#20](https://github.com/Bytefloww1013/ByteMark/issues/20)) takes the next free number, `0003`, not `0002` as the follow-up on #13 planned.

## Fitness functions

| ID | Invariant | Check | Runs |
|---|---|---|---|
| FF-0002-1 | Only the root action metadata file exists | `git ls-files '*action.yml' '*action.yaml'` prints only `action.yml` | CI, passes today |
| FF-0002-2 | Rust lives only under `harness/` | `git ls-files '*.rs' '*Cargo.toml' '*Cargo.lock'` prints only paths under `harness/` | CI, from the first harness pull request |
| FF-0002-3 | Only two tag shapes exist | `git tag -l \| rg -v '^(v\d+(\.\d+){0,2}\|harness-v\d+\.\d+\.\d+)$'` prints nothing | Release workflow, passes today |
| FF-0002-4 | Harness releases never take "Latest" | `gh api repos/Bytefloww1013/ByteMark/releases/latest --jq .tag_name` starts with `v` | After each release, passes today |
| FF-0002-5 | The ByteMark Action runs only a pinned, released harness | `rg cargo action.yml` finds nothing, and a CI test checks that the pinned version names a `harness-v*` release whose asset matches the pinned checksum | CI, from the first Action release that pins a harness |

## Revisit when

- The harness beats the ByteMark Action on OpenCode on the replay set, and the maintainer wants to retire OpenCode. The one-project option then returns as a one-way door with its own ADR.
- The harness gains a user outside ByteMark. Move it to its own repo.
- ByteMark is listed on Marketplace, and the listing objects to the Rust workspace.
- Harness CI slows ByteMark Action pull requests beyond a limit the maintainer sets (TBD, owner: maintainer).
