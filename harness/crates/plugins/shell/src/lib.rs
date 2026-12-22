//! The built-in `shell` Tool: executes commands inside the kernel's bubblewrap sandbox through
//! the [`plugin_api::SandboxExec`] handle on [`plugin_api::ToolCtx`].

use plugin_api::{
    API_VERSION, BoxFuture, Effect, Manifest, Plugin, PluginError, RepoPath, ShellRequest,
    ShellResult, Tool, ToolCall, ToolCtx, ToolDefinition, ToolOutput, format_time_limit,
};
use serde::Deserialize;

pub const ID: &str = "shell";
pub const EFFECTS: &[Effect] = &[Effect::SandboxedExec];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellArgs {
    command: String,
    timeout_secs: Option<u64>,
    workdir: Option<String>,
}

/// Runs shell commands through the kernel's bubblewrap sandbox handle.
pub struct ShellTool {
    manifest: Manifest,
}

impl ShellTool {
    pub fn new() -> Self {
        ShellTool {
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
        }
    }
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ShellTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for ShellTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            "Run a read-only shell command inside the kernel's sandbox.",
            r#"{"type":"object","properties":{"command":{"type":"string","description":"Shell command to execute"},"timeout_secs":{"type":"integer","minimum":1,"description":"Optional per-command timeout in seconds"},"workdir":{"type":"string","description":"Optional working directory relative to the checkout root"}},"required":["command"],"additionalProperties":false}"#,
        )
    }

    fn call<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
        Box::pin(async move { Ok(run(ctx, &call.arguments)) })
    }
}

fn run(ctx: &ToolCtx, raw_args: &str) -> ToolOutput {
    let Some(sandbox) = ctx.sandbox() else {
        return ToolOutput::error("the shell sandbox is not available for this review");
    };
    let args: ShellArgs = match serde_json::from_str(raw_args) {
        Ok(args) => args,
        Err(err) => return ToolOutput::error(format!("invalid arguments for `shell`: {err}")),
    };
    if args.command.trim().is_empty() {
        return ToolOutput::error("`command` must not be empty");
    }
    if args.timeout_secs == Some(0) {
        return ToolOutput::error("`timeout_secs` must be at least 1");
    }

    let mut request = ShellRequest::new(args.command);
    if let Some(secs) = args.timeout_secs {
        request = request.with_timeout_secs(secs);
    }
    if let Some(raw_dir) = args.workdir {
        let trimmed = raw_dir.trim();
        if !trimmed.is_empty() && trimmed != "." {
            match RepoPath::new(trimmed) {
                Ok(path) => request = request.with_workdir(path),
                Err(reason) => return ToolOutput::error(format!("invalid `workdir`: {reason}")),
            }
        }
    }

    match sandbox.exec(&request) {
        Ok(result) => format_result(result),
        Err(err) => ToolOutput::error(err.to_string()),
    }
}

fn format_result(result: ShellResult) -> ToolOutput {
    // The time limit kills the command, so it can stop in the middle of a write.
    let truncated = result.output_truncated || result.timed_out;
    let output = format_output(result);
    // The command output comes last, so its cut is at the end of the text.
    let cut = truncated.then_some(output.text.len());
    output.with_cuts(cut)
}

