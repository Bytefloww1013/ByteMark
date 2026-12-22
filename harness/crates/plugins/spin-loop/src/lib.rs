//! The opt-in `spin-loop` Guard (#206). It refuses a tool call when the guards already allowed
//! the same call, with the same tool name and the same argument text, a set number of times in
//! one model pass. The kernel counts the calls and passes the count on the planned call
//! ([`PlannedCall::ToolCall`]), so the guard keeps no state, sees no argument text, performs no
//! I/O and declares no effects.

use plugin_api::{API_VERSION, Guard, Manifest, PlannedCall, Plugin, RunCounters, Verdict};

pub const ID: &str = "spin-loop";

/// The opt-in `spin-loop` Guard.
pub struct SpinLoopGuard {
    manifest: Manifest,
    max_identical_calls: u32,
}

impl SpinLoopGuard {
    /// A guard that allows `max_identical_calls` identical calls in one model pass and refuses
    /// the next one. The config loader refuses 0.
    pub fn new(max_identical_calls: u32) -> Self {
        SpinLoopGuard {
            manifest: Manifest::new(ID, API_VERSION, []),
            max_identical_calls,
        }
    }
}

impl Plugin for SpinLoopGuard {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Guard for SpinLoopGuard {
    fn gate(&self, call: &PlannedCall, _counters: &RunCounters) -> Verdict {
        let PlannedCall::ToolCall {
            tool,
            identical_calls,
            ..
        } = call
        else {
            return Verdict::allow();
        };
        // The count holds every call the guards allowed: one that failed, named an unknown tool or
        // was refused by the review profile counts too, so the text says "made", not "ran".
        let made = *identical_calls;
        if made < self.max_identical_calls {
            return Verdict::allow();
        }
        let times = if made == 1 { "time" } else { "times" };
        Verdict::refuse(format!(
            "This exact `{tool}` call was already made {made} {times} in this pass, and its result \
             is already in the conversation. Use that result, call `{tool}` with other arguments, \
             or give your answer."
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn counters() -> RunCounters {
        RunCounters::new(0, Duration::ZERO, Duration::from_secs(60))
    }

    fn read(made: u32) -> PlannedCall {
        PlannedCall::counted_tool_call("c", "read", made)
    }

    fn refusal(verdict: Verdict) -> String {
        match verdict {
            Verdict::Refuse { reason } => reason,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn manifest_has_id_api_version_and_no_effects() {
        let guard = SpinLoopGuard::new(3);
        assert_eq!(guard.manifest().id, ID);
        assert_eq!(guard.manifest().api, API_VERSION);
        assert!(guard.manifest().effects.is_empty());
    }

    #[test]
    fn allows_identical_calls_up_to_the_limit_and_refuses_the_next() {
        let guard = SpinLoopGuard::new(3);
        for made in 0..3 {
            assert_eq!(
                guard.gate(&read(made), &counters()),
                Verdict::allow(),
                "{made}"
            );
        }
        for made in [3, 4, u32::MAX] {
            assert!(
                matches!(guard.gate(&read(made), &counters()), Verdict::Refuse { .. }),
                "{made}"
            );
        }
    }

    #[test]
    fn a_plain_tool_call_is_the_first_of_its_kind() {
        let call = PlannedCall::tool_call("c", "read");
        assert_eq!(
            SpinLoopGuard::new(1).gate(&call, &counters()),
            Verdict::allow()
        );
    }

    #[test]
    fn never_refuses_a_turn() {
        let guard = SpinLoopGuard::new(1);
        let turn = PlannedCall::turn(5, None, false);
        assert_eq!(guard.gate(&turn, &counters()), Verdict::allow());
    }

    #[test]
    fn the_reason_names_the_tool_and_the_count_and_tells_the_model_what_to_do() {
        let grep = PlannedCall::counted_tool_call("c", "grep", 3);
        let reason = refusal(SpinLoopGuard::new(3).gate(&grep, &counters()));
        assert!(reason.contains("`grep`"), "{reason}");
        assert!(
            reason.contains("was already made 3 times in this pass"),
            "{reason}"
        );
        assert!(
            reason.contains("result is already in the conversation"),
            "{reason}"
        );
        assert!(reason.contains("Use that result"), "{reason}");
        assert!(reason.contains("other arguments"), "{reason}");
        assert!(reason.contains("give your answer"), "{reason}");

        let once = refusal(SpinLoopGuard::new(1).gate(&read(1), &counters()));
        assert!(
            once.contains("was already made 1 time in this pass"),
            "{once}"
        );
    }
}
