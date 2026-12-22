//! Built-in tool table and FF-0003-1 enforcement.
//!
//! Every built-in tool compiled into `bytemark-review` is defined once in [`BUILT_IN_TOOLS`] with
//! its id, its plugin-owned [`Effect`] constant, and its constructor. Both the compile-time
//! FF-0003-1 assertion and runtime registration read this single table. The named test
//! `tools::ff_0003_1_built_in_tools_declare_no_write_exec_or_net` checks that every registered
//! built-in tool's live manifest matches its table row and that a fixture built-in tool declaring
//! `Effect::Write` fails `Host::load` with `LoadError::ForbiddenEffect`. The built-in `grep`
//! tool's hardened ripgrep capability is a kernel-owned `ToolCtx` search handle (only injected for
//! built-in `grep`, checked in `review-kernel/tests/host.rs`), not an effect; `grep` declares no
//! effects.

use plugin_api::{Effect, Form, Tool};
use review_kernel::{PluginSlot, Registered};

/// One entry in the built-in tool table.
pub struct BuiltInTool {
    #[cfg_attr(not(test), allow(dead_code))]
    pub id: &'static str,
    pub effects: &'static [Effect],
    build: fn() -> Box<dyn Tool>,
}

#[cfg(any(
    feature = "read",
    feature = "scan-read",
    feature = "grep",
    feature = "find",
    feature = "jq",
    feature = "diff",
    feature = "git-log",
    feature = "git-blame",
    feature = "github-pr",
    feature = "shell",
    feature = "outline",
    feature = "code-graph",
))]
const fn entry(
    id: &'static str,
    effects: &'static [Effect],
    build: fn() -> Box<dyn Tool>,
) -> BuiltInTool {
    BuiltInTool { id, effects, build }
}

/// Single descriptor table for every built-in tool compiled into this binary: one entry per tool.
pub const BUILT_IN_TOOLS: &[BuiltInTool] = &[
    #[cfg(feature = "read")]
    entry(plugin_read::ID, plugin_read::EFFECTS, || {
        Box::new(plugin_read::ReadTool::new())
    }),
    #[cfg(feature = "scan-read")]
    entry(plugin_scan_read::ID, plugin_scan_read::EFFECTS, || {
        Box::new(plugin_scan_read::ScanReadTool::new())
    }),
    #[cfg(feature = "grep")]
    entry(plugin_grep::ID, plugin_grep::EFFECTS, || {
        Box::new(plugin_grep::GrepTool::new())
    }),
    #[cfg(feature = "find")]
    entry(plugin_find::ID, plugin_find::EFFECTS, || {
        Box::new(plugin_find::FindTool::new())
    }),
    #[cfg(feature = "jq")]
    entry(plugin_jq::ID, plugin_jq::EFFECTS, || {
        Box::new(plugin_jq::JqTool::new())
    }),
    #[cfg(feature = "diff")]
    entry(plugin_diff::ID, plugin_diff::EFFECTS, || {
        Box::new(plugin_diff::DiffTool::new())
    }),
    #[cfg(feature = "git-log")]
    entry(plugin_git_log::ID, plugin_git_log::EFFECTS, || {
        Box::new(plugin_git_log::GitLogTool::new())
    }),
    #[cfg(feature = "git-blame")]
    entry(plugin_git_blame::ID, plugin_git_blame::EFFECTS, || {
        Box::new(plugin_git_blame::GitBlameTool::new())
    }),
    #[cfg(feature = "github-pr")]
    entry(plugin_github_pr::ID, plugin_github_pr::EFFECTS, || {
        Box::new(plugin_github_pr::GitHubPrTool::new())
    }),
    #[cfg(feature = "shell")]
    entry(plugin_shell::ID, plugin_shell::EFFECTS, || {
        Box::new(plugin_shell::ShellTool::new())
    }),
    // Registered here, but off until the operator layer enables it (`OPT_IN_PLUGINS` in main.rs).
    #[cfg(feature = "outline")]
    entry(plugin_outline::ID, plugin_outline::EFFECTS, || {
        Box::new(plugin_outline::OutlineTool::new())
    }),
    // Registered here, but off until the operator layer enables it (`OPT_IN_PLUGINS` in main.rs).
    #[cfg(feature = "code-graph")]
    entry(plugin_code_graph::ID, plugin_code_graph::EFFECTS, || {
        Box::new(plugin_code_graph::CodeGraphTool::new())
    }),
];

#[cfg(feature = "shell")]
const fn const_str_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn assert_no_forbidden_effects(table: &[BuiltInTool]) {
    let mut i = 0;
    while i < table.len() {
        let effects = table[i].effects;
        let mut j = 0;
        while j < effects.len() {
            match effects[j] {
                Effect::Write | Effect::Exec | Effect::Net => {
                    panic!(
                        "FF-0003-1: a built-in tool declared a forbidden effect (write, exec, or net)"
                    );
                }
                Effect::SandboxedExec => {
                    let allowed = {
                        #[cfg(feature = "shell")]
                        {
                            const_str_eq(table[i].id, plugin_shell::ID)
                        }
                        #[cfg(not(feature = "shell"))]
                        {
                            false
                        }
                    };
                    if !allowed {
                        panic!(
                            "FF-0003-1: only the built-in `shell` tool may declare `sandboxed-exec`"
                        );
                    }
                }
                _ => {
                    panic!("FF-0003-1: a built-in tool declared an unrecognized effect");
                }
            }
            j += 1;
        }
        i += 1;
    }
}

