//! The review loop. It does no I/O: every effect goes through a plugin trait object or through
//! the [`Turns`] hooks that the kernel supplies.
//!
//! The loop sends the request and, while the model asks for tools, hands each call to the kernel
//! and sends the results back on the next turn. The retry decision and the repair turn arrive
//! with the model chain.

use plugin_api::{
    PluginError, Provider, ProviderCtx, Request, Response, SendError, ToolCall, ToolOutcome,
};

/// The most turns one review pass may take. The `budget` Guard replaces this fixed cap.
pub const MAX_TURNS: u32 = 16;

/// What the kernel does around each step of the loop: it publishes events, keeps time and owns
/// the gate that every tool call passes.
pub trait Turns {
    /// The loop is about to send `request` on `turn`, counted from 1.
    fn request_sent(&mut self, turn: u32, request: &Request);
    /// The request sent last has ended. A failure can still carry the usage it was billed.
    fn response_received(&mut self, result: &Result<Response, SendError>);
    /// Runs one planned tool call through the gate and returns how it ended.
    fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome;
}

/// Sends `request` to `provider` and returns the final answer's text.
pub async fn run(
    provider: &dyn Provider,
    ctx: &ProviderCtx,
    request: &Request,
    turns: &mut dyn Turns,
) -> Result<String, PluginError> {
    let mut next = request.clone();
    for turn in 1..=MAX_TURNS {
        turns.request_sent(turn, &next);
        let result = provider.send(ctx, &next).await;
        turns.response_received(&result);
        let response = result.map_err(|failure| failure.error)?;
        if response.tool_calls.is_empty() {
            return Ok(response.text);
        }
        let outcomes = response
            .tool_calls
            .iter()
            .map(|call| turns.call_tool(call))
            .collect();
        next = request.clone().with_tool_results(outcomes);
    }
    Err(PluginError::BadResult(format!(
        "the model still asked for tools after {MAX_TURNS} turns"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_api::{API_VERSION, BoxFuture, Manifest, Plugin, ToolStatus};
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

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

    #[derive(Default)]
    struct Count {
        sent: u32,
        calls: u32,
        results_seen: Vec<usize>,
    }

    impl Turns for Count {
        fn request_sent(&mut self, turn: u32, request: &Request) {
            self.sent += 1;
            assert_eq!(turn, self.sent);
            self.results_seen.push(request.tool_results.len());
        }
        fn response_received(&mut self, _result: &Result<Response, SendError>) {}
        fn call_tool(&mut self, call: &ToolCall) -> ToolOutcome {
            self.calls += 1;
            ToolOutcome::new(&call.id, ToolStatus::Error, "no such tool")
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
        let mut count = Count::default();
        let result = ready(run(
            &provider,
            &ProviderCtx::new(),
            &Request::new("review"),
            &mut count,
        ));
        assert!(
            matches!(result, Err(PluginError::BadResult(_))),
            "{result:?}"
        );
        assert_eq!(count.sent, MAX_TURNS);
        assert_eq!(count.calls, MAX_TURNS);
        // The first turn carries no tool result; each later turn carries the previous one.
        assert_eq!(count.results_seen[0], 0);
        assert!(count.results_seen[1..].iter().all(|&n| n == 1));
    }
}
