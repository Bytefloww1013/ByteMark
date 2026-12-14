//! Fake `bwrap` scripts for sandbox tests that run without bubblewrap installed.

#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Writes a fake bwrap script that extracts `--bind <copy> <checkout>`, `--chdir <dir>`, and
/// `-- /bin/bash -c <cmd>`, maps `<checkout>` references to `<copy>`, and runs `/bin/bash -c`
/// inside the private copy. Optionally logs each invocation to `log_file`.
pub fn write_fake_bwrap(path: &Path, log_file: Option<&Path>) {
    let log_stmt = match log_file {
        Some(f) => format!("printf '%s\\n' \"$*\" >> '{}'\n", f.display()),
        None => String::new(),
    };
    let script = format!(
        r#"#!/bin/bash
set -euo pipefail
{log_stmt}copy=""
checkout=""
chdir=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --bind)
      copy="$2"
      checkout="$3"
      shift 3
      ;;
    --ro-bind|--symlink)
      shift 3
      ;;
    --proc|--dev|--tmpfs|--dir)
      shift 2
      ;;
    --chdir)
      chdir="$2"
      shift 2
      ;;
    --)
      shift
      break
      ;;
    *)
      shift
      ;;
  esac
done
# Shift `/bin/bash -c`
shift 2
cmd="$1"
# Translate checkout path references to the private copy so probe git commands inspect the copy.
if [ -n "$checkout" ] && [ -n "$copy" ]; then
  cmd="${{cmd//"$checkout"/"$copy"}}"
  if [ -n "$chdir" ]; then
    chdir="${{chdir/#"$checkout"/"$copy"}}"
  fi
fi
if [ -n "$chdir" ] && [ -d "$chdir" ]; then
  cd "$chdir"
elif [ -n "$copy" ] && [ -d "$copy" ]; then
  cd "$copy"
fi
exec /bin/bash -c "$cmd"
"#
    );
    write_executable(path, &script);
}
