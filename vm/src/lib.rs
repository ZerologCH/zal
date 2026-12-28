//! ZAL VM v1: executes ZAL IR with cooperative fibers on one thread.
//!
//! The VM provides mechanisms only (fibers, timers, host calls, budgets).
//! Every scheduling *decision* of a workflow — what runs, in which order, how
//! often to retry — is ZAL bytecode. Side effects only happen via
//! `Broker::authorize` + `Host::call`, never inside the VM.

// Unsafe code only in the items marked `#[allow(unsafe_code)]` (SECURITY.md, "Unsafe code").
#![deny(unsafe_code)]

#[allow(unsafe_code)] // JIT/FFI boundary or allocator; inventory in SECURITY.md
pub mod alloc;
pub mod budget;
pub mod host;
pub mod journal;
#[allow(unsafe_code)] // JIT/FFI boundary or allocator; inventory in SECURITY.md
pub mod native;
#[allow(unsafe_code)] // JIT/FFI boundary or allocator; inventory in SECURITY.md
mod rt;
pub mod value;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use zal_ir::{Budget, Builtin, Const, Op, Program};

pub use host::{Broker, CallCtx, Host, MockHost, PolicyBroker, Reply, RunInfo};
pub use journal::{FileJournalStore, InMemoryJournalStore, JournalEntry, JournalStore};
pub use native::{
    JitModule, NativeBackend, NativeFn, ZalCtx, ZAL_EXIT_CALL, ZAL_EXIT_DONE, ZAL_EXIT_RET, ZAL_EXIT_SUSPEND, ZAL_EXIT_TRAP, ZAL_JUMP,
};
pub use budget::Usage;
pub use value::Value;

use budget::{Meter, MeterKind};

