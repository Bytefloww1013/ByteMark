//! Built-in tool table and FF-0003-1 enforcement.
//!
//! Every built-in tool compiled into `bytemark-review` is listed in [`BUILT_IN_TOOLS`] with its
//! declared [`Effect`]s. A compile-time assertion fails the build if any row declares
//! [`Effect::Write`], [`Effect::Exec`], or [`Effect::Net`]. The named test
//! `tools::ff_0003_1_built_in_tools_declare_no_write_exec_or_net` checks that every registered
//! built-in tool's live manifest matches its table row and that a fixture built-in tool declaring
//! `Effect::Write` fails `Host::load` with `LoadError::ForbiddenEffect`.

use plugin_api::{Effect, Form};
use review_kernel::{PluginSlot, Registered};

/// Every built-in tool and its declared effects.
pub const BUILT_IN_TOOLS: &[(&str, &[Effect])] = &[
    (plugin_read::ID, &[]),
    (plugin_grep::ID, &[]),
    (plugin_find::ID, &[]),
    (plugin_jq::ID, &[]),
];

const fn assert_no_forbidden_effects(table: &[(&str, &[Effect])]) {
    let mut i = 0;
    while i < table.len() {
        let effects = table[i].1;
        let mut j = 0;
        while j < effects.len() {
            match effects[j] {
                Effect::Write | Effect::Exec | Effect::Net => {
                    panic!(
                        "FF-0003-1: a built-in tool declared a forbidden effect (write, exec, or net)"
                    );
                }
                Effect::SandboxedExec => {}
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
    vec![
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(plugin_read::ReadTool::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(plugin_grep::GrepTool::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(plugin_find::FindTool::new())),
        ),
        Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(plugin_jq::JqTool::new())),
        ),
    ]
}

#[cfg(test)]
#[test]
fn ff_0003_1_built_in_tools_declare_no_write_exec_or_net() {
    use plugin_api::{
        API_VERSION, BoxFuture, Manifest, Plugin, PluginError, Tool, ToolCall, ToolCtx, ToolOutput,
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

    // (a) Every registered built-in tool's live manifest matches its table row.
    let registered = built_in_tools();
    assert_eq!(
        registered.len(),
        BUILT_IN_TOOLS.len(),
        "built_in_tools() and BUILT_IN_TOOLS have different lengths"
    );
    for (entry, &(table_id, table_effects)) in registered.iter().zip(BUILT_IN_TOOLS.iter()) {
        let manifest = entry
            .manifest()
            .expect("built-in tool reported no manifest");
        assert_eq!(manifest.id, table_id);
        assert_eq!(manifest.api, API_VERSION);
        assert_eq!(manifest.effects.as_slice(), table_effects);
        // (b) No row declares Write, Exec, or Net.
        for &effect in &manifest.effects {
            assert!(
                !matches!(effect, Effect::Write | Effect::Exec | Effect::Net),
                "built-in tool `{}` declares forbidden effect `{effect}`",
                manifest.id
            );
        }
    }

    // Every registered built-in tool loads cleanly into Host.
    assert!(Host::load(registered).is_ok());

    // (c) A fixture built-in tool declaring Effect::Write (and Exec/Net) fails Host::load with
    // LoadError::ForbiddenEffect.
    for effect in [Effect::Write, Effect::Exec, Effect::Net] {
        let result = Host::load(vec![Registered::new(
            Form::BuiltIn,
            PluginSlot::Tool(Box::new(FixtureTool {
                manifest: Manifest::new("fixture-forbidden-tool", API_VERSION, [effect]),
            })),
        )]);
        assert_eq!(
            result.err(),
            Some(LoadError::ForbiddenEffect {
                plugin: "fixture-forbidden-tool".into(),
                effect,
            })
        );
    }
}
