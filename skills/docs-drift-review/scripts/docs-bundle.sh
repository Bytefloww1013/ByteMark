#!/usr/bin/env bash
# Pure-Bash replacement for review_bundle.py.
# Finds every tracked Markdown doc touched by the PR OR referencing any file changed in the PR
# (via YAML frontmatter `sources:`, inline backtick paths, or Markdown link targets).
# Usage: bash docs-bundle.sh [--repo DIR] [--base REF] [--count-only]

set -euo pipefail

REPO="."
BASE=""
COUNT_ONLY=false

while (($# > 0)); do
  case "$1" in
    --repo) REPO="${2:?--repo requires a path}"; shift 2 ;;
    --base) BASE="${2:?--base requires a ref}"; shift 2 ;;
    --count-only) COUNT_ONLY=true; shift ;;
    -h | --help)
      sed -n '2,5s/^# \{0,1\}//p' "$0"
      exit 0
      ;;
    *) echo "docs-bundle.sh: unknown argument '$1'" >&2; exit 2 ;;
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
  if [[ "${COUNT_ONLY}" == "true" ]]; then
    echo "0"
  else
    jq -nc --arg base "${BASE}" '{base: $base, changed_files: [], conventions: [], docs: []}'
  fi
  exit 0
fi

# Tracked markdown docs outside vendored/generated/copied-skill folders.
mapfile -t ALL_DOCS < <(
  git ls-files '*.md' '**/*.md' 2>/dev/null | awk '
    NF &&
    !($0 ~ /(^|\/)(node_modules|vendor|dist|build|target|handoff|\.git|\.claude\/skills|\.agents\/skills)\//)
  ' | sort -u
)

CHANGED_LOOKUP=$'\n'"$(printf '%s\n' "${CHANGED_FILES[@]}")"$'\n'

# Extract frontmatter `sources:` entries and inline backtick / markdown-link path references from a doc.
extract_doc_refs() {
  local doc="$1"
  local doc_dir
  doc_dir="$(dirname -- "${doc}")"

  awk -v doc_dir="${doc_dir}" '
    function emit(raw,    p) {
      sub(/#.*$/, "", raw)
      sub(/\?.*$/, "", raw)
      sub(/^\.\//, "", raw)
      if (raw == "" || raw ~ /^(https?:|mailto:|file:|#)/) return
      # Emit both repo-relative and doc-dir-relative normalized paths.
      print raw
      if (doc_dir != "." && index(raw, "/") > 0 && raw !~ /^\//) {
        p = doc_dir "/" raw
        while (gsub(/\/[^\/]+\/\.\.\//, "/", p)) {}
        sub(/^[^\/]+\/\.\.\//, "", p)
        sub(/^\.\//, "", p)
        print p
      }
    }
    NR == 1 && /^---[[:space:]]*$/ { in_fm = 1; next }
    in_fm && /^---[[:space:]]*$/ { in_fm = 0; in_sources = 0; next }
    in_fm {
      if (/^sources:[[:space:]]*\[/) {
        line = $0
        sub(/^sources:[[:space:]]*\[/, "", line)
        sub(/\][[:space:]]*$/, "", line)
        n = split(line, arr, ",")
        for (i = 1; i <= n; i++) {
          gsub(/^[[:space:]"'"'"']+|[[:space:]"'"'"']+$/, "", arr[i])
          emit(arr[i])
        }
        in_sources = 0
        next
      }
      if (/^sources:[[:space:]]*$/) { in_sources = 1; next }
      if (in_sources && /^[[:space:]]*-[[:space:]]+/) {
        val = $0
        sub(/^[[:space:]]*-[[:space:]]+/, "", val)
        gsub(/^[[:space:]"'"'"']+|[[:space:]"'"'"']+$/, "", val)
        emit(val)
        next
      }
      if (/^[A-Za-z0-9_-]+:/) { in_sources = 0 }
      next
    }
    {
      # Backticked tokens that look like repo file paths
      rest = $0
      while (match(rest, /`[^`[:space:]]+`/)) {
        tok = substr(rest, RSTART + 1, RLENGTH - 2)
        if (index(tok, "/") > 0 || tok ~ /\.[A-Za-z0-9]{1,8}$/) emit(tok)
        rest = substr(rest, RSTART + RLENGTH)
      }
      # Markdown links ](target)
      rest = $0
      while (match(rest, /\]\([^)[:space:]]+\)/)) {
        tok = substr(rest, RSTART + 2, RLENGTH - 3)
        emit(tok)
        rest = substr(rest, RSTART + RLENGTH)
      }
    }
  ' "${doc}" | sort -u
}

MATCHED_DOCS_JSON="[]"
MATCH_COUNT=0

for doc in "${ALL_DOCS[@]}"; do
  [[ -f "${doc}" ]] || continue
  direct=false
  if [[ "${CHANGED_LOOKUP}" == *$'\n'"${doc}"$'\n'* ]]; then
    direct=true
  fi

  changed_sources=()
  while IFS= read -r ref; do
    [[ -n "${ref}" ]] || continue
    for cf in "${CHANGED_FILES[@]}"; do
      # Exact path match, folder prefix match, or shell glob match (when ref contains * ? [)
      if [[ "${cf}" == "${ref}" || "${cf}" == "${ref%/}/"* ]]; then
        changed_sources+=("${cf}")
      elif [[ "${ref}" == *[\*\?\[]* ]]; then
        # shellcheck disable=SC2053
        if [[ "${cf}" == ${ref} ]]; then
          changed_sources+=("${cf}")
        fi
      fi
    done
  done < <(extract_doc_refs "${doc}")

  if [[ "${direct}" == "true" || ${#changed_sources[@]} -gt 0 ]]; then
    MATCH_COUNT=$((MATCH_COUNT + 1))
    if [[ "${COUNT_ONLY}" == "true" ]]; then
      continue
    fi

    cs_json="[]"
    if ((${#changed_sources[@]} > 0)); then
      cs_json="$(printf '%s\n' "${changed_sources[@]}" | sort -u | jq -R . | jq -cs .)"
    fi

    numbered_text="$(awk '{ printf "%d\t%s\n", NR, $0 }' "${doc}")"
    MATCHED_DOCS_JSON="$(jq -nc \
      --argjson acc "${MATCHED_DOCS_JSON}" \
      --arg path "${doc}" \
      --argjson directly_edited "${direct}" \
      --argjson changed_sources "${cs_json}" \
      --arg text "${numbered_text}" \
      '$acc + [{
        path: $path,
        directly_edited: $directly_edited,
        changed_sources: $changed_sources,
        text: $text
      }]')"
  fi
done

if [[ "${COUNT_ONLY}" == "true" ]]; then
  printf '%d\n' "${MATCH_COUNT}"
  exit 0
fi

CONVENTIONS=()
for conv in AGENTS.md CLAUDE.md docs/README.md docs/directives/writing-docs.md .byte-stack/references/byte-docs-review/criteria.md; do
  [[ -f "${conv}" ]] && CONVENTIONS+=("${conv}")
done

CONV_JSON="[]"
if ((${#CONVENTIONS[@]} > 0)); then
  CONV_JSON="$(printf '%s\n' "${CONVENTIONS[@]}" | jq -R . | jq -cs .)"
fi
CHANGED_JSON="$(printf '%s\n' "${CHANGED_FILES[@]}" | jq -R . | jq -cs .)"

printf 'docs-bundle.sh: %d affected doc(s) for %d changed file(s)\n' "${MATCH_COUNT}" "${#CHANGED_FILES[@]}" >&2

jq -nc \
  --arg base "${BASE}" \
  --argjson changed "${CHANGED_JSON}" \
  --argjson conventions "${CONV_JSON}" \
  --argjson docs "${MATCHED_DOCS_JSON}" \
  '{
    base: $base,
    changed_files: $changed,
    conventions: $conventions,
    docs: $docs
  }'
