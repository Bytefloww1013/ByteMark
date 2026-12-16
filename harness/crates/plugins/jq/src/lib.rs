//! The `jq` Tool: queries JSON files in the PR head tree with `jaq`, under strict size, step,
//! output, and execution-time limits, with process-environment, stderr, debug, and halt filters
//! removed.

use std::cell::Cell;
use std::collections::HashSet;
use std::fmt;
use std::fmt::Write as _;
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
const TICK_NAME: &str = "__bytemark_tick";
/// Stack size for the worker thread that runs a jq evaluation. Source instrumentation adds parser
/// and evaluator recursion around each filter term; the largest accepted 4095-byte filters need up
/// to 96 MiB on the debug profile, so keep headroom above that measured need.
const JQ_WORKER_STACK_BYTES: usize = 128 * 1024 * 1024;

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
        Ok(text) => ToolOutput::ok(text),
        Err(message) => ToolOutput::error(message),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BudgetError {
    Steps,
    Time,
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
    deadline: Instant,
    exceeded: Option<BudgetError>,
}

thread_local! {
    static BUDGET: Cell<Option<EvalBudget>> = const { Cell::new(None) };
    static TICKS: Cell<u64> = const { Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    static LAST_EVAL_STEPS: Cell<Option<u64>> = const { Cell::new(None) };
}

struct BudgetGuard;

impl BudgetGuard {
    fn install(deadline: Instant) -> Self {
        TICKS.set(0);
        BUDGET.set(Some(EvalBudget {
            steps: 0,
            deadline,
            exceeded: None,
        }));
        BudgetGuard
    }
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(budget) = BUDGET.get() {
            LAST_EVAL_STEPS.set(Some(budget.steps));
        }
        BUDGET.set(None);
    }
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
    if b.steps & 0xff == 0 && Instant::now() > b.deadline {
        b.exceeded = Some(BudgetError::Time);
        BUDGET.set(Some(b));
        return Err(BudgetError::Time);
    }
    BUDGET.set(Some(b));
    Ok(())
}

