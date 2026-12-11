# Harness repo layout: two products in one repo

- Status: Accepted, 2026-12-11. The door is two-way while the conditions under [Why the door stays two-way](#why-the-door-stays-two-way) hold.
- Decides: [Which repo layout holds the harness?](https://github.com/Bytefloww1013/ByteMark/issues/16), part of [Harness v1: chart the way to a build-ready spec](https://github.com/Bytefloww1013/ByteMark/issues/12).
- Scope: `action.yml`, `harness/**`, `.github/workflows/**`, release tags and GitHub releases.

The **harness** lives in this repo as a second product. It is a Cargo workspace under `harness/` with its own `harness-vX.Y.Z` tags. The **ByteMark Action** stays at the repo root: `action.yml`, the Python `bytemark/` package, and the `vX.Y.Z` and moving `vX` tags. The ByteMark Action runs the harness only as a released binary. It pins that binary by version and SHA-256, and it checks the SHA-256 before each run.

This ADR decides where the harness lives, not whether it is built. [#23](https://github.com/Bytefloww1013/ByteMark/issues/23) makes that choice: build the harness, try Rust tools as an MCP server inside OpenCode first, or stop. If #23 chooses to build, the harness runs beside OpenCode and replaces nothing.

## Context

These facts decide the layout. Each count and live fact below was checked on 2026-12-11 with the command beside it. The requirements and the port estimate come from the harness study on the `research/harness-design` branch.

- **Marketplace lists only a root `action.yml`.** GitHub's publishing rules say: "Each repository must contain a single action metadata file (`action.yml` or `action.yaml`) at the root." A metadata file in a sub-folder works but is "not automatically listed in the marketplace" ([publish in GitHub Marketplace](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/how-tos/create-and-publish-actions/publish-in-github-marketplace.md#L28-L34)). The same page asks that a Marketplace repo hold only "the metadata file, code, and files necessary for the action". The listing URL `https://github.com/marketplace/actions/bytemark` returned HTTP 404 (`curl -s -o /dev/null -w '%{http_code}' <URL>`).
- **A sub-folder action works with `uses:`.** The syntax is `{owner}/{repo}/{path}@{ref}` ([workflow syntax](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/reference/workflows-and-actions/workflow-syntax.md#L737-L748)).
- **Callers reference the root action.** `README.md` recommends a major-tag pin, `Bytefloww1013/ByteMark@v2`. A root reference also resolves with a full commit SHA. Both kinds keep working while `action.yml` stays at the root. `git ls-remote --tags --refs origin` lists `v0.1.0`, `v1`, `v2` and `v2.0.0`, and `gh release list` shows one release, `v2.0.0`. GitHub's guidance is to move the major tag to each release and to start a new major tag "for changes that will break existing workflows, such as changing an action's inputs" ([manage custom actions](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/how-tos/create-and-publish-actions/manage-custom-actions.md#L56-L61)).
- **Tags are repo-wide.** Two release streams in one repo need two tag shapes. `release-plz` names tags `{{ package }}-v{{ version }}` in a workspace with more than one public package, and `v{{ version }}` otherwise ([release-plz config](https://github.com/release-plz/release-plz/blob/c0f12c7ca21c034120b13c350c222bdae542847b/website/docs/config.md#L401-L410)). A harness workspace with one public package would get `v0.1.0` by default, and that tag already exists here. A harness tag is also a valid ref for the root action, so `uses: Bytefloww1013/ByteMark@harness-v0.1.0` would run the root action at that tag's commit.
- **The "Latest" release mark needs care with two streams.** Unless a release sets it, GitHub picks "Latest" automatically "based on date and version" (`gh release create --help`). `github/codeql-action` runs two streams in one repo (`v4.x.y` and `codeql-bundle-v2.x`). `gh api repos/github/codeql-action/releases/latest` returns `codeql-bundle-v2.27.6`, published 2026-11-24. `gh api repos/github/codeql-action/releases/tags/v4.39.6` shows that `v4.39.6` was published later, on 2026-12-09.
- **The harness has two requirements that pull apart.** P3: the harness is a project of its own that can grow beyond ByteMark. P4: the harness runs beside OpenCode and replaces it only after it proves better on a measured test ([requirements](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md)).
- **Porting the ByteMark Action to Rust is large.** `bytemark/` holds 4,712 lines of Python (`cat bytemark/*.py | wc -l`). `action.yml` declares 46 inputs (`python3 -c "import yaml; print(len(yaml.safe_load(open('action.yml'))['inputs']))"`). The study's v1 scope estimates that a Rust port of routing, scans and posting adds 3,000 to 4,500 production lines.
- **The harness and the ByteMark Action will share files.** In the v1 scope, the harness's `markdown` profile plugin reads `agents/*.md` and `skills/`. Its `json-file` sink writes a result file for `bytemark/post_review.py`. The poster reads two files, the result through `RESULT_FILE` and the review body through `REVIEW_BODY_FILE`, and it stops with an error if either is missing (`bytemark/post_review.py:718`).

## Decision

These invariants hold from the first harness pull request. That pull request exists only if #23 chooses to build.

1. `action.yml` at the repo root is the only action metadata file. No other file named `action.yml` or `action.yaml` exists anywhere in the repo.
2. Harness source lives only under `harness/`. That covers every `.rs` file and every file named `Cargo.toml`, `Cargo.lock`, `rust-toolchain` or `rust-toolchain.toml`.
3. Each product publishes one tag shape set, and nothing else exists:
	- Harness releases: `harness-vX.Y.Z`, set explicitly in the release configuration, never left to a tool default. The `release-plz` defaults (`<crate>-vX.Y.Z` or `vX.Y.Z`) both break this rule. If the harness uses `release-plz`, one crate owns the harness tag, and no other crate creates a git tag.
	- ByteMark Action releases: `vX.Y.Z`, and the moving major tag `vX`.
	- Each publisher checks its proposed tag against its own shapes before it creates the tag or the release. A harness publisher therefore cannot create `v0.1.1`, even though that name is a valid Action shape. A moving harness tag, if the release ticket adds one, amends this invariant and FF-0002-3.
4. Each publisher sets the "Latest" mark explicitly, so no tool default decides it. The harness publisher sets it to false. The ByteMark Action publisher sets it to true for each stable Action release.
5. The ByteMark Action runs the harness only from a released binary:
	- One harness version and its SHA-256 are pinned in one file of the ByteMark Action, read at the Action's own commit.
	- Before it runs the harness, the Action downloads the asset that the pin names from that exact `harness-vX.Y.Z` release and checks its SHA-256.
	- If the SHA-256 does not match, or the release or asset is missing, the Action does not run the harness. Source under `harness/` in the checkout does not change that.
	- The ByteMark Action never builds `harness/` while a review runs. The OpenCode path stays available.
6. Harness CI runs on changes to `harness/**` and on changes to the files the harness shares with the ByteMark Action: `agents/**` and `skills/**`, which it reads, and `bytemark/post_review.py`, which reads its output. When harness CI runs, it loads every profile. The layout checks FF-0002-1 and FF-0002-2 run in the general pull request CI on every pull request, so a misplaced file triggers them.

## Considered Options

- **Two products in one repo (chosen).** The ByteMark Action stays at the root on `vX` tags, and the harness gets `harness/` and `harness-vX.Y.Z` tags. Every current `uses:` reference keeps working, the harness gets its own version for P3, and the shared profile files and result format change in one pull request.
- **A `harness/` folder that shares the ByteMark Action's version.** The layout is the same, and only the tags differ. One version stream ties the two release cadences and version policies together:
	- Each harness release is also an Action release. Whether `@v2` callers receive it depends on the policy for moving `v2`. A harness change forces `v3` only if it breaks an input or output that the Action exposes, but the maintainer must make that call for each harness release.
	- If the Action pins the binary's checksum at its own commit, the release tag lands on the pin commit, after the build. A release attestation can still record the build commit, which is one more step to run.
	- P3 gets harder, because a version number that counts Action releases says little to a user outside ByteMark.
- **One Rust project that ports routing, scans and posting in v1.** This option deletes the Python runtime and re-implements the 46 inputs of `action.yml` in v1, which is a one-way door. It also replaces OpenCode before the replay set has measured anything, against P4 and the gate in #23. A staged port stays possible later with its own ADR.
- **A separate repo for the harness.** This option fits P3 best. While v1 is built, though, the profile files and the result format change on both sides at once. Two repos would need cross-repo CI and a compatible, staged release on each side for each change. The chosen layout can still get there later, as [Why the door stays two-way](#why-the-door-stays-two-way) describes.
- **Do nothing yet.** The #12 spec cannot be build-ready without a layout, and its release and tag item stays blocked. Waiting gains no evidence, because the facts above are already checked.

## Coupling across the boundary

Each row names a place where the ByteMark Action and the harness must change together, and what keeps that change safe.

| # | Elements | Type | Degree | Verdict | Fix |
|---|---|---|---|---|---|
| 1 | Harness version and SHA-256 pinned in the ByteMark Action, and the release asset they name | Value | 2 values, 1 place | Fix | One pin file, a SHA-256 check before each run (invariant 5), and FF-0002-5 |
| 2 | Harness output, and `bytemark/post_review.py` reading `RESULT_FILE` and `REVIEW_BODY_FILE` | Meaning | 2 files | Fix | A versioned schema for the result file, and a contract test that passes harness output through the current poster in a stubbed run. If the harness writes only the result file, the Action's adapter writes the body file. The format and the adapter stay open in #12. |
| 3 | Harness `markdown` profile plugin, and `agents/*.md` and `skills/` | Meaning | 8 agents, 9 skills (`ls agents/*.md \| wc -l`, `ls -d skills/*/ \| wc -l`) | Watch | Harness CI runs on changes to those paths and loads every profile (invariant 6, FF-0002-6) |
| 4 | Action tags and harness tags in one repo-wide namespace | Meaning | 2 streams | Fix | The tag shapes and the publisher check in invariant 3, and FF-0002-3 |
| 5 | The "Latest" release mark | Meaning | 2 streams | Fix | The explicit setting in invariant 4, and FF-0002-4 |

With one shared version, row 1 would become Name coupling, because the binary and the Action would share one tag. That is the one real gain of sharing a version. It does not outweigh tying every harness release to the Action's release cadence.

## Why the door stays two-way

To undo the layout, move the harness to its own repo in this order:

1. Export `harness/` with its history, with `git subtree split --prefix=harness` or `git filter-repo`. The export holds only `harness/`. The release workflow, the shared profiles and the posting contract tests live outside it.
2. In the new repo, recreate the harness publisher with its tag and "Latest" checks. Give it a versioned copy of the profiles and the contract fixtures, or a pinned source for them.
3. Publish a harness release from the new repo, and check its asset and SHA-256.
4. Change the ByteMark Action's pin to that asset in a normal Action release.
5. Keep the `harness-v*` releases and assets in this repo. Older Action commits still download them.

Callers of `Bytefloww1013/ByteMark@v2` see no change. If immutable releases are on, a released tag is locked while its release exists. If the release is deleted, the tag can be deleted too, but its name can never be reused ([immutable releases](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/code-security/concepts/supply-chain-security/immutable-releases.md#L22)).

Outside consumers make the old releases permanent, and the export stays possible. A consumer that pins a `harness-v*` download from this repo, or references the root action at a harness tag, keeps working only while those releases and tags stay here.

The door turns one-way if either of these happens:

- An action metadata file under `harness/` gains `uses:` callers.
- The ByteMark Action's own tags or `action.yml` move away from the root.

## Consequences

- Positive: no current `uses:` reference changes. The harness can release `harness-v0.x` as often as it needs without an Action release. Shared files change in one pull request.
- Costs we accept: two release streams to run, each with its own tag and "Latest" checks, and a Rust toolchain in a Python repo's CI. Harness CI must track the shared paths. If ByteMark is ever listed on Marketplace, the Rust workspace conflicts with the guidance that a Marketplace repo holds only the files the action needs.
- Three later decisions stay separate, and this ADR makes none of them:
	- #23 chooses whether to build the harness at all. If it chooses MCP tools first or stop, `harness/` is not created, and FF-0002-1 to FF-0002-4 still apply to the layout and the tags.
	- [#26](https://github.com/Bytefloww1013/ByteMark/issues/26) sets the v1 exit test: on the replay set, recall at least that of the ByteMark Action on OpenCode, and no more false findings.
	- Retiring OpenCode is a later decision under P4, with its own ADR.
- For #12's release and tag item: the tag shapes, the publisher tag check and the explicit "Latest" setting are fixed. The release tooling, the binary assets, immutable releases and the moving harness tag, if any, stay open.
- For #12's `engine` item: the ByteMark Action keeps its root `action.yml`, so the choice of **review engine** can ship as a new optional input with OpenCode as its default. Its design stays open.
- For #12's CI item: FF-0002-1 to FF-0002-6 add to the list of checks. Which kernel checks (FF-0001-1 to FF-0001-9) run in CI stays open.
- For #26, if #23 opens it: the v1 build goes in `harness/`, with CI on the paths in invariant 6. Its first release takes the tag `harness-v0.1.0`.
- The draft kernel ADR ([#20](https://github.com/Bytefloww1013/ByteMark/issues/20)) takes the next free number, `0003`, not `0002` as the follow-up on #13 planned.

## Fitness functions

No CI job runs these checks yet. The queries in FF-0002-1 to FF-0002-4 pass on today's files, tags and release. FF-0002-3 and FF-0002-4 also need publisher steps, and the repo has no release workflow yet. FF-0002-5 and FF-0002-6 start with the harness work.

| ID | Invariant | Check | Runs |
|---|---|---|---|
| FF-0002-1 | Only the root action metadata file exists | `git ls-files \| rg '(^\|/)action\.ya?ml$'` prints only `action.yml` | General pull request CI. The query passes on today's files. |
| FF-0002-2 | Rust lives only under `harness/` | `git ls-files \| rg '(\.rs\|(^\|/)(Cargo\.toml\|Cargo\.lock\|rust-toolchain(\.toml)?))$' \| rg -v '^harness/'` prints nothing | General pull request CI. The query passes on today's files. |
| FF-0002-3 | Each product publishes only its own tag shapes | Before it creates a tag, the harness publisher requires `^harness-v[0-9]+\.[0-9]+\.[0-9]+$`. The Action publisher requires `^v[0-9]+\.[0-9]+\.[0-9]+$` for a release and `^v[0-9]+$` for the major tag. An audit reads the full remote list with `git ls-remote --tags --refs origin`, fails if that read fails, and fails on any name that matches none of the three shapes. | Each release workflow, before it publishes. The audit query passes on today's tags. |
| FF-0002-4 | Harness releases never take "Latest" | The harness publisher passes "Latest" as false, and the Action publisher passes it as true. After a harness release, `gh api repos/Bytefloww1013/ByteMark/releases/latest --jq .tag_name` returns the Action release that held "Latest" before it. After an Action release, it returns the new Action tag. | Each release workflow, after it publishes. The query returns `v2.0.0`, the only release, today. |
| FF-0002-5 | The ByteMark Action runs only a pinned, released harness | A CI test runs the Action's harness entry point through its own scripts. A pinned asset with a matching SHA-256 runs. A SHA-256 mismatch and a missing release both stop before the harness runs, also with `harness/` source in the checkout. `rg -i cargo action.yml scripts bytemark` finds nothing. | A required check from the first pull request that lets the Action run the harness, and on each Action release after it |
| FF-0002-6 | Harness CI covers the shared files | A test reads the harness workflow's pull request path filter, checks that it lists `harness/**`, `agents/**`, `skills/**` and `bytemark/post_review.py`, and checks that the job loads every profile under `agents/` and `skills/` | CI, from the first harness pull request |

## Revisit when

- The harness beats the ByteMark Action on OpenCode on the replay set, and the maintainer wants to retire OpenCode. The one-project option then returns as a one-way door with its own ADR.
- The harness gains a user outside ByteMark. Move it to its own repo before more outside pins point at this repo.
- ByteMark is listed on Marketplace, and the listing objects to the Rust workspace.
- Harness CI slows ByteMark Action pull requests beyond a limit the maintainer sets (TBD, owner: maintainer).
