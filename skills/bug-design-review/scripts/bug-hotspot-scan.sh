#!/usr/bin/env bash
# Pure-Bash bug hotspot scanner for PR diffs.
# Flags high-risk diff locations: conditionals/error paths, async/concurrency, state/SQL mutations,
# missing paired test edits, and high-churn files.
# Usage: bash bug-hotspot-scan.sh [--repo DIR] [--base REF]

set -euo pipefail

REPO="."
BASE=""

while (($# > 0)); do
  case "$1" in
    --repo) REPO="${2:?--repo requires a path}"; shift 2 ;;
    --base) BASE="${2:?--base requires a ref}"; shift 2 ;;
    -h | --help)
      sed -n '2,5s/^# \{0,1\}//p' "$0"
      exit 0
      ;;
    *) echo "bug-hotspot-scan.sh: unknown argument '$1'" >&2; exit 2 ;;
  esac
done

cd "${REPO}"

if [[ -z "${BASE}" ]]; then
  if git rev-parse --verify origin/main >/dev/null 2>&1; then
    BASE="origin/main"
  elif git rev-parse --verify main >/dev/null 2>&1; then
    BASE="main"
  else
    BASE="HEAD~1"
  fi
fi

RANGE="${BASE}...HEAD"
if ! git rev-parse --verify "${BASE}" >/dev/null 2>&1; then
  RANGE="HEAD~1..HEAD"
fi

mapfile -t CHANGED_FILES < <(git diff --name-only "${RANGE}" 2>/dev/null | awk 'NF' | sort -u || true)
if ((${#CHANGED_FILES[@]} == 0)); then
  jq -nc --arg base "${BASE}" '{base: $base, code_files: [], test_files: [], tests_modified: false, hotspots: {}, high_churn_files: []}'
  exit 0
fi

CODE_FILES=()
TEST_FILES=()
for f in "${CHANGED_FILES[@]}"; do
  if [[ "${f}" =~ (^|/)(tests?|__tests__|spec)/ || "${f}" =~ (\.test\.|\.spec\.|_test\.|test_[^/]+\.) ]]; then
    TEST_FILES+=("${f}")
  elif [[ ! "${f}" =~ \.(md|txt|json|yaml|yml|lock)$ ]]; then
    CODE_FILES+=("${f}")
  fi
done

TESTS_MODIFIED=false
((${#TEST_FILES[@]} > 0)) && TESTS_MODIFIED=true

ADDED_LINES=""
if ((${#CODE_FILES[@]} > 0)); then
  ADDED_LINES="$(git diff -U0 "${RANGE}" -- "${CODE_FILES[@]}" 2>/dev/null | awk '
    /^\+\+\+ b\// { file = substr($0, 7); next }
    /^@@ / {
      if (match($0, /\+[0-9]+/)) { line = substr($0, RSTART + 1, RLENGTH - 1) + 0 }
      next
    }
    /^\+/ && !/^\+\+\+/ {
      printf "%s:%d:%s\n", file, line, substr($0, 2)
      line++
      next
    }
  ' || true)"
fi

scan_pat() {
  local pat="$1"
  printf '%s\n' "${ADDED_LINES}" | PAT="${pat}" awk '$0 ~ ENVIRON["PAT"] { print }' | head -n 25 | jq -R . | jq -cs .
}

ERROR_PATHS="$(scan_pat '(catch|throw|except|panic!|unwrap\(|expect\(|err[[:space:]]*!=|return[[:space:]]+(null|nil|None|undefined|false))')"
CONCURRENCY="$(scan_pat '(async|await|Promise\.|setTimeout|setInterval|Mutex|RwLock|Lock|go[[:space:]]+func|chan[[:space:]]|atomic\.|spawn)')"
STATE_MUTATION="$(scan_pat '(DELETE[[:space:]]+FROM|UPDATE[[:space:]]+[A-Za-z_]|INSERT[[:space:]]+INTO|DROP[[:space:]]+TABLE|ALTER[[:space:]]+TABLE|fs\.write|unlink|rm[[:space:]]+-rf)')"
BOUNDARY_OPS="$(scan_pat '(<=|>=|slice\(|substring\(|substr\(|splice\(|indexOf|parseInt|JSON\.parse|eval\(|exec\()')"

# Identify touched code files with frequent recent changes (higher regression likelihood).
CHURN_JSON="[]"
for f in "${CODE_FILES[@]}"; do
  commits="$(git rev-list --count HEAD -- "${f}" 2>/dev/null || echo 0)"
  if ((commits >= 5)); then
    CHURN_JSON="$(jq -nc --argjson acc "${CHURN_JSON}" --arg f "${f}" --argjson c "${commits}" \
      '$acc + [{file: $f, commits: $c}]')"
  fi
done

CODE_JSON="[]"
((${#CODE_FILES[@]} > 0)) && CODE_JSON="$(printf '%s\n' "${CODE_FILES[@]}" | jq -R . | jq -cs .)"
TEST_JSON="[]"
((${#TEST_FILES[@]} > 0)) && TEST_JSON="$(printf '%s\n' "${TEST_FILES[@]}" | jq -R . | jq -cs .)"

jq -nc \
  --arg base "${BASE}" \
  --argjson code "${CODE_JSON}" \
  --argjson tests "${TEST_JSON}" \
  --argjson tests_mod "${TESTS_MODIFIED}" \
  --argjson err "${ERROR_PATHS}" \
  --argjson conc "${CONCURRENCY}" \
  --argjson state "${STATE_MUTATION}" \
  --argjson bound "${BOUNDARY_OPS}" \
  --argjson churn "${CHURN_JSON}" \
  '{
    base: $base,
    code_files: $code,
    test_files: $tests,
    tests_modified: $tests_mod,
    hotspots: {
      error_and_null_paths: $err,
      concurrency_and_async: $conc,
      state_and_storage_mutations: $state,
      boundary_and_parsing_ops: $bound
    },
    high_churn_files: $churn
  }'
