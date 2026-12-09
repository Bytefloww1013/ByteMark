#!/usr/bin/env bash
# Resolve the OpenCode CLI version to install without Python.
# Supports either an explicit pinned semver (for example "2.4.5") or "auto",
# which queries anomalyco/opencode releases honoring minimum-release-age.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/lib.sh
source "${SCRIPT_DIR}/lib.sh"

oa_resolve_opencode_version() {
  local requested="${1:-2.4.5}"
  local min_age="${2:-24h}"
  local major="${3:-2}"
  local api_url="${GITHUB_API_URL:-https://api.github.com}"
  api_url="${api_url%/}"

  if [[ "${requested}" != "auto" ]]; then
    requested="${requested#v}"
    if [[ ! "${requested}" =~ ^[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.-]+)?$ ]]; then
      oa_error "Invalid opencode-version '${requested}'. Provide a semver like '2.4.5' or 'auto'."
      return 1
    fi
    printf '%s\n' "${requested}"
    return 0
  fi

  oa_require_cmd jq curl date

  local age_secs now_epoch cutoff_epoch
  age_secs="$(oa_duration_to_seconds "${min_age}")" || return 1
  now_epoch="$(date -u +%s)"
  cutoff_epoch="$((now_epoch - age_secs))"

  local -a headers=(
    -H "Accept: application/vnd.github+json"
    -H "X-GitHub-Api-Version: 2022-11-28"
    -H "User-Agent: Bytefloww1013-opencode-action"
  )
  local token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
  if [[ -n "${token}" ]]; then
    headers+=(-H "Authorization: Bearer ${token}")
  fi

  local page=1
  local releases_json selected=""
  while ((page <= 5)); do
    releases_json="$(curl -fsSL --max-time 30 "${headers[@]}" \
      "${api_url}/repos/anomalyco/opencode/releases?per_page=100&page=${page}")" || {
      oa_error "Failed to fetch OpenCode releases from GitHub API."
      return 1
    }

    selected="$(jq -r \
      --arg major "${major}" \
      --argjson cutoff "${cutoff_epoch}" \
      '
      [
        .[]
        | select((.draft | not) and (.prerelease | not))
        | select((.tag_name // "") | test("^v" + $major + "\\.[0-9]+\\.[0-9]+$"))
        | select(((.published_at // "") | fromdateiso8601) <= $cutoff)
        | {
            tag: .tag_name,
            ver: (.tag_name | ltrimstr("v")),
            nums: (.tag_name | ltrimstr("v") | split(".") | map(tonumber))
          }
      ]
      | sort_by(.nums)
      | last
      | .ver // empty
      ' <<<"${releases_json}")"

    if [[ -n "${selected}" ]]; then
      printf '%s\n' "${selected}"
      return 0
    fi

    local count
    count="$(jq 'length' <<<"${releases_json}")"
    ((count < 100)) && break
    page=$((page + 1))
  done

  oa_error "No stable OpenCode v${major}.x release satisfied minimum-release-age=${min_age}."
  return 1
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  version="$(oa_resolve_opencode_version "${OPENCODE_VERSION:-2.4.5}" "${MINIMUM_RELEASE_AGE:-24h}" "${OPENCODE_MAJOR:-2}")"
  oa_set_output "opencode-version" "${version}"
  oa_notice "Resolved OpenCode version ${version}."
fi
