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
| `response_received` | Request number, optional model/attempt/moved-to, token counts, cost, duration, and any error class/message |
| `tool_called` | Call id, tool name, and bounded `arguments` |
| `tool_result` | Call id, status, guard `refused_by`, duration, whole-result bytes, cut bytes, and bounded `result` |
| `finding_produced` | Finding id, file, line range, severity, confidence, title, and bounded summary and evidence |
| `run_finished` | Status, optional error, token and cost totals, findings kept/dropped, and text-cut totals |

The kernel event bus removes every secret value it holds and bounds each text field to 4 KiB at a UTF-8 boundary **before** handing the event to the observer. The observer serializes the event unchanged, so held credentials never enter the trace file; each match becomes `[REDACTED]`. The trace has the same redaction and text bounds as the event bus and any `full` observer.

## Size and privacy trade-offs

- **Size:** the trace grows one line per event. The run's time budget and the turn limit bound the number of requests and tool calls, and each text field is capped at 4 KiB by the kernel; `telemetry-log` adds no separate file-size cap. Each line reports cuts in `text_cut`, and `run_finished` carries the run totals.
- **Content:** the trace includes tool arguments and bounded results and finding summaries and evidence, so it can hold source code, model output, and untrusted pull request text even after held credentials are removed. Treat it as sensitive diagnostic data: opt in only when needed, keep it private, and do not publish raw traces.
- **Secrets outside the store:** redaction covers the credentials the harness holds (provider keys, catalog credentials, and GitHub/runner tokens). A secret that the harness does not hold in its store can still appear in tool text or model output.

## Analyze behavior across runs

Run the same pull requests with the observer on, or with different models or profiles, and compare the traces by `seq`, `time`, and `event`:

- Filter `tool_called` and `tool_result` to compare which tools a model chose, arguments, statuses, durations, and byte counts.
- Compare `request_sent` / `response_received` pairs to see retries, model moves, token use, and cost; read totals from `run_finished`.
- Check `text_cut` and the `run_finished` cut totals to see whether the 4 KiB bound cut useful evidence.
- Compare `skill_loaded` and `finding_produced` across runs.

Under `engine: harness`, set `operator-config-file` to an operator `review.yaml` that enables `telemetry-log` (repo config cannot opt in). The trace is written to the harness output directory's `out/telemetry.jsonl` inside the run output directory. Keep the file private or upload it only through a trusted workflow step.
