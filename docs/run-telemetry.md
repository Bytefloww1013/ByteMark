---
description: Opt-in run telemetry observer plugin (telemetry-log) for recording per-run harness JSONL traces.
---

# Run telemetry (`telemetry-log`)

The harness has an opt-in built-in `Observer` plugin, `telemetry-log`, that writes one JSON Lines trace file per review run. Use it to compare how models explore a repository, choose tools, load skills, retry, and spend budget. It is **off by default**: a normal review does not load the observer, does not build the event text fields that only the `full` level carries, and writes no trace file.

## What older harness releases do differently

This page describes `harness-v0.3.0`, which Action `v3.1.0` runs. `harness-v0.2.3` differs in these ways:

- **Settings:** it rejects `settings.telemetry-log` in every config layer, and the job fails. The trace always has the `full` level.
- **Redaction:** the harness removes the credentials it holds, but `telemetry-log` does not look for other tokens, such as one in the reviewed code. Where a tool cuts its own text, the first part of a secret can stay readable, even when the harness holds that secret. Read a trace before you share it.
- **Size:** the trace file has no size cap, so it has no `trace_capped` line and no gaps in `seq`. `collect-logs` still uploads only the last 20 MiB of a larger trace.
- **Content:** `run_finished` has no `skills_applied`, and the trace does not show the findings that a refuter pass dropped.

## Opt in

Only the operator layer can opt in. Enable the observer in an operator `review.yaml` (the file passed with `--operator-config`, or `operator-config-file` under `engine: harness`):

```yaml
version: 1
plugins:
  observers:
    enable: [telemetry-log]
```

With the observer enabled by config, the harness writes the trace to `<out-dir>/telemetry.jsonl`.

For a single CLI run, pass an explicit path:

```bash
bytemark-review --out-dir out --provider opencode --telemetry-log /tmp/bytemark-trace.jsonl ...
```

`--telemetry-log <file>` selects the path and opts in for that run. Repo config (`.bytemark/review.yaml`) cannot enable an opt-in plugin: a repo `plugins.observers.enable: [telemetry-log]` is a config error, so untrusted repo config can never activate the observer or its full-level event text. Repo config may still `disable` `telemetry-log`, and a `disable` of `telemetry-log` in any config layer wins over an operator enable or the CLI flag.

The trace file:

- Is created with `create_new`, so an existing file, directory, or symlink at the path is refused and never replaced or followed. On Unix the new file has mode `0600`.
- Must resolve outside the reviewed repository checkout. A path that resolves inside the checkout, including through a symlink, is refused.
- Is never one of the review output files (`result.json`, `review-body.md`).
- On a path or file-creation failure, the harness logs a warning and runs the review without the observer. A write failure during the run is reported by the kernel as one warning; the review still finishes and keeps its status and outputs.

## Pick the trace level and the file cap

To choose what the trace holds and how large it may grow, add a `settings.telemetry-log` block to the operator `review.yaml`:

```yaml
version: 1
plugins:
  observers:
    enable: [telemetry-log]
settings:
  telemetry-log:
    level: summary
    max-file-bytes: 1048576
```

| Key | Values | Default |
| --- | --- | --- |
| `level` | `summary` or `full` | `full` |
| `max-file-bytes` | 65536 (64 KiB) or more | 20971520 (20 MiB) |

- At `summary`, the trace leaves out tool `arguments`, tool `result`, finding `summary` and `evidence`, the `finding_dropped` title, and `run_finished.skills_applied`. The observer subscribes at `summary`, so the kernel builds none of that text for it.
- At `full`, the trace holds that text, after redaction and the 4 KiB text bound.
- Repo config may lower `level` to `summary` and lower `max-file-bytes`. A repo value that raises either one is a config error. A cap below 64 KiB is a config error in any layer.
- The merged-config summary on stderr lists these settings only when a config layer sets them.

At the cap, the observer drops text first, then whole events, and ends the file with a `trace_capped` line that counts the drops. A trace that stays under the cap has no `trace_capped` line. A capped trace can have gaps in `seq` and `full` events without their text. [ADR-0004](adr/0004-run-event-schema.md) gives the reserve that keeps `run_finished` and that line within the cap.

## Trace schema

