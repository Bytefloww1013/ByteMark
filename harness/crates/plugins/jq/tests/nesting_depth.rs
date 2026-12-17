//! Regression tests for deep jq filter nesting through the public `JqTool` entry point.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use plugin_api::{
    RepoFiles, RepoListing, RepoPath, RepoReadError, Tool, ToolCall, ToolCtx, ToolStatus,
};
use plugin_jq::JqTool;

const MAX_FILTER_BYTES: usize = 4096;
const CHILD_FILTER_ENV: &str = "BYTEMARK_JQ_NESTING_CHILD_FILTER";
const CHILD_STACK_ENV: &str = "BYTEMARK_JQ_NESTING_CHILD_STACK";

const SHAPES: &[&str] = &[
    "unary", "paren", "array", "plus", "comma", "pipe", "mixneg", "try", "if", "def", "interp",
    "obj", "index", "reduce", "foreach", "opt", "alt", "and", "or", "cmp",
];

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
}

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = Box::pin(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match Pin::as_mut(&mut fut).poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("plugin-jq call returned a pending future"),
    }
}

fn call_jq(filter: &str) -> plugin_api::ToolOutput {
    let files = BTreeMap::from([("data.json".into(), b"1".to_vec())]);
    let ctx = ToolCtx::new(16_384).with_repo(Arc::new(MockRepo { files }));
    let args = serde_json::json!({
        "path": "data.json",
        "filter": filter,
    })
    .to_string();
    let call = ToolCall::new("c1", "jq", args);
    let tool = JqTool::new();
    block_on(tool.call(&ctx, &call)).expect("plugin call returned Err")
}

fn make_filter(shape: &str, n: usize) -> String {
    match shape {
        "unary" => format!("{}1", "-".repeat(n)),
        "paren" => format!("{}1{}", "(".repeat(n), ")".repeat(n)),
        "array" => format!("{}1{}", "[".repeat(n), "]".repeat(n)),
        "plus" => format!("1{}", "+1".repeat(n)),
        "comma" => format!("1{}", ",1".repeat(n)),
        "pipe" => format!("1{}", "|.".repeat(n)),
        "mixneg" => format!("{}1{}", "-(".repeat(n), ")".repeat(n)),
        "try" => format!("{}1", "try ".repeat(n)),
        "if" => format!("{}1{}", "if . then ".repeat(n), " else 0 end".repeat(n)),
        "def" => format!("{}.{}", "def f:".repeat(n), ";.".repeat(n)),
        "interp" => format!("{}\"a\"{}", "\"\\(".repeat(n), ")\"".repeat(n)),
        "obj" => format!("{}1{}", "{a:".repeat(n), "}".repeat(n)),
        "index" => format!("{}0{}", ".[".repeat(n), "]".repeat(n)),
        "reduce" => format!("{}0{}", "reduce . as $x (0; ".repeat(n), ")".repeat(n)),
        "foreach" => format!("{}0{}", "foreach . as $x (0; .; ".repeat(n), ")".repeat(n)),
        "opt" => format!("1{}", "?".repeat(n)),
        "alt" => format!("1{}", "//1".repeat(n)),
        "and" => format!("1{}", " and 1".repeat(n)),
        "or" => format!("1{}", " or 1".repeat(n)),
        "cmp" => format!("1{}", "<1".repeat(n)),
        other => panic!("unknown shape {other}"),
    }
}

