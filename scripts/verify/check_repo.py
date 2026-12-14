#!/usr/bin/env python3
"""Repo contract checker (contract v1.1.0). Standard library only. Exit 0 = pass, 1 = fail.

Usage: python3 scripts/verify/check_repo.py [--root DIR]
Checks: structure manifest, agent files, markdown links, doc headers,
duplicated rule blocks, JSON/JSONC + schemas, skills/plugins registry,
workflow pinning, .gitignore core, scripts doc coverage & --help flags.
"""
import argparse
import fnmatch
import json
import os
import re
import subprocess
import sys
from pathlib import Path

ERRORS = []

# Intentionally malformed JSON fixtures used by Rust provider truncation tests.
MALFORMED_JSON_FIXTURES = frozenset({
    "harness/crates/plugins/anthropic-messages/tests/fixtures/truncated_body.json",
    "harness/crates/plugins/openai-chat/tests/fixtures/truncated_body.json",
    "harness/crates/plugins/openai-responses/tests/fixtures/truncated_body.json",
})


def err(check: str, msg: str) -> None:
    ERRORS.append(f"[{check}] {msg}")


SKIP_DIRS = {".git", "node_modules", ".venv", "vendor", "target", "dist", "build", "__pycache__"}

_FILES = {}


def walk(root: Path) -> list[Path]:
    """Files git would track (tracked + untracked, minus .gitignore). Falls back to os.walk."""
    root = Path(root)
    key = root.resolve()
    if key not in _FILES:
        files = None
        try:
            out = subprocess.run(
                ["git", "-C", str(root), "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
                capture_output=True,
                check=True,
            ).stdout
            top = Path(
                subprocess.run(
                    ["git", "-C", str(root), "rev-parse", "--show-toplevel"],
                    capture_output=True,
                    text=True,
                    check=True,
                ).stdout.strip()
            )
            if top.resolve() == key:
                files = [root / f for f in out.decode().split("\0") if f and (root / f).exists()]
        except (OSError, subprocess.CalledProcessError):  # quiet-ok: fallback to os.walk when git ls-files is unavailable
            pass
        if files is None:
            files = []
            for dp, dns, fns in os.walk(root):
                dns[:] = [d for d in dns if d not in SKIP_DIRS]
                files += [Path(dp) / f for f in fns]
        _FILES[key] = sorted(files)
    return list(_FILES[key])


def under(root: Path, sub: Path) -> list[Path]:
    sub = Path(sub).resolve()
    return [p for p in walk(root) if sub == p.resolve().parent or sub in p.resolve().parents]


def strip_jsonc(text: str) -> str:
    """Strip // and /* */ comments while preserving string literals."""
    pattern = re.compile(r'("(?:\\.|[^"\\])*")|//[^\n]*|/\*.*?\*/', re.S)
    return pattern.sub(lambda m: m.group(1) if m.group(1) else "", text)


def load_json(p: Path, check: str, allow_comments: bool = False):
    try:
        raw = p.read_text(encoding="utf-8")
        if allow_comments:
            raw = strip_jsonc(raw)
        return json.loads(raw)
    except FileNotFoundError:  # quiet-ok: recorded in ERRORS via err()
        err(check, f"missing {p.as_posix()}")
    except json.JSONDecodeError as e:  # quiet-ok: recorded in ERRORS via err()
        err(check, f"{p.as_posix()}: invalid JSON: {e}")
    return None


TYPES = {
    "object": dict,
    "array": list,
    "string": str,
    "boolean": bool,
    "integer": int,
    "number": (int, float),
}


def validate(inst, schema: dict, path: str = "$") -> list[str]:
    out = []
    t = schema.get("type")
    if t:
        py = TYPES[t]
        if not isinstance(inst, py) or (t in ("integer", "number") and isinstance(inst, bool)):
            return [f"{path}: expected {t}"]
    if "enum" in schema and inst not in schema["enum"]:
        out.append(f"{path}: {inst!r} not in {schema['enum']}")
    if "pattern" in schema and isinstance(inst, str) and not re.search(schema["pattern"], inst):
        out.append(f"{path}: {inst!r} does not match {schema['pattern']}")
    if isinstance(inst, dict):
        for k in schema.get("required", []):
            if k not in inst:
                out.append(f"{path}: missing key {k!r}")
        props = schema.get("properties", {})
        for k, v in inst.items():
            if k in props:
                out += validate(v, props[k], f"{path}.{k}")
            elif schema.get("additionalProperties") is False:
                out.append(f"{path}: unknown key {k!r}")
            elif isinstance(schema.get("additionalProperties"), dict):
                out += validate(v, schema["additionalProperties"], f"{path}.{k}")
    if isinstance(inst, list):
        if len(inst) < schema.get("minItems", 0):
            out.append(f"{path}: fewer than {schema['minItems']} items")
        if "items" in schema:
            for i, v in enumerate(inst):
                out += validate(v, schema["items"], f"{path}[{i}]")
    return out


def check_json(root: Path, profile: str) -> None:
    for p in walk(root):
        if p.suffix == ".json":
            rel = p.relative_to(root).as_posix()
            if rel in MALFORMED_JSON_FIXTURES:
                continue
            allow_comments = p.name == "tsconfig.json" or p.name.startswith("tsconfig.")
            load_json(p, "json", allow_comments=allow_comments)
    pairs = [("project_structure.json", "schemas/project_structure.schema.json")]
    if profile == "full" or (root / ".agents/registry.json").exists():
        pairs.append((".agents/registry.json", "schemas/registry.schema.json"))
    for doc, sch in pairs:
        d, s = load_json(root / doc, "schema"), load_json(root / sch, "schema")
        if d is not None and s is not None:
            for e in validate(d, s):
                err("schema", f"{doc} {e}")


def check_structure(root: Path):
    m = load_json(root / "project_structure.json", "structure")
    if not m:
        return None
    allowed = set(m.get("allowed_top_level", []))
    for entry in sorted({p.relative_to(root).parts[0] for p in walk(root)}):
        if entry not in allowed:
            err("structure", f"top-level '{entry}' not declared in project_structure.json")
    for req in m.get("required", []):
        if not (root / req).exists():
            err("structure", f"required path missing: {req}")
    for d in m.get("directories", {}):
        target = root / d
        if target.exists() and not target.is_dir():
            err("structure", f"declared directory is not a folder: {d}")
        elif not target.exists():
            err("structure", f"declared directory missing (add .gitkeep if empty): {d}")
    if m.get("visibility") == "public" and m.get("profile", "full") == "full" and not (root / "LICENSE").exists():
        err("structure", "public full-profile repo needs LICENSE")
    for p in walk(root):
        rel = p.relative_to(root).as_posix()
        for g in m.get("forbidden_globs", []):
            if fnmatch.fnmatch(rel, g):
                err("structure", f"forbidden file present: {rel} (matches {g})")
    return m


def check_agent_files(root: Path, profile: str) -> None:
    c, a = root / "CLAUDE.md", root / "AGENTS.md"
    if not a.exists():
        err("agents", "AGENTS.md missing")
        return
    if not c.exists():
        err("agents", "CLAUDE.md missing")
    elif c.read_text(encoding="utf-8").strip() != "@AGENTS.md":
        err("agents", "CLAUDE.md must contain exactly '@AGENTS.md'")
    lines = a.read_text(encoding="utf-8").splitlines()
    if len(lines) > 60:
        err("agents", f"AGENTS.md has {len(lines)} lines (max 60); move rules to docs/")
    if profile == "full" and not re.search(r"\]\((\./)?docs/README\.md\)", "\n".join(lines)):
        err("agents", "AGENTS.md must link docs/README.md")


LINK = re.compile(r"(?<!!)\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
FENCE = re.compile(r"^(```|~~~)")


def md_files(root: Path, sub: Path | None = None) -> list[Path]:
    return sorted(p for p in (under(root, sub) if sub else walk(root)) if p.suffix == ".md")


def strip_code(text: str, preserve_inline_markers: bool = False) -> list[str]:
    out, fence = [], False
    for ln in text.splitlines():
        if FENCE.match(ln.strip()):
            fence = not fence
            out.append("")
            continue
        if fence:
            out.append("")
        elif preserve_inline_markers:
            out.append(re.sub(r"`([^`]*)`", lambda m: f"CODE[{m.group(1)}]", ln))
        else:
            out.append(re.sub(r"`[^`]*`", "", ln))
    return out


def slug(h: str) -> str:
    h = re.sub(r"[^\w\- ]", "", h.strip().lower())
    return re.sub(r" ", "-", h)


def anchors(p: Path) -> set[str]:
    return {slug(m.group(2)) for m in re.finditer(r"^(#{1,6})\s+(.*)$", p.read_text(encoding="utf-8"), re.M)}


def check_links(root: Path) -> None:
    for p in md_files(root):
        for i, ln in enumerate(strip_code(p.read_text(encoding="utf-8")), 1):
            for tgt in LINK.findall(ln):
                if re.match(r"^[a-z]+:", tgt) or tgt.startswith("//"):
                    continue
                path, _, frag = tgt.partition("#")
                dest = p if not path else (p.parent / path).resolve()
                rel = p.relative_to(root).as_posix()
                if root.resolve() not in dest.parents and dest != root.resolve():
                    err("links", f"{rel}:{i}: link leaves repo: {tgt}")
                    continue
                if not dest.exists():
                    err("links", f"{rel}:{i}: broken link: {tgt}")
                    continue
                if frag and dest.suffix == ".md" and slug(frag) not in anchors(dest):
                    err("links", f"{rel}:{i}: missing anchor: {tgt}")


def check_doc_headers(root: Path) -> None:
    docs_dir = root / "docs"
    if not docs_dir.is_dir():
        return
    for p in md_files(root, docs_dir):
        t = p.read_text(encoding="utf-8")
        m = re.match(r"^---\n(.*?)\n---\n", t, re.S)
        rel = p.relative_to(root).as_posix()
        if not m:
            err("docs", f"{rel}: missing front-matter header")
            continue
        if not re.search(r"^description:\s*\S", m.group(1), re.M):
            err("docs", f"{rel}: front-matter needs description")


def blocks(p: Path) -> list[str]:
    """Paragraphs and list items, fenced code stripped, inline code preserved as tokens."""
    out, cur = [], []
    text = re.sub(r"\A---\n.*?\n---\n", "", p.read_text(encoding="utf-8"), flags=re.S)
    for ln in strip_code(text, preserve_inline_markers=True) + [""]:
        s = ln.strip()
        if s.startswith("---") or s.startswith("#") or s.startswith("|"):
            s = ""
        item = re.match(r"^([-*+]|\d+\.)\s+(.*)", s)
        if not s or item:
            if cur:
                out.append(" ".join(cur))
                cur = []
            if item:
                cur = [item.group(2)]
            continue
        cur.append(s)
    norm = []
    for b in out:
        b = LINK.sub(lambda m: m.group(0).split("](")[0][1:], b)
        b = re.sub(r"[^a-z0-9\[\] ]", "", b.lower())
        b = re.sub(r"\s+", " ", b).strip()
        if len(b) >= 60:
            norm.append(b)
    return norm


def check_duplicates(root: Path) -> None:
    seen: dict[str, list[str]] = {}
    for p in md_files(root):
        if p.parts[-2:-1] == ("adr",) or p.name == "CHANGELOG.md":
            continue
        rel = p.relative_to(root).as_posix()
        for b in set(blocks(p)):
            seen.setdefault(b, []).append(rel)
    for b, files in seen.items():
        if len(files) > 1:
            err("dupes", f"same rule block in {files}: '{b[:70]}...'")


def frontmatter(p: Path) -> dict[str, str]:
    m = re.match(r"^---\n(.*?)\n---\n", p.read_text(encoding="utf-8"), re.S)
    return dict(re.findall(r"^([\w-]+):\s*(.*)$", m.group(1), re.M)) if m else {}


def check_skills(root: Path, profile: str) -> None:
    reg_path = root / ".agents/registry.json"
    if profile != "full" and not reg_path.exists():
        return
    reg = load_json(reg_path, "skills")
    if reg is None:
        return
    entries = {s["name"]: s for s in reg.get("skills", []) if isinstance(s, dict) and "name" in s}
    on_disk = {p.parent.name for p in (root / ".claude/skills").glob("*/SKILL.md")}
    off_disk = {p.parent.name for p in (root / ".agents/skills-disabled").glob("*/SKILL.md")}
    for n in on_disk - entries.keys():
        err("skills", f".claude/skills/{n} has no registry entry")
    for n in off_disk - entries.keys():
        err("skills", f".agents/skills-disabled/{n} has no registry entry")
    for n, s in entries.items():
        where = on_disk if s.get("enabled") else off_disk
        loc = ".claude/skills" if s.get("enabled") else ".agents/skills-disabled"
        if n not in where:
            err("skills", f"skill '{n}' enabled={s.get('enabled')} but not in {loc}/")
        if not (root / s.get("doc", "")).is_file():
            err("skills", f"skill '{n}' doc missing: {s.get('doc')}")
        sk = root / loc / n / "SKILL.md"
        if sk.exists():
            fm = frontmatter(sk)
            if fm.get("name") != n:
                err("skills", f"{sk.relative_to(root)}: frontmatter name must be '{n}'")
            if not fm.get("description"):
                err("skills", f"{sk.relative_to(root)}: frontmatter needs description")
            dmi = fm.get("disable-model-invocation", "false")
            if (dmi == "true") != (s.get("invocation") == "user-only"):
                err("skills", f"{sk.relative_to(root)}: disable-model-invocation must match invocation={s.get('invocation')}")
    lock = root / "skills-lock.json"
    tp = [n for n, s in entries.items() if s.get("source") == "third-party"]
    if tp:
        data = load_json(lock, "skills")
        if isinstance(data, dict):
            skills_map = data.get("skills", data)
            for n in tp:
                entry = skills_map.get(n) if isinstance(skills_map, dict) else None
                if not isinstance(entry, dict) or not entry.get("commit") or not entry.get("computedHash"):
                    err("skills", f"third-party skill '{n}' must be pinned in skills-lock.json with commit and computedHash")
    copies = root / ".agents/skills"
    if copies.exists() and not copies.is_symlink() and any(copies.glob("*/SKILL.md")):
        err("skills", ".agents/skills holds skill copies; use a pointer or symlink to .claude/skills")
    settings = load_json(root / ".claude/settings.json", "plugins") if (root / ".claude/settings.json").exists() else {}
    enabled = (settings or {}).get("enabledPlugins", {})
    declared = set()
    for pl in reg.get("plugins", []):
        pid = pl.get("id")
        declared.add(pid)
        if pl.get("scope") == "user" and pid in enabled:
            err("plugins", f"user-scope plugin '{pid}' must not appear in .claude/settings.json")
        if pl.get("scope") == "project" and enabled.get(pid) is not pl.get("enabled"):
            err("plugins", f"plugin '{pid}': settings.json value must be {pl.get('enabled')}")
        if not (root / pl.get("doc", "")).is_file():
            err("plugins", f"plugin '{pid}' doc missing")
    for pid in enabled:
        if pid not in declared:
            err("plugins", f"settings.json plugin '{pid}' missing from registry")


SHA = re.compile(r"^[^@\s]+@[0-9a-f]{40}$")


def check_workflows(root: Path) -> None:
    wf = root / ".github/workflows"
    for p in sorted(wf.glob("*.y*ml")) if wf.is_dir() else []:
        t = p.read_text(encoding="utf-8")
        rel = p.relative_to(root).as_posix()
        if not re.search(r"^permissions:", t, re.M):
            err("workflows", f"{rel}: needs top-level 'permissions:'")
        non_comment = "\n".join(ln for ln in t.splitlines() if not ln.lstrip().startswith("#"))
        for m in re.finditer(r"^\s*-?\s*uses:\s*([^\s#]+)", non_comment, re.M):
            u = m.group(1).strip(chr(39) + chr(34))
            if u.startswith("./") or u.startswith("docker://"):
                continue
            if not SHA.match(u):
                err("workflows", f"{rel}: action not pinned to a full SHA: {u}")
        for m in re.finditer(r"(?<![\w/.-])((?:scripts|\.github)/[\w./-]+\.\w+)", non_comment):
            if not (root / m.group(1)).exists():
                err("workflows", f"{rel}: referenced path missing: {m.group(1)}")


def check_gitignore(root: Path) -> None:
    g = root / ".gitignore"
    if not g.exists():
        err("gitignore", ".gitignore missing")
        return
    lines = {ln.strip() for ln in g.read_text(encoding="utf-8").splitlines()}
    for need in (".env", ".env.*", "!.env.example", "*.local.json"):
        if need not in lines:
            err("gitignore", f".gitignore needs line '{need}'")


def is_executable_script(p: Path) -> bool:
    if "fixtures" in p.parts or p.name.startswith("."):
        return False
    if p.suffix in (".sh", ".py", ".ts", ".mjs", ".js", ".go"):
        return True
    return p.parent.name == ".githooks" and os.access(p, os.X_OK)


def check_scripts(root: Path, profile: str) -> None:
    doc = root / "docs/references/scripts.md"
    require_doc = profile == "full" or doc.exists()
    if require_doc and not doc.exists():
        err("scripts", "docs/references/scripts.md missing")
    text = doc.read_text(encoding="utf-8") if doc.exists() else ""

    candidates: list[Path] = []
    for folder in ("scripts", ".githooks"):
        d = root / folder
        if d.is_dir():
            candidates.extend(p for p in under(root, d) if is_executable_script(p))

    for p in sorted(candidates):
        rel = p.relative_to(root).as_posix()
        if require_doc and rel not in text:
            err("scripts", f"{rel} has no row in docs/references/scripts.md")
        if os.access(p, os.X_OK):
            try:
                res = subprocess.run([str(p), "--help"], cwd=str(root), capture_output=True, timeout=10)
                if res.returncode != 0:
                    err("scripts", f"{rel} --help exited with {res.returncode}")
            except (OSError, subprocess.SubprocessError) as e:  # quiet-ok: recorded in ERRORS via err()
                err("scripts", f"{rel} --help failed to run: {e}")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--root", default=".")
    root = Path(ap.parse_args().root).resolve()
    manifest = check_structure(root)
    profile = (manifest or {}).get("profile", "full")
    check_json(root, profile)
    check_agent_files(root, profile)
    check_links(root)
    check_doc_headers(root)
    check_duplicates(root)
    check_skills(root, profile)
    check_workflows(root)
    check_gitignore(root)
    check_scripts(root, profile)
    for e in ERRORS:
        print(e)
    print(f"check_repo ({profile}): {len(ERRORS)} error(s)")
    return 1 if ERRORS else 0


if __name__ == "__main__":
    sys.exit(main())
