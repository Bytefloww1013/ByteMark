# Harness repo layout: two products in one repo

- Status: Accepted, 2026-12-11. The door is two-way while the conditions under [Why the door stays two-way](#why-the-door-stays-two-way) hold.
- Decides: [Which repo layout holds the harness?](https://github.com/Bytefloww1013/ByteMark/issues/16), part of [Harness v1: chart the way to a build-ready spec](https://github.com/Bytefloww1013/ByteMark/issues/12).
- Scope: `action.yml`, `harness/**`, `.github/workflows/**`, release tags and GitHub releases.

The **harness** lives in this repo as a second product. It is a Cargo workspace under `harness/` with its own `harness-vX.Y.Z` tags. The **ByteMark Action** stays at the repo root: `action.yml`, the Python `bytemark/` package, and the `vX.Y.Z` and moving `vX` tags. The ByteMark Action runs the harness only as a released binary. It pins that binary by version and SHA-256, and it checks the SHA-256 before each run.

This ADR decides where the harness lives, not whether it is built. [#23](https://github.com/Bytefloww1013/ByteMark/issues/23) makes that choice: build the harness, try Rust tools as an MCP server inside OpenCode first, or stop. If #23 chooses to build, the harness runs beside OpenCode and replaces nothing.

## Context

These facts decide the layout. Each count and live fact below was checked on 2026-12-11 with the command beside it. The requirements and the port estimate come from the harness study on the `research/harness-design` branch.

- **Marketplace needs one action metadata file at the repo root.** GitHub's publishing rules say: "Each repository must contain a single action metadata file (`action.yml` or `action.yaml`) at the root." ByteMark's file is `action.yml`. A metadata file in a sub-folder works but is "not automatically listed in the marketplace" ([publish in GitHub Marketplace](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/how-tos/create-and-publish-actions/publish-in-github-marketplace.md#L28-L34)). The same page asks that a Marketplace repo hold only "the metadata file, code, and files necessary for the action". The listing URL `https://github.com/marketplace/actions/bytemark` returned HTTP 404 (`curl -s -o /dev/null -w '%{http_code}' <URL>`).
- **A sub-folder action works with `uses:`.** The syntax is `{owner}/{repo}/{path}@{ref}` ([workflow syntax](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/reference/workflows-and-actions/workflow-syntax.md#L737-L748)).
- **Callers reference the root action.** `README.md` recommends a major-tag pin, `Bytefloww1013/ByteMark@v2`. A root reference also resolves with a full commit SHA. A `uses:` reference reads the metadata file at its ref. A pin to a commit or a release tag keeps working while that commit stays in the repo. A moving tag such as `v2` keeps working while each commit it moves to holds the root `action.yml`. `git ls-remote --tags --refs origin` lists `v0.1.0`, `v1`, `v2` and `v2.0.0`, and `gh release list` shows one release, `v2.0.0`. GitHub's guidance is to move the major tag to each release and to start a new major tag "for changes that will break existing workflows, such as changing an action's inputs" ([manage custom actions](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/how-tos/create-and-publish-actions/manage-custom-actions.md#L56-L61)).
- **Tags are repo-wide.** Two release streams in one repo need two tag shapes. `release-plz` names tags `{{ package }}-v{{ version }}` in a workspace with more than one public package, and `v{{ version }}` otherwise ([release-plz config](https://github.com/release-plz/release-plz/blob/c0f12c7ca21c034120b13c350c222bdae542847b/website/docs/config.md#L401-L410)). A harness workspace with one public package would get `v0.1.0` by default, and that tag already exists here. A harness tag is also a valid ref for the root action, so `uses: Bytefloww1013/ByteMark@harness-v0.1.0` would run the root action at that tag's commit.
- **The "Latest" release mark needs care with two streams.** Unless the publisher passes `--latest`, `gh release create` leaves the mark "automatic based on date and version" (`gh release create --help`). Other publishing tools have their own defaults, so invariant 4 sets the mark explicitly whatever tool publishes. `github/codeql-action` runs two streams in one repo (`v4.x.y` and `codeql-bundle-v2.x`). `gh api repos/github/codeql-action/releases/latest` returns `codeql-bundle-v2.27.6`, published 2026-11-24. `gh api repos/github/codeql-action/releases/tags/v4.39.6` shows that `v4.39.6` was published later, on 2026-12-09.
- **The harness has two requirements that pull apart.** P3: the harness is a project of its own that can grow beyond ByteMark. P4: the harness runs beside OpenCode and replaces it only after it proves better on a measured test ([requirements](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/potential-requirements.md)).
- **Porting the ByteMark Action to Rust is large.** `bytemark/` holds 4,712 lines of Python (`cat bytemark/*.py | wc -l`). `action.yml` declares 46 inputs (`python3 -c "import yaml; print(len(yaml.safe_load(open('action.yml'))['inputs']))"`). The study's v1 scope estimates that a Rust port of routing, scans and posting adds 3,000 to 4,500 production lines.
- **The harness and the ByteMark Action will share files.** In the v1 scope, the harness's `markdown` plugin (the study's `Profile` plugin kind) reads the reviewer files `agents/*.md` and the skills in `skills/`. The Action picks the reviewer and the skills for each review from the review profiles in `workflows/*.json` (`bytemark/route.py:281`, `bytemark/prepare_config.py:153`). The harness's `json-file` sink writes a result file for `bytemark/post_review.py`. The harness must supply two review outputs: the result through `RESULT_FILE` and the review body through `REVIEW_BODY_FILE`. The poster also needs `ROUTE_FILE`, which the Action's routing step already passes (`action.yml:384`). The poster stops with an error if any of the three is missing (`bytemark/post_review.py:717`).

## Decision

These invariants hold from the first harness pull request. That pull request exists only if #23 chooses to build.

1. `action.yml` at the repo root is the only action metadata file. No other file named `action.yml` or `action.yaml` exists anywhere in the repo.
2. Harness source lives only under `harness/`. That covers every `.rs` file and every file named `Cargo.toml`, `Cargo.lock`, `rust-toolchain` or `rust-toolchain.toml`.
3. Each product publishes one tag shape set, and nothing else exists:
	- Harness releases: `harness-vX.Y.Z`, set explicitly in the release configuration, never left to a tool default. Neither `release-plz` default is safe. The single-package default `vX.Y.Z` collides with Action tags. The multi-package default `<package>-vX.Y.Z` gives `harness-vX.Y.Z` only while the publishing package is named `harness` and the workspace has more than one public package. If the harness uses `release-plz`, one crate owns the harness tag, and no other crate creates a git tag.
	- ByteMark Action releases: `vX.Y.Z`, and the moving major tag `vX`.
	- Each publisher checks its proposed tag against its own shapes before it creates the tag or the release. A harness publisher therefore cannot create `v0.1.1`, even though that name is a valid Action shape. A moving harness tag, if the release ticket adds one, amends this invariant and FF-0002-3.
4. Each publisher sets the "Latest" mark explicitly, so no tool default decides it. The harness publisher sets it to false. The ByteMark Action publisher sets it to true for each stable Action release.
5. The ByteMark Action runs the harness only from a released binary:
	- One harness version and its SHA-256 are pinned in one file of the ByteMark Action, read at the Action's own commit.
	- Before it runs the harness, the Action downloads the asset that the pin names from that exact `harness-vX.Y.Z` release and checks its SHA-256.
	- If the SHA-256 does not match, or the release or asset is missing, the Action does not run the harness. Source under `harness/` in the checkout does not change that.
	- The ByteMark Action never builds `harness/` while a review runs. The OpenCode path stays available.
6. Harness CI runs on every change to the harness or to the files it shares with the ByteMark Action, and no path filter can skip it:
	- The shared paths are `harness/**`, the reviewer files `agents/**` and the skills `skills/**` that the harness reads, the review profiles `workflows/**` that pick a reviewer and skills for each review, and `bytemark/post_review.py`, which reads the harness's output.
	- Harness CI is a job in the general pull request workflow, `.github/workflows/ci.yml`. That workflow runs on every pull request. Its `pull_request` trigger has no keys, so no branch, path or activity-type filter applies, and its `push` trigger names only `main` (`.github/workflows/ci.yml:3-6`). The harness job uses no path filter either, because GitHub matches path filters against at most the first 3,000 changed files ([Git diff comparisons](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/data/reusables/actions/workflows/triggering-a-workflow-paths5.md#L12)).
	- The harness job has no `if:`, `needs:`, `concurrency` or `continue-on-error`, so it starts on every pull request, and its failure fails the run. Its checkout sets only `fetch-depth: 2`, so it checks out the merge commit. Its first step, the selector, reads the full list of changed paths with the command under [Selector command](#selector-command). If any changed path is under a shared path, the later steps run. If `HEAD` is not the merge commit in `$GITHUB_SHA`, the command fails, or it lists no path, the later steps also run. Only a successful selector that finds no shared path skips them. If the selector step itself crashes, the job fails. On a push to `main`, the later steps always run.
	- When the later steps run, they take each review profile in `workflows/*.json`, which `bytemark/route.py` loads. The harness `markdown` plugin resolves the reviewer in the profile's `agent` field and the skills in its `skills` field. The plugin also loads each reviewer file `agents/*.md` and each skill file `skills/<name>/SKILL.md`. The job fails if any profile, reviewer or skill does not resolve or load. The scan scripts and other support files under `skills/` are not plugin inputs, because the Action's Python scans step runs the scans in v1. A change to them still makes the later steps run.
	- GitHub skips a `pull_request` run in two cases that no workflow key controls: the pull request has a merge conflict, or its head commit message holds a skip instruction such as `[skip ci]` ([pull_request event](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/reference/workflows-and-actions/events-that-trigger-workflows.md#L524), [skip workflow runs](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/how-tos/manage-workflow-runs/skip-workflow-runs.md#L21-L25)). A skipped required check stays pending and blocks the merge. The harness job is therefore a required check in branch protection. No test in this repo can read that setting.
	- The layout checks FF-0002-1 and FF-0002-2 run in the `verify` job of the same workflow on every pull request, so a misplaced file triggers them.

## Considered Options

- **Two products in one repo (chosen).** The ByteMark Action stays at the root on `vX` tags, and the harness gets `harness/` and `harness-vX.Y.Z` tags. Every current `uses:` reference keeps working, the harness gets its own version for P3, and the shared reviewer, skill and review profile files change in one pull request with the result format.
- **A `harness/` folder that shares the ByteMark Action's version.** The layout is the same, and only the tags differ. One version stream ties the two release cadences and version policies together:
	- Each harness release is also an Action release. Whether `@v2` callers receive it depends on the policy for moving `v2`. A harness change forces `v3` only if it breaks an input or output that the Action exposes, but the maintainer must make that call for each harness release.
	- If the Action pins the binary's checksum at its own commit, the release tag lands on the pin commit, after the build. A release attestation can still record the build commit, which is one more step to run.
	- P3 gets harder, because a version number that counts Action releases says little to a user outside ByteMark.
- **One Rust project that ports routing, scans and posting in v1.** This option deletes the Python runtime and re-implements the 46 inputs of `action.yml` in v1, which is a one-way door. It also replaces OpenCode before the replay set has measured anything, against P4 and the gate in #23. A staged port stays possible later with its own ADR.
- **A separate repo for the harness.** This option fits P3 best. While v1 is built, though, the reviewer and skill files and the result format change on both sides at once. Two repos would need cross-repo CI and a compatible, staged release on each side for each change. The chosen layout can still get there later, as [Why the door stays two-way](#why-the-door-stays-two-way) describes.
- **Do nothing yet.** The #12 spec cannot be build-ready without a layout, and its release and tag item stays blocked. Waiting gains no evidence, because the facts above are already checked.

## Coupling across the boundary

Each row names a place where the ByteMark Action and the harness must change together, and what keeps that change safe.

| # | Elements | Type | Degree | Verdict | Fix |
|---|---|---|---|---|---|
| 1 | Harness version and SHA-256 pinned in the ByteMark Action, and the release asset they name | Value | 2 values, 1 place | Fix | One pin file, a SHA-256 check before each run (invariant 5), and FF-0002-5 |
| 2 | Harness output, and `bytemark/post_review.py` reading `RESULT_FILE` and `REVIEW_BODY_FILE` | Meaning | 2 review outputs | Fix | A versioned schema for the result file, and a contract test that passes harness output through the current poster in a stubbed run. The test supplies `ROUTE_FILE` from an existing routing fixture, as `tests/test_run_and_post.py` does. If the harness writes only the result file, the Action's adapter writes the body file. The format and the adapter stay open in #12. |
| 3 | Harness `markdown` plugin, the reviewer files `agents/*.md` and the skills in `skills/` that it reads, and the review profiles in `workflows/*.json` that pick them for the Action | Meaning | 8 reviewers, 9 skills, 7 review profiles (`ls agents/*.md \| wc -l`, `ls -d skills/*/ \| wc -l`, `ls workflows/*.json \| wc -l`) | Watch | Harness CI runs on every change to those paths and loads each profile, reviewer file and `SKILL.md` through the plugin (invariant 6, FF-0002-6) |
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

Outside consumers make the old releases permanent, and the export stays possible. The export keeps every existing commit pin and release pin working while this repo keeps those commits, tags and releases. A consumer that pins a `harness-v*` download from this repo, or references the root action at a harness tag, keeps working only while those releases and tags stay here.

The door turns one-way if either of these happens, because a ref that callers use would then lose the metadata file they reference:

- An action metadata file under `harness/` gains `uses:` callers. Invariant 1 forbids such a file. A caller on a moving ref breaks when that ref moves to a commit without the file. A caller pinned to a commit or a release tag keeps working while that commit stays.
- The ByteMark Action's own tags or `action.yml` move away from the root. A moving tag such as `v2` breaks every caller on it when it moves to a commit without the root `action.yml`, or when it is deleted.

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

No CI job runs these checks yet. The queries in FF-0002-1 to FF-0002-4 pass on today's files, tags and release. FF-0002-3 and FF-0002-4 also need publisher steps, and the repo has no release workflow yet. FF-0002-5 and FF-0002-6 start with the harness work. This ADR specifies them, and no test for them exists yet.

| ID | Invariant | Check | Runs |
|---|---|---|---|
| FF-0002-1 | Only the root action metadata file exists | The [layout check script](#layout-check-script) prints `FF-0002-1 [b'action.yml']`: the only tracked file named `action.yml` or `action.yaml`, at any depth, is the root `action.yml` | The `verify` job of the general pull request CI. The script exits 0 on today's files. |
| FF-0002-2 | Rust lives only under `harness/` | The same script prints `FF-0002-2 []`: no tracked `.rs` file, and no tracked file named `Cargo.toml`, `Cargo.lock`, `rust-toolchain` or `rust-toolchain.toml`, lies outside `harness/` | The `verify` job of the general pull request CI. The script exits 0 on today's files. |
| FF-0002-3 | Each product publishes only its own tag shapes | Before it creates a tag, the harness publisher requires `^harness-v[0-9]+\.[0-9]+\.[0-9]+$`. The Action publisher requires `^v[0-9]+\.[0-9]+\.[0-9]+$` for a release and `^v[0-9]+$` for the major tag. An audit reads the full remote list with `git ls-remote --tags --refs origin`, fails if that read fails, and fails on any name that matches none of the three shapes. | Each release workflow, before it publishes. The audit query passes on today's tags. |
| FF-0002-4 | Harness releases never take "Latest" | The harness publisher passes "Latest" as false, and the Action publisher passes it as true. After a harness release, `gh api repos/Bytefloww1013/ByteMark/releases/latest --jq .tag_name` returns an Action tag that matches `^v[0-9]+\.[0-9]+\.[0-9]+$`, never a harness tag. The check reads "Latest" before the release and lists the Action releases published after that read. It expects the newest of them, or the value it read before if there is none, so an Action release that runs at the same time does not fail it. After an Action release, the query returns the new Action tag. | Each release workflow, after it publishes. The query returns `v2.0.0`, the only release, today. |
| FF-0002-5 | The ByteMark Action runs only a pinned, released harness | The [harness run test](#harness-run-test) runs the Action's steps in order and traces every program and download each step starts. It checks each step against a list it holds, and it checks that only the harness step starts the harness, and only the verified stub. | A required check from the first pull request that lets the Action run the harness, and on each Action release after it |
| FF-0002-6 | Harness CI cannot skip a relevant change | The [harness CI test](#harness-ci-test) runs the selector on fixture repos and compares the workflow file with exact values. When the later steps run, they load each review profile with its reviewer and skills, each `agents/*.md` and each `skills/<name>/SKILL.md` through the plugin. | The selector test in the `verify` job, and the harness job, from the first harness pull request |

### Layout check script

FF-0002-1 and FF-0002-2 run as one script from the repo root. It reads the raw path bytes from `git ls-files -z`, so Git's quoting of unusual names cannot hide a file. It fails if Git fails.

```sh
python3 - <<'PY'
import subprocess
import sys

out = subprocess.run(["git", "ls-files", "-z"], check=True, capture_output=True).stdout
paths = [p for p in out.split(b"\0") if p]

def name(path):
	return path.rsplit(b"/", 1)[-1]

meta = [p for p in paths if name(p) in (b"action.yml", b"action.yaml")]
rust = [
	p for p in paths
	if (p.endswith(b".rs") or name(p) in (b"Cargo.toml", b"Cargo.lock", b"rust-toolchain", b"rust-toolchain.toml"))
	and not p.startswith(b"harness/")
]
print("FF-0002-1", meta)
print("FF-0002-2", rust)
sys.exit(0 if meta == [b"action.yml"] and not rust else 1)
PY
```

The script passes only when it exits 0 and prints exactly:

```text
FF-0002-1 [b'action.yml']
FF-0002-2 []
```

A missing root `action.yml`, a second metadata file, or a Rust file outside `harness/` makes it exit 1 and print the offending paths.

### Harness run test

FF-0002-5 runs each step of `action.yml` in order through its whole `run:` string, as a review in harness mode runs it. Which steps run in harness mode belongs to the `engine` design that #12 leaves open. The test covers every step that runs, not only the harness step, because the existing helpers already start programs.

- **Setup.** The checkout holds `harness/` source and a pin file that differs from the Action's. The release asset is a stub. Each case also offers a later `harness-v*` release and an asset with a similar name. The Python interpreter, the helpers, the bundled scan scripts and `git` run for real. `gh`, `npm`, the OpenCode installer and the OpenCode binary are stubs, and a fake server answers every download.
- **Trace.** An OS-level trace records every `execve` in each step's process tree, with its whole argument vector, for example `strace -f -s 4096 -e trace=execve` on the Linux runner, which keeps whole arguments. It sees the programs that a helper's children start, in any language, such as the `git` calls of the scan scripts. A recorder in front of the fake server records every download.
- **Lists per step.** The test holds, for each step, patterns for the whole argument vectors that the step may start, and the downloads it may make. A program name alone never passes. For example, `bash` passes only as `bash <downloaded installer> --version <version> --no-modify-path`, so `bash harness/build.sh` fails. Any other argument vector or download fails the test, so a build fails it. Today's helpers start the following, found with `rg` for `subprocess`, `os.system`, `os.exec`, `posix_spawn` and `urlopen` in `bytemark/`, `scripts/` and `skills/*/scans/`:
	- `route`: `gh api graphql` and `gh api --paginate` (`bytemark/route.py:91`, `bytemark/route.py:177`).
	- `version`: a download of OpenCode release data (`bytemark/opencode_version.py:77`).
	- `install`: `npm install` of `@opencode/cli@<version>`, or a download of the OpenCode installer and `bash <installer> --version <version> --no-modify-path`. Then the OpenCode binary with `--version` (`bytemark/install.py:42`, `:80`, `:95`, `:134`).
	- `pending` and `finalize`: `gh api --method POST` on the commit status (`bytemark/common.py:332`).
	- `scans`: the Python interpreter with `-I` on a bundled scan script, or a bundled scan executable, with `--repo . --base <ref>` (`bytemark/scans.py:663`, `:665`). The scan scripts start only `git -C <repo>` (for example `skills/docs-drift-review/scans/docs-manifest.py:46`).
	- `run`: the OpenCode binary with `run` (`bytemark/run_opencode.py:575`, `:619`).
	- `post`: `git -C <repo> diff`, `gh api --method POST` on the review, and the commit status call (`bytemark/post_review.py:491`, `:559`, `:680`).
- **The harness.** The verified stub is the only harness program, and only the harness step starts it. With a matching SHA-256, that step requests one asset: the asset that the pin file under the Action's own path names, from that exact `harness-vX.Y.Z` release. With a SHA-256 mismatch, a missing release or a missing asset, the harness step fails, and no step starts the harness. No step requests the competing release or asset.
- **Changed helper.** One case copies the checkout, adds a `cargo build` launch to an existing helper such as `install`, and leaves `action.yml` unchanged. The test must fail on that copy.
- **Step list.** The test also compares each step of `action.yml` with an exact list it holds. A step passes only if its whole `run:` string is `python3 -I "${ACTION_PATH}/scripts/bytemark.py" <command>` with `<command>` in the test's set, or if the step matches a list entry by name and by its whole `run:` string or `uses:` reference. Today the set is `route`, `version`, `install`, `prepare`, `pending`, `scans`, `run`, `post`, `finalize` and `collect-logs` (`scripts/bytemark.py:31`). The list holds the Python version check, the four `uses:` steps and the cleanup step. The `uses:` steps run code from other repositories, which the test does not run, so the list is their only check. A new or changed step, such as a `bytemark.py build-harness` call or a `run:` that adds a build after the call, fails the test until a reviewed change adds it.

### Harness CI test

FF-0002-6 has two tests in the `verify` job, a load check in the harness job, and one setting outside the repo.

- **Selector fixtures.** A test runs the selector, with its real command and its `HEAD` check, on fixture repos. Each fixture holds a pull request merge commit, is cloned at depth 2, and sets `GITHUB_SHA` to that commit. The fixtures are one isolated change under each shared path in invariant 6, a file renamed out of `agents/`, a merge of more than 3,000 changed files whose only shared path sorts last, and a change to `README.md` alone. The later steps run for every fixture except the `README.md` one. The later steps also run in four more cases:
	- A depth-1 clone, where the command fails.
	- A merge with no changed path.
	- A push to `main` that changes only `README.md`.
	- A depth-2 clone of the pull request's head instead of the merge commit, where the last of several commits changes only `README.md`. The command succeeds there and lists only `README.md`, so only the `HEAD` check makes the later steps run.
- **Workflow values.** A test compares `.github/workflows/ci.yml` with exact values, not with a list of forbidden keys:
	- The `on` mapping holds exactly `push` with `branches: [main]`, and `pull_request` with no value. PyYAML reads the key `on` as the boolean `True`, so the test reads it by that key.
	- Neither the workflow nor the harness job has `concurrency`. The harness job's keys come from a set the test holds, which leaves out `if`, `needs` and `continue-on-error`.
	- The harness job's checkout step is `actions/checkout` with `with:` exactly `fetch-depth: 2`, so it sets no `ref`.
	- The selector step has no `if:` and no `continue-on-error`. Each later step has an `if:` equal to the one selector condition the test holds, and no `continue-on-error`. The selector fixtures show that this condition is true on a push to `main`.
- **Loader.** When the later steps run, they load the inputs that invariant 6 names through the harness `markdown` plugin.
- **Required check.** Branch protection makes the harness job a required check, so a run that GitHub skips leaves it pending. No test in this repo can read that setting.

### Selector command

On a pull request, `actions/checkout` fetches one commit by default, the merge commit of the pull request into its base branch ([checkout README](https://github.com/actions/checkout/blob/11d5960a326750d5838078e36cf38b85af677262/README.md#L7), [merge commit default](https://github.com/actions/checkout/blob/11d5960a326750d5838078e36cf38b85af677262/README.md#L277), [`fetch-depth` default](https://github.com/actions/checkout/blob/11d5960a326750d5838078e36cf38b85af677262/README.md#L113)). The selector lists every path that the merge commit changes against the base:

```sh
git diff --name-only --no-renames -z HEAD^1 HEAD
```

- On a pull request, the selector first compares `git rev-parse HEAD` with `$GITHUB_SHA`. For `pull_request`, `GITHUB_SHA` is the last merge commit of the pull request's merge branch ([pull_request event](https://github.com/github/docs/blob/6c6156e23d1f3cd3a4425a4d1b0575c101895c78/content/actions/reference/workflows-and-actions/events-that-trigger-workflows.md#L520)). If they differ, the checkout is not the merge commit, and the later steps run. Without that check, a depth-2 checkout of the pull request's head would pass, because the command succeeds and lists only the paths of the last commit.
- The harness job checks out with `fetch-depth: 2`. At that depth the merge commit's first parent, the base, is present. With the default depth of 1, `HEAD^1` is missing, the command fails, and the later steps run.
- `--no-renames` lists both the old and the new path of a moved file, so a file moved out of `agents/` still counts as a change under `agents/`.
- `-z` keeps unusual path names intact.

## Revisit when

- The harness beats the ByteMark Action on OpenCode on the replay set, and the maintainer wants to retire OpenCode. The one-project option then returns as a one-way door with its own ADR.
- The harness gains a user outside ByteMark. Move it to its own repo before more outside pins point at this repo.
- ByteMark is listed on Marketplace, and the listing objects to the Rust workspace.
- Harness CI slows ByteMark Action pull requests beyond a limit the maintainer sets (TBD, owner: maintainer).
