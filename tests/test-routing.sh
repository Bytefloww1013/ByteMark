#!/usr/bin/env bash
# Tests for scripts/route-pr.sh: workflow routing, door labels, trust guards, model fallback, and re-review modes.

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

make_event() {
  local out="$1" title="$2" labels_json="$3" draft="${4:-false}" fork="${5:-false}" assoc="${6:-OWNER}" sha="${7:-aaaa1111}"
  local head_repo="Bytefloww1013/demo"
  [[ "${fork}" == "true" ]] && head_repo="stranger/demo"
  jq -n \
    --arg title "${title}" \
    --argjson labels "${labels_json}" \
    --argjson draft "${draft}" \
    --arg head_repo "${head_repo}" \
    --arg assoc "${assoc}" \
    --arg sha "${sha}" \
    '{
      action: "opened",
      repository: { full_name: "Bytefloww1013/demo" },
      pull_request: {
        number: 42,
        title: $title,
        draft: $draft,
        author_association: $assoc,
        additions: 40,
        deletions: 10,
        changed_files: 3,
        user: { type: "User" },
        labels: ($labels | map({name: .})),
        base: { ref: "main" },
        head: { sha: $sha, repo: { full_name: $head_repo } }
      }
    }' >"${out}"
}

export OA_PRIOR_REVIEWS_FILE="${TMP}/prior.json"
export OA_LINKED_ISSUES_FILE="${TMP}/issues.json"
echo '[]' >"${OA_PRIOR_REVIEWS_FILE}"
echo '[]' >"${OA_LINKED_ISSUES_FILE}"

# 1. Docs issue label -> docs workflow only, no architecture-review, light model tier.
make_event "${TMP}/ev-docs.json" "update readme" '[]'
cat >"${OA_LINKED_ISSUES_FILE}" <<'EOF'
[{"number": 10, "title": "Update setup guide", "labels": ["docs"]}]
EOF
out="$(
  ANTHROPIC_API_KEY="test-key" OPENCODE_API_KEY="oc-key" \
    bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-docs.json" "${TMP}"
)"
assert_eq "false" "$(jq -r '.skip' <<<"${out}")" "docs skip"
assert_eq "docs" "$(jq -r '.primary_workflow' <<<"${out}")" "docs primary workflow"
assert_eq "docs-reviewer" "$(jq -r '.agent' <<<"${out}")" "docs agent"
assert_eq "light" "$(jq -r '.model_tier' <<<"${out}")" "docs model tier"
assert_eq "false" "$(jq -r '.skills | index("architecture-review") != null' <<<"${out}")" "docs excludes architecture-review"
assert_eq "true" "$(jq -r '.skills | index("docs-drift-review") != null' <<<"${out}")" "docs includes docs-drift-review"
assert_eq "true" "$(jq -r '.skills | index("merge-risk") != null' <<<"${out}")" "docs includes merge-risk"

# 2. one-way-door + feature -> critical tier + architecture overlaid on feature.
make_event "${TMP}/ev-owd.json" "feat(db): new ledger table" '[]'
cat >"${OA_LINKED_ISSUES_FILE}" <<'EOF'
[{"number": 11, "title": "Ledger schema", "labels": ["feature", "one-way-door"]}]
EOF
out="$(
  ANTHROPIC_API_KEY="test-key" OPENCODE_API_KEY="oc-key" \
    bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-owd.json" "${TMP}"
)"
assert_eq "one-way-door" "$(jq -r '.door' <<<"${out}")" "owd door"
assert_eq "architecture" "$(jq -r '.primary_workflow' <<<"${out}")" "owd primary workflow"
assert_eq "critical" "$(jq -r '.model_tier' <<<"${out}")" "owd model tier"
assert_eq "true" "$(jq -r '.skills | index("architecture-review") != null' <<<"${out}")" "owd has architecture-review"
assert_eq "true" "$(jq -r '.skills | index("feature-review") != null' <<<"${out}")" "owd has feature-review"
assert_eq "true" "$(jq -r '.skills | index("blast-radius") != null' <<<"${out}")" "owd has blast-radius"

# 3. two-way-door + bug -> default tier, bug workflow, door=two-way-door.
make_event "${TMP}/ev-twd.json" "fix: handle empty input" '[]'
cat >"${OA_LINKED_ISSUES_FILE}" <<'EOF'
[{"number": 12, "title": "Fix parser crash", "labels": ["bug", "two-way-door"]}]
EOF
out="$(
  OPENCODE_API_KEY="oc-key" \
    bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-twd.json" "${TMP}"
)"
assert_eq "two-way-door" "$(jq -r '.door' <<<"${out}")" "twd door"
assert_eq "bug" "$(jq -r '.primary_workflow' <<<"${out}")" "twd primary workflow"
assert_eq "bug-reviewer" "$(jq -r '.agent' <<<"${out}")" "twd agent"
assert_eq "default" "$(jq -r '.model_tier' <<<"${out}")" "twd model tier"
# Without ANTHROPIC_API_KEY, model_chain should skip Anthropic and start with opencode fallback.
assert_eq "opencode-go/muse-spark-1.3-contributor#xhigh" "$(jq -r '.model_chain[0]' <<<"${out}")" "fallback without anthropic key"
# The #variant (reasoning effort) suffix must survive credential filtering unchanged.
assert_eq "opencode-go/muse-spark-1.3-contributor#xhigh,opencode/deepseek-v4.1-flash-free#max" \
  "$(jq -r '.model_chain | join(",")' <<<"${out}")" "default chain keeps variants"

