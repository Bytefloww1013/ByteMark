//! The `jq` Tool: queries JSON files in the PR head tree with `jaq`, under strict size, step,
//! output, and execution-time limits, with process-environment, stderr, debug, and halt filters
//! removed.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::io::{self, Write};
use std::ops::{Add, Div, Mul, Neg, Rem, Sub};
use std::time::{Duration, Instant};

use jaq_core::box_iter::{BoxIter, box_once};
use jaq_core::load::parse::{BinaryOp, Def, Pattern, Term};
use jaq_core::load::{Arena, File, Loader};
use jaq_core::native::{Fun, bome, run as native_run, unary, v};
use jaq_core::{Compiler, Ctx, DataT, Error, Exn, Native, ValR, ValT, ValX, Vars, data, path, val};
use jaq_json::{Num, Val, read, write};
use plugin_api::{
    API_VERSION, BoxFuture, Effect, Manifest, OutputRedactor, Plugin, PluginError, RepoPath,
    RepoReadError, Tool, ToolCall, ToolCtx, ToolDefinition, ToolOutput,
};
use serde::Deserialize;

pub const ID: &str = "jq";
pub const EFFECTS: &[Effect] = &[];

const MAX_BLOB_BYTES: u64 = 1024 * 1024;
const MAX_FILTER_BYTES: usize = 4096;
const DEFAULT_MAX_OUTPUTS: usize = 20;
const MAX_OUTPUTS_CAP: usize = 50;
const MAX_EVAL_TIME: Duration = Duration::from_secs(2);
const MAX_EVAL_STEPS: u64 = 250_000;
const MAX_VALUE_BYTES: usize = 4 * 1024 * 1024;
const MAX_COLLECTION_LEN: usize = 100_000;
const MAX_COLLECT_BYTES_CAP: usize = 1024 * 1024;
const KERNEL_OVERFLOW_MARGIN: usize = 4096;
const BUDGET_HALT_CODE: i32 = 99;
/// Stack size for the worker thread that parses, compiles, evaluates, serializes, and drops jq
/// values. The maximum-length cases in tests/nesting_depth.rs exercise this stack
/// independently of the caller's stack.
///
/// Measured on the debug profile: the deepest 4,096-byte filter, 4,095 unary minus signs, returns
/// on a 44 MiB worker and overflows a 40 MiB one, as on main, so 128 MiB leaves about 2.9x. The
/// deepest filter that carries limit checks, a 2,047-stage pipe, returns on 40 MiB (24 MiB on
/// main). `budget_exceeded` reports the stack limit at three quarters of this size.
const JQ_WORKER_STACK_BYTES: usize = 128 * 1024 * 1024;
/// Worker stack to keep free for each binding that recursion behind a `module`
/// prefix chains on the heap, because dropping the chain recurses once for each binding.
/// Measured on a 128 MiB worker: the debug profile drops 1,016,608 bindings and overflows past
/// that, which is 132 bytes each. The release profile takes at most 34 bytes each.
const BINDING_DROP_STACK_BYTES: usize = 160;

/// Native functions removed from `jaq-std` so a filter cannot read process environment variables,
/// write unredacted text to stderr/logs, or request process exit.
const BLOCKED_STD_FUNS: &[&str] = &["env", "stderr_empty", "debug_empty", "halt"];

/// Standard library definitions that call [`BLOCKED_STD_FUNS`].
const BLOCKED_STD_DEFS: &[&str] = &["stderr", "debug", "halt", "halt_error"];

/// Guarded loop definitions that tick the step and time budget on every recursive iteration.
const GUARDED_CORE_DEFS: &str = r#"
def repeat(f): def rec: __bytemark_tick | (f, rec); rec;
def recurse(f): def rec: __bytemark_tick | (., (f | rec)); rec;
def while(cond; update): def rec: __bytemark_tick | if cond then ., (update | rec) else empty end; rec;
def until(cond; update): def rec: __bytemark_tick | if cond then . else update | rec end; rec;
"#;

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
            manifest: Manifest::new(ID, API_VERSION, EFFECTS.iter().copied()),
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
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            ID,
            "Query a JSON file in the PR head tree with a jq filter.",
            r#"{"type":"object","properties":{"path":{"type":"string","description":"Repository-relative JSON file path"},"filter":{"type":"string","description":"jq filter expression"},"max_outputs":{"type":"integer","minimum":1,"description":"Maximum output items to return"}},"required":["path","filter"],"additionalProperties":false}"#,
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

    let bytes = match repo.read_json_file(&path, MAX_BLOB_BYTES) {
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

    match eval_jq(
        &bytes,
        &args.filter,
        max_outputs,
        ctx.output_bound(),
        ctx.output_redactor(),
    ) {
        Ok((text, truncated)) => {
            let cut = truncated.then_some(text.len());
            ToolOutput::ok(text).with_cuts(cut)
        }
        Err(message) => ToolOutput::error(message),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BudgetError {
    Steps,
    Time,
    Stack,
    CollectionSize,
    StringSize,
}

impl BudgetError {
    fn message(self) -> String {
        match self {
            BudgetError::Steps => {
                format!("jq filter exceeded the {MAX_EVAL_STEPS}-step evaluation limit")
            }
            BudgetError::Time => format!(
                "jq filter exceeded the {}-second execution time limit",
                MAX_EVAL_TIME.as_secs()
            ),
            BudgetError::Stack => "jq filter exceeded the evaluation stack limit".to_string(),
            BudgetError::CollectionSize => {
                format!("jq filter exceeded the {MAX_COLLECTION_LEN}-element collection limit")
            }
            BudgetError::StringSize => {
                format!("jq filter exceeded the {MAX_VALUE_BYTES}-byte string size limit")
            }
        }
    }
}

#[derive(Clone, Copy)]
struct EvalBudget {
    steps: u64,
    // Recursive calls behind a `module` prefix, and bindings still reserved.
    recursive_calls: u64,
    recursive_bindings: usize,
    deadline: Instant,
    stack_start: usize,
    exceeded: Option<BudgetError>,
}

thread_local! {
    // Step-count tests run on their own worker with the wall clock disabled.
    #[cfg(test)]
    static COUNT_STEPS: Cell<Option<u64>> = const { Cell::new(None) };
    static BUDGET: Cell<Option<EvalBudget>> = const { Cell::new(None) };
}

struct BudgetGuard;

impl BudgetGuard {
    fn install(deadline: Instant) -> Self {
        BUDGET.set(Some(EvalBudget {
            steps: 0,
            recursive_calls: 0,
            recursive_bindings: 0,
            deadline,
            stack_start: stack_position(),
            exceeded: None,
        }));
        BudgetGuard
    }
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        #[cfg(test)]
        if COUNT_STEPS.get().is_some() {
            COUNT_STEPS.set(BUDGET.get().map(|b| b.steps));
        }
        BUDGET.set(None);
    }
}

fn deadline_passed(deadline: Instant) -> bool {
    #[cfg(test)]
    if COUNT_STEPS.get().is_some() {
        return false;
    }
    Instant::now() > deadline
}

fn check_step() -> Result<(), BudgetError> {
    let Some(mut b) = BUDGET.get() else {
        return Ok(());
    };
    if let Some(err) = b.exceeded {
        return Err(err);
    }
    b.steps = b.steps.saturating_add(1);
    if b.steps > MAX_EVAL_STEPS {
        b.exceeded = Some(BudgetError::Steps);
        BUDGET.set(Some(b));
        return Err(BudgetError::Steps);
    }
    if deadline_passed(b.deadline) {
        b.exceeded = Some(BudgetError::Time);
        BUDGET.set(Some(b));
        return Err(BudgetError::Time);
    }
    BUDGET.set(Some(b));
    Ok(())
}

fn trip_budget(err: BudgetError) -> BudgetError {
    if let Some(mut b) = BUDGET.get() {
        if b.exceeded.is_none() {
            b.exceeded = Some(err);
            BUDGET.set(Some(b));
        }
        return b.exceeded.unwrap_or(err);
    }
    err
}

// The worker has a fixed, contiguous native stack. Compare addresses on that
// thread only. Leave a quarter of it for jaq to propagate the halt and drop
// iterators. In particular, jaq does not optimize tail calls during updates.
// The bindings that recursion chained on the heap need stack when they drop,
// so `budget_exceeded` counts that stack as used.
//
// The limit checks add stack to each level of recursion, and the limit trips
// before the stack is full. Non-tail recursion behind a `module`
// prefix therefore stops at a lower depth than on main. Measured with
// `module {}; def f: if . == 0 then 0 else (. - 1 | f) + 1 end; N | f`: the
// release profile returns up to N = 23,387 (main: 61,226) and the debug
// profile up to N = 2,625 (main: 6,948). One level deeper, this code returns
// the stack-limit error and main overflows the stack and aborts.
// Even shallow calls can reach this limit within one entry. Tail and non-tail
// calls keep their binding charges until the entry's iterator drops.
#[inline(never)]
fn stack_position() -> usize {
    let marker = 0u8;
    std::ptr::from_ref(&marker).addr()
}

fn budget_exceeded() -> Option<BudgetError> {
    let mut b = BUDGET.get()?;
    if let Some(err) = b.exceeded {
        return Some(err);
    }
    let stack = stack_position().abs_diff(b.stack_start);
    let chain = b
        .recursive_bindings
        .saturating_mul(BINDING_DROP_STACK_BYTES);
    if stack.saturating_add(chain) > JQ_WORKER_STACK_BYTES * 3 / 4 {
        return Some(trip_budget(BudgetError::Stack));
    }
    if deadline_passed(b.deadline) {
        b.exceeded = Some(BudgetError::Time);
        BUDGET.set(Some(b));
        return Some(BudgetError::Time);
    }
    None
}

fn budget_err(err: BudgetError) -> Error<BoundedVal> {
    Error::str(err.message())
}

fn map_val_err(err: Error<Val>) -> Error<BoundedVal> {
    Error::str(err.to_string())
}

/// Wrapper around [`Val`] that enforces the active thread-local step, deadline, and size budgets
/// synchronously inside filter evaluation.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct BoundedVal(Val);

impl fmt::Display for BoundedVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<bool> for BoundedVal {
    fn from(b: bool) -> Self {
        BoundedVal(Val::from(b))
    }
}

impl From<isize> for BoundedVal {
    fn from(i: isize) -> Self {
        BoundedVal(Val::from(i))
    }
}

impl From<usize> for BoundedVal {
    fn from(i: usize) -> Self {
        BoundedVal(Val::from(i))
    }
}

impl From<f64> for BoundedVal {
    fn from(f: f64) -> Self {
        BoundedVal(Val::from(f))
    }
}

impl From<String> for BoundedVal {
    fn from(s: String) -> Self {
        if s.len() > MAX_VALUE_BYTES {
            trip_budget(BudgetError::StringSize);
            return BoundedVal(Val::Null);
        }
        BoundedVal(Val::from(s))
    }
}

impl From<val::Range<BoundedVal>> for BoundedVal {
    fn from(r: val::Range<BoundedVal>) -> Self {
        BoundedVal(Val::from(r.start.map(|v| v.0)..r.end.map(|v| v.0)))
    }
}

impl FromIterator<BoundedVal> for BoundedVal {
    fn from_iter<T: IntoIterator<Item = BoundedVal>>(iter: T) -> Self {
        let mut items = Vec::new();
        for item in iter {
            if check_step().is_err() {
                return BoundedVal(Val::Null);
            }
            if items.len() >= MAX_COLLECTION_LEN {
                trip_budget(BudgetError::CollectionSize);
                return BoundedVal(Val::Null);
            }
            items.push(item.0);
        }
        BoundedVal(Val::Arr(items.into()))
    }
}

impl Add for BoundedVal {
    type Output = ValR<Self>;

    fn add(self, rhs: Self) -> Self::Output {
        check_step().map_err(budget_err)?;
        match (&self.0, &rhs.0) {
            (Val::TStr(l), Val::TStr(r)) | (Val::BStr(l), Val::BStr(r))
                if l.len().saturating_add(r.len()) > MAX_VALUE_BYTES =>
            {
                return Err(budget_err(trip_budget(BudgetError::StringSize)));
            }
            (Val::Arr(l), Val::Arr(r)) if l.len().saturating_add(r.len()) > MAX_COLLECTION_LEN => {
                return Err(budget_err(trip_budget(BudgetError::CollectionSize)));
            }
            (Val::Obj(l), Val::Obj(r)) if l.len().saturating_add(r.len()) > MAX_COLLECTION_LEN => {
                return Err(budget_err(trip_budget(BudgetError::CollectionSize)));
            }
            _ => {}
        }
        (self.0 + rhs.0).map(BoundedVal).map_err(map_val_err)
    }
}

impl Sub for BoundedVal {
    type Output = ValR<Self>;

    fn sub(self, rhs: Self) -> Self::Output {
        check_step().map_err(budget_err)?;
        (self.0 - rhs.0).map(BoundedVal).map_err(map_val_err)
    }
}

fn check_string_repeat_bound(bytes_len: usize, num: &Num) -> Result<(), BudgetError> {
    if bytes_len == 0 {
        return Ok(());
    }
    match num {
        Num::Int(i) if *i > 0 => {
            if (bytes_len as u128).saturating_mul(*i as u128) > MAX_VALUE_BYTES as u128 {
                return Err(trip_budget(BudgetError::StringSize));
            }
        }
        Num::BigInt(bi) => {
            if let Some(i) = num.as_isize() {
                if i > 0 && (bytes_len as u128).saturating_mul(i as u128) > MAX_VALUE_BYTES as u128
                {
                    return Err(trip_budget(BudgetError::StringSize));
                }
            } else if !bi.to_string().starts_with('-') {
                return Err(trip_budget(BudgetError::StringSize));
            }
        }
        _ => {}
    }
    Ok(())
}

impl Mul for BoundedVal {
    type Output = ValR<Self>;

    fn mul(self, rhs: Self) -> Self::Output {
        check_step().map_err(budget_err)?;
        match (&self.0, &rhs.0) {
            (Val::TStr(s) | Val::BStr(s), Val::Num(n))
            | (Val::Num(n), Val::TStr(s) | Val::BStr(s)) => {
                check_string_repeat_bound(s.len(), n).map_err(budget_err)?;
            }
            (Val::Obj(l), Val::Obj(r)) if l.len().saturating_add(r.len()) > MAX_COLLECTION_LEN => {
                return Err(budget_err(trip_budget(BudgetError::CollectionSize)));
            }
            _ => {}
        }
        (self.0 * rhs.0).map(BoundedVal).map_err(map_val_err)
    }
}

impl Div for BoundedVal {
    type Output = ValR<Self>;

    fn div(self, rhs: Self) -> Self::Output {
        check_step().map_err(budget_err)?;
        let res = (self.0 / rhs.0).map_err(map_val_err)?;
        if let Val::Arr(a) = &res
            && a.len() > MAX_COLLECTION_LEN
        {
            return Err(budget_err(trip_budget(BudgetError::CollectionSize)));
        }
        Ok(BoundedVal(res))
    }
}

impl Rem for BoundedVal {
    type Output = ValR<Self>;

    fn rem(self, rhs: Self) -> Self::Output {
        check_step().map_err(budget_err)?;
        (self.0 % rhs.0).map(BoundedVal).map_err(map_val_err)
    }
}

impl Neg for BoundedVal {
    type Output = ValR<Self>;

    fn neg(self) -> Self::Output {
        check_step().map_err(budget_err)?;
        (-self.0).map(BoundedVal).map_err(map_val_err)
    }
}

fn wrap_index(i: isize, len: usize) -> Option<usize> {
    if i >= 0 {
        let u = i as usize;
        (u < len).then_some(u)
    } else {
        len.checked_sub(i.unsigned_abs())
    }
}

fn clamp_bound(
    i: Option<&BoundedVal>,
    len: usize,
    default: usize,
) -> Result<usize, Error<BoundedVal>> {
    match i {
        None | Some(BoundedVal(Val::Null)) => Ok(default),
        Some(v) => {
            let idx = jaq_std::ValT::as_isize(v).ok_or_else(|| Error::typ(v.clone(), "integer"))?;
            let pos = if idx >= 0 {
                (idx as usize).min(len)
            } else {
                len.saturating_sub(idx.unsigned_abs())
            };
            Ok(pos)
        }
    }
}

fn char_slice_range(
    bytes: &[u8],
    start: Option<&BoundedVal>,
    end: Option<&BoundedVal>,
) -> Result<(usize, usize), Error<BoundedVal>> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::str("string is not valid UTF-8"))?;
    let char_count = text.chars().count();
    let from_char = clamp_bound(start, char_count, 0)?;
    let upto_char = clamp_bound(end, char_count, char_count)?;
    let char_to_byte = |c: usize| {
        text.char_indices()
            .nth(c)
            .map_or(bytes.len(), |(idx, _)| idx)
    };
    let from = char_to_byte(from_char);
    let upto = char_to_byte(upto_char);
    Ok((from, upto.saturating_sub(from)))
}

