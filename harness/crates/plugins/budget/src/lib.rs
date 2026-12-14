//! The `budget` Guard. Enforces the turn limit (default 16), the run-time budget
//! (`settings.budget.run-time`), and an optional token limit. Performs no I/O and declares no
//! effects.

use std::time::Duration;

use plugin_api::{API_VERSION, Guard, Manifest, PlannedCall, Plugin, RunCounters, Verdict};

pub const ID: &str = "budget";

/// Default maximum provider turns per model pass.
pub const DEFAULT_MAX_TURNS: u32 = 16;

/// The required `budget` Guard.
pub struct BudgetGuard {
    manifest: Manifest,
    max_turns: u32,
    run_time_limit: Option<Duration>,
    token_limit: Option<u64>,
}

impl BudgetGuard {
    pub fn new() -> Self {
        BudgetGuard {
            manifest: Manifest::new(ID, API_VERSION, []),
            max_turns: DEFAULT_MAX_TURNS,
            run_time_limit: None,
            token_limit: None,
        }
    }

    pub fn with_max_turns(mut self, max_turns: u32) -> Self {
        self.max_turns = max_turns;
        self
    }

    pub fn with_run_time_limit(mut self, limit: Duration) -> Self {
        self.run_time_limit = Some(limit);
        self
    }

    pub fn with_token_limit(mut self, limit: u64) -> Self {
        self.token_limit = Some(limit);
        self
    }

    pub fn max_turns(&self) -> u32 {
        self.max_turns
    }
}

impl Default for BudgetGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for BudgetGuard {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Guard for BudgetGuard {
    fn gate(&self, call: &PlannedCall, counters: &RunCounters) -> Verdict {
        let time_limit = self.run_time_limit.unwrap_or(counters.run_time_limit);
        if counters.elapsed >= time_limit {
            return Verdict::refuse(format!(
                "run-time budget exceeded: elapsed {}ms reached the {}ms limit",
                counters.elapsed.as_millis(),
                time_limit.as_millis()
            ));
        }

        match call {
            PlannedCall::Turn { turn, .. }
                if *turn > self.max_turns || counters.turns >= self.max_turns =>
            {
                let attempted = (*turn).max(counters.turns.saturating_add(1));
                return Verdict::refuse(format!(
                    "turn budget exceeded: turn {attempted} exceeds the {} turn limit",
                    self.max_turns
                ));
            }
            PlannedCall::ToolCall { tool, .. } if counters.turns >= self.max_turns => {
                return Verdict::refuse(format!(
                    "turn budget exceeded: tool call `{tool}` blocked after {} of {} turns",
                    counters.turns, self.max_turns
                ));
            }
            _ => {}
        }

        let token_limit = self.token_limit.or(counters.token_limit);
        if let Some(limit) = token_limit {
            let used = counters.total_tokens().unwrap_or(0);
            if limit == 0 || (counters.total_tokens().is_some() && used >= limit) {
                return Verdict::refuse(format!(
                    "token budget exceeded: used {used} tokens against the {limit} token limit"
                ));
            }
        }

        Verdict::allow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(turns: u32, elapsed_ms: u64, limit_ms: u64) -> RunCounters {
        RunCounters::new(
            turns,
            Duration::from_millis(elapsed_ms),
            Duration::from_millis(limit_ms),
        )
    }

    #[test]
    fn manifest_has_id_api_version_and_no_effects() {
        let guard = BudgetGuard::new();
        assert_eq!(guard.manifest().id, ID);
        assert_eq!(guard.manifest().api, API_VERSION);
        assert!(guard.manifest().effects.is_empty());
    }

    #[test]
    fn allows_calls_within_every_budget() {
        let guard = BudgetGuard::new().with_token_limit(1000);
        let c = counters(0, 100, 60_000).with_tokens(Some(400), Some(100));
        assert_eq!(
            guard.gate(&PlannedCall::turn(1, None, false), &c),
            Verdict::allow()
        );
        assert_eq!(
            guard.gate(&PlannedCall::tool_call("c1", "read"), &c),
            Verdict::allow()
        );
    }

    #[test]
    fn refuses_turn_past_turn_budget_and_names_the_limit() {
        let guard = BudgetGuard::new();
        let c = counters(16, 100, 60_000);
        let verdict = guard.gate(&PlannedCall::turn(17, None, false), &c);
        match verdict {
            Verdict::Refuse { reason } => {
                assert!(reason.contains("turn budget"), "{reason}");
                assert!(reason.contains("16"), "{reason}");
            }
            other => panic!("expected refusal, got {other:?}"),
        }
        let tool_verdict = guard.gate(&PlannedCall::tool_call("c1", "read"), &c);
        match tool_verdict {
            Verdict::Refuse { reason } => {
                assert!(reason.contains("turn budget"), "{reason}");
                assert!(reason.contains("read"), "{reason}");
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    #[test]
    fn refuses_call_past_run_time_budget_and_names_the_limit() {
        let guard = BudgetGuard::new();
        let c = counters(1, 60_000, 60_000);
        let verdict = guard.gate(&PlannedCall::turn(2, None, false), &c);
        match verdict {
            Verdict::Refuse { reason } => {
                assert!(reason.contains("run-time budget"), "{reason}");
                assert!(reason.contains("60000ms"), "{reason}");
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    #[test]
    fn refuses_call_past_token_budget_and_names_the_limit() {
        let guard = BudgetGuard::new().with_token_limit(500);
        let c = counters(1, 100, 60_000).with_tokens(Some(350), Some(150));
        let verdict = guard.gate(&PlannedCall::tool_call("c1", "grep"), &c);
        match verdict {
            Verdict::Refuse { reason } => {
                assert!(reason.contains("token budget"), "{reason}");
                assert!(reason.contains("500"), "{reason}");
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }
}
