#!/usr/bin/env bash
# Tests for prepare-opencode-config.sh, run-opencode.sh (including fallback & guardrails), and post-review.sh.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf -- "${TMP}"' EXIT

assert_eq() {
  local expected="$1" actual="$2" label="$3"
  if [[ "${expected}" != "${actual}" ]]; then
    echo "ASSERT FAILED (${label}): expected '${expected}', got '${actual}'" >&2
    exit 1
  fi
}

# Build a route file for a one-way-door PR with two candidate models (tier 1 fails, tier 2 succeeds).
ROUTE_FILE="${TMP}/route.json"
cat >"${ROUTE_FILE}" <<'EOF'
{
  "skip": false,
  "skip_reason": "",
  "repository": "Bytefloww1013/demo",
  "pr_number": 7,
  "pr_title": "feat: change auth token schema",
  "head_sha": "deadbeef1234",
  "base_ref": "main",
  "event_action": "opened",
  "door": "one-way-door",
  "title_type": "feat",
  "diff_lines": 120,
  "changed_files": 4,
  "large_diff": false,
  "linked_issues": [{"number": 3, "title": "Auth token schema", "labels": ["one-way-door", "feature"]}],
  "labels": ["feature", "one-way-door"],
  "primary_workflow": "architecture",
  "matched_workflows": ["architecture", "feature"],
  "agent": "arch-reviewer",
  "skills": ["architecture-review", "blast-radius", "feature-review", "merge-risk"],
  "prompt_focus": "Check schema and reversibility.",
  "model_tier": "critical",
  "model_chain": ["anthropic/claude-opus-4-6", "opencode-go/glm-5.3"],
  "review_mode": "initial",
  "prior_state": null
}
EOF

# 1. Verify prepare-opencode-config.sh isolates skills and enforces write/edit deny.
ISO_HOME="${TMP}/iso-home"
CFG_FILE="$(bash -c 'source "$1/scripts/prepare-opencode-config.sh"; oa_prepare_isolated_home "$1" "$2" "$3"' _ "${ROOT}" "${ROUTE_FILE}" "${ISO_HOME}")"
test -f "${CFG_FILE}"
test -f "${ISO_HOME}/.config/opencode/skills/architecture-review/SKILL.md"
test -f "${ISO_HOME}/.config/opencode/skills/blast-radius/SKILL.md"
test ! -e "${ISO_HOME}/.config/opencode/skills/performance-review"
assert_eq "deny" "$(jq -r '.permission.edit' "${CFG_FILE}")" "edit denied"
assert_eq "deny" "$(jq -r '.permission.write' "${CFG_FILE}")" "write denied"

# 2. Mock opencode binary: verify GH_TOKEN is unset, fail on tier 1, succeed on tier 2 with raw merge_risk=2 + unproven blast radius.
MOCK_BIN="${TMP}/mock-opencode"
cat >"${MOCK_BIN}" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ -n "${GH_TOKEN:-}" || -n "${GITHUB_TOKEN:-}" ]]; then
  echo "LEAKED_GITHUB_TOKEN" >&2
  exit 99