// Runs on every build, not only tests.
const _: () = assert_no_forbidden_effects(BUILT_IN_TOOLS);

/// Builds the registry entries for every built-in tool in [`BUILT_IN_TOOLS`].
pub fn built_in_tools() -> Vec<Registered> {
    BUILT_IN_TOOLS
        .iter()
        .map(|tool| Registered::new(Form::BuiltIn, PluginSlot::Tool((tool.build)())))
        .collect()
}

#[cfg(test)]
#[test]
fn ff_0003_1_built_in_tools_declare_no_write_exec_or_net() {
    use std::sync::Arc;

    use plugin_api::{
        API_VERSION, BoxFuture, Manifest, Plugin, PluginError, SandboxError, SandboxExec,
        ShellRequest, ShellResult, ToolCall, ToolCtx, ToolOutput,
    };
    use review_kernel::{Host, LoadError};

    struct FixtureTool {
        manifest: Manifest,
    }

    impl Plugin for FixtureTool {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    impl Tool for FixtureTool {
        fn call<'a>(
            &'a self,
            _ctx: &'a ToolCtx,
            _call: &'a ToolCall,
        ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
            Box::pin(async { Ok(ToolOutput::ok("unused")) })
        }
    }

    struct DummySandbox;

    impl SandboxExec for DummySandbox {
        fn exec(&self, _request: &ShellRequest) -> Result<ShellResult, SandboxError> {
            Ok(ShellResult::new(
                Some(0),
                "",
                false,
                std::time::Duration::from_secs(120),
            ))
        }
    }

    // (a) Every registered built-in tool's live manifest matches its table row.
    #[cfg(feature = "grep")]
    assert!(
        plugin_grep::EFFECTS.is_empty(),
        "FF-0003-1: `grep`'s kernel-owned search handle must not declare an effect"
    );
    let registered = built_in_tools();
    assert_eq!(
        registered.len(),
        BUILT_IN_TOOLS.len(),
        "built_in_tools() and BUILT_IN_TOOLS have different lengths"
    );
    for (reg, row) in registered.iter().zip(BUILT_IN_TOOLS.iter()) {
        let manifest = reg.manifest().expect("built-in tool reported no manifest");
        assert_eq!(manifest.id, row.id);
        assert_eq!(manifest.api, API_VERSION);
        assert_eq!(manifest.effects.as_slice(), row.effects);
        // (b) No row declares Write, Exec, or Net, and only `shell` declares SandboxedExec.
        for &effect in &manifest.effects {
            assert!(
                !matches!(effect, Effect::Write | Effect::Exec | Effect::Net),
                "built-in tool `{}` declares forbidden effect `{effect}`",
                manifest.id
            );
            if effect == Effect::SandboxedExec {
                #[cfg(feature = "shell")]
                assert_eq!(
                    manifest.id,
                    plugin_shell::ID,
                    "only `shell` may declare `sandboxed-exec`"
                );
                #[cfg(not(feature = "shell"))]
                panic!(
                    "only `shell` may declare `sandboxed-exec`, found `{}`",
                    manifest.id
                );
            }
        }
    }

    // Every registered built-in tool loads cleanly into Host once a sandbox is present.
    let dummy: Arc<dyn SandboxExec> = Arc::new(DummySandbox);
    assert!(Host::load_with_sandbox(registered, Some(Arc::clone(&dummy))).is_ok());

    // Without a sandbox handle, `shell` itself is refused at load when compiled in;
    // when `shell` is compiled out, every remaining built-in tool loads without a sandbox.
    #[cfg(feature = "shell")]
    assert_eq!(
        Host::load(built_in_tools()).err(),
        Some(LoadError::ForbiddenEffect {
            plugin: plugin_shell::ID.into(),
            effect: Effect::SandboxedExec,
        })
    );
    #[cfg(not(feature = "shell"))]
    assert!(Host::load(built_in_tools()).is_ok());

    // (c) A fixture built-in tool declaring Effect::Write, Exec, Net, or SandboxedExec (for a
    // non-shell id) fails Host::load_with_sandbox with LoadError::ForbiddenEffect.
    for effect in [
        Effect::Write,
        Effect::Exec,
        Effect::Net,
        Effect::SandboxedExec,
    ] {
        let result = Host::load_with_sandbox(
            vec![Registered::new(
                Form::BuiltIn,
                PluginSlot::Tool(Box::new(FixtureTool {
                    manifest: Manifest::new("fixture-forbidden-tool", API_VERSION, [effect]),
                })),
            )],
            Some(Arc::clone(&dummy)),
        );
        assert_eq!(
            result.err(),
            Some(LoadError::ForbiddenEffect {
                plugin: "fixture-forbidden-tool".into(),
                effect,
            })
        );
    }
}
