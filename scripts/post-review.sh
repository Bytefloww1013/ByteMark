#!/usr/bin/env bash
# Format and publish the PR review with Merge Risk (1-5), Blast Radius proof,
# hidden re-review state block, commit status update, and GitHub Step Summary.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/lib.sh
source "${SCRIPT_DIR}/lib.sh"

oa_risk_label() {
  case "${1:-3}" in
    1) printf '1/5 (Trivial)\n' ;;
    2) printf '2/5 (Low)\n' ;;
    3) printf '3/5 (Moderate)\n' ;;
    4) printf '4/5 (High)\n' ;;
    5) printf '5/5 (Critical)\n' ;;
    *) printf '%s/5\n' "${1:-?}" ;;
  esac
}

# Build the hidden state comment JSON stored inside the PR review body for follow-up re-reviews.
oa_build_state_json() {
  local route_file="${1:?route_file required}"
  local result_file="${2:?result_file required}"
  local model_used="${3:-unknown}"

  jq -nc \
    --slurpfile route "${route_file}" \
    --slurpfile res "${result_file}" \
    --arg model "${model_used}" \
    '
    ($route[0]) as $rt |
    ($res[0]) as $r |
    {
      version: 1,
      reviewed_sha: $rt.head_sha,
      workflow: $rt.primary_workflow,
      matched_workflows: $rt.matched_workflows,
      door: $rt.door,
      review_mode: $rt.review_mode,
      model: $model,
      merge_risk: $r.merge_risk,
      max_severity: $r.max_severity,
      verdict: $r.verdict,
      blast_radius_proven: ($r.blast_radius.proven == true),
      open_findings: [
        ($r.findings // [])[]
        | {
            id: (.id // ""),
            severity: (.severity // "low"),
            file: (.file // ""),
            line: (.line // 0),
            title: (.title // "")
          }
      ]
    }
    '
}

# Render the final PR review markdown document.
oa_render_review_markdown() {
  local route_file="${1:?route_file required}"
  local result_file="${2:?result_file required}"
  local body_file="${3:?body_file required}"
  local model_used="${4:-unknown}"

  local risk risk_label verdict max_sev workflow matched door mode br_reach br_step br_proven br_fact
  risk="$(jq -r '.merge_risk' "${result_file}")"
  risk_label="$(oa_risk_label "${risk}")"
  verdict="$(jq -r '.verdict' "${result_file}")"
  max_sev="$(jq -r '.max_severity' "${result_file}")"
  workflow="$(jq -r '.primary_workflow' "${route_file}")"
  matched="$(jq -r '.matched_workflows | join(", ")' "${route_file}")"
  door="$(jq -r '.door' "${route_file}")"
  mode="$(jq -r '.review_mode' "${route_file}")"
  br_reach="$(jq -r '.blast_radius.reach // "unknown"' "${result_file}")"
  br_step="$(jq -r '.blast_radius.proof_step // 1' "${result_file}")"
  br_proven="$(jq -r 'if .blast_radius.proven then "proven" else "unproven" end' "${result_file}")"
  br_fact="$(jq -r '.blast_radius.safety_fact // "unproven"' "${result_file}")"

  local guardrail_block=""
  guardrail_block="$(jq -r 'if (.guardrail_notes | length) > 0 then "\n**Risk guardrails applied:**\n" + (.guardrail_notes | map("- " + .) | join("\n")) + "\n" else "" end' "${result_file}")"

  local state_json
  state_json="$(oa_build_state_json "${route_file}" "${result_file}" "${model_used}")"

  cat <<EOF
## OpenCode PR Review: Merge Risk ${risk_label}

| Field | Value |
| --- | --- |
| **Merge Risk** | **${risk_label}** |
| **Verdict** | \`${verdict}\` (max severity: \`${max_sev}\`) |
| **Workflow** | \`${workflow}\` (matched: \`${matched}\`) |
| **Door** | \`${door}\` |
| **Review mode** | \`${mode}\` |
| **Blast Radius** | reach: \`${br_reach}\`, safety fact: ${br_proven} (step ${br_step}/5) |
| **Model** | \`${model_used}\` |

**Safety fact:** ${br_fact}
${guardrail_block}
---

$(cat "${body_file}")

<!-- opencode-action-state: ${state_json} -->
EOF
}

oa_determine_review_event() {
  local merge_risk="${1:?merge_risk required}"
  local fail_on_risk="${2:-4}"
  local event_mode="${3:-auto}"

  case "${event_mode}" in
    comment)
      printf 'COMMENT\n'
      ;;
    auto)
      if ((merge_risk >= fail_on_risk)); then
        printf 'REQUEST_CHANGES\n'
      else
        printf 'COMMENT\n'
      fi
      ;;
    approve-clean)
      if ((merge_risk >= fail_on_risk)); then
        printf 'REQUEST_CHANGES\n'
      elif ((merge_risk <= 2)); then
        printf 'APPROVE\n'
      else
        printf 'COMMENT\n'
      fi
      ;;
    *)
      printf 'COMMENT\n'
      ;;
  esac
}

oa_post_review() {
  local route_file="${1:?route_file required}"
  local result_file="${2:?result_file required}"
  local body_file="${3:?body_file required}"
  local model_used="${4:-unknown}"
  local fail_on_risk="${5:-4}"
  local status_context="${6:-opencode/review}"
  local review_event_mode="${7:-auto}"
  local post_pr_review="${8:-true}"
  local fail_job_on_risk="${9:-true}"

  oa_require_cmd jq

  local repo pr_number head_sha merge_risk max_sev verdict
  repo="$(jq -r '.repository' "${route_file}")"
  pr_number="$(jq -r '.pr_number' "${route_file}")"
  head_sha="$(jq -r '.head_sha' "${route_file}")"
  merge_risk="$(jq -r '.merge_risk' "${result_file}")"
  max_sev="$(jq -r '.max_severity' "${result_file}")"
  verdict="$(jq -r '.verdict' "${result_file}")"

  local rendered_file="${RUNNER_TEMP:-/tmp}/opencode-review-final.md"
  oa_render_review_markdown "${route_file}" "${result_file}" "${body_file}" "${model_used}" >"${rendered_file}"

  local review_event review_url=""
  review_event="$(oa_determine_review_event "${merge_risk}" "${fail_on_risk}" "${review_event_mode}")"

  if [[ "${post_pr_review}" == "true" ]]; then
    if [[ "${OA_DRY_RUN:-false}" == "true" ]]; then
      printf '[dry-run] post PR review (%s) to %s#%s\n' "${review_event}" "${repo}" "${pr_number}" >&2
      review_url="https://github.com/${repo}/pull/${pr_number}#dry-run"
    else
      local payload response
      payload="$(jq -nc \
        --arg commit "${head_sha}" \
        --arg event "${review_event}" \
        --rawfile body "${rendered_file}" \
        '{commit_id: $commit, event: $event, body: $body}')"

      # GitHub rejects REQUEST_CHANGES / APPROVE when the token actor is the PR author; fall back to COMMENT cleanly.
      if ! response="$(GH_TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:-}}" gh api --method POST \
        "repos/${repo}/pulls/${pr_number}/reviews" --input - <<<"${payload}" 2>/dev/null)"; then
        if [[ "${review_event}" != "COMMENT" ]]; then
          oa_warn "GitHub rejected review event '${review_event}'; retrying as COMMENT."
          payload="$(jq -nc \
            --arg commit "${head_sha}" \
            --arg event "COMMENT" \
            --rawfile body "${rendered_file}" \
            '{commit_id: $commit, event: $event, body: $body}')"
          response="$(GH_TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:-}}" gh api --method POST \
            "repos/${repo}/pulls/${pr_number}/reviews" --input - <<<"${payload}")"
        else
          oa_error "Failed to publish PR review to ${repo}#${pr_number}."
          return 1
        fi
      fi
      review_url="$(jq -r '.html_url // ""' <<<"${response}")"
    fi
  fi

  local status_state="success"
  local risk_label
  risk_label="$(oa_risk_label "${merge_risk}")"
  local status_desc="Merge Risk ${risk_label} (${verdict}, max severity: ${max_sev})"
  if ((merge_risk >= fail_on_risk)); then
    status_state="failure"
  fi

  oa_set_commit_status "${status_state}" "${status_desc}" "${status_context}" "${review_url}" "${head_sha}" "${repo}"

  oa_set_output "merge-risk" "${merge_risk}"
  oa_set_output "max-severity" "${max_sev}"
  oa_set_output "verdict" "${verdict}"
  oa_set_output "review-event" "${review_event}"
  oa_set_output "review-url" "${review_url}"
  oa_set_output "rendered-review-file" "${rendered_file}"

  if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    {
      printf '### OpenCode PR Review result\n\n'
      printf -- '- **Merge Risk:** %s\n' "${risk_label}"
      printf -- '- **Verdict:** `%s` (max severity: `%s`)\n' "${verdict}" "${max_sev}"
      printf -- '- **Model used:** `%s`\n' "${model_used}"
      printf -- '- **Status (%s):** `%s`\n' "${status_context}" "${status_state}"
      [[ -n "${review_url}" ]] && printf -- '- **Review:** %s\n' "${review_url}"
      printf '\n'
    } >>"${GITHUB_STEP_SUMMARY}"
  fi

  if [[ "${fail_job_on_risk}" == "true" ]] && ((merge_risk >= fail_on_risk)); then
    oa_error "Merge Risk ${merge_risk}/5 meets or exceeds fail-on-risk threshold (${fail_on_risk})."
    return 1
  fi
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  oa_post_review \
    "${ROUTE_FILE:?ROUTE_FILE required}" \
    "${RESULT_FILE:?RESULT_FILE required}" \
    "${REVIEW_BODY_FILE:?REVIEW_BODY_FILE required}" \
    "${MODEL_USED:-unknown}" \
    "${FAIL_ON_RISK:-4}" \
    "${STATUS_CONTEXT:-opencode/review}" \
    "${REVIEW_EVENT_MODE:-auto}" \
    "${POST_PR_REVIEW:-true}" \
    "${FAIL_JOB_ON_RISK:-true}"
fi