fn format_output(result: ShellResult) -> ToolOutput {
    if result.timed_out {
        // Put the timeout note first so it survives kernel output-bound truncation.
        let note = format!(
            "[command timed out after {}; process tree killed]",
            format_time_limit(result.timeout)
        );
        return if result.output.is_empty() {
            ToolOutput::error(note)
        } else {
            ToolOutput::error(format!("{note}\n{}", result.output))
        };
    }
    match result.exit_code {
        Some(0) => ToolOutput::ok(result.output),
        Some(code) => {
            if result.output.is_empty() {
                ToolOutput::error(format!("[exit code {code}]"))
            } else {
                ToolOutput::error(format!("[exit code {code}]\n{}", result.output))
            }
        }
        None => {
            if result.output.is_empty() {
                ToolOutput::error("[command terminated by signal]")
            } else {
                ToolOutput::error(format!("[command terminated by signal]\n{}", result.output))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use plugin_api::{SandboxError, SandboxExec, ToolStatus};

    use super::*;

    struct MockSandbox {
        last_request: Mutex<Option<ShellRequest>>,
        result: Result<ShellResult, SandboxError>,
    }

    impl MockSandbox {
        fn new(result: Result<ShellResult, SandboxError>) -> Arc<Self> {
            Arc::new(MockSandbox {
                last_request: Mutex::new(None),
                result,
            })
        }
    }

    impl SandboxExec for MockSandbox {
        fn exec(&self, request: &ShellRequest) -> Result<ShellResult, SandboxError> {
            *self.last_request.lock().unwrap() = Some(request.clone());
            self.result.clone()
        }
    }

    #[test]
    fn manifest_declares_only_sandboxed_exec() {
        let tool = ShellTool::new();
        assert_eq!(tool.manifest().id, "shell");
        assert_eq!(tool.manifest().api, API_VERSION);
        assert_eq!(tool.manifest().effects, vec![Effect::SandboxedExec]);
    }

    #[test]
    fn missing_sandbox_returns_error() {
        let out = run(&ToolCtx::new(16_384), r#"{"command":"echo hi"}"#);
        assert_eq!(out.status, ToolStatus::Error);
        assert!(out.text.contains("not available"), "{}", out.text);
    }

    #[test]
    fn passes_command_timeout_and_workdir() {
        let mock = MockSandbox::new(Ok(ShellResult::new(
            Some(0),
            "ok\n",
            false,
            Duration::from_secs(30),
        )));
        let ctx = ToolCtx::new(16_384).with_sandbox(Arc::clone(&mock) as Arc<dyn SandboxExec>);
        let out = run(
            &ctx,
            r#"{"command":"pwd","timeout_secs":30,"workdir":"src/sub"}"#,
        );
        assert_eq!(out.status, ToolStatus::Ok);
        assert_eq!(out.text, "ok\n");
        let req = mock.last_request.lock().unwrap().clone().unwrap();
        assert_eq!(req.command, "pwd");
        assert_eq!(req.timeout_secs, Some(30));
        assert_eq!(req.workdir.unwrap().as_str(), "src/sub");
    }

    #[test]
    fn timeout_result_names_limit_before_output() {
        let mock = MockSandbox::new(Ok(ShellResult::new(
            None,
            "partial output",
            true,
            Duration::from_secs(120),
        )));
        let ctx = ToolCtx::new(16_384).with_sandbox(mock);
        let out = run(&ctx, r#"{"command":"sleep 999"}"#);
        assert_eq!(out.status, ToolStatus::Error);
        assert!(
            out.text
                .starts_with("[command timed out after 120s; process tree killed]\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("partial output"), "{}", out.text);
    }

    #[test]
    fn timeout_note_names_a_fractional_limit_in_milliseconds() {
        for (limit, expected) in [
            (Duration::from_millis(100), "100ms"),
            (Duration::from_millis(1900), "1900ms"),
            (Duration::from_secs(2), "2s"),
        ] {
            let mock = MockSandbox::new(Ok(ShellResult::new(None, "", true, limit)));
            let ctx = ToolCtx::new(16_384).with_sandbox(mock);
            let out = run(&ctx, r#"{"command":"sleep 999"}"#);
            assert_eq!(
                out.text,
                format!("[command timed out after {expected}; process tree killed]")
            );
        }
    }

    #[test]
    fn nonzero_exit_reports_code_and_output() {
        let mock = MockSandbox::new(Ok(ShellResult::new(
            Some(2),
            "boom\n",
            false,
            Duration::from_secs(120),
        )));
        let ctx = ToolCtx::new(16_384).with_sandbox(mock);
        let out = run(&ctx, r#"{"command":"exit 2"}"#);
        assert_eq!(out.status, ToolStatus::Error);
        assert_eq!(out.text, "[exit code 2]\nboom\n");
    }

    #[test]
    fn reports_the_cut_of_a_read_cap_or_a_time_limit_at_the_end_of_the_output() {
        let limit = Duration::from_secs(120);
        for (exit_code, timed_out) in [
            (Some(0), false),
            (Some(2), false),
            (None, false),
            (None, true),
        ] {
            for truncated in [false, true] {
                let mock =
                    MockSandbox::new(Ok(ShellResult::new(exit_code, "par", timed_out, limit)
                        .with_output_truncated(truncated)));
                let ctx = ToolCtx::new(16_384).with_sandbox(mock);
                let out = run(&ctx, r#"{"command":"cat big"}"#);
                assert!(out.text.ends_with("par"), "{}", out.text);
                let cut = truncated || timed_out;
                let want: &[usize] = if cut { &[out.text.len()] } else { &[] };
                assert_eq!(out.cuts, want, "{exit_code:?} {timed_out}: {}", out.text);
            }
        }
    }

    #[test]
    fn rejects_invalid_args() {
        let mock = MockSandbox::new(Ok(ShellResult::new(
            Some(0),
            "",
            false,
            Duration::from_secs(120),
        )));
        let ctx = ToolCtx::new(16_384).with_sandbox(mock);
        assert_eq!(run(&ctx, r#"{"command":"   "}"#).status, ToolStatus::Error);
        assert_eq!(
            run(&ctx, r#"{"command":"echo","timeout_secs":0}"#).status,
            ToolStatus::Error
        );
        assert_eq!(
            run(&ctx, r#"{"command":"echo","workdir":"../escape"}"#).status,
            ToolStatus::Error
        );
    }
}