Each line is one `RunEvent` from the run-event schema in [ADR-0004](adr/0004-run-event-schema.md), serialized as a JSON object. Every line carries `schema_version` (`1`), `run_id`, `seq` (from 1, with gaps only where the file cap dropped events), `time` (RFC 3339 UTC with milliseconds), and `event`, plus the event's fields. `text_cut` appears when the kernel's text bound cut a text field, mapped to the bytes cut from each field.

| Event | Content |
| --- | --- |
| `run_started` | Optional `base_sha`, `head_sha`, `config_source`, and active operator `grants` by name |
| `plugin_loaded` | Each loaded plugin's `point`, `plugin`, `api`, `effects`, `form`, `source`, and optional `sha` |
| `skill_loaded` | Profile, skill name, source, optional `sha`, and byte size |
| `request_sent` | Request number, provider, optional model and wire format, turn |
| `response_received` | Request number, optional model/attempt/moved-to, token counts (`input_tokens`, `output_tokens`, `cached_input_tokens`, `cache_creation_input_tokens`, `reasoning_tokens`), cost, duration, and any error class/message. Token counts the provider does not report are absent. |
| `tool_called` | Call id, tool name, and bounded `arguments` |
| `tool_result` | Call id, status, guard `refused_by`, duration, whole-result `bytes`, cut bytes (`bytes_cut`), and bounded `result` |
| `finding_produced` | Finding id, file, line range, severity, confidence, title, and bounded summary and evidence. The kernel emits this for each finding that survives every filter. |
| `finding_dropped` | `filter`, finding id, file, line, severity, and bounded title. The kernel emits this for each finding a filter removes from the accepted pass, and for each finding the opt-in refuter pass refutes. `filter` holds the filter id, or the reviewer name `refuter` for a refuter drop. |
| `run_finished` | Status, optional error, token totals (`input_tokens`, `output_tokens`, `cached_input_tokens`, `cache_creation_input_tokens`, `reasoning_tokens`), cost total, findings kept, findings dropped by each filter and by the refuter pass (key `refuter`), and text-cut totals. Totals the run did not report are absent. At `full`, `skills_applied` lists each loaded skill with `skill`, `applied`, and `evidence`: the `seq` of up to 8 events whose tool arguments or finding text name the skill as a whole word. |
| `trace_capped` | Written only when the cap dropped something, after `run_finished`: `max_file_bytes`, `events_text_dropped` (events written without their `full` text), and `events_dropped` (events left out) |

Only the observer adds `run_finished.skills_applied` and the `trace_capped` line, when it writes the file. The event bus never carries them.

The cache counts `cached_input_tokens` and `cache_creation_input_tokens` are already included in `input_tokens`. Where a provider reports reasoning tokens as part of its output count, `reasoning_tokens` are already included in `output_tokens`. Do not add these counts together.