impl ValT for BoundedVal {
    fn from_num(n: &str) -> ValR<Self> {
        check_step().map_err(budget_err)?;
        Val::from_num(n).map(BoundedVal).map_err(map_val_err)
    }

    fn from_map<I: IntoIterator<Item = (Self, Self)>>(iter: I) -> ValR<Self> {
        check_step().map_err(budget_err)?;
        let mut pairs = Vec::new();
        for (k, v) in iter {
            check_step().map_err(budget_err)?;
            if pairs.len() >= MAX_COLLECTION_LEN {
                return Err(budget_err(trip_budget(BudgetError::CollectionSize)));
            }
            pairs.push((k.0, v.0));
        }
        Val::from_map(pairs).map(BoundedVal).map_err(map_val_err)
    }

    fn key_values(self) -> BoxIter<'static, ValR<(Self, Self), Self>> {
        if let Err(err) = check_step() {
            return box_once(Err(budget_err(err)));
        }
        let mut inner = self.0.key_values();
        // jaq drops the errors that `..` and `.[]?` meet, so end after the first limit error.
        let mut done = false;
        Box::new(std::iter::from_fn(move || {
            if done {
                return None;
            }
            if let Err(err) = check_step() {
                done = true;
                return Some(Err(budget_err(err)));
            }
            inner.next().map(|res| match res {
                Ok((k, v)) => Ok((BoundedVal(k), BoundedVal(v))),
                Err(e) => Err(map_val_err(e)),
            })
        }))
    }

    fn values(self) -> Box<dyn Iterator<Item = ValR<Self>>> {
        if let Err(err) = check_step() {
            return box_once(Err(budget_err(err)));
        }
        let mut inner = self.0.values();
        let mut done = false;
        Box::new(std::iter::from_fn(move || {
            if done {
                return None;
            }
            if let Err(err) = check_step() {
                done = true;
                return Some(Err(budget_err(err)));
            }
            inner
                .next()
                .map(|res| res.map(BoundedVal).map_err(map_val_err))
        }))
    }

    fn index(self, index: &Self) -> ValR<Self> {
        check_step().map_err(budget_err)?;
        self.0.index(&index.0).map(BoundedVal).map_err(map_val_err)
    }

    fn range(self, range: val::Range<&Self>) -> ValR<Self> {
        check_step().map_err(budget_err)?;
        let r = range.start.map(|v| &v.0)..range.end.map(|v| &v.0);
        self.0.range(r).map(BoundedVal).map_err(map_val_err)
    }

    fn map_values<'a, I: Iterator<Item = ValX<'a, Self>>>(
        self,
        opt: path::Opt,
        f: impl Fn(Self) -> I,
    ) -> ValX<'a, Self> {
        if check_step().is_err() {
            return Err(Exn::halt(BUDGET_HALT_CODE));
        }
        match self.0 {
            Val::Arr(a) => {
                let mut out = Vec::new();
                for elem in a.iter() {
                    if check_step().is_err() {
                        return Err(Exn::halt(BUDGET_HALT_CODE));
                    }
                    for item in f(BoundedVal(elem.clone())) {
                        let y = item?;
                        if out.len() >= MAX_COLLECTION_LEN {
                            trip_budget(BudgetError::CollectionSize);
                            return Err(Exn::halt(BUDGET_HALT_CODE));
                        }
                        out.push(y.0);
                    }
                }
                Ok(BoundedVal(Val::Arr(out.into())))
            }
            Val::Obj(o) => {
                let mut pairs = Vec::with_capacity(o.len());
                for (k, v) in o.iter() {
                    if check_step().is_err() {
                        return Err(Exn::halt(BUDGET_HALT_CODE));
                    }
                    if let Some(item) = f(BoundedVal(v.clone())).next() {
                        pairs.push((k.clone(), item?.0));
                    }
                }
                Val::from_map(pairs)
                    .map(BoundedVal)
                    .map_err(|e| Exn::from(map_val_err(e)))
            }
            v => opt.fail(BoundedVal(v), |v| {
                Exn::from(Error::typ(v, "iterable (array or object)"))
            }),
        }
    }

    fn map_index<'a, I: Iterator<Item = ValX<'a, Self>>>(
        self,
        index: &Self,
        opt: path::Opt,
        f: impl Fn(Self) -> I,
    ) -> ValX<'a, Self> {
        if check_step().is_err() {
            return Err(Exn::halt(BUDGET_HALT_CODE));
        }
        if let (Val::BStr(_) | Val::TStr(_) | Val::Arr(_), Val::Obj(o)) = (&self.0, &index.0) {
            let start = o.get(&Val::utf8_str("start")).cloned().map(BoundedVal);
            let end = o.get(&Val::utf8_str("end")).cloned().map(BoundedVal);
            return self.map_range(start.as_ref()..end.as_ref(), opt, f);
        }
        match self.0 {
            Val::Obj(o) => {
                let mut pairs = Vec::with_capacity(o.len() + 1);
                let mut found = false;
                for (k, v) in o.iter() {
                    if k == &index.0 {
                        found = true;
                        if let Some(y) = f(BoundedVal(v.clone())).next().transpose()? {
                            pairs.push((k.clone(), y.0));
                        }
                    } else {
                        pairs.push((k.clone(), v.clone()));
                    }
                }
                if !found && let Some(y) = f(BoundedVal(Val::Null)).next().transpose()? {
                    if pairs.len() >= MAX_COLLECTION_LEN {
                        trip_budget(BudgetError::CollectionSize);
                        return Err(Exn::halt(BUDGET_HALT_CODE));
                    }
                    pairs.push((index.0.clone(), y.0));
                }
                Val::from_map(pairs)
                    .map(BoundedVal)
                    .map_err(|e| Exn::from(map_val_err(e)))
            }
            Val::Arr(a) => {
                let Some(idx) = jaq_std::ValT::as_isize(index).and_then(|i| wrap_index(i, a.len()))
                else {
                    return opt.fail(BoundedVal(Val::Arr(a)), |_| {
                        Exn::from(Error::str(format!("index {index} out of bounds")))
                    });
                };
                let mut items = (*a).clone();
                let current = std::mem::take(&mut items[idx]);
                if let Some(y) = f(BoundedVal(current)).next().transpose()? {
                    items[idx] = y.0;
                } else {
                    items.remove(idx);
                }
                Ok(BoundedVal(Val::Arr(items.into())))
            }
            v => opt.fail(BoundedVal(v), |v| {
                Exn::from(Error::typ(v, "iterable (array or object)"))
            }),
        }
    }

    fn map_range<'a, I: Iterator<Item = ValX<'a, Self>>>(
        self,
        range: val::Range<&Self>,
        opt: path::Opt,
        f: impl Fn(Self) -> I,
    ) -> ValX<'a, Self> {
        if check_step().is_err() {
            return Err(Exn::halt(BUDGET_HALT_CODE));
        }
        match self.0 {
            Val::Arr(a) => {
                let from = match clamp_bound(range.start, a.len(), 0) {
                    Ok(v) => v,
                    Err(e) => return opt.fail(BoundedVal(Val::Arr(a)), |_| Exn::from(e)),
                };
                let upto = match clamp_bound(range.end, a.len(), a.len()) {
                    Ok(v) => v,
                    Err(e) => return opt.fail(BoundedVal(Val::Arr(a)), |_| Exn::from(e)),
                };
                let take = upto.saturating_sub(from);
                let slice = BoundedVal(Val::Arr(a[from..from + take].to_vec().into()));
                let replacement = match f(slice).next().transpose()? {
                    Some(BoundedVal(Val::Arr(rep))) => (*rep).clone(),
                    Some(other) => return Err(Exn::from(Error::typ(other, "array"))),
                    None => Vec::new(),
                };
                let new_len = a.len() - take + replacement.len();
                if new_len > MAX_COLLECTION_LEN {
                    trip_budget(BudgetError::CollectionSize);
                    return Err(Exn::halt(BUDGET_HALT_CODE));
                }
                let mut items = (*a).clone();
                items.splice(from..from + take, replacement);
                Ok(BoundedVal(Val::Arr(items.into())))
            }
            Val::TStr(b) => {
                let (skip, take) = match char_slice_range(&b, range.start, range.end) {
                    Ok(pair) => pair,
                    Err(e) => return opt.fail(BoundedVal(Val::TStr(b)), |_| Exn::from(e)),
                };
                let sub = BoundedVal(Val::utf8_str(b[skip..skip + take].to_vec()));
                let rep = match f(sub).next().transpose()? {
                    Some(BoundedVal(Val::TStr(r))) => r.to_vec(),
                    Some(other) => return Err(Exn::from(Error::typ(other, "string"))),
                    None => Vec::new(),
                };
                if b.len() - take + rep.len() > MAX_VALUE_BYTES {
                    trip_budget(BudgetError::StringSize);
                    return Err(Exn::halt(BUDGET_HALT_CODE));
                }
                let mut out = Vec::with_capacity(b.len() - take + rep.len());
                out.extend_from_slice(&b[..skip]);
                out.extend_from_slice(&rep);
                out.extend_from_slice(&b[skip + take..]);
                Ok(BoundedVal(Val::utf8_str(out)))
            }
            Val::BStr(b) => {
                let from = match clamp_bound(range.start, b.len(), 0) {
                    Ok(v) => v,
                    Err(e) => return opt.fail(BoundedVal(Val::BStr(b)), |_| Exn::from(e)),
                };
                let upto = match clamp_bound(range.end, b.len(), b.len()) {
                    Ok(v) => v,
                    Err(e) => return opt.fail(BoundedVal(Val::BStr(b)), |_| Exn::from(e)),
                };
                let take = upto.saturating_sub(from);
                let sub = BoundedVal(Val::byte_str(b[from..from + take].to_vec()));
                let rep = match f(sub).next().transpose()? {
                    Some(BoundedVal(Val::BStr(r))) => r.to_vec(),
                    Some(other) => return Err(Exn::from(Error::typ(other, "string"))),
                    None => Vec::new(),
                };
                if b.len() - take + rep.len() > MAX_VALUE_BYTES {
                    trip_budget(BudgetError::StringSize);
                    return Err(Exn::halt(BUDGET_HALT_CODE));
                }
                let mut out = Vec::with_capacity(b.len() - take + rep.len());
                out.extend_from_slice(&b[..from]);
                out.extend_from_slice(&rep);
                out.extend_from_slice(&b[from + take..]);
                Ok(BoundedVal(Val::byte_str(out)))
            }
            v => opt.fail(BoundedVal(v), |v| Exn::from(Error::typ(v, "array"))),
        }
    }

    fn as_bool(&self) -> bool {
        self.0.as_bool()
    }

    fn into_string(self) -> Self {
        match self.0 {
            Val::BStr(_) | Val::TStr(_) => BoundedVal(self.0.into_string()),
            other => {
                let mut writer = BoundedWriter::new(MAX_VALUE_BYTES);
                if write::write(&mut writer, &write::Pp::default(), 0, &other).is_err() {
                    trip_budget(BudgetError::StringSize);
                    return BoundedVal(Val::Null);
                }
                BoundedVal(Val::utf8_str(writer.buf))
            }
        }
    }
}

