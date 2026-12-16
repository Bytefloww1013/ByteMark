"""Shared stub harness binary and loopback release server helpers for the test suite."""

from __future__ import annotations

import http.server
import stat
import sys
import threading
from pathlib import Path
from typing import Any

FIXTURE_DIR = Path(__file__).resolve().parent / "fixtures" / "harness"

SUPPORTED_HELP = "\n".join(
    [
        "Usage: bytemark-review --out-dir <dir>",
        "",
        "Options:",
        "  --out-dir <dir>  Where to write the result and the review body.",
        "  --skills-root <dir>  Trusted read-only skills root directory.",
        "  --scan-metadata <file>  JSON scan metadata: the scan phase and each scan's outcome.",
    ]
)


def write_exec(path: Path, body: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def make_recording_release_server(
    assets: dict[str, bytes],
) -> tuple[http.server.ThreadingHTTPServer, list[str]]:
    requested: list[str] = []
    lock = threading.Lock()

    class _Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            with lock:
                requested.append(self.path)
            payload = assets.get(self.path)
            if payload is None:
                self.send_response(404)
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, requested


def stub_harness_bytes(
    help_text: str,
    *,
    help_exit_code: int = 0,
    launch_log: Path | None = None,
) -> bytes:
    launch = ""
    if launch_log is not None:
        launch = (
            f"with open({str(launch_log)!r}, 'a', encoding='utf-8') as fh:\n"
            "    fh.write(json.dumps(sys.argv) + '\\n')\n"
        )
    return (
        f"#!{sys.executable}\n"
        "import json, pathlib, sys\n"
        "args = sys.argv[1:]\n"
        "if '--help' in args or '-h' in args:\n"
        f"    if {help_exit_code} != 0:\n"
        "        sys.stderr.write('probe failed\\n')\n"
        f"        raise SystemExit({help_exit_code})\n"
        f"    print({help_text!r})\n"
        "    raise SystemExit(0)\n"
        + launch
        + "out_dir = pathlib.Path(args[args.index('--out-dir') + 1])\n"
        "out_dir.mkdir(parents=True, exist_ok=True)\n"
        "summary = pathlib.Path(args[args.index('--attempt-summary') + 1])\n"
        "summary.write_text('| Attempt | Model |\\n| --- | --- |\\n| 1 | stub |\\n', encoding='utf-8')\n"
        "result = {\n"
        "    'schema_version': 1,\n"
        "    'shell': {'state': 'on'},\n"
        "    'merge_risk': 2,\n"
        "    'max_severity': 'low',\n"
        "    'verdict': 'MERGE_WITH_NOTES',\n"
        "    'blast_radius': {'reach': 'local', 'safety_fact': 'Verified.', 'proof_step': 4, 'proven': True},\n"
        "    'risk_breakdown': {'blast_radius': 1, 'finding_severity': 1, 'reversibility': 1, 'verification': 1, 'scope_alignment': 1},\n"
        "    'findings': [{'id': 'F1', 'severity': 'low', 'confidence': 'high', 'file': 'src/app.ts', 'line': 1, 'title': 'Note', 'summary': 'Check return value.'}],\n"
        "    'resolved_findings': [],\n"
        "    'cleared': ['App'],\n"
        "    'not_checked': [],\n"
        "}\n"
        "(out_dir / 'result.json').write_text(json.dumps(result), encoding='utf-8')\n"
        "(out_dir / 'review-body.md').write_text('## Summary\\nHarness review.\\n', encoding='utf-8')\n"
    ).encode("utf-8")


def make_stub_harness_binary(
    launch_log: Path,
    *,
    exit_code: int = 0,
    stdout_lines: list[str] | None = None,
    stderr_lines: list[str] | None = None,
    shell_state: dict[str, str] | None = None,
    harmless_cargo_comment: bool = False,
    supports_scan_flags: bool = True,
    reject_unknown_args: bool = False,
    help_exit_code: int = 0,
) -> bytes:
    """Return a stub harness script as bytes.

    The script appends each launch's argv to `launch_log`, writes the attempt summary when asked,
    and writes the fixture `result.json` and `review-body.md` to `--out-dir`.
    """
    shell_obj = shell_state or {"state": "on"}
    extra_stdout = "".join(f"sys.stdout.write({line!r} + '\\n')\n" for line in (stdout_lines or []))
    extra_stderr = "".join(f"sys.stderr.write({line!r} + '\\n')\n" for line in (stderr_lines or []))
    comment = "# Harmless mention of cargo in comment only.\n" if harmless_cargo_comment else ""
    usage_lines = [
        "Usage: bytemark-review --out-dir <dir> --route <file> --bundle-dir <path>",
        "",
        "Options:",
        "  --out-dir <dir>       Where to write the result and the review body.",
        "  --route <file>        The JSON route file.",
        "  --bundle-dir <path>   Action bundle root.",
    ]
    if supports_scan_flags:
        usage_lines += [
            "  --skills-root <dir>",
            "                        Trusted read-only skills root directory outside the reviewed checkout.",
            "  --scan-metadata <file>",
            "                        JSON scan metadata staged by the ByteMark Action: the scan phase",
            "                        and each scan's outcome and record counts.",
        ]
    usage = "\n".join(usage_lines)
    reject_snippet = (
        "known = {'--route','--bundle-dir','--tier','--operator-config','--action-inputs',"
        "'--out-dir','--attempt-summary','--repo','--base','--head','--pr-author','--pr-from',"
        "'--pr','--github-repo'}\n"
        "for arg in args:\n"
        "    if arg.startswith('-') and arg not in known:\n"
        "        sys.stderr.write(f'unknown argument: {arg}\\n')\n"
        "        raise SystemExit(2)\n"
        if reject_unknown_args
        else ""
    )
    body = (
        f"#!{sys.executable}\n"
        f"{comment}"
        "import json, pathlib, sys\n"
        "args = sys.argv[1:]\n"
        f"USAGE = {usage!r}\n"
        "if '--help' in args or '-h' in args:\n"
        f"    if {help_exit_code} != 0:\n"
        "        sys.stderr.write('probe failed\\n')\n"
        f"        raise SystemExit({help_exit_code})\n"
        "    sys.stdout.write(USAGE + '\\n')\n"
        "    raise SystemExit(0)\n"
        f"{reject_snippet}"
        f"with open({str(launch_log)!r}, 'a', encoding='utf-8') as fh:\n"
        "    fh.write(json.dumps(sys.argv) + '\\n')\n"
        f"{extra_stdout}"
        f"{extra_stderr}"
        "args = sys.argv[1:]\n"
        "if '--attempt-summary' in args:\n"
        "    summary_path = pathlib.Path(args[args.index('--attempt-summary') + 1])\n"
        "    summary_path.write_text(\n"
        "        '### Model attempts\\n\\n'\n"
        "        '| Attempt | Model | Turn | Outcome | HTTP status | Detail / Moved to | Tokens / Duration |\\n'\n"
        "        '| --- | --- | --- | --- | --- | --- | --- |\\n'\n"
        "        '| 1 | `stub/model` | 1 | ok | - | - | 100 in / 25 out, 34ms |\\n',\n"
        "        encoding='utf-8',\n"
        "    )\n"
        f"if {exit_code} != 0:\n"
        f"    raise SystemExit({exit_code})\n"
        "out_dir = pathlib.Path(args[args.index('--out-dir') + 1])\n"
        "out_dir.mkdir(parents=True, exist_ok=True)\n"
        f"result = json.loads({(FIXTURE_DIR / 'result.json').read_text(encoding='utf-8')!r})\n"
        f"result['shell'] = {shell_obj!r}\n"
        "(out_dir / 'result.json').write_text(json.dumps(result), encoding='utf-8')\n"
        f"(out_dir / 'review-body.md').write_text({(FIXTURE_DIR / 'review-body.md').read_text(encoding='utf-8')!r}, encoding='utf-8')\n"
    )
    return body.encode("utf-8")


def write_stub_harness(path: Path, help_text: str, **kwargs: Any) -> Path:
    path.write_bytes(stub_harness_bytes(help_text, **kwargs))
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path
