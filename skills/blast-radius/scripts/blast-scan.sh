#!/usr/bin/env bash
# Pure-Bash Blast Radius scanner for PR diffs.
# Extracts changed/deleted symbols, sensitive contract files, and external references outside the diff.
# Usage: bash blast-scan.sh [--repo DIR] [--base REF]

set -euo pipefail

REPO="."
BASE=""

while (($# > 0)); do
  case "$1" in
    --repo) REPO="${2:?--repo requires a path}"; shift 2 ;;
    --base) BASE="${2:?--base requires a git ref}"; shift 2 ;;
    -h | --help)
      sed -n '2,4s/^# \{0,1\}//p' "$0"
      exit 0
      ;;
    *) echo "blast-scan.sh: unknown argument '$1'" >&2; exit 2 ;;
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

mapfile -t CHANGED_FILES < <(git diff --name-only "${RANGE}" 2>/dev/null || true)

if ((${#CHANGED_FILES[@]} == 0)); then
  jq -nc '{base: "'"${BASE}"'", changed_files: [], contract_files: [], changed_symbols: [], external_references: []}'
  exit 0
fi

# Flag high-blast-radius contract, schema, migration, config, auth, and CI files.
CONTRACT_REGEX='(migration|schema|\.sql$|\.proto$|\.graphql$|openapi|swagger|package\.json$|Cargo\.toml$|go\.mod$|Dockerfile|docker-compose|\.github/workflows/|action\.yml$|auth|middleware|routes|router|config\.)'
CONTRACT_FILES=()
for f in "${CHANGED_FILES[@]}"; do
  if [[ "${f}" =~ ${CONTRACT_REGEX} ]]; then
    CONTRACT_FILES+=("${f}")
  fi
done

# Extract candidate function, type, class, or shell function identifiers touched in the diff.
DIFF_TEXT="$(git diff -U0 "${RANGE}" -- . ':!package-lock.json' ':!pnpm-lock.yaml' ':!yarn.lock' ':!Cargo.lock' 2>/dev/null || true)"
mapfile -t SYMBOLS < <(
  printf '%s\n' "${DIFF_TEXT}" | awk '
    /^[+-][^+-]/ {
      line = substr($0, 2)
      # JS/TS/Rust/Go/Python/Bash symbol definitions (POSIX awk compatible)
      if (match(line, /(function|class|interface|type|const|let|def|fn|struct|enum|trait|func)[[:space:]]+[A-Za-z_][A-Za-z0-9_]{2,}/)) {
        tok = substr(line, RSTART, RLENGTH)
        sub(/^[A-Za-z]+[[:space:]]+/, "", tok)
        print tok
      } else if (match(line, /^[A-Za-z_][A-Za-z0-9_]{2,}[[:space:]]*\(\)[[:space:]]*\{/)) {
        tok = substr(line, RSTART, RLENGTH)
        sub(/[[:space:]]*\(\)[[:space:]]*\{$/, "", tok)
        print tok
      }
    }
  ' | awk '
    !($0 ~ /^(main|init|test|setup|teardown|default|index|value|result|error|data|item|items|args|opts|options|config|state|props|return|export)$/)
  ' | sort -u | head -n 25
)

# Search for references to each touched symbol outside the PR's changed files using git grep (portable across all runners).
CHANGED_LOOKUP=$'\n'"$(printf '%s\n' "${CHANGED_FILES[@]}")"$'\n'
REF_JSON="[]"

for sym in "${SYMBOLS[@]}"; do
  [[ -n "${sym}" ]] || continue
  matches=()
  while IFS= read -r hit; do
    [[ -n "${hit}" ]] || continue
    hit_file="${hit%%:*}"
    if [[ "${CHANGED_LOOKUP}" != *$'\n'"${hit_file}"$'\n'* ]]; then
      matches+=("${hit}")
    fi
    ((${#matches[@]} >= 10)) && break
  done < <(git grep -n -I -F -w "${sym}" -- . \
    ':!node_modules' ':!dist' ':!build' ':!target' ':!*.lock' ':!package-lock.json' 2>/dev/null | head -n 40 || true)

  if ((${#matches[@]} > 0)); then
    hits_json="$(printf '%s\n' "${matches[@]}" | jq -R . | jq -cs .)"
    REF_JSON="$(jq -nc --argjson acc "${REF_JSON}" --arg s "${sym}" --argjson h "${hits_json}" \
      '$acc + [{symbol: $s, external_hits: $h}]')"
  fi
done

CHANGED_JSON="$(printf '%s\n' "${CHANGED_FILES[@]}" | jq -R . | jq -cs .)"
CONTRACT_JSON="[]"
if ((${#CONTRACT_FILES[@]} > 0)); then
  CONTRACT_JSON="$(printf '%s\n' "${CONTRACT_FILES[@]}" | jq -R . | jq -cs .)"
fi
SYMBOLS_JSON="[]"
if ((${#SYMBOLS[@]} > 0)); then
  SYMBOLS_JSON="$(printf '%s\n' "${SYMBOLS[@]}" | jq -R . | jq -cs .)"
fi

jq -nc \
  --arg base "${BASE}" \
  --argjson changed "${CHANGED_JSON}" \
  --argjson contracts "${CONTRACT_JSON}" \
  --argjson symbols "${SYMBOLS_JSON}" \
  --argjson refs "${REF_JSON}" \
  '{
    base: $base,
    changed_file_count: ($changed | length),
    changed_files: $changed,
    contract_files: $contracts,
    changed_symbols: $symbols,
    external_references: $refs
  }'