The kernel event bus removes every secret value it holds and bounds each text field to 4 KiB at a UTF-8 boundary **before** handing the event to the observer, so held credentials never enter the trace file. The observer then redacts again, for secrets the kernel never held: GitHub, AWS, Google, Slack and `sk-` API key shapes, the token after `Bearer `, and PEM and PGP private key blocks. Each match becomes `[REDACTED]`. In a field that a bound cut, a token that runs into the cut is redacted at any length, so no part of it is written. When a marker makes a field longer than 4 KiB, the observer shortens the field and keeps every marker whole. [ADR-0004](adr/0004-run-event-schema.md#the-writer-redacts-again) gives the exact shapes and rules.

When any finding filter or the refuter pass removes findings, the kernel writes one summary line to stderr (`harness.err` under the Action), for example `bytemark-review: findings dropped: in-diff=2, refuter=1`. The `usage-log` observer writes the same token counts on its per-request lines and omits counts the provider does not report. `attempt-summary.md` shows `cached_input_tokens`, `cache_creation_input_tokens`, and `reasoning_tokens` when the provider reports them.

## Size and privacy trade-offs

- **Size:** the trace grows one line per event, and never passes `max-file-bytes`. The kernel bounds each text field to 4 KiB. With the default cap of 20 MiB, the copy that `collect-logs` uploads holds the whole trace. Each line reports cuts in `text_cut`, `run_finished` carries the run totals, and `trace_capped` counts what the cap dropped.
- **Content:** at `full`, the trace includes tool arguments, bounded results, and finding summaries and evidence, so it can hold source code, model output, and untrusted pull request text even after redaction. At `summary` it holds names, ids, counts and finding titles. Treat either level as sensitive diagnostic data: opt in only when needed, keep it private, and do not publish raw traces.
- **Secrets outside the store:** the kernel removes the credentials the harness holds (provider keys, catalog credentials, and GitHub and runner tokens), and the observer removes the token shapes listed above. A secret with no known shape, such as a password, can still appear in tool text or model output at `full`.

## Analyze behavior across runs

Run the same pull requests with the observer on, or with different models or profiles, and compare the traces by `seq`, `time`, and `event`:

- Filter `tool_called` and `tool_result` to compare which tools a model chose, arguments, statuses, durations, and byte counts.
- Compare `request_sent` / `response_received` pairs to see retries, model moves, token use, and cost; read totals from `run_finished`.
- Check `text_cut` and the `run_finished` cut totals to see whether the 4 KiB bound cut useful evidence.
- Compare `skill_loaded` and `finding_produced` across runs. At `full`, read `run_finished.skills_applied` to see which loaded skills the model named in a tool call or a finding. A skill it followed without naming it shows `applied: false`.

## Compare a harness run with an OpenCode run

`bytemark/run_trace.py` converts the output of `opencode run --format json` to a trace in the same schema, and scores any trace. It needs only Python 3:

```bash
python3 -m bytemark.run_trace convert-opencode --level summary --model <model> attempt-1.raw > opencode-trace.jsonl
python3 -m bytemark.run_trace score out/telemetry.jsonl opencode-trace.jsonl
```

- `convert-opencode` reads the stream from a file, or from standard input, and writes the trace to standard output. `--level` defaults to `summary`. `--model` writes the model name on each request and response, because OpenCode's stream does not carry it.
- The converter applies the same redaction and 4 KiB text bound as the observer. Fields that OpenCode does not report, such as `base_sha`, `bytes_cut` and `findings_kept`, stay absent.
- `score` writes one JSON object per trace with the same keys: `requests`, the five token counts, `cost`, `tool_calls`, `tools`, `tool_results`, `tool_result_bytes`, `status`, `trace_capped`, and `truncated`. It sums tokens over `response_received` events, and a count stays `null` when no response reported it. On a trace with a `trace_capped` line, which may have lost responses, it takes the token counts and `cost` from `run_finished` instead. The requests of the opt-in `refuter` pass count like any other, and the `run_finished` totals include them.
- Either command exits 1 with a message for input that is not an OpenCode stream or a trace, or for a trace line whose `schema_version` is not `1`.

[ADR-0004](adr/0004-run-event-schema.md#a-converter-maps-opencode-runs-onto-the-schema) maps each OpenCode event and token count.

Under `engine: harness`, set `operator-config-file` to an operator `review.yaml` that enables `telemetry-log` (repo config cannot opt in). The trace is written to the harness output directory's `out/telemetry.jsonl` inside the run output directory.

With `upload-logs: "true"`, `collect-logs` includes `out/review-body.md` and, when it exists, `out/telemetry.jsonl` in the redacted log artifact. It reads each as a bounded regular file and refuses symlinks and hard links. The collected copy of each log file is capped at 20 MiB. A trace larger than 20 MiB, which needs a `max-file-bytes` above 20 MiB, keeps its last whole JSON lines after a JSON truncation marker line (`{"bytemark_log_truncated": true}`), so `finding_dropped` and `run_finished` survive at the end of the trace. The other log files keep their first 20 MiB and end with `[bytemark: log truncated]`. Each collected file is redacted: the secret values in the environment first, then the token shapes listed above, each replaced with `***`. Two rules differ in a log. After a private key label, a log hides each run of base64 text close by and keeps the labels and the text around it, because tools print a key in too many layouts to find where it ends. And a GitHub token is hidden after any character. ADR-0004 gives the details and the known limits. The trace is sensitive diagnostic data: keep it private, and enable `telemetry-log` only for runs whose trace you need. With `telemetry-log` off, the harness creates no `out/telemetry.jsonl`.