fi
model=""
while (($# > 0)); do
  if [[ "$1" == "--model" ]]; then
    model="$2"; shift 2
  else
    shift
  fi
done
if [[ "${model}" == "anthropic/claude-opus-4-6" ]]; then
  echo "rate limit exceeded" >&2
  exit 1
fi
cat <<'JSONL'
{"type":"step_start","part":{"messageID":"msg_1","type":"step-start"}}
{"type":"text","part":{"messageID":"msg_1","type":"text","text":"### What changed\nUpdated auth token schema.\n\n### Findings\nNone confirmed, but safety fact was not run.\n\n```opencode-review-result\n{\"merge_risk\":2,\"max_severity\":\"none\",\"blast_radius\":{\"reach\":\"contract-or-data\",\"safety_fact\":\"Existing sessions remain valid\",\"proof_step\":2,\"proven\":false},\"risk_breakdown\":{\"blast_radius\":4,\"finding_severity\":1,\"reversibility\":4,\"verification\":3,\"scope_alignment\":1},\"findings\":[],\"resolved_findings\":[],\"cleared\":[\"Token parser\"],\"not_checked\":[\"Live DB migration\"]}\n```\n"}}
JSONL
EOF
chmod +x "${MOCK_BIN}"

RUN_OUT="${TMP}/run-out"
GH_TOKEN="secret-should-not-leak" GITHUB_TOKEN="secret-should-not-leak" \
  bash -c 'source "$1/scripts/run-opencode.sh"; oa_run_opencode_chain "$2" "$3" "$4" "$5" 5' \
  _ "${ROOT}" "${MOCK_BIN}" "${ROUTE_FILE}" "${ISO_HOME}" "${RUN_OUT}"

assert_eq "opencode-go/glm-5.3" "$(cat "${RUN_OUT}/model-used.txt")" "fallback model succeeded"
# Guardrail: one-way-door with unproven blast radius bumps raw merge_risk 2 -> 4!
assert_eq "4" "$(jq -r '.merge_risk' "${RUN_OUT}/result.json")" "one-way-door unproven floor"
assert_eq "2" "$(jq -r '.raw_merge_risk' "${RUN_OUT}/result.json")" "raw merge risk preserved"
assert_eq "1" "$(jq -r '.guardrail_notes | length' "${RUN_OUT}/result.json")" "guardrail note recorded"

# 3. Verify post-review.sh renders state comment cleanly and fails job at risk 4 >= fail-on-risk 4.
export OA_DRY_RUN="true"
export RUNNER_TEMP="${TMP}"
rc=0
bash -c 'source "$1/scripts/post-review.sh"; oa_post_review "$2" "$3" "$4" "$5" 4 "opencode/review" "auto" "true" "true"' \
  _ "${ROOT}" "${ROUTE_FILE}" "${RUN_OUT}/result.json" "${RUN_OUT}/review-body.md" "opencode-go/glm-5.3" || rc=$?
assert_eq "1" "${rc}" "post-review exits 1 when risk >= fail-on-risk"

# Round-trip test: route-pr's oa_extract_prior_state reads the hidden state block emitted by post-review.sh!
FINAL_MD="${TMP}/opencode-review-final.md"
test -f "${FINAL_MD}"
BODIES_JSON="$(jq -n --rawfile b "${FINAL_MD}" '[$b]')"
PARSED_STATE="$(bash -c 'source "$1/scripts/route-pr.sh"; oa_extract_prior_state "$2"' _ "${ROOT}" "${BODIES_JSON}")"
assert_eq "deadbeef1234" "$(jq -r '.reviewed_sha' <<<"${PARSED_STATE}")" "state round-trip sha"
assert_eq "4" "$(jq -r '.merge_risk' <<<"${PARSED_STATE}")" "state round-trip merge_risk"
assert_eq "one-way-door" "$(jq -r '.door' <<<"${PARSED_STATE}")" "state round-trip door"

# 4. Verify critical finding forces merge_risk=5 even if model emitted 2.
CRIT_JSON='{"merge_risk":2,"max_severity":"low","blast_radius":{"reach":"local","safety_fact":"ok","proof_step":4,"proven":true},"findings":[{"id":"F1","severity":"critical","file":"a.sh","line":1,"title":"RCE"}]}'
NORM_CRIT="$(bash -c 'source "$1/scripts/run-opencode.sh"; oa_validate_and_normalize_result "$2" "two-way-door"' _ "${ROOT}" "${CRIT_JSON}")"
assert_eq "5" "$(jq -r '.merge_risk' <<<"${NORM_CRIT}")" "critical finding forces risk 5"
assert_eq "critical" "$(jq -r '.max_severity' <<<"${NORM_CRIT}")" "critical severity inferred from findings"
