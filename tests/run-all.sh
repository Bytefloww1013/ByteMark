#!/usr/bin/env bash
# Run syntax checks, workflow JSON validation, and all Bash test files.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"

echo "==> Checking Bash syntax"
shopt -s globstar nullglob
for f in scripts/*.sh skills/**/scripts/*.sh tests/*.sh; do
  bash -n "${f}"
done
echo "    Syntax OK"

echo "==> Validating workflow JSON files"
for f in workflows/*.json; do
  jq -e '(.name | type == "string") and (.agent | type == "string") and (.skills | type == "array") and (.priority | type == "number")' "${f}" >/dev/null
done
echo "    Workflows OK"

echo "==> Checking Python syntax"
python3 -m py_compile bytemark/*.py scripts/bytemark.py skills/*/scans/*.py skills/docs-drift-review/scripts/quote_check.py tests/*.py
echo "    Python syntax OK"

failed=0
echo "==> Running Python unittest suite"
if python3 -m unittest discover -s tests -t .; then
  echo "    PASS Python unittest suite"
else
  echo "    FAIL Python unittest suite" >&2
  failed=1
fi

for test_file in tests/test-*.sh; do
  echo "==> Running ${test_file}"
  if bash "${test_file}"; then
    echo "    PASS ${test_file}"
  else
    echo "    FAIL ${test_file}" >&2
    failed=1
  fi
done

exit "${failed}"
