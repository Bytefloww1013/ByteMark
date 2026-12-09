#!/usr/bin/env bash
# Shared helper functions for opencode-action scripts.
# Sourceable by action scripts and test harnesses without side effects.

oa_escape_annotation() {
  local msg="${1:-}"
  msg="${msg//'%'/'%25'}"
  msg="${msg//$'\r'/'%0D'}"
  msg="${msg//$'\n'/'%0A'}"
  printf '%s' "${msg}"
}

oa_error() {
  printf '::error::%s\n' "$(oa_escape_annotation "${1:-}")" >&2
}

oa_warn() {
  printf '::warning::%s\n' "$(oa_escape_annotation "${1:-}")" >&2
}

oa_notice() {
  printf '::notice::%s\n' "$(oa_escape_annotation "${1:-}")"
}

oa_require_cmd() {
  local cmd
  for cmd in "$@"; do
    if ! command -v "${cmd}" >/dev/null 2>&1; then
      oa_error "Required command '${cmd}' was not found on PATH."
      return 1
    fi
  done
}

# Write a key=value line to GITHUB_OUTPUT safely (uses heredoc delimiter for multiline values).
oa_set_output() {
  local key="${1:?key required}"
  local value="${2-}"
  local out="${GITHUB_OUTPUT:-}"
  [[ -n "${out}" ]] || return 0
  if [[ "${value}" == *$'\n'* ]]; then
    local delim="__OA_EOF_${RANDOM}_${RANDOM}__"
    {
      printf '%s<<%s\n' "${key}" "${delim}"
      printf '%s\n' "${value}"
      printf '%s\n' "${delim}"
    } >> "${out}"
  else
    printf '%s=%s\n' "${key}" "${value}" >> "${out}"
  fi
}

# Parse a duration string like 0s, 30m, 24h, 7d, 2w into integer seconds.
oa_duration_to_seconds() {
  local raw="${1:-24h}"
  if [[ ! "${raw}" =~ ^(0|[1-9][0-9]*)([smhdw])$ ]]; then
    oa_error "Invalid duration '${raw}'. Use an integer followed by s, m, h, d, or w (for example 24h or 7d)."
    return 1
  fi
  local amount="${BASH_REMATCH[1]}"
  local unit="${BASH_REMATCH[2]}"
  local mult=1
  case "${unit}" in
    s) mult=1 ;;
    m) mult=60 ;;
    h) mult=3600 ;;
    d) mult=86400 ;;
    w) mult=604800 ;;
  esac
  printf '%d\n' "$((amount * mult))"
}

# Return 0 if a path resolves inside repo_root (rejecting absolute paths, .. traversal, and escaping symlinks).
oa_resolve_in_repo() {
  local repo_root="${1:?repo_root required}"
  local rel_path="${2:?rel_path required}"
  [[ -n "${rel_path}" ]] || return 1
  [[ "${rel_path}" != /* ]] || return 1

  local root_real target_real
  root_real="$(cd "${repo_root}" && pwd -P)" || return 1
  if [[ ! -e "${root_real}/${rel_path}" ]]; then
    return 1
  fi
  local dir_part base_part
  dir_part="$(dirname -- "${root_real}/${rel_path}")"
  base_part="$(basename -- "${root_real}/${rel_path}")"
  target_real="$(cd "${dir_part}" 2>/dev/null && pwd -P)/${base_part}" || return 1
  if [[ -L "${target_real}" ]]; then
    if command -v realpath >/dev/null 2>&1; then
      target_real="$(realpath -- "${target_real}" 2>/dev/null)" || return 1
    else
      return 1
    fi
  fi
  case "${target_real}" in
    "${root_real}/"* | "${root_real}")
      printf '%s\n' "${target_real}"
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

# Return the conventional commit type (lowercase) from a PR title, or empty string if none.
oa_title_commit_type() {
  local title="${1:-}"
  title="${title#"${title%%[![:space:]]*}"}"
  local re='^([a-zA-Z]+)(\([^)]*\))?!?:[[:space:]]'
  if [[ "${title}" =~ ${re} ]]; then
    printf '%s\n' "${BASH_REMATCH[1],,}"
  else
    printf '\n'
  fi
}

# Infer the expected API key environment variable name for a provider/model string.
oa_provider_key_var() {
  local model="${1:-}"
  local provider="${model%%/*}"
  case "${provider}" in
    anthropic) printf 'ANTHROPIC_API_KEY\n' ;;
    openai) printf 'OPENAI_API_KEY\n' ;;
    google | gemini) printf 'GEMINI_API_KEY\n' ;;
    opencode | opencode-go) printf 'OPENCODE_API_KEY\n' ;;
    openrouter) printf 'OPENROUTER_API_KEY\n' ;;
    groq) printf 'GROQ_API_KEY\n' ;;
    xai) printf 'XAI_API_KEY\n' ;;
    deepseek) printf 'DEEPSEEK_API_KEY\n' ;;
    mistral) printf 'MISTRAL_API_KEY\n' ;;
    *) printf '\n' ;;
  esac
}

# Check whether the provider API key for a provider/model is present in the environment.
# Unknown/custom providers pass through so custom provider blocks can supply their own env var.
oa_model_has_credentials() {
  local model="${1:-}"
  [[ -n "${model}" ]] || return 1
  local key_var
  key_var="$(oa_provider_key_var "${model}")"
  if [[ -z "${key_var}" ]]; then
    return 0
  fi
  if [[ "${key_var}" == "GEMINI_API_KEY" ]]; then
    [[ -n "${GEMINI_API_KEY:-}" || -n "${GOOGLE_GENERATIVE_AI_API_KEY:-}" ]]
    return $?
  fi
  [[ -n "${!key_var:-}" ]]
}

# Post a GitHub commit status if GITHUB_REPOSITORY and SHA are available and OA_DRY_RUN != true.
oa_set_commit_status() {
  local state="${1:?state required}"
  local description="${2:?description required}"
  local context="${3:-opencode/review}"
  local target_url="${4:-}"
  local sha="${5:-${PR_HEAD_SHA:-}}"
  local repo="${6:-${GITHUB_REPOSITORY:-}}"

  if [[ "${OA_DRY_RUN:-false}" == "true" ]]; then
    printf '[dry-run] status %s (%s) on %s@%s: %s\n' "${state}" "${context}" "${repo}" "${sha}" "${description}" >&2
    return 0
  fi
  [[ -n "${repo}" && -n "${sha}" && -n "${GH_TOKEN:-${GITHUB_TOKEN:-}}" ]] || return 0

  # GitHub commit status descriptions have a 140-character limit.
  description="${description:0:140}"
  local payload
  payload="$(jq -nc \
    --arg state "${state}" \
    --arg desc "${description}" \
    --arg ctx "${context}" \
    --arg url "${target_url}" \
    '({state: $state, description: $desc, context: $ctx} + (if $url != "" then {target_url: $url} else {} end))')"

  GH_TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:-}}" \
    gh api --method POST "repos/${repo}/statuses/${sha}" --input - <<<"${payload}" >/dev/null 2>&1 \
    || oa_warn "Could not update commit status '${context}' on ${repo}@${sha}. Ensure the workflow has 'statuses: write' permission."
}
