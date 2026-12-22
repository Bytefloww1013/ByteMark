#!/usr/bin/env bash
# Single verify entrypoint. Usage: scripts/verify.sh [--fast] [--python-only]
set -euo pipefail
if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  cat <<'EOF'
Usage: scripts/verify.sh [--fast] [--python-only]

Runs the checks that the CI verify job runs through this script, and the lint and test
commands of the CI harness job (.github/workflows/ci.yml).

Every mode runs the repo contract checks (scripts/verify/*.py), compileall, the layout check
(FF-0002-1, FF-0002-2) and the crate-graph check (FF-0003-2, FF-0003-3). Each mode adds:

  (no flag)      The Python unit tests, cargo fmt, cargo clippy, the workspace cargo tests and
                 the bytemark-review cargo tests with --no-default-features
  --fast         cargo fmt and cargo clippy
  --python-only  The Python unit tests. The CI verify job runs this mode.
  Both flags     Nothing

These checks run only in CI (.github/workflows/ci.yml), not in this script:
  - The release tag shape check (FF-0002-3). The verify job fetches the tags from origin,
    then runs harness/scripts/check_release_tag.py --mode all-tags on them.
  - The verify job's inline step that validates workflows/*.json, action.yml and the CI YAML.
  - The harness job's named cargo test runs for FF-0002-6 and the FF-0003 checks. The
    workspace cargo tests run the same tests. Each named step also checks that its test ran
    (1 passed), so a renamed test cannot pass by running nothing.
  - BYTEMARK_REQUIRE_SANDBOX=1, which the harness job sets for its bwrap runs and the
    live-opencode job sets for tests.test_shell_sandbox. Set it here to make both fail
    instead of skip.
  - The harness job's cargo tree checks of the default build.
  - The harness job's crate-edge and real-binary suites. Set BYTEMARK_HARNESS_CARGO_TESTS=1
    to add them to the Python unit tests.
  - The pinned-release test, which downloads the harness release in bytemark/harness-pin.json.
    The verify job sets BYTEMARK_PINNED_HARNESS_TESTS=1. Set it here to add that test to the
    Python unit tests.
  - The live-opencode and probe-rg jobs, which install OpenCode or build a probe binary.
EOF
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
    step "rust-test-no-default-features" cargo test --manifest-path harness/Cargo.toml -p bytemark-review --no-default-features --locked
  fi
fi

echo "verify: all steps passed"
