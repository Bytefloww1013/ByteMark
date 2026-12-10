"""FF-3 static lint guard for ByteMark Python runtime and scan scripts.

Enforces over bytemark/, scripts/, skills/*/scans/*.py, and skills/*/scripts/*.py:
- No shell=True (or any non-False shell= keyword argument) in subprocess calls.
- No os.system or os.popen calls or imports.
- No bare `except:` clauses.
- Every `except` handler that swallows an error without re-raising or logging a warning/error
  must carry `# quiet-ok: <reason>`.
"""

from __future__ import annotations

import ast
import re
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
QUIET_OK_RE = re.compile(r"#\s*quiet-ok:\s*\S+")
LOGGING_NAMES = frozenset({"warn", "error", "warning", "exception", "critical"})


def iter_runtime_python_files(repo_root: Path = REPO_ROOT) -> list[Path]:
    files: set[Path] = set()
    for folder in (repo_root / "bytemark", repo_root / "scripts"):
        if folder.is_dir():
            files.update(folder.rglob("*.py"))
    skills_dir = repo_root / "skills"
    if skills_dir.is_dir():
        files.update(skills_dir.glob("*/scans/*.py"))
        files.update(skills_dir.glob("*/scripts/*.py"))
    return sorted(files)


def _handler_reraises(handler: ast.ExceptHandler) -> bool:
    for node in ast.walk(handler):
        if isinstance(node, ast.Raise):
            return True
    return False


def _handler_logs_error_or_warning(handler: ast.ExceptHandler) -> bool:
    for node in ast.walk(handler):
        if not isinstance(node, ast.Call):
            continue
        func = node.func
        if isinstance(func, ast.Name) and func.id in LOGGING_NAMES:
            return True
        if isinstance(func, ast.Attribute):
            if func.attr in LOGGING_NAMES:
                return True
            if func.attr == "write":
                target = func.value
                # sys.stderr.write(...) or err_fh.write(...)
                if isinstance(target, ast.Attribute) and target.attr == "stderr":
                    return True
                if isinstance(target, ast.Name) and "err" in target.id.lower():
                    return True
    return False


def _handler_has_quiet_ok(handler: ast.ExceptHandler, lines: list[str]) -> bool:
    start = max(1, handler.lineno)
    end = max(start, handler.end_lineno or start)
    for lineno in range(start, min(end, len(lines)) + 1):
        if QUIET_OK_RE.search(lines[lineno - 1]):
            return True
    return False


def lint_source(source: str, filename: str = "<string>") -> list[str]:
    """Return a list of FF-3 violation strings for a single Python source string."""
    tree = ast.parse(source, filename=filename)
    lines = source.splitlines()
    violations: list[str] = []

    for node in ast.walk(tree):
        # 1. Ban shell=True (or any non-False shell= keyword argument)
        if isinstance(node, ast.Call):
            for kw in node.keywords:
                if kw.arg == "shell":
                    if not (isinstance(kw.value, ast.Constant) and kw.value.value is False):
                        violations.append(f"{filename}:{node.lineno}: forbidden shell= argument (never use shell=True)")

            # 2. Ban os.system and os.popen
            func = node.func
            if isinstance(func, ast.Attribute) and func.attr in ("system", "popen"):
                if isinstance(func.value, ast.Name) and func.value.id == "os":
                    violations.append(f"{filename}:{node.lineno}: forbidden call to os.{func.attr}")

        if isinstance(node, ast.ImportFrom) and node.module == "os":
            for alias in node.names:
                if alias.name in ("system", "popen"):
                    violations.append(f"{filename}:{node.lineno}: forbidden import os.{alias.name}")

        # 3 & 4. Ban bare except and silent error swallowing without # quiet-ok: <reason>
        if isinstance(node, ast.ExceptHandler):
            if node.type is None:
                violations.append(f"{filename}:{node.lineno}: bare except: is forbidden")
                continue
            if _handler_reraises(node) or _handler_logs_error_or_warning(node):
                continue
            if _handler_has_quiet_ok(node, lines):
                continue
            violations.append(
                f"{filename}:{node.lineno}: swallowing except block must log a warning/error or carry '# quiet-ok: <reason>'"
            )

    return violations


class TestTransportLintFF3(unittest.TestCase):
    """FF-3: static transport and error-handling lint across all ByteMark runtime Python files."""

    def test_ff3_runtime_files_clean(self) -> None:
        files = iter_runtime_python_files(REPO_ROOT)
        self.assertGreaterEqual(len(files), 15, "Expected package, launcher, four scans, and quote_check.py")

        all_violations: list[str] = []
        for path in files:
            rel = str(path.relative_to(REPO_ROOT))
            all_violations.extend(lint_source(path.read_text(encoding="utf-8"), filename=rel))

        self.assertEqual(
            all_violations,
            [],
            "FF-3 transport/error lint violations found:\n" + "\n".join(all_violations),
        )

    def test_ff3_linter_catches_each_forbidden_pattern(self) -> None:
        bad_shell = "import subprocess\nsubprocess.run(['echo', 'hi'], shell=True)\n"
        self.assertTrue(any("shell=" in v for v in lint_source(bad_shell, "bad_shell.py")))

        bad_system = "import os\nos.system('true')\n"
        self.assertTrue(any("os.system" in v for v in lint_source(bad_system, "bad_sys.py")))

        bad_popen = "import os\nos.popen('ls')\n"
        self.assertTrue(any("os.popen" in v for v in lint_source(bad_popen, "bad_popen.py")))

        bad_import = "from os import system\n"
        self.assertTrue(any("os.system" in v for v in lint_source(bad_import, "bad_imp.py")))

        bad_bare = "try:\n    x = 1\nexcept:\n    pass\n"
        self.assertTrue(any("bare except" in v for v in lint_source(bad_bare, "bad_bare.py")))

        bad_silent = "try:\n    x = 1\nexcept Exception:\n    pass\n"
        self.assertTrue(any("quiet-ok" in v for v in lint_source(bad_silent, "bad_silent.py")))

        good_quiet_ok = "try:\n    x = 1\nexcept Exception:\n    pass  # quiet-ok: intentional test\n"
        self.assertEqual(lint_source(good_quiet_ok, "good_quiet.py"), [])

        good_warn = "try:\n    x = 1\nexcept Exception as exc:\n    common.warn(str(exc))\n"
        self.assertEqual(lint_source(good_warn, "good_warn.py"), [])


if __name__ == "__main__":
    unittest.main()
