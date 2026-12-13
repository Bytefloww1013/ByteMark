"""ByteMark Python unittest suite and its shared helpers."""

from __future__ import annotations

import os
import unittest
from unittest import mock

from bytemark import sandbox


def patch_unprepared_shell_state() -> None:
    """For a module whose tests drive the run step without prepare, treat a missing shell state as unsandboxed.

    Production refuses to start OpenCode without the state prepare records (tests/test_shell_sandbox.py covers
    that). These tests check the model chain, not the shell, so they get the operator opt-in mode, which sets no
    wrapper. A state file that exists is still checked as in production.
    """
    real = sandbox._read_shell_record

    def _require(isolated_home: str) -> tuple[str, str, object]:
        if not os.path.lexists(sandbox.SandboxPaths.under(isolated_home).state):
            return sandbox.MODE_UNSANDBOXED, "", None
        return real(isolated_home)

    patcher = mock.patch.object(sandbox, "_read_shell_record", _require)
    patcher.start()
    unittest.addModuleCleanup(patcher.stop)
