#!/usr/bin/env bash
# Pure-Bash replacement for quote_check.py.
# Keeps only findings whose `doc` and `code` (or `evidence[]`) quotes appear verbatim
# in the repo starting on the stated line (ignoring whitespace/line-break differences).
# Rejects absolute paths, `..` traversal, and symlinks pointing outside the repo.
# Usage: bash quote-check.sh [--repo DIR] FINDINGS.json

set -euo pipefail

REPO="."
FINDINGS_FILE=""

while (($# > 0)); do
  case "$1" in
    --repo) REPO="${2:?--repo requires a path}"; shift 2 ;;
    -h | --help)
      sed -n '2,6s/^# \{0,1\}//p' "$0"
      exit 0
      ;;
    -*) echo "quote-check.sh: unknown option '$1'" >&2; exit 2 ;;
    *) FINDINGS_FILE="$1"; shift ;;
  esac
done

if [[ -z "${FINDINGS_FILE}" ]]; then
  echo "quote-check.sh: missing FINDINGS.json argument" >&2
  exit 2
fi

if [[ ! -r "${FINDINGS_FILE}" ]]; then
  echo "quote-check.sh: cannot read '${FINDINGS_FILE}'" >&2
  exit 1
fi

ROOT_REAL="$(cd "${REPO}" && pwd -P)"

# Extract list from top-level array or .findings / .candidates.
ITEMS_JSON="$(jq -ce '
  if type == "array" then .
  elif type == "object" and (.findings | type == "array") then .findings
  elif type == "object" and (.candidates | type == "array") then .candidates
  else error("expected JSON list or object with findings/candidates array")
  end
' "${FINDINGS_FILE}" 2>/dev/null)" || {
  echo "quote-check.sh: input is not a valid JSON findings list" >&2
  exit 1
}

resolve_safe_file() {
  local rel="$1"
  [[ -n "${rel}" && "${rel}" != /* ]] || return 1
  local candidate="${ROOT_REAL}/${rel}"
  [[ -f "${candidate}" ]] || return 1
  local real_path
  if command -v realpath >/dev/null 2>&1; then
    real_path="$(realpath -- "${candidate}" 2>/dev/null)" || return 1
  else
    local d b
    d="$(dirname -- "${candidate}")"
    b="$(basename -- "${candidate}")"
    real_path="$(cd "${d}" 2>/dev/null && pwd -P)/${b}" || return 1
  fi
  case "${real_path}" in
    "${ROOT_REAL}/"*) printf '%s\n' "${real_path}"; return 0 ;;
    *) return 1 ;;
  esac
}

# Verify that `quote` appears in `file` starting on `start_line` (whitespace-normalized).
quote_matches_file() {
  local rel_file="$1"
  local start_line="$2"
  local quote_text="$3"

  [[ "${start_line}" =~ ^[1-9][0-9]*$ ]] || return 1
  local safe_path
  safe_path="$(resolve_safe_file "${rel_file}")" || return 1

  # Normalize whitespace runs in the quote to single spaces.
  local norm_quote
  norm_quote="$(printf '%s' "${quote_text}" | tr '\r\n\t' '   ' | sed -E 's/[[:space:]]+/ /g; s/^ //; s/ $//')"
  [[ -n "${norm_quote}" ]] || return 1

  # Read from start_line onward (capped at 120 lines after start_line) and normalize whitespace.
  local end_line=$((start_line + 120))
  local norm_window
  norm_window="$(awk -v s="${start_line}" -v e="${end_line}" 'NR >= s && NR <= e { print }' "${safe_path}" \
    | tr '\r\n\t' '   ' | sed -E 's/[[:space:]]+/ /g; s/^ //; s/ $//')"

  # Must start on the stated line: check that start_line itself overlaps the beginning of the quote.
  local first_line_norm
  first_line_norm="$(awk -v s="${start_line}" 'NR == s { print; exit }' "${safe_path}" \
    | tr '\r\n\t' '   ' | sed -E 's/[[:space:]]+/ /g; s/^ //; s/ $//')"
  [[ -n "${first_line_norm}" ]] || return 1

  # Check exact substring in the window starting from start_line AND starting within line `start_line`.
  local window_prefix="${norm_window}"
  if [[ "${window_prefix}" == *"${norm_quote}"* ]]; then
    local before="${window_prefix%%"${norm_quote}"*}"
    # The quote must begin inside start_line (so prefix before match cannot exceed start_line length).
    if ((${#before} <= ${#first_line_norm})); then
      return 0
    fi
  fi
  return 1
}

check_quote_obj() {
  local q_json="$1"
  jq -e 'type == "object" and (.file | type == "string") and (.quote | type == "string") and (.line | type == "number") and ((.line | floor) == .line)' <<<"${q_json}" >/dev/null 2>&1 || return 2
  local f l q
  f="$(jq -r '.file' <<<"${q_json}")"
  l="$(jq -r '.line' <<<"${q_json}")"
  q="$(jq -r '.quote' <<<"${q_json}")"
  quote_matches_file "${f}" "${l}" "${q}"
}

TOTAL="$(jq 'length' <<<"${ITEMS_JSON}")"
KEPT_JSON="[]"
KEPT_COUNT=0
DROPPED_COUNT=0
DROPPED_DETAILS=()

for ((i = 0; i < TOTAL; i++)); do
  item="$(jq -c ".[${i}]" <<<"${ITEMS_JSON}")"
  reason=""

  if ! jq -e 'type == "object"' <<<"${item}" >/dev/null 2>&1; then
    reason="malformed"
  elif jq -e 'has("evidence")' <<<"${item}" >/dev/null 2>&1; then
    ev_len="$(jq -r 'if (.evidence | type == "array") then (.evidence | length) else 0 end' <<<"${item}")"
    if ((ev_len == 0)); then
      reason="malformed"
    else
      for ((j = 0; j < ev_len; j++)); do
        ev_q="$(jq -c ".evidence[${j}]" <<<"${item}")"
        rc=0
        check_quote_obj "${ev_q}" || rc=$?
        if ((rc == 2)); then
          reason="malformed"; break
        elif ((rc != 0)); then
          reason="evidence quote not found"; break
        fi
      done
    fi
  else
    doc_q="$(jq -c '.doc // null' <<<"${item}")"
    code_q="$(jq -c '.code // null' <<<"${item}")"
    rc_doc=0
    check_quote_obj "${doc_q}" || rc_doc=$?
    if ((rc_doc == 2)); then
      reason="malformed"
    elif ((rc_doc != 0)); then
      reason="doc quote not found"
    else
      rc_code=0
      check_quote_obj "${code_q}" || rc_code=$?
      if ((rc_code == 2)); then
        reason="malformed"
      elif ((rc_code != 0)); then
        reason="code quote not found"
      fi
    fi
  fi

  if [[ -z "${reason}" ]]; then
    KEPT_JSON="$(jq -nc --argjson acc "${KEPT_JSON}" --argjson it "${item}" '$acc + [$it]')"
    KEPT_COUNT=$((KEPT_COUNT + 1))
  else
    DROPPED_COUNT=$((DROPPED_COUNT + 1))
    DROPPED_DETAILS+=("  dropped item ${i}: ${reason}")
  fi
done

jq '.' <<<"${KEPT_JSON}"
printf 'quote-check.sh: kept %d of %d; dropped %d\n' "${KEPT_COUNT}" "${TOTAL}" "${DROPPED_COUNT}" >&2
if ((${#DROPPED_DETAILS[@]} > 0)); then
  printf '%s\n' "${DROPPED_DETAILS[@]}" >&2
fi