impl jaq_std::ValT for BoundedVal {
    fn into_seq<S: FromIterator<Self>>(self) -> Result<S, Self> {
        match self.0 {
            Val::Arr(a) => Ok(a.iter().cloned().map(BoundedVal).collect()),
            other => Err(BoundedVal(other)),
        }
    }

    fn is_int(&self) -> bool {
        jaq_std::ValT::is_int(&self.0)
    }

    fn as_isize(&self) -> Option<isize> {
        jaq_std::ValT::as_isize(&self.0)
    }

    fn as_f64(&self) -> Option<f64> {
        jaq_std::ValT::as_f64(&self.0)
    }

    fn is_utf8_str(&self) -> bool {
        jaq_std::ValT::is_utf8_str(&self.0)
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        jaq_std::ValT::as_bytes(&self.0)
    }

    fn as_sub_str(&self, sub: &[u8]) -> Self {
        BoundedVal(jaq_std::ValT::as_sub_str(&self.0, sub))
    }

    fn from_utf8_bytes(b: impl AsRef<[u8]> + Send + 'static) -> Self {
        if b.as_ref().len() > MAX_VALUE_BYTES {
            trip_budget(BudgetError::StringSize);
            return BoundedVal(Val::Null);
        }
        BoundedVal(jaq_std::ValT::from_utf8_bytes(b))
    }
}

fn val_length(val: &Val) -> ValR<BoundedVal> {
    check_step().map_err(budget_err)?;
    match val {
        Val::Null => Ok(BoundedVal::from(0usize)),
        Val::Num(n) => match n {
            Num::Int(i) => match i.checked_abs() {
                Some(abs) => Ok(BoundedVal(Val::Num(Num::Int(abs)))),
                None => Val::from_num(&i.unsigned_abs().to_string())
                    .map(BoundedVal)
                    .map_err(map_val_err),
            },
            Num::Float(f) => Ok(BoundedVal(Val::Num(Num::Float(f.abs())))),
            Num::Dec(s) => {
                let f = s.parse::<f64>().unwrap_or(f64::NAN).abs();
                Ok(BoundedVal(Val::Num(Num::Float(f))))
            }
            Num::BigInt(bi) => {
                let s = bi.to_string();
                let abs_str = s.strip_prefix('-').unwrap_or(&s);
                Val::from_num(abs_str).map(BoundedVal).map_err(map_val_err)
            }
        },
        Val::TStr(s) => {
            let count = String::from_utf8_lossy(s).chars().count();
            Ok(BoundedVal::from(count))
        }
        Val::BStr(b) => Ok(BoundedVal::from(b.len())),
        Val::Arr(a) => Ok(BoundedVal::from(a.len())),
        Val::Obj(o) => Ok(BoundedVal::from(o.len())),
        Val::Bool(_) => Err(Error::str(format!("{val} has no length"))),
    }
}

