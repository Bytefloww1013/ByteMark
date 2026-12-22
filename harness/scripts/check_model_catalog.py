#!/usr/bin/env python3
"""Check the built-in model catalogs and the Action's default models against models.dev.

`release_harness.py` runs this before it opens the version PR; a review never runs it and fetches nothing.
Exit status: 0 when nothing differs, 1 for a finding, 2 when the check could not run or could not compare
every row, 3 when models.dev could not be reached. Statuses 2 and 3 still print the findings that were made.
"""

from __future__ import annotations

import argparse
import ast
import http.client
import json
import re
import sys
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

URL = "https://models.dev/api.json"
MAX_BYTES = 16 * 1024 * 1024
TIMEOUT_SECONDS = 60
USER_AGENT = "model-catalog-check/1"
REPO_ROOT = Path(__file__).resolve().parent.parent.parent
CATALOGS = ("harness/crates/plugins/opencode/src/lib.rs", "harness/crates/plugins/opencode-go/src/lib.rs")
HARNESS_PY = "bytemark/harness.py"
WIRE_VARIANTS = {"OpenAiChat": "openai-chat", "OpenAiResponses": "openai-responses", "AnthropicMessages": "anthropic-messages"}
NPM_WIRE = {"@ai-sdk/openai-compatible": "openai-chat", "@ai-sdk/openai": "openai-responses", "@ai-sdk/anthropic": "anthropic-messages"}
SHAPE_WIRE = {"completions": "openai-chat", "responses": "openai-responses"}
GATEWAYS = ("opencode", "opencode-go")  # models.dev must list an API base URL for every row of these.
SAFE_RE = re.compile(r"[A-Za-z0-9@._:/#+-]{1,200}")
ORIGIN_RE = re.compile(r'^pub const ORIGIN: &str = "([^"\\]+)";$', re.M)
ROWS_RE = re.compile(r"fn rows\(&self\) -> Vec<CatalogRow> \{\s*vec!\[(.*?)\n\s*\]\s*\}", re.S)
CALL_RE = re.compile(r'\s*(?:paid|free|row)\(\s*"([^"\\]+)"\s*,\s*WireFormat::(\w+)\s*,?(?:\s*&\[(?:\s*"[^"\\]*"\s*,?)*\s*\]\s*,?)?\s*\),?')
Entry = tuple[str, str, str, str]  # (model, wire format or "" when the harness never runs it, origin, where it is set)


class CatalogError(Exception):
    """The check could not run: a file, the fetch or the models.dev data is not what it expects."""


class Unreachable(CatalogError):
    """models.dev gave no answer. The release script can go on after this one, and after no other error."""


def show(value: object) -> str:
    """Upstream text goes to a terminal: print it only when it passes a strict pattern."""
    return value if isinstance(value, str) and SAFE_RE.fullmatch(value) else "<not shown>"


def read_rows(path: Path) -> dict[str, tuple[str, str]]:
    """Read `{model: (wire format, origin)}` from a built-in catalog's lib.rs. Refuse what it cannot read."""
    text = path.read_text(encoding="utf-8")
    origins, bodies = ORIGIN_RE.findall(text), ROWS_RE.findall(text)
    if len(origins) != 1 or len(bodies) != 1:
        raise CatalogError(f"{path}: expected one ORIGIN and one `fn rows` that returns `vec![...]`")
    body, rows, pos = re.sub(r"//[^\n]*", "", bodies[0]), {}, 0
    while body[pos:].strip():
        match = CALL_RE.match(body, pos)
        if match is None or match.group(2) not in WIRE_VARIANTS or match.group(1) in rows:
            raise CatalogError(f"{path}: cannot read the row at {body[pos:].strip()[:60]!r}")
        rows[match.group(1)] = (WIRE_VARIANTS[match.group(2)], origins[0])
        pos = match.end()
    if not rows:
        raise CatalogError(f"{path}: no rows")
    return rows


def entries(root: Path) -> tuple[list[Entry], list[str]]:
    """Each built-in row, and each Action default with the row the Action uses for it; plus defaults with no row."""
    checked: list[Entry] = []
    builtin: dict[str, tuple[str, str]] = {}
    for rel in CATALOGS:
        for model, (wire, origin) in read_rows(root / rel).items():
            builtin[model] = (wire, origin)
            checked.append((model, wire, origin, rel))
    names: dict[str, ast.expr] = {}
    for node in ast.parse((root / HARNESS_PY).read_text(encoding="utf-8")).body:
        if isinstance(node, (ast.Assign, ast.AnnAssign)) and node.value is not None:
            targets = node.targets if isinstance(node, ast.Assign) else [node.target]
            names.update({t.id: node.value for t in targets if isinstance(t, ast.Name)})

    def value(node: ast.expr) -> Any:
        if isinstance(node, ast.Name):
            return value(names[node.id])
        return tuple(value(e) for e in node.elts) if isinstance(node, ast.Tuple) else ast.literal_eval(node)

    try:  # The same choice as write_action_inputs: its own row for anthropic/ and openai/, else the built-in one.
        specs, defaults = value(names["PROVIDER_SPECS"]), {}
        for name, _env, model in value(names["MODEL_INPUTS"]):
            if model:
                defaults.setdefault(model.split("#", 1)[0], []).append(name)
        free = value(names["OPENCODE_LAST_FALLBACK_MODEL_VALUE"]).split("#", 1)[0]
        checked.append((free, "", "", f"{HARNESS_PY}, last-fallback-model of the OpenCode engine"))
        findings = []
        for model, inputs in sorted(defaults.items()):
            where, spec = f"{HARNESS_PY}, {', '.join(inputs)}", specs.get(model.split("/", 1)[0], {})
            if "wire-format" in spec:
                checked.append((model, spec["wire-format"], spec["origin"], where))
            elif model in builtin:
                checked.append((model, *builtin[model], where))
            else:
                findings.append(f"- {show(model)} ({where}): not in a built-in catalog")
    except (KeyError, ValueError, TypeError, AttributeError) as exc:
        raise CatalogError(f"{HARNESS_PY}: cannot read the Action's model settings ({exc!r})") from exc
    return checked, findings


