//! The `jq` Tool: queries JSON files in the PR head tree with `jaq`, under strict size, output,
//! and execution-time limits, with process-environment and stderr filters removed.

use std::io::{self, Write};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use jaq_core::load::{Arena, File, Loader};
use jaq_core::{Compiler, Ctx, Vars, data, unwrap_valr};
use jaq_json::{Val, read, write};
use plugin_api::{
    API_VERSION, BoxFuture, Manifest, Plugin, PluginError, RepoPath, RepoReadError, Tool, ToolCall,
    ToolCtx, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "jq";

const MAX_BLOB_BYTES: u64 = 1024 * 1024;
const MAX_FILTER_BYTES: usize = 4096;
const DEFAULT_MAX_OUTPUTS: usize = 20;
const MAX_OUTPUTS_CAP: usize = 50;
const MAX_EVAL_TIME: Duration = Duration::from_secs(2);
const MAX_COLLECT_BYTES_CAP: usize = 1024 * 1024;
const KERNEL_OVERFLOW_MARGIN: usize = 4096;

/// Native functions removed from `jaq-std` so a filter cannot read process environment variables
/// or write unredacted text to stderr/logs.
const BLOCKED_STD_FUNS: &[&str] = &["env", "stderr_empty", "debug_empty"];

/// Standard library definitions that call [`BLOCKED_STD_FUNS`].
const BLOCKED_STD_DEFS: &[&str] = &["stderr", "debug", "halt_error"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JqArgs {
    path: String,
    filter: String,
    max_outputs: Option<usize>,
}

/// Queries a JSON file in the PR head tree with a jq filter.
pub struct JqTool {
    manifest: Manifest,
}

impl JqTool {
    pub fn new() -> Self {
        JqTool {
            manifest: Manifest::new(ID, API_VERSION, []),
        }
    }
}

impl Default for JqTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for JqTool {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

impl Tool for JqTool {
    fn call<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<ToolOutput, PluginError>> {
        Box::pin(async move { Ok(run(ctx, &call.arguments)) })
    }
}

fn run(ctx: &ToolCtx, raw_args: &str) -> ToolOutput {
    let Some(repo) = ctx.repo() else {
        return ToolOutput::error("no repository is open for this review");
    };
    let args: JqArgs = match serde_json::from_str(raw_args) {
        Ok(args) => args,
        Err(err) => return ToolOutput::error(format!("invalid arguments for `jq`: {err}")),
    };
    let path = match RepoPath::new(&args.path) {
        Ok(path) => path,
        Err(reason) => return ToolOutput::error(format!("invalid `path`: {reason}")),
    };
    if args.filter.trim().is_empty() {
        return ToolOutput::error("`filter` must not be empty");
    }
    if args.filter.len() > MAX_FILTER_BYTES {
        return ToolOutput::error(format!(
            "`filter` is longer than the {MAX_FILTER_BYTES}-byte limit"
        ));
    }
    let max_outputs = args.max_outputs.unwrap_or(DEFAULT_MAX_OUTPUTS);
    if max_outputs == 0 || max_outputs > MAX_OUTPUTS_CAP {
        return ToolOutput::error(format!(
            "`max_outputs` must be between 1 and {MAX_OUTPUTS_CAP}"
        ));
    }

    let bytes = match repo.read_file(&path, MAX_BLOB_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return ToolOutput::error(format!("file `{path}` was not found in the PR head tree"));
        }
        Err(RepoReadError::NotAFile(what)) => {
            return ToolOutput::error(format!(
                "cannot read `{path}`: it is {what}, not a regular file"
            ));
        }
        Err(RepoReadError::TooLarge { cap }) => {
            return ToolOutput::error(format!(
                "cannot read `{path}`: the file is larger than the {cap}-byte cap"
            ));
        }
        Err(err) => return ToolOutput::error(format!("cannot read `{path}`: {err}")),
    };

    // Allow slightly more than the kernel bound so the kernel records exact `bytes_cut` when the
    // formatted result exceeds the bound, while still preventing unbounded memory allocation.
    let collect_cap = usize::try_from(ctx.output_bound())
        .unwrap_or(MAX_COLLECT_BYTES_CAP)
        .saturating_add(KERNEL_OVERFLOW_MARGIN)
        .min(MAX_COLLECT_BYTES_CAP);

    let filter_src = args.filter;
    let (tx, rx) = mpsc::sync_channel(1);
    let spawned = thread::Builder::new()
        .name("plugin-jq-eval".into())
        .spawn(move || {
            let result = eval_jq(&bytes, &filter_src, max_outputs, collect_cap);
            let _ = tx.send(result);
        });
    if let Err(err) = spawned {
        return ToolOutput::error(format!("cannot start jq evaluation: {err}"));
    }

    match rx.recv_timeout(MAX_EVAL_TIME) {
        Ok(Ok(text)) => ToolOutput::ok(text),
        Ok(Err(message)) => ToolOutput::error(message),
        Err(mpsc::RecvTimeoutError::Timeout) => ToolOutput::error(format!(
            "jq filter exceeded the {}-second execution time limit",
            MAX_EVAL_TIME.as_secs()
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            ToolOutput::error("jq evaluation stopped before producing a result")
        }
    }
}

fn eval_jq(
    bytes: &[u8],
    filter_src: &str,
    max_outputs: usize,
    collect_cap: usize,
) -> Result<String, String> {
    let input =
        read::parse_single(bytes).map_err(|err| format!("file is not valid JSON: {err}"))?;

    let defs = jaq_core::defs()
        .chain(jaq_std::defs().filter(|def| !BLOCKED_STD_DEFS.contains(&def.name)))
        .chain(jaq_json::defs());
    let funs = jaq_core::funs()
        .chain(
            jaq_std::funs::<data::JustLut<Val>>()
                .filter(|(name, _, _)| !BLOCKED_STD_FUNS.contains(name)),
        )
        .chain(jaq_json::funs());

    let loader = Loader::new(defs);
    let arena = Arena::default();
    let program = File {
        code: filter_src,
        path: (),
    };
    let modules = loader.load(&arena, program).map_err(|errs| {
        let noun = if errs.len() == 1 { "error" } else { "errors" };
        format!("invalid jq filter ({} parse {noun})", errs.len())
    })?;
    let filter = Compiler::<_, data::JustLut<Val>>::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(|errs| {
            let noun = if errs.len() == 1 { "error" } else { "errors" };
            format!("cannot compile jq filter ({} {noun})", errs.len())
        })?;

    let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new([]));
    let deadline = Instant::now() + MAX_EVAL_TIME;
    let pp = write::Pp::default();
    let mut writer = BoundedWriter::new(collect_cap);
    let mut capped_outputs = false;

    for (count, item) in filter.id.run((ctx, input)).map(unwrap_valr).enumerate() {
        if Instant::now() > deadline {
            return Err(format!(
                "jq filter exceeded the {}-second execution time limit",
                MAX_EVAL_TIME.as_secs()
            ));
        }
        let val = item.map_err(|err| format!("jq runtime error: {err}"))?;
        if count >= max_outputs {
            capped_outputs = true;
            break;
        }
        if count > 0 && writer.push_byte(b'\n').is_err() {
            break;
        }
        if write::write(&mut writer, &pp, 0, &val).is_err() {
            break;
        }
    }

    let mut out = String::from_utf8_lossy(&writer.buf).into_owned();
    if capped_outputs && !writer.hit_cap {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("[outputs capped at {max_outputs} values]"));
    }
    Ok(out)
}

struct BoundedWriter {
    buf: Vec<u8>,
    cap: usize,
    hit_cap: bool,
}

impl BoundedWriter {
    fn new(cap: usize) -> Self {
        BoundedWriter {
            buf: Vec::new(),
            cap,
            hit_cap: false,
        }
    }

    fn push_byte(&mut self, b: u8) -> io::Result<()> {
        if self.buf.len() >= self.cap {
            self.hit_cap = true;
            return Err(io::Error::other("output collection cap reached"));
        }
        self.buf.push(b);
        Ok(())
    }
}

impl Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let remaining = self.cap.saturating_sub(self.buf.len());
        if data.len() <= remaining {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        } else {
            self.buf.extend_from_slice(&data[..remaining]);
            self.hit_cap = true;
            Err(io::Error::other("output collection cap reached"))
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use plugin_api::{RepoFiles, RepoListing, ToolStatus};

    use super::*;

    struct MockRepo {
        files: BTreeMap<String, Vec<u8>>,
    }

    impl RepoFiles for MockRepo {
        fn base_sha(&self) -> &str {
            "0000000000000000000000000000000000000001"
        }

        fn head_sha(&self) -> &str {
            "0000000000000000000000000000000000000002"
        }

        fn list_tree(&self, _prefix: Option<&RepoPath>) -> Result<RepoListing, RepoReadError> {
            Ok(RepoListing::new(Vec::new(), false))
        }

        fn read_file(&self, path: &RepoPath, cap: u64) -> Result<Option<Vec<u8>>, RepoReadError> {
            match self.files.get(path.as_str()) {
                Some(bytes) if bytes.len() as u64 > cap => Err(RepoReadError::TooLarge { cap }),
                Some(bytes) => Ok(Some(bytes.clone())),
                None => Ok(None),
            }
        }

        fn read_blob(&self, _oid: &str, _cap: u64) -> Result<Vec<u8>, RepoReadError> {
            Err(RepoReadError::Git("unused".into()))
        }
    }

    fn mock_ctx() -> ToolCtx {
        let files = BTreeMap::from([
            (
                "workflows/default.json".into(),
                br#"{"name":"default","items":[1,2,3,4,5]}"#.to_vec(),
            ),
            ("bad.json".into(), b"{not json".to_vec()),
        ]);
        ToolCtx::new(16_384).with_repo(Arc::new(MockRepo { files }))
    }

    #[test]
    fn queries_json_and_caps_outputs() {
        let ctx = mock_ctx();
        let name = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":".name"}"#,
        );
        assert_eq!(name.status, ToolStatus::Ok, "{}", name.text);
        assert_eq!(name.text, "\"default\"");

        let capped = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":".items[]","max_outputs":2}"#,
        );
        assert_eq!(capped.status, ToolStatus::Ok, "{}", capped.text);
        assert_eq!(capped.text, "1\n2\n[outputs capped at 2 values]");
    }

    #[test]
    fn blocks_env_stderr_debug_and_handles_runaway_stream() {
        let ctx = mock_ctx();
        for blocked in ["env", "stderr", "debug"] {
            let attempt = run(
                &ctx,
                &format!(r#"{{"path":"workflows/default.json","filter":"{blocked}"}}"#),
            );
            assert_eq!(
                attempt.status,
                ToolStatus::Error,
                "{blocked}: {}",
                attempt.text
            );
        }

        let huge_stream = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":"range(1000000)","max_outputs":3}"#,
        );
        assert_eq!(huge_stream.status, ToolStatus::Ok, "{}", huge_stream.text);
        assert_eq!(huge_stream.text, "0\n1\n2\n[outputs capped at 3 values]");
    }

    #[test]
    fn rejects_invalid_json_filter_args_and_missing_repo() {
        let ctx = mock_ctx();
        for bad in [
            r#"{"path":"bad.json","filter":"."}"#,
            r#"{"path":"missing.json","filter":"."}"#,
            r#"{"path":"workflows/default.json","filter":""}"#,
            r#"{"path":"workflows/default.json","filter":"["}"#,
            r#"{"path":"workflows/default.json","filter":".","max_outputs":0}"#,
            r#"{"path":"workflows/default.json","filter":".","max_outputs":51}"#,
        ] {
            let out = run(&ctx, bad);
            assert_eq!(out.status, ToolStatus::Error, "{bad}: {}", out.text);
        }
        let no_repo = run(&ToolCtx::new(16_384), r#"{"path":"a.json","filter":"."}"#);
        assert_eq!(no_repo.status, ToolStatus::Error);
    }
}