fn max_depth(shape: &str) -> usize {
    let mut lo = 0usize;
    let mut hi = 8192usize;
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if make_filter(shape, mid).len() <= MAX_FILTER_BYTES {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

fn run_child(exe: &std::path::Path, filter: &str, stack_bytes: usize) -> std::process::Output {
    Command::new(exe)
        .arg("--exact")
        .arg("nesting_depth_child")
        .arg("--nocapture")
        .env(CHILD_FILTER_ENV, filter)
        .env(CHILD_STACK_ENV, stack_bytes.to_string())
        .output()
        .expect("spawn nesting depth child")
}

#[test]
fn nesting_depth_child() {
    let Ok(filter) = std::env::var(CHILD_FILTER_ENV) else {
        return;
    };
    let stack_bytes: usize = std::env::var(CHILD_STACK_ENV)
        .expect("child stack size is set")
        .parse()
        .expect("child stack size is a number");
    let out = std::thread::Builder::new()
        .name("jq-child-caller".to_string())
        .stack_size(stack_bytes)
        .spawn(move || call_jq(&filter))
        .expect("spawn child caller thread")
        .join()
        .expect("child caller thread panicked");
    assert!(
        out.status == ToolStatus::Ok || out.status == ToolStatus::Error,
        "unexpected tool status {:?}: {}",
        out.status,
        out.text
    );
    println!(
        "jq_child_completed status={:?} output_bytes={}",
        out.status,
        out.text.len()
    );
    if out.status == ToolStatus::Error {
        println!("jq_child_error={}", out.text);
    }
}

#[test]
fn max_length_shapes_return_result_or_tool_error_without_aborting() {
    let exe = std::env::current_exe().expect("test executable path");
    for &shape in SHAPES {
        let depth = max_depth(shape);
        let filter = make_filter(shape, depth);
        assert!(
            filter.len() <= MAX_FILTER_BYTES,
            "{shape} overflows filter limit"
        );
        assert!(
            make_filter(shape, depth + 1).len() > MAX_FILTER_BYTES,
            "{shape} depth {depth} is not the maximum"
        );
        if shape == "unary" {
            assert_eq!(depth, 4095);
            assert_eq!(filter.len(), 4096);
        }
        for stack_bytes in [8 * 1024 * 1024, 512 * 1024] {
            let output = run_child(&exe, &filter, stack_bytes);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "{shape} depth {depth} on {stack_bytes}-byte caller stack failed ({:?}): stdout={stdout} stderr={stderr}",
                output.status
            );
            if matches!(shape, "unary" | "pipe" | "comma" | "plus" | "array") {
                assert!(
                    stdout.contains("jq_child_completed status=Ok"),
                    "{shape} depth {depth} lost its result: {stdout}"
                );
            }
            assert!(
                stdout.contains("jq_child_completed status=Ok")
                    || stdout.contains("jq_child_completed status=Error"),
                "{shape} depth {depth} child did not complete: stdout={stdout} stderr={stderr}"
            );
        }
    }
}

const STEP_LIMIT: &str = "jq_child_error=jq filter exceeded the 250000-step evaluation limit";
const TIME_LIMIT: &str = "jq_child_error=jq filter exceeded the 2-second execution time limit";
const STACK_LIMIT: &str = "jq_child_error=jq filter exceeded the evaluation stack limit";

/// Tail calls that a `module` or `import` prefix lets past the static recursion check. Each
/// call binds its arguments to the caller's bindings, so the chain grows on the heap while the
/// stack stays flat. Dropping a long chain overflowed the worker stack and aborted the process.
const TAIL_CALL_SHAPES: &[&str] = &[
    "module {}; def f(g): f(g); f(.)",
    "module {}; def f(g): f(g|g); f(.)",
    "module {}; def f(g): f(g,g); f(.)",
    "module {}; def f(g): f(f(g)); f(.)",
    "module {}; def f(g): f([g]); f(.)",
    "module {}; def f(g): f(def h: g; h); f(.)",
    "module {}; def f(g; h): f(h; g|h); f(.; .)",
    r#"import "foo" as $x; def f(g): f(g|g); f(.)"#,
    r#"module {}; import "foo" as $x; def f(g): f(g|g); f(.)"#,
    "module {}; def @x: @x; @x",
];

/// Tail calls that add many bindings each: one for each argument and one for each variable in
/// scope at the call. The bindings count toward the stack limit, because dropping them needs
/// stack.
fn binding_heavy_shapes() -> Vec<String> {
    let names: Vec<String> = (0..32).map(|i| format!("a{i}")).collect();
    let args = names.join(";");
    let dots = vec!["."; names.len()].join(";");
    let mut shapes = vec![format!("module {{}}; def f({args}): f({args}); f({dots})")];
    shapes.push(format!(
        "module {{}}; def f(g): {}f(g); f(.)",
        ". as $a|".repeat(64)
    ));
    shapes.push(format!(
        "module {{}}; def f(g): reduce . as $a (0; {}f(g)); f(.)",
        ". as $b|".repeat(64)
    ));
    shapes
}

#[test]
fn recursion_behind_a_prefix_returns_a_limit_error_without_aborting() {
    let exe = std::env::current_exe().expect("test executable path");
    let tail_calls = TAIL_CALL_SHAPES
        .iter()
        .map(|shape| (shape.to_string(), STEP_LIMIT));
    let binding_heavy = binding_heavy_shapes()
        .into_iter()
        .map(|shape| (shape, STACK_LIMIT));
    for (filter, limit) in tail_calls.chain(binding_heavy) {
        let output = run_child(&exe, &filter, 8 * 1024 * 1024);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{filter} failed ({:?}): stdout={stdout} stderr={stderr}",
            output.status
        );
        // Under CPU load the time limit can come first.
        assert!(
            stdout.contains(limit) || stdout.contains(TIME_LIMIT),
            "{filter} did not return its limit error: stdout={stdout} stderr={stderr}"
        );
    }
}

