#!/usr/bin/env bash
# End-to-end tests for all Bash skill helper scripts in a temporary git repository.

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

# Build a miniature git repository with base branch `main` and a feature branch.
REPO="${TMP}/sample-repo"
mkdir -p "${REPO}"/{src/auth,src/api,docs/adr,docs/directives}
git -C "${REPO}" init -q -b main
git -C "${REPO}" config user.email "test@example.com"
git -C "${REPO}" config user.name "Test"

cat >"${REPO}/src/auth/token.ts" <<'EOF'
export function verifyToken(raw: string): boolean {
  return raw.startsWith("v1_")
}
EOF

cat >"${REPO}/src/api/handler.ts" <<'EOF'
import { verifyToken } from "../auth/token"

export function handleRequest(header: string) {
  return verifyToken(header)
}
EOF

cat >"${REPO}/docs/auth.md" <<'EOF'
---
sources: [src/auth/token.ts]
---
# Auth tokens

Tokens always start with `v1_` as checked in `src/auth/token.ts`.
EOF

cat >"${REPO}/docs/adr/001-tokens.md" <<'EOF'
# ADR 001: Tokens
Tokens must remain backwards-compatible across versions.
EOF

cat >"${REPO}/docs/directives/rules.md" <<'EOF'
- [judgment] Never swallow authentication errors silently.
EOF

git -C "${REPO}" add .
git -C "${REPO}" commit -q -m "chore: initial commit"

# Create a PR branch that modifies src/auth/token.ts (causing doc drift in docs/auth.md) + adds erosion & bug hotspots.
git -C "${REPO}" checkout -q -b feat/v2-tokens

cat >"${REPO}/src/auth/token.ts" <<'EOF'
// @ts-ignore temporary bypass
export async function verifyToken(raw: string): Promise<boolean> {
  try {
    return raw.startsWith("v2_")
  } catch (e) {}
  return false
}
EOF

git -C "${REPO}" add src/auth/token.ts
git -C "${REPO}" commit -q -m "feat: switch to v2 tokens"

# 1. Test docs-bundle.sh: docs/auth.md was NOT edited, yet cites src/auth/token.ts -> must be detected!
BUNDLE="$(bash "${ROOT}/skills/docs-drift-review/scripts/docs-bundle.sh" --repo "${REPO}" --base main)"
assert_eq "1" "$(jq -r '.docs | length' <<<"${BUNDLE}")" "docs-bundle finds drifted doc"
assert_eq "docs/auth.md" "$(jq -r '.docs[0].path' <<<"${BUNDLE}")" "docs-bundle path"
assert_eq "false" "$(jq -r '.docs[0].directly_edited' <<<"${BUNDLE}")" "docs-bundle indirectly affected"
assert_eq "src/auth/token.ts" "$(jq -r '.docs[0].changed_sources[0]' <<<"${BUNDLE}")" "docs-bundle changed source"
assert_eq "1" "$(bash "${ROOT}/skills/docs-drift-review/scripts/docs-bundle.sh" --repo "${REPO}" --base main --count-only)" "docs-bundle count-only"

# 2. Test quote-check.sh: keeps valid quote, drops hallucinated quote and path traversal.
cat >"${TMP}/candidates.json" <<'EOF'
[
  {
    "doc": {"file": "docs/auth.md", "line": 6, "quote": "Tokens always start with `v1_`"},
    "code": {"file": "src/auth/token.ts", "line": 4, "quote": "return raw.startsWith(\"v2_\")"},
    "why": "Doc still says v1_ while code requires v2_"
  },
  {
    "doc": {"file": "docs/auth.md", "line": 6, "quote": "This text does not exist"},
    "code": {"file": "src/auth/token.ts", "line": 4, "quote": "return raw.startsWith(\"v2_\")"},
    "why": "Hallucinated doc quote"
  },
  {
    "doc": {"file": "../outside.md", "line": 1, "quote": "escape"},
    "code": {"file": "src/auth/token.ts", "line": 4, "quote": "return raw.startsWith(\"v2_\")"},
    "why": "Traversal attempt"
  }
]
EOF
QUOTED="$(bash "${ROOT}/skills/docs-drift-review/scripts/quote-check.sh" --repo "${REPO}" "${TMP}/candidates.json" 2>"${TMP}/qc.err")"
assert_eq "1" "$(jq -r 'length' <<<"${QUOTED}")" "quote-check kept exactly 1 valid finding"
assert_eq "docs/auth.md" "$(jq -r '.[0].doc.file' <<<"${QUOTED}")" "quote-check kept right item"

# 3. Test blast-scan.sh: finds verifyToken changed and external caller in src/api/handler.ts!
BLAST="$(bash "${ROOT}/skills/blast-radius/scripts/blast-scan.sh" --repo "${REPO}" --base main)"
assert_eq "true" "$(jq -r '.contract_files | index("src/auth/token.ts") != null' <<<"${BLAST}")" "blast-scan flags auth contract file"
assert_eq "true" "$(jq -r '.changed_symbols | index("verifyToken") != null' <<<"${BLAST}")" "blast-scan finds verifyToken"
assert_eq "true" "$(jq -r '.external_references | any(.symbol == "verifyToken" and (.external_hits | any(contains("src/api/handler.ts"))))' <<<"${BLAST}")" "blast-scan finds external caller"

# 4. Test erosion-scan.sh: catches @ts-ignore, empty catch, ADR, and [judgment] rule.
EROSION="$(bash "${ROOT}/skills/architecture-review/scripts/erosion-scan.sh" --repo "${REPO}" --base main)"
assert_eq "1" "$(jq -r '.candidates.suppressions | length' <<<"${EROSION}")" "erosion-scan catches @ts-ignore"
assert_eq "1" "$(jq -r '.candidates.swallowed_errors | length' <<<"${EROSION}")" "erosion-scan catches empty catch"
assert_eq "1" "$(jq -r '.adrs | length' <<<"${EROSION}")" "erosion-scan finds ADR"
assert_eq "1" "$(jq -r '.judgment_rules | length' <<<"${EROSION}")" "erosion-scan finds judgment rule"

# 5. Test bug-hotspot-scan.sh: catches error path, async change, and missing tests.
BUGS="$(bash "${ROOT}/skills/bug-design-review/scripts/bug-hotspot-scan.sh" --repo "${REPO}" --base main)"
assert_eq "false" "$(jq -r '.tests_modified' <<<"${BUGS}")" "bug-hotspot-scan sees no tests modified"
assert_eq "true" "$(jq -r '(.hotspots.error_and_null_paths | length) > 0' <<<"${BUGS}")" "bug-hotspot-scan flags error path"
assert_eq "true" "$(jq -r '(.hotspots.concurrency_and_async | length) > 0' <<<"${BUGS}")" "bug-hotspot-scan flags async change"