fn val_contains(l: &Val, r: &Val) -> Result<bool, BudgetError> {
    check_step()?;
    match (l, r) {
        (Val::BStr(l), Val::BStr(r)) | (Val::TStr(l), Val::TStr(r)) => {
            Ok(r.is_empty() || l.windows(r.len()).any(|w| w == r.as_ref()))
        }
        (Val::Arr(l), Val::Arr(r)) => {
            for r_item in r.iter() {
                let mut matched = false;
                for l_item in l.iter() {
                    if val_contains(l_item, r_item)? {
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Val::Obj(l), Val::Obj(r)) => {
            for (k, r_val) in r.iter() {
                let Some(l_val) = l.get(k) else {
                    return Ok(false);
                };
                if !val_contains(l_val, r_val)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(l == r),
    }
}

fn val_has(v: &Val, k: &Val) -> ValR<BoundedVal> {
    check_step().map_err(budget_err)?;
    match (v, k) {
        (Val::Obj(o), key) => Ok(BoundedVal::from(o.contains_key(key))),
        (Val::Arr(a), Val::Num(n)) => {
            let has = n
                .as_isize()
                .is_some_and(|i| i >= 0 && (i as usize) < a.len());
            Ok(BoundedVal::from(has))
        }
        (Val::Null, _) => Ok(BoundedVal::from(false)),
        _ => Err(Error::index(BoundedVal(v.clone()), BoundedVal(k.clone()))),
    }
}

fn val_indices(x: &Val, y: &Val) -> ValR<BoundedVal> {
    check_step().map_err(budget_err)?;
    let mut out = Vec::new();
    match (x, y) {
        (Val::TStr(_), Val::TStr(needle)) | (Val::BStr(_), Val::BStr(needle))
            if needle.is_empty() => {}
        (Val::TStr(hay), Val::TStr(needle)) => {
            let hay_str = String::from_utf8_lossy(hay);
            let needle_bytes = needle.as_ref();
            for (char_idx, (byte_idx, _)) in hay_str.char_indices().enumerate() {
                check_step().map_err(budget_err)?;
                if hay.get(byte_idx..byte_idx + needle_bytes.len()) == Some(needle_bytes) {
                    if out.len() >= MAX_COLLECTION_LEN {
                        return Err(budget_err(trip_budget(BudgetError::CollectionSize)));
                    }
                    out.push(Val::from(char_idx as isize));
                }
            }
        }
        (Val::BStr(hay), Val::BStr(needle)) => {
            for (idx, w) in hay.windows(needle.len()).enumerate() {
                check_step().map_err(budget_err)?;
                if w == needle.as_ref() {
                    if out.len() >= MAX_COLLECTION_LEN {
                        return Err(budget_err(trip_budget(BudgetError::CollectionSize)));
                    }
                    out.push(Val::from(idx as isize));
                }
            }
        }
        (Val::Arr(_), Val::Arr(needle)) if needle.is_empty() => {}
        (Val::Arr(hay), Val::Arr(needle)) => {
            for (idx, w) in hay.windows(needle.len()).enumerate() {
                check_step().map_err(budget_err)?;
                if w == needle.as_slice() {
                    if out.len() >= MAX_COLLECTION_LEN {
                        return Err(budget_err(trip_budget(BudgetError::CollectionSize)));
                    }
                    out.push(Val::from(idx as isize));
                }
            }
        }
        (Val::Arr(hay), needle) => {
            for (idx, item) in hay.iter().enumerate() {
                check_step().map_err(budget_err)?;
                if item == needle {
                    if out.len() >= MAX_COLLECTION_LEN {
                        return Err(budget_err(trip_budget(BudgetError::CollectionSize)));
                    }
                    out.push(Val::from(idx as isize));
                }
            }
        }
        _ => return Err(Error::index(BoundedVal(x.clone()), BoundedVal(y.clone()))),
    }
    Ok(BoundedVal(Val::Arr(out.into())))
}

fn val_to_bytes(val: &Val, out: &mut Vec<u8>) -> Result<(), Error<BoundedVal>> {
    check_step().map_err(budget_err)?;
    match val {
        Val::Num(n) => {
            let byte = n
                .as_isize()
                .and_then(|i| u8::try_from(i).ok())
                .ok_or_else(|| Error::str(format!("cannot convert {val} to bytes")))?;
            if out.len() >= MAX_VALUE_BYTES {
                return Err(budget_err(trip_budget(BudgetError::StringSize)));
            }
            out.push(byte);
            Ok(())
        }
        Val::BStr(b) | Val::TStr(b) => {
            if out.len().saturating_add(b.len()) > MAX_VALUE_BYTES {
                return Err(budget_err(trip_budget(BudgetError::StringSize)));
            }
            out.extend_from_slice(b);
            Ok(())
        }
        Val::Arr(a) => {
            for item in a.iter() {
                val_to_bytes(item, out)?;
            }
            Ok(())
        }
        _ => Err(Error::str(format!("cannot convert {val} to bytes"))),
    }
}

trait BoundedValExt: jaq_std::ValT {
    fn as_val(&self) -> &Val;
    fn from_val(v: Val) -> Self;
}

impl BoundedValExt for BoundedVal {
    fn as_val(&self) -> &Val {
        &self.0
    }

    fn from_val(v: Val) -> Self {
        BoundedVal(v)
    }
}

fn bounded_json_funs<D: DataT>() -> impl Iterator<Item = Fun<D>>
where
    for<'a> D::V<'a>: BoundedValExt,
{
    bounded_json_funs_raw::<D>()
        .into_vec()
        .into_iter()
        .map(native_run)
}

fn bounded_json_funs_raw<D: DataT>() -> Box<[jaq_core::native::Filter<jaq_core::RunPtr<D>>]>
where
    for<'a> D::V<'a>: BoundedValExt,
{
    fn map_err_for<V: BoundedValExt>(err: Error<BoundedVal>) -> Error<V> {
        Error::str(err.to_string())
    }
    fn map_res_for<V: BoundedValExt>(res: ValR<BoundedVal>) -> ValR<V> {
        res.map(|b| V::from_val(b.0)).map_err(map_err_for)
    }
    Box::new([
        ("__bytemark_tick", v(0), |cv| {
            if check_step().is_err() {
                box_once(Err(Exn::halt(BUDGET_HALT_CODE)))
            } else {
                box_once(Ok(cv.1))
            }
        }),
        ("fromjson", v(0), |cv| {
            if let Err(err) = check_step() {
                return box_once(Err(Exn::from(Error::str(err.message()))));
            }
            let bytes = match cv.1.as_val().try_as_utf8_bytes_owned() {
                Ok(b) => b,
                Err(e) => return box_once(Err(Exn::from(Error::str(e.to_string())))),
            };
            let display = cv.1.to_string();
            let iter = jaq_json::bytes_valrs(bytes, move |s| {
                Box::new(read::parse_many(s).map(move |r| {
                    r.map_err(|e| Error::str(format!("cannot parse {display} as JSON: {e}")))
                }))
            });
            Box::new(iter.map(|r| {
                check_step().map_err(|err| Exn::from(Error::str(err.message())))?;
                r.map(BoundedValExt::from_val)
                    .map_err(|e| Exn::from(Error::str(e.to_string())))
            }))
        }),
        ("tojson", v(0), |cv| {
            if let Err(err) = check_step() {
                return box_once(Err(Exn::from(Error::str(err.message()))));
            }
            let mut writer = BoundedWriter::new(MAX_VALUE_BYTES);
            if write::write(&mut writer, &write::Pp::default(), 0, cv.1.as_val()).is_err() {
                return box_once(Err(Exn::from(Error::str(
                    trip_budget(BudgetError::StringSize).message(),
                ))));
            }
            bome(Ok(BoundedValExt::from_val(Val::utf8_str(writer.buf))))
        }),
        ("tobytes", v(0), |cv| {
            let mut buf = Vec::new();
            bome(
                val_to_bytes(cv.1.as_val(), &mut buf)
                    .map(|()| BoundedValExt::from_val(Val::byte_str(buf)))
                    .map_err(map_err_for),
            )
        }),
        ("length", v(0), |cv| {
            bome(map_res_for(val_length(cv.1.as_val())))
        }),
        ("contains", v(1), |cv| {
            unary(cv, |x, y| {
                val_contains(x.as_val(), y.as_val())
                    .map(Into::into)
                    .map_err(|e| Error::str(e.message()))
            })
        }),
        ("has", v(1), |cv| {
            unary(cv, |val, k| map_res_for(val_has(val.as_val(), k.as_val())))
        }),
        ("indices", v(1), |cv| {
            unary(cv, |x, y| map_res_for(val_indices(x.as_val(), y.as_val())))
        }),
        ("bsearch", v(1), |cv| {
            unary(cv, |a, x| {
                check_step().map_err(|e| Error::str(e.message()))?;
                match a.as_val() {
                    Val::Arr(arr) => {
                        let idx = match arr.binary_search(x.as_val()) {
                            Ok(i) => i as isize,
                            Err(i) => -1 - i as isize,
                        };
                        Ok(idx.into())
                    }
                    _ => Err(Error::typ(a, "array")),
                }
            })
        }),
    ])
}

// Like jaq's !empty, these names cannot be written as jq identifiers.
const DEADLINE_TICK: &str = "!bytemark_deadline";
const RECURSION_TICK: &str = "!bytemark_recursion";

// A tail call with a filter argument keeps the caller's bindings alive, so recursion behind a
// prefix can grow a chain of bindings on the heap while the stack stays flat. Dropping a long
// chain overflows the worker stack. So count the bindings toward the stack limit, and stop an
// endless recursion at MAX_EVAL_STEPS calls. Both have their own counters, and a terminating
// recursion keeps the step count it has on main.
fn recursion_exceeded(added: &BoundedVal) -> bool {
    if let Some(mut b) = BUDGET.get()
        && b.exceeded.is_none()
    {
        // Scope::instrument passes the count as the code point of a one-character string.
        let added = match &added.0 {
            Val::TStr(s) => std::str::from_utf8(s).ok().and_then(|s| s.chars().next()),
            _ => None,
        };
        let added = added.map_or(usize::MAX, |count| count as usize);
        b.recursive_bindings = b.recursive_bindings.saturating_add(added);
        CHAIN_BINDINGS.set(CHAIN_BINDINGS.get().saturating_add(added));
        b.recursive_calls += 1;
        if b.recursive_calls > MAX_EVAL_STEPS {
            b.exceeded = Some(BudgetError::Steps);
        }
        BUDGET.set(Some(b));
    }
    budget_exceeded().is_some()
}

// Halts the filter once a limit is exceeded and passes the input on otherwise. The recursion
// check takes the number of bindings its call adds as a variable argument.
fn budget_tick<const RECURSION: bool>() -> Fun<data::JustLut<BoundedVal>> {
    fn exceeded<const RECURSION: bool>(ctx: &mut Ctx<'_, data::JustLut<BoundedVal>>) -> bool {
        if RECURSION {
            recursion_exceeded(&ctx.pop_var())
        } else {
            budget_exceeded().is_some()
        }
    }
    let run: jaq_core::RunPtr<data::JustLut<BoundedVal>> = |mut cv| {
        if exceeded::<RECURSION>(&mut cv.0) {
            box_once(Err(Exn::halt(BUDGET_HALT_CODE)))
        } else {
            box_once(Ok(cv.1))
        }
    };
    let native = Native::<data::JustLut<BoundedVal>>::new(run)
        .with_paths(|mut cv| {
            if exceeded::<RECURSION>(&mut cv.0) {
                box_once(Err(Exn::halt(BUDGET_HALT_CODE)))
            } else {
                box_once(Ok(cv.1))
            }
        })
        .with_update(|mut cv, f| {
            if exceeded::<RECURSION>(&mut cv.0) {
                box_once(Err(Exn::halt(BUDGET_HALT_CODE)))
            } else {
                f(cv.1)
            }
        });
    if RECURSION {
        (RECURSION_TICK, v(1), native)
    } else {
        (DEADLINE_TICK, v(0), native)
    }
}

// Wrap only the chain entry. A native argument hides tail calls from jaq,
// so wrapping a tail call would grow the native stack. Even a scoped non-tail
// call can retain its iterator while jaq evaluates the other operand of +.
// Both kinds of call keep their charges until the entry's iterator drops.
// A consumer such as first can drop the iterator before it reaches the end.
const BINDING_SCOPE: &str = "!bytemark_binding_scope";

// Two live iterators can take turns (for example, in a Cartesian product).
// Charge each one only for bindings added while it runs. The budget still
// reserves stack for both chains until their iterators drop.
thread_local! {
    static CHAIN_BINDINGS: Cell<usize> = const { Cell::new(0) };
}

#[derive(Default)]
struct BindingScope(usize);

impl BindingScope {
    fn run<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let enclosing = CHAIN_BINDINGS.replace(self.0);
        let result = f();
        self.0 = CHAIN_BINDINGS.replace(enclosing);
        result
    }
}

impl Drop for BindingScope {
    fn drop(&mut self) {
        if let Some(mut b) = BUDGET.get() {
            b.recursive_bindings = b.recursive_bindings.saturating_sub(self.0);
            BUDGET.set(Some(b));
        }
    }
}

fn scoped_bindings<'a, T: 'a>(start: impl FnOnce() -> BoxIter<'a, T>) -> BoxIter<'a, T> {
    let mut scope = BindingScope::default();
    let mut iter = scope.run(start);
    Box::new(std::iter::from_fn(move || scope.run(|| iter.next())))
}

fn binding_scope() -> Fun<data::JustLut<BoundedVal>> {
    let native = Native::<data::JustLut<BoundedVal>>::new(|mut cv| {
        let (f, ctx) = cv.0.pop_fun();
        scoped_bindings(|| f.run((ctx, cv.1)))
    })
    .with_paths(|mut cv| {
        let (f, ctx) = cv.0.pop_fun();
        scoped_bindings(|| f.paths((ctx, cv.1)))
    })
    .with_update(|mut cv, update| {
        let (f, ctx) = cv.0.pop_fun();
        scoped_bindings(|| f.update((ctx, cv.1), update))
    });
    (BINDING_SCOPE, Box::new([jaq_core::Bind::Fun(())]), native)
}

// Parser::module is private. Split off the same metadata and dependencies, then let
// Loader validate that prefix with the call to the instrumented body. A metadata
// expression can itself contain semicolons (for example, a local definition).
struct ParsedFilter<'a> {
    prefix: &'a str,
    body: Term<&'a str>,
}

fn parse_filter(src: &str) -> Option<ParsedFilter<'_>> {
    use jaq_core::load::{Lexer, Parser, span};
    let tokens = Lexer::new(src).lex().ok()?;
    let mut rest = tokens.as_slice();
    let mut prefix = "";
    while let Some(token) = rest.first() {
        let start = match token.0 {
            "module" if prefix.is_empty() => 1,
            "include" => 2,
            // import "path" as name
            "import" => 4,
            _ => break,
        };
        let end = (start..rest.len()).find(|&i| {
            rest[i].0 == ";"
                && ((i == start && token.0 != "module")
                    || Parser::new(&rest[start..i]).parse(|p| p.term()).is_ok())
        })?;
        prefix = &src[..span(src, rest[end].0).end];
        rest = &rest[end + 1..];
    }
    let term = Parser::new(rest).parse(|p| p.term()).ok()?;
    Some(ParsedFilter { prefix, body: term })
}

type Signature<'a> = (&'a str, usize);

#[derive(Clone)]
enum Definition {
    // Only a filter parameter captures the caller's environment. Value parameters
    // still count toward the call cap but do not link successive environments.
    Active {
        base: Option<usize>,
        recursive: std::rc::Rc<Cell<bool>>,
    },
    ChainEntry,
}

#[derive(Clone, Default)]
struct Scope<'a> {
    definitions: HashMap<Signature<'a>, Definition>,
    // Variables, filter arguments and labels in scope.
    bindings: usize,
    // The original recursion check skipped modules and imports. Data imports are
    // now rejected before evaluation, so only a `module` prefix reaches here: keep
    // its terminating results and enforce the limits at runtime.
    module: bool,
    #[cfg(test)]
    skip_recursion_check: bool,
}

impl<'a> Scope<'a> {
    fn bind(&self, count: usize) -> Self {
        Scope {
            bindings: self.bindings + count,
            ..self.clone()
        }
    }

    // For a recursive call that a prefix lets through, returns the number of
    // bindings the call adds to the chain its callee keeps alive: the callee's
    // arguments and each variable and label bound since its definition.
    // The count is an upper bound.
    fn check_no_recursive_user_defs(&self, call: Signature<'a>) -> Result<Option<usize>, String> {
        #[cfg(test)]
        if self.skip_recursion_check {
            return Ok(None);
        }
        let Some(Definition::Active { base, recursive }) = self.definitions.get(&call) else {
            return Ok(None);
        };
        if !self.module {
            return Err("recursive jq definitions are not allowed".to_string());
        }
        recursive.set(true);
        Ok(Some(base.map_or(0, |defined| self.bindings - defined)))
    }

    // Instruments the computed keys and returns the number of variables the pattern binds.
    fn pattern(&self, pat: &mut Pattern<&'a str>) -> Result<usize, String> {
        let mut bound = 0;
        match pat {
            Pattern::Var(_) => bound = 1,
            Pattern::Arr(items) => {
                for item in items {
                    bound += self.pattern(item)?;
                }
            }
            Pattern::Obj(entries) => {
                for (key, pat) in entries {
                    self.instrument(key)?;
                    bound += self.pattern(pat)?;
                }
            }
        }
        Ok(bound)
    }

    // Puts a limit check in front of a term, so a limit can stop the filter
    // inside a single iterator pull even when no value operation charges a
    // step. A pipe keeps its right operand in tail position.
    //
    // Returns true for a term that needs no check and gets none. Such a term
    // yields at most one value, and each operation in it takes constant time
    // or charges a step, so `check_step` bounds it as on main. Every call,
    // loop and fan-out passes through a term that keeps its check.
    fn instrument(&self, term: &mut Term<&'a str>) -> Result<bool, String> {
        use jaq_core::load::lex::StrPart;
        let mut recursion = None;
        let cheap = match term {
            Term::Id | Term::Num(_) | Term::Break(_) | Term::Var(_) | Term::Arr(None) => true,
            Term::Recurse => false,
            Term::Str(fmt, parts) => {
                if let Some(name) = fmt {
                    recursion = self.check_no_recursive_user_defs((name, 0))?;
                }
                let mut cheap = fmt.is_none();
                for part in parts {
                    if let StrPart::Term(t) = part {
                        self.instrument(t)?;
                        cheap = false;
                    }
                }
                cheap
            }
            Term::Arr(Some(t)) | Term::Neg(t) => self.instrument(t)?,
            Term::Label(_, t) => {
                self.bind(1).instrument(t)?;
                false
            }
            Term::Obj(entries) => {
                let mut cheap = true;
                for (k, v) in entries {
                    cheap &= self.instrument(k)?;
                    if let Some(v) = v {
                        cheap &= self.instrument(v)?;
                    }
                }
                cheap
            }
            Term::BinOp(l, op, r) => {
                let l = self.instrument(l)?;
                let r = match op {
                    BinaryOp::Pipe(Some(pat)) => {
                        let bound = self.pattern(pat)?;
                        self.bind(bound).instrument(r)?
                    }
                    _ => self.instrument(r)?,
                };
                l && r && matches!(op, BinaryOp::Math(_))
            }
            Term::Fold(_, xs, pat, args) => {
                self.instrument(xs)?;
                let scope = self.bind(self.pattern(pat)?);
                for arg in args {
                    scope.instrument(arg)?;
                }
                false
            }
            Term::TryCatch(t, c) => {
                self.instrument(t)?;
                if let Some(c) = c {
                    self.instrument(c)?;
                }
                false
            }
            Term::IfThenElse(branches, els) => {
                for (c, t) in branches {
                    self.instrument(c)?;
                    self.instrument(t)?;
                }
                if let Some(e) = els {
                    self.instrument(e)?;
                }
                false
            }
            Term::Call(name, args) => {
                let sig = (*name, args.len());
                recursion = self.check_no_recursive_user_defs(sig)?;
                for arg in args {
                    self.instrument(arg)?;
                }
                if matches!(self.definitions.get(&sig), Some(Definition::ChainEntry)) {
                    *term = Term::Call(BINDING_SCOPE, vec![std::mem::take(term)]);
                }
                false
            }
            Term::Path(base, path) => {
                let mut cheap = self.instrument(base)?;
                for (part, _) in &mut path.0 {
                    match part {
                        path::Part::Index(i) => cheap &= self.instrument(i)?,
                        path::Part::Range(start, end) => {
                            for i in start.iter_mut().chain(end) {
                                self.instrument(i)?;
                            }
                            cheap = false;
                        }
                    }
                }
                cheap
            }
            Term::Def(defs, body) => {
                // A definition sees itself, its arguments and earlier siblings.
                // Each completed sibling shadows the same enclosing signature.
                let mut scope = self.clone();
                for def in defs {
                    let sig = (def.name, def.args.len());
                    let mut local = scope.bind(def.args.len());
                    for arg in &def.args {
                        local.definitions.remove(&(*arg, 0));
                    }
                    let captures = def.args.iter().any(|arg| !arg.starts_with('$'));
                    let recursive = std::rc::Rc::new(Cell::new(false));
                    local.definitions.insert(
                        sig,
                        Definition::Active {
                            base: captures.then_some(scope.bindings),
                            recursive: recursive.clone(),
                        },
                    );
                    local.instrument(&mut def.body)?;
                    if captures && recursive.get() {
                        scope.definitions.insert(sig, Definition::ChainEntry);
                    } else {
                        scope.definitions.remove(&sig);
                    }
                }
                scope.instrument(body)?;
                false
            }
        };
        if cheap {
            return Ok(true);
        }
        let tick = match recursion {
            // A number literal would charge a step, so the count travels as
            // the code point of a one-character string.
            Some(bindings) => {
                let count = u32::try_from(bindings).ok().and_then(char::from_u32);
                let count = StrPart::Char(count.unwrap_or(char::MAX));
                Term::Call(RECURSION_TICK, vec![Term::Str(None, vec![count])])
            }
            None => Term::Call(DEADLINE_TICK, vec![]),
        };
        *term = Term::BinOp(
            Box::new(tick),
            BinaryOp::Pipe(None),
            Box::new(std::mem::take(term)),
        );
        Ok(false)
    }
}

fn guarded_core_defs() -> Vec<Def<&'static str>> {
    jaq_core::load::parse(GUARDED_CORE_DEFS, |p| p.defs())
        .expect("bundled guarded jq definitions must parse")
}