#[test]
fn filters_keep_output_at_main_debug_limits() {
    let array_expected = format!("{}1{}", "[".repeat(679), "]".repeat(679));
    let object_expected = format!("{}1{}", "{\"a\":".repeat(504), "}".repeat(504));
    let comma_expected = format!(
        "{}\n[max_outputs limit of 20 reached]",
        vec!["1"; 20].join("\n")
    );
    let cases: Vec<(String, ToolStatus, String)> = vec![
        (make_filter("unary", 806), ToolStatus::Ok, "1".into()),
        (make_filter("paren", 679), ToolStatus::Ok, "1".into()),
        (make_filter("array", 679), ToolStatus::Ok, array_expected),
        (make_filter("plus", 991), ToolStatus::Ok, "992".into()),
        (make_filter("comma", 1014), ToolStatus::Ok, comma_expected),
        (make_filter("pipe", 973), ToolStatus::Ok, "1".into()),
        (make_filter("mixneg", 368), ToolStatus::Ok, "1".into()),
        (make_filter("try", 806), ToolStatus::Ok, "1".into()),
        (make_filter("if", 195), ToolStatus::Ok, "1".into()),
        (make_filter("def", 511), ToolStatus::Ok, "1".into()),
        (make_filter("interp", 614), ToolStatus::Ok, "\"a\"".into()),
        (make_filter("obj", 504), ToolStatus::Ok, object_expected),
        (
            make_filter("index", 448),
            ToolStatus::Error,
            "jq runtime error: \"cannot index 1 with 0\"".into(),
        ),
        (make_filter("reduce", 204), ToolStatus::Ok, "0".into()),
        (make_filter("foreach", 170), ToolStatus::Ok, "0".into()),
        (make_filter("opt", 4095), ToolStatus::Ok, "1".into()),
        (make_filter("alt", 991), ToolStatus::Ok, "1".into()),
        (make_filter("and", 682), ToolStatus::Ok, "true".into()),
        (make_filter("or", 819), ToolStatus::Ok, "true".into()),
        (make_filter("cmp", 991), ToolStatus::Ok, "true".into()),
    ];
    for (filter, expected_status, expected_text) in cases {
        let out = call_jq(&filter);
        assert_eq!(
            out.status,
            expected_status,
            "filter length {}: {}",
            filter.len(),
            out.text
        );
        assert_eq!(
            out.text,
            expected_text,
            "filter length {}: {}",
            filter.len(),
            out.text
        );
    }
}
