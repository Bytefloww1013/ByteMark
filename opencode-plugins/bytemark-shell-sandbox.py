#!/usr/bin/env python3
"""ByteMark shell sandbox wrapper.

prepare installs this file as <isolated home>/bytemark-sandbox/bin/bash, with a first line that runs the
trusted Python in isolated mode, and points OpenCode's `shell` config and the bytemark-scrub-env plugin at it.
OpenCode runs it as `bash -c <command>`. It runs the command only inside bubblewrap, with the arguments and
variables prepare wrote to ../sandbox.json. It never runs bash outside bwrap: any problem before bwrap starts
exits 126, and a bwrap setup failure exits non-zero with bwrap's own message. When bash is denied for the
review, sandbox.json says so and the wrapper refuses every command.

Standard library only: it runs with `python3 -I`, so nothing from the checkout or the environment is imported.
"""

import json
import os
import sys

EXIT_SETUP = 126


def fail(message):
    sys.stderr.write(f"bytemark-shell-sandbox: {message}; the command did not run.\n")
    sys.stderr.flush()
    os._exit(EXIT_SETUP)


def load_config(path):
    try:
        with open(path, "r", encoding="utf-8") as fh:
            cfg = json.load(fh)
    except (OSError, ValueError) as exc:
        fail(f"cannot read {path} ({exc})")
    if isinstance(cfg, dict) and cfg.get("deny") is True:
        fail("bash is denied for this review")
    bwrap = cfg.get("bwrap") if isinstance(cfg, dict) else None
    args = cfg.get("args") if isinstance(cfg, dict) else None
    env = cfg.get("env") if isinstance(cfg, dict) else None
    passthrough = cfg.get("passthrough_env") if isinstance(cfg, dict) else None
    if not isinstance(bwrap, str) or not os.path.isabs(bwrap):
        fail(f"{path} names no absolute bwrap path")
    if not isinstance(args, list) or not args or not all(isinstance(a, str) for a in args):
        fail(f"{path} holds no bwrap arguments")
    if not isinstance(env, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in env.items()):
        fail(f"{path} holds no shell variables")
    if not isinstance(passthrough, list) or not all(isinstance(k, str) for k in passthrough):
        fail(f"{path} holds no passthrough variable list")
    return bwrap, args, env, passthrough


def main(argv):
    if len(argv) != 3 or argv[1] != "-c":
        fail("expected the arguments -c <command>")
    here = os.path.dirname(os.path.realpath(__file__))
    bwrap, args, set_env, passthrough = load_config(os.path.join(os.path.dirname(here), "sandbox.json"))
    if not os.access(bwrap, os.X_OK):
        fail(f"bubblewrap is not installed at {bwrap}")
    try:
        cwd = os.getcwd()
    except OSError as exc:
        fail(f"the working directory is gone ({exc})")
    env = {key: os.environ[key] for key in passthrough if key in os.environ}
    env.update(set_env)
    bwrap_argv = [bwrap, *args, "--chdir", cwd, "--", "/bin/bash", "-c", argv[2]]
    try:
        os.execve(bwrap, bwrap_argv, env)
    except OSError as exc:
        fail(f"cannot start {bwrap} ({exc})")


if __name__ == "__main__":
    main(sys.argv)