def compare(checked: list[Entry], data: dict[str, Any]) -> tuple[list[str], list[str]]:
    """Return the findings and the faults. A fault is upstream data that a row cannot be compared with."""
    if not data.keys() & {model.partition("/")[0] for model, *_ in checked}:
        raise CatalogError("models.dev JSON names none of the providers")
    findings: list[str] = []
    faults: list[str] = []
    for model, wire, origin, where in checked:
        provider, _, name = model.partition("/")
        note = lambda what: findings.append(f"- {show(model)} ({where}): {what}")  # noqa: E731
        fault = lambda place: faults.append(f"models.dev entry for {show(place)} is malformed")  # noqa: E731
        if provider not in data:
            note("provider missing upstream")
            continue
        upstream = data[provider]
        if not isinstance(upstream, dict) or not isinstance(upstream.get("models"), dict):
            fault(provider)
            continue
        if name not in upstream["models"]:
            note("missing upstream")
            continue
        found = upstream["models"][name]
        override = found.get("provider", {}) if isinstance(found, dict) else None
        if not isinstance(override, dict):
            fault(model)
            continue
        spec = {"npm": upstream.get("npm"), "api": upstream.get("api"), **override}
        if found.get("status") == "deprecated":
            note("deprecated upstream")
        values = (found.get("status"), spec.get("npm"), spec.get("api"), spec.get("shape"))
        if not all(value is None or isinstance(value, str) for value in values):
            fault(model)
            continue
        if not wire:  # Only the OpenCode program runs it, and that program picks the wire format and the address.
            continue
        upstream_wire = SHAPE_WIRE.get(spec.get("shape")) or NPM_WIRE.get(spec.get("npm"))
        if upstream_wire != wire:
            note(f"upstream wire format is {show(upstream_wire or spec.get('npm'))}, ours is {wire}")
        # The providers' request paths: a gateway origin takes /openai/v1 or /anthropic/v1, any other /v1.
        ours = origin + ("/v1" if provider not in GATEWAYS else "/anthropic/v1" if wire == "anthropic-messages" else "/openai/v1")
        if spec.get("api") != ours and (spec.get("api") is not None or provider in GATEWAYS):
            note(f"upstream API is {show(spec.get('api'))}, ours is {ours}")
    return findings, list(dict.fromkeys(faults))


def parse(raw: bytes) -> dict[str, Any]:
    def pairs(items: list[tuple[str, Any]]) -> dict[str, Any]:
        if len({key for key, _ in items}) != len(items):
            raise CatalogError("models.dev JSON has a duplicate key")
        return dict(items)

    try:
        data = json.loads(raw.decode("utf-8"), object_pairs_hook=pairs)
    except (ValueError, RecursionError) as exc:  # Not UTF-8, not JSON, a number that is too long, or nested too deep.
        raise CatalogError(f"models.dev data is not JSON ({exc})") from exc
    if not isinstance(data, dict):
        raise CatalogError("models.dev JSON is not an object")
    return data


class SameHostRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[no-untyped-def]
        if urllib.parse.urlsplit(newurl)[:2] != ("https", "models.dev"):
            raise CatalogError(f"models.dev redirected to {show(newurl)}")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def fetch() -> bytes:
    """Fetch models.dev once: HTTPS only, no redirect to another host, a size cap and a timeout."""
    request = urllib.request.Request(URL, headers={"User-Agent": USER_AGENT, "Accept": "application/json"})
    try:
        with urllib.request.build_opener(SameHostRedirect).open(request, timeout=TIMEOUT_SECONDS) as response:
            raw = response.read(MAX_BYTES + 1)
    except (OSError, http.client.HTTPException) as exc:
        raise Unreachable(f"cannot fetch {URL} ({exc})") from exc
    except ValueError as exc:  # From urllib, before SameHostRedirect sees the address.
        raise CatalogError(f"models.dev sent a redirect that cannot be read ({exc})") from exc
    if len(raw) > MAX_BYTES:
        raise CatalogError(f"models.dev data is over {MAX_BYTES} bytes")
    return raw


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--repo-root", type=Path, default=REPO_ROOT, help="repository root (default: this script's repo)")
    parser.add_argument("--file", type=Path, help=f"read a saved copy of {URL} instead of fetching it")
    args = parser.parse_args(argv)
    findings: list[str] = []
    try:
        checked, findings = entries(args.repo_root)
        differences, faults = compare(checked, parse(args.file.read_bytes() if args.file else fetch()))
        findings += differences
        status = 2 if faults else 1 if findings else 0
    except (CatalogError, OSError, UnicodeDecodeError, SyntaxError) as exc:
        faults, status = [str(exc)], 3 if isinstance(exc, Unreachable) else 2
    for fault in faults:
        print(re.sub(r"[^ -~]", "?", f"model catalog check could not run: {fault}"), file=sys.stderr)
    source = re.sub(r"[^ -~]", "?", str(args.file or URL))
    if findings:
        noun = "finding" if len(findings) == 1 else "findings"
        print(f"model catalog check: {len(findings)} {noun} against {source}", *findings, sep="\n")
    if status:
        return status
    rows = sum(1 for entry in checked if entry[3] in CATALOGS)
    print(f"model catalog check: {rows} rows and {len(checked) - rows} default models match {source}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
