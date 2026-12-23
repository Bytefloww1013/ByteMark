//! The review loop and retry decision function. It does no I/O: every effect goes through a
//! plugin trait object or through the [`Turns`] hooks that the kernel supplies.
//!
//! The loop enforces guards at the gate before each turn and each tool call, retries `transient`
//! provider failures according to [`decide`], gives a failed final answer one repair turn on the
//! same model, and signals the kernel when to move to the next model or stop.

use std::time::Duration;

use plugin_api::{
    PlannedCall, PluginError, PriorTurn, Provider, ProviderCtx, RepairFeedback, Request, Response,
    SendError, ToolCall, ToolOutcome, ToolStatus, Verdict,
};

/// The default turn limit for one review pass when no configuration or guard overrides it.
pub const MAX_TURNS: u32 = 30;

/// Default maximum accumulated tool output bytes one model pass sends back to the model.
/// `settings.budget.max-tool-output-bytes-per-pass` overrides it. Once a pass reaches its total,
/// further tool calls are refused with a message to return the final review. 256 KiB is roughly
/// 64k tokens of text, leaving room for prompts, history and responses in a 200k-token context
/// window.
pub const MAX_TOOL_OUTPUT_BYTES_PER_PASS: usize = 256 * 1024;

/// The notice added as trailing user content on the penultimate turn of a pass.
pub const WRAP_UP_NOTICE: &str = "[review turn limit: this pass is near its turn limit. Stop calling tools and return your final review with a valid result block now. Tool calls on the final turn are refused and the pass stops with BudgetSpent.]";

/// The six failure classes from the #45 decision.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    Transient,
    Quota,
    Auth,
    Request,
    BadResult,
    Config,
}

impl From<&PluginError> for FailureClass {
    fn from(error: &PluginError) -> Self {
        match error {
            PluginError::Transient(_) => FailureClass::Transient,
            PluginError::Quota(_) => FailureClass::Quota,
            PluginError::Auth(_) => FailureClass::Auth,
            PluginError::Request(_) => FailureClass::Request,
            PluginError::BadResult(_) => FailureClass::BadResult,
            PluginError::Config(_) => FailureClass::Config,
            _ => FailureClass::Request,
        }
    }
}

/// Retry and backoff limits from config (defaults match the #45 decision).
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryLimits {
    /// Maximum resends per request (2 resends = 3 attempts total).
    pub resends_per_request: u32,
    /// Maximum resends across the whole run, shared across all models and never reset.
    pub resends_per_run: u32,
    /// Initial backoff ceiling for the first resend.
    pub backoff_start: Duration,
    /// Maximum backoff ceiling.
    pub backoff_max: Duration,
    /// Largest `retry-after` hint the kernel will wait for; larger waits move on immediately.
    pub retry_after_max: Duration,
}

impl RetryLimits {
    pub fn new(
        resends_per_request: u32,
        resends_per_run: u32,
        backoff_start: Duration,
        backoff_max: Duration,
        retry_after_max: Duration,
    ) -> Self {
        RetryLimits {
            resends_per_request,
            resends_per_run,
            backoff_start,
            backoff_max,
            retry_after_max,
        }
    }
}

impl Default for RetryLimits {
    fn default() -> Self {
        RetryLimits {
            resends_per_request: 2,
            resends_per_run: 6,
            backoff_start: Duration::from_secs(1),
            backoff_max: Duration::from_secs(20),
            retry_after_max: Duration::from_secs(60),
        }
    }
}

/// Inputs to [`decide`] describing one failed request or failed final-result check.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct Attempt {
    pub class: FailureClass,
    /// 1-based attempt number for this request (1 = initial try, 2 = 1st resend, 3 = 2nd resend).
    pub attempt: u32,
    /// Resends already spent in this run across all models.
    pub resends_in_run: u32,
    /// Whether this model has already used its one repair turn.
    pub repair_used: bool,
    /// Turns left in this pass after the current one, or `None` when the loop knows no limit. A
    /// repair takes one.
    pub turns_left: Option<u32>,
    /// Wait hint parsed from the provider's `retry-after` header, if any.
    pub retry_after: Option<Duration>,
    /// Explicit retry hint from `x-should-retry`, if any.
    pub should_retry: Option<bool>,
    /// Whether the failure carries a known quota or spend error code.
    pub is_quota_code: bool,
    /// Remaining wall-clock time in the run's time budget.
    pub remaining_budget: Duration,
    /// Jitter fraction in `[0.0, 1.0]` for full-jitter backoff.
    pub jitter: f64,
    /// Whether another model remains in the chain after the current one.
    pub has_next_model: bool,
}

impl Attempt {
    pub fn new(class: FailureClass, remaining_budget: Duration) -> Self {
        Attempt {
            class,
            attempt: 1,
            resends_in_run: 0,
            repair_used: false,
            turns_left: None,
            retry_after: None,
            should_retry: None,
            is_quota_code: false,
            remaining_budget,
            jitter: 1.0,
            has_next_model: false,
        }
    }

    pub fn with_attempt(mut self, attempt: u32) -> Self {
        self.attempt = attempt;
        self
    }

    pub fn with_resends_in_run(mut self, resends: u32) -> Self {
        self.resends_in_run = resends;
        self
    }

    pub fn with_repair_used(mut self, repair_used: bool) -> Self {
        self.repair_used = repair_used;
        self
    }

    pub fn with_turns_left(mut self, turns_left: u32) -> Self {
        self.turns_left = Some(turns_left);
        self
    }

    pub fn with_retry_after(mut self, retry_after: Duration) -> Self {
        self.retry_after = Some(retry_after);
        self
    }

    pub fn with_should_retry(mut self, should_retry: bool) -> Self {
        self.should_retry = Some(should_retry);
        self
    }

    pub fn with_quota_code(mut self, is_quota_code: bool) -> Self {
        self.is_quota_code = is_quota_code;
        self
    }

    pub fn with_jitter(mut self, jitter: f64) -> Self {
        self.jitter = jitter;
        self
    }

    pub fn with_next_model(mut self, has_next_model: bool) -> Self {
        self.has_next_model = has_next_model;
        self
    }
}

/// Why [`decide`] stops the run instead of resending, repairing or moving on.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    ConfigError,
    BudgetSpent,
    ChainExhausted,
}

/// What the kernel does after a failed request or a failed final-result check.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Wait for `wait` and resend the same request on the same model. Consumes 0 turns.
    Resend { wait: Duration },
    /// Send one repair turn to the same model naming what failed. Consumes 1 turn.
    Repair,
    /// Move to the next model in the chain, starting fresh from turn 1.
    Move,
    /// Stop the run with a visible failure.
    Stop(StopReason),
}

fn move_or_exhausted(has_next_model: bool) -> Decision {
    if has_next_model {
        Decision::Move
    } else {
        Decision::Stop(StopReason::ChainExhausted)
    }
}

/// Pure retry, repair and fallback decision function implementing the #45 rules.
///
/// Performs no I/O and reads no clock or random source directly.
pub fn decide(attempt: &Attempt, limits: &RetryLimits) -> Decision {
    if attempt.class == FailureClass::Config {
        return Decision::Stop(StopReason::ConfigError);
    }
    if attempt.remaining_budget.is_zero() {
        return Decision::Stop(StopReason::BudgetSpent);
    }
    if attempt.class == FailureClass::BadResult {
        return if !attempt.repair_used && attempt.turns_left != Some(0) {
            Decision::Repair
        } else {
            move_or_exhausted(attempt.has_next_model)
        };
    }

    // `x-should-retry: false` stops resends immediately for any provider failure.
    if attempt.should_retry == Some(false) {
        return move_or_exhausted(attempt.has_next_model);
    }

    // `x-should-retry: true` promotes a provider failure to transient, unless a known quota or
    // spend code applies.
    let effective_class = if attempt.should_retry == Some(true) && !attempt.is_quota_code {
        FailureClass::Transient
    } else {
        attempt.class
    };

    if effective_class != FailureClass::Transient || attempt.is_quota_code {
        return move_or_exhausted(attempt.has_next_model);
    }

    // The `retry-after` ceiling applies to every status: a wait above it moves on at once.
    if let Some(retry_after) = attempt.retry_after
        && retry_after > limits.retry_after_max
    {
        return move_or_exhausted(attempt.has_next_model);
    }

    let resends_on_request = attempt.attempt.saturating_sub(1);
    if resends_on_request >= limits.resends_per_request
        || attempt.resends_in_run >= limits.resends_per_run
    {
        return move_or_exhausted(attempt.has_next_model);
    }

    let wait = match attempt.retry_after {
        Some(retry_after) => retry_after,
        None => backoff_wait(attempt.resends_in_run, attempt.jitter, limits),
    };

    // Skip any wait that would end at or after the remaining run budget.
    if wait >= attempt.remaining_budget {
        return if attempt.has_next_model {
            Decision::Move
        } else {
            Decision::Stop(StopReason::BudgetSpent)
        };
    }

    Decision::Resend { wait }
}

