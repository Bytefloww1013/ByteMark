// Routes every OpenCode shell command through ByteMark's shell sandbox, and scrubs provider API keys and
// secret environment variables from shell tool subprocesses.
// OpenCode v2.4.5 requires plain ESM with a .js extension for local plugins.

import fs from "node:fs";

// Keep in step with SECRET_ENV_VAR_PATTERN in bytemark/common.py (tests/test_hardening.py checks it).
const SECRET_NAME_RE = /(?:^|_)(?:TOKEN|SECRET|PASSWORD|PASSWD|PAT|CREDENTIALS?|AUTH)(?:_|$)|_KEY(?:_ID)?$/i;

// Keep in step with SHELL_MODES in bytemark/sandbox.py. run_opencode.py sets BYTEMARK_SHELL_SANDBOX from
// what prepare decided; any other value, including none, refuses the shell.
const MODE_SANDBOX = "sandbox";
const MODE_DENY = "deny";
const MODE_UNSANDBOXED = "unsandboxed";

function parseNameList(raw) {
  if (!raw || typeof raw !== "string") {
    return new Set();
  }
  return new Set(
    raw
      .split(",")
      .map((name) => name.trim())
      .filter(Boolean),
  );
}

function requireWrapper(wrapper) {
  try {
    if (wrapper && fs.statSync(wrapper).isFile()) {
      fs.accessSync(wrapper, fs.constants.X_OK);
      return;
    }
  } catch {
    // Fall through to the refusal below.
  }
  throw new Error(`bytemark-scrub-env: the shell sandbox wrapper '${wrapper}' is missing, so the shell did not start`);
}

export default {
  id: "bytemark-scrub-env",
  setup: async (ctx) => {
    const scrubSet = parseNameList(process.env.BYTEMARK_SHELL_SCRUB);
    const keepSet = parseNameList(process.env.BYTEMARK_SHELL_KEEP);
    const mode = process.env.BYTEMARK_SHELL_SANDBOX || "";
    const wrapper = process.env.BYTEMARK_SHELL_WRAPPER || "";

    ctx.shell.hook("create.before", (event) => {
      if (mode === MODE_SANDBOX) {
        requireWrapper(wrapper);
        // Overwrite whatever shell the caller or the tool chose: the wrapper runs the command inside bwrap.
        event.shell = wrapper;
      } else if (mode === MODE_DENY) {
        throw new Error("bytemark-scrub-env: bash is denied for this review, so the shell did not start");
      } else if (mode !== MODE_UNSANDBOXED) {
        throw new Error(`bytemark-scrub-env: unknown shell mode '${mode}', so the shell did not start`);
      }
      if (!event || !event.env || typeof event.env !== "object") {
        return;
      }
      for (const key of Object.keys(event.env)) {
        if (key.startsWith("BYTEMARK_SHELL_")) {
          delete event.env[key];
          continue;
        }
        if (keepSet.has(key)) {
          continue;
        }
        if (scrubSet.has(key) || SECRET_NAME_RE.test(key)) {
          delete event.env[key];
        }
      }
    });
    process.stderr.write(`bytemark-scrub-env: create.before registered (shell mode: ${mode || "unset"})\n`);
  },
};
