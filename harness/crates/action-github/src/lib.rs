//! Action-side GitHub access behind one seam.
//!
//! This crate is outside `review-kernel` and outside the plugin crates. It owns every GitHub
//! operation the ByteMark Action performs through the `gh` CLI: GraphQL linked-issue reads,
//! paginated prior-review reads, head SHA reads, lazy viewer lookup, own-review identification,
//! review posting with its fallback ladder, head-aware event selection, dismissal of replaced
//! decisions, and commit status posting including dry-run and missing-token behavior.
//!
//! `GhCli` is the production adapter. `InMemoryGitHub` is the stateful test adapter. Neither the
//! kernel's GET-only `GitHubPrHandle` nor any plugin crate is touched.

pub mod gh;
pub mod json;
pub mod memory;
pub mod policy;
pub mod redact;
pub mod seam;
pub mod types;

pub use gh::GhCli;
pub use memory::InMemoryGitHub;
pub use seam::GitHubAccess;
pub use types::*;

/// GraphQL query for closing issues, matching the Action's `CLOSING_ISSUES_QUERY`.
pub const CLOSING_ISSUES_QUERY: &str = r#"query($owner: String!, $name: String!, $number: Int!) {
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
}"#;

/// Keys that every ByteMark review state has written.
pub const REVIEW_STATE_KEYS: [&str; 12] = [
    "version",
    "reviewed_sha",
    "workflow",
    "matched_workflows",
    "door",
    "review_mode",
    "model",
    "merge_risk",
    "max_severity",
    "verdict",
    "blast_radius_proven",
    "open_findings",
];

/// Review state events that stay in force on GitHub until replaced or dismissed.
pub const DECISION_STATES: [(&str, &str); 2] = [
    ("REQUEST_CHANGES", "CHANGES_REQUESTED"),
    ("APPROVE", "APPROVED"),
];

/// Author associations trusted enough to hold prior review state.
pub const TRUSTED_ASSOCIATIONS: [&str; 3] = ["OWNER", "MEMBER", "COLLABORATOR"];
