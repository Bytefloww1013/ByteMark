#!/usr/bin/env bash
# Route a pull request to the right workflow(s), skills, agent, model chain, and re-review mode.
# Reads linked closing issues (via GraphQL), PR labels, Conventional Commit title type,
# one-way-door / two-way-door labels, diff size, and any prior bytemark-state comment.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/lib.sh
source "${SCRIPT_DIR}/lib.sh"

# Extract the latest <!-- bytemark-state: {...} --> (or legacy opencode-action-state) JSON object from comment/review bodies.
oa_extract_prior_state() {
  local bodies_json="${1:-[]}"
  jq -r '.[] // empty' <<<"${bodies_json}" | awk '
    {
      line = $0
      while (match(line, /<!-- (bytemark|opencode-action)-state: \{.*\} -->/)) {
        token = substr(line, RSTART, RLENGTH)
        sub(/^<!-- (bytemark|opencode-action)-state: /, "", token)
        sub(/ -->$/, "", token)
        last = token
        line = substr(line, RSTART + RLENGTH)
      }
    }
    END {
      if (last != "") print last
    }
  ' | jq -c 'if type == "object" then . else empty end' 2>/dev/null || true
}

# Fetch linked closing issues and their labels via GitHub GraphQL (or read OA_LINKED_ISSUES_FILE in tests).
oa_fetch_linked_issues() {
  local repo="${1:?repo required}"
  local pr_number="${2:?pr_number required}"

  if [[ -n "${OA_LINKED_ISSUES_FILE:-}" && -f "${OA_LINKED_ISSUES_FILE}" ]]; then
    cat "${OA_LINKED_ISSUES_FILE}"
    return 0
  fi

  local owner="${repo%%/*}"
  local name="${repo#*/}"
  local query=""
  IFS= read -r -d '' query <<'GRAPHQL' || true
    query($owner: String!, $name: String!, $number: Int!) {
      repository(owner: $owner, name: $name) {
        pullRequest(number: $number) {
          closingIssuesReferences(first: 20) {
            nodes {
              number
              title
              body
              labels(first: 50) { nodes { name } }
            }
          }
        }
      }
    }
GRAPHQL
  local raw
  raw="$(GH_TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:-}}" gh api graphql \
    -f "query=${query}" \
    -F "owner=${owner}" \
    -F "name=${name}" \
    -F "number=${pr_number}" 2>/dev/null)" || {
    oa_warn "Could not query closingIssuesReferences for ${repo}#${pr_number}; continuing with PR labels only."
    printf '[]\n'
    return 0
  }

  jq -c '[
    (.data.repository.pullRequest.closingIssuesReferences.nodes // [])[]
    | {
        number: .number,
        title: (.title // ""),
        body: ((.body // "") | gsub("\r"; "") | .[0:1500]),
        labels: [(.labels.nodes // [])[].name]
      }
  ]' <<<"${raw}"
}

# Fetch prior PR review bodies and issue comment bodies (or read OA_PRIOR_REVIEWS_FILE in tests).
oa_fetch_prior_bodies() {
  local repo="${1:?repo required}"
  local pr_number="${2:?pr_number required}"

  if [[ -n "${OA_PRIOR_REVIEWS_FILE:-}" && -f "${OA_PRIOR_REVIEWS_FILE}" ]]; then
    cat "${OA_PRIOR_REVIEWS_FILE}"
    return 0
  fi

  local reviews="[]"
  local comments="[]"
  reviews="$(GH_TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:-}}" gh api --paginate \
    "repos/${repo}/pulls/${pr_number}/reviews" --jq '[.[].body // ""]' 2>/dev/null | jq -cs 'add // []')" || reviews="[]"
  comments="$(GH_TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:-}}" gh api --paginate \
    "repos/${repo}/issues/${pr_number}/comments" --jq '[.[].body // ""]' 2>/dev/null | jq -cs 'add // []')" || comments="[]"

  jq -nc --argjson r "${reviews}" --argjson c "${comments}" '$r + $c'
}

# Check whether this PR should be skipped for trust or draft reasons.
oa_check_skip_reason() {
  local event_json="${1:?event_json required}"
  local review_drafts="${2:-false}"
  local allow_untrusted="${3:-false}"
  local allow_bots="${4:-false}"

  jq -r \
    --arg review_drafts "${review_drafts}" \
    --arg allow_untrusted "${allow_untrusted}" \
    --arg allow_bots "${allow_bots}" \
    '
    .pull_request as $pr |
    .repository.full_name as $base_repo |
    ($pr.head.repo.full_name // "") as $head_repo |
    if ($pr.draft == true and $review_drafts != "true") then
      "draft PR"
    elif ($head_repo == "" or $head_repo != $base_repo) then
      "PR from a fork: GitHub Actions withholds secrets and untrusted fork code is not executed"
    elif (($pr.user.type // "") == "Bot" and $allow_bots != "true") then
      "PR opened by a bot"
    elif ($allow_untrusted != "true" and ((["OWNER", "MEMBER", "COLLABORATOR"] | index($pr.author_association // "")) == null)) then
      "author association \($pr.author_association // "NONE") is not trusted"
    else
      ""
    end
    ' <<<"${event_json}"
}

# Build the ordered model fallback chain filtered by available credentials.
oa_build_model_chain() {
  local tier="${1:?tier required}"
  local primary_override="${2:-}"
  local default_model="${3:-}"
  local critical_model="${4:-}"
  local light_model="${5:-}"
  local default_fallback="${6:-}"
  local critical_fallback="${7:-}"
  local last_fallback="${8:-}"

  local -a candidates=()
  if [[ -n "${primary_override}" ]]; then
    candidates+=("${primary_override}")
  fi

  case "${tier}" in
    critical)
      [[ -n "${critical_model}" ]] && candidates+=("${critical_model}")
      [[ -n "${critical_fallback}" ]] && candidates+=("${critical_fallback}")
      [[ -n "${default_fallback}" ]] && candidates+=("${default_fallback}")
      [[ -n "${last_fallback}" ]] && candidates+=("${last_fallback}")
      ;;
    light)
      [[ -n "${light_model}" ]] && candidates+=("${light_model}")
      [[ -n "${default_fallback}" ]] && candidates+=("${default_fallback}")
      [[ -n "${default_model}" ]] && candidates+=("${default_model}")
      [[ -n "${last_fallback}" ]] && candidates+=("${last_fallback}")
      ;;
    default | *)
      [[ -n "${default_model}" ]] && candidates+=("${default_model}")
      [[ -n "${default_fallback}" ]] && candidates+=("${default_fallback}")
      [[ -n "${last_fallback}" ]] && candidates+=("${last_fallback}")
      ;;
  esac

  local -a filtered=()
  local seen=","
  local m
  for m in "${candidates[@]}"; do
    [[ -n "${m}" ]] || continue
    [[ "${seen}" == *",${m},"* ]] && continue
    if oa_model_has_credentials "${m}"; then
      filtered+=("${m}")
      seen+="${m},"
    fi
  done

  if ((${#filtered[@]} == 0)); then
    printf '[]\n'
    return 0
  fi
  printf '%s\n' "${filtered[@]}" | jq -R . | jq -cs .
}

# Load all workflow JSON definitions from the bundled workflows directory plus optional repo override.
oa_load_workflows() {
  local action_path="${1:?action_path required}"
  local repo_override_file="${2:-}"

  local wf_dir="${action_path}/workflows"
  local bundled
  bundled="$(jq -cs 'map({(.name): .}) | add // {}' "${wf_dir}"/*.json)"

  if [[ -n "${repo_override_file}" && -f "${repo_override_file}" ]]; then
    if jq -e '.workflows | type == "object"' "${repo_override_file}" >/dev/null 2>&1; then
      local override_wfs
      override_wfs="$(jq -c '.workflows' "${repo_override_file}")"
      bundled="$(jq -nc --argjson base "${bundled}" --argjson ov "${override_wfs}" '
        reduce ($ov | keys_unsorted[]) as $k ($base; .[$k] = ((.[$k] // {}) * $ov[$k]))
      ')"
    fi
  fi

  printf '%s\n' "${bundled}"
}

oa_route_pr() {
  local event_file="${1:?event_file required}"
  local action_path="${2:?action_path required}"
  local repo_root="${3:-.}"

  oa_require_cmd jq

  local event_json
  event_json="$(cat "${event_file}")"

  local skip_reason
  skip_reason="$(oa_check_skip_reason "${event_json}" "${REVIEW_DRAFTS:-false}" "${ALLOW_UNTRUSTED:-false}" "${ALLOW_BOTS:-false}")"
  if [[ -n "${skip_reason}" ]]; then
    jq -nc --arg reason "${skip_reason}" '{
      skip: true,
      skip_reason: $reason,
      door: "unspecified",
      primary_workflow: "none",
      matched_workflows: [],
      agent: "",
      skills: [],
      model_tier: "none",
      model_chain: [],
      review_mode: "skip",
      prior_state: null
    }'
    return 0
  fi

  local repo pr_number pr_title pr_head_sha pr_base_ref additions deletions changed_files event_action
  repo="$(jq -r '.repository.full_name' <<<"${event_json}")"
  pr_number="$(jq -r '.pull_request.number' <<<"${event_json}")"
  pr_title="$(jq -r '.pull_request.title // ""' <<<"${event_json}")"
  pr_head_sha="$(jq -r '.pull_request.head.sha // ""' <<<"${event_json}")"
  pr_base_ref="$(jq -r '.pull_request.base.ref // "main"' <<<"${event_json}")"
  additions="$(jq -r '.pull_request.additions // 0' <<<"${event_json}")"
  deletions="$(jq -r '.pull_request.deletions // 0' <<<"${event_json}")"
  changed_files="$(jq -r '.pull_request.changed_files // 0' <<<"${event_json}")"
  event_action="$(jq -r '.action // "opened"' <<<"${event_json}")"

  local diff_lines=$((additions + deletions))
  local large_lines="${LARGE_DIFF_LINES:-500}"
  local large_files="${LARGE_DIFF_FILES:-20}"
  local large_diff=false
  if ((diff_lines > large_lines || changed_files > large_files)); then
    large_diff=true
  fi

  local title_type
  title_type="$(oa_title_commit_type "${pr_title}")"

  local linked_issues_json
  linked_issues_json="$(oa_fetch_linked_issues "${repo}" "${pr_number}")"

  local pr_labels_json all_labels_json
  pr_labels_json="$(jq -c '[(.pull_request.labels // [])[].name]' <<<"${event_json}")"
  all_labels_json="$(jq -nc \
    --argjson pr "${pr_labels_json}" \
    --argjson issues "${linked_issues_json}" \
    '($pr + [$issues[].labels[]]) | map(ascii_downcase) | unique')"

  # Determine door classification: one-way-door always overrides two-way-door.
  local door="unspecified"
  if jq -e 'index("one-way-door") != null' <<<"${all_labels_json}" >/dev/null; then
    door="one-way-door"
  elif jq -e 'index("two-way-door") != null' <<<"${all_labels_json}" >/dev/null; then
    door="two-way-door"
  fi

  # Optional repo-level config override (safe because untrusted forks were already skipped above).
  local repo_override=""
  if [[ "${ALLOW_REPO_CONFIG:-true}" == "true" ]]; then
    local rel_cfg="${REPO_CONFIG_PATH:-.github/bytemark.json}"
    if [[ -f "${repo_root}/${rel_cfg}" ]]; then
      repo_override="${repo_root}/${rel_cfg}"
    fi
  fi

  local workflows_json
  workflows_json="$(oa_load_workflows "${action_path}" "${repo_override}")"

  # Match workflows from labels first, then title type, then forced input workflow, else default.
  local forced_workflow="${WORKFLOW_OVERRIDE:-}"
  local routing
  routing="$(jq -nc \
    --argjson wfs "${workflows_json}" \
    --argjson labels "${all_labels_json}" \
    --arg title_type "${title_type}" \
    --arg door "${door}" \
    --arg forced "${forced_workflow}" \
    --argjson large_diff "${large_diff}" \
    '
    def wf_matches($wf):
      (($wf.labels // []) | map(ascii_downcase) | any(. as $l | ($labels | index($l)) != null))
      or
      (($wf.title_types // []) | map(ascii_downcase) | any(. == $title_type and $title_type != ""));

    ($wfs | to_entries | map(.value) | sort_by(-(.priority // 0))) as $sorted |

    (if $forced != "" and ($wfs[$forced] != null) then
      [$wfs[$forced]]
     else
      [$sorted[] | select(.name != "default") | select(wf_matches(.))]
     end) as $direct_matches |

    # one-way-door always includes architecture scrutiny even if another workflow matched first.
    (if $door == "one-way-door" and ($wfs.architecture != null) and (($direct_matches | map(.name) | index("architecture")) == null) then
      ([$wfs.architecture] + $direct_matches)
     else
      $direct_matches
     end) as $matches_raw |

    (if ($matches_raw | length) == 0 then [$wfs.default] else ($matches_raw | sort_by(-(.priority // 0))) end) as $matched |

    ($matched[0]) as $primary |
    ([$matched[].skills[]] + ["merge-risk"] | unique) as $skills |
    (if $door == "one-way-door" then
      "critical"
     elif ($matched | any(.model_tier == "critical")) then
      "critical"
     elif ($matched | length == 1 and $primary.model_tier == "light" and ($large_diff | not)) then
      "light"
     elif ($matched | any(.model_tier == "default")) or $large_diff then
      "default"
     else
      ($primary.model_tier // "default")
     end) as $tier |

    {
      primary_workflow: $primary.name,
      matched_workflows: ($matched | map(.name)),
      agent: $primary.agent,
      skills: $skills,
      model_tier: $tier,
      prompt_focus: ($matched | map(.focus // empty) | join("\n"))
    }
    ')"

  # If a non-docs code workflow matched and docs reference changed files, add docs-drift-review automatically.
  local primary_wf
  primary_wf="$(jq -r '.primary_workflow' <<<"${routing}")"
  if [[ "${primary_wf}" != "docs" && -d "${repo_root}/.git" && -x "${action_path}/skills/docs-drift-review/scripts/docs-bundle.sh" ]]; then
    local doc_hits="0"
    doc_hits="$("${action_path}/skills/docs-drift-review/scripts/docs-bundle.sh" \
      --repo "${repo_root}" --base "origin/${pr_base_ref}" --count-only 2>/dev/null || echo "0")"
    if [[ "${doc_hits}" =~ ^[1-9][0-9]*$ ]]; then
      routing="$(jq -c '.skills = ((.skills + ["docs-drift-review"]) | unique)' <<<"${routing}")"
    fi
  fi

  # Add any user-requested extra skills from input.
  if [[ -n "${EXTRA_SKILLS:-}" ]]; then
    local extra_json
    extra_json="$(printf '%s' "${EXTRA_SKILLS}" | tr ',' '\n' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//' | awk 'NF' | jq -R . | jq -cs .)"
    routing="$(jq -nc --argjson r "${routing}" --argjson extra "${extra_json}" '$r | .skills = ((.skills + $extra) | unique)')"
  fi

  # Optional agent override input.
  if [[ -n "${AGENT_OVERRIDE:-}" ]]; then
    routing="$(jq -nc --argjson r "${routing}" --arg a "${AGENT_OVERRIDE}" '$r | .agent = $a')"
  fi

  # Determine prior review state and re-review mode.
  local prior_bodies_json prior_state_json
  prior_bodies_json="$(oa_fetch_prior_bodies "${repo}" "${pr_number}")"
  prior_state_json="$(oa_extract_prior_state "${prior_bodies_json}")"
  [[ -n "${prior_state_json}" ]] || prior_state_json="null"

  local review_mode="initial"
  local effective_tier
  effective_tier="$(jq -r '.model_tier' <<<"${routing}")"

  if [[ "${prior_state_json}" != "null" ]]; then
    local prior_risk prior_sev prior_sha
    prior_risk="$(jq -r '.merge_risk // 0' <<<"${prior_state_json}")"
    prior_sev="$(jq -r '.max_severity // "none" | ascii_downcase' <<<"${prior_state_json}")"
    prior_sha="$(jq -r '.reviewed_sha // ""' <<<"${prior_state_json}")"

    if [[ "${prior_sha}" == "${pr_head_sha}" && "${FORCE_REREVIEW:-false}" != "true" ]]; then
      review_mode="skip-same-sha"
    elif [[ "${door}" == "one-way-door" ]] || ((prior_risk >= 4)) || [[ "${prior_sev}" == "high" || "${prior_sev}" == "critical" ]]; then
      review_mode="full-rereview"
    elif ((prior_risk == 3)) || [[ "${prior_sev}" == "medium" ]]; then
      review_mode="delta-rereview"
    else
      if [[ "${SKIP_CLEAN_REREVIEW:-false}" == "true" ]]; then
        review_mode="skip-clean"
      else
        review_mode="quick-rereview"
        if [[ "${effective_tier}" == "default" && "${large_diff}" == "false" ]]; then
          effective_tier="light"
        fi
      fi
    fi
  fi

  local model_chain_json
  model_chain_json="$(oa_build_model_chain \
    "${effective_tier}" \
    "${MODEL_OVERRIDE:-}" \
    "${DEFAULT_MODEL:-anthropic/claude-sonnet-5-5#high}" \
    "${CRITICAL_MODEL:-anthropic/claude-opus-5-5#high}" \
    "${LIGHT_MODEL:-opencode-go/muse-ember-1.1-free#max}" \
    "${DEFAULT_FALLBACK_MODEL:-opencode-go/muse-spark-1.3-contributor#xhigh}" \
    "${CRITICAL_FALLBACK_MODEL:-opencode-go/glm-5.3#max}" \
    "${LAST_FALLBACK_MODEL:-opencode/deepseek-v4.1-flash-free#max}")"

  local skip_final=false
  local skip_final_reason=""
  if [[ "${review_mode}" == "skip-same-sha" ]]; then
    skip_final=true
    skip_final_reason="HEAD ${pr_head_sha:0:7} was already reviewed"
  elif [[ "${review_mode}" == "skip-clean" ]]; then
    skip_final=true
    skip_final_reason="prior review was low risk and skip-clean-rereview is enabled"
  fi

  jq -nc \
    --argjson skip "${skip_final}" \
    --arg skip_reason "${skip_final_reason}" \
    --arg repo "${repo}" \
    --argjson pr_number "${pr_number}" \
    --arg pr_title "${pr_title}" \
    --arg pr_head_sha "${pr_head_sha}" \
    --arg pr_base_ref "${pr_base_ref}" \
    --arg event_action "${event_action}" \
    --arg door "${door}" \
    --arg title_type "${title_type}" \
    --argjson diff_lines "${diff_lines}" \
    --argjson changed_files "${changed_files}" \
    --argjson large_diff "${large_diff}" \
    --argjson linked_issues "${linked_issues_json}" \
    --argjson labels "${all_labels_json}" \
    --argjson routing "${routing}" \
    --arg effective_tier "${effective_tier}" \
    --argjson model_chain "${model_chain_json}" \
    --arg review_mode "${review_mode}" \
    --argjson prior_state "${prior_state_json}" \
    '{
      skip: $skip,
      skip_reason: $skip_reason,
      repository: $repo,
      pr_number: $pr_number,
      pr_title: $pr_title,
      head_sha: $pr_head_sha,
      base_ref: $pr_base_ref,
      event_action: $event_action,
      door: $door,
      title_type: $title_type,
      diff_lines: $diff_lines,
      changed_files: $changed_files,
      large_diff: $large_diff,
      linked_issues: $linked_issues,
      labels: $labels,
      primary_workflow: $routing.primary_workflow,
      matched_workflows: $routing.matched_workflows,
      agent: $routing.agent,
      skills: $routing.skills,
      prompt_focus: $routing.prompt_focus,
      model_tier: $effective_tier,
      model_chain: $model_chain,
      review_mode: $review_mode,
      prior_state: $prior_state
    }'
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  route_json="$(oa_route_pr "${GITHUB_EVENT_PATH:?GITHUB_EVENT_PATH required}" "${ACTION_PATH:?ACTION_PATH required}" "${REPO_ROOT:-.}")"
  out_file="${ROUTE_OUTPUT_FILE:-${RUNNER_TEMP:-/tmp}/opencode-route.json}"
  printf '%s\n' "${route_json}" >"${out_file}"

  oa_set_output "route-file" "${out_file}"
  oa_set_output "skip" "$(jq -r '.skip' <<<"${route_json}")"
  oa_set_output "skip-reason" "$(jq -r '.skip_reason' <<<"${route_json}")"
  oa_set_output "workflow" "$(jq -r '.primary_workflow' <<<"${route_json}")"
  oa_set_output "door" "$(jq -r '.door' <<<"${route_json}")"
  oa_set_output "review-mode" "$(jq -r '.review_mode' <<<"${route_json}")"
  oa_set_output "agent" "$(jq -r '.agent' <<<"${route_json}")"
  oa_set_output "model-tier" "$(jq -r '.model_tier' <<<"${route_json}")"

  if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    {
      printf '### OpenCode Action route\n\n'
      jq -r '
        if .skip then
          "- **Skipped:** \(.skip_reason)"
        else
          "- **Workflow:** `\(.primary_workflow)` (matched: \(.matched_workflows | map("`" + . + "`") | join(", ")))\n" +
          "- **Door:** `\(.door)`\n" +
          "- **Review mode:** `\(.review_mode)`\n" +
          "- **Agent:** `\(.agent)`\n" +
          "- **Skills:** \(.skills | map("`" + . + "`") | join(", "))\n" +
          "- **Model tier:** `\(.model_tier)` (candidates: \(.model_chain | map("`" + . + "`") | join(" -> ")))"
        end
      ' <<<"${route_json}"
      printf '\n'
    } >>"${GITHUB_STEP_SUMMARY}"
  fi
fi
