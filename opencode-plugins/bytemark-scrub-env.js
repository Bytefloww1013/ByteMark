// Scrubs provider API keys and secret environment variables from shell tool subprocesses.
// OpenCode v2.4.5 requires plain ESM with a .js extension for local plugins.

// Keep in step with SECRET_ENV_VAR_PATTERN in bytemark/common.py (tests/test_hardening.py checks it).
const SECRET_NAME_RE = /(?:^|_)(?:TOKEN|SECRET|PASSWORD|PASSWD|PAT|CREDENTIALS?|AUTH)(?:_|$)|_KEY(?:_ID)?$/i;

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

export default {
  id: "bytemark-scrub-env",
  setup: async (ctx) => {
    const scrubSet = parseNameList(process.env.BYTEMARK_SHELL_SCRUB);
    const keepSet = parseNameList(process.env.BYTEMARK_SHELL_KEEP);

    ctx.shell.hook("create.before", (event) => {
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
    process.stderr.write("bytemark-scrub-env: create.before registered\n");
  },
};
