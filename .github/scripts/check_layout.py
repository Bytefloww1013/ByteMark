"""FF-0002-1 and FF-0002-2: the repo layout check from #37.

FF-0002-1: the root action.yml is the only tracked action metadata file.
FF-0002-2: every tracked Rust source, Cargo and toolchain file lies under harness/.
Run it from the repo root. It reads `git ls-files -z` as bytes and fails if that command fails.
"""

import subprocess
import sys

out = subprocess.run(["git", "ls-files", "-z"], check=True, capture_output=True).stdout
paths = [p for p in out.split(b"\0") if p]


def name(path):
    return path.rsplit(b"/", 1)[-1]


meta = [p for p in paths if name(p) in (b"action.yml", b"action.yaml")]
rust = [
    p for p in paths
    if (p.endswith(b".rs") or name(p) in (b"Cargo.toml", b"Cargo.lock", b"rust-toolchain", b"rust-toolchain.toml"))
    and not p.startswith(b"harness/")
]
print("FF-0002-1", meta)
print("FF-0002-2", rust)
sys.exit(0 if meta == [b"action.yml"] and not rust else 1)