#[derive(Debug, Clone)]
pub struct RunError {
    pub msg: String,
    pub trace: Vec<String>,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "runtime error: {}", self.msg)?;
        for t in &self.trace {
            write!(f, "\n  at {t}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub ops: u64,
    pub fibers: u64,
    pub host_calls: u64,
    pub max_inflight: u32,
    pub deferred: u64,
    /// Checkpoints answered from the journal (durable runs).
    pub replayed: u64,
    /// Checkpoints executed and written to the journal (durable runs).
    pub journaled: u64,
    /// Calls, started tasks and taken backward jumps: the unit of `max_steps`.
    pub steps: u64,
    /// Repeated `retry` attempts (IR v3 programs that limit retries).
    pub retries: u64,
    /// Tokens and cost reported by host calls.
    pub tokens: u64,
    pub cost_micros: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Ready,
    Waiting,
    Done,
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wait {
    None,
    /// Re-executes its blocking op on wake (await/race/timeout/sleep).
    Reexec,
    /// Waits for exactly one host completion; spurious wakes are ignored.
    Host(u64),
    /// Waiting for an in-flight slot (max_parallel backpressure).
    Slot,
}

pub(crate) struct Frame {
    pub(crate) func: u32,
    pub(crate) pc: usize,
    pub(crate) base: usize,
}

struct Fiber {
    frames: Vec<Frame>,
    stack: Vec<Value>,
    state: State,
    wait: Wait,
    result: Option<Value>,
    children: Vec<u32>,
    awaiters: Vec<u32>,
    gen: u64,
    deadline: Option<Instant>,
    /// Durable runs only: step-key scopes, innermost last (empty otherwise).
    dscope: Vec<DScope>,
    /// Budget meters this fiber charges, outermost first (IR v3; empty otherwise).
    meters: Vec<Rc<Meter>>,
}

/// Naming state for step keys inside one fiber. The root scope of the entry
/// fiber has the empty prefix; a checkpoint body runs in a scope named by
/// its key, a spawned fiber in `<parent scope>/@<n>`. Keys therefore depend
/// only on each fiber's own control flow, never on scheduling order, and a
/// replayed checkpoint (whose body does not run) does not shift later keys.
struct DScope {
    prefix: Rc<str>,
    names: HashMap<Rc<str>, u32>,
    spawns: u32,
}

impl DScope {
    fn new(prefix: Rc<str>) -> Self {
        DScope { prefix, names: HashMap::new(), spawns: 0 }
    }
    fn child(&self, part: &str) -> Rc<str> {
        if self.prefix.is_empty() {
            Rc::from(part)
        } else {
            Rc::from(format!("{}/{part}", self.prefix))
        }
    }
}

/// Journal of the current durable run.
struct Durable {
    run_id: String,
    store: Box<dyn JournalStore>,
}

/// Key under which a durable run records what it belongs to.
const RUN_KEY: &str = "$run";

/// Bytes charged per list element or map key list entry (`max_alloc_bytes`).
const VALUE_BYTES: usize = std::mem::size_of::<Value>();

/// Bytes charged for a map insert: the key text plus slot overhead.
#[inline]
fn map_entry_bytes(k: &str) -> usize {
    k.len() + std::mem::size_of::<(Rc<str>, Value)>() + 1
}

/// FNV-1a over bytes: stable across processes and Rust versions (the
/// journal outlives the process that wrote it).
fn fnv64(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.iter().chain(std::iter::once(&0xFFu8)) {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

enum Step {
    Suspend,
    Finished(Value),
    /// Only from the native-aware loop modes: an exit code for the dispatcher
    /// (`ZAL_NEXT`/`ZAL_JUMP`/`ZAL_EXIT_CALL`/`ZAL_EXIT_RET`).
    Op(u32),
}

/// `exec_loop` modes. `INTERP` is the plain interpreter (no native table);
/// `MIXED` interprets but hands control back to the dispatcher when a call or
/// return reaches a function with native code; `ONE` executes a single op for
/// `zal_rt_op`.
const MODE_INTERP: u8 = 0;
const MODE_MIXED: u8 = 1;
const MODE_ONE: u8 = 2;

/// Back-edges/calls between budget-deadline checks and fair preemption.
const SLICE: u32 = native::ZAL_SLICE;

pub struct Vm<'p, H: Host, B: Broker> {
    prog: &'p Program,
    consts: Vec<Value>,
    /// Fibers of the current run are `fibers[..nfib]`; entries beyond are
    /// kept from earlier runs and reinitialised in place (no move, no drop
    /// of the whole table per run).
    fibers: Vec<Fiber>,
    nfib: usize,
    ready: VecDeque<u32>,
    timers: BinaryHeap<Reverse<(Instant, u32, u64)>>,
    pub host: H,
    pub broker: B,
    /// Calls in flight: the waiting fiber and the extern called.
    calls: host::FxMap<u64, (u32, u32)>,
    /// Scope meters with `max_parallel` that an in-flight call occupies a
    /// slot of (ZAL 0.5); released when the call ends or is cancelled.
    call_meters: host::FxMap<u64, Vec<Rc<Meter>>>,
    next_call: u64,
    /// `stats.host_calls` when this run started: the stats add up over runs,
    /// `max_tool_calls` counts one run.
    calls_before: u64,
    /// The host's cap on tool calls. Unlike the program's own
    /// `max_tool_calls`, it also counts what replayed checkpoints called.
    calls_cap: Option<u64>,
    calls_replayed: u64,
    inflight: u32,
    deferred: VecDeque<(u32, u32, Vec<Value>)>,
    budget: Budget,
    deadline: Option<Instant>,
    pub stats: Stats,
    pub output: Vec<String>,
    pub echo_print: bool,
    /// Wall-clock limit imposed by the embedding host, on top of any budget.
    time_limit: Option<Duration>,
    /// Buffers of finished fibers, reused by new ones (no allocation per spawn).
    pool: Vec<(Vec<Value>, Vec<Frame>)>,
    /// Children/awaiter lists of finished fibers, reused by new ones.
    id_pool: Vec<Vec<u32>>,
    /// Verified maximum operand depth per function (IR verifier).
    max_stack: Vec<u32>,
    invalid: Option<String>,
    /// Ops executed per (function, op kind) when enabled; for `zal run --profile`.
    pub profile: Option<HashMap<(u32, String), u64>>,
    /// Machine-code bodies per function (empty = interpret everything).
    native: Vec<Option<NativeFn>>,
    /// Per function [locals, max operand depth + 1], for `zal_rt_call`.
    fninfo: Vec<[u32; 2]>,
    /// Per function: the local slots `zal_rt_ret` must look at (static tag
    /// not plain, or unknown). Empty outer Vec = no trusted slot tags.
    drop_slots: Vec<Box<[u16]>>,
    /// Embedder hook, polled wherever the deadline is checked: `Some(msg)`
    /// traps the run with `msg` (cancellation, memory limits).
    interrupt: Option<fn() -> Option<String>>,
    /// Embedder hook asked before an allocation whose size the program's
    /// data decides (`range`, string concatenation, `str`): false traps.
    alloc_ok: Option<fn(usize) -> bool>,
    /// Keep `print` output in `output`; an embedder without a reader turns
    /// it off so a printing loop does not grow memory.
    pub keep_output: bool,
    /// Set by `set_journal`: checkpoints are journaled and replayed.
    durable: Option<Durable>,
    /// IR v3 program: checkpoint bodies journal their budget usage.
    metered: bool,
    /// Some budget of the program (or the run) sets `max_alloc_bytes`: only
    /// then are allocations charged, and metered fibers run interpreted.
    alloc_limits: bool,
    /// Shared empty list for `MakeList(0)` (same technique as Cranelift's
    /// `jit_constants`: copy-on-write detaches on first push).
    empty_list: Rc<Vec<Value>>,
}

/// Debug builds only: before every op of the interpreter loop, check that `op`
/// stays above its frame's locals and inside the stack buffer. Counted here a second time,
/// independently of `Program::verify`, so that a gap in the verifier panics
/// (see the IR fuzz test) instead of corrupting memory.
#[cfg(debug_assertions)]
fn debug_check_op(op: Op, f: &zal_ir::Function, stack_base: usize, base: usize, sp: usize, cap: usize) {
    const V: usize = std::mem::size_of::<Value>();
    let (pops, pushes): (usize, usize) = match op {
        Op::Const(_) | Op::Unit | Op::LoadLocal(_) | Op::TakeLocal(_) | Op::IndexLL(..) | Op::LoadField(..) | Op::LoadPayload(_) | Op::LenLocal(_) => (0, 1),
        Op::LoadLocal2(..) => (0, 2),
        Op::IncLocal(..) | Op::ForNext(..) | Op::MovePayload(..) | Op::Jump(_) | Op::RetryTick => (0, 0),
        Op::StoreLocal(_) | Op::Pop | Op::JumpIfFalse(_) | Op::JumpIfTrue(_) | Op::JumpIfNotTag(..) | Op::UnwrapOrJump(..) | Op::Ret | Op::Trap => (1, 0),
        Op::StoreLoad(_) | Op::Neg | Op::Not | Op::TagIs(_) | Op::Payload | Op::TupleGet(_) | Op::FieldGet(_) | Op::Await | Op::BudgetAwait => (1, 1),
        Op::JumpIfNotLt(_) | Op::MapGetJump(..) => (2, 0),
        Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge | Op::Index | Op::AwaitTimeout | Op::CkptLeave(_) => (2, 1),
        Op::CkptEnter(_) => (1, 2),
        Op::SplitTuple(k) => (1, k as usize),
        Op::Call(_, n) | Op::Spawn(_, n) | Op::BudgetSpawn(_, n) | Op::Extern(_, n) | Op::Builtin(_, n) => (n as usize, 1),
        Op::MakeTuple(n) | Op::MakeRecord(n) | Op::MakeList(n) | Op::AwaitAll(n) | Op::Race(n) | Op::ConcatN(n) => (n as usize, 1),
        Op::MakeVariant(_, has) => (has as usize, 1),
        Op::UpdLocal(b, _) => (if matches!(b, Builtin::Push | Builtin::Remove) { 1 } else { 2 }, 0),
    };
    let top_local = match op {
        Op::LoadLocal(a) | Op::TakeLocal(a) | Op::StoreLocal(a) | Op::StoreLoad(a) | Op::IncLocal(a, _) | Op::LoadField(a, _) | Op::LoadPayload(a) | Op::LenLocal(a) => Some(a as usize),
        Op::UnwrapOrJump(a, _) | Op::MapGetJump(a, _) | Op::UpdLocal(_, a) => Some(a as usize),
        Op::LoadLocal2(a, b) | Op::IndexLL(a, b) | Op::MovePayload(a, b) => Some(a.max(b) as usize),
        Op::ForNext(b, _) => Some(b as usize + 2),
        _ => None,
    };
    let floor = base + f.locals as usize * V;
    assert!(sp >= floor + pops * V, "{op:?} in `{}` pops below its frame", f.name);
    assert!(sp - pops * V + pushes * V <= stack_base + cap * V, "{op:?} in `{}` pushes past the reserved stack", f.name);
    assert!(top_local.is_none_or(|l| l < f.locals as usize), "{op:?} in `{}` uses a local out of range", f.name);
}

/// Deepest value `str`/`print` format when an allocation guard is installed.
const RENDER_MAX_DEPTH: usize = 10_000;

/// Longest path from `v` to a leaf, counting each shared sub-value once
/// (values are immutable, so they form a DAG, never a cycle). None when `v`
/// has more than `max_nodes` distinct containers. No recursion.
fn value_height(v: &Value, max_nodes: usize) -> Option<usize> {
    fn id(v: &Value) -> Option<usize> {
        match v {
            Value::List(xs) => Some(Rc::as_ptr(xs) as *const u8 as usize),
            Value::Tuple(xs) | Value::Record(xs) => Some(Rc::as_ptr(xs) as *const u8 as usize),
            Value::Map(m) => Some(Rc::as_ptr(m) as *const u8 as usize),
            Value::Variant(_, Some(x)) => Some(Rc::as_ptr(x) as *const u8 as usize),
            _ => None,
        }
    }
    fn kids(v: &Value) -> Box<dyn Iterator<Item = &Value> + '_> {
        match v {
            Value::List(xs) => Box::new(xs.iter()),
            Value::Tuple(xs) | Value::Record(xs) => Box::new(xs.iter()),
            Value::Map(m) => Box::new(m.values()),
            Value::Variant(_, Some(x)) => Box::new(std::iter::once(&**x)),
            _ => Box::new(std::iter::empty()),
        }
    }
    let Some(root) = id(v) else { return Some(1) };
    let mut height: HashMap<usize, usize> = HashMap::new();
    let mut todo: Vec<(&Value, bool)> = vec![(v, false)];
    while let Some((n, expanded)) = todo.pop() {
        let Some(nid) = id(n) else { continue };
        if expanded {
            let h = 1 + kids(n).map(|c| id(c).map_or(1, |cid| height.get(&cid).copied().unwrap_or(1))).max().unwrap_or(0);
            height.insert(nid, h);
            continue;
        }
        if height.contains_key(&nid) {
            continue;
        }
        if height.len() >= max_nodes {
            return None;
        }
        todo.push((n, true));
        todo.extend(kids(n).filter(|c| id(c).is_some_and(|cid| !height.contains_key(&cid))).map(|c| (c, false)));
    }
    height.get(&root).copied()
}

#[cold]
#[inline(never)]
fn fail_str(msg: &str) -> RunError {
    RunError { msg: msg.to_string(), trace: vec![] }
}

#[cold]
#[inline(never)]
fn fail_fmt(args: std::fmt::Arguments<'_>) -> RunError {
    RunError { msg: args.to_string(), trace: vec![] }
}

#[cold]
#[inline(never)]
fn grow_stack(stack: &mut Vec<Value>, want_cap: usize) {
    let len = stack.len();
    stack.reserve(want_cap - len);
}

#[cold]
#[inline(never)]
fn grow_frames(frames: &mut Vec<Frame>) {
    frames.reserve(frames.len().max(16));
}

#[allow(unsafe_code)]
#[inline(never)]
unsafe fn op_eq_slow(a: *mut Value, b: *mut Value, is_eq: bool) {
    let bv = b.read();
    let av = a.read();
    a.write(Value::Bool((av == bv) == is_eq));
}

#[allow(unsafe_code)]
#[cold]
#[inline(never)]
unsafe fn op_arith_slow(a: *mut Value, b: *mut Value, op: Op) -> Result<(), RunError> {
    let (f, name): (fn(i64, i64) -> Option<i64>, &str) = match op {
        Op::Sub => (i64::checked_sub, "-"),
        Op::Mul => (i64::checked_mul, "*"),
        Op::Div => (i64::checked_div, "/"),
        Op::Mod => (i64::checked_rem, "%"),
        _ => unreachable!(),
    };
    match (&*a, &*b) {
        (Value::Int(x), Value::Int(y)) => match f(*x, *y) {
            Some(r) => {
                a.write(Value::Int(r));
                Ok(())
            }
            None => Err(fail_fmt(format_args!("integer {name} overflow or division by zero"))),
        },
        (Value::Dur(x), Value::Dur(y)) => match f(*x, *y) {
            Some(r) => {
                a.write(Value::Dur(r));
                Ok(())
            }
            None => Err(fail_fmt(format_args!("duration {name} overflow"))),
        },
        (av, bv) => Err(fail_fmt(format_args!("internal: bad operands {av} {bv}"))),
    }
}

#[allow(unsafe_code)]
#[cold]
#[inline(never)]
unsafe fn op_cmp_slow(a: *mut Value, b: *mut Value, op: Op) -> Result<(), RunError> {
    let ord = match (&*a, &*b) {
        (Value::Int(x), Value::Int(y)) | (Value::Dur(x), Value::Dur(y)) => x.cmp(y),
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        (av, bv) => return Err(fail_fmt(format_args!("internal: cannot compare {av} and {bv}"))),
    };
    let r = match op {
        Op::Lt => ord.is_lt(),
        Op::Le => ord.is_le(),
        Op::Gt => ord.is_gt(),
        Op::Ge => ord.is_ge(),
        _ => unreachable!(),
    };
    value::drop_fast(b);
    value::drop_fast(a);
    a.write(Value::Bool(r));
    Ok(())
}

#[allow(unsafe_code)]
#[cold]
#[inline(never)]
unsafe fn op_lt_slow(a: *mut Value, b: *mut Value) -> Result<bool, RunError> {
    let lt = match (&*a, &*b) {
        (Value::Int(x), Value::Int(y)) | (Value::Dur(x), Value::Dur(y)) => x < y,
        (Value::Str(x), Value::Str(y)) => x < y,
        (av, bv) => return Err(fail_fmt(format_args!("internal: cannot compare {av} and {bv}"))),
    };
    value::drop_fast(b);
    value::drop_fast(a);
    Ok(lt)
}

fn trap<T>(msg: impl Into<String>) -> Result<T, RunError> {
    Err(RunError { msg: msg.into(), trace: vec![] })
}

impl<'p, H: Host, B: Broker> Vm<'p, H, B> {
    pub fn new(prog: &'p Program, host: H, broker: B) -> Self {
        value::init_fast_rc_layout();
        // Bytecode is verified once; the interpreter's unchecked stack access depends on it.
        let verified = prog.verify();
        let consts = prog
            .consts
            .iter()
            .map(|c| match c {
                Const::Int(n) => Value::Int(*n),
                Const::Str(s) => Value::Str(Rc::from(s.as_str())),
                Const::Bool(b) => Value::Bool(*b),
                Const::Dur(ms) => Value::Dur(*ms),
            })
            .collect();
        Vm {
            prog,
            consts,
            fibers: Vec::with_capacity(16),
            nfib: 0,
            ready: VecDeque::new(),
            timers: BinaryHeap::new(),
            host,
            broker,
            calls: Default::default(),
            call_meters: Default::default(),
            next_call: 1,
            calls_before: 0,
            calls_cap: None,
            calls_replayed: 0,
            inflight: 0,
            deferred: VecDeque::new(),
            budget: Budget::default(),
            deadline: None,
            stats: Stats::default(),
            output: vec![],
            echo_print: false,
            pool: Vec::new(),
            id_pool: Vec::new(),
            time_limit: None,
            max_stack: verified.as_ref().cloned().unwrap_or_default(),
            invalid: verified.err(),
            profile: None,
            native: Vec::new(),
            fninfo: Vec::new(),
            drop_slots: Vec::new(),
            interrupt: None,
            alloc_ok: None,
            keep_output: true,
            durable: None,
            metered: prog.ir_version >= 3,
            alloc_limits: prog.functions.iter().any(|f| f.budget.as_ref().is_some_and(|b| b.max_alloc_bytes.is_some())),
            empty_list: Rc::new(Vec::new()),
        }
    }

    /// Make the next runs durable: completed checkpoints are written to
    /// `store` under `run_id`, and checkpoints already in it are replayed.
    pub fn set_journal(&mut self, run_id: &str, store: Box<dyn JournalStore>) -> Result<(), String> {
        journal::validate_run_id(run_id)?;
        self.durable = Some(Durable { run_id: run_id.to_string(), store });
        Ok(())
    }

    /// Give the journal back (e.g. to inspect it after a run).
    pub fn take_journal(&mut self) -> Option<Box<dyn JournalStore>> {
        self.durable.take().map(|d| d.store)
    }

    /// Bind the journal to this program, entry and arguments (a resumed run
    /// must be the same run), then do the host's v2 handshake.
    fn begin_durable(&mut self, entry: &str, args: &[Value], fidx: u32) -> Result<(), RunError> {
        let Some(d) = self.durable.as_mut() else { return Ok(()) };
        let f = &self.prog.functions[fidx as usize];
        let args_json: Vec<serde_json::Value> = args.iter().zip(&f.params).map(|(v, (_, t))| value::to_json(v, t, self.prog)).collect();
        // `uncounted_retries` is a note about the compilation, not part of what
        // runs: journals written before it existed must still match.
        let ir = match self.prog.uncounted_retries {
            true => zal_ir::Program { uncounted_retries: false, ..self.prog.clone() }.to_json(),
            false => self.prog.to_json(),
        };
        let a = serde_json::to_string(&args_json).unwrap_or_default();
        let fp = format!("{:016x}", fnv64(&[ir.as_bytes(), entry.as_bytes(), a.as_bytes()]));
        let jerr = |m: String| RunError { msg: format!("journal: {m}"), trace: vec![] };
        let me = serde_json::json!({ "program": fp, "entry": entry });
        match d.store.get(&d.run_id, RUN_KEY).map_err(jerr)? {
            Some(e) if e.value == me => {}
            Some(_) => {
                return trap(format!(
                    "journal of run `{}` was written by a different program, entry or arguments; resume needs the same run, or use a new run id",
                    d.run_id
                ))
            }
            None => d.store.put(&d.run_id, RUN_KEY, JournalEntry::new(me)).map_err(jerr)?,
        }
        let completed: Vec<String> = d.store.list(&d.run_id).map_err(jerr)?.into_iter().map(|(k, _)| k).filter(|k| k != RUN_KEY).collect();
        self.host
            .start_run(&RunInfo { run_id: &d.run_id, completed: &completed })
            .map_err(|m| RunError { msg: m, trace: vec![] })
    }

    /// `CkptEnter`: (replayed value, true) on a journal hit, else (step key, false).
    fn ckpt_enter(&mut self, fid: u32, name: &Value, body: u32) -> Result<(Value, bool, Usage), String> {
        let Some(d) = self.durable.as_mut() else { return Ok((Value::Unit, false, Usage::default())) };
        let Value::Str(name) = name else { return Err("internal: checkpoint name".into()) };
        let f = &mut self.fibers[fid as usize];
        if f.dscope.is_empty() {
            f.dscope.push(DScope::new(Rc::from("")));
        }
        let sc = f.dscope.last_mut().unwrap();
        let n = {
            let c = sc.names.entry(name.clone()).or_insert(0);
            *c += 1;
            *c - 1
        };
        let key = sc.child(&format!("{name}#{n}"));
        match d.store.get(&d.run_id, &key).map_err(|m| format!("journal: {m}"))? {
            Some(e) => {
                let ty = &self.prog.functions[body as usize].ret;
                let v = value::from_json(&e.value, ty, self.prog)
                    .map_err(|m| format!("journal entry `{key}` does not fit the checkpoint's type `{ty}` ({m}); was the program changed?"))?;
                self.stats.replayed += 1;
                let used = match &e.usage {
                    Some(u) => Usage::from_json(u).map_err(|m| format!("journal entry `{key}`: {m}"))?,
                    None => Usage::default(),
                };
                Ok((v, true, used))
            }
            None => {
                f.dscope.push(DScope::new(key.clone()));
                if self.metered {
                    f.meters.push(Rc::new(Meter::new(MeterKind::Ckpt, zal_ir::Budget::default(), None)));
                }
                Ok((Value::Str(key), false, Usage::default()))
            }
        }
    }

    /// `CkptLeave`: journal the body's result under its step key.
    fn ckpt_leave(&mut self, fid: u32, key: &Value, v: &Value, body: u32) -> Result<(), String> {
        let Some(d) = self.durable.as_mut() else { return Ok(()) };
        let Value::Str(key) = key else { return Err("internal: checkpoint key".into()) };
        let f = &mut self.fibers[fid as usize];
        match f.dscope.last() {
            Some(s) if f.dscope.len() > 1 && s.prefix == *key => {
                f.dscope.pop();
            }
            _ => return Err("internal: checkpoint scope".into()),
        }
        // The checker keeps secrets out of checkpoint results; refuse anyway
        // rather than write plaintext (or a placeholder) to durable storage.
        if value::has_secret(v) {
            return Err(format!("checkpoint `{key}` returned a secret; secrets are never journaled"));
        }
        let ty = &self.prog.functions[body as usize].ret;
        let j = value::to_json(v, ty, self.prog);
        let mut entry = JournalEntry::new(j);
        if self.metered {
            if let Some(i) = f.meters.iter().rposition(|m| m.kind == MeterKind::Ckpt) {
                entry.usage = Some(f.meters.remove(i).usage().to_json());
            }
        }
        d.store.put(&d.run_id, key, entry).map_err(|m| format!("journal: {m}"))?;
        self.stats.journaled += 1;
        Ok(())
    }

    /// Durable runs: name the scope of a fiber `parent` just spawned.
    #[cold]
    fn durable_spawn(&mut self, parent: u32, child: u32) {
        let p = &mut self.fibers[parent as usize];
        if p.dscope.is_empty() {
            p.dscope.push(DScope::new(Rc::from("")));
        }
        let sc = p.dscope.last_mut().unwrap();
        let prefix = sc.child(&format!("@{}", sc.spawns));
        sc.spawns += 1;
        let c = &mut self.fibers[child as usize];
        c.dscope.clear();
        c.dscope.push(DScope::new(prefix));
    }

    /// Install a hook polled at every deadline check (loop back-edges and
    /// calls at the slice limit, and between waits). Returning `Some(msg)`
    /// traps the run, so a host can stop a run that only computes.
    pub fn set_interrupt(&mut self, f: fn() -> Option<String>) {
        self.interrupt = Some(f);
    }

    /// Install a hook asked before allocations sized by program data; it
    /// gets the byte count and returns false to trap instead of allocating.
    /// Machine code does not ask, so with a guard every function runs
    /// interpreted.
    pub fn set_alloc_guard(&mut self, f: fn(usize) -> bool) {
        self.alloc_ok = Some(f);
    }

    #[inline]
    fn alloc_allowed(&self, bytes: usize) -> bool {
        self.alloc_ok.is_none_or(|f| f(bytes))
    }

    /// `v` as text, or None when the allocation guard refuses its size. The
    /// guard is asked while the text grows, so a value whose text is far
    /// larger than its memory (shared sub-values) stops early.
    fn render(&self, v: &Value) -> Option<String> {
        let Some(ok) = self.alloc_ok else { return Some(v.to_string()) };
        struct Bounded {
            s: String,
            ok: fn(usize) -> bool,
        }
        impl std::fmt::Write for Bounded {
            fn write_str(&mut self, x: &str) -> std::fmt::Result {
                let need = self.s.len() + x.len();
                if need > self.s.capacity() && !(self.ok)(need.max(self.s.capacity() * 2)) {
                    return Err(std::fmt::Error);
                }
                self.s.push_str(x);
                Ok(())
            }
        }
        // Formatting recurses once per nesting level; refuse values deeper
        // than a thread stack can format.
        if value_height(v, 1 << 24).is_none_or(|h| h > RENDER_MAX_DEPTH) {
            return None;
        }
        let mut b = Bounded { s: String::new(), ok };
        std::fmt::write(&mut b, format_args!("{v}")).ok()?;
        Some(b.s)
    }

    /// Polls the interrupt hook; `Some(msg)` means trap.
    #[inline]
    fn interrupted(&self) -> Option<String> {
        self.interrupt.and_then(|f| f())
    }

    /// Install machine-code bodies: `table[i]` runs function `i` instead of
    /// the interpreter (`None` = interpret).
    ///
    /// # Safety
    /// Every `Some(f)` in `table` must have been compiled for `self.prog`'s
    /// function `i` using the ZAL native ABI, and the memory backing those
    /// function pointers (e.g. a JIT module or linked AOT object) must stay
    /// alive and executable for as long as this `Vm` holds `table`.
    #[allow(unsafe_code)]
    pub unsafe fn set_native(&mut self, mut table: Vec<Option<NativeFn>>) {
        table.resize(self.prog.functions.len(), None);
        if table.iter().all(|f| f.is_none()) {
            table.clear();
        }
        self.fninfo = self.prog.functions.iter().zip(&self.max_stack).map(|(f, m)| [f.locals as u32, m + 1]).collect();
        // Returns look at every local's tag; the checker's static slot tags are
        // not trusted (a wrong one would leak the value).
        self.drop_slots = Vec::new();
        self.native = table;
    }

    /// Host-imposed wall-clock limit for every run (traps like a budget timeout).
    pub fn set_time_limit(&mut self, d: Duration) {
        self.time_limit = Some(d);
    }

    /// Forget what an earlier run left behind. A run that trapped can still
    /// have calls in flight, calls waiting for a slot and timers; fiber ids are
    /// reused, so none of them may reach a fiber of the next run.
    fn reset_run(&mut self) {
        for id in std::mem::take(&mut self.calls).into_keys() {
            self.host.cancel(id);
        }
        self.call_meters.clear();
        self.inflight = 0;
        self.deferred.clear();
        self.ready.clear();
        self.timers.clear();
        self.calls_before = self.stats.host_calls;
        self.calls_replayed = 0;
    }

    /// Run `entry` to completion. The broker must grant every effect the entry
    /// declares before anything executes, and again for each individual call.
    pub fn run(&mut self, entry: &str, args: Vec<Value>) -> Result<Value, RunError> {
        if let Some(e) = &self.invalid {
            return trap(e.clone());
        }
        let Some((fidx, f)) = self.prog.function(entry) else {
            return trap(format!("no function `{entry}`"));
        };
        if f.params.len() != args.len() {
            return trap(format!("`{entry}` takes {} argument(s), got {}", f.params.len(), args.len()));
        }
        if let Some((_, (name, ty))) = args.iter().zip(&f.params).find(|(v, (_, ty))| !value::conforms(v, ty, self.prog)) {
            return trap(format!("argument `{name}` of `{entry}` does not have the declared type `{ty}`"));
        }
        for e in &f.effects {
            if e.ends_with(".*") {
                continue; // wildcard requests are checked per concrete call
            }
            self.broker.authorize(e).map_err(|m| RunError { msg: format!("preflight denied: {m}"), trace: vec![] })?;
        }
        self.budget = f.budget.clone().unwrap_or_default();
        // The host's caps are ceilings; the declared budget can only go lower.
        let caps = self.broker.caps();
        fn tighter<T: Ord + Copy>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(x), Some(y)) => Some(x.min(y)),
                (x, y) => x.or(y),
            }
        }
        self.budget.timeout_ms = tighter(self.budget.timeout_ms, caps.timeout_ms);
        self.budget.max_parallel = tighter(self.budget.max_parallel, caps.max_parallel);
        self.budget.max_tool_calls = tighter(self.budget.max_tool_calls, caps.max_tool_calls);
        self.budget.max_steps = tighter(self.budget.max_steps, caps.max_steps);
        self.budget.max_retries = tighter(self.budget.max_retries, caps.max_retries);
        self.budget.max_tokens = tighter(self.budget.max_tokens, caps.max_tokens);
        self.budget.max_cost_micros = tighter(self.budget.max_cost_micros, caps.max_cost_micros);
        self.budget.max_alloc_bytes = tighter(self.budget.max_alloc_bytes, caps.max_alloc_bytes);
        // First: the host must see the old run's cancels before the new run starts.
        self.reset_run();
        if caps.max_retries.is_some() && self.prog.uncounted_retries {
            return trap(
                "the host limits `max_retries`, but this program was compiled without a retry counter; name `max_retries` in its budget and compile it again",
            );
        }
        if self.budget.max_parallel == Some(0) && !f.effects.is_empty() {
            return trap("`max_parallel` is 0, so no host call could ever start; allow at least 1, or deny the tools in the policy");
        }
        // Usage counts in journals whenever a limit counts it, also when only
        // the host sets the limit: a resume must not start at zero.
        self.calls_cap = caps.max_tool_calls;
        self.metered = self.prog.ir_version >= 3 || self.budget.is_v3() || self.calls_cap.is_some();
        // A limit too far away for the clock is no limit.
        self.deadline = self.budget.timeout_ms.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms.max(0) as u64)));
        if let Some(l) = self.time_limit {
            if let Some(d) = Instant::now().checked_add(l) {
                self.deadline = Some(self.deadline.map_or(d, |x| x.min(d)));
                if self.budget.timeout_ms.is_none() {
                    self.budget.timeout_ms = Some(i64::try_from(l.as_millis()).unwrap_or(i64::MAX));
                }
            }
        }
        self.begin_durable(entry, &args, fidx)?;
        self.nfib = 0;
        let root = self.new_fiber(fidx, args);
        if self.budget.is_v3() {
            // Step/retry/token/cost limits of the run: crossing one traps.
            let m = Meter::new(MeterKind::Run, self.budget.clone(), None);
            self.alloc_limits |= self.budget.max_alloc_bytes.is_some();
            self.fibers[root as usize].meters.push(Rc::new(m));
        }
        let mut turns: u64 = 0;
        loop {
            while let Some(fid) = self.ready.pop_front() {
                if self.fibers[fid as usize].state != State::Ready {
                    continue;
                }
                match self.exec(fid)? {
                    Step::Suspend => {}
                    Step::Finished(v) => self.finish(fid, v)?,
                    Step::Op(_) => unreachable!("dispatcher-internal step left exec"),
                }
                if self.fibers[root as usize].state == State::Done {
                    return Ok(self.fibers[root as usize].result.take().unwrap_or(Value::Unit));
                }
                turns += 1;
                // A turn is shorter than a slice when fibers keep blocking or
                // finishing, so the check at the slice limit may never come.
                if turns % 64 == 0 {
                    self.fire_due_timers();
                    self.check_deadline()?;
                }
                if !self.calls.is_empty() && self.ready.len() > 64 && turns % 64 == 0 {
                    let now = Instant::now();
                    self.deliver(now)?;
                }
            }
            if self.fibers[root as usize].state == State::Done {
                return Ok(self.fibers[root as usize].result.take().unwrap_or(Value::Unit));
            }
            if self.calls.is_empty() && self.timers.is_empty() && self.deferred.is_empty() {
                return trap("deadlock: every task is waiting and nothing can wake them");
            }
            let mut until = self.timers.peek().map(|Reverse((t, _, _))| *t);
            if let Some(d) = self.deadline {
                until = Some(until.map_or(d, |u| u.min(d)));
            }
            if self.calls.is_empty() {
                if let Some(u) = until {
                    let now = Instant::now();
                    if u > now {
                        // With an interrupt hook, sleep in short steps so the
                        // hook is polled while the run waits on a timer.
                        let step = if self.interrupt.is_some() { (u - now).min(Duration::from_millis(10)) } else { u - now };
                        std::thread::sleep(step);
                    }
                }
            } else {
                self.deliver_until(until)?;
            }
            self.fire_timers();
            self.check_deadline()?;
        }
    }

    fn check_deadline(&self) -> Result<(), RunError> {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return trap(format!("budget exceeded: timeout of {} ms", self.budget.timeout_ms.unwrap_or(0)));
        }
        if let Some(m) = self.interrupted() {
            return trap(m);
        }
        Ok(())
    }

    fn deliver(&mut self, now: Instant) -> Result<(), RunError> {
        let done = self.host.poll(Some(now), self.prog);
        self.complete(done)
    }

    fn deliver_until(&mut self, until: Option<Instant>) -> Result<(), RunError> {
        let done = self.host.poll(until, self.prog);
        self.complete(done)
    }

    #[cfg_attr(feature = "profiling", inline(never))]
    fn complete(&mut self, done: Vec<(u64, Result<Value, String>)>) -> Result<(), RunError> {
        for (id, r) in done {
            let Some((fid, ext)) = self.calls.remove(&id) else { continue };
            self.inflight -= 1;
            self.release_scope_slots(id);
            let v = r.map_err(|m| RunError { msg: format!("host failure: {m}"), trace: vec![] })?;
            self.check_host_value(ext, &v)?;
            let stop = self.account_usage(fid, id)?;
            let f = &mut self.fibers[fid as usize];
            if f.state == State::Waiting && f.wait == Wait::Host(id) {
                if stop {
                    // Its budget scope failed: the scope's awaiter cancels it.
                    f.wait = Wait::None;
                } else {
                    f.stack.push(v);
                    f.wait = Wait::None;
                    f.state = State::Ready;
                    self.ready.push_back(fid);
                }
            }
            self.start_deferred()?;
        }
        Ok(())
    }

    /// A host's answer has the declared type, or the run traps. The message
    /// names types only: the value may be a secret.
    fn check_host_value(&self, ext: u32, v: &Value) -> Result<(), RunError> {
        let e = &self.prog.externs[ext as usize];
        if value::conforms(v, &e.ret, self.prog) {
            return Ok(());
        }
        trap(format!("host failure in `{}`: the returned value does not have the declared type `{}`", e.name, e.ret))
    }

    /// `fire_timers` for places that run often: `timeout`, `sleep` and scope
    /// deadlines must fire while other fibers compute, not only when all wait.
    #[inline]
    fn fire_due_timers(&mut self) {
        if !self.timers.is_empty() {
            self.fire_timers();
        }
    }

    fn fire_timers(&mut self) {
        let now = Instant::now();
        while let Some(Reverse((t, fid, gen))) = self.timers.peek().copied() {
            if t > now {
                break;
            }
            self.timers.pop();
            let f = &self.fibers[fid as usize];
            if f.gen == gen {
                self.wake(fid);
            }
        }
    }

    #[cfg_attr(feature = "profiling", inline(never))]
    fn new_fiber(&mut self, func: u32, args: Vec<Value>) -> u32 {
        let (mut stack, frames) = self.pool.pop().unwrap_or_default();
        stack.extend(args);
        self.start_fiber(func, stack, frames)
    }

    /// Start a child whose `argc` arguments are the top of `parent`'s stack.
    #[allow(unsafe_code)]
    fn spawn_from(&mut self, func: u32, parent: &mut Vec<Value>, argc: usize) -> u32 {
        let (mut stack, frames) = self.pool.pop().unwrap_or_default();
        let locals = self.prog.functions[func as usize].locals as usize;
        // One reservation for the arguments, locals and verified operand depth
        // (what start_fiber's resize + reserve would do in two steps).
        let need = locals.max(argc) + self.max_stack[func as usize] as usize + 1;
        if stack.capacity() < need {
            stack.reserve(need);
        }
        let at = parent.len() - argc;
        // SAFETY: the argc values move from the parent's top into the fresh
        // (empty, pooled) stack, which has room; the parent forgets them.
        unsafe {
            std::ptr::copy_nonoverlapping(parent.as_ptr().add(at), stack.as_mut_ptr(), argc);
            parent.set_len(at);
            stack.set_len(argc);
        }
        self.start_fiber(func, stack, frames)
    }

    fn start_fiber(&mut self, func: u32, mut stack: Vec<Value>, mut frames: Vec<Frame>) -> u32 {
        let locals = self.prog.functions[func as usize].locals as usize;
        for _ in stack.len()..locals {
            stack.push(Value::Unit);
        }
        stack.reserve(self.max_stack[func as usize] as usize + 1);
        frames.push(Frame { func, pc: 0, base: 0 });
        let id = self.nfib as u32;
        self.nfib += 1;
        if let Some(f) = self.fibers.get_mut(id as usize) {
            // A fiber of an earlier run: reuse its slot (and its lists).
            f.frames = frames;
            f.stack = stack;
            f.state = State::Ready;
            f.wait = Wait::None;
            f.result = None;
            f.children.clear();
            f.awaiters.clear();
            if f.children.capacity() == 0 {
                f.children = self.id_pool.pop().unwrap_or_default();
            }
            if f.awaiters.capacity() == 0 {
                f.awaiters = self.id_pool.pop().unwrap_or_default();
            }
            f.gen = 0;
            f.deadline = None;
            f.dscope.clear();
            f.meters.clear();
        } else {
            self.fibers.push(Fiber {
                frames,
                stack,
                state: State::Ready,
                wait: Wait::None,
                result: None,
                children: self.id_pool.pop().unwrap_or_default(),
                awaiters: self.id_pool.pop().unwrap_or_default(),
                gen: 0,
                deadline: None,
                dscope: Vec::new(),
                meters: Vec::new(),
            });
        }
        self.ready.push_back(id);
        self.stats.fibers += 1;
        id
    }

    #[cfg_attr(feature = "profiling", inline(never))]
    fn wake(&mut self, fid: u32) {
        let f = &mut self.fibers[fid as usize];
        if f.state == State::Waiting && f.wait == Wait::Reexec {
            f.state = State::Ready;
            f.wait = Wait::None;
            self.ready.push_back(fid);
        }
    }

    #[cfg_attr(feature = "profiling", inline(never))]
    fn finish(&mut self, fid: u32, v: Value) -> Result<(), RunError> {
        let f = &mut self.fibers[fid as usize];
        f.state = State::Done;
        f.result = Some(v);
        f.stack = Vec::new();
        f.frames = Vec::new();
        let mut children = std::mem::take(&mut f.children);
        let mut awaiters = std::mem::take(&mut f.awaiters);
        // Structured concurrency: a finished task takes its unawaited children with it.
        for &c in &children {
            self.cancel_tree(c)?;
        }
        for &a in &awaiters {
            self.wake(a);
        }
        if self.id_pool.len() < 8192 {
            children.clear();
            awaiters.clear();
            self.id_pool.push(children);
            self.id_pool.push(awaiters);
        }
        Ok(())
    }

    #[cfg_attr(feature = "profiling", inline(never))]
    fn cancel_tree(&mut self, fid: u32) -> Result<(), RunError> {
        let f = &mut self.fibers[fid as usize];
        if matches!(f.state, State::Done | State::Cancelled) {
            return Ok(());
        }
        let wait = f.wait;
        f.state = State::Cancelled;
        f.stack = Vec::new();
        f.frames = Vec::new();
        let children = std::mem::take(&mut f.children);
        let awaiters = std::mem::take(&mut f.awaiters);
        match wait {
            Wait::Host(id) => {
                self.host.cancel(id);
                if self.calls.remove(&id).is_some() {
                    self.inflight -= 1;
                    self.release_scope_slots(id);
                }
            }
            Wait::Slot => self.deferred.retain(|(d, _, _)| *d != fid),
            _ => {}
        }
        for c in children {
            self.cancel_tree(c)?;
        }
        for a in awaiters {
            self.wake(a);
        }
        // A freed slot starts deferred calls; their denials and budget traps
        // must surface, not vanish.
        self.start_deferred()
    }

    #[cfg_attr(feature = "profiling", inline(never))]
    fn start_deferred(&mut self) -> Result<(), RunError> {
        while self.budget.max_parallel.is_none_or(|m| self.inflight < m) {
            // The oldest deferred call whose scopes have a free slot; a full
            // inner scope must not block calls of other scopes behind it.
            let Some(i) = self.deferred.iter().position(|(f, _, _)| self.scope_slots_free(*f)) else { break };
            let Some((fid, ext, args)) = self.deferred.remove(i) else { break };
            match self.issue(fid, ext, args)? {
                Some(v) => {
                    let f = &mut self.fibers[fid as usize];
                    f.stack.push(v);
                    f.wait = Wait::None;
                    f.state = State::Ready;
                    self.ready.push_back(fid);
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Every `budget(max_parallel: n)` scope of fiber `fid` has a free slot.
    #[inline]
    fn scope_slots_free(&self, fid: u32) -> bool {
        self.fibers[fid as usize].meters.iter().all(|m| m.limits.max_parallel.is_none_or(|n| m.inflight.get() < n))
    }

    /// A host call of fiber `fid` may start now (run-wide and scope slots).
    #[inline]
    fn has_slot(&self, fid: u32) -> bool {
        self.budget.max_parallel.is_none_or(|m| self.inflight < m) && self.scope_slots_free(fid)
    }

    fn release_scope_slots(&mut self, id: u64) {
        if let Some(ms) = self.call_meters.remove(&id) {
            for m in ms {
                m.inflight.set(m.inflight.get().saturating_sub(1));
            }
        }
    }

    /// Authorize and start a host call. Some(v) when the host answered synchronously.
    #[cfg_attr(feature = "profiling", inline(never))]
    fn issue(&mut self, fid: u32, ext_idx: u32, args: Vec<Value>) -> Result<Option<Value>, RunError> {
        let ext = &self.prog.externs[ext_idx as usize];
        self.stats.host_calls += 1;
        if let Some(max) = self.budget.max_tool_calls {
            if self.stats.host_calls - self.calls_before > max {
                return trap(format!("budget exceeded: more than {max} tool calls"));
            }
        }
        if let Some(max) = self.calls_cap {
            if (self.stats.host_calls - self.calls_before).saturating_add(self.calls_replayed) > max {
                return trap(format!("budget exceeded: more than {max} tool calls"));
            }
        }
        if !self.fibers[fid as usize].meters.is_empty() && self.charge(fid, Usage { tool_calls: 1, ..Usage::default() })? {
            // Over a scope's `max_tool_calls`: the call is not made.
            self.stop_fiber(fid);
            return Ok(None);
        }
        self.broker
            .authorize(&ext.effect)
            .map_err(|m| RunError { msg: format!("capability denied for `{}`: {m}", ext.name), trace: vec![] })?;
        let id = self.next_call;
        self.next_call += 1;
        let reply = match &self.durable {
            None => self.host.call(id, ext, args, self.prog),
            Some(d) => {
                let cp = self.fibers[fid as usize].dscope.last().map(|s| &*s.prefix).filter(|p| !p.is_empty());
                self.host.call_ctx(id, ext, args, self.prog, &CallCtx { run_id: &d.run_id, checkpoint: cp })
            }
        };
        match reply {
            Reply::Done(Ok(v)) => {
                self.check_host_value(ext_idx, &v)?;
                if self.account_usage(fid, id)? {
                    self.stop_fiber(fid);
                    return Ok(None);
                }
                Ok(Some(v))
            }
            Reply::Done(Err(m)) => trap(format!("host failure in `{}`: {m}", ext.name)),
            Reply::Pending => {
                self.calls.insert(id, (fid, ext_idx));
                self.inflight += 1;
                let ms: Vec<Rc<Meter>> = self.fibers[fid as usize].meters.iter().filter(|m| m.limits.max_parallel.is_some()).cloned().collect();
                if !ms.is_empty() {
                    for m in &ms {
                        m.inflight.set(m.inflight.get() + 1);
                    }
                    self.call_meters.insert(id, ms);
                }
                self.stats.max_inflight = self.stats.max_inflight.max(self.inflight);
                let f = &mut self.fibers[fid as usize];
                f.state = State::Waiting;
                f.wait = Wait::Host(id);
                Ok(None)
            }
        }
    }

    /// Charge `u` to every meter of fiber `fid` (IR v3). A crossed run limit
    /// traps; a crossed scope limit fails that scope and wakes its awaiter,
    /// which cancels the scope's fibers. Returns true when fiber `fid` runs
    /// in a failed scope and must not continue.
    fn charge(&mut self, fid: u32, u: Usage) -> Result<bool, RunError> {
        let meters = &self.fibers[fid as usize].meters;
        if meters.is_empty() {
            return Ok(false);
        }
        let mut trigger = false;
        for m in meters {
            m.add_usage(&u);
            if m.failed.get().is_some() || m.exceeded().is_some() {
                trigger = true;
            }
        }
        if trigger {
            return self.charge_failed(fid);
        }
        Ok(false)
    }

    /// Slow path when any meter of `fid` is already failed or just crossed a
    /// limit: fails scopes outermost-first, wakes awaiters, or traps on a
    /// run-level limit.
    #[cold]
    #[inline(never)]
    fn charge_failed(&mut self, fid: u32) -> Result<bool, RunError> {
        let meters = self.fibers[fid as usize].meters.clone();
        let mut stop = false;
        for m in &meters {
            if m.failed.get().is_none() {
                if let Some(tag) = m.exceeded() {
                    match m.kind {
                        MeterKind::Ckpt => {}
                        MeterKind::Run => return trap(format!("budget exceeded: {}", budget::describe(tag, &m.limits))),
                        MeterKind::Scope(root) => {
                            m.failed.set(Some(tag));
                            let aw = self.fibers[root as usize].awaiters.clone();
                            for a in aw {
                                self.wake(a);
                            }
                        }
                    }
                }
            }
            stop |= m.failed.get().is_some();
        }
        Ok(stop)
    }

    /// Park a fiber of a failed budget scope until the scope cancels it.
    fn stop_fiber(&mut self, fid: u32) {
        let f = &mut self.fibers[fid as usize];
        f.state = State::Waiting;
        f.wait = Wait::None;
    }

    /// Tokens and cost of the completed host call `id`, charged to `fid`.
    fn account_usage(&mut self, fid: u32, id: u64) -> Result<bool, RunError> {
        let u = self.host.usage(id).map_err(|m| RunError { msg: format!("host failure: {m}"), trace: vec![] })?;
        if u.is_zero() {
            return Ok(false);
        }
        self.stats.tokens = self.stats.tokens.saturating_add(u.tokens);
        self.stats.cost_micros = self.stats.cost_micros.saturating_add(u.cost_micros);
        self.charge(fid, Usage { tokens: u.tokens, cost_micros: u.cost_micros, ..Usage::default() })
    }

    /// Steps counted in a turn's preemption counter, charged when the turn
    /// ends (or at the slice limit, a checkpoint boundary).
    #[inline(never)]
    fn charge_steps(&mut self, fid: u32, n: u32) -> Result<bool, RunError> {
        if n == 0 {
            return Ok(false);
        }
        self.stats.steps = self.stats.steps.saturating_add(n as u64);
        if self.fibers[fid as usize].meters.is_empty() {
            return Ok(false);
        }
        self.charge_steps_meters(fid, n)
    }

    #[inline(never)]
    fn charge_steps_meters(&mut self, fid: u32, n: u32) -> Result<bool, RunError> {
        let meters = &self.fibers[fid as usize].meters;
        let add = n as u64;
        let mut trigger = false;
        for m in meters {
            trigger |= m.add_steps(add);
        }
        if trigger {
            return self.charge_failed(fid);
        }
        Ok(false)
    }

    /// Fiber `fid` runs under a `max_alloc_bytes` limit (its own scope, an
    /// enclosing one or the run's).
    #[inline]
    fn alloc_metered(&self, fid: u32) -> bool {
        self.alloc_limits && self.fibers[fid as usize].meters.iter().any(|m| m.limits.max_alloc_bytes.is_some())
    }

    /// Charge `bytes` about to be allocated by fiber `fid`, before allocating,
    /// so a scope fails instead of the process running out of memory. Returns
    /// true when the fiber's scope failed and it must not continue.
    #[inline(never)]
    fn charge_alloc(&mut self, fid: u32, bytes: usize) -> Result<bool, RunError> {
        let meters = &self.fibers[fid as usize].meters;
        let add = bytes as u64;
        let mut trigger = false;
        for m in meters {
            trigger |= m.add_alloc(add);
        }
        if trigger {
            return self.charge_failed(fid);
        }
        Ok(false)
    }

    fn trace_of(&self, frames: &[Frame], pc_now: usize) -> Vec<String> {
        let mut out = Vec::new();
        for (i, fr) in frames.iter().enumerate().rev() {
            let f = &self.prog.functions[fr.func as usize];
            let pc = if i == frames.len() - 1 { pc_now } else { fr.pc };
            let line = f.lines.get(pc.saturating_sub(1)).copied().unwrap_or(0);
            out.push(format!("{} (line {line})", f.name));
        }
        out
    }

    fn task_of(&self, v: &Value) -> Result<u32, RunError> {
        match v {
            Value::Task(t) => Ok(*t),
            _ => trap("internal: expected a task handle"),
        }
    }

    /// Run one fiber until it blocks or finishes.
    #[cfg_attr(feature = "profiling", inline(never))]
    fn exec(&mut self, fid: u32) -> Result<Step, RunError> {
        let mut stack = std::mem::take(&mut self.fibers[fid as usize].stack);
        let mut frames = std::mem::take(&mut self.fibers[fid as usize].frames);
        let mut ops = 0u64;
        let r = self.exec_inner(fid, &mut stack, &mut frames, &mut ops);
        self.stats.ops += ops;
        match r {
            Ok(Step::Suspend) => {
                let f = &mut self.fibers[fid as usize];
                f.stack = stack;
                f.frames = frames;
                Ok(Step::Suspend)
            }
            Ok(done) => {
                // Recycle the buffers; the values are dropped here.
                stack.clear();
                frames.clear();
                if self.pool.len() < 4096 {
                    self.pool.push((stack, frames));
                }
                Ok(done)
            }
            Err(mut e) => {
                if e.trace.is_empty() {
                    let pc = frames.last().map(|f| f.pc).unwrap_or(0);
                    e.trace = self.trace_of(&frames, pc);
                }
                Err(e)
            }
        }
    }

    fn exec_inner(&mut self, fid: u32, stack: &mut Vec<Value>, frames: &mut Vec<Frame>, ops_out: &mut u64) -> Result<Step, RunError> {
        let mut ops: u64 = 0;
        let mut slice = 0;
        // Allocation metering lives in the interpreter; machine code does not
        // charge, so a fiber under a memory limit runs interpreted.
        let r = if self.native.is_empty() || self.alloc_metered(fid) || self.alloc_ok.is_some() {
            self.exec_loop::<MODE_INTERP>(fid, stack, frames, &mut ops, &mut slice)
        } else {
            self.exec_mixed(fid, stack, frames, &mut ops, &mut slice)
        };
        *ops_out = ops;
        let r = r?;
        // Steps of this turn not yet charged at a slice limit.
        if slice != 0 {
            self.stats.steps = self.stats.steps.saturating_add(slice as u64);
            if !self.fibers[fid as usize].meters.is_empty() && self.charge_steps_meters(fid, slice)? {
                if let Step::Suspend = r {
                    self.stop_fiber(fid);
                }
            }
        }
        Ok(r)
    }

    /// Dispatcher for programs with machine code: runs the top frame natively
    /// when its function has a body, else in the interpreter, and follows
    /// calls and returns across the two until the fiber blocks or finishes.
    /// One session and one context serve the whole turn; native->native
    /// calls and returns go straight from body to body.
    #[allow(unsafe_code)]
    fn exec_mixed(&mut self, fid: u32, stack: &mut Vec<Value>, frames: &mut Vec<Frame>, ops: &mut u64, slice_out: &mut u32) -> Result<Step, RunError> {
        // Machine code re-enters the VM through these raw pointers while the
        // dispatcher is still on the call stack. The dispatcher therefore
        // works through the same pointers and holds no reference across a
        // body: a live `&mut` would promise the compiler that the body cannot
        // move the stack buffer, which it does when it grows.
        let this: *mut Self = self;
        let stack: *mut Vec<Value> = stack;
        let frames: *mut Vec<Frame> = frames;
        let mut sess = rt::Session {
            op: Self::op_entry,
            tick: Self::tick_entry,
            prog: self.prog,
            consts: self.consts.as_ptr(),
            max_stack: self.max_stack.as_ptr(),
            fninfo: self.fninfo.as_ptr(),
            drop_slots: if self.drop_slots.is_empty() { std::ptr::null() } else { self.drop_slots.as_ptr() },
            native: self.native.as_ptr(),
            vm: this as *mut std::ffi::c_void,
            fid,
            profiling: self.profile.is_some(),
            stack,
            frames,
            ops: 0,
            err: None,
            done: None,
        };
        let sess: *mut rt::Session = &mut sess;
        let mut ctx = ZalCtx {
            vm: sess as *mut std::ffi::c_void,
            stack: std::ptr::null_mut(),
            sp: 0,
            base: 0,
            pc: 0,
            func: 0,
            // One preemption counter for the whole turn, as in the interpreter.
            slice: 0,
        };
        let ctx: *mut ZalCtx = &mut ctx;
        // SAFETY: all five pointers are valid for the whole call, and `self`,
        // `stack`, `frames` and the session are reached only through them
        // until it returns.
        unsafe {
            let r = Self::exec_mixed_inner(this, sess, ctx, stack, frames);
            *ops += (*sess).ops;
            *slice_out = (*ctx).slice;
            r
        }
    }

    /// # Safety
    /// The pointers must be valid and, apart from the copies machine code
    /// reaches through `ctx`, the only way to their targets. References made
    /// here end before the next `body` call.
    #[allow(unsafe_code)]
    unsafe fn exec_mixed_inner(this: *mut Self, sess: *mut rt::Session, ctx: *mut ZalCtx, stack: *mut Vec<Value>, frames: *mut Vec<Frame>) -> Result<Step, RunError> {
        let fid = (*sess).fid;
        // The function table does not change during a run.
        let native: *const Option<NativeFn> = (*sess).native;
        loop {
            let (fi, base, pc) = {
                let fr = (&*frames).last().unwrap();
                (fr.func, fr.base, fr.pc)
            };
            let Some(mut body) = *native.add(fi as usize) else {
                match (*this).exec_loop::<MODE_MIXED>(fid, &mut *stack, &mut *frames, &mut (*sess).ops, &mut (*ctx).slice)? {
                    Step::Op(_) => continue,
                    s => return Ok(s),
                }
            };
            (*ctx).stack = (*stack).as_mut_ptr();
            (*ctx).sp = (*stack).len() as u64;
            (*ctx).base = base as u64;
            (*ctx).pc = pc as u32;
            (*ctx).func = fi;
            // Hot native->native path: after CALL/RET the runtime left ctx
            // pointing at the new top frame.
            let code = loop {
                let code = body(ctx, (*ctx).pc);
                if code == ZAL_EXIT_CALL || code == ZAL_EXIT_RET {
                    if let Some(b) = *native.add((*ctx).func as usize) {
                        body = b;
                        continue;
                    }
                }
                break code;
            };
            debug_assert!((*ctx).sp as usize <= (*stack).capacity());
            (*stack).set_len((*ctx).sp as usize);
            match code {
                ZAL_EXIT_CALL | ZAL_EXIT_RET => {}
                ZAL_EXIT_SUSPEND => return Ok(Step::Suspend),
                ZAL_EXIT_TRAP => {
                    return Err((*sess).err.take().unwrap_or_else(|| RunError { msg: "internal: native code trapped without a recorded error".into(), trace: vec![] }));
                }
                ZAL_EXIT_DONE => return Ok(Step::Finished((*sess).done.take().unwrap_or(Value::Unit))),
                c => {
                    let prog = (*this).prog;
                    return trap(format!("internal: native code of `{}` returned exit code {c}", prog.functions[(*ctx).func as usize].name));
                }
            }
        }
    }

    /// Slow generic path of `zal_rt_op` for this `Vm<H, B>`: one op through
    /// the interpreter's own code (ops the lean path in `rt` does not cover).
    #[allow(unsafe_code)]
    unsafe fn op_entry(ctx: *mut ZalCtx, pc: u32) -> u32 {
        let s = &mut *((*ctx).vm as *mut rt::Session);
        let vm = &mut *(s.vm as *mut Self);
        let stack = &mut *s.stack;
        let frames = &mut *s.frames;
        debug_assert!((*ctx).sp as usize <= stack.capacity());
        stack.set_len((*ctx).sp as usize);
        if !s.profiling {
            if let Some(code) = vm.sched_op(s, ctx, pc, stack, frames) {
                rt::sync_ctx(ctx, stack, frames);
                return code;
            }
        }
        frames.last_mut().unwrap().pc = pc as usize;
        let mut slice = (*ctx).slice;
        let r = vm.exec_loop::<MODE_ONE>(s.fid, stack, frames, &mut s.ops, &mut slice);
        (*ctx).slice = slice;
        let code = match r {
            Ok(Step::Op(c)) => c,
            Ok(Step::Suspend) => ZAL_EXIT_SUSPEND,
            Ok(Step::Finished(v)) => {
                s.done = Some(v);
                ZAL_EXIT_DONE
            }
            Err(e) => {
                s.err = Some(e);
                ZAL_EXIT_TRAP
            }
        };
        rt::sync_ctx(ctx, stack, frames);
        code
    }

    /// Spawn/Await/AwaitAll/Extern for native code without setting up the
    /// interpreter loop: the same steps as their `exec_loop` arms. None =
    /// not handled here (other ops, error paths): run `exec_loop` instead.
    #[allow(unsafe_code)]
    #[inline(always)]
    unsafe fn sched_op(&mut self, s: &mut rt::Session, ctx: *mut ZalCtx, pc: u32, stack: &mut Vec<Value>, frames: &mut [Frame]) -> Option<u32> {
        let fid = s.fid;
        let op = *self.prog.functions[(*ctx).func as usize].code.get(pc as usize)?;
        let suspend_here = |vm: &mut Self, frames: &mut [Frame]| {
            // Re-execute this op on wake.
            frames.last_mut().unwrap().pc = pc as usize;
            let f = &mut vm.fibers[fid as usize];
            f.state = State::Waiting;
            f.wait = Wait::Reexec;
            ZAL_EXIT_SUSPEND
        };
        match op {
            Op::Spawn(fi, argc) => {
                let c = self.spawn_from(fi, stack, argc as usize);
                self.fibers[fid as usize].children.push(c);
                if self.durable.is_some() {
                    self.durable_spawn(fid, c);
                }
                // Same as the interpreter: the child charges every budget
                // scope of its parent (0.4 missed this on machine code, so
                // spawned work escaped scope limits under Cranelift).
                if !self.fibers[fid as usize].meters.is_empty() {
                    let ms = self.fibers[fid as usize].meters.clone();
                    self.fibers[c as usize].meters = ms;
                }
                stack.push(Value::Task(c));
                // One step, as in the interpreter.
                match self.charge_steps(fid, 1) {
                    Ok(false) => Some(native::ZAL_NEXT),
                    Ok(true) => {
                        frames.last_mut().unwrap().pc = pc as usize + 1;
                        self.stop_fiber(fid);
                        Some(ZAL_EXIT_SUSPEND)
                    }
                    Err(e) => {
                        frames.last_mut().unwrap().pc = pc as usize + 1;
                        s.err = Some(e);
                        Some(ZAL_EXIT_TRAP)
                    }
                }
            }
            Op::Await => {
                let Some(Value::Task(c)) = stack.last() else { return None };
                let c = *c;
                match self.fibers[c as usize].state {
                    State::Done => {
                        let v = self.fibers[c as usize].result.clone().unwrap_or(Value::Unit);
                        *stack.last_mut().unwrap() = v;
                        Some(native::ZAL_NEXT)
                    }
                    State::Cancelled => None,
                    _ => {
                        self.add_awaiter(c, fid);
                        Some(suspend_here(self, frames))
                    }
                }
            }
            Op::AwaitAll(n) => {
                let at = stack.len() - n as usize;
                let mut blocked = None;
                for h in &stack[at..] {
                    let Value::Task(c) = h else { return None };
                    match self.fibers[*c as usize].state {
                        State::Done => {}
                        State::Cancelled => return None,
                        _ => {
                            blocked = Some(*c);
                            break;
                        }
                    }
                }
                if let Some(c) = blocked {
                    self.add_awaiter(c, fid);
                    return Some(suspend_here(self, frames));
                }
                let vs: Rc<[Value]> = stack[at..]
                    .iter()
                    .map(|h| match h {
                        Value::Task(c) => self.fibers[*c as usize].result.clone().unwrap_or(Value::Unit),
                        _ => Value::Unit,
                    })
                    .collect();
                stack.truncate(at);
                stack.push(Value::Tuple(vs));
                Some(native::ZAL_NEXT)
            }
            Op::Builtin(Builtin::AwaitAny, 1) => {
                // The interpreter's AwaitAny arm without the loop set-up;
                // anything unusual (non-task, empty, all cancelled) goes there.
                let Some(Value::List(hs)) = stack.last() else { return None };
                let mut live = false;
                for (i, h) in hs.iter().enumerate() {
                    let Value::Task(c) = h else { return None };
                    match self.fibers[*c as usize].state {
                        State::Done => {
                            let v = self.fibers[*c as usize].result.clone().unwrap_or(Value::Unit);
                            // `let (k, r) = await_any(..)`: the next op splits
                            // the pair; push both directly (no tuple) and
                            // resume after the split.
                            let code = &self.prog.functions[(*ctx).func as usize].code;
                            if code.get(pc as usize + 1) == Some(&Op::SplitTuple(2)) {
                                *stack.last_mut().unwrap() = Value::Int(i as i64);
                                stack.push(v);
                                frames.last_mut().unwrap().pc = pc as usize + 2;
                                return Some(native::ZAL_JUMP);
                            }
                            *stack.last_mut().unwrap() = Value::Tuple(Rc::new([Value::Int(i as i64), v]));
                            return Some(native::ZAL_NEXT);
                        }
                        State::Cancelled => {}
                        _ => live = true,
                    }
                }
                if !live {
                    return None;
                }
                for h in hs.iter() {
                    let Value::Task(c) = h else { unreachable!() };
                    let a = &mut self.fibers[*c as usize].awaiters;
                    if !a.contains(&fid) {
                        a.push(fid);
                    }
                }
                Some(suspend_here(self, frames))
            }
            Op::Extern(ei, argc) => {
                frames.last_mut().unwrap().pc = pc as usize + 1;
                let args = stack.split_off(stack.len() - argc as usize);
                if !self.has_slot(fid) {
                    self.deferred.push_back((fid, ei, args));
                    self.stats.deferred += 1;
                    let f = &mut self.fibers[fid as usize];
                    f.state = State::Waiting;
                    f.wait = Wait::Slot;
                    return Some(ZAL_EXIT_SUSPEND);
                }
                Some(match self.issue(fid, ei, args) {
                    Ok(Some(v)) => {
                        stack.push(v);
                        native::ZAL_NEXT
                    }
                    Ok(None) => ZAL_EXIT_SUSPEND,
                    Err(e) => {
                        s.err = Some(e);
                        ZAL_EXIT_TRAP
                    }
                })
            }
            _ => None,
        }
    }

    /// Slow part of `zal_rt_tick` (slice limit reached): the interpreter's
    /// deadline check and fair preemption, resuming at `pc`.
    #[allow(unsafe_code)]
    unsafe fn tick_entry(ctx: *mut ZalCtx, pc: u32) -> u32 {
        let s = &mut *((*ctx).vm as *mut rt::Session);
        let vm = &mut *(s.vm as *mut Self);
        let stack = &mut *s.stack;
        let frames = &mut *s.frames;
        stack.set_len((*ctx).sp as usize);
        frames.last_mut().unwrap().pc = pc as usize;
        (*ctx).pc = pc;
        let n = (*ctx).slice;
        (*ctx).slice = 0;
        match vm.charge_steps(s.fid, n) {
            Err(e) => {
                s.err = Some(e);
                return ZAL_EXIT_TRAP;
            }
            Ok(true) => {
                vm.stop_fiber(s.fid);
                return ZAL_EXIT_SUSPEND;
            }
            Ok(false) => {}
        }
        if vm.deadline.is_some_and(|d| Instant::now() >= d) {
            s.err = Some(RunError { msg: format!("budget exceeded: timeout of {} ms", vm.budget.timeout_ms.unwrap_or(0)), trace: vec![] });
            return ZAL_EXIT_TRAP;
        }
        if let Some(m) = vm.interrupted() {
            s.err = Some(RunError { msg: m, trace: vec![] });
            return ZAL_EXIT_TRAP;
        }
        vm.fire_due_timers();
        if !vm.ready.is_empty() {
            vm.fibers[s.fid as usize].state = State::Ready;
            vm.ready.push_back(s.fid);
            return ZAL_EXIT_SUSPEND;
        }
        0
    }

    #[cold]
    #[inline(never)]
    fn record_profile(&mut self, frames: &[Frame], func: &zal_ir::Function, pc: usize, op: Op, ops: &mut u64) {
        *ops += 1;
        let p = self.profile.as_mut().unwrap();
        let fi = frames.last().unwrap().func;
        let name = format!("{:?}", op);
        let kind = name.split('(').next().unwrap_or("").to_string();
        *p.entry((fi, kind.clone())).or_insert(0) += 1;
        // Op pairs within straight-line code, for superinstruction selection.
        if pc + 1 < func.code.len() {
            let next = format!("{:?}", func.code[pc + 1]);
            let nk = next.split('(').next().unwrap_or("").to_string();
            *p.entry((u32::MAX, format!("{kind} > {nk}"))).or_insert(0) += 1;
        }
    }

    #[cold]
    #[inline(never)]
    fn tick_slow(&mut self, fid: u32, n: u32) -> Result<bool, RunError> {
        if self.charge_steps(fid, n)? {
            self.stop_fiber(fid);
            return Ok(true);
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return trap(format!("budget exceeded: timeout of {} ms", self.budget.timeout_ms.unwrap_or(0)));
        }
        if let Some(m) = self.interrupted() {
            return trap(m);
        }
        self.fire_due_timers();
        if !self.ready.is_empty() {
            // Fair preemption so one busy loop cannot starve sibling tasks.
            self.fibers[fid as usize].state = State::Ready;
            self.ready.push_back(fid);
            return Ok(true);
        }
        Ok(false)
    }

    #[inline(never)]
    fn op_add_slow(&mut self, fid: u32, stack: &mut Vec<Value>, alloc_metered: bool) -> Result<bool, RunError> {
        let b = stack.pop().unwrap();
        let a = stack.pop().unwrap();
        match (a, b) {
            (Value::Int(x), Value::Int(y)) => match x.checked_add(y) {
                Some(r) => stack.push(Value::Int(r)),
                None => return Err(fail_str("integer overflow in +")),
            },
            (Value::Dur(x), Value::Dur(y)) => stack.push(Value::Dur(x.saturating_add(y))),
            (Value::Str(x), Value::Str(y)) => {
                let total = x.len() + y.len();
                if !self.alloc_allowed(total) {
                    return Err(fail_fmt(format_args!("out of memory: string of {total} bytes exceeds the run's memory limit")));
                }
                if alloc_metered && self.charge_alloc(fid, total)? {
                    return Ok(true);
                }
                let s = if x.is_empty() {
                    y
                } else if y.is_empty() {
                    x
                } else {
                    value::concat_str2(&x, &y)
                };
                stack.push(Value::Str(s));
            }
            (a, b) => return Err(fail_fmt(format_args!("internal: cannot add {a} and {b}"))),
        }
        Ok(false)
    }

    /// Out-of-line handler for scheduling, blocking, allocation-heavy, and
    /// cold ops so `exec_loop` stays compact inside the L1 instruction cache.
    #[inline(never)]
    fn exec_other(
        &mut self,
        fid: u32,
        op: Op,
        stack: &mut Vec<Value>,
        frames: &mut Vec<Frame>,
        pc: &mut usize,
        slice: &mut u32,
        alloc_metered: bool,
    ) -> Result<Option<Step>, RunError> {
        let prog = self.prog;
        macro_rules! save {
            () => {
                frames.last_mut().unwrap().pc = *pc;
            };
        }
        macro_rules! stop_here {
            () => {{
                save!();
                self.stop_fiber(fid);
                return Ok(Some(Step::Suspend));
            }};
        }
        macro_rules! alloc {
            ($n:expr) => {{
                if alloc_metered && self.charge_alloc(fid, $n)? {
                    stop_here!();
                }
            }};
        }
        macro_rules! flush_steps {
            () => {{
                let n = *slice;
                *slice = 0;
                if self.charge_steps(fid, n)? {
                    stop_here!();
                }
            }};
        }
        macro_rules! suspend_here {
            () => {{
                // Re-execute this op on wake.
                frames.last_mut().unwrap().pc = *pc - 1;
                let f = &mut self.fibers[fid as usize];
                f.state = State::Waiting;
                f.wait = Wait::Reexec;
                return Ok(Some(Step::Suspend));
            }};
        }
        macro_rules! fail {
            ($($t:tt)*) => {{
                save!();
                return Err(fail_fmt(format_args!($($t)*)));
            }};
        }

        match op {
            Op::Extern(ei, argc) => {
                save!();
                let args = stack.split_off(stack.len() - argc as usize);
                if !self.has_slot(fid) {
                    self.deferred.push_back((fid, ei, args));
                    self.stats.deferred += 1;
                    let f = &mut self.fibers[fid as usize];
                    f.state = State::Waiting;
                    f.wait = Wait::Slot;
                    return Ok(Some(Step::Suspend));
                }
                match self.issue(fid, ei, args)? {
                    Some(v) => stack.push(v),
                    None => return Ok(Some(Step::Suspend)),
                }
            }
            Op::ConcatN(n) => {
                let at = stack.len() - n as usize;
                let mut total = 0;
                for v in &stack[at..] {
                    match v {
                        Value::Str(x) => total += x.len(),
                        v => fail!("internal: concat of {v}"),
                    }
                }
                if !self.alloc_allowed(total) {
                    fail!("out of memory: string of {total} bytes exceeds the run's memory limit");
                }
                alloc!(total);
                let out = value::concat_str_values(&stack[at..], total);
                stack.truncate(at);
                stack.push(Value::Str(out));
            }
            Op::Spawn(fi, argc) => {
                let c = self.spawn_from(fi, stack, argc as usize);
                self.fibers[fid as usize].children.push(c);
                if self.durable.is_some() {
                    self.durable_spawn(fid, c);
                }
                if !self.fibers[fid as usize].meters.is_empty() {
                    let ms = self.fibers[fid as usize].meters.clone();
                    self.fibers[c as usize].meters = ms;
                }
                stack.push(Value::Task(c));
                // A started task is a step like a call: a task that only
                // starts tasks would otherwise never count.
                save!();
                if self.charge_steps(fid, 1)? {
                    stop_here!();
                }
            }
            Op::BudgetSpawn(fi, argc) => {
                let c = self.spawn_from(fi, stack, argc as usize);
                self.fibers[fid as usize].children.push(c);
                if self.durable.is_some() {
                    self.durable_spawn(fid, c);
                }
                let limits = prog.functions[fi as usize].budget.clone().unwrap_or_default();
                let deadline = limits.timeout_ms.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms.max(0) as u64)));
                let mut ms = self.fibers[fid as usize].meters.clone();
                ms.push(Rc::new(Meter::new(MeterKind::Scope(c), limits, deadline)));
                self.fibers[c as usize].meters = ms;
                stack.push(Value::Task(c));
                save!();
                if self.charge_steps(fid, 1)? {
                    stop_here!();
                }
            }
            Op::BudgetAwait => {
                if self.fibers[fid as usize].meters.iter().any(|m| m.failed.get().is_some()) {
                    stop_here!();
                }
                let c = self.task_of(stack.last().unwrap())?;
                // The scope's own meter; checkpoint meters of the scope's fiber may sit above it.
                let Some(m) = self.fibers[c as usize].meters.iter().rev().find(|m| m.kind == MeterKind::Scope(c)).cloned() else {
                    fail!("internal: budget scope without a meter");
                };
                let st = self.fibers[c as usize].state;
                let now = Instant::now();
                if m.failed.get().is_none() && st != State::Done && m.deadline.is_some_and(|d| now >= d) {
                    m.failed.set(Some(0));
                }
                let f = &mut self.fibers[fid as usize];
                if let Some(tag) = m.failed.get() {
                    f.deadline = None;
                    f.gen += 1;
                    self.cancel_tree(c)?;
                    stack.pop();
                    stack.push(Value::Variant(1, Some(Rc::new(Value::Variant(tag, None)))));
                } else if st == State::Done {
                    f.deadline = None;
                    f.gen += 1;
                    stack.pop();
                    let v = self.fibers[c as usize].result.clone().unwrap_or(Value::Unit);
                    stack.push(Value::Variant(0, Some(Rc::new(v))));
                } else if st == State::Cancelled {
                    fail!("budget scope was cancelled");
                } else {
                    if let (Some(d), None) = (m.deadline, f.deadline) {
                        f.deadline = Some(d);
                        self.timers.push(Reverse((d, fid, f.gen)));
                    }
                    self.add_awaiter(c, fid);
                    suspend_here!();
                }
            }
            Op::RetryTick => {
                self.stats.retries += 1;
                if self.charge(fid, Usage { retries: 1, ..Usage::default() })? {
                    stop_here!();
                }
            }
            Op::Await => {
                let c = self.task_of(stack.last().unwrap())?;
                match self.fibers[c as usize].state {
                    State::Done => {
                        stack.pop();
                        stack.push(self.fibers[c as usize].result.clone().unwrap_or(Value::Unit));
                    }
                    State::Cancelled => fail!("awaited a cancelled task"),
                    _ => {
                        self.add_awaiter(c, fid);
                        suspend_here!();
                    }
                }
            }
            Op::AwaitAll(n) => {
                let at = stack.len() - n as usize;
                let mut blocked = None;
                for h in &stack[at..] {
                    let c = self.task_of(h)?;
                    match self.fibers[c as usize].state {
                        State::Done => {}
                        State::Cancelled => fail!("awaited a cancelled task"),
                        _ => {
                            blocked = Some(c);
                            break;
                        }
                    }
                }
                if let Some(c) = blocked {
                    self.add_awaiter(c, fid);
                    suspend_here!();
                }
                let hs = stack.split_off(at);
                let vs = hs.iter().map(|h| self.fibers[self.task_of(h).unwrap() as usize].result.clone().unwrap_or(Value::Unit)).collect();
                stack.push(Value::Tuple(vs));
            }
            Op::Race(n) => {
                let at = stack.len() - n as usize;
                let hs: Vec<u32> = stack[at..].iter().map(|h| self.task_of(h)).collect::<Result<_, _>>()?;
                match hs.iter().find(|c| self.fibers[**c as usize].state == State::Done) {
                    Some(&w) => {
                        let v = self.fibers[w as usize].result.clone().unwrap_or(Value::Unit);
                        for &c in &hs {
                            if c != w {
                                self.cancel_tree(c)?;
                            }
                        }
                        stack.truncate(at);
                        stack.push(v);
                    }
                    None => {
                        if hs.iter().all(|c| self.fibers[*c as usize].state == State::Cancelled) {
                            fail!("every racing task was cancelled");
                        }
                        for &c in &hs {
                            self.add_awaiter(c, fid);
                        }
                        suspend_here!();
                    }
                }
            }
            Op::AwaitTimeout => {
                let ms = match stack.last() {
                    Some(Value::Dur(ms)) => *ms,
                    _ => fail!("internal: timeout without duration"),
                };
                let c = self.task_of(&stack[stack.len() - 2])?;
                let st = self.fibers[c as usize].state;
                let now = Instant::now();
                let f = &mut self.fibers[fid as usize];
                if st == State::Done {
                    f.deadline = None;
                    f.gen += 1;
                    stack.truncate(stack.len() - 2);
                    let v = self.fibers[c as usize].result.clone().unwrap_or(Value::Unit);
                    stack.push(Value::Variant(1, Some(Rc::new(v))));
                } else if st == State::Cancelled || f.deadline.is_some_and(|d| now >= d) {
                    f.deadline = None;
                    f.gen += 1;
                    self.cancel_tree(c)?;
                    stack.truncate(stack.len() - 2);
                    stack.push(Value::Variant(0, None));
                } else {
                    if f.deadline.is_none() {
                        if let Some(d) = now.checked_add(Duration::from_millis(ms.max(0) as u64)) {
                            f.deadline = Some(d);
                            self.timers.push(Reverse((d, fid, f.gen)));
                        }
                    }
                    self.add_awaiter(c, fid);
                    suspend_here!();
                }
            }
            Op::Trap => {
                let m = stack.pop().unwrap();
                fail!("{m}");
            }
            Op::CkptEnter(g) => {
                if self.metered && self.durable.is_some() {
                    flush_steps!();
                }
                let name = stack.pop().unwrap();
                match self.ckpt_enter(fid, &name, g) {
                    Ok((v, hit, used)) => {
                        stack.push(v);
                        stack.push(Value::Bool(hit));
                        // A replayed checkpoint costs what it cost when it ran.
                        if !used.is_zero() {
                            self.stats.steps = self.stats.steps.saturating_add(used.steps);
                            self.calls_replayed = self.calls_replayed.saturating_add(used.tool_calls);
                            if self.charge(fid, used)? {
                                stop_here!();
                            }
                        }
                    }
                    Err(m) => fail!("{m}"),
                }
            }
            Op::CkptLeave(g) => {
                if self.metered && self.durable.is_some() {
                    flush_steps!();
                }
                let v = stack.pop().unwrap();
                let key = stack.pop().unwrap();
                if let Err(m) = self.ckpt_leave(fid, &key, &v, g) {
                    fail!("{m}");
                }
                stack.push(v);
            }
            Op::Builtin(b, argc) => {
                if let Some(step) = self.builtin(fid, b, argc, stack, alloc_metered)? {
                    match step {
                        BuiltinStep::Block => suspend_here!(),
                        BuiltinStep::Stop => stop_here!(),
                        BuiltinStep::Fail(m) => fail!("{m}"),
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(None)
    }

    #[allow(unsafe_code)]
    #[cfg_attr(feature = "profiling", inline(never))]
    fn exec_loop<const MODE: u8>(&mut self, fid: u32, stack: &mut Vec<Value>, frames: &mut Vec<Frame>, ops_out: &mut u64, slice_io: &mut u32) -> Result<Step, RunError> {
        let prog = self.prog;
        let fr = frames.last().unwrap();
        let mut func = &prog.functions[fr.func as usize];
        let mut code: *const Op = func.code.as_ptr();
        let consts: *const Value = self.consts.as_ptr();
        let mut pc = fr.pc;
        let mut base = fr.base;
        let mut slice: u32 = *slice_io;
        // MODE_ONE: what the single op did is read off the frame count and pc.
        let (start_pc, start_frames) = (pc, frames.len());
        // Hot-loop state kept in locals so the compiler can hold it in registers.
        let profiling = self.profile.is_some();
        let ops = ops_out;
        let alloc_metered = self.alloc_metered(fid);

        // Register-cached stack pointers: verified bytecode never underflows or
        // exceeds the frame's reserved capacity. Keep `stack.len() == 0` while
        // `sp` owns live slots so an unexpected panic cannot double-drop popped
        // values; `sync_sp!()` restores `stack.len()` before any helper or exit.
        let mut stack_base: *mut Value = stack.as_mut_ptr();
        let mut sp: *mut Value = unsafe { stack_base.add(stack.len()) };
        let mut base_ptr: *mut Value = unsafe { stack_base.add(base) };
        unsafe {
            stack.set_len(0);
        }

        macro_rules! sync_sp {
            () => {{
                #[allow(unused_unsafe)]
                let len = unsafe { sp.offset_from(stack_base) as usize };
                debug_assert!(len <= stack.capacity());
                #[allow(unused_unsafe)]
                unsafe {
                    stack.set_len(len);
                }
            }};
        }
        macro_rules! reload_sp {
            () => {{
                stack_base = stack.as_mut_ptr();
                #[allow(unused_unsafe)]
                unsafe {
                    sp = stack_base.add(stack.len());
                    base_ptr = stack_base.add(base);
                    stack.set_len(0);
                }
            }};
        }
        macro_rules! save {
            () => {{
                sync_sp!();
                #[allow(unused_unsafe)]
                unsafe {
                    frames.last_mut().unwrap_unchecked().pc = pc;
                }
                *slice_io = slice;
            }};
        }
        // The fiber runs in a failed budget scope: park it for cancellation.
        macro_rules! stop_here {
            () => {{
                save!();
                self.stop_fiber(fid);
                return Ok(Step::Suspend);
            }};
        }
        // Charge an allocation of `$n` bytes before making it (0.5 memory budgets).
        macro_rules! alloc {
            ($n:expr) => {{
                if alloc_metered {
                    match self.charge_alloc(fid, $n) {
                        Ok(false) => {}
                        Ok(true) => stop_here!(),
                        Err(e) => {
                            save!();
                            return Err(e);
                        }
                    }
                }
            }};
        }
        macro_rules! fail_s {
            ($msg:expr) => {{
                save!();
                return Err(fail_str($msg));
            }};
        }
        macro_rules! fail {
            ($($t:tt)*) => {{
                save!();
                return Err(fail_fmt(format_args!($($t)*)));
            }};
        }
        // Budget deadline and fair preemption are checked on loop back-edges
        // and calls only: every unbounded turn passes one of them (chains of
        // tasks are many turns; the scheduler checks the clock there), and
        // straight-line code pays nothing.
        macro_rules! tick {
            () => {
                slice += 1;
                if slice >= SLICE {
                    let n = slice;
                    slice = 0;
                    sync_sp!();
                    #[allow(unused_unsafe)]
                    unsafe {
                        frames.last_mut().unwrap_unchecked().pc = pc;
                    }
                    *slice_io = 0;
                    if self.tick_slow(fid, n)? {
                        return Ok(Step::Suspend);
                    }
                    #[allow(unused_unsafe)]
                    unsafe {
                        stack.set_len(0);
                    }
                }
            };
        }
        // Every taken backward branch counts as a tick, conditional ones too:
        // jump threading can turn a loop's back edge into a conditional jump,
        // and a crafted IR loop must not escape the timeout either.
        macro_rules! goto {
            ($t:expr) => {{
                let t = $t as usize;
                let back = t < pc;
                pc = t;
                if back {
                    tick!();
                }
            }};
        }
        macro_rules! int_arith {
            ($checked:ident, $op_val:expr) => {{
                let a = unsafe { sp.sub(2) };
                let b = unsafe { sp.sub(1) };
                if let (Value::Int(x), Value::Int(y)) = unsafe { (&*a, &*b) } {
                    if let Some(r) = x.$checked(*y) {
                        unsafe {
                            a.write(Value::Int(r));
                            sp = b;
                        }
                    } else {
                        if let Err(e) = unsafe { op_arith_slow(a, b, $op_val) } {
                            save!();
                            return Err(e);
                        }
                        sp = b;
                    }
                } else {
                    if let Err(e) = unsafe { op_arith_slow(a, b, $op_val) } {
                        save!();
                        return Err(e);
                    }
                    sp = b;
                }
            }};
        }
        macro_rules! int_cmp {
            ($cmp:tt, $op_val:expr) => {{
                let a = unsafe { sp.sub(2) };
                let b = unsafe { sp.sub(1) };
                if let (Value::Int(x), Value::Int(y)) = unsafe { (&*a, &*b) } {
                    let r = *x $cmp *y;
                    unsafe {
                        a.write(Value::Bool(r));
                        sp = b;
                    }
                } else {
                    if let Err(e) = unsafe { op_cmp_slow(a, b, $op_val) } {
                        save!();
                        return Err(e);
                    }
                    sp = b;
                }
            }};
        }

        loop {
            debug_assert!(pc < func.code.len());
            // SAFETY: `Program::verify` guarantees `pc < func.code.len()`.
            let op = unsafe { *code.add(pc) };
            #[cfg(debug_assertions)]
            debug_check_op(op, func, stack_base as usize, base_ptr as usize, sp as usize, stack.capacity());
            if profiling {
                self.record_profile(frames, func, pc, op, ops);
            }
            pc += 1;
            match op {
                Op::Const(i) => unsafe {
                    debug_assert!((i as usize) < self.consts.len());
                    value::clone_into(sp, consts.add(i as usize));
                    sp = sp.add(1);
                },
                Op::Unit => unsafe {
                    sp.write(Value::Unit);
                    sp = sp.add(1);
                },
                Op::LoadLocal(s) => unsafe {
                    value::clone_into(sp, base_ptr.add(s as usize));
                    sp = sp.add(1);
                },
                Op::TakeLocal(s) => unsafe {
                    let l = base_ptr.add(s as usize);
                    sp.write(l.replace(Value::Unit));
                    sp = sp.add(1);
                },
                Op::StoreLocal(s) => unsafe {
                    sp = sp.sub(1);
                    value::assign_fast(base_ptr.add(s as usize), sp.read());
                },
                Op::Pop => unsafe {
                    sp = sp.sub(1);
                    value::drop_fast(sp);
                },
                Op::Add => unsafe {
                    let a = sp.sub(2);
                    let b = sp.sub(1);
                    if let (Value::Int(x), Value::Int(y)) = (&*a, &*b) {
                        if let Some(r) = x.checked_add(*y) {
                            a.write(Value::Int(r));
                            sp = b;
                        } else {
                            fail_s!("integer overflow in +");
                        }
                    } else {
                        sync_sp!();
                        let stop = match self.op_add_slow(fid, stack, alloc_metered) {
                            Ok(s) => s,
                            Err(e) => {
                                frames.last_mut().unwrap_unchecked().pc = pc;
                                *slice_io = slice;
                                return Err(e);
                            }
                        };
                        reload_sp!();
                        if stop {
                            stop_here!();
                        }
                    }
                },
                Op::Sub => int_arith!(checked_sub, Op::Sub),
                Op::Mul => int_arith!(checked_mul, Op::Mul),
                Op::Div => int_arith!(checked_div, Op::Div),
                Op::Mod => int_arith!(checked_rem, Op::Mod),
                Op::Neg => unsafe {
                    let tp = sp.sub(1);
                    match &*tp {
                        Value::Int(x) => tp.write(Value::Int(x.checked_neg().unwrap_or(i64::MIN))),
                        Value::Dur(x) => tp.write(Value::Dur(-*x)),
                        v => fail!("internal: cannot negate {v}"),
                    }
                },
                Op::Not => unsafe {
                    let tp = sp.sub(1);
                    match &*tp {
                        Value::Bool(b) => tp.write(Value::Bool(!*b)),
                        v => fail!("internal: `!` on {v}"),
                    }
                },
                Op::Eq => unsafe {
                    let a = sp.sub(2);
                    let b = sp.sub(1);
                    if let (Value::Int(x), Value::Int(y)) = (&*a, &*b) {
                        a.write(Value::Bool(*x == *y));
                    } else {
                        op_eq_slow(a, b, true);
                    }
                    sp = b;
                },
                Op::Ne => unsafe {
                    let a = sp.sub(2);
                    let b = sp.sub(1);
                    if let (Value::Int(x), Value::Int(y)) = (&*a, &*b) {
                        a.write(Value::Bool(*x != *y));
                    } else {
                        op_eq_slow(a, b, false);
                    }
                    sp = b;
                },
                Op::Lt => int_cmp!(<, Op::Lt),
                Op::Le => int_cmp!(<=, Op::Le),
                Op::Gt => int_cmp!(>, Op::Gt),
                Op::Ge => int_cmp!(>=, Op::Ge),
                Op::Jump(t) => {
                    let t = t as usize;
                    let back = t < pc;
                    pc = t;
                    if back {
                        tick!();
                    }
                }
                Op::JumpIfFalse(t) => unsafe {
                    sp = sp.sub(1);
                    if let Value::Bool(b) = *sp {
                        if !b {
                            goto!(t);
                        }
                    } else {
                        value::drop_fast(sp);
                    }
                },
                Op::JumpIfTrue(t) => unsafe {
                    sp = sp.sub(1);
                    if let Value::Bool(b) = *sp {
                        if b {
                            goto!(t);
                        }
                    } else {
                        value::drop_fast(sp);
                    }
                },
                Op::Call(fi, argc) => unsafe {
                    let callee = prog.functions.get_unchecked(fi as usize);
                    let locals = callee.locals as usize;
                    let need = *self.max_stack.get_unchecked(fi as usize) as usize + 1;
                    let cur_sp = sp.offset_from(stack_base) as usize;
                    let nb = cur_sp - argc as usize;
                    let want = nb + locals.max(argc as usize);
                    if want + need > stack.capacity() {
                        stack.set_len(cur_sp);
                        grow_stack(stack, want + need);
                        stack.set_len(0);
                        stack_base = stack.as_mut_ptr();
                    }
                    let mut p = stack_base.add(cur_sp);
                    let end = stack_base.add(want);
                    while p < end {
                        p.write(Value::Unit);
                        p = p.add(1);
                    }
                    frames.last_mut().unwrap_unchecked().pc = pc;
                    let n = frames.len();
                    if n == frames.capacity() {
                        grow_frames(frames);
                    }
                    frames.as_mut_ptr().add(n).write(Frame { func: fi, pc: 0, base: nb });
                    frames.set_len(n + 1);
                    func = callee;
                    code = callee.code.as_ptr();
                    pc = 0;
                    base = nb;
                    base_ptr = stack_base.add(nb);
                    sp = end;
                    tick!();
                    if n >= 10_000 {
                        fail_s!("call depth limit exceeded (10000 frames)");
                    }
                    if MODE == MODE_MIXED && self.native.get_unchecked(fi as usize).is_some() {
                        sync_sp!();
                        *slice_io = slice;
                        return Ok(Step::Op(ZAL_EXIT_CALL));
                    }
                },
                Op::Ret => unsafe {
                    sp = sp.sub(1);
                    let v = sp.read();
                    let mut p = base_ptr;
                    while p < sp {
                        value::drop_fast(p);
                        p = p.add(1);
                    }
                    let n = frames.len() - 1;
                    frames.set_len(n);
                    if n == 0 {
                        *slice_io = slice;
                        return Ok(Step::Finished(v));
                    }
                    let fr = frames.get_unchecked(n - 1);
                    let caller = fr.func;
                    func = prog.functions.get_unchecked(caller as usize);
                    code = func.code.as_ptr();
                    pc = fr.pc;
                    base = fr.base;
                    base_ptr.write(v);
                    sp = base_ptr.add(1);
                    base_ptr = stack_base.add(base);
                    if MODE == MODE_MIXED && self.native.get_unchecked(caller as usize).is_some() {
                        sync_sp!();
                        *slice_io = slice;
                        return Ok(Step::Op(ZAL_EXIT_RET));
                    }
                },
                Op::MakeTuple(n) => unsafe {
                    let k = n as usize;
                    sp = sp.sub(k);
                    let xs = value::rc_slice_take(sp, k);
                    sp.write(Value::Tuple(xs));
                    sp = sp.add(1);
                },
                Op::TupleGet(i) => unsafe {
                    let tp = sp.sub(1);
                    match &*tp {
                        Value::Tuple(xs) => match xs.get(i as usize) {
                            Some(x) => {
                                let v = value::clone_fast(x);
                                value::drop_owned(tp);
                                tp.write(v);
                            }
                            None => fail!("internal: tuple index {i}"),
                        },
                        v => fail!("internal: tuple access on {v}"),
                    }
                },
                Op::MakeRecord(n) => unsafe {
                    let k = n as usize;
                    sp = sp.sub(k);
                    let xs = value::rc_slice_take(sp, k);
                    sp.write(Value::Record(xs));
                    sp = sp.add(1);
                },
                Op::FieldGet(i) => unsafe {
                    let tp = sp.sub(1);
                    match &*tp {
                        Value::Record(xs) => match xs.get(i as usize) {
                            Some(x) => {
                                let v = value::clone_fast(x);
                                value::drop_owned(tp);
                                tp.write(v);
                            }
                            None => fail!("internal: field index {i}"),
                        },
                        v => fail!("internal: field access on {v}"),
                    }
                },
                Op::MakeList(n) => {
                    alloc!(n as usize * VALUE_BYTES);
                    unsafe {
                        if n == 0 {
                            sp.write(Value::List(Rc::clone(&self.empty_list)));
                            sp = sp.add(1);
                        } else {
                            let k = n as usize;
                            sp = sp.sub(k);
                            let mut xs = Vec::with_capacity(k);
                            std::ptr::copy_nonoverlapping(sp, xs.as_mut_ptr(), k);
                            xs.set_len(k);
                            sp.write(Value::List(Rc::new(xs)));
                            sp = sp.add(1);
                        }
                    }
                }
                Op::Index => unsafe {
                    let lp = sp.sub(2);
                    let ip = sp.sub(1);
                    match (&*lp, &*ip) {
                        (Value::List(xs), Value::Int(i)) => match usize::try_from(*i).ok().and_then(|i| xs.get(i)) {
                            Some(elem) => {
                                let v = value::clone_fast(elem);
                                value::drop_owned(lp);
                                lp.write(v);
                                sp = ip;
                            }
                            None => fail!("index {} out of bounds (length {})", *i, xs.len()),
                        },
                        (l, i) => fail!("internal: index {l}[{i}]"),
                    }
                },
                Op::IncLocal(sl, k) => unsafe {
                    let l = base_ptr.add(sl as usize);
                    match &*l {
                        Value::Int(x) => match x.checked_add(k as i64) {
                            Some(r) => l.write(Value::Int(r)),
                            None => fail_s!("integer overflow in +"),
                        },
                        v => fail!("internal: increment of {v}"),
                    }
                },
                Op::LoadLocal2(a, b) => unsafe {
                    value::clone_into(sp, base_ptr.add(a as usize));
                    value::clone_into(sp.add(1), base_ptr.add(b as usize));
                    sp = sp.add(2);
                },
                Op::JumpIfNotLt(t) => unsafe {
                    let a = sp.sub(2);
                    let b = sp.sub(1);
                    let lt = if let (Value::Int(x), Value::Int(y)) = (&*a, &*b) {
                        sp = a;
                        *x < *y
                    } else {
                        match op_lt_slow(a, b) {
                            Ok(r) => {
                                sp = a;
                                r
                            }
                            Err(e) => {
                                save!();
                                return Err(e);
                            }
                        }
                    };
                    if !lt {
                        goto!(t);
                    }
                },
                Op::StoreLoad(sl) => unsafe {
                    let dst = base_ptr.add(sl as usize);
                    value::drop_fast(dst);
                    value::clone_into(dst, sp.sub(1));
                },
                Op::SplitTuple(n) => unsafe {
                    let tp = sp.sub(1);
                    match &*tp {
                        // The verifier reserved exactly n slots: any other length would
                        // over- or underrun the unchecked stack.
                        Value::Tuple(xs) if xs.len() != n as usize => fail!("internal: split of {}-tuple into {n}", xs.len()),
                        Value::Tuple(_) => {
                            sp = tp;
                            let Value::Tuple(xs) = tp.read() else { unreachable!() };
                            value::rc_slice_each(xs, |x| {
                                sp.write(x);
                                sp = sp.add(1);
                            });
                        }
                        v => fail!("internal: split of {v}"),
                    }
                },
                Op::JumpIfNotTag(tag, t) => unsafe {
                    let tp = sp.sub(1);
                    let hit = match &*tp {
                        Value::Variant(x, _) => {
                            let h = *x == tag;
                            value::drop_owned(tp);
                            h
                        }
                        Value::Bool(b) => *b as u16 == tag,
                        v => fail!("internal: tag test on {v}"),
                    };
                    sp = tp;
                    if !hit {
                        goto!(t);
                    }
                },
                Op::IndexLL(a, b) => unsafe {
                    match (&*base_ptr.add(a as usize), &*base_ptr.add(b as usize)) {
                        (Value::List(xs), Value::Int(i)) => match usize::try_from(*i).ok().and_then(|i| xs.get(i)) {
                            Some(v) => {
                                value::clone_into(sp, v);
                                sp = sp.add(1);
                            }
                            None => fail!("index {} out of bounds (length {})", *i, xs.len()),
                        },
                        (_, Value::Int(_)) => fail!("internal: index into {}", &*base_ptr.add(a as usize)),
                        (_, v) => fail!("internal: index {v}"),
                    }
                },
                Op::LoadField(a, f) => unsafe {
                    match &*base_ptr.add(a as usize) {
                        Value::Record(xs) => match xs.get(f as usize) {
                            Some(x) => {
                                value::clone_into(sp, x);
                                sp = sp.add(1);
                            }
                            None => fail!("internal: field index {f}"),
                        },
                        v => fail!("internal: field access on {v}"),
                    }
                },
                Op::LoadPayload(a) => unsafe {
                    match &*base_ptr.add(a as usize) {
                        Value::Variant(_, Some(p)) => {
                            value::clone_into(sp, &**p);
                            sp = sp.add(1);
                        }
                        v => fail!("internal: payload of {v}"),
                    }
                },
                Op::MovePayload(a, b) => unsafe {
                    match &*base_ptr.add(a as usize) {
                        Value::Variant(_, Some(p)) => {
                            let v = value::clone_fast(&**p);
                            value::assign_fast(base_ptr.add(b as usize), v);
                        }
                        v => fail!("internal: payload of {v}"),
                    }
                },
                Op::UnwrapOrJump(r, t) => unsafe {
                    let tp = sp.sub(1);
                    match &*tp {
                        Value::Variant(1, Some(_)) => {
                            sp = tp;
                            let Value::Variant(_, Some(p)) = tp.read() else { unreachable!() };
                            let v = Rc::try_unwrap(p).unwrap_or_else(|p| value::clone_fast(&*p));
                            value::assign_fast(base_ptr.add(r as usize), v);
                        }
                        Value::Variant(_, _) => {
                            sp = tp;
                            value::drop_owned(tp);
                            goto!(t);
                        }
                        v => fail!("internal: unwrap of {v}"),
                    }
                },
                Op::MapGetJump(r, t) => unsafe {
                    let mp = sp.sub(2);
                    let kp = sp.sub(1);
                    let got = match (&*mp, &*kp) {
                        (Value::Map(m), Value::Str(k)) => m.get(k).map(|v| value::clone_fast(v)),
                        _ => fail_s!("internal: map_get"),
                    };
                    value::drop_owned(kp);
                    value::drop_owned(mp);
                    sp = mp;
                    match got {
                        Some(v) => value::assign_fast(base_ptr.add(r as usize), v),
                        None => goto!(t),
                    }
                },
                Op::LenLocal(a) => unsafe {
                    let l = match &*base_ptr.add(a as usize) {
                        Value::List(xs) => xs.len(),
                        Value::Map(m) => m.len(),
                        Value::Str(s) => s.chars().count(),
                        v => fail!("internal: len of {v}"),
                    };
                    sp.write(Value::Int(l as i64));
                    sp = sp.add(1);
                },
                Op::UpdLocal(b, a) => match b {
                    Builtin::Push => {
                        alloc!(VALUE_BYTES);
                        unsafe {
                            sp = sp.sub(1);
                            let x = sp.read();
                            match &mut *base_ptr.add(a as usize) {
                                Value::List(xs) => value::list_push(xs, x),
                                v => {
                                    drop(x);
                                    fail!("internal: push on {v}");
                                }
                            }
                        }
                    }
                    Builtin::Remove => unsafe {
                        let ip = sp.sub(1);
                        match (&*ip, &mut *base_ptr.add(a as usize)) {
                            (Value::Int(i), Value::List(xs)) => {
                                let len = xs.len();
                                match usize::try_from(*i).ok().filter(|i| *i < len) {
                                    Some(idx) => {
                                        sp = ip;
                                        value::rc_mut(xs).remove(idx);
                                    }
                                    None => fail!("remove: index {} out of bounds (length {len})", *i),
                                }
                            }
                            (Value::Int(_), v) => fail!("internal: remove on {v}"),
                            _ => fail_s!("internal: remove index"),
                        }
                    },
                    Builtin::Set => unsafe {
                        let ip = sp.sub(2);
                        let xp = sp.sub(1);
                        match (&*ip, &mut *base_ptr.add(a as usize)) {
                            (Value::Int(i), Value::List(xs)) => {
                                let len = xs.len();
                                match usize::try_from(*i).ok().filter(|i| *i < len) {
                                    Some(idx) => {
                                        let x = xp.read();
                                        sp = ip;
                                        let slot = value::rc_mut(xs).get_unchecked_mut(idx);
                                        value::assign_fast(slot, x);
                                    }
                                    None => fail!("set: index {} out of bounds (length {len})", *i),
                                }
                            }
                            (Value::Int(_), v) => fail!("internal: set on {v}"),
                            _ => fail_s!("internal: set index"),
                        }
                    },
                    Builtin::MapSet => unsafe {
                        let kp = sp.sub(2);
                        let vp = sp.sub(1);
                        let bytes = match &*kp {
                            Value::Str(k) => map_entry_bytes(k),
                            _ => fail_s!("internal: map key"),
                        };
                        alloc!(bytes);
                        let v = vp.read();
                        let Value::Str(k) = kp.read() else { unreachable!() };
                        sp = kp;
                        match &mut *base_ptr.add(a as usize) {
                            Value::Map(m) => {
                                value::rc_mut(m).insert(k, v);
                            }
                            x => {
                                drop((k, v));
                                fail!("internal: map_set on {x}");
                            }
                        }
                    },
                    _ => fail!("internal: UpdLocal({b:?})"),
                },
                Op::ForNext(b, exit) => unsafe {
                    let slot = base_ptr.add(b as usize);
                    match (&*slot, &*slot.add(1)) {
                        (Value::List(xs), Value::Int(i)) => {
                            let idx = *i as usize;
                            if let Some(elem) = xs.get(idx) {
                                let v = value::clone_fast(elem);
                                value::assign_fast(slot.add(2), v);
                                slot.add(1).write(Value::Int(idx as i64 + 1));
                            } else {
                                goto!(exit);
                            }
                        }
                        (_, Value::Int(_)) => fail_s!("internal: loop over non-list"),
                        _ => fail_s!("internal: loop index"),
                    }
                },
                Op::MakeVariant(tag, has) => unsafe {
                    if has {
                        let tp = sp.sub(1);
                        let v = tp.read();
                        tp.write(Value::Variant(tag, Some(Rc::new(v))));
                    } else {
                        sp.write(Value::Variant(tag, None));
                        sp = sp.add(1);
                    }
                },
                Op::TagIs(tag) => unsafe {
                    let tp = sp.sub(1);
                    match &*tp {
                        Value::Variant(t, _) => {
                            let r = *t == tag;
                            value::drop_owned(tp);
                            tp.write(Value::Bool(r));
                        }
                        Value::Bool(b) => tp.write(Value::Bool(*b as u16 == tag)),
                        v => fail!("internal: tag test on {v}"),
                    }
                },
                Op::Payload => unsafe {
                    let tp = sp.sub(1);
                    if matches!(&*tp, Value::Variant(_, Some(_))) {
                        let Value::Variant(_, Some(p)) = tp.read() else { unreachable!() };
                        tp.write(Rc::try_unwrap(p).unwrap_or_else(|p| value::clone_fast(&*p)));
                    } else {
                        fail!("internal: payload of {}", &*tp);
                    }
                },
                // Hot builtins run inline; the rest go through `exec_other` -> `builtin`.
                Op::Builtin(Builtin::Len, _) => unsafe {
                    let tp = sp.sub(1);
                    let l = match &*tp {
                        Value::List(xs) => xs.len(),
                        Value::Map(m) => m.len(),
                        Value::Str(s) => s.chars().count(),
                        v => fail!("internal: len of {v}"),
                    };
                    value::drop_owned(tp);
                    tp.write(Value::Int(l as i64));
                },
                Op::Builtin(Builtin::Push, _) => {
                    alloc!(VALUE_BYTES);
                    unsafe {
                        sp = sp.sub(1);
                        let x = sp.read();
                        match &mut *sp.sub(1) {
                            Value::List(xs) => value::list_push(xs, x),
                            _ => {
                                drop(x);
                                fail_s!("internal: push on non-list");
                            }
                        }
                    }
                }
                Op::Builtin(Builtin::MapGet, _) => unsafe {
                    let mp = sp.sub(2);
                    let kp = sp.sub(1);
                    let r = match (&*mp, &*kp) {
                        (Value::Map(m), Value::Str(k)) => match m.get(k) {
                            Some(v) => Value::Variant(1, Some(Rc::new(value::clone_fast(v)))),
                            None => Value::Variant(0, None),
                        },
                        _ => fail_s!("internal: map_get"),
                    };
                    value::drop_owned(kp);
                    value::drop_owned(mp);
                    mp.write(r);
                    sp = kp;
                },
                Op::Builtin(Builtin::MapHas, _) => unsafe {
                    let mp = sp.sub(2);
                    let kp = sp.sub(1);
                    let r = match (&*mp, &*kp) {
                        (Value::Map(m), Value::Str(k)) => m.contains_key(k),
                        _ => fail_s!("internal: map_has"),
                    };
                    value::drop_owned(kp);
                    value::drop_owned(mp);
                    mp.write(Value::Bool(r));
                    sp = kp;
                },
                Op::Builtin(Builtin::MapSet, _) => unsafe {
                    let mp = sp.sub(3);
                    let kp = sp.sub(2);
                    let vp = sp.sub(1);
                    let bytes = match &*kp {
                        Value::Str(k) => map_entry_bytes(k),
                        _ => fail_s!("internal: map key"),
                    };
                    alloc!(bytes);
                    let v = vp.read();
                    let Value::Str(k) = kp.read() else { unreachable!() };
                    sp = kp;
                    match &mut *mp {
                        Value::Map(m) => {
                            value::rc_mut(m).insert(k, v);
                        }
                        _ => {
                            drop((k, v));
                            fail_s!("internal: map_set on non-map");
                        }
                    }
                },
                other => {
                    sync_sp!();
                    match self.exec_other(fid, other, stack, frames, &mut pc, &mut slice, alloc_metered) {
                        Ok(None) => reload_sp!(),
                        Ok(Some(step)) => {
                            *slice_io = slice;
                            return Ok(step);
                        }
                        Err(e) => {
                            *slice_io = slice;
                            return Err(e);
                        }
                    }
                }
            }
            if MODE == MODE_ONE {
                let code = if frames.len() > start_frames {
                    ZAL_EXIT_CALL
                } else if frames.len() < start_frames {
                    ZAL_EXIT_RET
                } else if pc != start_pc + 1 {
                    ZAL_JUMP
                } else {
                    native::ZAL_NEXT
                };
                save!();
                return Ok(Step::Op(code));
            }
        }
    }

    #[cfg_attr(feature = "profiling", inline(never))]
    fn add_awaiter(&mut self, child: u32, fid: u32) {
        let a = &mut self.fibers[child as usize].awaiters;
        if !a.contains(&fid) {
            a.push(fid);
        }
    }

    #[cfg_attr(feature = "profiling", inline(never))]
    fn builtin(&mut self, fid: u32, b: Builtin, argc: u16, stack: &mut Vec<Value>, metered: bool) -> Result<Option<BuiltinStep>, RunError> {
        macro_rules! fail {
            ($($t:tt)*) => { return Ok(Some(BuiltinStep::Fail(format!($($t)*)))) };
        }
        macro_rules! alloc {
            ($b:expr) => {{
                if metered && self.charge_alloc(fid, $b)? {
                    return Ok(Some(BuiltinStep::Stop));
                }
            }};
        }
        let n = stack.len();
        match b {
            Builtin::Len => {
                let v = stack.pop().unwrap();
                let l = match &v {
                    Value::List(xs) => xs.len(),
                    Value::Map(m) => m.len(),
                    Value::Str(s) => s.chars().count(),
                    _ => fail!("internal: len of {v}"),
                };
                stack.push(Value::Int(l as i64));
            }
            Builtin::Push => {
                alloc!(VALUE_BYTES);
                let x = stack.pop().unwrap();
                if let Some(Value::List(xs)) = stack.last_mut() {
                    crate::value::list_push(xs, x);
                } else {
                    fail!("internal: push on non-list");
                }
            }
            Builtin::Get => {
                let i = stack.pop().unwrap();
                let l = stack.pop().unwrap();
                let r = match (&l, &i) {
                    (Value::List(xs), Value::Int(i)) => usize::try_from(*i).ok().and_then(|i| xs.get(i)).cloned(),
                    _ => fail!("internal: get"),
                };
                stack.push(match r {
                    Some(v) => Value::Variant(1, Some(Rc::new(v))),
                    None => Value::Variant(0, None),
                });
            }
            Builtin::Set => {
                let x = stack.pop().unwrap();
                let i = stack.pop().unwrap();
                let Value::Int(i) = i else { fail!("internal: set index") };
                if let Some(Value::List(xs)) = stack.last_mut() {
                    let len = xs.len();
                    match usize::try_from(i).ok().filter(|i| *i < len) {
                        Some(i) => value::rc_mut(xs)[i] = x,
                        None => fail!("set: index {i} out of bounds (length {len})"),
                    }
                }
            }
            Builtin::Remove => {
                let i = stack.pop().unwrap();
                let Value::Int(i) = i else { fail!("internal: remove index") };
                if let Some(Value::List(xs)) = stack.last_mut() {
                    let len = xs.len();
                    match usize::try_from(i).ok().filter(|i| *i < len) {
                        Some(i) => {
                            value::rc_mut(xs).remove(i);
                        }
                        None => fail!("remove: index {i} out of bounds (length {len})"),
                    }
                }
            }
            Builtin::Range => {
                let Value::Int(k) = stack.pop().unwrap() else { fail!("internal: range") };
                if !self.alloc_allowed((k.max(0) as u64).saturating_mul(std::mem::size_of::<Value>() as u64).min(usize::MAX as u64) as usize) {
                    fail!("out of memory: range({k}) exceeds the run's memory limit");
                }
                alloc!((k.max(0) as u64).saturating_mul(VALUE_BYTES as u64).min(usize::MAX as u64) as usize);
                let Some(v) = value::int_range(k) else { fail!("out of memory: range({k})") };
                stack.push(Value::List(Rc::new(v)));
            }
            Builtin::MapNew => stack.push(Value::Map(Rc::new(value::ZMap::default()))),
            Builtin::MapWithCapacity => {
                let Value::Int(n) = stack.pop().unwrap() else { fail!("internal: map_with_capacity") };
                let n = n.clamp(0, 1 << 24) as usize;
                // Key, value and control byte per slot.
                if !self.alloc_allowed(n * (std::mem::size_of::<(Rc<str>, Value)>() + 1)) {
                    fail!("out of memory: map_with_capacity({n}) exceeds the run's memory limit");
                }
                alloc!(n * (std::mem::size_of::<(Rc<str>, Value)>() + 1));
                let m = value::ZMap::with_capacity_and_hasher(n, Default::default());
                stack.push(Value::Map(Rc::new(m)));
            }
            Builtin::MapGet => {
                let k = stack.pop().unwrap();
                let m = stack.pop().unwrap();
                let r = match (&m, &k) {
                    (Value::Map(m), Value::Str(k)) => m.get(k).cloned(),
                    _ => fail!("internal: map_get"),
                };
                stack.push(match r {
                    Some(v) => Value::Variant(1, Some(Rc::new(v))),
                    None => Value::Variant(0, None),
                });
            }
            Builtin::MapSet => {
                let v = stack.pop().unwrap();
                let Value::Str(k) = stack.pop().unwrap() else { fail!("internal: map key") };
                alloc!(map_entry_bytes(&k));
                if let Some(Value::Map(m)) = stack.last_mut() {
                    value::rc_mut(m).insert(k, v);
                }
            }
            Builtin::MapHas => {
                let k = stack.pop().unwrap();
                let m = stack.pop().unwrap();
                let r = match (&m, &k) {
                    (Value::Map(m), Value::Str(k)) => m.contains_key(k),
                    _ => fail!("internal: map_has"),
                };
                stack.push(Value::Bool(r));
            }
            Builtin::MapKeys => {
                let Value::Map(m) = stack.pop().unwrap() else { fail!("internal: map_keys") };
                alloc!(m.len().saturating_mul(VALUE_BYTES));
                let mut keys: Vec<Value> = m.keys().map(|k| Value::Str(k.clone())).collect();
                keys.sort_by(|a, b| match (a, b) {
                    (Value::Str(x), Value::Str(y)) => x.cmp(y),
                    _ => std::cmp::Ordering::Equal,
                });
                stack.push(Value::List(Rc::new(keys)));
            }
            Builtin::ToStr => {
                let v = stack.pop().unwrap();
                if self.alloc_ok.is_none() {
                    let s = match v {
                        Value::Int(n) => value::int_to_rc_str(n),
                        Value::Str(s) => s,
                        Value::Bool(b) => Rc::from(if b { "true" } else { "false" }),
                        other => Rc::from(other.to_string()),
                    };
                    alloc!(s.len());
                    stack.push(Value::Str(s));
                } else {
                    let Some(s) = self.render(&v) else { fail!("out of memory: str() result exceeds the run's memory limit or {RENDER_MAX_DEPTH} levels of nesting") };
                    // Rendered text is sized only after the fact; charged before it is kept.
                    alloc!(s.len());
                    stack.push(Value::Str(Rc::from(s)));
                }
            }
            Builtin::Print => {
                let v = stack.pop().unwrap();
                if self.echo_print || self.keep_output {
                    let Some(s) = self.render(&v) else { fail!("out of memory: print() text exceeds the run's memory limit or {RENDER_MAX_DEPTH} levels of nesting") };
                    if self.echo_print {
                        println!("{s}");
                    }
                    if self.keep_output {
                        self.output.push(s);
                    }
                }
                stack.push(Value::Unit);
            }
            Builtin::Join => {
                let Some(Value::List(hs)) = stack.last() else { fail!("internal: join") };
                let hs = hs.clone();
                for h in hs.iter() {
                    let c = self.task_of(h)?;
                    match self.fibers[c as usize].state {
                        State::Done => {}
                        State::Cancelled => fail!("joined a cancelled task"),
                        _ => {
                            self.add_awaiter(c, fid);
                            return Ok(Some(BuiltinStep::Block));
                        }
                    }
                }
                stack.pop();
                let vs = hs.iter().map(|h| self.fibers[self.task_of(h).unwrap() as usize].result.clone().unwrap_or(Value::Unit)).collect();
                stack.push(Value::List(Rc::new(vs)));
            }
            Builtin::AwaitAny => {
                let Some(Value::List(hs)) = stack.last() else { fail!("internal: await_any") };
                let hs = hs.clone();
                if hs.is_empty() {
                    fail!("await_any on an empty list");
                }
                let mut live = false;
                for (i, h) in hs.iter().enumerate() {
                    let c = self.task_of(h)?;
                    match self.fibers[c as usize].state {
                        State::Done => {
                            let v = self.fibers[c as usize].result.clone().unwrap_or(Value::Unit);
                            stack.pop();
                            stack.push(Value::Tuple(Rc::new([Value::Int(i as i64), v])));
                            return Ok(None);
                        }
                        State::Cancelled => {}
                        _ => live = true,
                    }
                }
                if !live {
                    fail!("await_any: every task in the list was cancelled");
                }
                for h in hs.iter() {
                    let c = self.task_of(h)?;
                    self.add_awaiter(c, fid);
                }
                return Ok(Some(BuiltinStep::Block));
            }
            Builtin::Cancel => {
                let h = stack.pop().unwrap();
                let c = self.task_of(&h)?;
                self.cancel_tree(c)?;
                stack.push(Value::Unit);
            }
            Builtin::JsonStr => {
                let Value::Str(x) = stack.pop().unwrap() else { fail!("internal: json_str") };
                // Worst case: every byte escaped as \uXXXX, plus the quotes.
                if !self.alloc_allowed(x.len().saturating_mul(6).saturating_add(2)) {
                    fail!("out of memory: json_str of {} bytes exceeds the run's memory limit", x.len());
                }
                alloc!(x.len().saturating_mul(6).saturating_add(2));
                stack.push(Value::Str(Rc::from(serde_json::to_string(&*x).unwrap_or_default())));
            }
            Builtin::JsonGetStr => {
                let Value::Str(field) = stack.pop().unwrap() else { fail!("internal: json_get_str") };
                let Value::Str(doc) = stack.pop().unwrap() else { fail!("internal: json_get_str") };
                let got = serde_json::from_str::<serde_json::Value>(&doc)
                    .ok()
                    .and_then(|j| j.get(&*field).and_then(|v| v.as_str()).map(|s| s.to_string()));
                if let Some(v) = &got {
                    alloc!(v.len());
                }
                stack.push(match got {
                    Some(v) => Value::Variant(1, Some(Rc::new(Value::Str(Rc::from(v))))),
                    None => Value::Variant(0, None),
                });
            }
            Builtin::NowMs => {
                let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
                stack.push(Value::Int(ms));
            }
            Builtin::Sleep => {
                let Some(Value::Dur(ms)) = stack.last() else { fail!("internal: sleep") };
                let ms = *ms;
                let now = Instant::now();
                let f = &mut self.fibers[fid as usize];
                match f.deadline {
                    Some(d) if now >= d => {
                        f.deadline = None;
                        f.gen += 1;
                        stack.pop();
                        stack.push(Value::Unit);
                    }
                    Some(_) => return Ok(Some(BuiltinStep::Block)),
                    None if ms <= 0 => {
                        stack.pop();
                        stack.push(Value::Unit);
                    }
                    None => {
                        if let Some(d) = now.checked_add(Duration::from_millis(ms as u64)) {
                            f.deadline = Some(d);
                            self.timers.push(Reverse((d, fid, f.gen)));
                        }
                        return Ok(Some(BuiltinStep::Block));
                    }
                }
            }
        }
        debug_assert!(stack.len() + argc as usize >= n);
        Ok(None)
    }
}

enum BuiltinStep {
    Block,
    /// The fiber's budget scope failed (memory limit): park it.
    Stop,
    Fail(String),
}
