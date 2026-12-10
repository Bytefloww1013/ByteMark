"""Scan runner stub for slice A (replaced by full runner and bounder in slice B)."""

from __future__ import annotations

import os
from collections.abc import Mapping

from bytemark import common


def main(env: Mapping[str, str] | None = None) -> int:
    """Emit an empty status summary and exit 0 (I5)."""
    source = os.environ if env is None else env
    common.set_output("statuses", "[]", env=source)
    common.set_output("phase", "done", env=source)
    return 0
