---
description: ADR-0004 deciding the run-event schema that harness traces and converted OpenCode runs share, with trace levels, writer redaction and the file cap.
---

# Harness traces and converted OpenCode runs share one versioned run-event schema

- Status: Accepted, 2026-12-21. Proposed 2026-12-20.
- Decides: the event-schema ADR that the [#21 decision](https://github.com/Bytefloww1013/ByteMark/issues/21#issuecomment-7640077887) asks for before a scorer reads the trace format, as part of [#203](https://github.com/Bytefloww1013/ByteMark/issues/203) for [#27](https://github.com/Bytefloww1013/ByteMark/issues/27).
- Decision type: Type 1. A scorer that reads the trace makes the format a one-way door.
- Deciders: the ByteMark maintainer; agent-drafted: yes.
- Scope: the run events in `harness/crates/plugin-api/src/events.rs`, the `telemetry-log` observer in `harness/crates/plugins/telemetry-log/`, the `settings.telemetry-log` block of `review.yaml`, the converter and scorer in `bytemark/run_trace.py`, and the token rules in `bytemark/token_shapes.py`.
- Supersedes: none.

## Context and forces

- The #21 decision fixed one versioned run-event schema for the event bus and a later trace file. It set the envelope, the events, the two levels, writer redaction, a file cap and the compatibility rule. It left the numbers to the spec and the format to this ADR.
- The opt-in `telemetry-log` observer (#106, #134) already writes the bus events to a JSON Lines file. Before this ADR, it always subscribed at `full`, wrote each event unchanged and had no file cap.
- #27 asks for traces that show whether a requested skill or tool ran, and that compare the harness with other review engines. The replay-set exit test (#70) needs traces to explain missed findings.
- The trace holds untrusted text. Tool results quote repository files, and findings quote pull request text. The kernel removes only the secrets it holds.
- OpenCode's `run --format json` writes its own event stream. The OpenCode path reads only its `step_start`, `text` and `error` events today.

## Decision

### Every line is one run event

A trace is a JSON Lines file. Each line is one JSON object, and every object carries this envelope:

| Field | Meaning |
| --- | --- |
| `schema_version` | `1`. The rule below says when it changes. |
| `run_id` | The run's id. A converted OpenCode run uses its `sessionID`. |
| `seq` | The event's position in the run, from 1. It has gaps only where the file cap dropped an event. A copy that `collect-logs` cut does not start at 1. |
| `time` | RFC 3339 UTC with milliseconds, such as `2026-12-20T15:58:55.086Z`. |
| `event` | The event name. |
| `text_cut` | Present only when the text bound cut a field. It maps each cut field to the bytes cut. |

The event fields follow the envelope on the same object. [Run telemetry](../run-telemetry.md) lists the fields of each event.

### Two levels decide which text a trace holds

At `summary`, a trace holds every event and every count, name, id and status. At `full`, it adds the free text that can quote code, pull request text or model output:

| Event | Fields only at `full` |
| --- | --- |
| `tool_called` | `arguments` |
| `tool_result` | `result` |
| `finding_produced` | `summary`, `evidence` |
| `finding_dropped` | `title` |
| `run_finished` | `skills_applied` |

This answers the #27 question of which fields belong in `summary`. The split follows what a scorer needs to count tokens, tools and findings. Every count stays at `summary`. Text that only a person reading one run needs moves to `full`. `finding_produced.title` stays at `summary`, so a scorer can match findings across runs by file, line and title.

The operator picks the level with `settings.telemetry-log.level`. Unset means `full`, as before this ADR. Repo config may lower the level to `summary` and never raise it. At `summary`, `telemetry-log` subscribes at `summary`, so the kernel builds no `full` text for it.

### The compatibility rule

A consumer ignores event names and fields that it does not know. Adding an event or an optional field keeps `schema_version`. Renaming or removing an event or a field, or changing a field's type or meaning, bumps it. A consumer refuses a line with a `schema_version` it does not know.

This ADR adds `run_finished.skills_applied` and the `trace_capped` event. Both are additions, so `schema_version` stays `1`. Only the trace writer adds them, when it encodes a line. The plugin-api types and the event bus never carry them, so no observer sees them.

A new value in a field that names something is an addition too. The opt-in `refuter` pass (#207) writes `finding_dropped` with `filter` set to `refuter`, the name of the pass and not a filter id. It also counts its drops under the key `refuter` in `run_finished.findings_dropped`. On 2026-12-21 the maintainer decided that this change keeps `schema_version` at `1`. A consumer must not assume that every `filter` value is a filter plugin id.

A capped trace can have gaps in `seq`, where the cap dropped events, and events at `full` without their `full` text. A consumer must not expect `seq` to run without a gap, or a `full` field on every event of a `full` trace.

### The writer redacts again

The kernel removes every secret value it holds before an observer sees an event. Before it writes a line, `telemetry-log` also replaces each secret in a known token shape with `[REDACTED]`:

- GitHub tokens: `ghp_`, `gho_`, `ghu_`, `ghs_` and `ghr_` followed by 20 or more letters and digits, and `github_pat_` followed by 22 or more letters, digits or `_`.
- AWS access key ids: `AKIA` or `ASIA` followed by 16 capitals or digits, with no letter, digit, `_` or `-` right after.
- Google API keys: `AIza` followed by 35 letters, digits, `_` or `-`.
- Slack tokens: `xoxa-`, `xoxb-`, `xoxo-`, `xoxp-`, `xoxr-` and `xoxs-` followed by 10 or more characters.
- Provider API keys: `sk-` followed by 20 or more letters, digits, `_` or `-`.
- The token after `Bearer `: 20 or more letters, digits, `.`, `_`, `~`, `+`, `/`, `=` or `-`. Periods at its end are not part of it, since they end a sentence.
- PEM and PGP private key blocks, from `-----BEGIN ... PRIVATE KEY-----` or `-----BEGIN ... PRIVATE KEY BLOCK-----` to the matching end line, or to the end of the text when the bound cut it. The label after `BEGIN ` has at most 40 characters. Both redactors count characters, not bytes.

Each shape except a key block must start a word, so `my-sk-...` and `notghp_...` stay as they are. A token starts a word at the start of the text, after a character that cannot be part of a token, or right after a JSON escape. Tool arguments are JSON text, so a newline before a key reads `\n`, and the `n` must not hide the key. The writer counts `\n`, `\t`, `\r`, `\b`, `\f` and every `\uXXXX` as a word break after any number of backslashes. JSON inside JSON writes a newline as `\\n`, which could also be an escaped backslash and a letter `n`. That case could go either way, so the writer redacts it.

An `sk-` key or a `Bearer ` token made only of lowercase words of at most 16 letters, joined by one hyphen or two with none at either end, is CSS or prose and stays: `sk-cube-grid-spinner-animation-large`, the BEM class `sk-spinner-container--extra-large-modifier` and `Bearer authentication-schemes-are-described-in-the-spec.` are three examples. A digit, a capital, another sign or a longer run makes it a token. Where a case could go either way, the writer redacts it.

`tests/fixtures/run_trace/redaction-cases.json` holds the cases, each with its exact result, and the converter passes the same table as the writer.

In Python, these rules live in one place, `bytemark/token_shapes.py`. The converter uses them as they are. `collect-logs` uses them on the run logs it uploads, after it removes the secret values in its environment, and writes `***` for each secret, the marker GitHub Actions uses. A log has no 4 KiB field bound and can hold 20 MiB, so two rules differ there.

First, a log does not look for where a private key ends, because tools print a key in too many layouts: with line numbers, diff marks or `git blame` headers, in quotes, in nested JSON, or split over string literals. After a private BEGIN label, a log hides each run of base64 text close by as one `***`, and keeps the rest, the labels included. A run is made of `A-Z`, `a-z`, `0-9`, `+`, `/` and `=`, where `\/` counts as `/`, and an escape such as `\n` or `\u0041` ends it. The scan reads 512 characters after the label, 512 more after each run of 40 and 64 more after a shorter run of key text, and stops at the next BEGIN or END label of any kind or at `bytemark-review:`. A run of 40 or more is key text, and so is a run of 16 to 39 with a digit or a `+`, but not a run of hex digits in one case, such as a commit SHA or a digest, the end of a float such as `1.7976931348623157e+308`, or a run of `=`, `+` and `/` only. When a private END label stops the scan after key text with a digit or a `+`, the other runs since the last run of 40 are hidden too, except a number, `true`, `false` and `null`, which JSON writes outside a string.

Second, a GitHub token is hidden after any character, as the log rule before #233 did, because a log can hold one right after a color code or URL-encoded text. Every row of the table passes through `collect-logs` too, with `***`. In a private key row, the labels stay and each run of key text becomes `***`. The two rows for a GitHub token after a letter hide the token, where a trace keeps it. The log rule before #233 also hid `github_pat_` with fewer than 22 characters after it. Such a text is an identifier or a piece of a token, and it now stays readable, as in a trace.

These are known limits:

- With no END label, a line of fewer than 40 characters with no digit and no `+` stays, wherever it is in the key, and so does a last line of fewer than 16 characters.
- A key in another encoding, such as percent, hex or `\u002b` for `+`, or a key in lines of fewer than 16 characters, is not found.
- A key line is not found after 512 or more characters of other text, or after 64 or more when the last line that counted as key text has fewer than 40 characters. A line of fewer than 40 with no digit and no `+` does not count there. In a key wrapped below 40 columns behind a line prefix, such as a timestamp, such a line can end the scan, and the lines after it stay readable even with an END label. A log with one long JSON record for each key line also leaves the key readable.
- In the text that the scan reads, a name of 16 or more characters with a digit is hidden, and so is a path of 40 or more letters and `/`.

The kernel bounds each text field to 4 KiB before an observer sees it, so the writer cannot redact before that bound. A token that straddles the cut would reach the writer as a prefix too short for any shape. So in a field that a bound cut, a token that runs into the cut is redacted at any length. The field's `text_cut` entry marks the kernel's cut. For `tool_result.result`, `bytes - bytes_cut` marks the cut that the kernel makes at the tool's output bound. The kernel removes the secrets it holds, measures `bytes`, cuts, and only then appends its truncation note, so the offset holds in the text the writer receives. When `[REDACTED]` is longer than the part it replaces, the writer shortens the field so it stays within 4 KiB. A marker that the bound would split moves left over the text before it, so the field keeps one whole marker for each secret it held. The cap drops whole text fields after redaction, so it never cuts a secret. The converter owns its bound, redacts each field before it bounds it, and keeps each marker whole the same way.

Some tools cut their own text before the kernel sees it. `diff` and `scan-read` cut an over-long line to fit their output bound. `outline` cuts a long symbol name, and its header when the bound is too small for it. `git-blame`, `git-log`, `jq` and `shell` can stop at a read cap inside a line. The time limit of `shell` can stop a command in the middle of a write, and so can a signal. A background process that still holds the output open can end it early too. In each case `bytes_cut` can be 0, so the tool reports the byte offset of each cut in `ToolOutput::cuts`. The kernel moves the offsets when it redacts the text, and drops each one whose place is no longer in the text. Observers get the rest in the `cuts` of the `tool_result` event. The writer redacts a token that runs into one of them at any length, up to the cut. Text that matches a whole token without the cuts is redacted whole, so a wrong offset shows no part of it. The list is not in the trace or in the text the model sees.

One gap remains. When a tool's cut or a context pack's cap cuts a token, such as the `pr-context` cap on a long pull request body, the model sees the part before the cut and may repeat it in a later field. No cut marks that field, so a part shorter than its shape stays.

This answers the #27 question of which secrets reach a trace that the kernel never held. They are keys that the reviewed repository holds, keys in pull request text, and keys that the model repeats. A tool reads the first group, and findings quote the other two. The list covers token shapes only. A password or a key with no fixed prefix still reaches a `full` trace.

### `run_finished` records which loaded skills the model applied

At `full`, `run_finished.skills_applied` holds one entry for each skill that a `skill_loaded` event loaded:

| Field | Meaning |
| --- | --- |
| `skill` | The skill name, as `skill_loaded` gives it. |
| `applied` | `true` when `evidence` is not empty. |
| `evidence` | The `seq` of each event that names the skill, at most 8. |

An event names a skill when its `tool_called.arguments`, or its `finding_produced` title, summary or evidence, holds the skill name as a whole word in any case. A letter, digit, `_` or `-` before or after the name breaks the match. So `blast-radius` is named in `skills/blast-radius/notes.md` and not in `blast-radius-2`.

The writer fills the field from the events it received. The kernel never fills it, so it is absent on the bus, at `summary`, and when no skill loaded. The record shows that the model used or cited the skill. It does not show that the model followed every instruction in it, and it misses a name that the 4 KiB text bound cut.

### The file cap keeps the whole trace bounded

`settings.telemetry-log.max-file-bytes` caps the trace file. The default is 20 MiB, the size that `collect-logs` keeps of each log file, so a default trace uploads whole. The minimum is 64 KiB. Repo config may lower the cap and never raise it.

When an event does not fit, the writer acts in this order:

1. From that event on, it writes each event without its `full` text, as at `summary`. `run_finished` is the exception: it keeps `skills_applied` when it fits whole.
2. When the event does not fit even then, it drops the event.
3. After `run_finished`, it writes one `trace_capped` line.

The writer only moves forward and never rewrites a line it wrote. When the first event that does not fit is too large even without its text, the writer goes straight to step 2. `events_text_dropped` is then 0 while `events_dropped` is not.

Events other than `run_finished` stop 16 KiB before the cap. `run_finished` stops 512 bytes before it. So `run_finished` and the `trace_capped` line still fit after the trace fills. The `trace_capped` line holds:

| Field | Meaning |
| --- | --- |
| `max_file_bytes` | The cap. |
| `events_text_dropped` | The events written without their `full` text. |
| `events_dropped` | The events left out. |

Its `seq` follows the last written event, and its `time` repeats that event's time. A trace that the cap did not touch has no `trace_capped` line. A run that stops before `run_finished`, for example when something kills the process, gets no `trace_capped` line either. Apart from `skills_applied` and the redaction above, it is the same file that `telemetry-log` wrote before this ADR.

This answers the #27 question of which cap fits a review run. A model pass has at most 30 turns by default. A tool call at `full` adds at most about 8.5 KiB: 4 KiB of arguments, 4 KiB of result and two envelopes. So 20 MiB holds about 2,400 tool calls at the text bound, which is more than one review run makes, model moves included. This is arithmetic, not a measurement. How often the 4 KiB bound cuts useful evidence is not measured yet. `run_finished.text_fields_cut` and `text_bytes_cut` give the counts per run, and the #70 replay set is the place to sum them.

### A converter maps OpenCode runs onto the schema

`python3 -m bytemark.run_trace convert-opencode` reads the output of `opencode run --format json` and writes a trace. It runs outside the kernel, beside the scorer. Its mapping follows the OpenCode 2.4.5 source, the version that ByteMark pins. The tests also convert real output of OpenCode 2.6.5.

| OpenCode event | Run event | Mapping |
| --- | --- | --- |
| first event | `run_started` | `grants` is empty. |
| `step_start` | `request_sent` | `request` and `turn` count the steps. `provider` is `opencode`. |
| `step_finish` | `response_received` | Tokens as below. The converter copies `cost`. `duration_ms` runs from the matching `step_start`, by `messageID`. |
| `tool_use`, completed | `tool_called`, then `tool_result` with `status: ok` | `call` is `part.id` (`callID` in OpenCode 1.x). `arguments` is `state.input` as JSON. `result` is `state.output`. `duration_ms` and `bytes` come from `state.time` and the output. |
| `tool_use`, error | `tool_called`, then `tool_result` with `status: error` | `result` is `state.error`. |
| first `error` | `run_finished` with `status: failed` | `error` is the message that `run_opencode` reports for the event: `error.message`, else `message`, else `opencode error`. |
| end of stream | `run_finished` | Token and cost totals, and the converter's text-cut totals. `status` is `ok` when no `error` event came. |

OpenCode's `tokens.input` leaves out cache reads and writes, and its `tokens.output` leaves out reasoning. The run-event schema counts both inside the totals, so the converter adds them:

| Run-event field | From `step_finish.tokens` |
| --- | --- |
| `input_tokens` | `input` + `cache.read` + `cache.write` |
| `output_tokens` | `output` + `reasoning` |
| `cached_input_tokens` | `cache.read` |
| `cache_creation_input_tokens` | `cache.write` |
| `reasoning_tokens` | `reasoning` |

A field that OpenCode does not report stays absent, not zero:

- `run_started`: `base_sha`, `head_sha` and `config_source`.
- `plugin_loaded`, `skill_loaded`, `finding_produced` and `finding_dropped`: no OpenCode event carries them. OpenCode loads skills through its own `skill` tool, which the trace shows as a `tool_called` event.
- `request_sent.model` and `response_received.model`: present only when the `--model` flag names the model. `wire_format`, `attempt` and `moved_to` stay absent.
- `tool_result.refused_by` and `tool_result.bytes_cut`.
- `run_finished`: `findings_kept`, `findings_dropped` and `skills_applied`.

OpenCode writes 0 for a token count that the provider did not report, so a converted 0 can mean "not reported". The converter applies the writer's redaction list and the 4 KiB text bound to every text field. It keeps `arguments` and `result` only at `full`, and its default level is `summary`.

`python3 -m bytemark.run_trace score` reads any trace and reports the same fields for each: `requests`, the five token counts, `cost`, `tool_calls`, `tools`, `tool_results`, `tool_result_bytes`, `status`, `trace_capped` and `truncated`. It sums tokens over the `response_received` events, so a trace that lost `run_finished` still scores. A capped trace may have lost response events, so on a trace with a `trace_capped` line the scorer takes the token counts and `cost` from `run_finished`, and reports `null` for any that `run_finished` lacks. `requests`, `tool_calls`, `tools`, `tool_results` and `tool_result_bytes` still count only the events that the trace kept.

## Options considered

- **A new `trace` plugin beside `telemetry-log`.** The #21 decision named the plugin `trace`. Two observers would write the same events to two files with two sets of settings. Extending `telemetry-log` keeps one opt-in path, one file name and the existing safety checks on the path. Chosen: extend `telemetry-log`.
- **Default level `summary`.** That would be safer for a new user. It would also change what an existing operator's trace holds. #203 asks that the default trace stay unchanged. Chosen: `full` when unset.
- **The kernel decides whether a skill was applied.** The kernel would then add policy to the bus for one observer. The writer already sees every event, so it derives the record at write time. Chosen: the writer.
- **Drop whole events from the start of the file at the cap.** Then the file would have to be rewritten, and `run_started` would be lost. Writing forward and keeping a reserve for the end is simpler and keeps both ends. Chosen: write forward.
- **Zero for a count OpenCode does not report.** A scorer could not tell "none" from "unknown". The #21 decision asks for absent. Chosen: absent.

## Consequences

- A scorer can compare a harness run with an OpenCode run on tokens and tool use without knowing which produced the trace.
- An operator can keep a trace for every run at `summary` with little risk, and turn on `full` only for runs they need to read.
- The trace format is now a contract. A change that renames or removes a field needs a new `schema_version`, and the scorer and converter must change with it.
- The redaction rules must stay the same in `telemetry-log` and in `bytemark/token_shapes.py`. Both test suites read the same case table.
- `skills_applied` can be wrong in both directions. It says `false` for a skill that the model followed without naming it, or named only past the 4 KiB text bound. It says `true` when tool arguments or finding text name the skill in passing, for example in a path. Read it as evidence to check, not as a count of skills applied.
- Trace levels needed a kernel change, unlike ADR-0003's expectation that tracing would attach to the event bus with no kernel change. The kernel's config types now hold `settings.telemetry-log`, as they hold `settings.budget` and `settings.shell`. The kernel still depends on no plugin crate.

## Reversibility

The settings keys and the two new fields are additions. Removing them later would be a schema change under the rule above, so they are hard to take back once a scorer reads them. The writer's cap and redaction are internal behavior. Their numbers can change without a schema change, as long as `trace_capped` keeps its fields.

## Fitness functions

- A trace at `summary` holds no tool arguments, tool results or finding text (`the_summary_level_trace_holds_no_tool_or_finding_text` in `harness/crates/bytemark-review/tests/telemetry.rs`).
- A review gives the same findings with the trace off, at `summary` and at `full` (`findings_are_the_same_with_the_trace_off_at_summary_and_at_full`).
- A trace never passes its cap and counts what it dropped (`the_trace_file_stays_within_its_cap_and_counts_what_it_dropped`, and `the_file_never_passes_its_cap` in the `telemetry-log` unit tests).
- A secret that the kernel never held does not reach the trace file (`a_secret_the_kernel_never_held_is_redacted_in_the_trace_file`).
- The writer and the converter give the exact result of every row in `tests/fixtures/run_trace/redaction-cases.json` (`redaction_gives_every_result_in_the_shared_case_table` in the `telemetry-log` unit tests, `TestSharedRedactionCases` in `tests/test_run_trace.py`). `collect-logs` gives the same results with `***`, apart from the log rules above (`TestSharedTableInALog` in `tests/test_log_redaction.py`).
- In a log, no line of a key in a grid of 21 layouts is left, the text before its BEGIN label and after the key stays, and the JSON still parses (`TestPrivateKeyGridInALog` in `tests/test_log_redaction.py`). The grid covers RSA, PGP and encrypted keys, whole and cut keys, LF and CRLF, and raw text and JSON at depth 1 to 3. The layouts include `cat -n`, diff marks, `rg -n` and `rg --column`, an email quote, `git blame`, color codes, and keys split over Python, Rust and shell string literals.
- In a log, each rule of the key scan is tested at its limit: 512 characters after the label and after a run of 40, runs of 39 and 40, runs of 15 and 16 with a digit or a `+`, each kind of run that is no key text, each stop, the escapes, and the runs before a private END label (`TestKeyRunsInALog` and `TestKeyLabelsInALog`). `TestKnownLimitsInALog` pins the known limits above.
- In a log, each key that the #233 reviews saw leak is hidden, each ordinary text that they saw hidden stays, and the JSON still parses (`TestReviewCasesInALog`).
- A token that the 4 KiB text bound cuts leaves no part of its body in the trace (`a_token_the_event_text_bound_cuts_leaves_no_part_of_its_body_in_the_trace`, and `test_a_token_across_the_text_bound_is_redacted_before_the_cut` for the converter).
- The scorer reports the same token and tool fields for a harness trace and a converted OpenCode run (`tests/test_run_trace.py`).
- A token that a lowered tool output bound cuts, after a secret the kernel held, leaves no part of its body in the trace (`a_token_a_lowered_output_bound_cuts_after_a_held_secret_leaves_no_part_of_its_body`).
- A secret that lies across a cut that a tool made leaves no part of its body in the trace (`a_secret_across_a_cut_that_a_tool_made_leaves_no_part` in `harness/crates/bytemark-review/tests/tool_cuts.rs`). A cut keeps its place in the text or is dropped (`a_cut_that_a_tool_reports_keeps_its_place_or_is_dropped` in `harness/crates/review-kernel/tests/host.rs`).
- A field that the writer or the converter shortens keeps every `[REDACTED]` marker whole (`shorten_never_splits_a_marker_or_a_character` in the `telemetry-log` unit tests, `test_bound_never_splits_a_marker_or_a_character` in `tests/test_run_trace.py`).
- The scorer reads a trace that the writer just wrote, capped and uncapped, and takes a capped trace's token totals from `run_finished` (`the_python_scorer_reads_a_trace_this_writer_just_wrote`).
- A run with the `refuter` pass on redacts the refuter's events at `full`, keeps their text out at `summary`, and scores every request, the refuter's included (`a_refuter_run_is_redacted_at_full_has_no_refuter_text_at_summary_and_scores_every_request`).

## Revisit when

- OpenCode changes its `run --format json` events, or ByteMark pins an OpenCode version other than 2.4.5.
- A second engine needs a converter.
- The #70 replay set shows that the 4 KiB bound often cuts the evidence a scorer needs.
- ByteMark allows an observer from outside the binary, because that observer would read this schema too.