fn run_on_eval_worker<T: Send>(work: impl FnOnce() -> T + Send) -> Result<T, String> {
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("jq-eval".to_string())
            .stack_size(JQ_WORKER_STACK_BYTES)
            .spawn_scoped(scope, work);
        match handle {
            Ok(handle) => match handle.join() {
                Ok(result) => Ok(result),
                Err(_) => Err("jq evaluation worker panicked".to_string()),
            },
            Err(err) => Err(format!("could not start jq evaluation worker: {err}")),
        }
    })
}

/// Runs the filter and returns its output, and whether the collection cap cut the end of it.
fn eval_jq(
    bytes: &[u8],
    filter_src: &str,
    max_outputs: usize,
    output_bound: u64,
    redactor: Option<&dyn OutputRedactor>,
) -> Result<(String, bool), String> {
    run_on_eval_worker(move || {
        eval_jq_on_worker(
            bytes,
            filter_src,
            max_outputs,
            output_bound,
            redactor,
            #[cfg(test)]
            false,
        )
    })?
}

fn eval_jq_on_worker(
    bytes: &[u8],
    filter_src: &str,
    max_outputs: usize,
    output_bound: u64,
    redactor: Option<&dyn OutputRedactor>,
    #[cfg(test)] skip_recursion_check: bool,
) -> Result<(String, bool), String> {
    let ParsedFilter { prefix, mut body } =
        parse_filter(filter_src).ok_or_else(|| "invalid jq filter (1 parse error)".to_string())?;
    let scope = Scope {
        module: !prefix.is_empty(),
        #[cfg(test)]
        skip_recursion_check,
        ..Scope::default()
    };
    scope.instrument(&mut body)?;
    // Loader accepts parsed definitions in its prelude. Only parse a call to
    // the new definition, so instrumentation never adds source nesting.
    let mut entry = "__bytemark_main".to_owned();
    while filter_src.contains(&entry) {
        entry.push('_');
    }
    let code = format!("{prefix} {entry}");
    let main = Def {
        name: entry.as_str(),
        args: vec![],
        body,
    };

    let input =
        read::parse_single(bytes).map_err(|err| format!("file is not valid JSON: {err}"))?;

    let mut replacements: HashMap<(&'static str, usize), Def<&'static str>> = guarded_core_defs()
        .into_iter()
        .map(|d| ((d.name, d.args.len()), d))
        .collect();
    let mut defs: Vec<_> = jaq_core::defs()
        .map(move |def| {
            replacements
                .remove(&(def.name, def.args.len()))
                .unwrap_or(def)
        })
        .chain(jaq_std::defs().filter(|def| !BLOCKED_STD_DEFS.contains(&def.name)))
        .chain(jaq_json::defs())
        .collect();
    defs.push(main);
    let funs = jaq_core::funs::<data::JustLut<BoundedVal>>()
        .chain(
            jaq_std::funs::<data::JustLut<BoundedVal>>()
                .filter(|(name, _, _)| !BLOCKED_STD_FUNS.contains(name)),
        )
        .chain(bounded_json_funs())
        .chain([
            budget_tick::<false>(),
            budget_tick::<true>(),
            binding_scope(),
        ])
        .collect::<Vec<_>>();

    let loader = Loader::new(defs);
    let arena = Arena::default();
    let program = File {
        code: code.as_str(),
        path: (),
    };
    let modules = loader.load(&arena, program).map_err(|errs| {
        let noun = if errs.len() == 1 { "error" } else { "errors" };
        format!("invalid jq filter ({} parse {noun})", errs.len())
    })?;
    // No data file is ever loaded, so an imported `$name` never has a value. Bound
    // as a global variable, a read made jaq panic; unbound, a read fails to compile
    // with an unclear error. `load::import` passes each data import to the
    // closure, which refuses it, so every data import gets this error instead.
    if jaq_core::load::import(&modules, |_| Err(String::new())).is_err() {
        return Err("jq data imports are not supported".to_string());
    }
    let filter = Compiler::<_, data::JustLut<BoundedVal>>::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(|errs| {
            let noun = if errs.len() == 1 { "error" } else { "errors" };
            format!("cannot compile jq filter ({} {noun})", errs.len())
        })?;

    // Allow slightly more than the kernel bound so the kernel records exact `bytes_cut` when the
    // formatted result exceeds the bound, while still preventing unbounded memory allocation. When
    // the kernel supplies an `OutputRedactor`, add its lookahead margin so secrets straddling
    // `collect_cap` are redacted before any truncation.
    let collect_cap = usize::try_from(output_bound)
        .unwrap_or(MAX_COLLECT_BYTES_CAP)
        .saturating_add(KERNEL_OVERFLOW_MARGIN)
        .min(MAX_COLLECT_BYTES_CAP);
    let plugin_cap_below_bound = (collect_cap as u64) <= output_bound;
    let lookahead = redactor.map_or(0, OutputRedactor::lookahead_bytes);
    let writer_cap = collect_cap.saturating_add(lookahead);

    let _guard = BudgetGuard::install(Instant::now() + MAX_EVAL_TIME);
    let ctx = Ctx::<data::JustLut<BoundedVal>>::new(&filter.lut, Vars::new([]));
    let pp = write::Pp::default();
    let mut writer = BoundedWriter::new(writer_cap);
    let mut iter = filter.id.run((ctx, BoundedVal(input)));
    let mut count = 0usize;
    let mut reached_limit = false;

    while count < max_outputs {
        let Some(item) = iter.next() else {
            break;
        };
        if let Some(err) = budget_exceeded() {
            return Err(err.message());
        }
        let val = match item {
            Ok(val) => val,
            Err(exn) => {
                if let Some(err) = budget_exceeded() {
                    return Err(err.message());
                }
                return match exn.get_err() {
                    Ok(err) => Err(format!("jq runtime error: {err}")),
                    Err(exn) => match exn.get_halt() {
                        Ok(_) => Err("jq filter halted".to_string()),
                        Err(_) => Err("jq runtime error".to_string()),
                    },
                };
            }
        };
        let val_to_write = match redactor {
            Some(redactor) => redact_jaq_val(val.0, redactor)?,
            None => val.0,
        };
        if count > 0 && writer.push_byte(b'\n').is_err() {
            break;
        }
        if write::write(&mut writer, &pp, 0, &val_to_write).is_err() {
            break;
        }
        count += 1;
        if count == max_outputs {
            reached_limit = true;
            break;
        }
    }

    if let Some(err) = budget_exceeded() {
        return Err(err.message());
    }
    let (mut out, truncated) = match redactor {
        Some(redactor) => {
            let finalized = redactor.finalize_bounded(&writer.buf, collect_cap, writer.hit_cap);
            (finalized.text, writer.hit_cap || finalized.truncated)
        }
        None => (
            String::from_utf8_lossy(&writer.buf).into_owned(),
            writer.hit_cap,
        ),
    };
    if truncated && plugin_cap_below_bound {
        return Err(format!(
            "jq output exceeded the {MAX_COLLECT_BYTES_CAP}-byte plugin collection cap"
        ));
    }
    if reached_limit && !truncated {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("[max_outputs limit of {max_outputs} reached]"));
    }
    Ok((out, truncated))
}

