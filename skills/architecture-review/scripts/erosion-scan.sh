#!/usr/bin/env bash
# Pure-Bash replacement for erosion_scan.py / diff_scan.py / adr_match.py / scope_check.py.
# Scans a PR diff for structural erosion candidates, touched areas, ADRs, and judgment rules.
# Usage: bash erosion-scan.sh [--repo DIR] [--base REF]

set -euo pipefail

REPO="."
BASE=""

while (($# > 0)); do
  case "$1" in
    --repo) REPO="${2:?--repo requires a path}"; shift 2 ;;
    --base) BASE="${2:?--base requires a ref}"; shift 2 ;;
    -h | --help)
      sed -n '2,4s/^# \{0,1\}//p' "$0"
      exit 0
      ;;
    *) echo "erosion-scan.sh: unknown argument '$1'" >&2; exit 2 ;;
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

# Exclude lockfiles and generated snapshots from structural counts.
mapfile -t CHANGED_FILES < <(
  git diff --name-only "${RANGE}" 2>/dev/null | awk '
    NF && !($0 ~ /(^|\/)(package-lock\.json|pnpm-lock\.yaml|yarn\.lock|Cargo\.lock|go\.sum)$/) &&
    !($0 ~ /\.(snap|gen\.[a-z]+)$/)
  ' | sort -u
)

if ((${#CHANGED_FILES[@]} == 0)); then
  jq -nc --arg base "${BASE}" '{base: $base, files: [], areas: [], candidates: {}, adrs: [], judgment_rules: []}'
  exit 0
fi

# Group touched top-level areas (first 2 path segments for src/packages/modules/plugins, else first segment).
AREAS_JSON="$(printf '%s\n' "${CHANGED_FILES[@]}" | awk -F/ '
  {
    if (NF >= 2 && ($1 == "src" || $1 == "packages" || $1 == "modules" || $1 == "plugins" || $1 == "apps" || $1 == "internal")) {
      print $1 "/" $2
    } else {
      print $1
    }
  }
' | sort -u | jq -R . | jq -cs .)"

# Parse unified diff (with zero context) to collect added lines with exact new file:line coordinates.
ADDED_LINES="$(git diff -U0 "${RANGE}" -- "${CHANGED_FILES[@]}" 2>/dev/null | awk '
  /^\+\+\+ b\// { file = substr($0, 7); next }
  /^@@ / {
    if (match($0, /\+([0-9]+)/, m)) { line = m[1] + 0 }
    next
  }
  /^\+/ && !/^\+\+\+/ {
    printf "%s:%d:%s\n", file, line, substr($0, 2)
    line++
    next
  }
' || true)"

scan_category() {
  local regex="$1"
  printf '%s\n' "${ADDED_LINES}" | PAT="${regex}" awk '
    $0 ~ ENVIRON["PAT"] { print }
  ' | head -n 30 | jq -R . | jq -cs .
}

SUPPRESS_JSON="$(scan_category '(@ts-ignore|@ts-expect-error|eslint-disable|biome-ignore|noqa|type:[[:space:]]*ignore|#\[allow\(|//nolint|shellcheck disable=)')"
SWALLOW_JSON="$(scan_category '(catch[[:space:]]*(\([^)]*\))?[[:space:]]*\{[[:space:]]*\}|except([[:space:]]+Exception)?[[:space:]]*:[[:space:]]*pass|rescue[[:space:]]*=>?[[:space:]]*nil|\|\|[[:space:]]*true[[:space:]]*$)')"
TEST_WEAKEN_JSON="$(scan_category '(\.(skip|only)\(|^[[:space:]]*(xit|xdescribe|xtest)\(|pytest\.mark\.skip|t\.Skip\(|#\[ignore\])')"
BYPASS_IMPORT_JSON="$(scan_category '(from[[:space:]]+["'"'"']\.\./\.\./\.\./|require\(["'"'"']\.\./\.\./\.\./|import[[:space:]]+.*internal/)')"

# Collect ADR files under docs/adr and [judgment] rules under docs/directives (if present).
ADR_JSON="[]"
if [[ -d docs/adr ]]; then
  mapfile -t ADRS < <(find docs/adr -maxdepth 2 -type f -name '*.md' 2>/dev/null | sort)
  if ((${#ADRS[@]} > 0)); then
    ADR_JSON="$(printf '%s\n' "${ADRS[@]}" | jq -R . | jq -cs .)"
  fi
fi

JUDGMENT_JSON="[]"
if [[ -d docs/directives ]] && command -v rg >/dev/null 2>&1; then
  mapfile -t JRULES < <(rg -n --no-heading '\[judgment\]' docs/directives 2>/dev/null | head -n 40 || true)
  if ((${#JRULES[@]} > 0)); then
    JUDGMENT_JSON="$(printf '%s\n' "${JRULES[@]}" | jq -R . | jq -cs .)"
  fi
fi

FILES_JSON="$(printf '%s\n' "${CHANGED_FILES[@]}" | jq -R . | jq -cs .)"

jq -nc \
  --arg base "${BASE}" \
  --argjson files "${FILES_JSON}" \
  --argjson areas "${AREAS_JSON}" \
  --argjson suppress "${SUPPRESS_JSON}" \
  --argjson swallow "${SWALLOW_JSON}" \
  --argjson test_weaken "${TEST_WEAKEN_JSON}" \
  --argjson bypass "${BYPASS_IMPORT_JSON}" \
  --argjson adrs "${ADR_JSON}" \
  --argjson jrules "${JUDGMENT_JSON}" \
  '{
    base: $base,
    file_count: ($files | length),
    files: $files,
    areas: $areas,
    candidates: {
      suppressions: $suppress,
      swallowed_errors: $swallow,
      weakened_tests: $test_weaken,
      deep_or_internal_imports: $bypass
    },
    adrs: $adrs,
    judgment_rules: $jrules
  }'
