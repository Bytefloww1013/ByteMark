"""Shared stub harness binary and loopback release server helpers for the test suite."""

from __future__ import annotations

import http.server
import stat
import sys
import threading
from pathlib import Path
from typing import Any

FIXTURE_DIR = Path(__file__).resolve().parent / "fixtures" / "harness"

PINNED_HARNESS_TESTS_ENV = "BYTEMARK_PINNED_HARNESS_TESTS"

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


def write_exec_bytes(path: Path, data: bytes) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def write_exec(path: Path, body: str) -> Path:
    return write_exec_bytes(path, body.encode("utf-8"))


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
    *,
    help_text: str | None = None,
    help_exit_code: int = 0,
    launch_log: Path | None = None,
    exit_code: int = 0,
    records_attempt: bool = True,
    stdout_lines: list[str] | None = None,
    stderr_lines: list[str] | None = None,
    harmless_cargo_comment: bool = False,
    supports_scan_flags: bool = True,
    reject_unknown_args: bool = False,
) -> bytes:
    """Return a stub harness script as bytes.

    The script answers `--help`, appends each launch's argv to `launch_log` when given, writes the
    attempt summary to `--attempt-summary`, which every run must pass, and writes the fixture
    `result.json` and `review-body.md` to `--out-dir`. With `records_attempt=False` it writes no
    attempt summary, as the harness does when it records no model attempt.

    `help_text` replaces the generated usage, so `supports_scan_flags` then has no effect. The
    summary row names no accepted model, so `harness.parse_accepted_model` finds none and
    `model-used` stays `harness`.
    """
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
    help_output = help_text if help_text is not None else "\n".join(usage_lines)
    launch = (
        f"with open({str(launch_log)!r}, 'a', encoding='utf-8') as fh:\n"
        "    fh.write(json.dumps(sys.argv) + '\\n')\n"
        if launch_log is not None
        else ""
    )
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
        "if '--help' in args or '-h' in args:\n"
        f"    if {help_exit_code} != 0:\n"
        "        sys.stderr.write('probe failed\\n')\n"
        f"        raise SystemExit({help_exit_code})\n"
        f"    sys.stdout.write({help_output!r} + '\\n')\n"
        "    raise SystemExit(0)\n"
        f"{reject_snippet}"
        f"{launch}"
        f"{extra_stdout}"
        f"{extra_stderr}"
        "summary = pathlib.Path(args[args.index('--attempt-summary') + 1])\n"
        f"if {records_attempt}:\n"
        "    summary.write_text('| Attempt | Model |\\n| --- | --- |\\n| 1 | stub |\\n', encoding='utf-8')\n"
        f"if {exit_code} != 0:\n"
        f"    raise SystemExit({exit_code})\n"
        "out_dir = pathlib.Path(args[args.index('--out-dir') + 1])\n"
        "out_dir.mkdir(parents=True, exist_ok=True)\n"
        f"result = json.loads({(FIXTURE_DIR / 'result.json').read_text(encoding='utf-8')!r})\n"
        "(out_dir / 'result.json').write_text(json.dumps(result), encoding='utf-8')\n"
        f"(out_dir / 'review-body.md').write_text({(FIXTURE_DIR / 'review-body.md').read_text(encoding='utf-8')!r}, encoding='utf-8')\n"
    )
    return body.encode("utf-8")


def write_stub_harness(path: Path, help_text: str, **kwargs: Any) -> Path:
    return write_exec_bytes(path, stub_harness_bytes(help_text=help_text, **kwargs))
