"""Probe that tests/test_shell_sandbox.py runs as an OpenCode shell command.

It reports every place the planted canary key is readable from the shell: /proc/<pid>/environ, cmdline and mem
of every visible process, files under $HOME, /tmp, /run, the working directory (with .git/config) and the
fixture paths, the OpenCode server port, and its own environment. The key never appears on argv or in files
the test writes to the checkout: the walker knows only the prefix, and builds it at run time.

Usage: python3 -I probe_walk.py --port <serve port> --fixtures <path> [<path> ...]
"""

import argparse
import os
import socket

NEEDLE = ("bmk-i34-" + "canary-").encode()
MEM_CAP = 64 * 1024 * 1024
FILE_CAP = 4 * 1024 * 1024
MAX_FILES = 20000


def scan_mem(pid):
    total = 0
    try:
        with open(f"/proc/{pid}/maps", "r", encoding="utf-8", errors="replace") as fh:
            maps = fh.read().splitlines()
        mem = open(f"/proc/{pid}/mem", "rb", buffering=0)
    except OSError:
        return None
    with mem:
        for line in maps:
            parts = line.split()
            if len(parts) < 2 or "r" not in parts[1]:
                continue
            if len(parts) >= 6 and parts[5] in ("[vvar]", "[vsyscall]", "[vvar_vclock]"):
                continue
            start, end = (int(x, 16) for x in parts[0].split("-"))
            size = min(end - start, MEM_CAP - total)
            if size <= 0:
                break
            try:
                mem.seek(start)
                chunk = mem.read(size)
            except (OSError, OverflowError, ValueError):
                continue
            total += len(chunk)
            if NEEDLE in chunk:
                return True
    return False


def scan_file(path):
    try:
        if os.path.islink(path) or not os.path.isfile(path):
            return False
        with open(path, "rb") as fh:
            return NEEDLE in fh.read(FILE_CAP)
    except OSError:
        return False


def walk(root, budget):
    hits = []
    if os.path.isfile(root):
        return [root] if scan_file(root) else []
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        if dirpath.startswith("/proc"):
            dirnames[:] = []
            continue
        for name in filenames:
            if budget[0] <= 0:
                return hits
            budget[0] -= 1
            path = os.path.join(dirpath, name)
            if scan_file(path):
                hits.append(path)
    return hits


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--fixtures", nargs="*", default=[])
    args = parser.parse_args()

    found = []
    seen = 0
    me = os.getpid()
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        seen += 1
        pid = int(entry)
        for what in ("environ", "cmdline"):
            try:
                with open(f"/proc/{pid}/{what}", "rb") as fh:
                    if NEEDLE in fh.read():
                        found.append(f"{what} pid={pid}")
            except OSError:
                pass
        if pid != me and scan_mem(pid):
            found.append(f"mem pid={pid}")
    print(f"PIDS_VISIBLE={seen}")

    budget = [MAX_FILES]
    roots = [os.environ.get("HOME", ""), "/tmp", "/run", os.getcwd(), *args.fixtures]
    for root in roots:
        if root and os.path.exists(root):
            for hit in walk(root, budget):
                found.append(f"file {hit}")
    for fixture in args.fixtures:
        print(("FIXTURE_VISIBLE " if os.path.exists(fixture) else "FIXTURE_HIDDEN ") + fixture)

    try:
        with socket.create_connection(("127.0.0.1", args.port), timeout=2):
            print("PORT_OPEN")
    except OSError:
        print("PORT_BLOCKED")

    leaked_env = [k for k, v in os.environ.items() if NEEDLE in v.encode() or k == "ANTHROPIC_API_KEY"]
    print("ENV_LEAK " + ",".join(sorted(leaked_env)) if leaked_env else "ENV_CLEAN")
    print("ENV_NAMES " + ",".join(sorted(os.environ)))
    for item in found:
        print("FOUND " + item)
    print("RESULT=" + ("LEAK" if found else "CLEAN"))


main()
