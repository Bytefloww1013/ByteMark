---
description: Opt-in run telemetry observer plugin (telemetry-log) for recording per-run harness JSONL traces.
---

# Run telemetry (`telemetry-log`)

The harness has an opt-in built-in `Observer` plugin, `telemetry-log`, that writes one JSON Lines trace file per review run. Use it to compare how models explore a repository, choose tools, load skills, retry, and spend budget. It is **off by default**: a normal review does not load the observer, does not build the event text fields that only the `full` level carries, and writes no trace file.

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

## Trace schema

Each line is one `RunEvent` from the harness event schema, serialized as a JSON object. Every line carries `schema_version` (`1`), `run_id`, `seq` (from 1 with no gaps), `time` (RFC 3339 UTC with milliseconds), and `event`, plus the event's fields. `text_cut` appears when the kernel's text bound cut a text field, mapped to the bytes cut from each field.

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
| `run_finished` | Status, optional error, token totals (`input_tokens`, `output_tokens`, `cached_input_tokens`, `cache_creation_input_tokens`, `reasoning_tokens`), cost total, findings kept, findings dropped by each filter and by the refuter pass (key `refuter`), and text-cut totals. Totals the run did not report are absent. |

The cache counts `cached_input_tokens` and `cache_creation_input_tokens` are already included in `input_tokens`. Where a provider reports reasoning tokens as part of its output count, `reasoning_tokens` are already included in `output_tokens`. Do not add these counts together.

The kernel event bus removes every secret value it holds and bounds each text field to 4 KiB at a UTF-8 boundary **before** handing the event to the observer. The observer serializes the event unchanged, so held credentials never enter the trace file; each match becomes `[REDACTED]`. The trace has the same redaction and text bounds as the event bus and any `full` observer.

When any finding filter or the refuter pass removes findings, the kernel writes one summary line to stderr (`harness.err` under the Action), for example `bytemark-review: findings dropped: in-diff=2, refuter=1`. The `usage-log` observer writes the same token counts on its per-request lines and omits counts the provider does not report. `attempt-summary.md` shows `cached_input_tokens`, `cache_creation_input_tokens`, and `reasoning_tokens` when the provider reports them.

## Size and privacy trade-offs

- **Size:** the trace grows one line per event. The run's time budget and the turn limit bound the number of requests and tool calls, and each text field is capped at 4 KiB by the kernel; `telemetry-log` adds no separate file-size cap. The log artifact copy that `collect-logs` uploads is capped at 20 MiB and keeps the tail of `telemetry.jsonl`. Each line reports cuts in `text_cut`, and `run_finished` carries the run totals.
- **Content:** the trace includes tool arguments and bounded results and finding summaries and evidence, so it can hold source code, model output, and untrusted pull request text even after held credentials are removed. Treat it as sensitive diagnostic data: opt in only when needed, keep it private, and do not publish raw traces.
- **Secrets outside the store:** redaction covers the credentials the harness holds (provider keys, catalog credentials, and GitHub/runner tokens). A secret that the harness does not hold in its store can still appear in tool text or model output.

## Analyze behavior across runs

Run the same pull requests with the observer on, or with different models or profiles, and compare the traces by `seq`, `time`, and `event`:

- Filter `tool_called` and `tool_result` to compare which tools a model chose, arguments, statuses, durations, and byte counts.
- Compare `request_sent` / `response_received` pairs to see retries, model moves, token use, and cost; read totals from `run_finished`.
- Check `text_cut` and the `run_finished` cut totals to see whether the 4 KiB bound cut useful evidence.
- Compare `skill_loaded` and `finding_produced` across runs.

Under `engine: harness`, set `operator-config-file` to an operator `review.yaml` that enables `telemetry-log` (repo config cannot opt in). The trace is written to the harness output directory's `out/telemetry.jsonl` inside the run output directory.

With `upload-logs: "true"`, `collect-logs` includes `out/review-body.md` and, when it exists, `out/telemetry.jsonl` in the redacted log artifact. It reads each as a bounded regular file and refuses symlinks and hard links. The collected copy of each log file is capped at 20 MiB. `out/telemetry.jsonl` keeps its last whole JSON lines after a JSON truncation marker line (`{"bytemark_log_truncated": true}`), so `finding_dropped` and `run_finished` survive at the end of the trace. The other log files keep their first 20 MiB and end with `[bytemark: log truncated]`. The trace is sensitive diagnostic data: keep it private, and enable `telemetry-log` only for runs whose trace you need. With `telemetry-log` off, the harness creates no `out/telemetry.jsonl`.
