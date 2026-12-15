//! The run's usage totals for `run_finished`.

use plugin_api::Usage;

/// One running total. A total that no request reported stays `Unreported`. A total that can no
/// longer be represented, such as a token sum past `u64::MAX` or a cost that is not finite,
/// becomes `Unavailable` and stays so for the rest of the run, so a later count cannot make a
/// wrong total look right.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Total<T> {
    #[default]
    Unreported,
    Sum(T),
    Unavailable,
}

impl<T> Total<T> {
    fn get(self) -> Option<T> {
        match self {
            Total::Sum(sum) => Some(sum),
            Total::Unreported | Total::Unavailable => None,
        }
    }
}

impl Total<u64> {
    fn add(self, count: Option<u64>) -> Self {
        match (self, count) {
            (total, None) | (total @ Total::Unavailable, _) => total,
            (Total::Unreported, Some(count)) => Total::Sum(count),
            (Total::Sum(sum), Some(count)) => sum
                .checked_add(count)
                .map_or(Total::Unavailable, Total::Sum),
        }
    }
}

impl Total<f64> {
    fn add(self, cost: Option<f64>) -> Self {
        let sum = match (self, cost) {
            (total, None) | (total @ Total::Unavailable, _) => return total,
            (Total::Unreported, Some(cost)) => cost,
            (Total::Sum(sum), Some(cost)) => sum + cost,
        };
        if sum.is_finite() {
            Total::Sum(sum)
        } else {
            Total::Unavailable
        }
    }
}

/// Tokens and cost summed over every attempt of a run, failed attempts included.
#[derive(Default)]
pub(crate) struct UsageTotals {
    input_tokens: Total<u64>,
    output_tokens: Total<u64>,
    cached_input_tokens: Total<u64>,
    cache_creation_input_tokens: Total<u64>,
    reasoning_tokens: Total<u64>,
    cost: Total<f64>,
}

impl UsageTotals {
    pub(crate) fn add(&mut self, usage: &Usage) {
        self.input_tokens = self.input_tokens.add(usage.input_tokens);
        self.output_tokens = self.output_tokens.add(usage.output_tokens);
        self.cached_input_tokens = self.cached_input_tokens.add(usage.cached_input_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .add(usage.cache_creation_input_tokens);
        self.reasoning_tokens = self.reasoning_tokens.add(usage.reasoning_tokens);
        self.cost = self.cost.add(usage.cost);
    }

    /// The totals as `run_finished` reports them. An unreported or unavailable total is `None`.
    pub(crate) fn usage(&self) -> Usage {
        Usage::new(
            self.input_tokens.get(),
            self.output_tokens.get(),
            self.cost.get(),
        )
        .with_cached_input_tokens(self.cached_input_tokens.get())
        .with_cache_creation_input_tokens(self.cache_creation_input_tokens.get())
        .with_reasoning_tokens(self.reasoning_tokens.get())
    }
}

/// `usage` as one attempt's event reports it. A cost that is not finite is not a cost, so it is
/// left off like an unreported one.
pub(crate) fn attempt_usage(usage: &Usage) -> Usage {
    Usage::new(
        usage.input_tokens,
        usage.output_tokens,
        usage.cost.filter(|cost| cost.is_finite()),
    )
    .with_cached_input_tokens(usage.cached_input_tokens)
    .with_cache_creation_input_tokens(usage.cache_creation_input_tokens)
    .with_reasoning_tokens(usage.reasoning_tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn totals(attempts: &[Usage]) -> Usage {
        let mut totals = UsageTotals::default();
        for usage in attempts {
            totals.add(usage);
        }
        totals.usage()
    }

    #[test]
    fn a_total_stays_unreported_until_some_attempt_reports_it() {
        let usage = totals(&[
            Usage::new(None, None, None),
            Usage::new(Some(3), None, Some(0.5)),
            Usage::new(Some(4), None, Some(0.25)),
        ]);
        assert_eq!(usage, Usage::new(Some(7), None, Some(0.75)));
    }

    #[test]
    fn an_overflow_leaves_the_total_unavailable_for_the_rest_of_the_run() {
        let usage = totals(&[
            Usage::new(Some(u64::MAX), Some(1), None),
            Usage::new(Some(1), Some(2), None),
            // A later valid count must not bring the lost total back.
            Usage::new(Some(5), Some(3), None),
        ]);
        assert_eq!(usage, Usage::new(None, Some(6), None));
    }

    #[test]
    fn a_cost_that_is_not_finite_leaves_the_cost_unavailable() {
        for bad in [f64::NAN, f64::INFINITY] {
            let usage = totals(&[
                Usage::new(None, None, Some(0.5)),
                Usage::new(None, None, Some(bad)),
                Usage::new(None, None, Some(0.25)),
            ]);
            assert_eq!(usage.cost, None);
        }
        let usage = totals(&[
            Usage::new(None, None, Some(f64::MAX)),
            Usage::new(None, None, Some(f64::MAX)),
            Usage::new(None, None, Some(1.0)),
        ]);
        assert_eq!(usage.cost, None, "a sum past f64::MAX is lost");
        assert_eq!(
            attempt_usage(&Usage::new(Some(1), None, Some(f64::NAN))),
            Usage::new(Some(1), None, None)
        );
    }

    #[test]
    fn cached_and_reasoning_totals_sum_and_stay_unreported_when_no_attempt_reports_them() {
        let usage = totals(&[
            Usage::new(Some(10), Some(2), None)
                .with_cached_input_tokens(Some(100))
                .with_cache_creation_input_tokens(Some(20))
                .with_reasoning_tokens(Some(5)),
            Usage::new(Some(5), None, None).with_cached_input_tokens(Some(50)),
        ]);
        assert_eq!(usage.cached_input_tokens, Some(150));
        assert_eq!(usage.cache_creation_input_tokens, Some(20));
        assert_eq!(usage.reasoning_tokens, Some(5));

        let none = totals(&[Usage::new(Some(1), None, None)]);
        assert_eq!(none.cached_input_tokens, None);
        assert_eq!(none.cache_creation_input_tokens, None);
        assert_eq!(none.reasoning_tokens, None);

        let attempt = attempt_usage(
            &Usage::new(Some(1), Some(2), None)
                .with_cached_input_tokens(Some(3))
                .with_cache_creation_input_tokens(Some(4))
                .with_reasoning_tokens(Some(5)),
        );
        assert_eq!(attempt.cached_input_tokens, Some(3));
        assert_eq!(attempt.cache_creation_input_tokens, Some(4));
        assert_eq!(attempt.reasoning_tokens, Some(5));
    }

    #[test]
    fn an_overflow_in_a_cached_or_reasoning_total_stays_unavailable() {
        let usage = totals(&[
            Usage::new(None, None, None)
                .with_cached_input_tokens(Some(u64::MAX))
                .with_cache_creation_input_tokens(Some(u64::MAX))
                .with_reasoning_tokens(Some(u64::MAX)),
            Usage::new(None, None, None)
                .with_cached_input_tokens(Some(1))
                .with_cache_creation_input_tokens(Some(1))
                .with_reasoning_tokens(Some(1)),
            Usage::new(None, None, None).with_cached_input_tokens(Some(2)),
        ]);
        assert_eq!(usage.cached_input_tokens, None);
        assert_eq!(usage.cache_creation_input_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
    }
}