/// Full-jitter backoff in `[0, min(backoff_start * 2^resends_in_run, backoff_max)]`.
fn backoff_wait(resends_in_run: u32, jitter: f64, limits: &RetryLimits) -> Duration {
    let shift = resends_in_run.min(31);
    let factor = 1u128 << shift;
    let raw_ms = limits.backoff_start.as_millis().saturating_mul(factor);
    let ceiling_ms = raw_ms.min(limits.backoff_max.as_millis());
    let frac = if jitter.is_finite() {
        jitter.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let wait_ms = ((ceiling_ms as f64) * frac).round() as u64;
    let max_u64 = u64::try_from(ceiling_ms).unwrap_or(u64::MAX);
    Duration::from_millis(wait_ms.min(max_u64))
}

/// Result of validating a model's final answer (one with no tool calls).
#[derive(Debug, PartialEq, Eq)]
pub enum FinalCheck {
    /// The final answer passed every contract check and filter.
    Accepted,
    /// The final answer failed schema or contract validation and may receive one repair turn.
    Repairable(String),
    /// A non-repairable failure occurred (for example, a filter broke the contract).
    Fatal(String),
}

/// Outcome of running one model pass in [`run`].
#[derive(Debug)]
pub enum PassOutcome {
    /// The model produced an accepted final answer.
    Accepted { text: String, resends_in_run: u32 },
    /// This model failed and the chain should move to the next model.
    Move {
        error: SendError,
        resends_in_run: u32,
    },
    /// The run should stop with `reason`.
    Stop {
        reason: StopReason,
        error: SendError,
        resends_in_run: u32,
    },
    /// A guard refused a planned turn before it ran.
    BudgetRefused {
        guard: String,
        reason: String,
        resends_in_run: u32,
    },
    /// A non-repairable validation or filter failure stopped the pass.
    Fatal { reason: String, resends_in_run: u32 },
}

/// What the kernel does around each step of the loop: it keeps the run clock, sleeps for backoff,
/// runs guards at the gate, publishes events, runs tool calls, and validates final answers.
pub trait Turns {
    /// Remaining wall-clock time in the run's budget.
    fn remaining_budget(&self) -> Duration;
    /// Sleeps for `wait` before resending a request.
    fn sleep(&mut self, wait: Duration);
    /// Returns a jitter fraction in `[0.0, 1.0]` for full-jitter backoff.
    fn next_jitter(&mut self) -> f64;
    /// Checks every active guard on `call`. Returns `Ok(())` when allowed or `Err((guard_id, reason))`
    /// when a guard refuses.
    fn gate(&mut self, call: &PlannedCall) -> Result<(), (String, String)>;
    /// Whether `failure` carries a known vendor quota or spend error code.
    fn is_quota_code(&self, failure: &SendError) -> bool;
    /// The loop is about to send `request` on `turn` (from 1) and `attempt` (from 1).
    fn request_sent(&mut self, turn: u32, attempt: u32, request: &Request);
    /// The request sent last has ended. `moved_to_next` is true when this failure causes a model
    /// move.
    fn response_received(
        &mut self,
        attempt: u32,
        moved_to_next: bool,
        result: &Result<Response, SendError>,
    );
    /// Called when an attempt or final-result check fails and [`decide`] has chosen `decision`.
    fn on_failure(&mut self, attempt: u32, error: &SendError, decision: &Decision);
    /// Runs one planned tool call through the gate and returns how it ended.
    fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome;
    /// Answers a tool call that the loop refuses without running it, for example after the pass
    /// reaches its tool-output budget.
    fn refuse_tool_call(&mut self, call: &ToolCall, reason: &str) -> ToolOutcome {
        ToolOutcome::new(&call.id, ToolStatus::Refused, reason)
    }
    /// Validates a final answer (with no tool calls) against the contract and filters.
    fn check_final(&mut self, text: &str) -> FinalCheck;
    /// The maximum provider turns allowed in this pass, when the loop knows the limit.
    fn max_turns(&self) -> Option<u32> {
        None
    }
    /// The maximum tool-output bytes one pass may collect, when the loop knows the limit.
    fn max_tool_output_bytes_per_pass(&self) -> Option<usize> {
        None
    }
}

/// Convenience helper for turning a [`Verdict`] into the gate result shape.
pub fn verdict_to_result(guard_id: &str, verdict: Verdict) -> Result<(), (String, String)> {
    match verdict {
        Verdict::Allow => Ok(()),
        Verdict::Refuse { reason } => Err((guard_id.to_string(), reason)),
        _ => Err((guard_id.to_string(), "refused by guard".to_string())),
    }
}

/// Closes the pending attempt as budget-spent: it reports `failure` as the attempt's response, so
/// each `request_sent` keeps its `response_received`, and stops the pass.
fn stop_budget_spent(
    turns: &mut dyn Turns,
    attempt: u32,
    failure: SendError,
    resends_in_run: u32,
) -> PassOutcome {
    let err_result: Result<Response, SendError> = Err(failure);
    turns.response_received(attempt, false, &err_result);
    let Err(failure) = err_result else {
        unreachable!()
    };
    turns.on_failure(attempt, &failure, &Decision::Stop(StopReason::BudgetSpent));
    PassOutcome::Stop {
        reason: StopReason::BudgetSpent,
        error: failure,
        resends_in_run,
    }
}

/// The failure for a response that arrived after the budget ran out. It keeps the usage.
fn late_response_failure(response: Response) -> SendError {
    let failure = SendError::new(PluginError::Transient(
        "run-time budget exceeded before the response could be used".to_string(),
    ));
    match response.usage {
        Some(usage) => failure.with_usage(usage),
        None => failure,
    }
}

/// Runs one model pass for `request` against `provider`, applying retry, repair, and guard rules.
pub async fn run(
    provider: &dyn Provider,
    ctx: &ProviderCtx,
    request: &Request,
    limits: &RetryLimits,
    has_next_model: bool,
    mut resends_in_run: u32,
    turns: &mut dyn Turns,
) -> PassOutcome {
    let mut base = request.clone();
    let mut next = base.clone();
    let mut history: Vec<PriorTurn> = Vec::new();
    let mut repair_used = false;
    let mut is_repair = false;
    let mut tool_output_bytes = 0usize;
    let mut tool_output_warned = false;
    let max_tool_output_bytes = turns
        .max_tool_output_bytes_per_pass()
        .unwrap_or(MAX_TOOL_OUTPUT_BYTES_PER_PASS);
    let model_name = ctx.model.as_ref().map(|m| m.model.clone());

    'turns: for turn in 1u32.. {
        let turns_left = turns.max_turns().map(|max| max.saturating_sub(turn));
        if let Some(max_turns) = turns.max_turns()
            && max_turns >= 2
            && turn == max_turns - 1
        {
            base.notice = Some(WRAP_UP_NOTICE.to_string());
            next.notice = Some(WRAP_UP_NOTICE.to_string());
        }
        let planned = PlannedCall::turn(turn, model_name.clone(), is_repair);

        let mut attempt = 1u32;
        let (attempt, response) = loop {
            if let Err((guard, reason)) = turns.gate(&planned) {
                return PassOutcome::BudgetRefused {
                    guard,
                    reason,
                    resends_in_run,
                };
            }

            if turns.remaining_budget().is_zero() {
                let error = SendError::new(PluginError::Transient(
                    "run-time budget exceeded before sending request".to_string(),
                ));
                return PassOutcome::Stop {
                    reason: StopReason::BudgetSpent,
                    error,
                    resends_in_run,
                };
            }

            turns.request_sent(turn, attempt, &next);
            // Observers run inside `request_sent` and can spend the rest of the budget, so read
            // it again. The provider never gets a request, or a time allowance, past expiry.
            let remaining = turns.remaining_budget();
            if remaining.is_zero() {
                let failure = SendError::new(PluginError::Transient(
                    "run-time budget exceeded before sending request".to_string(),
                ));
                return stop_budget_spent(turns, attempt, failure, resends_in_run);
            }
            let attempt_ctx = ctx.clone().with_remaining_budget(remaining);
            let result = provider.send(&attempt_ctx, &next).await;
            let failure = match result {
                Ok(response) => {
                    if turns.remaining_budget().is_zero() {
                        return stop_budget_spent(
                            turns,
                            attempt,
                            late_response_failure(response),
                            resends_in_run,
                        );
                    }
                    break (attempt, response);
                }
                Err(failure) => failure,
            };

            let attempt_info = Attempt {
                class: FailureClass::from(&failure.error),
                attempt,
                resends_in_run,
                repair_used,
                turns_left,
                retry_after: failure.detail().and_then(|d| d.retry_after),
                should_retry: failure.detail().and_then(|d| d.should_retry),
                is_quota_code: turns.is_quota_code(&failure)
                    || failure.detail().is_some_and(|d| d.known_quota),
                remaining_budget: turns.remaining_budget(),
                jitter: turns.next_jitter(),
                has_next_model,
            };
            let decision = decide(&attempt_info, limits);
            let moved_to_next = matches!(decision, Decision::Move);
            let err_result: Result<Response, SendError> = Err(failure);
            turns.response_received(attempt, moved_to_next, &err_result);
            let Err(failure) = err_result else {
                unreachable!()
            };
            turns.on_failure(attempt, &failure, &decision);

            match decision {
                Decision::Resend { wait } => {
                    resends_in_run = resends_in_run.saturating_add(1);
                    attempt = attempt.saturating_add(1);
                    if !wait.is_zero() {
                        turns.sleep(wait);
                    }
                }
                Decision::Repair => {
                    repair_used = true;
                    is_repair = true;
                    let reason = failure.error.message().to_string();
                    next = base
                        .clone()
                        .with_history(history.clone())
                        .with_repair(RepairFeedback::new("", reason));
                    continue 'turns;
                }
                Decision::Move => {
                    return PassOutcome::Move {
                        error: failure,
                        resends_in_run,
                    };
                }
                Decision::Stop(reason) => {
                    return PassOutcome::Stop {
                        reason,
                        error: failure,
                        resends_in_run,
                    };
                }
            }
        };

        // Tool results need another turn. With none left this model can give no final result, so the
        // next model gets its pass. The last model runs on into the guard's turn-budget refusal.
        let out_of_turns = has_next_model && turns_left == Some(0);
        if !response.tool_calls.is_empty() && !out_of_turns {
            turns.response_received(attempt, false, &Ok(response.clone()));
            let mut outcomes = Vec::with_capacity(response.tool_calls.len());
            for call in &response.tool_calls {
                let mut outcome = if tool_output_bytes >= max_tool_output_bytes {
                    let reason = format!(
                        "tool output budget exceeded: this pass has collected {tool_output_bytes} of {max_tool_output_bytes} bytes of tool output; stop calling tools, list the changes you could not read under `not_checked`, and return your final review with a valid result block now"
                    );
                    turns.refuse_tool_call(call, &reason)
                } else {
                    turns.call_tool(call)
                };
                tool_output_bytes = tool_output_bytes.saturating_add(outcome.output.len());
                if !tool_output_warned
                    && max_tool_output_bytes > 0
                    && (tool_output_bytes as u128) * 4 >= (max_tool_output_bytes as u128) * 3
                {
                    if !outcome.output.is_empty() && !outcome.output.ends_with('\n') {
                        outcome.output.push('\n');
                    }
                    outcome.output.push_str(&format!(
                        "[review tool-output budget: this pass has used {tool_output_bytes} of {max_tool_output_bytes} bytes, at least three quarters of its tool-output budget. Stop calling tools for more output and return your final review with a valid result block now. Once the pass has used the whole budget, further tool calls are refused.]"
                    ));
                    tool_output_warned = true;
                }
                outcomes.push(outcome);
            }
            history.push(
                PriorTurn::new(response.text, response.tool_calls, outcomes.clone())
                    .with_provider_blocks(response.provider_blocks),
            );
            is_repair = false;
            next = base
                .clone()
                .with_history(history.clone())
                .with_tool_results(outcomes);
            continue;
        }

        let check = if response.tool_calls.is_empty() {
            turns.check_final(&response.text)
        } else {
            FinalCheck::Repairable(format!(
                "no final result: the model called tools on turn {turn}, the last turn of its pass"
            ))
        };
        match check {
            FinalCheck::Accepted => {
                if turns.remaining_budget().is_zero() {
                    return stop_budget_spent(
                        turns,
                        attempt,
                        late_response_failure(response),
                        resends_in_run,
                    );
                }
                turns.response_received(attempt, false, &Ok(response.clone()));
                return PassOutcome::Accepted {
                    text: response.text,
                    resends_in_run,
                };
            }
            FinalCheck::Fatal(reason) => {
                let mut failure = SendError::new(PluginError::BadResult(reason.clone()));
                if let Some(usage) = response.usage {
                    failure = failure.with_usage(usage);
                }
                let err_result: Result<Response, SendError> = Err(failure);
                turns.response_received(attempt, false, &err_result);
                return PassOutcome::Fatal {
                    reason,
                    resends_in_run,
                };
            }
            FinalCheck::Repairable(reason) => {
                let attempt_info = Attempt {
                    class: FailureClass::BadResult,
                    attempt,
                    resends_in_run,
                    repair_used,
                    turns_left,
                    retry_after: None,
                    should_retry: None,
                    is_quota_code: false,
                    remaining_budget: turns.remaining_budget(),
                    jitter: turns.next_jitter(),
                    has_next_model,
                };
                let decision = decide(&attempt_info, limits);
                let moved_to_next = matches!(decision, Decision::Move);
                let mut failure = SendError::new(PluginError::BadResult(reason.clone()));
                if let Some(usage) = response.usage {
                    failure = failure.with_usage(usage);
                }
                let err_result: Result<Response, SendError> = Err(failure);
                turns.response_received(attempt, moved_to_next, &err_result);
                let Err(failure) = err_result else {
                    unreachable!()
                };
                turns.on_failure(attempt, &failure, &decision);
                for call in &response.tool_calls {
                    turns.refuse_tool_call(call, failure.error.message());
                }
                match decision {
                    Decision::Repair => {
                        repair_used = true;
                        is_repair = true;
                        next = base.clone().with_history(history.clone()).with_repair(
                            RepairFeedback::new(response.text, reason)
                                .with_provider_blocks(response.provider_blocks),
                        );
                    }
                    Decision::Move => {
                        return PassOutcome::Move {
                            error: failure,
                            resends_in_run,
                        };
                    }
                    Decision::Stop(reason) => {
                        return PassOutcome::Stop {
                            reason,
                            error: failure,
                            resends_in_run,
                        };
                    }
                    Decision::Resend { .. } => {
                        return PassOutcome::Stop {
                            reason: StopReason::ChainExhausted,
                            error: failure,
                            resends_in_run,
                        };
                    }
                }
            }
        }
    }

    PassOutcome::Stop {
        reason: StopReason::ChainExhausted,
        error: SendError::new(PluginError::BadResult("turn counter overflow".to_string())),
        resends_in_run,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_api::{API_VERSION, BoxFuture, FailureDetail, Manifest, Plugin, ToolStatus};
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    fn budget() -> Duration {
        Duration::from_secs(30 * 60)
    }

    // ---- Pure `decide` unit tests (no I/O) ----

    #[test]
    fn decide_covers_all_six_error_classes() {
        let limits = RetryLimits::default();

        // transient -> Resend on attempt 1
        assert!(matches!(
            decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_jitter(1.0)
                    .with_next_model(true),
                &limits
            ),
            Decision::Resend { wait } if wait == Duration::from_secs(1)
        ));

        // auth, quota, request -> Move immediately when next model exists, Stop when last
        for class in [
            FailureClass::Auth,
            FailureClass::Quota,
            FailureClass::Request,
        ] {
            assert_eq!(
                decide(
                    &Attempt::new(class, budget()).with_next_model(true),
                    &limits
                ),
                Decision::Move,
                "{class:?} with next model"
            );
            assert_eq!(
                decide(
                    &Attempt::new(class, budget()).with_next_model(false),
                    &limits
                ),
                Decision::Stop(StopReason::ChainExhausted),
                "{class:?} without next model"
            );
        }

        // bad-result -> Repair on 1st failure, Move/Stop on 2nd failure
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::BadResult, budget())
                    .with_repair_used(false)
                    .with_next_model(true),
                &limits
            ),
            Decision::Repair
        );
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::BadResult, budget())
                    .with_repair_used(true)
                    .with_next_model(true),
                &limits
            ),
            Decision::Move
        );
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::BadResult, budget())
                    .with_repair_used(true)
                    .with_next_model(false),
                &limits
            ),
            Decision::Stop(StopReason::ChainExhausted)
        );

        // bad-result with no turn left for a repair -> Move/Stop on the 1st failure
        for (turns_left, has_next_model, expected) in [
            (1, true, Decision::Repair),
            (1, false, Decision::Repair),
            (0, true, Decision::Move),
            (0, false, Decision::Stop(StopReason::ChainExhausted)),
        ] {
            assert_eq!(
                decide(
                    &Attempt::new(FailureClass::BadResult, budget())
                        .with_turns_left(turns_left)
                        .with_next_model(has_next_model),
                    &limits
                ),
                expected,
                "{turns_left} turns left, next model: {has_next_model}"
            );
        }
        assert!(
            matches!(
                decide(
                    &Attempt::new(FailureClass::Transient, budget()).with_turns_left(0),
                    &limits
                ),
                Decision::Resend { .. }
            ),
            "a resend takes no turn"
        );

        // config -> Stop(ConfigError) immediately even when next model exists
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Config, budget()).with_next_model(true),
                &limits
            ),
            Decision::Stop(StopReason::ConfigError)
        );
    }

    #[test]
    fn decide_enforces_per_request_and_per_run_resend_caps() {
        let limits = RetryLimits::default();

        // Attempts 1 and 2 resend (2 resends per request -> 3 attempts total).
        for attempt in [1, 2] {
            assert!(
                matches!(
                    decide(
                        &Attempt::new(FailureClass::Transient, budget())
                            .with_attempt(attempt)
                            .with_next_model(true),
                        &limits
                    ),
                    Decision::Resend { .. }
                ),
                "attempt {attempt} should resend"
            );
        }
        // Attempt 3 has already spent 2 resends on this request -> Move.
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_attempt(3)
                    .with_next_model(true),
                &limits
            ),
            Decision::Move
        );

        // Per-run cap of 6 across all models: 0..6 resend, 6 moves immediately even on attempt 1.
        for used in 0..6 {
            assert!(
                matches!(
                    decide(
                        &Attempt::new(FailureClass::Transient, budget())
                            .with_attempt(1)
                            .with_resends_in_run(used)
                            .with_next_model(true),
                        &limits
                    ),
                    Decision::Resend { .. }
                ),
                "resends_in_run={used} should resend"
            );
        }
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_attempt(1)
                    .with_resends_in_run(6)
                    .with_next_model(true),
                &limits
            ),
            Decision::Move
        );
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_attempt(1)
                    .with_resends_in_run(6)
                    .with_next_model(false),
                &limits
            ),
            Decision::Stop(StopReason::ChainExhausted)
        );
    }

    #[test]
    fn decide_computes_exponential_backoff_with_full_jitter_bounds() {
        let limits = RetryLimits::default();
        let expected_ceilings = [1, 2, 4, 8, 16, 20];
        for (resends_in_run, &secs) in expected_ceilings.iter().enumerate() {
            let max = decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_resends_in_run(resends_in_run as u32)
                    .with_jitter(1.0),
                &limits,
            );
            assert_eq!(
                max,
                Decision::Resend {
                    wait: Duration::from_secs(secs)
                },
                "ceiling at resend {resends_in_run}"
            );

            let min = decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_resends_in_run(resends_in_run as u32)
                    .with_jitter(0.0),
                &limits,
            );
            assert_eq!(
                min,
                Decision::Resend {
                    wait: Duration::ZERO
                },
                "floor at resend {resends_in_run}"
            );

            let mid = decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_resends_in_run(resends_in_run as u32)
                    .with_jitter(0.5),
                &limits,
            );
            assert_eq!(
                mid,
                Decision::Resend {
                    wait: Duration::from_millis(secs * 500)
                },
                "midpoint at resend {resends_in_run}"
            );
        }
    }

    #[test]
    fn decide_applies_retry_after_and_60s_ceiling() {
        let limits = RetryLimits::default();

        // retry-after <= 60s replaces backoff wait (even at jitter 0.0).
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_retry_after(Duration::from_secs(42))
                    .with_jitter(0.0),
                &limits
            ),
            Decision::Resend {
                wait: Duration::from_secs(42)
            }
        );
        // Exactly 60s is allowed.
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_retry_after(Duration::from_secs(60)),
                &limits
            ),
            Decision::Resend {
                wait: Duration::from_secs(60)
            }
        );
        // Over 60s moves immediately with no resend.
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_retry_after(Duration::from_secs(61))
                    .with_next_model(true),
                &limits
            ),
            Decision::Move
        );
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_retry_after(Duration::from_secs(61))
                    .with_next_model(false),
                &limits
            ),
            Decision::Stop(StopReason::ChainExhausted)
        );
    }

    #[test]
    fn decide_honors_x_should_retry_with_quota_and_ceiling_guards() {
        let limits = RetryLimits::default();

        // x-should-retry: false stops resend on transient.
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, budget())
                    .with_should_retry(false)
                    .with_next_model(true),
                &limits
            ),
            Decision::Move
        );

        // x-should-retry: true makes request/auth failure transient.
        assert!(matches!(
            decide(
                &Attempt::new(FailureClass::Request, budget())
                    .with_should_retry(true)
                    .with_next_model(true),
                &limits
            ),
            Decision::Resend { .. }
        ));

        // x-should-retry: true promotes a code-free Quota failure to transient when wait <= 60s.
        assert!(matches!(
            decide(
                &Attempt::new(FailureClass::Quota, budget())
                    .with_should_retry(true)
                    .with_next_model(true),
                &limits
            ),
            Decision::Resend { .. }
        ));

        // x-should-retry: true does NOT override a known quota code on Quota or Transient.
        for class in [FailureClass::Quota, FailureClass::Transient] {
            assert_eq!(
                decide(
                    &Attempt::new(class, budget())
                        .with_should_retry(true)
                        .with_quota_code(true)
                        .with_next_model(true),
                    &limits
                ),
                Decision::Move,
                "{class:?} with quota code"
            );
        }

        // x-should-retry: true does NOT override the 60s ceiling on Quota or Request.
        for class in [FailureClass::Quota, FailureClass::Request] {
            assert_eq!(
                decide(
                    &Attempt::new(class, budget())
                        .with_should_retry(true)
                        .with_retry_after(Duration::from_secs(61))
                        .with_next_model(true),
                    &limits
                ),
                Decision::Move,
                "{class:?} with 61s retry-after"
            );
        }

        // Without x-should-retry, Quota still moves immediately.
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Quota, budget()).with_next_model(true),
                &limits
            ),
            Decision::Move
        );
    }

    #[test]
    fn decide_stops_or_moves_when_budget_is_spent_or_wait_exceeds_deadline() {
        let limits = RetryLimits::default();

        // Zero remaining budget stops immediately (even on transient or bad-result).
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, Duration::ZERO).with_next_model(true),
                &limits
            ),
            Decision::Stop(StopReason::BudgetSpent)
        );
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::BadResult, Duration::ZERO)
                    .with_turns_left(0)
                    .with_next_model(true),
                &limits
            ),
            Decision::Stop(StopReason::BudgetSpent)
        );
        // Config error still stops as ConfigError.
        assert_eq!(
            decide(&Attempt::new(FailureClass::Config, Duration::ZERO), &limits),
            Decision::Stop(StopReason::ConfigError)
        );

        // Wait exceeding remaining budget skips wait: moves when next model exists, else BudgetSpent.
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, Duration::from_secs(5))
                    .with_retry_after(Duration::from_secs(10))
                    .with_next_model(true),
                &limits
            ),
            Decision::Move
        );
        assert_eq!(
            decide(
                &Attempt::new(FailureClass::Transient, Duration::from_secs(5))
                    .with_retry_after(Duration::from_secs(10))
                    .with_next_model(false),
                &limits
            ),
            Decision::Stop(StopReason::BudgetSpent)
        );
    }

    // ---- Loop tests (no I/O) ----

    /// Asks for the same tool on every turn.
    struct Insistent(Manifest);

    impl Plugin for Insistent {
        fn manifest(&self) -> &Manifest {
            &self.0
        }
    }

    impl Provider for Insistent {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            let seen = req.tool_results.len();
            Box::pin(async move {
                Ok(Response::new(format!("saw {seen}"))
                    .with_tool_calls(vec![ToolCall::new("c", "read", "{}")]))
            })
        }
    }

    struct Scripted {
        manifest: Manifest,
        answers: Mutex<VecDeque<Result<Response, SendError>>>,
        seen_requests: Mutex<Vec<Request>>,
    }

    impl Scripted {
        fn new(answers: Vec<Result<Response, SendError>>) -> Self {
            Scripted {
                manifest: Manifest::new("scripted", API_VERSION, []),
                answers: Mutex::new(answers.into()),
                seen_requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl Plugin for Scripted {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Provider for Scripted {
        fn send<'a>(
            &'a self,
            _ctx: &'a ProviderCtx,
            req: &'a Request,
        ) -> BoxFuture<'a, Result<Response, SendError>> {
            self.seen_requests.lock().unwrap().push(req.clone());
            let next = self.answers.lock().unwrap().pop_front();
            Box::pin(async move {
                next.unwrap_or_else(|| Err(PluginError::Request("empty".into()).into()))
            })
        }
    }

    struct TestTurns {
        max_turns: u32,
        sent: Vec<(u32, u32)>,
        calls: u32,
        results_seen: Vec<usize>,
        sleeps: Vec<Duration>,
        checks: VecDeque<FinalCheck>,
        remaining: Duration,
    }

    impl Default for TestTurns {
        fn default() -> Self {
            TestTurns {
                max_turns: MAX_TURNS,
                sent: Vec::new(),
                calls: 0,
                results_seen: Vec::new(),
                sleeps: Vec::new(),
                checks: VecDeque::new(),
                remaining: budget(),
            }
        }
    }

    impl Turns for TestTurns {
        fn remaining_budget(&self) -> Duration {
            self.remaining
        }
        fn sleep(&mut self, wait: Duration) {
            self.sleeps.push(wait);
        }
        fn next_jitter(&mut self) -> f64 {
            1.0
        }
        fn gate(&mut self, call: &PlannedCall) -> Result<(), (String, String)> {
            if let PlannedCall::Turn { turn, .. } = call
                && *turn > self.max_turns
            {
                return Err((
                    "budget".into(),
                    format!(
                        "turn budget exceeded: turn {turn} exceeds {}",
                        self.max_turns
                    ),
                ));
            }
            Ok(())
        }
        fn is_quota_code(&self, _failure: &SendError) -> bool {
            false
        }
        fn request_sent(&mut self, turn: u32, attempt: u32, request: &Request) {
            self.sent.push((turn, attempt));
            self.results_seen.push(request.tool_results.len());
        }
        fn response_received(
            &mut self,
            _attempt: u32,
            _moved_to_next: bool,
            _result: &Result<Response, SendError>,
        ) {
        }
        fn on_failure(&mut self, _attempt: u32, _error: &SendError, _decision: &Decision) {}
        fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
            self.calls += 1;
            ToolOutcome::new(&call.id, ToolStatus::Error, "no such tool")
        }
        fn check_final(&mut self, _text: &str) -> FinalCheck {
            self.checks.pop_front().unwrap_or(FinalCheck::Accepted)
        }
        fn max_turns(&self) -> Option<u32> {
            Some(self.max_turns)
        }
    }

    fn ready<F: Future>(future: F) -> F::Output {
        match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the loop waited on a provider that never waits"),
        }
    }

    #[test]
    fn tool_results_go_back_and_the_turn_cap_ends_the_pass() {
        let provider = Insistent(Manifest::new("insistent", API_VERSION, []));
        let mut turns = TestTurns::default();
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            false,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::BudgetRefused { ref guard, .. } if guard == "budget"),
            "{outcome:?}"
        );
        assert_eq!(turns.sent.len() as u32, MAX_TURNS);
        assert_eq!(turns.calls, MAX_TURNS);
        // The first turn carries no tool result; each later turn carries the previous one.
        assert_eq!(turns.results_seen[0], 0);
        assert!(turns.results_seen[1..].iter().all(|&n| n == 1));
    }

    #[test]
    fn injects_a_wrap_up_notice_on_the_penultimate_turn() {
        let provider = Scripted::new(vec![
            Ok(Response::new("turn 1").with_tool_calls(vec![ToolCall::new("c1", "read", "{}")])),
            Ok(Response::new("turn 2").with_tool_calls(vec![ToolCall::new("c2", "read", "{}")])),
            Ok(Response::new("turn 3").with_tool_calls(vec![ToolCall::new("c3", "read", "{}")])),
            Ok(Response::new("final answer")),
        ]);
        let mut turns = TestTurns {
            max_turns: 4,
            ..Default::default()
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            false,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::Accepted { ref text, .. } if text == "final answer"),
            "{outcome:?}"
        );
        let seen = provider.seen_requests.lock().unwrap();
        assert_eq!(seen.len(), 4);
        for request in seen.iter() {
            assert_eq!(request.prompt, "review");
            assert!(!request.prompt.contains(WRAP_UP_NOTICE));
        }
        assert!(seen[0].notice.is_none(), "{:?}", seen[0].notice);
        assert!(seen[1].notice.is_none(), "{:?}", seen[1].notice);
        assert_eq!(seen[2].notice.as_deref(), Some(WRAP_UP_NOTICE));
        assert_eq!(seen[3].notice.as_deref(), Some(WRAP_UP_NOTICE));
    }

    #[test]
    fn wrap_up_notice_is_absent_at_one_turn_and_present_on_a_repair_turn() {
        let provider = Scripted::new(vec![Ok(Response::new("final answer"))]);
        let mut turns = TestTurns {
            max_turns: 1,
            ..Default::default()
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            false,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::Accepted { ref text, .. } if text == "final answer"),
            "{outcome:?}"
        );
        {
            let seen = provider.seen_requests.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert!(seen[0].notice.is_none());
        }

        let provider = Scripted::new(vec![
            Ok(Response::new("bad answer")),
            Ok(Response::new("fixed answer")),
        ]);
        let mut turns = TestTurns {
            max_turns: 3,
            checks: VecDeque::from([
                FinalCheck::Repairable("missing result block".into()),
                FinalCheck::Accepted,
            ]),
            ..Default::default()
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            false,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::Accepted { ref text, .. } if text == "fixed answer"),
            "{outcome:?}"
        );
        let seen = provider.seen_requests.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].notice.is_none());
        assert_eq!(seen[1].notice.as_deref(), Some(WRAP_UP_NOTICE));
        assert!(seen[1].repair.is_some());
        assert_eq!(seen[0].prompt, "review");
        assert_eq!(seen[1].prompt, "review");
    }

    #[test]
    fn refuses_tool_calls_once_a_pass_reaches_the_tool_output_budget() {
        struct BudgetTurns {
            calls: u32,
            output_bytes: usize,
        }
        impl Turns for BudgetTurns {
            fn remaining_budget(&self) -> Duration {
                budget()
            }
            fn sleep(&mut self, _wait: Duration) {}
            fn next_jitter(&mut self) -> f64 {
                0.0
            }
            fn gate(&mut self, _call: &PlannedCall) -> Result<(), (String, String)> {
                Ok(())
            }
            fn is_quota_code(&self, _failure: &SendError) -> bool {
                false
            }
            fn request_sent(&mut self, _turn: u32, _attempt: u32, _request: &Request) {}
            fn response_received(
                &mut self,
                _attempt: u32,
                _moved_to_next: bool,
                _result: &Result<Response, SendError>,
            ) {
            }
            fn on_failure(&mut self, _attempt: u32, _error: &SendError, _decision: &Decision) {}
            fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
                self.calls += 1;
                ToolOutcome::new(&call.id, ToolStatus::Ok, "x".repeat(self.output_bytes))
            }
            fn check_final(&mut self, _text: &str) -> FinalCheck {
                FinalCheck::Accepted
            }
        }

        let provider = Scripted::new(vec![
            Ok(Response::new("turn 1").with_tool_calls(vec![ToolCall::new("c1", "read", "{}")])),
            Ok(Response::new("turn 2").with_tool_calls(vec![ToolCall::new("c2", "read", "{}")])),
            Ok(Response::new("turn 3").with_tool_calls(vec![ToolCall::new("c3", "read", "{}")])),
            Ok(Response::new("final answer")),
        ]);
        let output_bytes = MAX_TOOL_OUTPUT_BYTES_PER_PASS / 2 + 1;
        let mut turns = BudgetTurns {
            calls: 0,
            output_bytes,
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            false,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::Accepted { ref text, .. } if text == "final answer"),
            "{outcome:?}"
        );
        assert_eq!(
            turns.calls, 2,
            "the third call must be refused without running"
        );
        let seen = provider.seen_requests.lock().unwrap();
        assert_eq!(seen.len(), 4);
        let final_history = &seen[3].history;
        assert_eq!(final_history.len(), 3);
        assert_eq!(final_history[0].tool_results[0].status, ToolStatus::Ok);
        assert_eq!(
            final_history[0].tool_results[0].output.len(),
            output_bytes,
            "the call that crosses the budget is returned whole"
        );
        assert_eq!(final_history[1].tool_results[0].status, ToolStatus::Ok);
        let refused = &final_history[2].tool_results[0];
        assert_eq!(refused.status, ToolStatus::Refused);
        assert!(
            refused.output.contains("tool output budget exceeded"),
            "{}",
            refused.output
        );
        assert!(
            refused.output.contains("return your final review"),
            "{}",
            refused.output
        );
    }

    struct BudgetTurns {
        calls: u32,
        output_bytes: usize,
        limit: usize,
    }
    impl Turns for BudgetTurns {
        fn remaining_budget(&self) -> Duration {
            budget()
        }
        fn sleep(&mut self, _wait: Duration) {}
        fn next_jitter(&mut self) -> f64 {
            0.0
        }
        fn gate(&mut self, _call: &PlannedCall) -> Result<(), (String, String)> {
            Ok(())
        }
        fn is_quota_code(&self, _failure: &SendError) -> bool {
            false
        }
        fn request_sent(&mut self, _turn: u32, _attempt: u32, _request: &Request) {}
        fn response_received(
            &mut self,
            _attempt: u32,
            _moved_to_next: bool,
            _result: &Result<Response, SendError>,
        ) {
        }
        fn on_failure(&mut self, _attempt: u32, _error: &SendError, _decision: &Decision) {}
        fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
            self.calls += 1;
            ToolOutcome::new(&call.id, ToolStatus::Ok, "x".repeat(self.output_bytes))
        }
        fn check_final(&mut self, _text: &str) -> FinalCheck {
            FinalCheck::Accepted
        }
        fn max_tool_output_bytes_per_pass(&self) -> Option<usize> {
            Some(self.limit)
        }
    }

    #[test]
    fn warns_and_then_refuses_when_one_result_exceeds_the_whole_budget() {
        let provider = Scripted::new(vec![
            Ok(Response::new("turn 1").with_tool_calls(vec![ToolCall::new("c1", "read", "{}")])),
            Ok(Response::new("turn 2").with_tool_calls(vec![ToolCall::new("c2", "read", "{}")])),
            Ok(Response::new("final answer")),
        ]);
        let mut turns = BudgetTurns {
            calls: 0,
            output_bytes: 150,
            limit: 100,
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            false,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::Accepted { ref text, .. } if text == "final answer"),
            "{outcome:?}"
        );
        assert_eq!(
            turns.calls, 1,
            "the second call must be refused without running"
        );
        let seen = provider.seen_requests.lock().unwrap();
        assert_eq!(seen.len(), 3);
        let first = &seen[1].tool_results[0];
        assert_eq!(first.status, ToolStatus::Ok);
        assert!(
            first
                .output
                .contains("used 150 of 100 bytes, at least three quarters"),
            "{}",
            first.output
        );
        let second = &seen[2].tool_results[0];
        assert_eq!(second.status, ToolStatus::Refused);
        assert!(
            !second.output.contains("[review tool-output budget:"),
            "the warning appears once per pass: {}",
            second.output
        );
    }

    #[test]
    fn warns_once_at_three_quarters_of_the_tool_output_budget_before_refusal() {
        let provider = Scripted::new(vec![
            Ok(Response::new("turn 1").with_tool_calls(vec![ToolCall::new("c1", "read", "{}")])),
            Ok(Response::new("turn 2").with_tool_calls(vec![ToolCall::new("c2", "read", "{}")])),
            Ok(Response::new("turn 3").with_tool_calls(vec![ToolCall::new("c3", "read", "{}")])),
            Ok(Response::new("turn 4").with_tool_calls(vec![ToolCall::new("c4", "read", "{}")])),
            Ok(Response::new("final answer")),
        ]);
        let mut turns = BudgetTurns {
            calls: 0,
            output_bytes: 40,
            limit: 100,
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            false,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::Accepted { ref text, .. } if text == "final answer"),
            "{outcome:?}"
        );
        assert_eq!(
            turns.calls, 3,
            "the fourth call must be refused without running"
        );
        let seen = provider.seen_requests.lock().unwrap();
        assert_eq!(seen.len(), 5);
        assert_eq!(seen[1].tool_results[0].status, ToolStatus::Ok);
        assert!(
            !seen[1].tool_results[0]
                .output
                .contains("[review tool-output budget:")
        );
        assert!(
            seen[2].tool_results[0]
                .output
                .contains("[review tool-output budget: this pass has used 80 of 100 bytes")
        );
        let final_history = &seen[4].history;
        assert_eq!(final_history.len(), 4);
        let warnings: Vec<(usize, usize)> = final_history
            .iter()
            .enumerate()
            .filter_map(|(turn, prior)| {
                prior
                    .tool_results
                    .iter()
                    .position(|result| result.output.contains("[review tool-output budget:"))
                    .map(|result| (turn, result))
            })
            .collect();
        assert_eq!(
            warnings,
            vec![(1, 0)],
            "the warning must appear once, on the second result"
        );
        assert_eq!(final_history[0].tool_results[0].output.len(), 40);
        assert_eq!(final_history[1].tool_results[0].status, ToolStatus::Ok);
        assert!(
            final_history[1].tool_results[0]
                .output
                .starts_with(&"x".repeat(40))
        );
        assert_eq!(final_history[2].tool_results[0].status, ToolStatus::Ok);
        assert!(
            !final_history[2].tool_results[0]
                .output
                .contains("[review tool-output budget:")
        );
        let refused = &final_history[3].tool_results[0];
        assert_eq!(refused.status, ToolStatus::Refused);
        assert!(
            refused
                .output
                .contains("tool output budget exceeded: this pass has collected 120 of 100 bytes"),
            "{}",
            refused.output
        );
        assert!(refused.output.contains("not_checked"), "{}", refused.output);
        assert!(
            refused.output.contains("return your final review"),
            "{}",
            refused.output
        );
    }

    #[test]
    fn resends_consume_zero_turns_and_repair_consumes_one_turn() {
        let provider = Scripted::new(vec![
            Err(SendError::new(PluginError::Transient("503".into()))
                .with_detail(FailureDetail::new().with_status(503))),
            Ok(Response::new("bad answer").with_provider_blocks(vec![
                r#"{"type":"thinking","thinking":"cause","signature":"sig"}"#.to_string(),
            ])),
            Ok(Response::new("fixed answer")),
        ]);
        let mut turns = TestTurns {
            checks: VecDeque::from([
                FinalCheck::Repairable("missing result block".into()),
                FinalCheck::Accepted,
            ]),
            ..Default::default()
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            true,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::Accepted { ref text, resends_in_run: 1 } if text == "fixed answer"),
            "{outcome:?}"
        );
        // Attempt 1 and attempt 2 are both turn 1; the repair turn is turn 2.
        assert_eq!(turns.sent, [(1, 1), (1, 2), (2, 1)]);
        assert_eq!(turns.sleeps, [Duration::from_secs(1)]);

        let seen = provider.seen_requests.lock().unwrap();
        assert!(seen[0].repair.is_none());
        assert!(seen[1].repair.is_none());
        let repair = seen[2].repair.as_ref().expect("repair feedback");
        assert_eq!(repair.failed_answer, "bad answer");
        assert_eq!(repair.reason, "missing result block");
        assert_eq!(
            repair.provider_blocks,
            vec![r#"{"type":"thinking","thinking":"cause","signature":"sig"}"#.to_string()]
        );
    }

    #[test]
    fn backoff_keeps_growing_in_a_pass_that_starts_with_earlier_resends() {
        let transient = || Err(SendError::new(PluginError::Transient("503".into())));
        let provider = Scripted::new(vec![
            transient(),
            transient(),
            Ok(Response::new("primary answer")),
            transient(),
            Ok(Response::new("refuter answer")),
        ]);
        let mut turns = TestTurns::default();
        let mut resends_in_run = 0;
        for expected_total in [2, 3] {
            let outcome = ready(run(
                &provider,
                &ProviderCtx::new(),
                &Request::new("review"),
                &RetryLimits::default(),
                true,
                resends_in_run,
                &mut turns,
            ));
            let PassOutcome::Accepted {
                resends_in_run: total,
                ..
            } = outcome
            else {
                panic!("{outcome:?}");
            };
            assert_eq!(total, expected_total);
            resends_in_run = total;
        }
        // The jitter is 1.0, so each wait is the full ceiling: the second pass continues at 4 s.
        assert_eq!(turns.sleeps, [1, 2, 4].map(Duration::from_secs));
    }

    #[test]
    fn second_bad_result_moves_to_next_model() {
        let provider = Scripted::new(vec![
            Ok(Response::new("still bad 1")),
            Ok(Response::new("still bad 2")),
        ]);
        let mut turns = TestTurns {
            checks: VecDeque::from([
                FinalCheck::Repairable("bad schema 1".into()),
                FinalCheck::Repairable("bad schema 2".into()),
            ]),
            ..Default::default()
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            true,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::Move { ref error, resends_in_run: 0 } if matches!(error.error, PluginError::BadResult(_))),
            "{outcome:?}"
        );
        assert_eq!(turns.sent, [(1, 1), (2, 1)]);
    }

    #[test]
    fn gate_runs_before_every_resend_and_refuses_when_token_budget_is_spent() {
        use plugin_api::Usage;

        struct TokenTurns {
            tokens_used: u64,
            token_limit: u64,
            sent: Vec<(u32, u32)>,
            gated_turns: Vec<u32>,
        }
        impl Turns for TokenTurns {
            fn remaining_budget(&self) -> Duration {
                budget()
            }
            fn sleep(&mut self, _wait: Duration) {}
            fn next_jitter(&mut self) -> f64 {
                0.0
            }
            fn gate(&mut self, call: &PlannedCall) -> Result<(), (String, String)> {
                if let PlannedCall::Turn { turn, .. } = call {
                    self.gated_turns.push(*turn);
                }
                if self.tokens_used >= self.token_limit {
                    return Err((
                        "budget".into(),
                        format!(
                            "token budget exceeded: used {} tokens against the {} token limit",
                            self.tokens_used, self.token_limit
                        ),
                    ));
                }
                Ok(())
            }
            fn is_quota_code(&self, _failure: &SendError) -> bool {
                false
            }
            fn request_sent(&mut self, turn: u32, attempt: u32, _request: &Request) {
                self.sent.push((turn, attempt));
            }
            fn response_received(
                &mut self,
                _attempt: u32,
                _moved_to_next: bool,
                result: &Result<Response, SendError>,
            ) {
                let usage = match result {
                    Ok(r) => r.usage.as_ref(),
                    Err(e) => e.usage(),
                };
                if let Some(u) = usage {
                    self.tokens_used += u.input_tokens.unwrap_or(0) + u.output_tokens.unwrap_or(0);
                }
            }
            fn on_failure(&mut self, _attempt: u32, _error: &SendError, _decision: &Decision) {}
            fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
                ToolOutcome::new(&call.id, ToolStatus::Error, "none")
            }
            fn check_final(&mut self, _text: &str) -> FinalCheck {
                FinalCheck::Accepted
            }
        }

        let provider = Scripted::new(vec![
            Err(
                SendError::new(PluginError::Transient("503".into())).with_usage(Usage::new(
                    Some(100),
                    None,
                    None,
                )),
            ),
            Ok(Response::new("should never be sent")),
        ]);
        let mut turns = TokenTurns {
            tokens_used: 0,
            token_limit: 100,
            sent: Vec::new(),
            gated_turns: Vec::new(),
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            true,
            0,
            &mut turns,
        ));
        match outcome {
            PassOutcome::BudgetRefused { guard, reason, .. } => {
                assert_eq!(guard, "budget");
                assert!(reason.contains("token budget"), "{reason}");
                assert!(reason.contains("100"), "{reason}");
            }
            other => panic!("expected BudgetRefused, got {other:?}"),
        }
        assert_eq!(turns.sent, [(1, 1)]);
        assert_eq!(turns.gated_turns, [1, 1]);
        assert_eq!(provider.seen_requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn rejected_answer_after_resend_reports_actual_attempt_error_usage_and_move() {
        use plugin_api::Usage;

        struct RecordingTurns {
            checks: VecDeque<FinalCheck>,
            responses: Vec<(u32, bool, Option<String>, Option<u64>)>,
            failures: Vec<(u32, Decision)>,
        }
        impl Turns for RecordingTurns {
            fn remaining_budget(&self) -> Duration {
                budget()
            }
            fn sleep(&mut self, _wait: Duration) {}
            fn next_jitter(&mut self) -> f64 {
                0.0
            }
            fn gate(&mut self, _call: &PlannedCall) -> Result<(), (String, String)> {
                Ok(())
            }
            fn is_quota_code(&self, _failure: &SendError) -> bool {
                false
            }
            fn request_sent(&mut self, _turn: u32, _attempt: u32, _request: &Request) {}
            fn response_received(
                &mut self,
                attempt: u32,
                moved_to_next: bool,
                result: &Result<Response, SendError>,
            ) {
                let (err_class, input) = match result {
                    Ok(r) => (None, r.usage.as_ref().and_then(|u| u.input_tokens)),
                    Err(e) => (
                        Some(e.error.class().to_string()),
                        e.usage().and_then(|u| u.input_tokens),
                    ),
                };
                self.responses
                    .push((attempt, moved_to_next, err_class, input));
            }
            fn on_failure(&mut self, attempt: u32, _error: &SendError, decision: &Decision) {
                self.failures.push((attempt, *decision));
            }
            fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
                ToolOutcome::new(&call.id, ToolStatus::Error, "none")
            }
            fn check_final(&mut self, _text: &str) -> FinalCheck {
                self.checks.pop_front().unwrap_or(FinalCheck::Accepted)
            }
        }

        let provider = Scripted::new(vec![
            Err(
                SendError::new(PluginError::Transient("503".into())).with_usage(Usage::new(
                    Some(10),
                    None,
                    None,
                )),
            ),
            Ok(Response::new("bad 1").with_usage(Usage::new(Some(20), None, None))),
            Ok(Response::new("bad 2").with_usage(Usage::new(Some(30), None, None))),
        ]);
        let mut turns = RecordingTurns {
            checks: VecDeque::from([
                FinalCheck::Repairable("missing block 1".into()),
                FinalCheck::Repairable("missing block 2".into()),
            ]),
            responses: Vec::new(),
            failures: Vec::new(),
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            true,
            0,
            &mut turns,
        ));
        assert!(matches!(outcome, PassOutcome::Move { .. }), "{outcome:?}");
        assert_eq!(
            turns.responses,
            vec![
                (1, false, Some("transient".into()), Some(10)),
                (2, false, Some("bad-result".into()), Some(20)),
                (1, true, Some("bad-result".into()), Some(30)),
            ]
        );
        assert_eq!(
            turns.failures,
            vec![
                (
                    1,
                    Decision::Resend {
                        wait: Duration::ZERO
                    }
                ),
                (2, Decision::Repair),
                (1, Decision::Move),
            ]
        );
    }

    #[test]
    fn provider_ctx_remaining_budget_refreshes_per_attempt_and_late_success_stops() {
        struct BudgetInspectingProvider {
            manifest: Manifest,
            budgets: Mutex<Vec<Option<Duration>>>,
            answers: Mutex<VecDeque<Result<Response, SendError>>>,
            clock: Arc<Mutex<VecDeque<Duration>>>,
        }
        impl Plugin for BudgetInspectingProvider {
            fn manifest(&self) -> &Manifest {
                &self.manifest
            }
        }
        impl Provider for BudgetInspectingProvider {
            fn send<'a>(
                &'a self,
                ctx: &'a ProviderCtx,
                _req: &'a Request,
            ) -> BoxFuture<'a, Result<Response, SendError>> {
                let mut budgets = self.budgets.lock().unwrap();
                budgets.push(ctx.remaining_budget);
                // The second send takes the rest of the budget, so it finishes after expiry.
                if budgets.len() == 2 {
                    self.clock.lock().unwrap().pop_front();
                }
                let next = self.answers.lock().unwrap().pop_front().unwrap();
                Box::pin(async move { next })
            }
        }

        struct ShrinkingTurns {
            remaining: Arc<Mutex<VecDeque<Duration>>>,
            final_checks: u32,
        }
        impl Turns for ShrinkingTurns {
            fn remaining_budget(&self) -> Duration {
                let remaining = self.remaining.lock().unwrap();
                remaining.front().copied().unwrap_or(Duration::ZERO)
            }
            fn sleep(&mut self, _wait: Duration) {
                self.remaining.lock().unwrap().pop_front();
            }
            fn next_jitter(&mut self) -> f64 {
                1.0
            }
            fn gate(&mut self, _call: &PlannedCall) -> Result<(), (String, String)> {
                Ok(())
            }
            fn is_quota_code(&self, _failure: &SendError) -> bool {
                false
            }
            fn request_sent(&mut self, _turn: u32, _attempt: u32, _request: &Request) {}
            fn response_received(
                &mut self,
                _attempt: u32,
                _moved_to_next: bool,
                _result: &Result<Response, SendError>,
            ) {
            }
            fn on_failure(&mut self, _attempt: u32, _error: &SendError, _decision: &Decision) {}
            fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
                ToolOutcome::new(&call.id, ToolStatus::Error, "none")
            }
            fn check_final(&mut self, _text: &str) -> FinalCheck {
                self.final_checks += 1;
                FinalCheck::Accepted
            }
        }

        let clock = Arc::new(Mutex::new(VecDeque::from([
            Duration::from_secs(10),
            Duration::from_secs(4),
            Duration::ZERO,
        ])));
        let provider = BudgetInspectingProvider {
            manifest: Manifest::new("budget-inspect", API_VERSION, []),
            budgets: Mutex::new(Vec::new()),
            answers: Mutex::new(VecDeque::from([
                Err(SendError::new(PluginError::Transient("503".into()))),
                Ok(Response::new("late answer")),
            ])),
            clock: Arc::clone(&clock),
        };
        let mut turns = ShrinkingTurns {
            remaining: clock,
            final_checks: 0,
        };
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new().with_remaining_budget(Duration::from_secs(999)),
            &Request::new("review"),
            &RetryLimits::default(),
            false,
            0,
            &mut turns,
        ));
        assert!(
            matches!(
                outcome,
                PassOutcome::Stop {
                    reason: StopReason::BudgetSpent,
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert_eq!(
            *provider.budgets.lock().unwrap(),
            vec![Some(Duration::from_secs(10)), Some(Duration::from_secs(4))]
        );
        assert_eq!(
            turns.final_checks, 0,
            "a late success past the deadline must never reach check_final"
        );
    }

    /// An observer inside `request_sent` that spends the rest of the budget stops the pass before
    /// the provider gets the request, on the first send, a resend and a repair turn alike. The
    /// attempt still gets its `response_received`.
    #[test]
    fn an_observer_that_spends_the_budget_stops_before_the_provider_is_called() {
        struct CountingProvider {
            manifest: Manifest,
            answers: Mutex<VecDeque<Result<Response, SendError>>>,
            calls: Mutex<u32>,
        }
        impl Plugin for CountingProvider {
            fn manifest(&self) -> &Manifest {
                &self.manifest
            }
        }
        impl Provider for CountingProvider {
            fn send<'a>(
                &'a self,
                _ctx: &'a ProviderCtx,
                _req: &'a Request,
            ) -> BoxFuture<'a, Result<Response, SendError>> {
                *self.calls.lock().unwrap() += 1;
                let next = self.answers.lock().unwrap().pop_front().unwrap();
                Box::pin(async move { next })
            }
        }

        /// Spends the whole budget in `request_sent` on attempt `spend_on` (counted over the pass).
        struct SlowObserverTurns {
            remaining: Duration,
            spend_on: u32,
            sent: u32,
            received: u32,
            stops: Vec<Decision>,
        }
        impl Turns for SlowObserverTurns {
            fn remaining_budget(&self) -> Duration {
                self.remaining
            }
            fn sleep(&mut self, _wait: Duration) {}
            fn next_jitter(&mut self) -> f64 {
                0.0
            }
            fn gate(&mut self, _call: &PlannedCall) -> Result<(), (String, String)> {
                Ok(())
            }
            fn is_quota_code(&self, _failure: &SendError) -> bool {
                false
            }
            fn request_sent(&mut self, _turn: u32, _attempt: u32, _request: &Request) {
                self.sent += 1;
                if self.sent == self.spend_on {
                    self.remaining = Duration::ZERO;
                }
            }
            fn response_received(
                &mut self,
                _attempt: u32,
                _moved_to_next: bool,
                _result: &Result<Response, SendError>,
            ) {
                self.received += 1;
            }
            fn on_failure(&mut self, _attempt: u32, _error: &SendError, decision: &Decision) {
                self.stops.push(*decision);
            }
            fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
                ToolOutcome::new(&call.id, ToolStatus::Error, "none")
            }
            fn check_final(&mut self, _text: &str) -> FinalCheck {
                FinalCheck::Repairable("missing result block".into())
            }
        }

        // 1: first send. 2: the resend after a 503. 2 again: the repair turn after a bad answer.
        for (case, spend_on, answers) in [
            ("first send", 1, vec![]),
            (
                "resend",
                2,
                vec![Err(SendError::new(PluginError::Transient("503".into())))],
            ),
            ("repair turn", 2, vec![Ok(Response::new("no result block"))]),
        ] {
            let provider = CountingProvider {
                manifest: Manifest::new("counting", API_VERSION, []),
                answers: Mutex::new(answers.into()),
                calls: Mutex::new(0),
            };
            let mut turns = SlowObserverTurns {
                remaining: Duration::from_secs(60),
                spend_on,
                sent: 0,
                received: 0,
                stops: Vec::new(),
            };
            let outcome = ready(run(
                &provider,
                &ProviderCtx::new(),
                &Request::new("review"),
                &RetryLimits::default(),
                false,
                0,
                &mut turns,
            ));
            assert!(
                matches!(
                    outcome,
                    PassOutcome::Stop {
                        reason: StopReason::BudgetSpent,
                        ..
                    }
                ),
                "{case}: {outcome:?}"
            );
            assert_eq!(
                *provider.calls.lock().unwrap(),
                spend_on - 1,
                "{case}: the provider got the request sent after expiry"
            );
            assert_eq!(turns.sent, turns.received, "{case}: unpaired events");
            assert_eq!(
                turns.stops.last(),
                Some(&Decision::Stop(StopReason::BudgetSpent)),
                "{case}"
            );
        }
    }

    #[test]
    fn forwards_provider_blocks_from_response_into_prior_turn_history() {
        struct RecordingProvider {
            manifest: Manifest,
            answers: Mutex<VecDeque<Result<Response, SendError>>>,
            requests: Mutex<Vec<Request>>,
        }
        impl Plugin for RecordingProvider {
            fn manifest(&self) -> &Manifest {
                &self.manifest
            }
        }
        impl Provider for RecordingProvider {
            fn send<'a>(
                &'a self,
                _ctx: &'a ProviderCtx,
                req: &'a Request,
            ) -> BoxFuture<'a, Result<Response, SendError>> {
                self.requests.lock().unwrap().push(req.clone());
                let next = self.answers.lock().unwrap().pop_front().unwrap();
                Box::pin(async move { next })
            }
        }

        struct SimpleTurns;
        impl Turns for SimpleTurns {
            fn remaining_budget(&self) -> Duration {
                budget()
            }
            fn sleep(&mut self, _wait: Duration) {}
            fn next_jitter(&mut self) -> f64 {
                0.0
            }
            fn gate(&mut self, _call: &PlannedCall) -> Result<(), (String, String)> {
                Ok(())
            }
            fn is_quota_code(&self, _failure: &SendError) -> bool {
                false
            }
            fn request_sent(&mut self, _turn: u32, _attempt: u32, _request: &Request) {}
            fn response_received(
                &mut self,
                _attempt: u32,
                _moved_to_next: bool,
                _result: &Result<Response, SendError>,
            ) {
            }
            fn on_failure(&mut self, _attempt: u32, _error: &SendError, _decision: &Decision) {}
            fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
                ToolOutcome::new(&call.id, ToolStatus::Ok, "fn main() {}")
            }
            fn check_final(&mut self, _text: &str) -> FinalCheck {
                FinalCheck::Accepted
            }
        }

        let blocks = vec![
            r#"{"type":"thinking","thinking":"Inspecting file","signature":"sig_abc"}"#.to_string(),
            r#"{"type":"redacted_thinking","data":"opaque_xyz"}"#.to_string(),
        ];
        let provider = RecordingProvider {
            manifest: Manifest::new("recording", API_VERSION, []),
            answers: Mutex::new(VecDeque::from([
                Ok(Response::new("Reading file.")
                    .with_tool_calls(vec![ToolCall::new("c1", "read", r#"{"path":"lib.rs"}"#)])
                    .with_provider_blocks(blocks.clone())),
                Ok(Response::new("final answer")),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let mut turns = SimpleTurns;
        let outcome = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &RetryLimits::default(),
            false,
            0,
            &mut turns,
        ));
        assert!(
            matches!(outcome, PassOutcome::Accepted { ref text, .. } if text == "final answer"),
            "{outcome:?}"
        );
        let sent = provider.requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].history.is_empty());
        assert_eq!(sent[1].history.len(), 1);
        assert_eq!(sent[1].history[0].provider_blocks, blocks);
    }
}
