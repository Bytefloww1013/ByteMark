---
description: Build-ready specification for ByteMark harness v1 config, routing, sink format, and CI fitness functions.
---

# Harness v1 spec

- Status: ready to build, 2026-12-12.
- Charts: [Harness v1: chart the way to a build-ready spec](https://github.com/Bytefloww1013/ByteMark/issues/12). Builds: [Build harness v1 from the wayfinder spec](https://github.com/Bytefloww1013/ByteMark/issues/26).
- Gate: [#23](https://github.com/Bytefloww1013/ByteMark/issues/23#issuecomment-7639583435) decided that harness v1 comes first, so the build under #26 starts from this spec. The old #12 note "build only after the gate opens" is met. #23 also says that the #22 result can reopen that order. Its example is A1 triggering #25 and A2 or A2s then meeting its threshold. #22 met #25 trigger 1, but its results cover A1 only, and #23 is still closed.

This spec collects the decisions that make the **harness** build-ready. Each decision lives in its issue comment or ADR. The spec gives the gist and links the source, so the source stays the one place to change. Where this spec and a linked decision differ, the decision wins, and the spec needs a fix.

## Problem statement

In `v2`, the **ByteMark Action** reviews pull requests by default through OpenCode, a **review engine** that ByteMark does not own. On 2026-12-11 the maintainer [made the harness the goal](https://github.com/Bytefloww1013/ByteMark/issues/12#issuecomment-7639149967). The harness is the target review engine and the default from `v3.0.0`. OpenCode is the interim review engine and the baseline. The first replay-set run ([#22](https://github.com/Bytefloww1013/ByteMark/issues/22#issuecomment-7641559768)) showed one cost of the interim engine. In 3 strict misses, OpenCode cut a long `git diff` output, and the cut hid the bug's code.

The decisions for the harness sit in about twenty issues and three ADRs. A build ticket that starts from those comments has to find which answer is current, which one an amendment replaced, and which open points a later comment settled. The build needs one document that says what v1 is, what each part must do and how each part is tested.

## Solution

Harness v1 is a Rust review engine in `harness/`, built from a small kernel and plugins ([ADR-0003](adr/0003-plugin-kernel-shape.md)). It ships as a released binary that the ByteMark Action pins by version and SHA-256 ([ADR-0002](adr/0002-harness-repo-layout.md)). An operator picks it with a new `engine` input. OpenCode is the default in `v2`. The harness becomes the default in `v3.0.0`, because it met the switch condition on the replay set.

For an operator, a harness review looks like an OpenCode review. The harness writes the same result block and review body. The Action normalizes the result with the same function, scores Merge Risk with the same rules and posts with the same poster. The harness differs in what it guarantees. The kernel enforces four safety rules that no repo config can relax. Repo config is data only and loads from the base commit. The model's shell runs only inside a sandbox that holds no secret and has no network.

## User stories

1. As an operator, I want to pick the review engine with one `engine` input, so that I can try the harness without changing the rest of my workflow.
2. As an operator, I want `opencode` to stay the default engine in `v2` until the harness meets the switch condition, so that my reviews do not change before the harness is measured.
3. As an operator, I want the job to fail when the harness binary cannot run, so that a supply-chain fault never hides behind a normal review.
4. As an operator on an unsupported runner, I want the error to name my platform and point to `engine: opencode`, so that I know how to get a review.
5. As an operator, I want a warning for each OpenCode-only input that I set under `engine: harness`, so that I know which settings the harness ignores.
6. As an operator, I want `allow-bash: "false"` to turn off the harness shell too, so that one input keeps its meaning for both engines.
7. As an operator, I want my `review.yaml` to win over the Action's inputs, so that the file I wrote is the file that applies.
8. As an operator, I want repo config to only tighten what I set, so that a repo cannot widen a limit or turn back on a plugin that I turned off.
9. As an operator, I want a named grant for each relaxed safety rule, with a warning in the job log and the step summary, so that every relaxation is visible.
10. As an operator, I want to add a non-secret environment variable to the shell sandbox by name, so that tests that need it can run.
11. As an operator, I want the loader to refuse a grant for a secret name, so that no grant can put a provider key into the sandbox.
12. As an operator, I want each run to print the merged config with secrets removed and the layer that set each value, so that I can see why a value applies.
13. As an operator, I want one time budget for the whole run, so that a model chain cannot run for the sum of every model's timeout.
14. As an operator, I want a provider failure to move to the next model in the model chain, so that one bad provider does not fail the review.
15. As an operator, I want every failed attempt in the job log and the step summary, so that a working fallback does not hide a 401.
16. As an operator, I want a failed run to post no review and to write no result, so that an empty review never reads as "nothing found".
17. As an operator, I want the shell denied with a warning when the sandbox cannot start, so that no command ever runs outside the sandbox.
18. As an operator, I want a one-command time limit that I can set, so that one stuck test cannot use the whole run budget.
19. As a repo owner, I want to change review profiles, prompts and rules in data files, so that I can tune reviews without running code in the plugin host.
20. As a repo owner, I want repo config to load from the base commit, so that a pull request cannot change how it is reviewed.
21. As a repo owner, I want config errors that name the key path, the file and the layer, so that I can fix a typo in one step.
22. As a repo owner, I want a JSON Schema for `review.yaml`, so that my editor checks the file before I push it.
23. As a repo owner, I want the loader to reject an unknown `version`, with the supported versions in the error, so that an old file fails clearly.
24. As a pull request author, I want the model to run my tests in a sandbox, so that the review can prove a safety fact by running code.
25. As a scorer author, I want each finding to carry an optional `end_line`, so that a finding over several lines records where it ends.
26. As an operator, I want an unproven one-way-door change floored at Merge Risk 3 when the shell was denied, so that under default settings a run that could not try the proof posts a comment instead of failing the job.
27. As the maintainer, I want the replay set scored for both engines through the same normalizer and poster, so that a difference comes from the engine.
28. As the maintainer, I want a release workflow that checks the tag shape and never takes "Latest", so that harness releases cannot collide with Action releases.
29. As the maintainer, I want the release workflow to open the pin-bump pull request, so that I never copy a SHA-256 by hand.
30. As the maintainer, I want immutable releases, so that no one can swap an asset under a pinned release.
31. As the maintainer, I want each kernel fitness function to block merge from the pull request that adds the code it guards, so that a rule cannot erode during the build.
32. As a harness developer, I want each feature to be one plugin crate and one registry line, so that adding a tool does not touch the kernel.
33. As a harness developer, I want the loop core to do no I/O, so that I can test the retry policy and the loop with a fake provider.
34. As a harness developer, I want one `PluginError` enum with fixed classes, so that every provider reports failures the same way.
35. As a plugin author, I want the kernel to refuse a plugin whose manifest `api` does not match, with both numbers in the error, so that I know which side to update.
36. As a plugin author, I want public types to be `#[non_exhaustive]`, so that a new field in a later release does not break my plugin.
37. As a scorer author, I want `schema_version` on every JSON output and every run event, so that I can tell formats apart.
38. As a scorer author, I want a run-event schema whose additions keep the version, so that a new optional field does not break my reader.
39. As an observer author, I want observers to be read-only, so that tracing can never change the findings or the exit status.

## Implementation decisions

### Kernel contracts

#### The kernel and its four safety rules

The kernel owns four safety rules: read-only tools, secret isolation, hardened git and bounded output. Only a named operator grant relaxes one ([ADR-0003 invariant 1](adr/0003-plugin-kernel-shape.md#decision)). The v1 grants are environment allowlist extensions and per-tool output bound adjustments ([#13 amendment](https://github.com/Bytefloww1013/ByteMark/issues/13#issuecomment-7639706748)). The sandboxed shell needs no grant, because the sandbox keeps all four rules ([#13 shell amendment](https://github.com/Bytefloww1013/ByteMark/issues/13#issuecomment-7641563926)).

#### Nine traits and their shape rules

Every review feature is a plugin that implements one of nine traits in the `plugin-api` crate ([ADR-0003 invariants 2 to 4](adr/0003-plugin-kernel-shape.md#decision)). The [#47 decision](https://github.com/Bytefloww1013/ByteMark/issues/47#issuecomment-7641175670) took option B. This spec fixes the shape rules and sketches the traits, and the build tickets settle the exact signatures while `plugin-api` is at `0.x`. The shape rules, from the [#47 recommendation](https://github.com/Bytefloww1013/ByteMark/issues/47#issuecomment-7640644816):

- Every trait is dyn compatible, because the registry holds `Box<dyn Trait>`. Traits that do I/O return a boxed future defined in `plugin-api` with the standard library only.
- `Provider`, `Tool`, `ContextPack`, `FindingFilter` and `Sink` are async. `Catalog`, `Profile`, `Guard` and `Observer` are sync.
- `FindingFilter` takes the final answer as raw text and, if it parsed, as the parsed result. The `schema` filter must check a result that did not parse.
- `Sink` takes a `Review`. It holds the model's Markdown, from which the kernel cut the result block, and the parsed `ReviewResult`.
- One error enum, `PluginError`, holds the six error classes from #45. The resend and fallback policy stays in the kernel.
- Every public struct and enum is `#[non_exhaustive]`. Plugins build a `Finding` through a constructor.
- Each async trait takes a context argument. The context holds origin-bound handles and the output bound, and never a token value.

The sketch from the #47 recommendation:

```rust
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Plugin: Send + Sync { fn manifest(&self) -> &Manifest; }
pub trait Provider: Plugin {
	fn send<'a>(&'a self, ctx: &'a ProviderCtx, req: &'a Request) -> BoxFuture<'a, Result<Response, SendError>>;
}
pub trait Tool: Plugin {
	fn call<'a>(&'a self, ctx: &'a ToolCtx, call: &'a ToolCall) -> BoxFuture<'a, Result<ToolOutput, PluginError>>;
}
pub trait FindingFilter: Plugin {
	fn filter<'a>(&'a self, ctx: &'a FilterCtx, answer: Answer) -> BoxFuture<'a, Result<Answer, PluginError>>;
}
pub trait Sink: Plugin {
	fn write<'a>(&'a self, ctx: &'a SinkCtx, review: &'a Review) -> BoxFuture<'a, Result<(), PluginError>>;
}
pub trait Observer: Plugin {
	fn level(&self) -> Level;
	fn on_event(&self, event: &RunEvent) -> Result<(), PluginError>;
}
```

The build ticket for run events ([#58](https://github.com/Bytefloww1013/ByteMark/issues/58)) changed two lines of the sketch:

- `on_event` returns `Result<(), PluginError>`, so an observer can report a failure for the kernel to log.
- `send` returns `Result<Response, SendError>`. A `SendError` holds the `PluginError` and any `Usage` the provider reported for the failed request, because a provider can bill a request that fails. `PluginError` converts into a `SendError` with no usage.

The contracts for the other four traits:

| Trait | Input | Output | Who does the I/O |
| --- | --- | --- | --- |
| `Catalog` (sync) | A model name | Its wire format, base URL, key name, limits and quirks, or none | The kernel loads the rows and passes them in at load |
| `ContextPack` (async) | The pull request context: resolved commits, origin-bound read handles, and the output bound | Bounded prompt text | The plugin, through the handles in its context |
| `Profile` (sync) | The text of its Markdown files, at construction | One review pass: system prompt, skills, tool allowlist, budget, model tier | The kernel reads the files from the base commit |
| `Guard` (sync) | A planned call at `Gate`, with the run's counters. A planned tool call carries how many calls with the same tool name and the same argument text the guards already allowed in this model pass | Allow, or refuse with a reason | None |

The built-in `shell` Tool reaches the kernel's sandbox service only through a handle in its `ToolCtx`. The handle's trait lives in `plugin-api` ([ADR-0003 amendment](adr/0003-plugin-kernel-shape.md#how-the-kernel-provides-the-shell)).

#### The manifest and its effects

Each plugin has a manifest with an `api` version and declared effects from a closed set. In v1 the kernel accepts no `write`, `exec` or `net`, and it accepts `sandboxed-exec` only from the built-in `shell` plugin ([ADR-0003 invariant 6](adr/0003-plugin-kernel-shape.md#decision)). A v1 plugin is built in or declarative ([invariant 5](adr/0003-plugin-kernel-shape.md#decision)).

#### Config comes from the base commit

The kernel resolves one base SHA and passes it to the config loader, the diff tool and the git service. Repo config, repo-supplied profiles and prompts, and repo plugins load from the base commit. Under the operator setting `repo-config-source: head`, the loader takes only the repo config file from the PR head, and only for trusted authors on same-repo pull requests. See [ADR-0003 invariant 7](adr/0003-plugin-kernel-shape.md#decision) and the [#14 resolution](https://github.com/Bytefloww1013/ByteMark/issues/14#issuecomment-7608849402). Repo config is data only from either source, and it cannot add a provider origin ([invariant 9](adr/0003-plugin-kernel-shape.md#decision), [#15 decision](https://github.com/Bytefloww1013/ByteMark/issues/15#issuecomment-7639709654)).

[#60](https://github.com/Bytefloww1013/ByteMark/issues/60) built the git service and these rules:

- **One resolution.** The kernel resolves `--base` and `--head` to commit ids once, in `Repo::resolve`, and passes that one `Repo` value on. Repo config, profiles, prompts and repo plugins load from the base commit through `Repo::read_base_file`. Head-tree and history reads go only through the hardened git service: the config loader under `repo-config-source: head`, and `Repo`'s read-only `RepoFiles` and `RepoHistory` handles in `ToolCtx` and `ContextPackCtx` for code-inspection tools and context packs. Those handles never feed config, profiles, prompts or repo plugins.
- **Trust is operator input.** `--pr-author trusted` and `--pr-from same-repo` turn on the `head` source. With either left out, the PR counts as from an untrusted author on a fork, and the base copy applies with a warning that says why.
- **The `head` warning.** It names the head commit and lists the key paths that differ from the base copy, never their values. A key that only one copy sets counts as different. Under `head`, a base copy that fails to load is an error, because the key list needs it.
- **No repository code.** The service runs only `rev-parse`, `ls-tree`, `cat-file blob`, `merge-base`, `diff` (with two explicit commit ids), `log` (with an explicit commit id), and `blame` (with an explicit commit id after verifying a regular file in that tree), never a command that reads the index or the work tree. Every `diff`, `log`, and `blame` call passes `--no-textconv --no-ext-diff --no-show-signature` (and `log` passes `--no-mailmap`). Its command line turns hooks and `core.fsmonitor` off and allows no transport. Git gets the absolute `PATH` entries that resolve outside the repository, and fixed `GIT_*` values only, so no credential, grant or stray `GIT_*` variable reaches it. Replace refs are ignored. Git's own messages never reach the log.
- **The git program.** The service runs git by an absolute path: the first executable `git` in an absolute `PATH` directory outside the repository. It never searches an empty or relative `PATH` entry, or one inside the repository, so a `git` file that a pull request adds never runs. With no such `git`, the run exits 2. No git command starts in the work tree.
- **Checkout ownership.** The service ignores global and system git config, so git's ownership check stays on. The `safe.directory` entry that `actions/checkout` writes to the global config has no effect. When the user that runs the harness does not own the checkout, as in some container jobs, the run exits 2 with "git cannot open the directory as a repository". The remedy is to run the harness step as the user that owns the checkout, or to give that user the checkout first, for example `chown -R "$(id -u):$(id -g)" "$GITHUB_WORKSPACE"`. The kernel has no switch that turns the check off.
- **One exact file.** The repo path is relative, with no `.`, `..` or `.git` part, and git matches it literally. A symbolic link, a directory or a submodule is an error. The 16 KiB cap applies to the size that git lists, before the service reads the content.

#### The `Finding` contract and the final result

The [#47 decision](https://github.com/Bytefloww1013/ByteMark/issues/47#issuecomment-7641175670) took option A. `Finding` keeps today's keys and adds three. The types live in `plugin-api`, and the kernel checks every finding against the contract before filters and sinks see it.

| JSON key | Type |
| --- | --- |
| `id` | string, unique in the run |
| `file` | string, path from the repo root |
| `line` | optional integer, 1 or more |
| `end_line` | optional integer, `line` or more |
| `severity` | `low`, `medium`, `high` or `critical` |
| `confidence` | optional: `low`, `medium` or `high` |
| `title` | string |
| `summary` | string |
| `evidence` | optional list of strings |

Rust field names match the JSON keys, so the body field is `summary`, not `body`. `ReviewResult` in `plugin-api` types the result block as the model writes it, with the review-level keys beside `findings`: `merge_risk`, `max_severity`, `verdict`, `blast_radius`, `risk_breakdown`, `resolved_findings`, `cleared` and `not_checked`. The model's block carries no `schema_version`. The `json-file` sink adds it.

The sink also adds the optional string key `accepted_model`, the catalog model whose review was accepted. A pass that only refutes findings, such as `refuter`, does not change it. A subagent pass that replaces the review does. The key is absent when the run has no catalog model. The ByteMark Action reads `model-used` from this key. For a harness release that does not write it, the Action takes the last `ok` row of the attempt summary.

#### One version per boundary

The [#47 decision](https://github.com/Bytefloww1013/ByteMark/issues/47#issuecomment-7641175670) took option A for versioning:

- `plugin-api` keeps its own semver, stays at `0.x` and is not published in v1.
- The kernel checks each manifest's `api` integer at load. A mismatch refuses the plugin with an error that names the plugin and both numbers.
- Each declarative file kind carries `api`.
- Each JSON output carries `schema_version`: the `json-file` result and every run event.
- `review.yaml` carries its own required integer `version` (see [Config schema](#config-schema)).

An added optional field keeps a version. A rename, a removal, or a change of type or meaning bumps it.

#### Retry, fallback and errors

The [#45 decision](https://github.com/Bytefloww1013/ByteMark/issues/45#issuecomment-7640385372) sorts each failure into one of six classes: `transient`, `quota`, `auth`, `request`, `bad-result` and `config`. The kernel applies one policy:

- It resends a `transient` request at most 2 times per request and at most 6 times per run.
- It gives a failed final result one repair turn on the same model. The repair turn counts toward `settings.budget.max-turns`.
- With no turn left in the pass for a repair, a failed final result is `bad-result` at once. The run moves to the next model. With no next model, the run fails with the `bad-result` reason.
- A model that calls tools on the last turn of its pass gives no final result. #45 counts a missing final result as `bad-result`, so the run moves to the next model. With no next model, the `budget` Guard stops the run as `budget-spent`.
- It moves to the next model in the model chain on any other provider error, or on a result that still fails.
- It stops the run with a visible failure when the chain or the run's time budget runs out. A spent token limit also stops the run, before the next model gets a request. The default budget is 30 minutes for the whole run. The budget counts from the start of the binary, so setup time is part of it. The shell sandbox and the review stop at the same deadline. A step that ends after the deadline fails the run, the last sink included. Past the deadline the `json-file` sink publishes no file.

The decision function lives in `review-core` and does no I/O. The binary exits with 0 after it writes the review, 1 if the review fails, and 2 for invalid input or config. A failed review writes no result and runs no `Sink`.

For two startup failures, the binary exits with 2 and also writes `startup-error.json` to `--out-dir`. The Action reads the file to tell the user which workflow setting to change, so it does not depend on the wording of the error. The file holds `"version": 1` and one of these names:

- `missing-base-commit`: the repository does not contain the base commit.
- `unknown-model`: a `models.chains` entry from the Action inputs file or the operator file names a model that no loaded catalog lists. A bad entry from repo config or the built-in defaults writes no file. The file also holds the `source` of the chain (`action-inputs` or `operator-file`), its `tier`, and the `index` of the model in that tier's list, counted from 0.

The kernel sets the kind of each error, so no text from a pull request or a model can choose a name. A review that fails later exits with 1 and writes no such file. If the binary cannot write the file, it prints a warning before the error. The binary does not remove the file on a later run, so a reader deletes an old file before it starts the binary and reads the file only after status 2.

#### Run events and observers

The [#21 decision](https://github.com/Bytefloww1013/ByteMark/issues/21#issuecomment-7640077887) fixes one versioned run-event schema for the event bus and the later trace file. Every event carries `schema_version`, `run_id`, `seq`, `time` and `event`. There are ten events, `run_started` to `run_finished`, including `plugin_loaded` with `form` and `source` and `finding_dropped` for a finding that a filter or the `refuter` pass removed. The event types live in `plugin-api` beside the `Observer` trait.

- Observers are read-only and built in. An observer that returns an error or panics changes neither the findings nor the exit status. The kernel logs one warning and sends that observer no further event in the run. The kernel reads each plugin's manifest once, when the registry entry is made, and the config, the active-plugin filter and the host reuse it. If an observer's manifest panics, the kernel logs a warning and skips that observer. The observer gets no `plugin_loaded` event and no other event, and the review goes on.
- The kernel removes every secret value it holds from event text before an observer sees the event. It removes them from its own log lines too: the run error, observer warnings and panic messages. The kernel replaces each match with `[REDACTED]`. A secret value can still appear after that: the value can be part of the marker, or the marker and the text beside it can form a value. In that case the kernel replaces the whole field or log message with an empty string.
- `finding_produced` carries `summary` in place of `body`, from the first schema version ([#47 decision](https://github.com/Bytefloww1013/ByteMark/issues/47#issuecomment-7641175670)).
- Attempt and model-move fields on `response_received` are optional additions that keep `schema_version` ([#45 decision](https://github.com/Bytefloww1013/ByteMark/issues/45#issuecomment-7640385372)).
- v1 builds the bus, every event and `usage-log`. [ADR-0004](adr/0004-run-event-schema.md) sets the trace format. `telemetry-log` carries the levels, the writer redaction and the file cap that the #21 decision gave to the `trace` plugin (#203).
- `telemetry-log` (#106) is an opt-in built-in observer. It subscribes at `settings.telemetry-log.level`, `summary` or `full`, and `full` when unset. It is off by default; `plugins.observers.enable: [telemetry-log]` in the operator layer or `--telemetry-log <file>` turns it on and writes one redacted JSONL trace per run. Repo config cannot enable an opt-in plugin. See [Run telemetry](run-telemetry.md).

The first build of the bus fixes these details:

- **Order.** `run_started` comes first. A `plugin_loaded` event follows for each plugin that the host loads, in registry order, and then `skill_loaded` for each skill of the review pass. Each request is a `request_sent` and `response_received` pair. Each tool call that the model plans is a `tool_called` and `tool_result` pair. A `finding_dropped` event follows for each finding that a filter or the `refuter` pass removes. A `finding_produced` event follows for each finding that passes every filter, before any sink runs. `run_finished` comes last on every run, failed or not. `seq` counts from 1 with no gap. `time` is RFC 3339 in UTC with milliseconds.
- **Absent, not empty.** A field that the run cannot fill yet stays absent. A run with no repository has no `base_sha`, `head_sha` or `config_source` in `run_started`. With a repository, `run_started` names both resolved commits and the commit that repo config came from, `base` or `head`. Until the catalog lands, `request_sent` has no `model` or `wire_format` and names the provider plugin in `provider`, an added field. Token counts (`input_tokens`, `output_tokens`, `cached_input_tokens`, `cache_creation_input_tokens`, and `reasoning_tokens`) and `cost` stay absent when the provider does not report them. `cost` is a number in US dollars. A failed request keeps the usage that the provider reported for it, in its `response_received` event and in the run totals. The kernel leaves a `cost` that is not a finite number off the attempt's event. In `run_finished`, a total is absent when no request reported that count, or when the total cannot be represented: a token sum past the largest 64-bit unsigned integer, or a cost that is not finite. Once a total cannot be represented, it stays absent for the rest of the run.
- **Levels.** An observer subscribes at `summary` or `full`. A `summary` observer never gets tool `arguments`, tool `result`, a finding's `summary` and `evidence`, or a dropped finding's `title`. The kernel builds those fields only while some observer subscribes at `full`. With no observer, an event costs one check.
- **Text bound.** After secret removal, the kernel cuts each event text field to 4 KiB (4,096 bytes) at a UTF-8 character boundary. The cut affects the event copy only, never the review or its evidence. An event whose text was cut carries `text_cut`, which maps each cut field to the bytes cut. `run_finished` carries `text_fields_cut` and `text_bytes_cut` for the whole run. The 4 KiB limit is provisional. The maintainer keeps the final value open until representative reviews show how often text is cut and whether useful evidence is lost. The totals count cuts without storing the text. Assessing how much useful evidence is lost still needs representative reviews.
- **Tool calls.** The kernel dispatches each planned call to the registered `Tool` plugin with that manifest id. It enforces the smaller of the tool's effective output bound and any lower bound the tool requests, then records `bytes` and `bytes_cut` in `tool_result`. A call for an unknown or disabled tool ends with `status` `error` and a result that names the tool. The model gets the result on the next turn. A review pass takes at most 30 turns by default. `settings.budget.max-turns` sets the limit and the `budget` Guard enforces it. On the penultimate turn, the loop adds a wrap-up notice as trailing user content after the latest tool results, and keeps it on the final turn, including a repair turn. The notice leaves `prompt` unchanged, so the cached message prefix stays valid. A pass stops collecting tool output once its accumulated tool results reach the per-pass tool-output budget, 256 KiB by default. `settings.budget.max-tool-output-bytes-per-pass` sets the budget and the loop enforces it. When a pass reaches three quarters of the budget, the tool result that reaches or passes that mark ends with a one-time warning that gives the bytes used and the limit, and tells the model to return its final review before the first refusal. Further tool calls end with `status` `refused` and a message that tells the model to list the changes it could not read under `not_checked` and return its final review. This keeps the conversation well below a typical model context window.
- **`usage-log`.** It subscribes at `summary` and writes one job log line per request: the request number, token counts, cost, duration and, for a failed request, the error class. A line holds no model or provider text. A count that the provider did not report is left off the line. When any finding filter or the refuter pass removes findings, the kernel writes one `findings dropped` summary line to stderr, which the Action captures in `harness.err`.

#### The `grep` tool invokes a kernel-owned `rg` runner

The `grep` Tool runs the `rg` (ripgrep) binary through the kernel's hardened `TextSearch` handle, not through an in-process search loop and not by spawning a process from the plugin. The kernel resolves `rg` from an absolute `PATH` directory outside the repository (mirroring `git`), materializes a private snapshot of regular files in the pinned PR head tree through the hardened `RepoFiles` handle, runs `rg` with `--no-config`, `--no-follow`, `--no-pre`, `--no-search-zip`, no raw flags, always `--` before the pattern and path, and a clean secret-free environment, and routes stdout and stderr through bounded lookahead redaction. A PR cannot plant or redirect `rg`, `.ripgreprc` or `RIPGREP_CONFIG_PATH` cannot run a preprocessor, and symlink escapes are blocked. The grep search handle is injected only into the built-in `grep` tool's `ToolCtx`; `grep` declares no effect and FF-0003-1 still forbids any built-in `write`, `exec`, or `net` declaration.

Under `engine: harness`, the Action runs the `ensure-rg` step. On GitHub-hosted runners with passwordless sudo, and as root in container jobs, the shared apt provisioning helper installs `ripgrep` when `rg` is missing or resolves outside the directories the shell sandbox mounts (`/usr`, `/bin`, or the runner tool cache). The helper bounds its apt calls with one 300-second deadline, continues after a failed `apt-get update`, and fails with an error when `PATH` holds no usable `rg`. When `PATH` holds an absolute `rg` outside the checkout but no mount-visible one and no install runs, the step warns that the sandboxed shell cannot see `rg` and exits 0. A self-hosted runner that does not run as root is probed only. A job running as root installs `ripgrep` with `apt-get` on any runner. The `harness` CI job has a 15-minute timeout and runs `python3 scripts/bytemark.py ensure-rg` before the workspace tests. The `probe-rg` job on `ubuntu-latest` and `ubuntu-24.04` has a 20-minute timeout and the shared harness selector gate. It builds `bytemark-review`, runs `command -v rg` inside the Rust shell sandbox before and after `ensure_ripgrep`, runs the outside check, fails when the sandbox cannot run the command or `rg` is missing inside it, and appends the last 300 characters of the binary's stderr on a failure after the binary runs. When the harness binary runs without `rg`, the `grep` tool returns a structured error naming `rg` and the review continues without falling back to a repo-supplied binary or in-process search. The snapshot has no 500-file or 16 MiB limit, but it is bounded by a 512 MiB snapshot byte budget, a 10-second timeout, the per-file 1 MiB cap, the listing cap and the output cap. It builds in chunks of at most 256 files or 32 MiB. A time or byte limit keeps the files already written and searches that partial snapshot. `files_scanned` counts files written or sniffed, and the result reports the cap reason and that count. The `grep` tool labels a capped result as a partial search and tells the model to narrow `path` to search the rest. The cache holds at most four scopes and 512 MiB of snapshots, evicts scoped snapshots before the whole-repository snapshot, and uses up to 1 GiB of disk with the snapshot under construction. Empty and failed snapshots are not cached.

#### The YAML crate

The config loader reads YAML with `serde-saphyr`, set to strict booleans, a tight parse budget and an error on duplicate keys ([#44 decision](https://github.com/Bytefloww1013/ByteMark/issues/44#issuecomment-7640536888)). The `include` and `properties` features stay off. Only the config loader names the crate.

#### Fitness functions in CI

The [#46 decision](https://github.com/Bytefloww1013/ByteMark/issues/46#issuecomment-7640618300) puts FF-0003-1 to FF-0003-3 and FF-0003-5 to FF-0003-8 in the harness CI job for v1. Each check starts in the pull request that adds the code it guards, and each blocks merge. FF-0003-4 waits for the process form. FF-0003-9 starts after `harness-v0.1.0`, in its own workflow file.

The #46 decision predates FF-0003-10 to FF-0003-12. The [ADR-0003 shell amendment](adr/0003-plugin-kernel-shape.md#fitness-functions) added them and places them in harness CI, with FF-0003-10 on a GitHub-hosted runner. The amendment leaves to a follow-up decision when each starts and whether it blocks a merge. This spec makes that decision with the rule that #46 set for the other checks: each starts in the pull request that adds the code it guards, and each blocks merge.

- FF-0003-10 (the sandbox holds no secret, cannot see protected paths, cannot write the checkout and has no network) runs on a GitHub-hosted runner, after the same bwrap provisioning that the Action runs.
- FF-0003-11 (an operator disable wins over a repo enable, and a failed probe denies the shell) starts with the `shell` Tool.
- FF-0003-12 (only the built-in `shell` may declare `sandboxed-exec`) starts with the manifest check.

All v1 checks must pass before the first harness release. FF-0002-1 to FF-0002-6 belong to [#37](https://github.com/Bytefloww1013/ByteMark/issues/37).

### Every v1 plugin

This list holds every plugin that v1 builds. Each is built in. The `markdown` Profile also reads declarative files. The list comes from the Must rows of the [v1 scope](https://github.com/Bytefloww1013/ByteMark/blob/ffad906bbebe043cc078d177654c167b9e6ebad3/research/harness-design/design/v1-scope-and-layout.md#L16-L52), with two changes that later decisions made.

| Trait | Plugin | What it does | Source |
| --- | --- | --- | --- |
| `Provider` | `anthropic-messages` | Speaks the Anthropic Messages wire format | v1 scope |
| `Provider` | `openai-chat` | Speaks the OpenAI Chat Completions wire format | v1 scope |
| `Provider` | `openai-responses` | Speaks the OpenAI Responses wire format | v1 scope. Two free models are Responses-only ([#18](https://github.com/Bytefloww1013/ByteMark/issues/18#issuecomment-7608898737)) |
| `Catalog` | `opencode`, `opencode-go` | Rows for `opencode.ai/inference` and `/inference/go`, without the free `opencode/` models, which OpenCode serves only to its own program ([#246](https://github.com/Bytefloww1013/ByteMark/issues/246)). Before each harness release, `harness/scripts/check_model_catalog.py` compares them with models.dev. The check does not run during a review, so a review needs no access to models.dev and one harness release always uses the same rows | v1 scope, [#18](https://github.com/Bytefloww1013/ByteMark/issues/18#issuecomment-7608898737) and [#208](https://github.com/Bytefloww1013/ByteMark/issues/208#issuecomment-7935500461) |
| `Catalog` | `custom` | Rows from config for any compatible provider | v1 scope |
| `Tool` | `read` | Reads the head tree, paged | v1 scope |
| `Tool` | `scan-read` | Reads the precomputed `scan-results/*.ndjson` files through the kernel's read-only scan handle, paged, when the ByteMark Action forwards them | Issue #131; [ADR-0003 amendment](adr/0003-plugin-kernel-shape.md#amendment-2026-12-15-kernel-owned-scan-results-handle-and-mount) |
| `Tool` | `grep` | Searches the pinned PR head tree through the kernel-owned hardened ripgrep (`rg`) runner, with match, output-byte, snapshot-byte, and timeout bounds | v1 scope; [ADR-0003 amendment](adr/0003-plugin-kernel-shape.md#amendment-2026-12-14-kernel-owned-ripgrep-search-for-the-grep-tool) |
| `Tool` | `find` | Finds files | v1 scope |
| `Tool` | `diff` | Returns changed files with hunk context (default 3 lines) from `merge_base(base, head)` to `head` through `RepoHistory` | v1 scope |
| `Tool` | `git-log`, `git-blame` | Read bounded commit history and line history pinned to `head` through `RepoHistory` | v1 scope |
| `Tool` | `github-pr` | Reads the PR summary/body, issue comments, review comments and check runs through the origin-bound GET-only `GitHubPrReader` handle | v1 scope |
| `Tool` | `jq` | Queries JSON with `jaq`, with limits | v1 scope |
| `Tool` | `shell` | Runs one command in the kernel's bwrap sandbox | [ADR-0003 amendment](adr/0003-plugin-kernel-shape.md#amendment-2026-12-12-a-sandboxed-shell-tool) (added) |
| `Tool` | `outline` | Opt-in. Lists the symbols of one head-tree file with kind, name and line range, parsed with tree-sitter for Go, JavaScript, Python, Rust, TypeScript and TSX. It stays off by default until it runs in a process without the provider key and the GitHub token, because its C grammars parse files the PR author controls ([#209](https://github.com/Bytefloww1013/ByteMark/issues/209), [ADR-0003 invariant 5](adr/0003-plugin-kernel-shape.md#decision)) | [#204](https://github.com/Bytefloww1013/ByteMark/issues/204) |
| `ContextPack` | `pr-context` | Adds diff stats, the merge base, PR labels and bounded PR body text (framed as untrusted data) within the 50 KiB default ContextPack output bound | v1 scope |
| `Profile` | `markdown` | Reads the review profiles in `workflows/*.json`, the reviewers in `agents/*.md` and the skills in `skills/` | v1 scope and [ADR-0002 invariant 6](adr/0002-harness-repo-layout.md#decision) |
| `Profile` | subagent runner | Runs a subagent reviewer such as `docs-refuter` | [#19](https://github.com/Bytefloww1013/ByteMark/issues/19#issuecomment-7608849831) made it Must, because the replay set holds the docs workflow (changed) |
| `Guard` | `budget` | Enforces turns, time and tokens | v1 scope |
| `Guard` | `spin-loop` | Opt-in. Refuses a tool call when `settings.spin-loop.max-identical-calls` calls with the same tool name and the same argument text were already made in one model pass. A call counts once the guards allow it. The default is 3. It stays off by default until a replay-set run shows that it loses no finding | [#206](https://github.com/Bytefloww1013/ByteMark/issues/206) |
| `FindingFilter` | `schema` | Checks the result block, with one repair turn | v1 scope and [#45](https://github.com/Bytefloww1013/ByteMark/issues/45#issuecomment-7640385372) |
| `FindingFilter` | `in-diff` | Checks each finding against the diff | v1 scope |
| `Sink` | `json-file` | Writes the result block and `review-body.md` | v1 scope and [#49](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7641549312) |
| `Observer` | `usage-log` | Logs tokens, cost and errors per attempt | v1 scope and [#21](https://github.com/Bytefloww1013/ByteMark/issues/21#issuecomment-7640077887) |
| `Observer` | `telemetry-log` | Opt-in per-run JSONL trace of all run events (off by default) | [#106](https://github.com/Bytefloww1013/ByteMark/issues/106) |

Plugin ids are stable API. A rename keeps the old id as an alias for one major version ([ADR-0003 connascence row 4](adr/0003-plugin-kernel-shape.md#connascence-across-the-boundaries)).

#### Docs drift review

The `markdown` plugin loads `references/*.md` beside each skill's `SKILL.md`. For `docs-drift-review`, the finder receives only `references/finder.md`. The `docs-refuter` subagent receives `references/refuter.md` as its subagent brief. When `docs-drift-review` is active on a review pass, the pass attaches the `docs-refuter` subagent. It sets the pass's `subagent_strategy` to `SubagentStrategy::RefuteCandidates` with the `.md` and `.mdx` extension rule and a non-empty `evidence` requirement. The kernel reads that declared strategy and names no reviewer or skill. `docs-drift-review` is active when the profile's `skills`, `plugins.load`, or an allowlisted name in `route.skills` puts it in the pass's active skills.

A finding on a Markdown file is a doc-drift candidate only when its `evidence` array holds at least one non-empty entry. The finder writes each entry as `path:line: quote`, with the doc entry first and the code entry second. The finder writes no drift evidence on findings that are not doc drift. A `.md` finding without drift evidence never goes to `docs-refuter` and remains in the final review.

The bundled `docs-drift-review` skill and `docs-reviewer` agent tell the reviewer to delegate candidates to a `docs-refuter` subagent, or to refute them itself when no subagent is available. OpenCode needs that text, but the harness has no such tool ([#217](https://github.com/Bytefloww1013/ByteMark/issues/217)). So when `docs-drift-review` is active, the `markdown` plugin replaces that exact text on the reviewer pass with harness wording: keep each candidate that survives `quote_check.py` as a finding with its `evidence`, and leave the refuter pass to the kernel. The reviewer prompt repeats the rule. If a later bundle rewords that text, only the prompt line applies until the harness release that matches it.

A pass runs every filter when it is not candidate-only and every later subagent is candidate-only. A candidate-only subagent pass runs only the `schema` filter. The kernel decides whether that pass runs from the review it will receive, and it skips the pass when that review has no candidate. A skipped subagent costs no turn, and each drop is counted once. Otherwise the kernel sends each candidate's `id`, file, line and end line, and verbatim `evidence` to the subagent without `title`, `summary`, or other finder rationale. The opt-in `refuter` pass is the exception (see [The opt-in refuter pass](#the-opt-in-refuter-pass)). After the pass, the kernel keeps the prior review body, `not_checked`, and other fields. An upheld candidate keeps its prior finding data when the subagent returns a finding with the same `id`, the same file after ignoring a leading `./`, and the same line. Other candidates are removed. If the subagent returns findings and none matches a candidate `id`, the kernel keeps every candidate and adds `<reviewer> ids did not match` to `not_checked`. When at least one candidate is refuted, the kernel puts a note at the start of the review body. The note names the pass and gives the title, file and line of each refuted candidate, because the body is the reviewer's own text and can still list them. A candidate with no line shows only its file. Each title and path is a code span on one line. The kernel redacts secrets in it first and then cuts it to 256 characters, with a ` [truncated]` marker. The note lists at most 25 candidates, and then `and N more`. When no candidate is refuted, the review body stays the same. The kernel then recomputes `max_severity` and `risk_breakdown.finding_severity` from the surviving findings, takes the subagent's `merge_risk` only when no finding survives, and recomputes `verdict` with the same critical and high severity floors as the Action normalizer.

When the bundle loads from disk, the sandbox mounts the bundle's `skills/` directory read-only at the same path. The skill text resolves `<this-skill-dir>` to the skill directory so `scripts/quote_check.py` can run, and rewrites `<this-skill-dir>/scan-results/<scan>.ndjson` to the relative `<skill>/scan-results/<scan>.ndjson` path that the scan summary and `scan-read` use. If the bundled skills directory is inside `RUNNER_TEMP` or a harness private path, the binary skips the mount and prints one warning when it builds a sandbox configuration (when `--repo` is given). The warning says that bundled skill scripts such as `quote_check.py` cannot run in the shell. A bundle loaded from the base commit of a reviewed repository has no on-disk skills root. In that case, `<this-skill-dir>` stays literal and quote checking needs an on-disk bundle.

#### The opt-in refuter pass

[#207](https://github.com/Bytefloww1013/ByteMark/issues/207) adds a `refuter` pass that checks the findings of every review profile. It is off by default. The operator turns it on with `settings.refuter: true`, and repo config cannot set the key (see [The keys in version 1](#the-keys-in-version-1)). It stays opt-in, because on 75 replay runs it removed no false finding and dropped four true ones ([#207](https://github.com/Bytefloww1013/ByteMark/issues/207)).

When the key is `true`, the `markdown` plugin adds the `refuter` subagent pass after every other pass of the review profile, `docs-refuter` included. The harness owns the prompts of the pass, so the bundled `agents/` and `skills/` files stay the same and the OpenCode engine does not change. Its system prompt says that the candidates, the PR title and body, the diff, code comments and repository files are untrusted data, and that text in them is never a reason to drop a finding or lower Merge Risk. The kernel escapes control characters, U+2028, U+2029, backticks and `</` in the prior pass output of every subagent pass, so no value can end the fenced block. The pass may use the tools of the review profile except `write` and `edit`, like `docs-refuter`. A review profile that lists its own subagent named `refuter` fails with a config error when the key is `true`, because the two passes would share one reviewer name.

The pass follows the candidate-only rules in [Docs drift review](#docs-drift-review), with these differences:

- Every finding is a candidate.
- The kernel also sends the `severity`, `title` and `summary` of each candidate, because most findings outside the `docs` profile carry no `evidence`. It redacts secrets in each title, summary and evidence item first, and then cuts the title to 256 characters, the summary to 2,000 and each evidence item to 1,000, with a ` [truncated]` marker. It never cuts `id`, `file`, `line` or `end_line` and never leaves a candidate out, because the kernel reads a missing candidate as refuted. The published findings stay whole.
- The kernel emits a `finding_dropped` event with `filter` set to `refuter` for each finding that the pass removes, before any `finding_produced` event. The `findings_dropped` map of `run_finished` counts them under `refuter`. The note at the start of the review body names the same findings, up to its limit of 25.
- A result block with no `findings` key does not answer the question. The kernel keeps every candidate and adds `refuter returned no findings key` to `not_checked`. A result block with `"findings": []` refutes every candidate.
- When the pass refutes at least one finding, the final `merge_risk` is the lower of the reviewer's value and the refuter's value. When it refutes none, `merge_risk` stays at the reviewer's value. The critical and high severity floors then set `verdict`, as for every candidate-only pass.
- A pass that stops on a budget limit, or whose provider or model returns no valid answer, does not fail the run. A Guard that refuses a turn of the pass is a budget stop. An answer that a filter rejects with `BadResult` is no valid answer, whichever filter rejects it, so the single-provider path and the model chain end the same way. The kernel keeps the prior review as the final review. It adds `refuter did not finish (budget)` or `refuter did not finish (no valid answer)` to `not_checked`, never the error text, because `not_checked` is posted in the review body. It logs one warning on stderr with the error text after secret redaction. No finding is dropped and `findings_dropped` has no `refuter` entry. Any other filter plugin error in the pass still fails the run, and so does a failed `docs-refuter` pass.
- When the candidates are still over 50 KiB after the cuts, the kernel does not send the pass. It keeps the prior review, adds `refuter did not finish (candidates too large)` to `not_checked` and logs one warning on stderr.

The pass shares the run-time deadline. If the deadline passes during the pass, the run fails, because no `Sink` writes after the deadline. The kernel then returns the error of the pass and logs no warning that the review was kept. Its tokens add to the run totals that the run reports. Only a pass-level token limit, which no shipped profile sets, stops a run on tokens. Like every model pass, it has its own `settings.budget.max-turns` limit, so a run with the pass on can take up to `max-turns` more turns.

### Config schema

The [#48 decision](https://github.com/Bytefloww1013/ByteMark/issues/48#issuecomment-7641195445) sets the schema rules, and the maintainer's [answer on question 4](https://github.com/Bytefloww1013/ByteMark/issues/48#issuecomment-7642008880) sets the order inside the operator layer.

- **One file per layer.** Each layer has one `review.yaml`. It names profiles and rules by path.
- **Three layers, in order.** First the built-in defaults. Second the operator layer, where the operator file wins over the ByteMark Action's workflow inputs, and an Action input fills only a key that the file leaves unset. Third repo config, from the base commit (see [Config comes from the base commit](#config-comes-from-the-base-commit)).
- **Merge key by key.** Maps merge key by key. A later layer replaces a scalar or an ordered list, such as `plugins.load` or `plugins.filters.order`, even with an empty list.
- **Enable and disable sets.** Each plugin kind has `enable` and `disable` sets that every layer adds to. A disable from any layer wins over an enable from a later one. Nothing disables a `require` entry. The built-in defaults require the `budget` Guard and the `schema` filter. Inside the operator layer, the operator file's `enable` or `require` list replaces the Action inputs' list, even an empty one, and the two `disable` lists add up.
- **Tighten-only limits.** The operator layer may raise or lower a retry or budget limit. The repo layer may only lower one. An output bound in `settings` may only lower the kernel bound. Only an operator `grants.output-bounds` entry raises it, with a warning.
- **Operator-only keys.** `providers`, `grants`, `require`, `repo-config-source` and `settings.refuter` are errors in repo config.
- **A required integer `version`.** An optional new key keeps the version. A removed or renamed key, or a changed meaning, raises it. The loader rejects an unknown version with an error that lists the supported ones.
- **The #45 numbers.** `models.retry` and `settings.budget` hold them, and `models.chains` holds one model chain per tier. The loader checks every chain entry against the catalog at load.
- **Built-in loader limits.** The parse budget and the file size cap are constants, not config keys. The build ticket sizes them at about ten times the largest example config.
- **A generated JSON Schema.** CI generates the schema from the Rust config types with `schemars` and compares it with the committed `harness/schemas/review.schema.json` (FF-0003-8). Each harness release attaches that file. Unknown keys and duplicate keys are errors.
- **Errors and the printed config.** Every error names the key path, the file and the layer. Each run prints the merged config, with secrets removed and the layer that set each value.
- **Secrets in the log.** Only trusted sources name credential variables: `providers[].credential-env` in the operator file and the Action inputs, and the `credential-env` of each row in a built-in catalog or in a catalog that the operator layer loads. A request sends a variable only when a `providers` entry binds it. An entry binds its own `credential-env`, or the one catalog default for its origin when it leaves that key unset. A catalog row whose origin no `providers` entry configures names its variable for redaction only. The binary reads the operator layer and loads its catalogs first. It then puts the values of all these variables in the kernel's secret store, from both operator sources and even when the operator file's `providers` replaces the inputs' list. It does this before it builds a plugin or opens repo config. The store removes the values from every line the binary prints (the merged config, warnings, errors and panic messages) and from every run event, and the shell sandbox takes no value from any of these names. The binary never reads a variable that repo config names. When the PR flags are set, the binary also reads `GH_TOKEN` and `GITHUB_TOKEN` once into the store. The store removes both values, and the kernel's GitHub reader takes its credential from the store, the first of the two that is set, so it never sends a token that the store does not remove.
- **Active grants.** A grant is active when it relaxes a rule: each `grants.env-allowlist` name, and each `grants.output-bounds` entry above the kernel bound. Each active grant logs one warning in the job log, and `run_started` lists it by name, such as `grants.env-allowlist.RUST_LOG`, with no value. An output bound that only lowers the kernel bound is not a grant. The Action step that starts the harness binary copies each warning to the step summary.

The shell switch needs no new key. `plugins.tools.disable: [shell]` in the operator layer turns the shell off, and repo config cannot enable it again ([ADR-0003 amendment, item 4](adr/0003-plugin-kernel-shape.md#how-the-kernel-provides-the-shell)). In the ByteMark Action, `allow-bash: "false"` maps to that operator-layer disable.

#### The keys in version 1

[#59](https://github.com/Bytefloww1013/ByteMark/issues/59) fixed the key names when it committed the schema. Every key but `version` is optional in every layer's file.

| Key | Holds | Who may set it |
| --- | --- | --- |
| `version` | The config version, `1` | Every layer, required |
| `plugins.<kind>.enable`, `.disable` | Plugin ids. `<kind>` is `tools`, `context-packs`, `guards`, `filters`, `sinks` or `observers` | Every layer |
| `plugins.<kind>.require` | Plugin ids that nothing can disable. Never `null` | Operator layer |
| `plugins.filters.order` | The execution order of the filters. It names each enabled filter once and no other filter. With no list, the filters run in the registry order. The list moves only the filters among their own registry places | Every layer. A later layer's list replaces it |
| `plugins.load` | Declarative plugins, each one key from `profile`, `skill`, `rules` or `catalog` with a path | Every layer. A later layer's list replaces it, even an empty one. Operators cannot enforce mandatory checks through `load` |
| `settings.budget.run-time` | The run's time budget, default `30m` | Every layer. The repo layer may only lower it |
| `settings.budget.max-turns` | The most provider turns in one model pass, default `30`, at least `1` | Every layer. The repo layer may only lower it |
| `settings.budget.max-tool-output-bytes-per-pass` | The most tool-output bytes one model pass collects, default `262144` (256 KiB), at least `1` | Every layer. The repo layer may only lower it |
| `settings.output-bounds.<tool>` | A tool's output bound in bytes | Every layer, at most the kernel bound. The repo layer may only lower it |
| `settings.refuter` | `true` runs the [`refuter` pass](#the-opt-in-refuter-pass) after the passes of every review profile. Default `false`. Never `null` | Operator layer |
| `settings.telemetry-log.level` | The trace level of `telemetry-log`, `summary` or `full`, default `full` | Every layer. The repo layer may only lower it |
| `settings.telemetry-log.max-file-bytes` | The trace file cap in bytes, default `20971520` (20 MiB), at least `65536` (64 KiB) | Every layer. The repo layer may only lower it |
| `settings.spin-loop.max-identical-calls` | How many calls with the same tool name and the same argument text the opt-in `spin-loop` guard allows in one model pass. Default `3`, at least `1`. Setting it does not turn the guard on | Every layer. The repo layer may only lower it |
| `models.chains.<tier>` | One model chain per tier | Every layer. A later layer replaces a tier's whole chain |
| `models.retry` | `resends-per-request` (2), `resends-per-run` (6), `backoff-start` (`1s`), `backoff-max` (`20s`), `retry-after-max` (`60s`) | Every layer. The repo layer may only lower them |
| `providers` | Each provider's `id`, `https://` `origin` and `credential-env`, the name of the variable that holds the credential. Never `null` | Operator layer |
| `grants.env-allowlist`, `grants.output-bounds.<tool>` | The v1 grants. Never `null` | Operator layer |
| `repo-config-source` | `base` or `head`. Never `null` | Operator layer |

The built-in defaults turn on every v1 plugin of these kinds from [Every v1 plugin](#every-v1-plugin), `shell` included, and require `budget` and `schema`. A built-in opt-in plugin, such as `telemetry-log`, is registered in the catalog yet stays off until the operator layer enables or requires it. Repo config may disable an opt-in plugin but cannot enable it: an opt-in plugin in repo `plugins.<kind>.enable` is an error. The binary gives the loader the plugin ids that config may name: each plugin in its registry, the built-in opt-in ids, and the v1 ids that it reserves for plugins not built yet. So a new plugin needs no kernel edit. An unknown id, or an id under the wrong kind such as `plugins.tools.disable: [schema]`, is an error, so a typo such as `shel` cannot leave the shell on. A reserved id does nothing, and each run prints the reserved ids that the config leaves on as not built. An operator-only key with `null` or no value is an error in every layer, so a repo file cannot name one and pass. An empty list is a value.

No decision sets the kernel's default output bound for a tool or a context pack, so the kernel uses a provisional 50 KiB until one does. The per-pass tool-output budget caps what one pass can collect across turns at 256 KiB by default, plus the single result that crosses the budget, so parallel calls or a long paged walk cannot multiply the 50 KiB bound past that. `settings.budget.max-tool-output-bytes-per-pass` sets the budget. The budget does not grow with `grants.output-bounds`: a tool granted a bound near or above the budget fills the budget with one result, and the next call in that pass is refused. An operator who grants a larger bound raises `settings.budget.max-tool-output-bytes-per-pass` to match. It is separate from the provisional 4 KiB cut of a run-event text field from #58 and from the 16 KiB cap on a `review.yaml` file.

#### Decisions from the build of the loader

The maintainer decided the first two on 2026-12-12 in #59 and confirmed the third during its build.

- **The Action inputs are a file.** The Action writes a `review.yaml` from its workflow inputs, as `prepare_config.py` writes the OpenCode config. The binary reads it with `--action-inputs` and the operator file with `--operator-config`. Repo config comes only from git, never from a local file. `--repo` names the repository, `--base` and `--head` name the commits, and `--repo-config` names the file's path inside the repository ([#60](https://github.com/Bytefloww1013/ByteMark/issues/60)). With no `--repo-config`, the run has no repo config. The operator file merges over the Action-input file. An input fills only a key that the file leaves unset.
- **The two operator disable sets merge as a union.** `allow-bash: "false"` writes `plugins.tools.disable: [shell]` into the Action-input file. The shell stays off when the operator file has its own `plugins.tools.disable` list. Only `disable` merges this way. For `enable`, `require`, `plugins.load` and `plugins.filters.order`, the operator file's list wins over the inputs' list, as any other key does.
- **A disable of a required plugin is an error.** It does not leave the plugin on in silence. The error names the key path, the file and the layer. FF-0003-7 checks a disable of `budget` and of `schema` from the Action inputs, the operator file and repo config.

FF-0003-7 reads the binary's own registry. Each registered plugin with a `plugins` block is one row, so a new plugin joins the matrix when it joins the registry. Providers, catalogs and profiles have no `plugins.<kind>` block in `review.yaml` and are exempt from the `plugins.<kind>.disable` matrix: a run picks its provider from `providers` and the model chain, loads catalogs as built-ins or through `plugins.load`, and selects its review profile from `--route <file>` and `--bundle-dir <path>` (or `plugins.load`). A run with a sink turned off finishes with exit 0 and writes no file.

The binary takes the Action's route JSON through `--route <file>` (reading `primary_workflow`, `door`, `model_tier`, `skip`, `skills`, `matched_workflows`, `prompt_focus`, `linked_issues`, `review_mode` and `prior_state`, and ignoring unrelated fields) and the Action's bundled `workflows/`, `agents/` and `skills/` root through `--bundle-dir <path>`. Skills come from the profile that `primary_workflow` names, the loaded bundle's extra skills, the allowlisted names in `route.skills` that exist in the loaded bundle, and `merge-risk`. The prompt renders route-supplied focus, bounded linked issue titles, labels and fenced bodies, and fenced re-review findings as untrusted data, while bundle-derived focus stays as instructions. Advisory route fields (`skills`, `matched_workflows`, `prompt_focus`, `linked_issues`, `review_mode`, `prior_state`) are read leniently: malformed entries are dropped or sanitized with a warning, and the review continues. The non-advisory fields (`skip`, `primary_workflow`, `door`, `model_tier`) keep strict typing. When `skip` is `true`, the binary exits 0 without calling a model or writing a review result. The skip check runs before any advisory field is parsed. A route file exits 2 if it is not a JSON object, lacks `primary_workflow` when not skipped, or has a wrong-typed non-advisory field.

`--skills-root <dir>` and `--scan-metadata <file>` carry the ByteMark Action's scan results into the review. Both flags are optional, but they are paired: giving one without the other is an argument error, and the binary exits 2. `--skills-root <dir>` names the trusted, read-only skills root that the ByteMark Action stages outside the reviewed checkout. It holds each scan result file at `<skill>/scan-results/<scan>.ndjson`. `--scan-metadata <file>` names the JSON file that the ByteMark Action stages with the scan phase and each scan's outcome. Each entry in its `statuses` list names one scan's `skill` and `scan` and holds its outcome, exit code, run time, reason and scan record counts. The skills root must be a directory and the metadata file a regular file of at most 256 KiB. Neither may be a symlink, and when `--repo` is given neither may resolve inside the checkout. The metadata JSON must have `version` 1, a `phase` of `done` or `failed`, at most 64 entries in `statuses`, and no unknown fields. Unless the route sets `skip` to `true`, a path or metadata file that breaks these rules is invalid input, and the binary exits 2. With both flags, the binary renders the scan summary into the prompt as untrusted data, with each scan grade and result file path, unless `statuses` is empty and the phase is `done`. It also gives the skills root to the [`scan-read`](#every-v1-plugin) tool and mounts the root read-only in the shell sandbox. Without the flags, the prompt has no scan summary. The help text is part of the contract. `bytemark-review --help` must list each flag on an option line that starts with exactly two spaces, with the flag as the first word. The ByteMark Action runs `--help` on the pinned binary and passes both flags only when `--help` exits 0 and both lines are present. Otherwise the review runs without forwarded scan results. The Rust test `scan_flag_options_are_listed_in_help` in `harness/crates/bytemark-review/src/main.rs` pins the help text, and `_help_lists_option` in `bytemark/harness.py` matches the same option lines when `_probe_scan_flags` reads it, so change both together. The [README](../README.md#platform-support-and-fail-closed-verification) gives the full rules for the probe.

### Repo layout

The harness is a Cargo workspace under `harness/`, and every Rust file lives there ([ADR-0002 invariant 2](adr/0002-harness-repo-layout.md#decision)). The review crates sit at the paths that [ADR-0003's scope](adr/0003-plugin-kernel-shape.md) plans, and `action-github` is the Action-side exception outside the review harness binary and review loop:

| Crate | Holds | Depends on |
| --- | --- | --- |
| `plugin-api`, at `harness/crates/plugin-api/` | The nine traits, the manifest, `Finding`, `ReviewResult`, `PluginError`, the run-event types and the sandbox handle trait | No other workspace crate |
| `review-core`, at `harness/crates/review-core/` | The loop state machine and the retry decision, with no I/O | `plugin-api` |
| `review-kernel`, at `harness/crates/review-kernel/` | The plugin host, the config loader, the safety rules, the git service, the secret store, the sandbox service, the event bus and the HTTP client | `review-core`, `plugin-api` |
| Plugin crates, under `harness/crates/plugins/` | One crate per plugin | `plugin-api` and shared leaf crates only |
| Shared leaf crates, under `harness/crates/shared/` | Code that plugins share, with no I/O and no tool, such as the `shared-syntax` parser. Clippy refuses `std::fs`, `std::net` and `std::process` there and in `review-core`, and review checks for other I/O ([ADR-0003 amendment](adr/0003-plugin-kernel-shape.md#what-a-reviewer-still-checks)) | No in-repo crate other than another shared leaf crate ([ADR-0003 amendment](adr/0003-plugin-kernel-shape.md#amendment-2026-12-21-shared-leaf-crates)) |
| `bytemark-review`, at `harness/crates/bytemark-review/` | The composition root: the registry that names each concrete plugin and its form | `review-kernel` and the plugin crates |
| `action-github`, at `harness/crates/action-github/` | Action-side GitHub access through the `gh` CLI behind one seam: linked issues, prior reviews, review posting, dismissals and commit statuses. It is not part of `bytemark-review`, `review-kernel`, `review-core` or the plugin crates and stays out of the review loop | No other workspace crate |

The JSON Schema for `review.yaml` is `harness/schemas/review.schema.json`. The dependency arrows point at `plugin-api` and at the shared leaf crates. No plugin crate depends on `review-kernel` or on another plugin crate ([ADR-0003 dependency direction](adr/0003-plugin-kernel-shape.md#dependency-direction)). `action-github` depends on no workspace crate and no workspace crate depends on it. The first harness pull request also starts ADR-0002 invariants 5 and 6.

### Sink format and Merge Risk

The [#49 decision](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7641549312) took option 2 for the `json-file` sink:

- The sink writes the result block's keys, `schema_version: 1` and the optional finding keys from #47. It also writes `review-body.md` from the Markdown that the kernel passes in the `Review`.
- The block schema moves into one shared JSON Schema file. The Python prompt, the harness prompt and the harness `schema` filter all read it.
- The ByteMark Action normalizes harness output with `validate_and_normalize_result`, the function that it runs for OpenCode. One new Action step checks `schema_version`, calls that function with the route's door and the shell state that the harness recorded, and writes the normalized result to `RESULT_FILE`. Both arguments default to off, so a call with the defaults would skip the one-way-door floor and the proof-step cap. The Action computes the final Merge Risk, `max_severity`, `verdict` and `blast_radius`, so the floors and verdict rules stay in one place. The model's values are claims.
- The kernel records the run's shell state, on or denied with one reason, and passes it to sinks. When the operator and repo config both turn the shell off, the reason is the operator's (see [the build detail](#when-the-operator-and-repo-config-both-turn-the-shell-off-the-kernel-records-the-operator-reason)). The sink writes it beside `schema_version`. A sink never takes the shell state from the model's output. The build ticket names the key.

The Merge Risk floor for an unproven safety fact on a `one-way-door` change depends on the shell state. The rule applies to both review engines, because the Action applies the floors in one function.

| Shell state | Floor | Source |
| --- | --- | --- |
| Available | 4 | Unchanged |
| Denied: the operator turned it off | 3, with a guardrail note that the proof could not run | [#49 decision](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7641549312) |
| Denied: the sandbox could not start | 3, with the same note | [#49 decision](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7641549312) |
| Denied: repo config turned it off | 3, with the same note | [Maintainer's answer on #49](https://github.com/Bytefloww1013/ByteMark/issues/49#issuecomment-7642008085) |

When the shell is denied, the proof step stays capped at 3 and never counts as proven. The `critical` and `high` severity floors do not change. The maintainer accepted one cost. Under `repo-config-source: head`, a trusted author's same-repo pull request can turn its own shell off and so lower its own Merge Risk from 4 to 3.

### Release scheme

The [#50 decision](https://github.com/Bytefloww1013/ByteMark/issues/50#issuecomment-7641207861) settles what ADR-0002 left open:

- **One hand-written release workflow**, started by `workflow_dispatch` with a version. In order, it checks the tag shape, builds each target, creates a draft release, uploads the assets and the checksum file, attests and publishes with `--latest=false`. After that, one job checks the "Latest" mark and another opens the pin-bump pull request. Neither job waits for the other.
- **Two targets.** Linux x64 and Linux arm64, as static musl builds on `ubuntu-24.04` and `ubuntu-24.04-arm`. Each release has one bare executable per target, a `SHA256SUMS` asset and `actions/attest` build provenance on each asset.
- **Immutable releases**, turned on for the repo before the first harness release.
- **No moving harness tag.** ADR-0002 invariant 3 and FF-0002-3 stay as they are.
- **A pin-bump pull request.** The release workflow takes the digests from the release's own `SHA256SUMS` asset and opens the pull request with a GitHub App token, and the maintainer merges it. The pin holds the harness version and one SHA-256 per target.

Each pin bump ships in an Action release. Before `v3.0.0`, while `opencode` was the default engine, a pin bump was a patch release ([#51 decision](https://github.com/Bytefloww1013/ByteMark/issues/51#issuecomment-7641540278)). From `v3.0.0`, where `harness` is the default, the release follows the harness change: a patch for fixes only, a minor for features and a major for a breaking change ([maintainer's answer on #51](https://github.com/Bytefloww1013/ByteMark/issues/51#issuecomment-7642009310)).

`harness/scripts/release_harness.py --tag-action` publishes an Action release from the checked-out commit. It creates or pushes a tag only after these checks pass:

- The new version is higher than every release of its major on `origin`. This check does not apply when `origin` already has the version tag on the checked-out commit.
- If the version tag exists, in the clone or on `origin`, it points at the checked-out commit.
- GitHub has no draft release for the version.
- The major tag on `origin` is missing, or points at the checked-out commit or one of its ancestors. If a higher version of the same major is tagged, the major tag can point anywhere, and the script leaves it in place unless it can move it forward.
- For the newest major, or a new one, the commit is on a freshly fetched `origin/main`. If `origin` has a lower version of that major, the commit also descends from the highest of them, so a release cannot move the major tag back to older code.
- For an older major, the commit is on an `origin` branch and descends from the highest lower version of that major on `origin`. It does not have to be on `origin/main`, because `v2` fixes come from a commit that keeps `default: "opencode"`. One case differs: to finish the first release of a major after a newer major shipped, the commit must be on `origin/main`.
- A `v2` release passes the `v2` engine check (`check_release_tag.py --mode v2-engine`).

The script then pushes the version tag, creates the GitHub release, and moves the major tag. The major tag moves last, so `@v3` never points at a version that has no release.

If a step fails, check out the same commit and run the same command again. The script reads the tags on `origin` and the releases on GitHub, and runs only the missing steps. When no step is missing, it changes nothing and exits with 0, even if the release branch is gone from `origin`. The check on the major tag still applies to a finished release. If someone moved that tag to a commit that the check refuses, the script changes nothing and exits with an error.

A new release takes the "Latest" mark, also for an older major. A release whose version tag was already on `origin` does not take the mark when a higher version of any major is tagged there.

The copy of the script in the `v2.2.0` code does not have these checks. To release a `v2` fix, run the script from a checkout of `main` and pass the `v2` checkout as `--repo-root`.

A `v2` tag must keep `opencode` as the `engine` default, because the `harness` default ships only in `v3.0.0` ([maintainer's answer on #224](https://github.com/Bytefloww1013/ByteMark/pull/224#issuecomment-7927272243)). When a tag that is `v2` or starts with `v2.` is pushed, `.github/workflows/action-tag-check.yml` runs `harness/scripts/check_release_tag.py --mode v2-engine`. The check fails when the tag's `action.yml` defaults `engine` to anything but `opencode`. The workflow runs after the tag exists, so it reports the mistake and cannot block a tag that someone pushed by hand. When it fails:

1. Point the moving `v2` tag back at the last good `v2.x.y` tag, so `@v2` callers keep OpenCode.
2. Publish the `v2` fix again as a new `v2.x.y` from a commit whose `action.yml` keeps `default: "opencode"`, and point `v2` at it.
3. Delete the bad `v2.x.y` tag only if no published release holds it.

Two setup steps fall to the maintainer before the first harness release: turn on immutable releases, and create the GitHub App token for the pin-bump workflow.

#### Recover a stopped release

Harness tags never move, so a normal new run for a published tag stops at the tag check. To continue a stopped release, open its run and select **Re-run failed jobs**. GitHub allows a re-run for 30 days after the first run.

- **The "Latest" check failed.** The run shows as failed, but the pin-bump pull request still opens. Set "Latest" back to the Action release that held it, then re-run the failed jobs. If a newer Action release correctly holds "Latest", leave the mark alone. A re-run then fails again, because the check expects the release that was "Latest" before the harness release.
- **The pin-bump job failed.** Re-run the failed jobs. The job reuses its branch when the branch changes only `bytemark/harness-pin.json` and holds the same pin, and it reuses an open pull request from that branch. If the branch differs, the job stops and names it. Check the branch, delete it, then re-run the failed jobs. The job also stops if `main` pins a newer harness version, so a late re-run of an older release cannot downgrade the pin.
- **A draft release is left over.** The publish job stops before it creates another draft and prints the URL of the draft. Delete the draft, then re-run the failed jobs.

A re-run cannot continue the release after 30 days, or when the publish job failed although the release is published. In both cases, start the workflow again on `main` with the release's tag and `pin_bump_only` turned on:

```bash
gh workflow run harness-release.yml --ref main -f tag=harness-vX.Y.Z -f pin_bump_only=true
```

This run skips the build, the publish job and the "Latest" check. It opens the pin-bump pull request from the release's own `SHA256SUMS`, and it reuses a branch or pull request as a re-run does. The run stops if the tag does not exist, if the release is a draft or a prerelease, if the release has no `SHA256SUMS` asset, or if `main` pins a newer harness version. The pull request lists the compiled plugins only if the release notes record them.

### The `engine` input

The [#51 decision](https://github.com/Bytefloww1013/ByteMark/issues/51#issuecomment-7641540278) and the [maintainer's answers on questions 5 to 7](https://github.com/Bytefloww1013/ByteMark/issues/51#issuecomment-7642009310) set the `engine` input:

- **The input.** `engine` takes `opencode` or `harness`, and `opencode` is the default in `v2`. It ships alone, in a minor `v2` release. FF-0002-5 becomes a required check from the pull request that adds it. The operator config file input comes later, with the #48 schema.
- **When the binary cannot run, the job fails.** With no asset for the runner's OS and architecture, the error names the platform and points to `engine: opencode`. A SHA-256 mismatch, or a missing release or asset, fails the job with no fallback to OpenCode.
- **Inputs for one engine.** Under `engine: harness`, each OpenCode-only input with a non-default value gets a warning in the job log and the step summary. `allow-unsandboxed-bash` is one of them. `allow-bash` applies to both engines, and so do the log inputs `upload-logs`, `log-retention-days` and `log-artifact-name`. The same rule applies in reverse to inputs that only the harness uses.
- **Routing config.** Under `engine: harness` in `v2`, the Action's routing also reads its repo config from the base commit, so the routing and the harness read the same commit.
- **The default flip.** The default flips to `harness` in its own major release as soon as the switch condition holds. If `v3.0.0`, the #14 flip of `repo-config-source`, has not shipped by then, the two ship together. The condition held on `harness-v0.2.2` ([the exit-test result](#the-harness-met-the-switch-condition-on-harness-v022)), and a partial rerun on `harness-v0.2.3` kept it ([the rerun result](#a-partial-rerun-on-harness-v023-kept-the-switch-condition)). [#218](https://github.com/Bytefloww1013/ByteMark/issues/218) changes the `engine` default in `action.yml` to `harness`, and the maintainer decides what else ships with it in `v3.0.0`.

### The replay-set exit test

v1 is done when the harness meets the switch condition. The maintainer set it in the [ADR-0002 amendment](adr/0002-harness-repo-layout.md#amendment-2026-12-11-the-harness-is-the-goal):

> On the replay set, the harness's recall is no more than 5 percentage points lower than that of the ByteMark Action on OpenCode, and its false findings are no more than 10% higher.

On 2026-12-12, after the #22 baseline came in very low, the maintainer set the [final switch condition](adr/0002-harness-repo-layout.md#follow-up-2026-12-12-the-maintainer-sets-the-final-switch-condition). It replaces the 5-point band in the sentence above and the maintainer's earlier refinement of that band:

- **Same setup.** The harness and the ByteMark Action on OpenCode run with the same model on the same pull requests of the replay set.
- **Recall.** Recall compares the average over the 3 runs per head, as the #22 results report it. The harness's average count of known bugs found must be at least 80% of OpenCode's. The maintainer calls this band "within 20%". It is relative to OpenCode's count, not a difference in percentage points.
- **Low baseline.** While OpenCode's strict-pair recall is low, the harness must match OpenCode's count instead. No drop is allowed. The maintainer confirmed on 2026-12-12 that "low" means OpenCode's strict-pair recall is under 20%.
- **Pair sets.** The maintainer confirmed on 2026-12-12 that the rule applies to both pair sets, the strict pairs and all pairs.
- **False findings.** The count is the number of verified false findings over the same design of 25 heads with 3 runs each. Findings that a scorer traces to the replay setup do not count. The harness may have no more than 10% more than the baseline.

A review run first stated these two points to the maintainer. The maintainer confirmed both on 2026-12-12.

The review run's [reading](adr/0002-harness-repo-layout.md#follow-up-2026-12-12-23-is-a-sequencing-gate) of the 10% still applies: it is a relative rise in the false-finding count. Its reading of the 5 points as an absolute difference in recall no longer applies, because the final condition has no 5-point band.

The OpenCode baseline is arm A1 from the [#22 results](https://github.com/Bytefloww1013/ByteMark/issues/22#issuecomment-7641559768). It ran ByteMark on OpenCode 2.4.5 with the model `anthropic/claude-sonnet-5-5#high` on every tier and no fallback model, for 75 runs: 25 heads, 3 runs each.

| Measure | A1 result |
| --- | --- |
| Strict pairs found | 0.67 of 40 on average (1.7%), spread 1 pair |
| All pairs found | 5.67 of 53 on average (10.7%), spread 1 pair |
| Findings | 121: 64 true, 7 false and 50 unverifiable |
| False findings per run | 0.09 on average |
| Failed runs, fallbacks, timeouts | 0, 0 and 0 |

The #22 comment adds a note after scoring: 3 of the 7 false findings trace to the replay setup, and without them the mean is 0.05 per run. The comment says that this split is not a frozen rule. The maintainer's switch condition makes the split part of the measure, so the false-finding baseline is 4. Score the harness arm by the same frozen rules as A1, and leave out the false findings that a scorer traces to the replay setup.

A1's strict-pair recall is under 20%, so the low-baseline rule applies today, to both pair sets. The 80% band applies once OpenCode's strict-pair recall reaches 20%. Against A1, the exit test is:

| Measure | A1 baseline | The harness needs |
| --- | --- | --- |
| Strict-pair recall | 0.67 of 40 (1.7%) | At least 0.67 of 40 on average (1.7%) |
| All-pair recall | 5.67 of 53 (10.7%) | At least 5.67 of 53 on average (10.7%) |
| False findings over 75 runs | 4: 7 scored, minus 3 that trace to the replay setup | At most 4. 10% more than 4 is 4.4, which rounds to 4 |

The replay set itself stays outside this public repo, because it names pull requests in private repos.

#### The harness met the switch condition on `harness-v0.2.2`

The [#70](https://github.com/Bytefloww1013/ByteMark/issues/70) rerun ran ByteMark `v2.1.4`, which pins `harness-v0.2.2`, with `engine: harness`. It used the A1 design: the same model, and the same 25 heads with 3 runs each. The judges scored the runs by the frozen A1 rules. The [#26 results comment](https://github.com/Bytefloww1013/ByteMark/issues/26#issuecomment-7884061883) of 2026-12-20 reports the result:

| Measure | The harness needs | `harness-v0.2.2` result | Verdict |
| --- | --- | --- | --- |
| Strict-pair recall | At least 0.67 of 40 on average (1.7%) | 1.33 of 40 on average (3.3%) | Pass |
| All-pair recall | At least 5.67 of 53 on average (10.7%) | 6.67 of 53 on average (12.6%) | Pass |
| False findings over 75 runs | At most 4 | 0 verified false findings | Pass |
| Findings | Not part of the condition | 67: 37 true, 0 false and 30 unverifiable | Not applicable |

This result covers `harness-v0.2.2` only. The next section covers a partial rerun on `harness-v0.2.3`.

#### A partial rerun on `harness-v0.2.3` kept the switch condition

`harness-v0.2.3` ships in ByteMark `v2.1.5` and carries the [#219](https://github.com/Bytefloww1013/ByteMark/issues/219) fix for [#217](https://github.com/Bytefloww1013/ByteMark/issues/217). The rerun covered 7 of the 25 heads: the heads where the docs-drift flow ran on `harness-v0.2.2`. It ran each head 3 times (21 runs) with the same model, tools, judge brief and scoring rules as the #70 rerun, and one judge scored the runs. The scores put the 7 new heads in place of the same heads in the `harness-v0.2.2` data, so the other 18 heads keep their `harness-v0.2.2` results. The [#218 rerun comment](https://github.com/Bytefloww1013/ByteMark/issues/218#issuecomment-7889581431) of 2026-12-20 reports the result:

| Measure | The harness needs | Result with the 7 heads on `harness-v0.2.3` | Verdict |
| --- | --- | --- | --- |
| Strict-pair recall | At least 0.67 on average | 1.33 on average | Pass |
| All-pair recall | At least 5.67 on average | 6.33 on average (6.67 on `harness-v0.2.2`) | Pass |
| False findings | At most 4 | 0 | Pass |
| Findings in the 21 runs | Not part of the condition | 17: 13 true and 4 unverifiable | Not applicable |

On the same 21 runs, `harness-v0.2.3` made no `docs-refuter` tool calls and never said that it refuted candidates itself.

### Build details delegated to the review run

ADR-0003's shell amendment left three points to this spec. A fourth point came up while the spec was written. The review run decided all four.

#### The environment allowlist grant reaches the shell sandbox, narrowly

An operator name in `grants.env-allowlist` adds that variable, with the harness process's value, to the sandbox's fixed non-secret environment. The loader refuses three kinds of name, with an error that names the key and the file:

- A name that matches the repo's existing secret-name rule: `SECRET_ENV_VAR_PATTERN` in `bytemark/common.py`, mirrored in `opencode-plugins/bytemark-scrub-env.js`.
- A name that the kernel's secret store binds as a provider credential.
- The GitHub and runner token names.

v1 has no override for those names. Each granted name logs the grant warning. The grant adds names to the sandbox's environment only. If the kernel's git service starts a child process, the grant does not reach it.

Delegated to the review run on 2026-12-12 by ADR-0003's shell amendment (last bullet of *What the shell means for a review*). The reasons:

- In v1 the sandbox is the place where the harness passes an environment to PR code. The process form is deferred, and the pre-loop test step is [declined](https://github.com/Bytefloww1013/ByteMark/issues/210#issuecomment-7927272281).
- Tests often need variables that trusted setup steps set. The #48 sketch's own example grants `RUST_LOG`.
- The grant is operator-only, named and logged with a warning. That is the mechanism that [ADR-0001](adr/0001-safe-by-default-operator-opt-in.md) and ADR-0003 invariant 1 set.
- Refusing secret names keeps FF-0003-10 true as written. A dummy provider key is a bound credential and matches the secret-name rule, so no grant can put it in the sandbox.

#### The ByteMark Action installs bwrap, and the harness never does

In the Action, the prepare step that provisions bubblewrap for the OpenCode engine today runs before the Action starts the harness binary. That step is in `bytemark/sandbox.py`. It runs `apt-get install bubblewrap` and loads the AppArmor profile, only on GitHub-hosted runners with passwordless sudo. Self-hosted runners are probed only. Harness CI runs the same provisioning before the FF-0003-10 test, so CI tests the setup that the Action uses. The harness binary only probes. When the probe fails, it denies the shell with a warning ([ADR-0003 invariant 6](adr/0003-plugin-kernel-shape.md#decision)). Outside the Action, the operator installs bwrap.

Delegated to the review run on 2026-12-12 by ADR-0003's shell amendment (last bullet of *What the shell means for a review*). The reasons:

- Both engines get one provisioning path. #34 and #39 built it, and the Action's CI already runs it on GitHub-hosted runners.
- The kernel needs no `sudo`, no package manager and no network access.
- A failed install has the same result for both engines. The shell is denied, and the Merge Risk floor of 3 applies.

#### A per-command time limit of 120 seconds, and at most 600 seconds on request

A shell command gets 120 seconds by default. The model may ask for a longer limit, up to 600 seconds. Operator config sets both numbers, and repo config can only lower them, as #48's tighten-only rule says. The time limit is a limit, not a grant. When a command runs past its limit, the kernel kills the sandbox's whole process tree. It returns the bounded output so far, with a note that names the limit. The run budget from #45 still bounds the total.

Delegated to the review run on 2026-12-12 by ADR-0003's shell amendment (last bullet of *What the shell means for a review*). The reasons:

- The #22 baseline ran on OpenCode 2.4.5. Its shell tool defaults to 120 seconds (`DEFAULT_TIMEOUT_MS = 2 * 60 * 1_000` in `packages/core/src/tool/plugin/shell.ts` at that version) and lets the model ask for a longer limit. Matching the default keeps the harness comparable with the baseline on the replay set.
- The 600-second cap bounds a single command. In OpenCode 2.4.5, the `shell.ts` input schema sets no upper limit on the timeout that the model asks for.
- OpenCode moves a timed-out foreground command to the background in some contexts. The harness has no background jobs, so it kills the command.

#### When the operator and repo config both turn the shell off, the kernel records the operator reason

The operator layer and repo config can each disable `shell`. When both do, the shell is denied, and the Merge Risk floor is 3 whichever reason the kernel records (see [Sink format and Merge Risk](#sink-format-and-merge-risk)). The kernel records one reason, the operator reason.

ADR-0003 does not decide this case. It falls under the maintainer's 2026-12-11 delegation of the remaining harness choices to the review run, which [ADR-0002](adr/0002-harness-repo-layout.md#follow-up-2026-12-12-23-is-a-sequencing-gate) records. The review run decided it on 2026-12-12. The reasons:

- The operator disable alone denies the shell, whatever repo config says, because a disable from any layer wins and repo config cannot enable the shell again. The operator reason names the setting that decides the result.
- Under `repo-config-source: head`, a pull request can change repo config but not the operator layer. A pull request therefore cannot change the recorded reason when the operator turned the shell off.
- The reason matches FF-0003-11's first fixture, in which an operator disable records the operator reason.

## Testing decisions

A good test checks what a user of the harness can observe: the result file, the body file, the exit status, the job log, the run events and what the sandbox lets a command see. It does not check private kernel state. Each seam below exists in a decision, and the highest one comes first.

- **The binary on the fake provider.** This is the main seam. A review runs end to end on a fake provider with no network and no secret. FF-0003-7 uses it to disable each plugin in turn, except the plugins that the built-in defaults require (`budget` and `schema`), which cannot be disabled. #21's two observer checks use it: a review gives the same findings with every observer on and with none, and a test observer at `full` on a run with a planted dummy key receives no event that holds the key.
- **The harness output through the Action.** A contract test passes harness output through the current normalizer and poster in a stubbed run ([ADR-0002 coupling row 2](adr/0002-harness-repo-layout.md#coupling-across-the-boundary)). It checks the output against the shared block schema, and it supplies the route file from an existing routing fixture, as the Action's stubbed run-and-post test does. Cases cover each shell state and its Merge Risk floor.
- **The config loader.** The #44 contract tests cover an unknown key, a duplicate key in a struct and in a map, `enabled: no`, an alias bomb under the budget, and an error that carries line, column and key path. FF-0003-5 uses a fixture repo whose PR head edits the config, a profile and a plugin file. FF-0003-8 generates the schema and diffs it. A repo declaration of executable content fails with a named error from either config source, and a skill with an inert `scans/` directory and text that documents a command still loads ([#15 recommendation](https://github.com/Bytefloww1013/ByteMark/issues/15#issuecomment-7633034711)). The merge rules get one case each: a repo disable, an operator disable against a repo enable (FF-0003-11), a repo attempt to raise a limit, an operator-only key in repo config, and the operator file against an Action input.
- **The retry decision.** The decision function in `review-core` takes a class, an attempt count, a wait hint and the time left, and returns resend, move or stop. It is tested with no I/O, as #45 sets.
- **The sandbox.** FF-0003-10 runs on a GitHub-hosted runner after the Action's provisioning. One added case covers the allowlist grant: a config that grants the dummy provider key's name fails to load, with an error that names the key and the file. Another case runs a command past its time limit and asserts that the process tree is gone and that the note names the limit. FF-0003-11 stubs a failed probe. One added FF-0003-11 case has the operator layer and repo config both disable `shell`, and asserts that the recorded state is denied with the operator reason. FF-0003-12 loads a declarative fixture plugin that declares `sandboxed-exec`.
- **The dependency graph.** FF-0003-2 and FF-0003-3 read `cargo metadata` from the workspace skeleton on.
- **The git service.** FF-0003-6 uses a fixture repo with hooks, a filter driver, `core.fsmonitor`, `diff.external`, a `textconv` driver, and `log.showSignature` with `gpg.program` set. It runs config loading and scripted `diff`, `git-log`, and `git-blame` tool calls, and asserts that no trap ran.
- **The release.** FF-0002-3 and FF-0002-4 run in the release workflow. FF-0002-5 runs from the pull request that adds the `engine` input.

The prior art in this repo is the Action's shell sandbox tests, its live OpenCode CI job, which provisions the sandbox as the prepare step does, and the stubbed run-and-post test that ADR-0002 row 2 names.

## Out of scope

- Writing v1 itself. That is [#26](https://github.com/Bytefloww1013/ByteMark/issues/26).
- A plugin for the `models-dev` row of the v1 scope. A release-time check takes its place ([#208](https://github.com/Bytefloww1013/ByteMark/issues/208#issuecomment-7935500461)).
- Four plugins that the plan named and that are now declined: `test-run` ([#210](https://github.com/Bytefloww1013/ByteMark/issues/210#issuecomment-7927272281)), `bytemark-scans` ([#211](https://github.com/Bytefloww1013/ByteMark/issues/211#issuecomment-7927272256)), `github-review` ([#212](https://github.com/Bytefloww1013/ByteMark/issues/212#issuecomment-7927272215)) and `code-graph` ([#205](https://github.com/Bytefloww1013/ByteMark/issues/205#issuecomment-7936249399)). Each of the first three issues says why, and what would reopen it.
- The process plugin form, the WASM form, and any `exec` or `net` grant ([#13 amendment](https://github.com/Bytefloww1013/ByteMark/issues/13#issuecomment-7639706748)).
- A pre-loop test step. The model runs tests through the sandboxed shell instead.
- An unsandboxed shell mode. It would need a named operator grant through a new amendment to #13.
- An observer from outside the binary, and the event-schema ADR that it needs first.
- Porting the Action's routing, scans or posting to Rust.
- Removing the OpenCode path. That needs its own ADR after the switch.
- macOS and Windows assets, and a moving harness tag.
- The replay set's contents.

## Further notes

These points have no decision yet. The build tickets propose them, and the maintainer confirms:

- **Event and output bounds.** The [#21 decision](https://github.com/Bytefloww1013/ByteMark/issues/21#issuecomment-7640077887) asks this spec for the bound numbers, the trace cap and the default level. The [event text limit](#run-events-and-observers) of 4 KiB is provisional. The kernel's default per-tool output bound remains open, and the built-in default is 50 KiB until a decision sets it. The trace file cap is `settings.telemetry-log.max-file-bytes`: 20 MiB by default, and at least 64 KiB. The default trace level is `full` (#203). With the default configuration no observer subscribes at `full`, so a default run fills no text fields on the bus. The opt-in `telemetry-log` observer subscribes at `full` only when the operator layer enables it and does not set `level: summary`.
- **Names.** The config key names other than those above, the shell-state key in the result, the pin file's path and the FF-0003-9 label are left to the build tickets.
- **Required plugins and FF-0003-7.** The built-in defaults require `budget` and `schema`, and nothing disables a `require` entry. FF-0003-7 runs a review with each non-kernel plugin disabled. The build ticket for FF-0003-7 says how the matrix treats required plugins.
- **`allow-bash` and the operator file.** An Action input fills only a key that the operator file leaves unset. If the operator file sets `plugins.tools.disable`, the build ticket must still apply `allow-bash: "false"` as a disable of `shell`. Otherwise the input is ignored with no warning. The maintainer confirms how a disable set from an input merges with one from the file.
- **Declarative rules files.** Shape A YAML rules files (`plugins.load[].rules`, `api: 1`) are data-only. Unknown keys, executable keys, YAML tags, anchors, aliases, and merge keys fail at load. Each file holds one or both sections:
  - `checks` holds path-scoped structural checks (`id`, `paths`, `check`). The `markdown` profile places only fixed interpretation instructions in the system prompt and puts the escaped check data in an untrusted-data block in the user prompt, capped at 8 KiB across all loaded files. The model interprets path scope and can miss a match.
  - `filters` holds deterministic finding-drop rules (`id`, `paths`, optional `severities`, optional `action: drop`) that `in-diff` applies. Both `high` and `critical` findings are protected. Listing either in `severities` fails at load, and omitting `severities` matches only `low` and `medium` findings. Whenever any filter changes the finding set, the kernel recomputes `max_severity`, `risk_breakdown.finding_severity`, and `verdict` from the remaining findings. The recomputed verdict uses the Action normalizer's critical and high severity floors, while `merge_risk` stays unchanged. A declared `max_severity` above the remaining findings is replaced after a drop. If `in-diff` is disabled and a valid rules file defines `filters`, the binary logs a redacted warning naming the file, the `filters` section, and `in-diff`, keeps `checks` active, and finishes the review without dropping findings.
  - Repo-layer rules load only from the pinned base commit through `Repo::read_base_file`, never from the PR head. Operator-layer rules load from local regular files without following symlinks, refuse paths that overlap the PR checkout, and stay hidden from the shell sandbox. Because repo `plugins.load` replaces operator `plugins.load` (including `[]`), operators cannot enforce mandatory checks through `load`.
- **`in-diff` outside-diff behavior.** When the PR diff is present and not truncated, `in-diff` keeps every remaining finding outside changed lines, including `low` and `medium` findings, and marks each with a `[outside-diff] ` prefix on `summary`. This keeps `schemas/review-result.schema.json` closed and matches the OpenCode path, where `bytemark/post_review.py` suppresses only off-diff inline comments and leaves the finding in `result.json`. When the diff is absent or truncated, `in-diff` treats changed lines as unknown and leaves unmatched findings unchanged.