/// Count an instrumented filter tick against the deadline only. Instrumentation must not spend
/// the operation step budget that ordinary filters rely on.
fn check_tick() -> Result<(), BudgetError> {
    let ticks = TICKS.get().wrapping_add(1);
    TICKS.set(ticks);
    if ticks & 0xff != 0 {
        return Ok(());
    }
    let Some(mut b) = BUDGET.get() else {
        return Ok(());
    };
    if let Some(err) = b.exceeded {
        return Err(err);
    }
    if Instant::now() > b.deadline {
        b.exceeded = Some(BudgetError::Time);
        BUDGET.set(Some(b));
        return Err(BudgetError::Time);
    }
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

fn budget_exceeded() -> Option<BudgetError> {
    let mut b = BUDGET.get()?;
    if let Some(err) = b.exceeded {
        return Some(err);
    }
    if Instant::now() > b.deadline {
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
        Box::new(std::iter::from_fn(move || {
            if let Err(err) = check_step() {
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
        Box::new(std::iter::from_fn(move || {
            if let Err(err) = check_step() {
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

type JqFun<'a, D> = (&'a str, Box<[jaq_core::Bind]>, Native<D>);

fn shorten_fun<'a, D: DataT>(fun: Fun<D>) -> JqFun<'a, D> {
    let (name, args, native) = fun;
    (name, args, native)
}

fn bounded_json_funs<'a, D: DataT>(tick_name: &'a str) -> impl Iterator<Item = JqFun<'a, D>>
where
    for<'v> D::V<'v>: BoundedValExt,
{
    let mut funs: Vec<JqFun<'a, D>> = bounded_json_funs_raw::<D>()
        .into_vec()
        .into_iter()
        .map(native_run)
        .map(shorten_fun)
        .collect();
    funs.push(tick_fun(TICK_NAME));
    if tick_name != TICK_NAME {
        funs.push(tick_fun(tick_name));
    }
    funs.into_iter()
}

fn tick_fun<'a, D: DataT>(name: &'a str) -> JqFun<'a, D> {
    let run: jaq_core::RunPtr<D> = |cv| {
        if check_tick().is_err() {
            box_once(Err(Exn::halt(BUDGET_HALT_CODE)))
        } else {
            box_once(Ok(cv.1))
        }
    };
    let native = Native::new(run)
        .with_paths(|cv| {
            if check_tick().is_err() {
                box_once(Err(Exn::halt(BUDGET_HALT_CODE)))
            } else {
                box_once(Ok(cv.1))
            }
        })
        .with_update(|cv, f| {
            if check_tick().is_err() {
                box_once(Err(Exn::halt(BUDGET_HALT_CODE)))
            } else {
                f(cv.1)
            }
        });
    (name, v(0), native)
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

const INVALID_JQ_FILTER_MESSAGE: &str = "invalid jq filter (1 parse error)";

struct ParsedFilter<'a> {
    prefix: &'a str,
    term: Term<&'a str>,
}

fn check_no_recursive_user_defs(term: &Term<&str>) -> Result<(), String> {
    let mut forbidden = HashSet::new();
    if term_has_recursive_def(term, &mut forbidden) {
        return Err("recursive jq definitions are not allowed".to_string());
    }
    Ok(())
}

/// Split a filter into its verbatim module header/import prefix and its body term.
/// Fail closed when the loader would compile a body that this parser cannot identify.
fn parse_filter_source(filter_src: &str) -> Result<ParsedFilter<'_>, String> {
    let tokens = jaq_core::load::Lexer::new(filter_src)
        .lex()
        .map_err(|_| INVALID_JQ_FILTER_MESSAGE.to_string())?;
    let mut pos = 0usize;
    let mut body_start = 0usize;
    if tokens.first().is_some_and(|token| token.0 == "module") {
        let (end, offset) = find_module_header_end(&tokens, filter_src)
            .ok_or_else(|| INVALID_JQ_FILTER_MESSAGE.to_string())?;
        pos = end + 1;
        body_start = offset;
    }
    while let Some(token) = tokens.get(pos) {
        let import = token.0 == "import";
        let include = token.0 == "include";
        if !import && !include {
            break;
        }
        let (end, offset) = find_dependency_end(&tokens, pos, import, filter_src)
            .ok_or_else(|| INVALID_JQ_FILTER_MESSAGE.to_string())?;
        pos = end + 1;
        body_start = offset;
    }
    let body = &filter_src[body_start..];
    let term = jaq_core::load::parse(body, |p| p.term())
        .ok_or_else(|| INVALID_JQ_FILTER_MESSAGE.to_string())?;
    Ok(ParsedFilter {
        prefix: &filter_src[..body_start],
        term,
    })
}

fn token_end_offset(token: &jaq_core::load::lex::Token<&str>, source: &str) -> usize {
    token.0.as_ptr() as usize - source.as_ptr() as usize + token.0.len()
}

fn find_module_header_end(
    tokens: &[jaq_core::load::lex::Token<&str>],
    source: &str,
) -> Option<(usize, usize)> {
    for (idx, token) in tokens.iter().enumerate().skip(1) {
        if token.0 != ";" {
            continue;
        }
        if jaq_core::load::Parser::new(&tokens[1..idx])
            .parse(|p| p.term())
            .is_ok()
        {
            return Some((idx, token_end_offset(token, source)));
        }
    }
    None
}

fn find_dependency_end(
    tokens: &[jaq_core::load::lex::Token<&str>],
    start: usize,
    import: bool,
    source: &str,
) -> Option<(usize, usize)> {
    let path = tokens.get(start + 1)?;
    if !matches!(
        &path.1,
        jaq_core::load::lex::Tok::Str(parts)
            if matches!(parts.as_slice(), [jaq_core::load::lex::StrPart::Str(_)])
    ) {
        return None;
    }
    let meta_start = if import {
        if tokens.get(start + 2)?.0 != "as" {
            return None;
        }
        let name = tokens.get(start + 3)?;
        if !matches!(
            &name.1,
            jaq_core::load::lex::Tok::Word | jaq_core::load::lex::Tok::Var
        ) {
            return None;
        }
        start + 4
    } else {
        start + 2
    };
    for (idx, token) in tokens.iter().enumerate().skip(meta_start) {
        if token.0 != ";" {
            continue;
        }
        let meta_ok = idx == meta_start
            || jaq_core::load::Parser::new(&tokens[meta_start..idx])
                .parse(|p| p.term())
                .is_ok();
        if meta_ok {
            return Some((idx, token_end_offset(token, source)));
        }
    }
    None
}

fn term_has_recursive_def<'a>(
    term: &Term<&'a str>,
    forbidden: &mut HashSet<(&'a str, usize)>,
) -> bool {
    match term {
        Term::Id | Term::Recurse | Term::Num(_) | Term::Break(_) | Term::Var(_) => false,
        Term::Str(_, parts) => parts.iter().any(|part| match part {
            jaq_core::load::lex::StrPart::Term(t) => term_has_recursive_def(t, forbidden),
            _ => false,
        }),
        Term::Arr(inner) => inner
            .as_deref()
            .is_some_and(|t| term_has_recursive_def(t, forbidden)),
        Term::Obj(entries) => entries.iter().any(|(k, v)| {
            term_has_recursive_def(k, forbidden)
                || v.as_ref()
                    .is_some_and(|v| term_has_recursive_def(v, forbidden))
        }),
        Term::Neg(t) | Term::Label(_, t) => term_has_recursive_def(t, forbidden),
        Term::BinOp(l, op, r) => {
            term_has_recursive_def(l, forbidden)
                || match op {
                    BinaryOp::Pipe(Some(pat)) => pattern_has_recursive_def(pat, forbidden),
                    _ => false,
                }
                || term_has_recursive_def(r, forbidden)
        }
        Term::Fold(_, xs, pat, args) => {
            term_has_recursive_def(xs, forbidden)
                || pattern_has_recursive_def(pat, forbidden)
                || args.iter().any(|t| term_has_recursive_def(t, forbidden))
        }
        Term::TryCatch(t, c) => {
            term_has_recursive_def(t, forbidden)
                || c.as_deref()
                    .is_some_and(|c| term_has_recursive_def(c, forbidden))
        }
        Term::IfThenElse(branches, els) => {
            branches.iter().any(|(c, t)| {
                term_has_recursive_def(c, forbidden) || term_has_recursive_def(t, forbidden)
            }) || els
                .as_deref()
                .is_some_and(|e| term_has_recursive_def(e, forbidden))
        }
        Term::Call(name, args) => {
            forbidden.contains(&(*name, args.len()))
                || args.iter().any(|a| term_has_recursive_def(a, forbidden))
        }
        Term::Path(base, path) => {
            term_has_recursive_def(base, forbidden)
                || path.0.iter().any(|(part, _)| match part {
                    jaq_core::path::Part::Index(t) => term_has_recursive_def(t, forbidden),
                    jaq_core::path::Part::Range(s, e) => {
                        s.as_ref()
                            .is_some_and(|t| term_has_recursive_def(t, forbidden))
                            || e.as_ref()
                                .is_some_and(|t| term_has_recursive_def(t, forbidden))
                    }
                })
        }
        Term::Def(defs, body) => {
            // Only allow strictly acyclic calls to earlier definitions in the same block; block
            // self-calls, mutual recursion, and calls to any enclosing definition.
            for (idx, def) in defs.iter().enumerate() {
                let mut added = Vec::new();
                for later in &defs[idx..] {
                    let key = (later.name, later.args.len());
                    if forbidden.insert(key) {
                        added.push(key);
                    }
                }
                let cyclic = term_has_recursive_def(&def.body, forbidden);
                for key in added {
                    forbidden.remove(&key);
                }
                if cyclic {
                    return true;
                }
            }
            term_has_recursive_def(body, forbidden)
        }
    }
}

fn pattern_has_recursive_def<'a>(
    pat: &Pattern<&'a str>,
    forbidden: &mut HashSet<(&'a str, usize)>,
) -> bool {
    match pat {
        Pattern::Var(_) => false,
        Pattern::Arr(items) => items
            .iter()
            .any(|p| pattern_has_recursive_def(p, forbidden)),
        Pattern::Obj(entries) => entries.iter().any(|(k, p)| {
            term_has_recursive_def(k, forbidden) || pattern_has_recursive_def(p, forbidden)
        }),
    }
}

fn choose_tick_name(filter_src: &str) -> String {
    let mut name = TICK_NAME.to_string();
    let mut suffix = 0u32;
    while filter_src.contains(&name) {
        suffix += 1;
        name = format!("{TICK_NAME}{suffix}");
    }
    name
}

fn instrument_filter_source(filter_src: &str, tick_name: &str) -> Result<String, String> {
    let parsed = parse_filter_source(filter_src)?;
    let mut out = String::with_capacity(filter_src.len() * 2);
    out.push_str(parsed.prefix);
    write_wrapped_term(&mut out, &parsed.term, tick_name);
    Ok(out)
}

fn write_wrapped_term(out: &mut String, term: &Term<&str>, tick_name: &str) {
    out.push('(');
    out.push_str(tick_name);
    out.push_str(" | (");
    write_term(out, term, tick_name);
    out.push_str("))");
}

fn write_term(out: &mut String, term: &Term<&str>, tick_name: &str) {
    match term {
        Term::Id => out.push('.'),
        Term::Recurse => out.push_str(".."),
        Term::Num(n) => out.push_str(n),
        Term::Str(fmt, parts) => write_str_literal(out, fmt.as_deref(), parts, tick_name),
        Term::Arr(None) => out.push_str("[]"),
        Term::Arr(Some(t)) => {
            out.push('[');
            write_wrapped_term(out, t, tick_name);
            out.push(']');
        }
        Term::Obj(entries) => {
            out.push('{');
            for (idx, (key, value)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_obj_entry(out, key, value.as_ref(), tick_name);
            }
            out.push('}');
        }
        Term::Neg(t) => {
            out.push('-');
            write_wrapped_term(out, t, tick_name);
        }
        Term::BinOp(l, op, r) => write_binop(out, l, op, r, tick_name),
        Term::Label(name, t) => {
            out.push_str("label ");
            out.push_str(name);
            out.push_str(" | ");
            write_wrapped_term(out, t, tick_name);
        }
        Term::Break(name) => {
            out.push_str("break ");
            out.push_str(name);
        }
        Term::Fold(name, xs, pat, args) => {
            out.push_str(name);
            out.push(' ');
            write_wrapped_term(out, xs, tick_name);
            out.push_str(" as ");
            write_pattern(out, pat, tick_name);
            if !args.is_empty() {
                out.push_str(" (");
                for (idx, arg) in args.iter().enumerate() {
                    if idx > 0 {
                        out.push_str("; ");
                    }
                    write_wrapped_term(out, arg, tick_name);
                }
                out.push(')');
            }
        }
        Term::TryCatch(t, catch) => {
            out.push_str("try ");
            write_wrapped_term(out, t, tick_name);
            if let Some(catch) = catch {
                out.push_str(" catch ");
                write_wrapped_term(out, catch, tick_name);
            }
        }
        Term::IfThenElse(branches, els) => {
            for (idx, (cond, then)) in branches.iter().enumerate() {
                out.push_str(if idx == 0 { "if " } else { " elif " });
                write_wrapped_term(out, cond, tick_name);
                out.push_str(" then ");
                write_wrapped_term(out, then, tick_name);
            }
            if let Some(els) = els {
                out.push_str(" else ");
                write_wrapped_term(out, els, tick_name);
            }
            out.push_str(" end");
        }
        Term::Def(defs, body) => {
            for def in defs {
                out.push_str("def ");
                out.push_str(def.name);
                if !def.args.is_empty() {
                    out.push('(');
                    for (idx, arg) in def.args.iter().enumerate() {
                        if idx > 0 {
                            out.push_str("; ");
                        }
                        out.push_str(arg);
                    }
                    out.push(')');
                }
                out.push_str(": ");
                write_wrapped_term(out, &def.body, tick_name);
                out.push_str("; ");
            }
            write_wrapped_term(out, body, tick_name);
        }
        Term::Call(name, args) => {
            out.push_str(name);
            if !args.is_empty() {
                out.push('(');
                for (idx, arg) in args.iter().enumerate() {
                    if idx > 0 {
                        out.push_str("; ");
                    }
                    write_wrapped_term(out, arg, tick_name);
                }
                out.push(')');
            }
        }
        Term::Var(v) => out.push_str(v),
        Term::Path(base, path) => {
            write_wrapped_term(out, base, tick_name);
            write_path(out, path, tick_name);
        }
    }
}

fn write_pipe_chain(out: &mut String, l: &Term<&str>, r: &Term<&str>, tick_name: &str) {
    let mut pending = vec![r, l];
    let mut stages = Vec::new();
    while let Some(term) = pending.pop() {
        match term {
            Term::BinOp(l, BinaryOp::Pipe(None), r) => {
                pending.push(r);
                pending.push(l);
            }
            other => stages.push(other),
        }
    }
    for (idx, stage) in stages.into_iter().enumerate() {
        if idx > 0 {
            out.push_str(" | ");
        }
        write_wrapped_term(out, stage, tick_name);
    }
}

fn write_binop(
    out: &mut String,
    l: &Term<&str>,
    op: &BinaryOp<&str>,
    r: &Term<&str>,
    tick_name: &str,
) {
    match op {
        BinaryOp::Pipe(None) => write_pipe_chain(out, l, r, tick_name),
        BinaryOp::Pipe(Some(pat)) => {
            write_wrapped_term(out, l, tick_name);
            out.push_str(" as ");
            write_pattern(out, pat, tick_name);
            out.push_str(" | ");
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::Comma => {
            write_wrapped_term(out, l, tick_name);
            out.push_str(", ");
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::Alt => {
            write_wrapped_term(out, l, tick_name);
            out.push_str(" // ");
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::Or => {
            write_wrapped_term(out, l, tick_name);
            out.push_str(" or ");
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::And => {
            write_wrapped_term(out, l, tick_name);
            out.push_str(" and ");
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::Math(m) => {
            write_wrapped_term(out, l, tick_name);
            let _ = write!(out, " {} ", m.as_str());
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::Cmp(c) => {
            write_wrapped_term(out, l, tick_name);
            let _ = write!(out, " {} ", c.as_str());
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::Assign => {
            write_wrapped_term(out, l, tick_name);
            out.push_str(" = ");
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::Update => {
            write_wrapped_term(out, l, tick_name);
            out.push_str(" |= ");
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::UpdateMath(m) => {
            write_wrapped_term(out, l, tick_name);
            let _ = write!(out, " {}= ", m.as_str());
            write_wrapped_term(out, r, tick_name);
        }
        BinaryOp::UpdateAlt => {
            write_wrapped_term(out, l, tick_name);
            out.push_str(" //= ");
            write_wrapped_term(out, r, tick_name);
        }
    }
}

fn write_obj_entry(
    out: &mut String,
    key: &Term<&str>,
    value: Option<&Term<&str>>,
    tick_name: &str,
) {
    match (key, value) {
        (Term::Var(name), None) => out.push_str(name),
        (Term::Str(fmt, parts), None) => write_str_literal(out, fmt.as_deref(), parts, tick_name),
        (Term::Var(name), Some(value)) => {
            out.push_str(name);
            out.push_str(": ");
            write_wrapped_term(out, value, tick_name);
        }
        (Term::Str(fmt, parts), Some(value)) => {
            write_str_literal(out, fmt.as_deref(), parts, tick_name);
            out.push_str(": ");
            write_wrapped_term(out, value, tick_name);
        }
        (key, Some(value)) => {
            out.push('(');
            write_wrapped_term(out, key, tick_name);
            out.push_str("): ");
            write_wrapped_term(out, value, tick_name);
        }
        (key, None) => {
            out.push('(');
            write_wrapped_term(out, key, tick_name);
            out.push(')');
        }
    }
}

fn write_str_literal(
    out: &mut String,
    fmt: Option<&str>,
    parts: &[jaq_core::load::lex::StrPart<&str, Term<&str>>],
    tick_name: &str,
) {
    if let Some(fmt) = fmt {
        out.push_str(fmt);
        out.push(' ');
    }
    out.push('"');
    for part in parts {
        match part {
            jaq_core::load::lex::StrPart::Str(s) => out.push_str(s),
            jaq_core::load::lex::StrPart::Char(c) => match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{0008}' => out.push_str("\\b"),
                '\u{000c}' => out.push_str("\\f"),
                c if c.is_control() => {
                    let _ = write!(out, "\\u{:04x}", *c as u32);
                }
                c => out.push(*c),
            },
            jaq_core::load::lex::StrPart::Term(t) => {
                out.push_str("\\(");
                write_wrapped_term(out, t, tick_name);
                out.push(')');
            }
        }
    }
    out.push('"');
}

fn write_pattern(out: &mut String, pat: &Pattern<&str>, tick_name: &str) {
    match pat {
        Pattern::Var(v) => out.push_str(v),
        Pattern::Arr(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_pattern(out, item, tick_name);
            }
            out.push(']');
        }
        Pattern::Obj(entries) => {
            out.push('{');
            for (idx, (key, pat)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                out.push('(');
                write_wrapped_term(out, key, tick_name);
                out.push_str("): ");
                write_pattern(out, pat, tick_name);
            }
            out.push('}');
        }
    }
}

fn write_path(out: &mut String, path: &path::Path<Term<&str>>, tick_name: &str) {
    for (part, opt) in &path.0 {
        match part {
            path::Part::Index(i) => {
                out.push('[');
                write_wrapped_term(out, i, tick_name);
                out.push(']');
            }
            path::Part::Range(None, None) => out.push_str("[]"),
            path::Part::Range(a, b) => {
                out.push('[');
                if let Some(a) = a {
                    write_wrapped_term(out, a, tick_name);
                }
                out.push(':');
                if let Some(b) = b {
                    write_wrapped_term(out, b, tick_name);
                }
                out.push(']');
            }
        }
        if matches!(opt, path::Opt::Optional) {
            out.push('?');
        }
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

fn eval_jq(
    bytes: &[u8],
    filter_src: &str,
    max_outputs: usize,
    output_bound: u64,
    redactor: Option<&dyn OutputRedactor>,
) -> Result<String, String> {
    eval_jq_with_time_limit(
        bytes,
        filter_src,
        max_outputs,
        output_bound,
        redactor,
        MAX_EVAL_TIME,
    )
}

fn eval_jq_with_time_limit(
    bytes: &[u8],
    filter_src: &str,
    max_outputs: usize,
    output_bound: u64,
    redactor: Option<&dyn OutputRedactor>,
    max_eval_time: Duration,
) -> Result<String, String> {
    run_on_eval_worker(move || {
        eval_jq_on_current_thread(
            bytes,
            filter_src,
            max_outputs,
            output_bound,
            redactor,
            max_eval_time,
        )
    })?
}

fn eval_jq_on_current_thread(
    bytes: &[u8],
    filter_src: &str,
    max_outputs: usize,
    output_bound: u64,
    redactor: Option<&dyn OutputRedactor>,
    max_eval_time: Duration,
) -> Result<String, String> {
    let parsed = parse_filter_source(filter_src)?;
    check_no_recursive_user_defs(&parsed.term)?;
    eval_jq_unchecked_with_time_limit(
        bytes,
        filter_src,
        max_outputs,
        output_bound,
        redactor,
        max_eval_time,
    )
}

#[cfg(test)]
fn eval_jq_with_time_limit_and_steps(
    bytes: &[u8],
    filter_src: &str,
    max_outputs: usize,
    output_bound: u64,
    redactor: Option<&dyn OutputRedactor>,
    max_eval_time: Duration,
) -> (Result<String, String>, Option<u64>) {
    let worker = run_on_eval_worker(move || {
        let result = eval_jq_on_current_thread(
            bytes,
            filter_src,
            max_outputs,
            output_bound,
            redactor,
            max_eval_time,
        );
        (result, LAST_EVAL_STEPS.with(Cell::get))
    });
    match worker {
        Ok(result) => result,
        Err(err) => (Err(err), None),
    }
}

#[cfg(test)]
fn eval_jq_unchecked(
    bytes: &[u8],
    filter_src: &str,
    max_outputs: usize,
    output_bound: u64,
    redactor: Option<&dyn OutputRedactor>,
) -> Result<String, String> {
    eval_jq_unchecked_with_time_limit(
        bytes,
        filter_src,
        max_outputs,
        output_bound,
        redactor,
        MAX_EVAL_TIME,
    )
}

fn eval_jq_unchecked_with_time_limit(
    bytes: &[u8],
    filter_src: &str,
    max_outputs: usize,
    output_bound: u64,
    redactor: Option<&dyn OutputRedactor>,
    max_eval_time: Duration,
) -> Result<String, String> {
    let input =
        read::parse_single(bytes).map_err(|err| format!("file is not valid JSON: {err}"))?;
    let tick_name = choose_tick_name(filter_src);
    let instrumented = instrument_filter_source(filter_src, &tick_name)?;

    let mut replacements: std::collections::HashMap<(&'static str, usize), Def<&'static str>> =
        guarded_core_defs()
            .into_iter()
            .map(|d| ((d.name, d.args.len()), d))
            .collect();
    let defs = jaq_core::defs()
        .map(move |def| {
            replacements
                .remove(&(def.name, def.args.len()))
                .unwrap_or(def)
        })
        .chain(jaq_std::defs().filter(|def| !BLOCKED_STD_DEFS.contains(&def.name)))
        .chain(jaq_json::defs());
    let mut funs: Vec<JqFun<'_, data::JustLut<BoundedVal>>> =
        jaq_core::funs::<data::JustLut<BoundedVal>>()
            .chain(
                jaq_std::funs::<data::JustLut<BoundedVal>>()
                    .filter(|(name, _, _)| !BLOCKED_STD_FUNS.contains(name)),
            )
            .map(shorten_fun)
            .collect();
    funs.extend(bounded_json_funs(&tick_name));

    let loader = Loader::new(defs);
    let arena = Arena::default();
    let program = File {
        code: instrumented.as_str(),
        path: (),
    };
    let modules = loader.load(&arena, program).map_err(|errs| {
        let noun = if errs.len() == 1 { "error" } else { "errors" };
        format!("invalid jq filter ({} parse {noun})", errs.len())
    })?;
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

    let _guard = BudgetGuard::install(Instant::now() + max_eval_time);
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
    Ok(out)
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

    static TIMED_EVAL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
        let _guard = TIMED_EVAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let time_limit = BudgetError::Time.message();
        let fanout = vec!["(.,.)"; 40].join(" | ");
        // Under CPU load, the two slower filters can hit the wall-clock time limit before the step
        // limit. `indices` reaches the step limit fast enough to assert it strictly, and the 1 MB
        // string case reaches only the time limit, so each limit has a strict case.
        let cases = vec![
            (
                "[range(10000000)] | length".to_string(),
                BudgetError::CollectionSize.message(),
                false,
            ),
            (
                "reduce range(10000000) as $i (0; . + $i)".to_string(),
                BudgetError::Steps.message(),
                true,
            ),
            (
                "until(false; .)".to_string(),
                BudgetError::Steps.message(),
                true,
            ),
            (
                "\"a\" * 1000000 | indices(\"b\")".to_string(),
                BudgetError::Steps.message(),
                false,
            ),
            (
                // Each step scans a 1 MB string, so the time limit stops this filter about 11x
                // sooner than the step limit would. If string `length` gets cheaper, grow the string.
                "(\"a\" * 1000000) as $s | reduce range(10000000) as $i (0; . + ($s | length))"
                    .to_string(),
                time_limit.clone(),
                false,
            ),
            (
                "def spin: spin; spin".to_string(),
                "recursive jq definitions are not allowed".to_string(),
                false,
            ),
            (
                "try ([range(10000000)]) catch \"escaped\"".to_string(),
                BudgetError::CollectionSize.message(),
                false,
            ),
            (
                "\"a\" * 1000000000".to_string(),
                BudgetError::StringSize.message(),
                false,
            ),
            (
                format!("reduce ({fanout}) as $x (0; .)"),
                BudgetError::Steps.message(),
                true,
            ),
            (
                format!("last({fanout})"),
                BudgetError::Steps.message(),
                true,
            ),
            (
                "module {}; def spin: spin; spin".to_string(),
                "recursive jq definitions are not allowed".to_string(),
                false,
            ),
            (
                format!("module {{}}; last({fanout})"),
                BudgetError::Steps.message(),
                true,
            ),
            (
                format!("import \"foo\" as $x; last({fanout})"),
                BudgetError::Steps.message(),
                true,
            ),
            (
                format!("module {{}}; import \"foo\" as $x; last({fanout})"),
                BudgetError::Steps.message(),
                true,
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
    fn stops_recursive_definition_when_recursion_check_is_skipped() {
        let _guard = TIMED_EVAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::spawn(move || {
            let result = eval_jq_unchecked(
                br#"{"name":"default"}"#,
                "def spin: spin; spin",
                1,
                16_384,
                None,
            );
            let _ = tx.send(result);
        });
        let result = match rx.recv_timeout(MAX_EVAL_TIME * 10) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!(
                    "recursive filter did not return within {:?}",
                    MAX_EVAL_TIME * 10
                )
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("recursive filter worker thread stopped without a result")
            }
        };
        let message = result.expect_err("recursive definition must hit an evaluation limit");
        let accepted =
            message == BudgetError::Steps.message() || message == BudgetError::Time.message();
        assert!(accepted, "expected step or time limit, got {message:?}");
    }

    #[test]
    fn preserves_user_defined_tick_names() {
        let ctx = mock_ctx();
        for (filter, expected) in [
            ("def __bytemark_tick: 3; __bytemark_tick", "3"),
            ("def f(__bytemark_tick): 4; f(.)", "4"),
            (
                "def __bytemark_tick: 3; def __bytemark_tick1: 5; __bytemark_tick, __bytemark_tick1",
                "3\n5",
            ),
        ] {
            let args = serde_json::json!({
                "path": "workflows/default.json",
                "filter": filter,
            })
            .to_string();
            let out = run(&ctx, &args);
            assert_eq!(out.status, ToolStatus::Ok, "{filter}: {}", out.text);
            assert_eq!(out.text, expected, "{filter}");
        }
        let keyed = eval_jq(
            br#"{"a":2}"#,
            r#". as {(def __bytemark_tick: empty; "a"):$x} | $x"#,
            2,
            16_384,
            None,
        )
        .expect("computed key with user-defined tick name");
        assert_eq!(keyed, "2");
        let module_keyed = eval_jq(
            br#"{"a":2}"#,
            r#"module {}; . as {(def __bytemark_tick: empty; "a"):$x} | $x"#,
            2,
            16_384,
            None,
        )
        .expect("computed key with module header and user-defined tick name");
        assert_eq!(module_keyed, "2");
        let bare =
            eval_jq(br#"{"a":2}"#, "__bytemark_tick", 2, 16_384, None).expect("bare tick call");
        assert_eq!(bare, r#"{"a":2}"#);
    }

    #[test]
    fn rejects_recursive_definitions_and_imports() {
        let ctx = mock_ctx();
        for (filter, expected) in [
            (
                r#". as {(def spin: spin; spin):$x} | $x"#,
                "recursive jq definitions are not allowed",
            ),
            (
                r#"import "foo" as $x; def spin: spin; spin"#,
                "recursive jq definitions are not allowed",
            ),
            (
                r#"module {}; import "foo" as $x; def spin: spin; spin"#,
                "recursive jq definitions are not allowed",
            ),
            (r#"import "foo" as $x; ["#, INVALID_JQ_FILTER_MESSAGE),
            (
                r#"module {}; import "foo" as $x; ["#,
                INVALID_JQ_FILTER_MESSAGE,
            ),
        ] {
            let args = serde_json::json!({
                "path": "workflows/default.json",
                "filter": filter,
            })
            .to_string();
            let out = run(&ctx, &args);
            assert_eq!(out.status, ToolStatus::Error, "{filter}: {}", out.text);
            assert_eq!(out.text, expected, "{filter}");
        }
    }

    #[test]
    fn instrumented_filter_preserves_paths_updates_and_strings() {
        let ctx = mock_ctx();
        let cases = [
            (r#"path(.name)"#, r#"["name"]"#),
            (r#".name |= ("x" + .) | .name"#, r#""xdefault""#),
            (r#"{a: .name} | .a"#, r#""default""#),
            (r#"{name} | .name"#, r#""default""#),
            (r#""hello \(.name)""#, r#""hello default""#),
            (r#"module {}; .name"#, r#""default""#),
            (r#"import "foo" as $x; .name"#, r#""default""#),
            (r#"module {}; import "foo" as $x; .name"#, r#""default""#),
        ];
        for (filter, expected) in cases {
            let args = serde_json::json!({
                "path": "workflows/default.json",
                "filter": filter,
            })
            .to_string();
            let out = run(&ctx, &args);
            assert_eq!(out.status, ToolStatus::Ok, "{filter}: {}", out.text);
            assert_eq!(out.text, expected, "{filter}");
        }
    }

    #[test]
    fn instrumented_filter_preserves_filter_syntax() {
        let ctx = mock_ctx();
        let cases = [
            (
                r#"if .name == "default" then "yes" elif false then "no" else "other" end"#,
                r#""yes""#,
            ),
            (r#". as {name: $n} | $n"#, r#""default""#),
            (r#".items as [$a, $b] | [$a, $b]"#, r#"[1,2]"#),
            (r#".items | reduce .[] as $x (0; . + $x)"#, r#"15"#),
            (
                r#"[foreach .items[] as $x (0; . + $x; .)]"#,
                r#"[1,3,6,10,15]"#,
            ),
            (
                r#"label $out | .items[] | if . > 2 then break $out else . end"#,
                "1\n2",
            ),
            (r#""a\"b\\c\n\t\u0001" | length"#, r#"8"#),
            (r#".items[1:3]"#, r#"[2,3]"#),
            (r#".items[1:]"#, r#"[2,3,4,5]"#),
            (r#".items[:2]"#, r#"[1,2]"#),
            (r#".missing?"#, "null"),
            (r#".name // "fallback""#, r#""default""#),
            (r#".items[0] += 2 | .items[0]"#, r#"3"#),
            (
                r#"(.name == "default") and (.items | length == 5)"#,
                r#"true"#,
            ),
            (r#"(.name == "x") or (.items | length == 5)"#, r#"true"#),
            (r#". as $root | {($root.name): 1} | .default"#, r#"1"#),
            (r#".name as $n | {$n} | .n"#, r#""default""#),
            (
                r#".name as $__bytemark_tick | $__bytemark_tick"#,
                r#""default""#,
            ),
            (r#"{"a b": 1} | .["a b"]"#, r#"1"#),
            (r#"-.items[0]"#, r#"-1"#),
            (r#"try (1 + 1) catch "caught""#, r#"2"#),
            (
                r#"def double(f): f | f; .name | double(. + "!")"#,
                r#""default!!""#,
            ),
            (r#"[.. | numbers]"#, r#"[1,2,3,4,5]"#),
        ];
        for (filter, expected) in cases {
            let args = serde_json::json!({
                "path": "workflows/default.json",
                "filter": filter,
            })
            .to_string();
            let out = run(&ctx, &args);
            assert_eq!(out.status, ToolStatus::Ok, "{filter}: {}", out.text);
            assert_eq!(out.text, expected, "{filter}");
        }
    }

    const LONG_PIPE_CHILD_ENV: &str = "BYTEMARK_JQ_LONG_PIPE_FILTER";

    #[test]
    fn long_identity_pipe_child() {
        let Ok(filter) = std::env::var(LONG_PIPE_CHILD_ENV) else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("jq-long-pipe".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let ctx = mock_ctx();
                let expected = run(&ctx, r#"{"path":"workflows/default.json","filter":"."}"#);
                let args = serde_json::json!({
                    "path": "workflows/default.json",
                    "filter": filter,
                })
                .to_string();
                let out = run(&ctx, &args);
                let _ = tx.send((expected, out));
            })
            .expect("spawn large stack long pipe worker");
        let (expected, out) = rx
            .recv_timeout(MAX_EVAL_TIME * 10)
            .expect("long identity pipe worker returned");
        assert_eq!(expected.status, ToolStatus::Ok, "{}", expected.text);
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.text);
        assert_eq!(out.text, expected.text);
    }

    #[test]
    fn preserves_long_identity_pipes_without_overflow() {
        let exe = std::env::current_exe().expect("test executable path");
        for stages in [400usize, 800] {
            let filter = vec!["."; stages].join(" | ");
            let output = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("tests::long_identity_pipe_child")
                .arg("--nocapture")
                .env(LONG_PIPE_CHILD_ENV, &filter)
                .output()
                .expect("spawn long pipe test child");
            assert!(
                output.status.success(),
                "long identity pipe with {stages} stages failed ({}): stdout={} stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    const STACK_SHAPE_CHILD_ENV: &str = "BYTEMARK_JQ_STACK_SHAPE_FILTER";
    const STACK_SHAPE_EXPECTED_ENV: &str = "BYTEMARK_JQ_STACK_SHAPE_EXPECTED";

    #[test]
    fn stack_shape_child() {
        let Ok(filter) = std::env::var(STACK_SHAPE_CHILD_ENV) else {
            return;
        };
        let expected = std::env::var(STACK_SHAPE_EXPECTED_ENV).ok();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("jq-8mib-caller".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let ctx = mock_ctx();
                let args = serde_json::json!({
                    "path": "workflows/default.json",
                    "filter": filter,
                })
                .to_string();
                let out = run(&ctx, &args);
                let _ = tx.send(out);
            })
            .expect("spawn 8 MiB stack shape caller");
        let out = rx
            .recv_timeout(MAX_EVAL_TIME * 10)
            .expect("stack shape worker returned");
        match expected {
            Some(expected) => {
                assert_eq!(out.status, ToolStatus::Ok, "{}", out.text);
                assert_eq!(out.text, expected);
            }
            None => assert!(
                matches!(out.status, ToolStatus::Ok | ToolStatus::Error),
                "unexpected status {:?}: {}",
                out.status,
                out.text
            ),
        }
    }

    fn run_stack_shape_child(exe: &std::path::Path, filter: &str, expected: Option<&str>) {
        let mut command = std::process::Command::new(exe);
        command
            .arg("--exact")
            .arg("tests::stack_shape_child")
            .arg("--nocapture")
            .env(STACK_SHAPE_CHILD_ENV, filter);
        match expected {
            Some(expected) => {
                command.env(STACK_SHAPE_EXPECTED_ENV, expected);
            }
            None => {
                command.env_remove(STACK_SHAPE_EXPECTED_ENV);
            }
        }
        let output = command.output().expect("spawn stack shape test child");
        assert!(
            output.status.success(),
            "stack shape child failed for filter length {} ({}): stdout={} stderr={}",
            filter.len(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn preserves_base_depth_on_8_mib_caller_stack() {
        let exe = std::env::current_exe().expect("test executable path");
        let base = run(
            &mock_ctx(),
            r#"{"path":"workflows/default.json","filter":".","max_outputs":2}"#,
        );
        assert_eq!(base.status, ToolStatus::Ok, "{}", base.text);
        let base_json = base.text;

        let array_filter = format!("{}.{}", "[".repeat(679), "]".repeat(679));
        let array_expected = format!("{}{base_json}{}", "[".repeat(679), "]".repeat(679));
        run_stack_shape_child(&exe, &array_filter, Some(&array_expected));

        let comma_filter = vec!["."; 1057].join(",");
        let comma_expected = format!(
            "{}\n[max_outputs limit of {DEFAULT_MAX_OUTPUTS} reached]",
            vec![base_json.as_str(); DEFAULT_MAX_OUTPUTS].join("\n")
        );
        run_stack_shape_child(&exe, &comma_filter, Some(&comma_expected));

        let add_filter = vec!["1"; 1034].join("+");
        run_stack_shape_child(&exe, &add_filter, Some("1034"));

        let pipe_filter = vec!["."; 1014].join("|");
        run_stack_shape_child(&exe, &pipe_filter, Some(&base_json));

        for (name, filter) in [
            ("add2048", vec!["1"; 2048].join("+")),
            ("comma2048", vec!["."; 2048].join(",")),
            (
                "array2047",
                format!("{}.{}", "[".repeat(2047), "]".repeat(2047)),
            ),
            ("pipe2048", vec!["."; 2048].join("|")),
        ] {
            assert_eq!(filter.len(), 4095, "{name}");
            run_stack_shape_child(&exe, &filter, None);
        }
    }

    #[test]
    fn preserves_base_step_budget_on_large_inputs() {
        let _guard = TIMED_EVAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let rows = vec![r#"{"x":1}"#; 60_000].join(",");
        let mut data = format!("[{rows}]");
        data.push_str(&" ".repeat(MAX_BLOB_BYTES as usize - data.len()));
        assert_eq!(data.len(), MAX_BLOB_BYTES as usize);
        // A generous test-only deadline keeps this measuring the step budget under CPU load.
        let max_eval_time = Duration::from_secs(60);
        for (filter, expected_steps) in [
            ("map(.x) | length", 180_003),
            ("reduce .[] as $r (0; . + $r.x)", 180_002),
            ("map(select(.x == 1)) | length", 180_003),
        ] {
            let (result, steps) = eval_jq_with_time_limit_and_steps(
                data.as_bytes(),
                filter,
                2,
                16_384,
                None,
                max_eval_time,
            );
            let out = result.unwrap_or_else(|err| panic!("{filter}: {err}"));
            assert_eq!(out, "60000", "{filter}");
            assert_eq!(steps, Some(expected_steps), "{filter}");
        }
    }

    #[test]
    fn maps_eval_worker_panic_to_error() {
        let result: Result<(), String> = run_on_eval_worker(|| panic!("simulated jq worker panic"));
        assert_eq!(result, Err("jq evaluation worker panicked".to_string()));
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
}