fn redact_jaq_val(val: Val, redactor: &dyn OutputRedactor) -> Result<Val, String> {
    check_step().map_err(BudgetError::message)?;
    Ok(match val {
        Val::Null => match redactor.redact_text("null") {
            Some(redacted) => Val::from(redacted),
            None => Val::Null,
        },
        Val::Bool(b) => match redactor.redact_text(if b { "true" } else { "false" }) {
            Some(redacted) => Val::from(redacted),
            None => Val::Bool(b),
        },
        Val::Num(n) => {
            let mut rendered = Vec::new();
            let _ = write::write(
                &mut rendered,
                &write::Pp::default(),
                0,
                &Val::Num(n.clone()),
            );
            let token = String::from_utf8_lossy(&rendered);
            match redactor.redact_text(&token) {
                Some(redacted) => Val::from(redacted),
                None => Val::Num(n),
            }
        }
        Val::TStr(b) => {
            let text = String::from_utf8_lossy(&b);
            match redactor.redact_text(&text) {
                Some(redacted) => Val::from(redacted),
                None => Val::TStr(b),
            }
        }
        Val::BStr(b) => {
            let text = String::from_utf8_lossy(&b);
            match redactor.redact_text(&text) {
                Some(redacted) => Val::from(redacted),
                None => Val::BStr(b),
            }
        }
        Val::Arr(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items.iter() {
                out.push(redact_jaq_val(item.clone(), redactor)?);
            }
            Val::Arr(out.into())
        }
        Val::Obj(obj) => {
            let mut orig_keys = Vec::with_capacity(obj.len());
            let mut values = Vec::with_capacity(obj.len());
            for (k, v) in obj.iter() {
                let key = match k {
                    Val::TStr(b) | Val::BStr(b) => String::from_utf8_lossy(b).into_owned(),
                    other => other.to_string(),
                };
                orig_keys.push(key);
                values.push(redact_jaq_val(v.clone(), redactor)?);
            }
            let new_keys = redactor
                .redact_object_keys(&orig_keys)
                .map_err(|err| format!("jq output redaction failed: {err}"))?;
            let map: jaq_json::Map<_, _> = new_keys
                .into_iter()
                .zip(values)
                .map(|(k, v)| (Val::from(k), v))
                .collect();
            Val::Obj(map.into())
        }
    })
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
    use std::sync::{Arc, mpsc};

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
    }

    fn mock_ctx_with_bound(bound: u64) -> ToolCtx {
        let files = BTreeMap::from([
            (
                "workflows/default.json".into(),
                br#"{"name":"default","items":[1,2,3,4,5]}"#.to_vec(),
            ),
            ("bad.json".into(), b"{not json".to_vec()),
        ]);
        ToolCtx::new(bound).with_repo(Arc::new(MockRepo { files }))
    }

    fn mock_ctx() -> ToolCtx {
        mock_ctx_with_bound(16_384)
    }

    #[test]
    fn reports_the_collection_cap_cut_at_the_end_of_the_output() {
        let bound = 100;
        let cap = bound as usize + KERNEL_OVERFLOW_MARGIN;
        // The output is the string and its quotes.
        for (len, cut) in [(cap - 2, false), (cap - 1, true), (cap * 2, true)] {
            let files = BTreeMap::from([(
                "a.json".into(),
                format!("\"{}\"", "x".repeat(len)).into_bytes(),
            )]);
            let ctx = ToolCtx::new(bound).with_repo(Arc::new(MockRepo { files }));
            let out = run(&ctx, r#"{"path":"a.json","filter":"."}"#);
            assert_eq!(out.status, ToolStatus::Ok, "{}", out.text);
            assert_eq!(out.text.len(), cap.min(len + 2));
            let want: &[usize] = if cut { &[out.text.len()] } else { &[] };
            assert_eq!(out.cuts, want, "{len}");
        }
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

        let len = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":".items | length"}"#,
        );
        assert_eq!(len.status, ToolStatus::Ok, "{}", len.text);
        assert_eq!(len.text, "5");

        let capped = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":".items[]","max_outputs":2}"#,
        );
        assert_eq!(capped.status, ToolStatus::Ok, "{}", capped.text);
        assert_eq!(capped.text, "1\n2\n[max_outputs limit of 2 reached]");
    }

    #[test]
    fn blocks_env_stderr_debug_halt_and_handles_runaway_stream() {
        let ctx = mock_ctx();
        for blocked in ["env", "stderr", "debug", "halt", "halt(0)", "halt_error"] {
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
        assert_eq!(
            huge_stream.text,
            "0\n1\n2\n[max_outputs limit of 3 reached]"
        );
    }

    #[test]
    fn stops_slow_aggregations_and_infinite_loops_synchronously() {
        let time_limit = BudgetError::Time.message();
        // Under CPU load, the two slower filters can hit the wall-clock time limit before the step
        // limit. `indices` reaches the step limit fast enough to assert it strictly, and the 1 MB
        // string case reaches only the time limit, so each limit has a strict case. The five
        // fan-out filters charge no steps, so only the time limit can stop them.
        let fanout = ["(.,.)"; 40].join("|");
        let reduce = format!("reduce ({fanout}) as $x (0; .)");
        let last = format!("last({fanout})");
        let module = format!("module {{}}; {last}");
        let pattern = format!(". as {{({last}):$x}} | $x");
        let object = format!("{{({last}):1}}");
        let cases = [
            (reduce.as_str(), time_limit.clone(), false),
            (last.as_str(), time_limit.clone(), false),
            (module.as_str(), time_limit.clone(), false),
            (pattern.as_str(), time_limit.clone(), false),
            (object.as_str(), time_limit.clone(), false),
            (
                "[range(10000000)] | length",
                BudgetError::CollectionSize.message(),
                false,
            ),
            (
                "reduce range(10000000) as $i (0; . + $i)",
                BudgetError::Steps.message(),
                true,
            ),
            ("until(false; .)", BudgetError::Steps.message(), true),
            (
                "\"a\" * 1000000 | indices(\"b\")",
                BudgetError::Steps.message(),
                false,
            ),
            (
                // Each step scans a 1 MB string, so the time limit stops this filter about 11x
                // sooner than the step limit would. If string `length` gets cheaper, grow the string.
                "(\"a\" * 1000000) as $s | reduce range(10000000) as $i (0; . + ($s | length))",
                time_limit.clone(),
                false,
            ),
            (
                "def spin: spin; spin",
                "recursive jq definitions are not allowed".to_string(),
                false,
            ),
            (
                "try ([range(10000000)]) catch \"escaped\"",
                BudgetError::CollectionSize.message(),
                false,
            ),
            (
                "\"a\" * 1000000000",
                BudgetError::StringSize.message(),
                false,
            ),
        ];
        for (runaway, expected_error, time_limit_ok) in cases {
            let args = serde_json::json!({
                "path": "workflows/default.json",
                "filter": runaway,
            })
            .to_string();
            let (tx, rx) = mpsc::channel();
            let _ = std::thread::spawn(move || {
                let ctx = mock_ctx();
                let _ = tx.send(run(&ctx, &args));
            });
            let out = match rx.recv_timeout(MAX_EVAL_TIME * 10) {
                Ok(out) => out,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("{runaway} did not return within {:?}", MAX_EVAL_TIME * 10)
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("{runaway} worker thread stopped without a result")
                }
            };
            assert_eq!(out.status, ToolStatus::Error, "{runaway}: {}", out.text);
            let accepted = out.text == expected_error || (time_limit_ok && out.text == time_limit);
            assert!(
                accepted,
                "{runaway}: expected {expected_error:?}{}, got {:?}",
                if time_limit_ok { " or time limit" } else { "" },
                out.text
            );
        }
    }

    #[test]
    fn ends_value_iteration_after_the_first_limit_error() {
        // jaq drops the errors that `..` and `.[]?` meet. An iterator that returns the limit
        // error on every later pull then never ends, and one pull runs forever.
        let ones = format!("[{}]", vec!["1"; 300_000].join(","));
        let rows = format!(
            r#"{{"rows":[{}]}}"#,
            vec![r#"{"id":1,"tags":["a","b"]}"#; 30_000].join(",")
        );
        let small = r#"{"a":"abc","b":[1,2,3],"t":true}"#.to_string();
        let stage = r#"(.. | select(type=="boolean")|not|not), ."#;
        let fanout = format!("[{} | empty]", [stage; 22].join("|"));
        let cases = [
            (&ones, "last(..)"),
            (&ones, "last(.[]?)"),
            (&ones, "last(paths)"),
            (&ones, "reduce .[]? as $x (0; .)"),
            (&rows, "[.. | strings] | length"),
            (&small, fanout.as_str()),
            (&small, "module {}; def f: [.[]?,1]|f; []|f"),
        ];
        for (input, filter) in cases {
            let (tx, rx) = mpsc::channel();
            let (input, filter) = (input.clone(), filter.to_string());
            let shown = filter.clone();
            std::thread::spawn(move || {
                let _ = tx.send(eval_jq(input.as_bytes(), &filter, 20, 1024, None));
            });
            let result = rx
                .recv_timeout(MAX_EVAL_TIME * 10)
                .unwrap_or_else(|_| panic!("{shown} did not return within the bound"));
            // Under CPU load the time limit can come before the step limit.
            let error = result.unwrap_err();
            assert!(
                error == BudgetError::Steps.message() || error == BudgetError::Time.message(),
                "{shown}: {error}"
            );
        }
    }

    #[test]
    fn array_subtraction_checks_the_deadline_before_step_256() {
        // Each subtraction rebuilds a set from the original input, even after
        // the first subtraction empties the left side.
        // Permute the integers because jaq builds sets faster from sorted input.
        let input = serde_json::to_vec(
            &(0..160_000u64)
                .map(|i| i * 98_789 % 160_000)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let filter = format!(".{}", "-.".repeat(255));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(eval_jq(&input, &filter, 20, 1024, None).map(|(text, _)| text));
        });
        let result = rx.recv_timeout(MAX_EVAL_TIME * 10).unwrap();
        assert!(
            result == Err(BudgetError::Time.message()) || result.as_deref() == Ok("[]"),
            "{result:?}"
        );
    }

    #[test]
    fn deadline_stops_unchecked_recursion() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = run_on_eval_worker(|| {
                eval_jq_on_worker(b"1", "def spin: spin; spin", 1, 1024, None, true)
            });
            tx.send(result).unwrap();
        });
        let result = rx.recv_timeout(MAX_EVAL_TIME * 10).unwrap().unwrap();
        assert_eq!(result, Err(BudgetError::Time.message()));
    }

    #[test]
    fn preserves_bindings_and_path_semantics() {
        let query = |filter| eval_jq(br#"{"a":2}"#, filter, 20, 1024, None).map(|(text, _)| text);
        for (filter, expected) in [
            ("module {}; def f: 1; def g: f; def f: 2; g", "1"),
            (
                r#". as {(def f: "a"; def g: f; def f: "b"; g):$x} | $x"#,
                "2",
            ),
            (
                "module {}; def f: if . == 0 then . else .-1|f end; 3|f",
                "0",
            ),
            (r#". as {(def __bytemark_tick: empty; "a"):$x} | $x"#, "2"),
            (r#"{(def __bytemark_tick: empty; "a"):.a}"#, r#"{"a":2}"#),
            ("def __bytemark_tick: 3; __bytemark_tick", "3"),
            ("def f(__bytemark_tick): 4; f(.)", "4"),
            ("def __bytemark_main: 5; __bytemark_main", "5"),
            (r#"def f: 1; def g: f; def f: 2; g"#, "1"),
            ("def f: def f: 6; f; f", "6"),
            ("def f: def g(f): f; g(7); f", "7"),
            (".a as $a | {$a}", r#"{"a":2}"#),
            (
                "module {}; def f: if . == 0 then . else (.-1 | f) + 1 end; 3|f",
                "3",
            ),
            (
                "module {}; def f: if type == \"object\" then .a | f else . end; f |= 3",
                r#"{"a":3}"#,
            ),
            ("path(.a)", r#"["a"]"#),
            (".a |= .+1", r#"{"a":3}"#),
        ] {
            assert_eq!(query(filter).as_deref(), Ok(expected), "{filter}");
        }
        for filter in ["path(__bytemark_tick)", "__bytemark_tick |= 5"] {
            assert!(
                query(filter)
                    .unwrap_err()
                    .contains("invalid path expression")
            );
        }
        for filter in [
            "def f: def g: f; g; f",
            "def f: . as {(f):$x} | $x; f",
            "{(def f: f; f):1}",
            ". as {(def f: f; f):$x} | $x",
        ] {
            assert_eq!(
                query(filter).unwrap_err(),
                "recursive jq definitions are not allowed"
            );
        }
        for filter in [
            r#"include "foo"; ."#,
            "def f: g; def g: f; f",
            "def f(g): f(f(g)); f(.)",
            r#"import "foo" as foo; ."#,
            "__bytemark_main",
            "__bytemark_tick1",
        ] {
            assert!(query(filter).is_err(), "{filter}");
        }
    }

    #[test]
    fn stops_recursive_module_calls_that_grow_the_worker_stack() {
        for filter in [
            "module {}; def f: f+1; f",
            "module {}; def spin: spin; spin |= 1",
            r#"module {}; def @x: @x "y\(.)"; @x "z\(.)""#,
        ] {
            let error = eval_jq(b"1", filter, 20, 1024, None).unwrap_err();
            assert!(
                error == BudgetError::Stack.message() || error == BudgetError::Time.message(),
                "{filter}: {error}"
            );
        }
    }

    #[test]
    fn module_recursion_returns_inside_the_stack_limit() {
        // The limit checks add stack to each level. 1,000 levels of non-tail recursion still
        // return on the debug profile, as values, in a collected array and in an update.
        // The wall clock is off, so a slow host cannot fail the test on the time limit.
        for (filter, expected) in [
            (
                "module {}; def f: if . == 0 then 0 else (. - 1 | f) + 1 end; 1000 | f",
                "1000",
            ),
            (
                "module {}; def f: if . == 0 then 0 else [. - 1 | f] end; 1000 | f | flatten",
                "[0]",
            ),
            (
                "module {}; def f: if type == \"array\" and length > 0 then .[0] | f else . end; \
                 reduce range(1000) as $i (0; [.]) | (f |= 7) | flatten",
                "[7]",
            ),
        ] {
            let result = count_steps(b"1", filter).1;
            assert_eq!(result.as_deref(), Ok(expected), "{filter}");
        }
    }

    // Runs a filter with the wall clock off and returns the steps it charged with its result.
    fn count_steps(input: &[u8], filter: &str) -> (u64, Result<String, String>) {
        run_on_eval_worker(|| {
            COUNT_STEPS.set(Some(0));
            let result = eval_jq_on_worker(input, filter, 20, 1024, None, false);
            let result = result.map(|(text, _)| text);
            (COUNT_STEPS.get().unwrap(), result)
        })
        .unwrap()
    }

    #[test]
    fn limits_recursion_behind_a_prefix_apart_from_steps() {
        // An endless tail call charges no step. The count of its calls reaches the limit.
        assert_eq!(
            count_steps(b"1", "module {}; def f(g): f(g); f(.)"),
            (0, Err(BudgetError::Steps.message()))
        );
        // A recursion that ends keeps the step count and the result it has on main, down to the
        // depth the step limit allows.
        assert_eq!(
            count_steps(
                b"1",
                "module {}; def f: if . == 0 then . else .-1|f end; 3|f"
            ),
            (3, Ok("0".to_string()))
        );
        assert_eq!(
            count_steps(
                b"1",
                "module {}; def f(g): if . == 0 then . else .-1 | f(g) end; 249999 | f(.)"
            ),
            (249_999, Ok("0".to_string()))
        );
        assert_eq!(
            count_steps(
                b"1",
                "module {}; def f(g; $n): if $n == 0 then . else f(g; $n - 1) end; f(.; 249999)"
            ),
            (249_999, Ok("1".to_string()))
        );
        // Each call adds 9 bindings here. Dropping 900,000 of them would need more stack than
        // the limit leaves free, so the stack limit ends the recursion first.
        let args = "a;b;c;d;e;g;h;i";
        let dots = ".;.;.;.;.;.;.;.";
        let wide = format!(
            "module {{}}; def f({args}; $n): if $n == 0 then . else f({args}; $n - 1) end; \
             f({dots}; 100000)"
        );
        let (steps, result) = count_steps(b"1", &wide);
        assert_eq!(result, Err(BudgetError::Stack.message()));
        assert!(steps < 100_000, "{steps}");
    }

    #[test]
    fn shallow_calls_release_their_bindings() {
        for (args, call) in [
            ("a;b;c", "f(80;.;.;.)"),
            ("$a;$b;$c", "f(80;.;.;.)"),
            ("a;b;c", "first(f(80;.;.;.))"),
        ] {
            let filter = format!(
                "module {{}}; def f($n;{args}): if $n == 0 then . else f($n-1;{args}) end; \
                 last(range(2000) | {call})"
            );
            assert_eq!(
                count_steps(b"1", &filter),
                (162_000, Ok("1999".into())),
                "{args}"
            );
        }
    }

    #[test]
    fn recursive_loop_bindings_accumulate_within_one_entry() {
        let prefix = "module {}; def f($n;a;b;c): if $n > 0 then f($n-1;a;b;c) elif $n == 0 then .";
        let inside = format!("{prefix} else last(range(2000) | f(80;a;b;c)) end; f(-1;.;.;.)");
        let tail = format!("{prefix} else range(2000) | f(80;a;b;c) end; last(f(-1;.;.;.))");
        assert_eq!(
            count_steps(b"1", &inside).1,
            Err(BudgetError::Stack.message())
        );
        assert_eq!(
            count_steps(b"1", &tail).1,
            Err(BudgetError::Stack.message())
        );
    }

    #[test]
    fn recursive_tree_bindings_accumulate_within_one_entry() {
        let args = "a;b;c;e;g;h;k;l;m;o;p;q";
        let tree = |op, body| {
            format!(
                "module {{}}; def t($d;{args}): if $d == 0 then 1 else \
                 t($d-1;{args}) {op} t($d-1;{args}) end; {body}"
            )
        };
        let sum = tree("+", "t(15;.;.;.;.;.;.;.;.;.;.;.;.)");
        let comma = tree(",", "[t(15;.;.;.;.;.;.;.;.;.;.;.;.)] | length");
        assert_eq!(count_steps(b"1", &sum).1, Err(BudgetError::Stack.message()));
        assert_eq!(
            count_steps(b"1", &comma).1,
            Err(BudgetError::Stack.message())
        );
    }

    #[test]
    fn deadline_checks_preserve_step_counts() {
        let count = count_steps;
        assert_eq!(count(b"1", "__bytemark_tick").0, 1);
        assert_eq!(count(b"1", "[limit(4; repeat(.))]").0, 12);
        assert_eq!(
            count(b"1", "last(limit(130000; repeat(.)))"),
            (MAX_EVAL_STEPS + 1, Err(BudgetError::Steps.message()))
        );
        let rows = format!("[{}]", vec![r#"{"x":1}"#; 60_000].join(","));
        for (filter, expected) in [
            ("map(.x) | length", 180_003),
            ("reduce .[] as $r (0; . + $r.x)", 180_002),
            ("map(select(.x == 1)) | length", 180_003),
        ] {
            let (steps, result) = count(rows.as_bytes(), filter);
            assert_eq!(result.as_deref(), Ok("60000"), "{filter}");
            assert_eq!(steps, expected, "{filter}");
        }
    }

    #[test]
    fn stops_pulling_after_max_outputs_without_evaluating_next_value() {
        let ctx = mock_ctx();
        let out = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":"1, error(\"second\")","max_outputs":1}"#,
        );
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.text);
        assert_eq!(out.text, "1\n[max_outputs limit of 1 reached]");
    }

    #[test]
    fn fromjson_parses_lazily_and_length_handles_isize_min() {
        let ctx = mock_ctx();
        let one = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":"\"1 bad\" | fromjson","max_outputs":1}"#,
        );
        assert_eq!(one.status, ToolStatus::Ok, "{}", one.text);
        assert_eq!(one.text, "1\n[max_outputs limit of 1 reached]");

        let two = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":"\"1 bad\" | fromjson","max_outputs":2}"#,
        );
        assert_eq!(two.status, ToolStatus::Error, "{}", two.text);
        assert!(two.text.contains("cannot parse"), "{}", two.text);

        let sum = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":"[\"1 2 3\" | fromjson] | add","max_outputs":1}"#,
        );
        assert_eq!(sum.status, ToolStatus::Ok, "{}", sum.text);
        assert_eq!(sum.text, "6\n[max_outputs limit of 1 reached]");

        let min_len = run(
            &ctx,
            &serde_json::json!({
                "path": "workflows/default.json",
                "filter": format!("\"{}\" | fromjson | length", isize::MIN),
                "max_outputs": 1,
            })
            .to_string(),
        );
        assert_eq!(min_len.status, ToolStatus::Ok, "{}", min_len.text);
        assert_eq!(
            min_len.text,
            format!(
                "{}\n[max_outputs limit of 1 reached]",
                isize::MIN.unsigned_abs()
            )
        );
    }

    #[test]
    fn returns_explicit_error_when_output_exceeds_plugin_collection_cap_under_large_grant() {
        let ctx = mock_ctx_with_bound(2_000_000);
        let out = run(
            &ctx,
            r#"{"path":"workflows/default.json","filter":"\"a\" * 1100000","max_outputs":1}"#,
        );
        assert_eq!(out.status, ToolStatus::Error, "{}", out.text);
        assert!(out.text.contains("plugin collection cap"), "{}", out.text);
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

    #[test]
    fn rejects_data_imports_and_keeps_module_import_errors() {
        const DATA_IMPORT: &str = "jq data imports are not supported";
        const MODULE_IMPORT: &str = "invalid jq filter (1 parse error)";
        let ctx = mock_ctx();
        let cases = [
            // Reads the imported variable.
            (r#"import "foo" as $x; $x"#, DATA_IMPORT),
            // Imports data without reading it.
            (
                r#"import "foo" as $x; if false then $x else 1 end"#,
                DATA_IMPORT,
            ),
            (r#"import "foo" as $x; import "bar" as $y; .a"#, DATA_IMPORT),
            (r#"module def f: 1; f; import "foo" as $x; .a"#, DATA_IMPORT),
            (r#"import "foo" as $x; def f(g): f(g|g); f(.)"#, DATA_IMPORT),
            // Data imports with metadata or after `module`.
            (r#"import "foo" as $x {a:1}; $x"#, DATA_IMPORT),
            (r#"module {}; import "foo" as $x; $x"#, DATA_IMPORT),
            // Module imports, which no reader can load, fail first.
            (r#"include "foo"; ."#, MODULE_IMPORT),
            (r#"import "foo" as foo; ."#, MODULE_IMPORT),
            (
                r#"import "foo" as $x; import "bar" as baz; ."#,
                MODULE_IMPORT,
            ),
            (r#"include "foo"; import "bar" as $x; ."#, MODULE_IMPORT),
        ];
        let actual: Vec<_> = cases
            .iter()
            .map(|&(filter, _)| {
                let args = serde_json::json!({"path": "workflows/default.json", "filter": filter});
                let out = run(&ctx, &args.to_string());
                (filter, out.status, out.text)
            })
            .collect();
        let expected: Vec<_> = cases
            .iter()
            .map(|&(filter, text)| (filter, ToolStatus::Error, text.to_string()))
            .collect();
        assert_eq!(actual, expected);
    }

    struct StubRedactor {
        secret: String,
    }

    impl OutputRedactor for StubRedactor {
        fn lookahead_bytes(&self) -> usize {
            self.secret.len()
        }

        fn finalize_bounded(
            &self,
            bytes: &[u8],
            cap: usize,
            truncated: bool,
        ) -> plugin_api::BoundedGitOutput {
            let text = String::from_utf8_lossy(&bytes[..bytes.len().min(cap)]).into_owned();
            plugin_api::BoundedGitOutput::new(text.replace(&self.secret, "[REDACTED]"), truncated)
        }

        fn redact_text(&self, text: &str) -> Option<String> {
            if text.contains(&self.secret) {
                Some(text.replace(&self.secret, "[REDACTED]"))
            } else {
                None
            }
        }

        fn redact_object_keys(&self, keys: &[String]) -> Result<Vec<String>, String> {
            Ok(keys
                .iter()
                .map(|k| k.replace(&self.secret, "[REDACTED]"))
                .collect())
        }
    }

    #[test]
    fn preserves_exact_integers_beyond_u64_when_output_redactor_is_active() {
        let files = BTreeMap::from([(
            "big.json".to_string(),
            br#"{"id":123456789012345678901234567890,"secret":"xyzxyz"}"#.to_vec(),
        )]);
        let ctx = ToolCtx::new(16_384)
            .with_repo(Arc::new(MockRepo { files }))
            .with_output_redactor(Arc::new(StubRedactor {
                secret: "xyzxyz".to_string(),
            }));

        let raw_id = run(&ctx, r#"{"path":"big.json","filter":".id"}"#);
        assert_eq!(raw_id.status, ToolStatus::Ok, "{}", raw_id.text);
        assert_eq!(raw_id.text, "123456789012345678901234567890");

        let str_id = run(&ctx, r#"{"path":"big.json","filter":".id | tostring"}"#);
        assert_eq!(str_id.status, ToolStatus::Ok, "{}", str_id.text);
        assert_eq!(str_id.text, "\"123456789012345678901234567890\"");

        let plus_one = run(&ctx, r#"{"path":"big.json","filter":".id + 1"}"#);
        assert_eq!(plus_one.status, ToolStatus::Ok, "{}", plus_one.text);
        assert_eq!(plus_one.text, "123456789012345678901234567891");

        let secret = run(&ctx, r#"{"path":"big.json","filter":".secret"}"#);
        assert_eq!(secret.status, ToolStatus::Ok, "{}", secret.text);
        assert_eq!(secret.text, "\"[REDACTED]\"");
    }

    #[test]
    fn maps_eval_worker_panic_to_error() {
        let result: Result<(), String> = run_on_eval_worker(|| panic!("simulated jq worker panic"));
        assert_eq!(result.unwrap_err(), "jq evaluation worker panicked");
    }
}
