#!/usr/bin/env bash
# Single verify entrypoint. Usage: scripts/verify.sh [--fast] [--python-only]
set -euo pipefail
if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  echo "Usage: scripts/verify.sh [--fast] [--python-only]"
  echo "  --fast         Skip unit and cargo test suites (used by pre-commit hooks)"
  echo "  --python-only  Run repo contract, Python, layout, and crate-graph checks only"
  exit 0
fi
cd "$(dirname "$0")/.."
export PYTHONDONTWRITEBYTECODE=1

FAST=0
PYTHON_ONLY=0
for arg in "$@"; do
  case "$arg" in
    --fast) FAST=1 ;;
    --python-only) PYTHON_ONLY=1 ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

step() { local name=$1; shift; printf '==> %s\n' "$name"; "$@"; }

for check in scripts/verify/*.py; do
  [[ -e "$check" ]] || continue
  step "$(basename "$check")" python3 "$check"
done

step "python-compileall" python3 -m compileall -q bytemark scripts skills tests .github/scripts harness/scripts
step "layout-ff-0002" python3 .github/scripts/check_layout.py
step "crate-graph-ff-0003" python3 harness/scripts/check_crate_graph.py --locked

if [[ $FAST == 0 ]]; then
  step "python-unittest" python3 -m unittest discover -s tests -t .
fi

if [[ $PYTHON_ONLY == 0 ]]; then
  step "rust-fmt" cargo fmt --manifest-path harness/Cargo.toml --all --check
  step "rust-clippy" cargo clippy --manifest-path harness/Cargo.toml --workspace --all-features --all-targets --locked -- -D warnings
  if [[ $FAST == 0 ]]; then
    step "rust-test" cargo test --manifest-path harness/Cargo.toml --workspace --all-features --locked
  fi
fi

echo "verify: all steps passed"
