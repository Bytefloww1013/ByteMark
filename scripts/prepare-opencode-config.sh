#!/usr/bin/env bash
# Prepare an isolated ephemeral OpenCode HOME and config directory for a review run.
# Copies only the routed workflow's active skills and bundled agents so the model stays focused
# and untrusted project config cannot override permissions or leak secrets.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/lib.sh
source "${SCRIPT_DIR}/lib.sh"

oa_prepare_isolated_home() {
  local action_path="${1:?action_path required}"
  local route_file="${2:?route_file required}"
  local isolated_home="${3:?isolated_home required}"
  local extra_skills_dir="${4:-}"
  local extra_agents_dir="${5:-}"
  local custom_config_file="${6:-}"
  local allow_bash_commands="${7:-true}"

  oa_require_cmd jq

  if [[ -L "${isolated_home}" ]]; then
    oa_error "Isolated home path '${isolated_home}' is a symlink; refusing to proceed."
    return 1
  fi

  local config_dir="${isolated_home}/.config/opencode"
  local skills_dir="${config_dir}/skills"
  local agents_dir="${config_dir}/agents"

  mkdir -p "${skills_dir}" "${agents_dir}" \
    "${isolated_home}/.local/share/opencode" \
    "${isolated_home}/.cache/opencode" \
    "${isolated_home}/.local/state/opencode"

  # Copy only the routed skills so irrelevant skills (for example architecture on a docs PR) are never loaded.
  local skill
  while IFS= read -r skill; do
    [[ -n "${skill}" ]] || continue
    if [[ -d "${action_path}/skills/${skill}" ]]; then
      cp -R "${action_path}/skills/${skill}" "${skills_dir}/${skill}"
    elif [[ -n "${extra_skills_dir}" && -d "${extra_skills_dir}/${skill}" ]]; then
      cp -R "${extra_skills_dir}/${skill}" "${skills_dir}/${skill}"
    else
      oa_warn "Requested skill '${skill}' was not found in bundled or extra skills directories."
    fi
  done < <(jq -r '.skills[]? // empty' "${route_file}")

  # Copy any additional skills supplied by the caller's extra-skills-dir.
  if [[ -n "${extra_skills_dir}" && -d "${extra_skills_dir}" ]]; then
    local extra_skill_path extra_name
    for extra_skill_path in "${extra_skills_dir}"/*; do
      [[ -d "${extra_skill_path}" && -f "${extra_skill_path}/SKILL.md" ]] || continue
      extra_name="$(basename -- "${extra_skill_path}")"
      if [[ ! -d "${skills_dir}/${extra_name}" ]]; then
        cp -R "${extra_skill_path}" "${skills_dir}/${extra_name}"
      fi
    done
  fi

  # Copy bundled agents, then overlay optional caller agents.
  if [[ -d "${action_path}/agents" ]]; then
    cp -R "${action_path}/agents/." "${agents_dir}/"
  fi
  if [[ -n "${extra_agents_dir}" && -d "${extra_agents_dir}" ]]; then
    cp -R "${extra_agents_dir}/." "${agents_dir}/"
  fi

  # Reject symlinks anywhere inside the isolated skills/agents trees.
  if [[ -n "$(find "${skills_dir}" "${agents_dir}" -type l -print -quit)" ]]; then
    oa_error "Isolated skills or agents directory contains symlinks; aborting."
    return 1
  fi

  # Generate a strict review-mode opencode.jsonc.
  local bash_perm="allow"
  if [[ "${allow_bash_commands}" != "true" ]]; then
    bash_perm="deny"
  fi

  local base_config
  base_config="$(jq -n \
    --arg skills_dir "${skills_dir}" \
    --arg bash_perm "${bash_perm}" \
    '{
      "$schema": "https://opencode.ai/config.json",
      "skills": [$skills_dir],
      "permission": {
        "edit": "deny",
        "write": "deny",
        "external_directory": {
          "*": "deny",
          ($skills_dir + "/**"): "allow"
        },
        "bash": (if $bash_perm == "deny" then "deny" else {
          "*": "allow",
          "git push*": "deny",
          "git commit*": "deny",
          "gh pr merge*": "deny",
          "gh repo delete*": "deny",
          "rm -rf /*": "deny",
          "curl *": "deny",
          "wget *": "deny"
        } end)
      }
    }')"

  # Merge optional caller provider/config JSON while keeping review-mode write/edit denials intact.
  if [[ -n "${custom_config_file}" && -f "${custom_config_file}" ]]; then
    base_config="$(jq -n \
      --argjson base "${base_config}" \
      --slurpfile custom "${custom_config_file}" \
      '($custom[0] // {}) * $base | .skills = (((($custom[0].skills // []) + $base.skills)) | unique)')"
  fi

  printf '%s\n' "${base_config}" >"${config_dir}/opencode.json"
  printf '%s\n' "${config_dir}/opencode.json"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  iso_home="${ISOLATED_HOME:-$(mktemp -d "${RUNNER_TEMP:-/tmp}/opencode-home.XXXXXXXX")}"
  cfg_path="$(oa_prepare_isolated_home \
    "${ACTION_PATH:?ACTION_PATH required}" \
    "${ROUTE_FILE:?ROUTE_FILE required}" \
    "${iso_home}" \
    "${EXTRA_SKILLS_DIR:-}" \
    "${EXTRA_AGENTS_DIR:-}" \
    "${CUSTOM_CONFIG_FILE:-}" \
    "${ALLOW_BASH:-true}")"
  oa_set_output "isolated-home" "${iso_home}"
  oa_set_output "config-file" "${cfg_path}"
fi