# 4. Performance and refactor title fallback + unlabeled default fallback.
echo '[]' >"${OA_LINKED_ISSUES_FILE}"
make_event "${TMP}/ev-perf.json" "perf(cache): avoid quadratic scan" '[]'
out="$(OPENCODE_API_KEY="oc-key" bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-perf.json" "${TMP}")"
assert_eq "performance" "$(jq -r '.primary_workflow' <<<"${out}")" "perf title route"

make_event "${TMP}/ev-ref.json" "refactor: simplify token parser" '[]'
out="$(OPENCODE_API_KEY="oc-key" bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-ref.json" "${TMP}")"
assert_eq "refactor" "$(jq -r '.primary_workflow' <<<"${out}")" "refactor title route"

make_event "${TMP}/ev-def.json" "chore: bump action versions" '[]'
out="$(OPENCODE_API_KEY="oc-key" bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-def.json" "${TMP}")"
assert_eq "default" "$(jq -r '.primary_workflow' <<<"${out}")" "default fallback route"

# 5. Trust & draft guards.
make_event "${TMP}/ev-fork.json" "feat: external" '[]' false true NONE
out="$(OPENCODE_API_KEY="oc-key" bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-fork.json" "${TMP}")"
assert_eq "true" "$(jq -r '.skip' <<<"${out}")" "fork skipped"

make_event "${TMP}/ev-draft.json" "feat: wip" '[]' true false OWNER
out="$(OPENCODE_API_KEY="oc-key" bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-draft.json" "${TMP}")"
assert_eq "true" "$(jq -r '.skip' <<<"${out}")" "draft skipped"

# 6. Severity-driven re-review modes.
make_event "${TMP}/ev-re.json" "feat: api change" '["feature"]' false false OWNER "bbbb2222"

cat >"${OA_PRIOR_REVIEWS_FILE}" <<'EOF'
["Review body\n<!-- bytemark-state: {\"reviewed_sha\":\"aaaa1111\",\"merge_risk\":4,\"max_severity\":\"high\",\"open_findings\":[{\"id\":\"F1\",\"severity\":\"high\",\"file\":\"src/a.ts\",\"line\":10,\"title\":\"bug\"}]} -->"]
EOF
out="$(OPENCODE_API_KEY="oc-key" bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-re.json" "${TMP}")"
assert_eq "full-rereview" "$(jq -r '.review_mode' <<<"${out}")" "risk 4 triggers full-rereview"

# Legacy opencode-action-state comments remain backward-compatible during migration.
cat >"${OA_PRIOR_REVIEWS_FILE}" <<'EOF'
["Review body\n<!-- opencode-action-state: {\"reviewed_sha\":\"aaaa1111\",\"merge_risk\":3,\"max_severity\":\"medium\",\"open_findings\":[]} -->"]
EOF
out="$(OPENCODE_API_KEY="oc-key" bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-re.json" "${TMP}")"
assert_eq "delta-rereview" "$(jq -r '.review_mode' <<<"${out}")" "legacy state risk 3 triggers delta-rereview"

cat >"${OA_PRIOR_REVIEWS_FILE}" <<'EOF'
["Review body\n<!-- bytemark-state: {\"reviewed_sha\":\"aaaa1111\",\"merge_risk\":1,\"max_severity\":\"none\",\"open_findings\":[]} -->"]
EOF
out="$(OPENCODE_API_KEY="oc-key" bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-re.json" "${TMP}")"
assert_eq "quick-rereview" "$(jq -r '.review_mode' <<<"${out}")" "risk 1 triggers quick-rereview"
assert_eq "light" "$(jq -r '.model_tier' <<<"${out}")" "quick-rereview downgrades default to light"

# Same SHA skips duplicate review.
make_event "${TMP}/ev-same.json" "feat: api change" '["feature"]' false false OWNER "aaaa1111"
out="$(OPENCODE_API_KEY="oc-key" bash -c 'source "$1/scripts/route-pr.sh"; oa_route_pr "$2" "$1" "$3"' _ "${ROOT}" "${TMP}/ev-same.json" "${TMP}")"
assert_eq "true" "$(jq -r '.skip' <<<"${out}")" "same sha skipped"
assert_eq "skip-same-sha" "$(jq -r '.review_mode' <<<"${out}")" "same sha mode"
