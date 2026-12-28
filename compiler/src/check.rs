//! Type, effect and capability checking fused with bytecode emission.
//!
//! One pass per function: every expression is typed (with unification for
//! generic builtins and constructors) and lowered to stack bytecode at the same
//! time. Concurrent blocks (`parallel`, `race`, `timeout`, `retry`, `spawn`) are
//! lambda-lifted into their own functions that capture outer locals *by value*;
//! assigning to a captured variable is a compile error, so ZAL programs have no
//! shared mutable state between fibers by construction.

use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::Diag;
use zal_ir::{self as ir, Builtin, Const, FnKind, Op, Ty};

type CResult<T> = Result<T, Diag>;

struct FnSig {
    idx: u32,
    kind: FuncKind,
    params: Vec<Ty>,
    ret: Ty,
    effects: Vec<String>,
}

struct ExternSig {
    idx: u32,
    params: Vec<Ty>,
    ret: Ty,
    effect: String,
    readonly: bool,
}

/// A generic `fn`/`task`/`workflow` (ZAL 0.4): checked once with rigid
/// type parameters, then compiled once per instance (`map<Int, Str>`).
#[derive(Clone)]
struct GenericFn {
    decl: FuncDecl,
    file: String,
    /// Signature with `Ty::Param` for the type parameters.
    params: Vec<Ty>,
    ret: Ty,
    effects: Vec<String>,
}

/// A generic record or enum declaration; instances are created when the IR
/// is built (`Box<Int>` becomes the nominal record `Box<Int>`).
#[derive(Clone)]
struct GenericType {
    tparams: Vec<String>,
    fields: Vec<(String, Option<TypeExpr>)>,
    is_enum: bool,
}

/// A call of a generic function waiting for its type arguments to settle.
struct InstReq {
    name: String,
    targs: Vec<Ty>,
    file: String,
    line: u32,
    resolved: Option<u32>,
}

/// What a closure value dispatches to.
#[derive(Clone, Copy)]
enum Target {
    Fn(u32),
    Inst(usize),
}

/// One closure literal or function reference: a variant of the closure enum
/// of its function type, carrying the captured values as a tuple.
struct LambdaInfo {
    ty: Ty,
    target: Target,
    ncaps: u16,
}

/// Ops patched once the whole program is checked.
#[derive(Clone)]
enum Fix {
    /// `MakeVariant`: tag of the closure in its type's enum.
    Lambda(usize),
    /// `Call`: dispatch function of the function type.
    Apply(Ty),
    /// `Call`: instance of a generic function.
    Inst(usize),
}

struct Local {
    name: String,
    slot: u16,
    ty: Ty,
    mutable: bool,
}

struct Loop {
    breaks: Vec<usize>,
    continues: Vec<usize>,
}

struct FnCtx {
    name: String,
    kind: FnKind,
    scopes: Vec<Vec<Local>>,
    next: u16,
    max: u16,
    code: Vec<Op>,
    lines: Vec<u32>,
    effects: Vec<String>,
    ret: Ty,
    loops: Vec<Loop>,
    lifted: u32,
    params: Vec<(String, Ty)>,
    /// Every slot declaration: (slot, type, hidden temp without a real type).
    decls: Vec<(u16, Ty, bool)>,
    /// Facts for the replay-safety analysis (see `replay_check`).
    replay: Replay,
    /// Ops to patch after checking: (pc, fix).
    fixups: Vec<(usize, Fix)>,
    /// Compiling a closure body.
    closure: bool,
}

/// Per function, for the replay-safety analysis: what its *replayed* code
/// does, i.e. everything outside `checkpoint` bodies (each body is its own
/// lifted function and is analysed on its own).
#[derive(Default)]
struct Replay {
    has_ckpt: bool,
    /// (line, construct, why it breaks replay).
    hazards: Vec<(u32, String, &'static str)>,
    /// Functions called or spawned from replayed code: (callee, line).
    edges: Vec<(u32, u32)>,
    /// Calls of generic instances (request id, line), resolved after checking.
    inst_edges: Vec<(usize, u32)>,
    /// Calls of function values (function type, line), resolved after checking.
    fn_edges: Vec<(Ty, u32)>,
    file: String,
    name: String,
}

const RECOGNIZED_EFFECT_KINDS: &[&str] = &["tool", "net", "file", "secret", "worker", "deploy"];

pub struct Compiler {
    file: String,
    records: HashMap<String, Vec<(String, Ty)>>,
    record_order: Vec<String>,
    enums: HashMap<String, Vec<(String, Option<Ty>)>>,
    enum_order: Vec<String>,
    externs: HashMap<String, ExternSig>,
    extern_out: Vec<ir::Extern>,
    funcs: HashMap<String, FnSig>,
    out: Vec<Option<ir::Function>>,
    consts: Vec<Const>,
    const_ix: HashMap<String, u32>,
    subst: Vec<Option<Ty>>,
    ctx: Vec<FnCtx>,
    pending_take: Option<u16>,
    /// Type of every source expression (by address), for the native backend.
    pub types: HashMap<usize, Ty>,
    /// Replay facts per function index.
    replay: HashMap<u32, Replay>,
    /// Every checkpoint: (body function, file, line, step name).
    ckpts: Vec<(u32, String, u32, String)>,
    /// Host-visible name of each (mangled) extern; see `modules`.
    host_names: HashMap<String, String>,
    /// Every named local with its inferred type (for editor hover).
    locals: Vec<LocalType>,
    /// ZAL 0.4 generics.
    gfuncs: HashMap<String, GenericFn>,
    gtypes: HashMap<String, GenericType>,
    /// Type parameter bindings of the declaration being checked.
    tenv: HashMap<String, Ty>,
    /// Bounds of the rigid type parameters in the generic body being checked
    /// (ZAL 0.5: `Eq`, `Ord`, `Show`).
    pbounds: HashMap<String, Vec<String>>,
    /// Instances: name (`map<Int, Str>`) -> function index.
    /// By name and type arguments, not by their text.
    instances: HashMap<(String, Vec<Ty>), u32>,
    inst_reqs: Vec<InstReq>,
    inst_queue: Vec<(String, String, Vec<Ty>, u32, String, u32)>,
    /// Instance compilation: keep editor hover to the generic body.
    quiet: bool,
    /// ZAL 0.4 closures.
    lambdas: Vec<LambdaInfo>,
    fixups: Vec<(u32, usize, Fix)>,
    /// Budgets of the enclosing workflow and budget scopes (lexical), for the
    /// static narrowing check.
    budget_stack: Vec<(ir::Budget, u32)>,
    /// Some budget limits retries: `retry` loops count their attempts.
    meter_retries: bool,
    /// A `retry` was compiled without that counter.
    uncounted_retries: bool,
}

const BUDGET_KEYS: &str = "timeout, max_tool_calls, max_steps, max_retries, max_tokens, max_cost_micros, max_alloc_bytes";

/// A parameter, `let` or `for` binding and its type, as the checker inferred it.
#[derive(Clone, Debug)]
pub struct LocalType {
    pub file: String,
    pub line: u32,
    pub name: String,
    pub ty: Ty,
}

/// Result of `analyze`: the compiled program or the diagnostics, plus the
/// local types seen up to the first error of each function.
pub struct Analysis {
    pub result: Result<(ir::Program, HashMap<usize, Ty>), Vec<Diag>>,
    pub locals: Vec<LocalType>,
}

/// Builtins that turn their argument into text a log, trace or tool could see.
/// Bounds a type parameter can carry (ZAL 0.5).
const BOUNDS: &[&str] = &["Eq", "Ord", "Show"];

const TEXT_SINKS: &[&str] = &["str", "print", "json_str", "json_get_str"];

fn effect_allowed(declared: &[String], eff: &str) -> bool {
    declared.iter().any(|d| {
        d == eff || (d.ends_with(".*") && eff.starts_with(&d[..d.len() - 1]))
    })
}

pub fn compile(modules: &[Module]) -> Result<ir::Program, Vec<Diag>> {
    compile_opts(modules, std::env::var("ZAL_NO_FUSE").is_err())
}

/// `fuse = false` keeps the raw bytecode; used by differential tests.
pub fn compile_opts(modules: &[Module], fuse_ops: bool) -> Result<ir::Program, Vec<Diag>> {
    compile_typed(modules, fuse_ops).map(|(p, _)| p)
}

/// Compile and also return the resolved type of every expression (by address
/// into `modules`), which the native backend needs.
pub fn compile_typed(modules: &[Module], fuse_ops: bool) -> Result<(ir::Program, HashMap<usize, Ty>), Vec<Diag>> {
    analyze(modules, fuse_ops, &HashMap::new()).result
}

/// Check and compile; `host_names` maps mangled extern names to the names the
/// host knows them by (several modules may declare the same host extern).
pub fn analyze(modules: &[Module], fuse_ops: bool, host_names: &HashMap<String, String>) -> Analysis {
    let mut c = Compiler {
        file: String::new(),
        records: HashMap::new(),
        record_order: vec![],
        enums: HashMap::new(),
        enum_order: vec![],
        externs: HashMap::new(),
        extern_out: vec![],
        funcs: HashMap::new(),
        out: vec![],
        consts: vec![],
        const_ix: HashMap::new(),
        subst: vec![],
        ctx: vec![],
        pending_take: None,
        types: HashMap::new(),
        replay: HashMap::new(),
        ckpts: vec![],
        host_names: host_names.clone(),
        locals: vec![],
        gfuncs: HashMap::new(),
        gtypes: HashMap::new(),
        tenv: HashMap::new(),
        pbounds: HashMap::new(),
        instances: HashMap::new(),
        inst_reqs: vec![],
        inst_queue: vec![],
        quiet: false,
        lambdas: vec![],
        fixups: vec![],
        budget_stack: vec![],
        meter_retries: false,
        uncounted_retries: false,
    };
    let result = c.run(modules, fuse_ops);
    let locals = c.locals.iter().map(|l| LocalType { ty: close(&c.subst, &l.ty), ..l.clone() }).collect();
    Analysis { result, locals }
}

impl Compiler {
    fn run(&mut self, modules: &[Module], fuse_ops: bool) -> Result<(ir::Program, HashMap<usize, Ty>), Vec<Diag>> {
    let c = self;
    let mut errors = Vec::new();
    for m in modules {
        c.file = m.file.clone();
        for item in &m.items {
            let n = match item {
                Item::Record { fields, .. } => fields.len(),
                Item::Enum { variants, .. } => variants.len(),
                Item::Extern { params, .. } => params.len(),
                Item::Func(f) => f.params.len(),
            };
            if let Err(e) = c.n16(n, item.line()) {
                errors.push(e);
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    if let Err(e) = c.declare(modules) {
        return Err(vec![e]);
    }
    for m in modules {
        c.file = m.file.clone();
        for item in &m.items {
            if let Item::Func(f) = item {
                if let Err(e) = c.function(f) {
                    c.ctx.clear();
                    errors.push(e);
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    errors.extend(c.instantiate_all());
    if !errors.is_empty() {
        return Err(errors);
    }
    if let Err(e) = c.closures_finalize() {
        return Err(vec![e]);
    }
    errors.extend(c.replay_check());
    errors.extend(c.ckpt_types_check());
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut functions: Vec<ir::Function> = std::mem::take(&mut c.out).into_iter().map(|f| f.expect("all declared functions compiled")).collect();
    // Generic instances and function types become nominal IR types.
    for f in &mut functions {
        f.ret = c.lower_ty(&f.ret);
        for p in &mut f.params {
            p.1 = c.lower_ty(&p.1);
        }
    }
    let mut externs = std::mem::take(&mut c.extern_out);
    for x in &mut externs {
        x.ret = c.lower_ty(&x.ret);
        for p in &mut x.params {
            p.1 = c.lower_ty(&p.1);
        }
    }
    for n in c.record_order.clone() {
        let fs: Vec<(String, Ty)> = c.records[&n].iter().map(|(f, t)| (f.clone(), t.clone())).collect();
        let fs = fs.into_iter().map(|(f, t)| (f, c.lower_ty(&t))).collect();
        c.records.insert(n, fs);
    }
    for n in c.enum_order.clone() {
        let vs: Vec<(String, Option<Ty>)> = c.enums[&n].clone();
        let vs = vs.into_iter().map(|(v, t)| (v, t.map(|t| c.lower_ty(&t)))).collect();
        c.enums.insert(n, vs);
    }
    if fuse_ops {
        for f in &mut functions {
            let (code, lines) = fuse(&f.code, &f.lines, &c.consts, &f.slot_tags);
            f.code = move_last_reads(&code, &f.slot_tags);
            f.lines = lines;
        }
    }
    // Types left open by inference only matter for display; close them as Unit.
    let subst = &c.subst;
    for f in &mut functions {
        f.ret = close(subst, &f.ret);
        for p in &mut f.params {
            p.1 = close(subst, &p.1);
        }
    }
    let types: HashMap<usize, Ty> = c.types.iter().map(|(k, t)| (*k, close(subst, t))).collect();
    let mut prog = ir::Program {
            ir_version: ir::IR_VERSION,
            module: modules.first().map(|m| m.name.clone()).unwrap_or_default(),
            consts: std::mem::take(&mut c.consts),
            functions,
            externs,
            records: c.record_order.iter().map(|n| ir::Record { name: n.clone(), fields: c.records[n].clone() }).collect(),
            enums: c.enum_order.iter().map(|n| ir::Enum { name: n.clone(), variants: c.enums[n].clone() }).collect(),
            uncounted_retries: c.uncounted_retries,
    };
    // v1 for every program without IR v2 features (0.1 IR stays v1).
    prog.ir_version = prog.required_version();
    let seal = ir::tag_seal(&prog);
    for f in &mut prog.functions {
        f.slot_seal = seal;
    }
    Ok((prog, types))
    }
}

fn close(subst: &[Option<Ty>], t: &Ty) -> Ty {
    match t {
        Ty::Var(v) => match &subst[*v as usize] {
            Some(t) => close(subst, t),
            None => Ty::Unit,
        },
        Ty::List(a) => Ty::List(Box::new(close(subst, a))),
        Ty::Map(a) => Ty::Map(Box::new(close(subst, a))),
        Ty::Option(a) => Ty::Option(Box::new(close(subst, a))),
        Ty::Task(a) => Ty::Task(Box::new(close(subst, a))),
        Ty::Secret(a) => Ty::Secret(Box::new(close(subst, a))),
        Ty::Result(a, b) => Ty::Result(Box::new(close(subst, a)), Box::new(close(subst, b))),
        Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(|t| close(subst, t)).collect()),
        Ty::App(n, ts) => Ty::App(n.clone(), ts.iter().map(|t| close(subst, t)).collect()),
        Ty::Fn(ps, r, e) => Ty::Fn(ps.iter().map(|t| close(subst, t)).collect(), Box::new(close(subst, r)), e.clone()),
        t => t.clone(),
    }
}

/// Replace the type parameters in `t` by their bindings.
fn subst_params(t: &Ty, env: &HashMap<String, Ty>) -> Ty {
    match t {
        Ty::Param(n) => env.get(n).cloned().unwrap_or_else(|| t.clone()),
        Ty::List(a) => Ty::List(Box::new(subst_params(a, env))),
        Ty::Map(a) => Ty::Map(Box::new(subst_params(a, env))),
        Ty::Option(a) => Ty::Option(Box::new(subst_params(a, env))),
        Ty::Task(a) => Ty::Task(Box::new(subst_params(a, env))),
        Ty::Secret(a) => Ty::Secret(Box::new(subst_params(a, env))),
        Ty::Result(a, b) => Ty::Result(Box::new(subst_params(a, env)), Box::new(subst_params(b, env))),
        Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(|t| subst_params(t, env)).collect()),
        Ty::App(n, ts) => Ty::App(n.clone(), ts.iter().map(|t| subst_params(t, env)).collect()),
        Ty::Fn(ps, r, e) => Ty::Fn(ps.iter().map(|t| subst_params(t, env)).collect(), Box::new(subst_params(r, env)), e.clone()),
        t => t.clone(),
    }
}

/// Nesting depth of a type (bounds generic instantiation).
fn ty_depth(t: &Ty) -> usize {
    1 + match t {
        Ty::List(a) | Ty::Map(a) | Ty::Option(a) | Ty::Task(a) | Ty::Secret(a) => ty_depth(a),
        Ty::Result(a, b) => ty_depth(a).max(ty_depth(b)),
        Ty::Tuple(ts) | Ty::App(_, ts) => ts.iter().map(ty_depth).max().unwrap_or(0),
        Ty::Fn(ps, r, _) => ps.iter().map(ty_depth).max().unwrap_or(0).max(ty_depth(r)),
        _ => 0,
    }
}

/// Every expression of a block, depth first (pre-scans before checking).
fn scan_block(b: &Block, f: &mut dyn FnMut(&Expr)) {
    for s in &b.stmts {
        match s {
            Stmt::Let { value: e, .. } | Stmt::Assign { value: e, .. } | Stmt::Expr(e) | Stmt::Return(Some(e), _) => scan_expr(e, f),
            Stmt::While { cond, body, .. } => {
                scan_expr(cond, f);
                scan_block(body, f);
            }
            Stmt::For { iter, body, .. } => {
                scan_expr(iter, f);
                scan_block(body, f);
            }
            Stmt::Ensure { cond, err, .. } | Stmt::Assert { cond, msg: err, .. } => {
                scan_expr(cond, f);
                scan_expr(err, f);
            }
            _ => {}
        }
    }
    if let Some(t) = &b.tail {
        scan_expr(t, f);
    }
}

fn scan_expr(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    match &e.kind {
        ExprKind::Call { args, .. } | ExprKind::List(args) | ExprKind::Tuple(args) | ExprKind::Parallel(args) | ExprKind::Race(args) => args.iter().for_each(|a| scan_expr(a, f)),
        ExprKind::Field(a, _) | ExprKind::TupleIdx(a, _) | ExprKind::Neg(a) | ExprKind::Not(a) | ExprKind::Try(a) | ExprKind::Spawn(a) | ExprKind::Await(a) => scan_expr(a, f),
        ExprKind::Index(a, b) | ExprKind::Binary(_, a, b) => {
            scan_expr(a, f);
            scan_expr(b, f);
        }
        ExprKind::If { cond, then, els } => {
            scan_expr(cond, f);
            scan_block(then, f);
            if let Some(e) = els {
                scan_expr(e, f);
            }
        }
        ExprKind::Match { scrut, arms } => {
            scan_expr(scrut, f);
            arms.iter().for_each(|(_, a)| scan_expr(a, f));
        }
        ExprKind::Block(b) | ExprKind::Checkpoint { body: b, .. } => scan_block(b, f),
        ExprKind::Record { fields, .. } => fields.iter().for_each(|(_, a)| scan_expr(a, f)),
        ExprKind::Timeout { dur, body } => {
            scan_expr(dur, f);
            scan_block(body, f);
        }
        ExprKind::Retry { attempts, backoff, body } => {
            scan_expr(attempts, f);
            if let Some(b) = backoff {
                scan_expr(b, f);
            }
            scan_block(body, f);
        }
        ExprKind::Lambda { body, .. } => scan_expr(body, f),
        ExprKind::Apply { callee, args } => {
            scan_expr(callee, f);
            args.iter().for_each(|a| scan_expr(a, f));
        }
        ExprKind::Budget { limits, body } => {
            limits.iter().for_each(|(_, a)| scan_expr(a, f));
            scan_block(body, f);
        }
        _ => {}
    }
}

/// Names referenced in an expression tree (over-approximation of free variables).
pub(crate) fn names_in_expr(e: &Expr, out: &mut HashSet<String>) {
    match &e.kind {
        ExprKind::Var(n) => {
            out.insert(n.clone());
        }
        ExprKind::Call { path, args, .. } => {
            // `f(x)` may call a local function value.
            if path.len() == 1 {
                out.insert(path[0].clone());
            }
            args.iter().for_each(|a| names_in_expr(a, out))
        }
        ExprKind::Lambda { body, .. } => names_in_expr(body, out),
        ExprKind::Apply { callee, args } => {
            names_in_expr(callee, out);
            args.iter().for_each(|a| names_in_expr(a, out));
        }
        ExprKind::Budget { limits, body } => {
            limits.iter().for_each(|(_, a)| names_in_expr(a, out));
            names_in_block(body, out);
        }
        ExprKind::Field(a, _) | ExprKind::TupleIdx(a, _) | ExprKind::Neg(a) | ExprKind::Not(a) => names_in_expr(a, out),
        ExprKind::Try(a) | ExprKind::Spawn(a) | ExprKind::Await(a) => names_in_expr(a, out),
        ExprKind::Index(a, b) | ExprKind::Binary(_, a, b) => {
            names_in_expr(a, out);
            names_in_expr(b, out);
        }
        ExprKind::If { cond, then, els } => {
            names_in_expr(cond, out);
            names_in_block(then, out);
            if let Some(e) = els {
                names_in_expr(e, out);
            }
        }
        ExprKind::Match { scrut, arms } => {
            names_in_expr(scrut, out);
            arms.iter().for_each(|(_, a)| names_in_expr(a, out));
        }
        ExprKind::Block(b) => names_in_block(b, out),
        ExprKind::List(es) | ExprKind::Tuple(es) | ExprKind::Parallel(es) | ExprKind::Race(es) => {
            es.iter().for_each(|a| names_in_expr(a, out))
        }
        ExprKind::Record { fields, .. } => fields.iter().for_each(|(_, a)| names_in_expr(a, out)),
        ExprKind::Timeout { dur, body } => {
            names_in_expr(dur, out);
            names_in_block(body, out);
        }
        ExprKind::Retry { attempts, backoff, body } => {
            names_in_expr(attempts, out);
            if let Some(b) = backoff {
                names_in_expr(b, out);
            }
            names_in_block(body, out);
        }
        ExprKind::Checkpoint { body, .. } => names_in_block(body, out),
        _ => {}
    }
}

pub(crate) fn names_in_block(b: &Block, out: &mut HashSet<String>) {
    for s in &b.stmts {
        match s {
            Stmt::Let { value, .. } => names_in_expr(value, out),
            Stmt::Assign { name, value, .. } => {
                out.insert(name.clone());
                names_in_expr(value, out);
            }
            Stmt::Expr(e) => names_in_expr(e, out),
            Stmt::Return(Some(e), _) => names_in_expr(e, out),
            Stmt::While { cond, body, .. } => {
                names_in_expr(cond, out);
                names_in_block(body, out);
            }
            Stmt::For { iter, body, .. } => {
                names_in_expr(iter, out);
                names_in_block(body, out);
            }
            Stmt::Ensure { cond, err, .. } | Stmt::Assert { cond, msg: err, .. } => {
                names_in_expr(cond, out);
                names_in_expr(err, out);
            }
            _ => {}
        }
    }
    if let Some(t) = &b.tail {
        names_in_expr(t, out);
    }
}

enum LiftBody<'a> {
    Expr(&'a Expr),
    Block(&'a Block),
}

impl Compiler {
    fn err<T>(&self, line: u32, msg: impl Into<String>) -> CResult<T> {
        Err(Diag { file: self.file.clone(), line, col: 0, msg: msg.into() })
    }

    /// Counts and indices in the IR have 16 bits. Every narrowing goes through
    /// here: a silently cut number would make the static types wrong.
    fn n16(&self, n: usize, line: u32) -> CResult<u16> {
        match u16::try_from(n) {
            Ok(n) => Ok(n),
            Err(_) => self.err(line, format!("too many parts: {n} elements, fields, variants or arguments; the limit is {}", u16::MAX)),
        }
    }

    fn local_count(&self, max: u16, line: u32) -> CResult<u16> {
        if max == u16::MAX {
            return self.err(line, format!("function too large: more than {} local variables", u16::MAX - 1));
        }
        Ok(max)
    }

    // ---------- declarations ----------

    fn declare(&mut self, modules: &[Module]) -> CResult<()> {
        let mut seen: HashSet<String> = HashSet::new();
        // Pass 1: nominal type names, so fields may reference later types.
        for m in modules {
            self.file = m.file.clone();
            for item in &m.items {
                let (name, line) = match item {
                    Item::Record { name, line, .. } | Item::Enum { name, line, .. } => (name, *line),
                    Item::Extern { name, line, .. } => (name, *line),
                    Item::Func(f) if f.kind != FuncKind::Test => (&f.name, f.line),
                    Item::Func(_) => continue,
                };
                if !seen.insert(name.clone()) {
                    return self.err(line, format!("`{name}` is declared twice"));
                }
                if matches!(item, Item::Record { .. } | Item::Enum { .. }) && (crate::hints::BUILTIN_TYPES.contains(&name.as_str()) || name == "Never") {
                    return self.err(line, format!("`{name}` is a built-in type; choose another name"));
                }
                match item {
                    Item::Record { name, tparams, fields, .. } if !tparams.is_empty() => {
                        let fields = fields.iter().map(|(f, t)| (f.clone(), Some(t.clone()))).collect();
                        self.gtypes.insert(name.clone(), GenericType { tparams: tparams.clone(), fields, is_enum: false });
                    }
                    Item::Enum { name, tparams, variants, .. } if !tparams.is_empty() => {
                        self.gtypes.insert(name.clone(), GenericType { tparams: tparams.clone(), fields: variants.clone(), is_enum: true });
                    }
                    Item::Record { name, .. } => {
                        self.records.insert(name.clone(), vec![]);
                        self.record_order.push(name.clone());
                    }
                    Item::Enum { name, .. } => {
                        self.enums.insert(name.clone(), vec![]);
                        self.enum_order.push(name.clone());
                    }
                    _ => {}
                }
            }
        }
        // Nested budget scopes yield `Result<T, BudgetError>`; the enum is
        // only part of programs that use them (0.3 IR stays unchanged).
        let mut scopes = false;
        for m in modules {
            for item in &m.items {
                if let Item::Func(f) = item {
                    let mut look = |e: &Expr| {
                        if let ExprKind::Budget { limits, .. } = &e.kind {
                            scopes = true;
                            if limits.iter().any(|(k, _)| k == "max_retries") {
                                self.meter_retries = true;
                            }
                        }
                    };
                    scan_block(&f.body, &mut look);
                    if f.budget.iter().any(|(k, _)| k == "max_retries") {
                        self.meter_retries = true;
                    }
                }
            }
        }
        if scopes {
            if seen.contains("BudgetError") {
                return self.err(1, "`BudgetError` is the built-in result of `budget(..) { }` scopes; rename your own type");
            }
            self.enums.insert("BudgetError".into(), ir::BUDGET_ERRORS.iter().map(|v| (v.to_string(), None)).collect());
            self.enum_order.push("BudgetError".into());
        }
        // Pass 2: bodies of types and signatures.
        for m in modules {
            self.file = m.file.clone();
            for item in &m.items {
                match item {
                    Item::Record { name, tparams, fields, line, .. } => {
                        self.bind_tparams(tparams, *line)?;
                        let mut fs: Vec<(String, Ty)> = Vec::new();
                        for (f, te) in fields {
                            if fs.iter().any(|(n, _)| n == f) {
                                return self.err(*line, format!("field `{f}` repeated in `{name}`"));
                            }
                            let t = self.texpr(te)?;
                            if t.contains_secret() {
                                return self.err(*line, format!("field `{f}` of `{name}` cannot hold a secret: records can be printed and journaled; pass the `{t}` as its own parameter"));
                            }
                            if t.contains_fn() {
                                return self.err(*line, format!("field `{f}` of `{name}` cannot hold a function value (`{t}`): records can be printed and journaled, and a closure may capture a secret; pass the function as its own parameter"));
                            }
                            fs.push((f.clone(), t));
                        }
                        self.tenv.clear();
                        if tparams.is_empty() {
                            self.records.insert(name.clone(), fs);
                        }
                    }
                    Item::Enum { name, tparams, variants, line, .. } => {
                        self.bind_tparams(tparams, *line)?;
                        let mut vs = Vec::new();
                        for (v, te) in variants {
                            if vs.iter().any(|(n, _): &(String, Option<Ty>)| n == v) {
                                return self.err(*line, format!("variant `{v}` repeated in `{name}`"));
                            }
                            let t = te.as_ref().map(|t| self.texpr(t)).transpose()?;
                            if t.as_ref().is_some_and(Ty::contains_secret) {
                                return self.err(*line, format!("variant `{name}.{v}` cannot carry a secret: enum values can be printed and journaled"));
                            }
                            if let Some(t) = t.as_ref().filter(|t| t.contains_fn()) {
                                return self.err(*line, format!("variant `{name}.{v}` cannot carry a function value (`{t}`): enum values can be printed and journaled, and a closure may capture a secret"));
                            }
                            vs.push((v.clone(), t));
                        }
                        self.tenv.clear();
                        if tparams.is_empty() {
                            self.enums.insert(name.clone(), vs);
                        }
                    }
                    Item::Extern { kind, name, params, ret, readonly, line, .. } => {
                        if !RECOGNIZED_EFFECT_KINDS.contains(&kind.as_str()) {
                            return self.err(*line, format!("unknown extern kind `{kind}` (use one of {})", RECOGNIZED_EFFECT_KINDS.join(", ")));
                        }
                        let ps: Vec<(String, Ty)> = params.iter().map(|(n, t)| Ok((n.clone(), self.texpr(t)?))).collect::<CResult<_>>()?;
                        let ret = self.texpr(ret)?;
                        if let Some(t) = ps.iter().map(|p| &p.1).chain(std::iter::once(&ret)).find(|t| t.contains_fn()) {
                            return self.err(*line, format!("extern `{name}` cannot take or return a function value (`{t}`): values cross the host boundary as JSON; call the extern inside a closure instead"));
                        }
                        if kind == "secret" && !ret.contains_secret() {
                            return self.err(*line, format!("`extern secret {name}` must return `Secret<T>` (or an Option/Result of it), not `{ret}`, so the value stays opaque"));
                        }
                        // Modules declare host externs under their own (mangled)
                        // names; the host sees one extern per host name.
                        let host = self.host_names.get(name).cloned().unwrap_or_else(|| name.clone());
                        let effect = format!("{kind}.{host}");
                        let idx = match self.extern_out.iter().position(|x| x.name == host) {
                            Some(i) => {
                                let x = &self.extern_out[i];
                                let same = x.effect == effect && x.ret == ret && x.readonly == *readonly && x.params.len() == ps.len() && x.params.iter().zip(&ps).all(|(a, b)| a.1 == b.1);
                                if !same {
                                    return self.err(*line, format!("extern `{host}` is declared with a different signature in another module; declare it once in a shared module and import it"));
                                }
                                i as u32
                            }
                            None => {
                                self.extern_out.push(ir::Extern { name: host, effect: effect.clone(), params: ps.clone(), ret: ret.clone(), readonly: *readonly });
                                self.extern_out.len() as u32 - 1
                            }
                        };
                        self.externs.insert(name.clone(), ExternSig { idx, params: ps.iter().map(|p| p.1.clone()).collect(), ret: ret.clone(), effect: effect.clone(), readonly: *readonly });
                    }
                    Item::Func(f) => {
                        if f.kind == FuncKind::Test && !f.tparams.is_empty() {
                            return self.err(f.line, "a `test` cannot have type parameters");
                        }
                        self.bind_tparams(&f.tparams, f.line)?;
                        for (t, bs) in f.tparams.iter().zip(&f.bounds) {
                            if let Some(b) = bs.iter().find(|b| !BOUNDS.contains(&b.as_str())) {
                                return self.err(f.line, format!("unknown bound `{b}` on type parameter `{t}`; the bounds are {}", BOUNDS.join(", ")));
                            }
                        }
                        let params: Vec<Ty> = f.params.iter().map(|(_, t)| self.texpr(t)).collect::<CResult<_>>()?;
                        let ret = match &f.ret {
                            Some(t) => self.texpr(t)?,
                            None => Ty::Unit,
                        };
                        self.tenv.clear();
                        if f.kind == FuncKind::Fn && !f.requires.is_empty() {
                            return self.err(f.line, format!("`fn {}` is pure and cannot declare `requires`; make it a `task`", f.name));
                        }
                        if f.kind != FuncKind::Workflow && !f.budget.is_empty() {
                            return self.err(f.line, "only a `workflow` can declare a budget");
                        }
                        self.check_sig(f, &f.name, &params, &ret)?;
                        for r in &f.requires {
                            let kind = r.split('.').next().unwrap_or("");
                            if !RECOGNIZED_EFFECT_KINDS.contains(&kind) {
                                return self.err(f.line, format!("unknown effect kind in `requires {r}`"));
                            }
                        }
                        if !f.tparams.is_empty() {
                            self.gfuncs.insert(f.name.clone(), GenericFn { decl: f.clone(), file: self.file.clone(), params, ret, effects: f.requires.clone() });
                            continue;
                        }
                        let idx = self.out.len() as u32;
                        self.out.push(None);
                        if f.kind != FuncKind::Test {
                            self.funcs.insert(f.name.clone(), FnSig { idx, kind: f.kind, params, ret, effects: f.requires.clone() });
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Bind the type parameters of a declaration rigidly (`Ty::Param`).
    fn bind_tparams(&mut self, tparams: &[String], line: u32) -> CResult<()> {
        self.tenv.clear();
        for t in tparams {
            let builtin = ["Int", "Bool", "Str", "Dur", "Unit", "List", "Map", "Option", "Result", "Task", "Secret"].contains(&t.as_str());
            if builtin || self.records.contains_key(t) || self.enums.contains_key(t) || self.gtypes.contains_key(t) {
                return self.err(line, format!("type parameter `{t}` shadows the type `{t}`; rename the type parameter (e.g. `T`)"));
            }
            self.tenv.insert(t.clone(), Ty::Param(t.clone()));
        }
        Ok(())
    }

    /// Signature rules that need concrete types (re-checked per instance).
    fn check_sig(&self, f: &FuncDecl, name: &str, params: &[Ty], ret: &Ty) -> CResult<()> {
        if f.kind == FuncKind::Workflow {
            if let Some((p, t)) = f.params.iter().zip(params).find(|(_, t)| t.contains_secret()).map(|((n, _), t)| (n, t)) {
                return self.err(f.line, format!("workflow `{name}` cannot take a secret (`{p}: {t}`): secrets enter a run only through `extern secret` and the broker"));
            }
            if ret.contains_secret() {
                return self.err(f.line, format!("workflow `{name}` cannot return a secret (`{ret}`): a workflow's result leaves the run in clear"));
            }
            if let Some(t) = params.iter().chain(std::iter::once(ret)).find(|t| t.contains_fn()) {
                return self.err(f.line, format!("workflow `{name}` cannot take or return a function value (`{t}`): its arguments and result cross the run boundary as data; pass the data and build the closure inside"));
            }
        }
        Ok(())
    }

    fn texpr(&self, te: &TypeExpr) -> CResult<Ty> {
        self.texpr_in(te, &self.tenv)
    }

    /// Resolve a type expression with `env` binding type parameters.
    fn texpr_in(&self, te: &TypeExpr, env: &HashMap<String, Ty>) -> CResult<Ty> {
        match te {
            TypeExpr::Tuple(ts, _) => Ok(Ty::Tuple(ts.iter().map(|t| self.texpr_in(t, env)).collect::<CResult<_>>()?)),
            TypeExpr::Fn { params, ret, effects, line } => {
                let ps = params.iter().map(|t| self.texpr_in(t, env)).collect::<CResult<_>>()?;
                let r = match ret {
                    Some(r) => self.texpr_in(r, env)?,
                    None => Ty::Unit,
                };
                let mut effs = effects.clone();
                for e in &effs {
                    let kind = e.split('.').next().unwrap_or("");
                    if !RECOGNIZED_EFFECT_KINDS.contains(&kind) {
                        return self.err(*line, format!("unknown effect kind in function type `requires({e})`"));
                    }
                }
                effs.sort();
                effs.dedup();
                Ok(Ty::Fn(ps, Box::new(r), effs))
            }
            TypeExpr::Name(n, args, line) if args.is_empty() && env.contains_key(n) => {
                let _ = line;
                Ok(env[n].clone())
            }
            TypeExpr::Name(n, args, line) if self.gtypes.contains_key(n) => {
                let g = &self.gtypes[n];
                if args.len() != g.tparams.len() {
                    let what = if g.is_enum { "enum" } else { "record" };
                    return self.err(*line, format!("generic {what} `{n}` takes {} type argument(s), got {}; write `{n}<{}>`", g.tparams.len(), args.len(), g.tparams.join(", ")));
                }
                let ts: Vec<Ty> = args.iter().map(|t| self.texpr_in(t, env)).collect::<CResult<_>>()?;
                let app = Ty::App(n.clone(), ts);
                self.check_app(&app, *line)?;
                Ok(app)
            }
            TypeExpr::Name(n, args, line) => {
                let arity = |k: usize| -> CResult<()> {
                    if args.len() != k {
                        self.err(*line, format!("`{n}` takes {k} type argument(s), got {}", args.len()))
                    } else {
                        Ok(())
                    }
                };
                let a = |i: usize| self.texpr_in(&args[i], env).map(Box::new);
                Ok(match n.as_str() {
                    "Int" => { arity(0)?; Ty::Int }
                    "Bool" => { arity(0)?; Ty::Bool }
                    "Str" => { arity(0)?; Ty::Str }
                    "Dur" => { arity(0)?; Ty::Dur }
                    "Unit" => { arity(0)?; Ty::Unit }
                    "List" => { arity(1)?; Ty::List(a(0)?) }
                    "Map" => { arity(1)?; Ty::Map(a(0)?) }
                    "Option" => { arity(1)?; Ty::Option(a(0)?) }
                    "Task" => { arity(1)?; Ty::Task(a(0)?) }
                    "Secret" => {
                        arity(1)?;
                        let inner = a(0)?;
                        if inner.contains_secret() || inner.contains_task() {
                            return self.err(*line, format!("`Secret<{inner}>`: a secret cannot hold another secret or a task"));
                        }
                        Ty::Secret(inner)
                    }
                    "Result" => { arity(2)?; Ty::Result(a(0)?, a(1)?) }
                    _ if self.records.contains_key(n) => { arity(0)?; Ty::Record(n.clone()) }
                    _ if self.enums.contains_key(n) => { arity(0)?; Ty::Enum(n.clone()) }
                    _ if self.gfuncs.contains_key(n) || self.funcs.contains_key(n) => return self.err(*line, format!("`{n}` is a function, not a type; a function type is written `fn(A) -> B`")),
                    _ => return self.err(*line, format!("unknown type `{n}`")),
                })
            }
        }
    }

    // ---------- type inference ----------

    fn fresh(&mut self) -> Ty {
        self.subst.push(None);
        Ty::Var(self.subst.len() as u32 - 1)
    }

    fn prune(&self, t: &Ty) -> Ty {
        match t {
            Ty::Var(v) => match &self.subst[*v as usize] {
                Some(t) => self.prune(t),
                None => t.clone(),
            },
            Ty::List(a) => Ty::List(Box::new(self.prune(a))),
            Ty::Map(a) => Ty::Map(Box::new(self.prune(a))),
            Ty::Option(a) => Ty::Option(Box::new(self.prune(a))),
            Ty::Task(a) => Ty::Task(Box::new(self.prune(a))),
            Ty::Secret(a) => Ty::Secret(Box::new(self.prune(a))),
            Ty::Result(a, b) => Ty::Result(Box::new(self.prune(a)), Box::new(self.prune(b))),
            Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(|t| self.prune(t)).collect()),
            Ty::App(n, ts) => Ty::App(n.clone(), ts.iter().map(|t| self.prune(t)).collect()),
            Ty::Fn(ps, r, e) => Ty::Fn(ps.iter().map(|t| self.prune(t)).collect(), Box::new(self.prune(r)), e.clone()),
            t => t.clone(),
        }
    }

    fn occurs(&self, v: u32, t: &Ty) -> bool {
        match self.prune(t) {
            Ty::Var(w) => v == w,
            Ty::List(a) | Ty::Map(a) | Ty::Option(a) | Ty::Task(a) | Ty::Secret(a) => self.occurs(v, &a),
            Ty::Result(a, b) => self.occurs(v, &a) || self.occurs(v, &b),
            Ty::Tuple(ts) | Ty::App(_, ts) => ts.iter().any(|t| self.occurs(v, t)),
            Ty::Fn(ps, r, _) => ps.iter().any(|t| self.occurs(v, t)) || self.occurs(v, &r),
            _ => false,
        }
    }

    /// Generic record/enum instances may not hold secrets or function values:
    /// records and enums can be printed and journaled (SPEC §12).
    fn check_app(&self, t: &Ty, line: u32) -> CResult<()> {
        let t = self.prune(t);
        if let Ty::App(n, args) = &t {
            if let Some(a) = args.iter().find(|a| a.contains_secret()) {
                return self.err(line, format!("`{t}` cannot hold a secret (`{a}`): instances of generic types are records or enums, which can be printed and journaled; keep the secret in a local or a `Secret<T>` parameter"));
            }
            if let Some(a) = args.iter().find(|a| a.contains_fn()) {
                return self.err(line, format!("`{t}` cannot hold a function value (`{a}`): instances of generic types are records or enums, which can be printed and journaled, and a closure may capture a secret; pass the function as a parameter"));
            }
            let _ = n;
        }
        Ok(())
    }

    /// `Never` (the type of code that does not return) fits any type, but only
    /// as a whole: there is no value then. Inside a type it would let one value
    /// pass as another type, so constructors `embed` their parts.
    fn unify(&mut self, a: &Ty, b: &Ty, line: u32, what: &str) -> CResult<()> {
        if self.prune(a) == Ty::Never || self.prune(b) == Ty::Never {
            return Ok(());
        }
        self.unify_in(a, b, line, what)
    }

    /// The type of a part that goes into a larger type.
    fn embed(&mut self, t: Ty) -> Ty {
        if self.prune(&t) == Ty::Never { self.fresh() } else { t }
    }

    fn unify_in(&mut self, a: &Ty, b: &Ty, line: u32, what: &str) -> CResult<()> {
        let (a, b) = (self.prune(a), self.prune(b));
        let ok = match (&a, &b) {
            (Ty::Var(x), Ty::Var(y)) if x == y => true,
            (Ty::Var(x), t) | (t, Ty::Var(x)) => {
                if self.occurs(*x, t) {
                    return self.err(line, format!("{what}: infinite type"));
                }
                self.subst[*x as usize] = Some(t.clone());
                true
            }
            (Ty::List(x), Ty::List(y)) | (Ty::Map(x), Ty::Map(y)) | (Ty::Option(x), Ty::Option(y)) | (Ty::Task(x), Ty::Task(y)) | (Ty::Secret(x), Ty::Secret(y)) => {
                return self.unify_in(x, y, line, what);
            }
            (Ty::Result(a1, b1), Ty::Result(a2, b2)) => {
                self.unify_in(a1, a2, line, what)?;
                return self.unify_in(b1, b2, line, what);
            }
            (Ty::Tuple(x), Ty::Tuple(y)) if x.len() == y.len() => {
                for (p, q) in x.iter().zip(y.iter()) {
                    self.unify_in(p, q, line, what)?;
                }
                true
            }
            (Ty::App(n, x), Ty::App(m, y)) if n == m && x.len() == y.len() => {
                for (p, q) in x.iter().zip(y.iter()) {
                    self.unify_in(p, q, line, what)?;
                }
                true
            }
            (Ty::Fn(px, rx, ex), Ty::Fn(py, ry, ey)) if px.len() == py.len() => {
                if ex != ey {
                    return self.err(line, format!("{what}: expected `{a}`, found `{b}`; function types must list the same effects (annotate the closure or the parameter with the effects it may use)"));
                }
                for (p, q) in px.iter().zip(py.iter()) {
                    self.unify_in(p, q, line, what)?;
                }
                return self.unify_in(rx, ry, line, what);
            }
            _ => a == b,
        };
        if ok {
            Ok(())
        } else {
            self.err(line, format!("{what}: expected `{}`, found `{}`", a, b))
        }
    }

    /// Unify two branch types where either may diverge.
    fn join(&mut self, a: &Ty, b: &Ty, line: u32, what: &str) -> CResult<Ty> {
        let (pa, pb) = (self.prune(a), self.prune(b));
        if pa == Ty::Never {
            return Ok(pb);
        }
        if pb == Ty::Never {
            return Ok(pa);
        }
        self.unify(&pa, &pb, line, what)?;
        Ok(self.prune(&pa))
    }

    // ---------- emission helpers ----------

    fn cx(&mut self) -> &mut FnCtx {
        self.ctx.last_mut().expect("inside a function")
    }

    fn emit(&mut self, op: Op, line: u32) -> usize {
        let c = self.cx();
        c.code.push(op);
        c.lines.push(line);
        c.code.len() - 1
    }

    fn here(&mut self) -> usize {
        self.cx().code.len()
    }

    fn patch(&mut self, at: usize, target: usize) {
        let t = target as u32;
        let c = self.cx();
        c.code[at] = match c.code[at] {
            Op::Jump(_) => Op::Jump(t),
            Op::JumpIfFalse(_) => Op::JumpIfFalse(t),
            Op::JumpIfTrue(_) => Op::JumpIfTrue(t),
            other => other,
        };
    }

    fn konst(&mut self, k: Const) -> u32 {
        let key = format!("{:?}", k);
        if let Some(i) = self.const_ix.get(&key) {
            return *i;
        }
        self.consts.push(k);
        let i = self.consts.len() as u32 - 1;
        self.const_ix.insert(key, i);
        i
    }

    fn push_scope(&mut self) {
        self.cx().scopes.push(vec![]);
    }

    fn pop_scope(&mut self) {
        let c = self.cx();
        // Slots are not reused after a scope ends: every declaration keeps
        // its own slot, so its static type (`slot_tags`) holds for the whole
        // function and fused match temporaries stay unique.
        c.scopes.pop();
    }

    fn declare_local(&mut self, name: &str, ty: Ty, mutable: bool) -> u16 {
        let c = self.cx();
        let slot = c.next;
        // Saturates; `local_count` refuses such a function.
        c.next = c.next.saturating_add(1);
        c.max = c.max.max(c.next);
        c.decls.push((slot, ty.clone(), name.starts_with('$')));
        c.scopes.last_mut().unwrap().push(Local { name: name.to_string(), slot, ty, mutable });
        slot
    }

    fn note_local(&mut self, name: &str, ty: &Ty, line: u32) {
        if self.quiet {
            return;
        }
        self.locals.push(LocalType { file: self.file.clone(), line, name: name.to_string(), ty: ty.clone() });
    }

    fn temp(&mut self) -> u16 {
        self.declare_local("$tmp", Ty::Unit, true)
    }

    /// A hidden temporary whose static type is known (for-loop slots).
    fn temp_typed(&mut self, ty: Ty) -> u16 {
        let s = self.declare_local("$tmp", ty, true);
        self.cx().decls.last_mut().unwrap().2 = false;
        s
    }

    /// `ir::Function::slot_tags`: a slot gets a tag only when every
    /// declaration of it has the same, fully resolved tag.
    fn slot_tags(&self, c: &FnCtx) -> Vec<u16> {
        fn tag(t: &Ty) -> Option<u16> {
            Some(match t {
                Ty::Unit => 0,
                Ty::Int => 1,
                Ty::Bool => 2,
                Ty::Str => 3,
                Ty::Dur => 4,
                Ty::List(_) => 5,
                Ty::Map(_) => 6,
                Ty::Tuple(_) => 7,
                Ty::Record(_) => 8,
                Ty::Option(_) | Ty::Result(..) | Ty::Enum(_) | Ty::Fn(..) => 9,
                Ty::Task(_) => 10,
                Ty::App(..) => return None,
                Ty::Var(_) | Ty::Never | Ty::Secret(_) | Ty::Param(_) => return None,
            })
        }
        let enc = |t: &Ty| -> u16 {
            let t = self.prune(t);
            match tag(&t) {
                None => 0xFFFF,
                Some(v) => {
                    let elem = match &t {
                        Ty::List(e) => tag(&self.prune(e)).unwrap_or(0xFF),
                        // Record: index into Program::records (field types).
                        Ty::Record(n) => self.record_order.iter().position(|r| r == n).filter(|i| *i < 0xFF).map_or(0xFF, |i| i as u16),
                        _ => 0xFF,
                    };
                    v | (elem << 8)
                }
            }
        };
        let mut out = vec![0xFFFEu16; c.max as usize];
        for (slot, ty, hidden) in &c.decls {
            let e = if *hidden { 0xFFFF } else { enc(ty) };
            let o = &mut out[*slot as usize];
            *o = if *o == 0xFFFE || *o == e { e } else { 0xFFFF };
        }
        for o in out.iter_mut() {
            if *o == 0xFFFE {
                *o = 0xFFFF;
            }
        }
        out
    }

    fn lookup(&self, name: &str) -> Option<(u16, Ty, bool)> {
        let c = self.ctx.last()?;
        for s in c.scopes.iter().rev() {
            for l in s.iter().rev() {
                if l.name == name {
                    return Some((l.slot, l.ty.clone(), l.mutable));
                }
            }
        }
        None
    }

    fn check_effects(&self, needed: &[String], line: u32, callee: &str) -> CResult<()> {
        let c = self.ctx.last().unwrap();
        for e in needed {
            if !effect_allowed(&c.effects, e) {
                let base = c.name.split('$').next().unwrap_or(&c.name).to_string();
                let hint = if c.closure {
                    format!("the closure's function type does not allow it; declare the parameter as `task(..) -> T requires({e})`, or give the closure a context that allows `{e}`")
                } else {
                    match c.kind {
                        FnKind::Fn => format!("`fn {}` is pure; only a `task` or `workflow` may use effects", c.name),
                        _ => format!("add `requires {e}` to `{base}`"),
                    }
                };
                return self.err(line, format!("calling `{callee}` needs capability `{e}`; {hint}"));
            }
        }
        Ok(())
    }

    // ---------- functions ----------

    fn new_ctx(&self, name: &str, kind: FnKind, effects: Vec<String>, ret: Ty, params: Vec<(String, Ty)>) -> FnCtx {
        FnCtx {
            name: name.to_string(),
            kind,
            scopes: vec![vec![]],
            next: 0,
            max: 0,
            code: vec![],
            lines: vec![],
            effects,
            ret,
            loops: vec![],
            lifted: 0,
            params,
            decls: vec![],
            replay: Replay { file: self.file.clone(), name: name.to_string(), ..Replay::default() },
            fixups: vec![],
            closure: false,
        }
    }

    /// Move a finished function's pending patches into the global list.
    fn take_fixups(&mut self, idx: u32, c: &mut FnCtx) {
        for (pc, f) in std::mem::take(&mut c.fixups) {
            self.fixups.push((idx, pc, f));
        }
    }

    fn function(&mut self, f: &FuncDecl) -> CResult<()> {
        if !f.tparams.is_empty() {
            return self.rigid_check(f);
        }
        let (idx, params, ret, effects) = match self.funcs.get(&f.name) {
            Some(s) if f.kind != FuncKind::Test => (s.idx, s.params.clone(), s.ret.clone(), s.effects.clone()),
            _ => {
                // Tests are not callable; find their reserved slot by position.
                let idx = self.out.iter().position(|o| o.is_none()).unwrap() as u32;
                (idx, vec![], Ty::Unit, f.requires.clone())
            }
        };
        self.function_with(f, &f.name, idx, params, ret, effects)
    }

    /// Check a generic body once with rigid type parameters: everything it
    /// does must work for every type argument, so a type parameter supports
    /// no operator, comparison, pattern, field or text conversion (it may be a
    /// secret or a function). The code is discarded; instances are compiled
    /// on demand (`instantiate_all`).
    fn rigid_check(&mut self, f: &FuncDecl) -> CResult<()> {
        let g = self.gfuncs[&f.name].clone();
        let (out_len, ckpts, lambdas, reqs, fixups, locals, uncounted_retries) = (
            self.out.len(),
            self.ckpts.len(),
            self.lambdas.len(),
            self.inst_reqs.len(),
            self.fixups.len(),
            self.locals.len(),
            self.uncounted_retries,
        );
        let idx = self.out.len() as u32;
        self.out.push(None);
        self.tenv = f.tparams.iter().map(|t| (t.clone(), Ty::Param(t.clone()))).collect();
        self.pbounds = f.tparams.iter().cloned().zip(f.bounds.iter().cloned()).collect();
        let mut r = self.function_with(f, &f.name, idx, g.params.clone(), g.ret.clone(), g.effects.clone());
        if r.is_ok() {
            // Generic calls inside the body pass rigid parameters on; their
            // bounds must follow from ours, for every instance.
            for i in reqs..self.inst_reqs.len() {
                let (name, line) = (self.inst_reqs[i].name.clone(), self.inst_reqs[i].line);
                let targs: Vec<Ty> = self.inst_reqs[i].targs.iter().map(|t| close(&self.subst, t)).collect();
                if let Err(e) = self.check_bounds(&name, &targs, line) {
                    r = Err(e);
                    break;
                }
            }
        }
        self.tenv.clear();
        self.pbounds.clear();
        self.out.truncate(out_len);
        self.replay.retain(|k, _| (*k as usize) < out_len);
        self.ckpts.truncate(ckpts);
        self.lambdas.truncate(lambdas);
        self.inst_reqs.truncate(reqs);
        self.fixups.truncate(fixups);
        self.uncounted_retries = uncounted_retries;
        let _ = locals;
        r
    }

    fn function_with(&mut self, f: &FuncDecl, name: &str, idx: u32, params: Vec<Ty>, ret: Ty, effects: Vec<String>) -> CResult<()> {
        let kind = match f.kind {
            FuncKind::Fn => FnKind::Fn,
            FuncKind::Task => FnKind::Task,
            FuncKind::Workflow => FnKind::Workflow,
            FuncKind::Test => FnKind::Test,
        };
        let budget = self.budget(f)?;
        let named: Vec<(String, Ty)> = f.params.iter().map(|p| p.0.clone()).zip(params.iter().cloned()).collect();
        let ctx = self.new_ctx(name, kind, effects.clone(), ret.clone(), named.clone());
        self.ctx.push(ctx);
        for (n, t) in &named {
            self.note_local(n, t, f.line);
            self.declare_local(n, t.clone(), false);
        }
        let outer_budgets = self.budget_stack.len();
        if let Some(b) = &budget {
            self.budget_stack.push((b.clone(), f.line));
        }
        let t = self.block_expect(&f.body, Some(&ret));
        self.budget_stack.truncate(outer_budgets);
        let t = t?;
        self.unify(&ret, &t, f.body.line, &format!("return value of `{name}`"))?;
        self.emit(Op::Ret, f.line);
        let mut c = self.ctx.pop().unwrap();
        self.replay.insert(idx, std::mem::take(&mut c.replay));
        self.take_fixups(idx, &mut c);
        let nlocals = self.local_count(c.max, f.line)?;
        let slot_tags = self.slot_tags(&c);
        self.out[idx as usize] = Some(ir::Function {
            name: name.to_string(),
            kind,
            params: c.params,
            ret,
            locals: nlocals,
            code: c.code,
            lines: c.lines,
            effects,
            budget,
            slot_tags,
            slot_seal: 0,
        });
        Ok(())
    }

    /// Compile every generic instance the program reaches (worklist: an
    /// instance may call further instances). Returns the diagnostics.
    fn instantiate_all(&mut self) -> Vec<Diag> {
        let mut errors = Vec::new();
        let mut next = 0;
        loop {
            while next < self.inst_reqs.len() {
                if let Err(e) = self.resolve_inst(next) {
                    errors.push(e);
                }
                next += 1;
            }
            if self.inst_queue.is_empty() || !errors.is_empty() {
                break;
            }
            for (key, name, targs, idx, file, line) in std::mem::take(&mut self.inst_queue) {
                let g = self.gfuncs[&name].clone();
                let env: HashMap<String, Ty> = g.decl.tparams.iter().cloned().zip(targs.iter().cloned()).collect();
                self.file = g.file.clone();
                let r = (|| -> CResult<()> {
                    self.tenv = env.clone();
                    let params: Vec<Ty> = g.decl.params.iter().map(|(_, t)| self.texpr(t)).collect::<CResult<_>>()?;
                    let ret = match &g.decl.ret {
                        Some(t) => self.texpr(t)?,
                        None => Ty::Unit,
                    };
                    self.check_sig(&g.decl, &key, &params, &ret)?;
                    self.quiet = true;
                    let r = self.function_with(&g.decl, &key, idx, params, ret, g.effects.clone());
                    self.quiet = false;
                    r
                })();
                self.tenv.clear();
                self.quiet = false;
                if let Err(mut e) = r {
                    self.ctx.clear();
                    e.msg = format!("{} (in `{key}`, instantiated at {file}:{line})", e.msg);
                    errors.push(e);
                }
            }
        }
        errors
    }

    /// Settle the type arguments of a generic call and find or queue its instance.
    fn resolve_inst(&mut self, req: usize) -> CResult<u32> {
        if let Some(i) = self.inst_reqs[req].resolved {
            return Ok(i);
        }
        let r = &self.inst_reqs[req];
        let targs: Vec<Ty> = r.targs.iter().map(|t| close(&self.subst, t)).collect();
        let (name, file, line) = (r.name.clone(), r.file.clone(), r.line);
        if let Err(mut e) = self.check_bounds(&name, &targs, line) {
            e.file = file;
            return Err(e);
        }
        let key = format!("{name}<{}>", targs.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", "));
        let id = (name.clone(), targs.clone());
        if let Some(i) = self.instances.get(&id) {
            self.inst_reqs[req].resolved = Some(*i);
            return Ok(*i);
        }
        if targs.iter().any(|t| ty_depth(t) > 24) || self.instances.len() >= 4096 {
            return Err(Diag { file, line, col: 0, msg: format!("generic instantiation of `{name}` does not terminate (`{key}` nests too deep); a generic function may not call itself with a larger type argument") });
        }
        let idx = self.out.len() as u32;
        self.out.push(None);
        self.instances.insert(id, idx);
        self.inst_queue.push((key, name, targs, idx, file, line));
        self.inst_reqs[req].resolved = Some(idx);
        Ok(idx)
    }

    fn budget(&self, f: &FuncDecl) -> CResult<Option<ir::Budget>> {
        if f.budget.is_empty() {
            return Ok(None);
        }
        self.budget_limits(&f.budget, true).map(Some)
    }

    /// Literal budget limits of a workflow (`scope = false`... `workflow =
    /// true` allows `max_parallel`) or of a nested `budget(..)` scope.
    fn budget_limits(&self, limits: &[(String, Expr)], workflow: bool) -> CResult<ir::Budget> {
        let mut b = ir::Budget::default();
        let mut seen = HashSet::new();
        for (k, e) in limits {
            if !seen.insert(k.as_str()) {
                return self.err(e.line, format!("budget `{k}` given twice"));
            }
            let pos = |n: &i64| -> CResult<u64> {
                if *n > 0 {
                    Ok(*n as u64)
                } else {
                    self.err(e.line, format!("budget `{k}` needs a positive literal, got {n}; budgets only limit, so give a value above 0"))
                }
            };
            let neg = match &e.kind {
                ExprKind::Neg(x) => match x.kind {
                    ExprKind::Int(n) => Some(-n),
                    ExprKind::Dur(n) => Some(-n),
                    _ => None,
                },
                _ => None,
            };
            if let Some(n) = neg {
                pos(&n)?;
            }
            match (k.as_str(), &e.kind) {
                ("timeout", ExprKind::Dur(ms)) if *ms > 0 => b.timeout_ms = Some(*ms),
                // ZAL 0.5: also on nested scopes, where it bounds the host
                // calls in flight inside the scope.
                ("max_parallel", ExprKind::Int(n)) if *n > 0 && u32::try_from(*n).is_ok() => b.max_parallel = Some(*n as u32),
                ("max_tool_calls", ExprKind::Int(n)) => b.max_tool_calls = Some(pos(n)?),
                ("max_steps", ExprKind::Int(n)) => b.max_steps = Some(pos(n)?),
                ("max_retries", ExprKind::Int(n)) => b.max_retries = Some(pos(n)?),
                ("max_tokens", ExprKind::Int(n)) => b.max_tokens = Some(pos(n)?),
                ("max_cost_micros", ExprKind::Int(n)) => b.max_cost_micros = Some(pos(n)?),
                ("max_alloc_bytes", ExprKind::Int(n)) => b.max_alloc_bytes = Some(pos(n)?),
                ("timeout" | "max_parallel" | "max_tool_calls" | "max_steps" | "max_retries" | "max_tokens" | "max_cost_micros" | "max_alloc_bytes", _) => {
                    let unit = match k.as_str() {
                        "timeout" => " duration (e.g. `30s`)",
                        "max_cost_micros" => " integer in micro-units (1 USD = 1_000_000)",
                        "max_alloc_bytes" => " integer in bytes (e.g. `16_000_000`)",
                        _ => "",
                    };
                    return self.err(e.line, format!("budget `{k}` needs a positive literal{unit}"));
                }
                _ => {
                    let _ = workflow;
                    let keys = format!("{BUDGET_KEYS}, max_parallel");
                    return self.err(e.line, format!("unknown budget key `{k}` ({keys})"));
                }
            }
        }
        Ok(b)
    }

    /// An inner budget may only narrow the enclosing ones (static part; the
    /// VM enforces every enclosing scope at run time anyway).
    fn check_narrowing(&self, b: &ir::Budget, line: u32) -> CResult<()> {
        for (outer, oline) in self.budget_stack.iter().rev() {
            let pairs: [(&str, Option<i128>, Option<i128>, &str); 8] = [
                ("max_parallel", b.max_parallel.map(i128::from), outer.max_parallel.map(i128::from), ""),
                ("timeout", b.timeout_ms.map(i128::from), outer.timeout_ms.map(i128::from), "ms"),
                ("max_tool_calls", b.max_tool_calls.map(i128::from), outer.max_tool_calls.map(i128::from), ""),
                ("max_steps", b.max_steps.map(i128::from), outer.max_steps.map(i128::from), ""),
                ("max_retries", b.max_retries.map(i128::from), outer.max_retries.map(i128::from), ""),
                ("max_tokens", b.max_tokens.map(i128::from), outer.max_tokens.map(i128::from), ""),
                ("max_cost_micros", b.max_cost_micros.map(i128::from), outer.max_cost_micros.map(i128::from), ""),
                ("max_alloc_bytes", b.max_alloc_bytes.map(i128::from), outer.max_alloc_bytes.map(i128::from), " bytes"),
            ];
            for (k, inner, out, unit) in pairs {
                if let (Some(i), Some(o)) = (inner, out) {
                    if i > o {
                        return self.err(line, format!("inner budget `{k}: {i}{unit}` exceeds the enclosing budget `{k}: {o}{unit}` (line {oline}); an inner budget can only narrow the outer one: use at most {o}{unit} or drop the key to inherit it"));
                    }
                }
            }
        }
        Ok(())
    }

    fn lift(&mut self, body: LiftBody, line: u32) -> CResult<(u32, Vec<u16>, Ty)> {
        let mut names = HashSet::new();
        match body {
            LiftBody::Expr(e) => names_in_expr(e, &mut names),
            LiftBody::Block(b) => names_in_block(b, &mut names),
        }
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort();
        let mut caps = Vec::new();
        for n in names {
            if let Some((slot, ty, _)) = self.lookup(&n) {
                caps.push((n, slot, ty));
            }
        }
        let parent = self.ctx.last_mut().unwrap();
        parent.lifted += 1;
        let name = format!("{}$lift{}", parent.name, parent.lifted);
        let effects = parent.effects.clone();
        let closure = parent.closure;
        let ret = self.fresh();
        let params: Vec<(String, Ty)> = caps.iter().map(|(n, _, t)| (n.clone(), t.clone())).collect();
        let mut ctx = self.new_ctx(&name, FnKind::Lifted, effects.clone(), ret.clone(), params.clone());
        ctx.closure = closure;
        self.ctx.push(ctx);
        for (n, t) in &params {
            self.declare_local(n, t.clone(), false);
        }
        let t = match body {
            LiftBody::Expr(e) => self.expr(e)?,
            LiftBody::Block(b) => self.block(b)?,
        };
        self.unify(&ret, &t, line, "concurrent block")?;
        self.emit(Op::Ret, line);
        let mut c = self.ctx.pop().unwrap();
        let nlocals = self.local_count(c.max, line)?;
        let slot_tags = self.slot_tags(&c);
        let idx = self.out.len() as u32;
        self.replay.insert(idx, std::mem::take(&mut c.replay));
        self.take_fixups(idx, &mut c);
        let rt = self.prune(&ret);
        self.out.push(Some(ir::Function {
            name,
            kind: FnKind::Lifted,
            params: c.params,
            ret: rt.clone(),
            locals: nlocals,
            code: c.code,
            lines: c.lines,
            effects,
            budget: None,
            slot_tags,
            slot_seal: 0,
        }));
        Ok((idx, caps.iter().map(|c| c.1).collect(), rt))
    }

    fn spawn_lifted(&mut self, body: LiftBody, line: u32) -> CResult<Ty> {
        let (idx, caps, t) = self.lift(body, line)?;
        self.cx().replay.edges.push((idx, line));
        // `spawn f(a, b)` with plain variables as arguments: the lifted body is
        // only `LoadLocal(param)...; Call(f, n); Ret`. Spawn `f` directly with
        // the captured values (same values, same order; reading a captured
        // variable has no effect), which saves a frame and a call per task.
        if let Some(Some(func)) = self.out.get(idx as usize) {
            let code = &func.code;
            let n = code.len();
            if n >= 2 && code[n - 1] == Op::Ret {
                if let Op::Call(f, argc) = code[n - 2] {
                    let patched_later = self.fixups.iter().any(|(fi, pc, _)| *fi == idx && *pc == n - 2);
                    let loads: Option<Vec<u16>> = code[..n - 2]
                        .iter()
                        .map(|o| match *o {
                            Op::LoadLocal(p) if (p as usize) < caps.len() => Some(caps[p as usize]),
                            _ => None,
                        })
                        .collect();
                    if let Some(loads) = loads.filter(|l| l.len() == argc as usize && !patched_later) {
                        for s in &loads {
                            self.emit(Op::LoadLocal(*s), line);
                        }
                        self.emit(Op::Spawn(f, argc), line);
                        return Ok(t);
                    }
                }
            }
        }
        for s in &caps {
            self.emit(Op::LoadLocal(*s), line);
        }
        self.emit(Op::Spawn(idx, self.n16(caps.len(), line)?), line);
        Ok(t)
    }

    // ---------- statements ----------

    fn block(&mut self, b: &Block) -> CResult<Ty> {
        self.block_expect(b, None)
    }

    /// A block whose value should have type `expect` (closure literals and
    /// function references in tail position take it as their type).
    fn block_expect(&mut self, b: &Block, expect: Option<&Ty>) -> CResult<Ty> {
        self.push_scope();
        let mut diverges = false;
        let stmts = self.autopar(&b.stmts);
        for s in stmts.iter() {
            diverges = self.stmt(s)?;
        }
        let t = match &b.tail {
            Some(e) => self.expr_with(e, expect)?,
            None => {
                self.emit(Op::Unit, b.line);
                if diverges { Ty::Never } else { Ty::Unit }
            }
        };
        self.pop_scope();
        Ok(t)
    }

    /// Is `e` a call of a `readonly` extern, possibly followed by `?`?
    fn autopar<'s>(&self, stmts: &'s [Stmt]) -> Vec<std::borrow::Cow<'s, Stmt>> {
        let ro = |n: &str| self.externs.get(n).is_some_and(|x| x.readonly);
        autopar(stmts, &ro)
    }

    /// Compile a condition as control flow: returns the jumps to patch to the
    /// false target. `a && b` becomes two conditional jumps instead of a
    /// materialized Bool, which also lets `Lt; JumpIfFalse` fuse.
    fn cond_false(&mut self, e: &Expr, line: u32, what: &str) -> CResult<Vec<usize>> {
        if let ExprKind::Binary(BinOp::And, l, r) = &e.kind {
            let mut js = self.cond_false(l, line, what)?;
            js.extend(self.cond_false(r, line, what)?);
            return Ok(js);
        }
        let t = self.expr(e)?;
        self.unify(&Ty::Bool, &t, line, what)?;
        Ok(vec![self.emit(Op::JumpIfFalse(0), line)])
    }

    /// Compile a block for its effects only: leaves nothing on the stack.
    fn block_stmt(&mut self, b: &Block) -> CResult<()> {
        self.push_scope();
        let stmts = self.autopar(&b.stmts);
        for s in stmts.iter() {
            self.stmt(s)?;
        }
        if let Some(e) = &b.tail {
            self.expr_stmt(e)?;
        }
        self.pop_scope();
        Ok(())
    }

    /// An expression used as a statement (value discarded). Takes the source
    /// expression by reference so its recorded types stay keyed to the AST.
    fn expr_stmt(&mut self, e: &Expr) -> CResult<bool> {
        match &e.kind {
            ExprKind::If { cond, then, els: None } => {
                let jfs = self.cond_false(cond, e.line, "if condition")?;
                self.block_stmt(then)?;
                let end = self.here();
                for j in jfs {
                    self.patch(j, end);
                }
                Ok(false)
            }
            ExprKind::Match { scrut, arms } => {
                self.matche_mode(scrut, arms, e.line, true)?;
                Ok(false)
            }
            _ => {
                let t = self.expr(e)?;
                self.emit(Op::Pop, e.line);
                Ok(self.prune(&t) == Ty::Never)
            }
        }
    }

    /// Returns true when the statement unconditionally leaves the block.
    fn stmt(&mut self, s: &Stmt) -> CResult<bool> {
        match s {
            Stmt::Let { names, tuple, mutable, ty, value, line } => {
                let want = ty.as_ref().map(|te| self.texpr(te)).transpose()?;
                let mut t = self.expr_with(value, want.as_ref())?;
                if let Some(want) = want {
                    self.unify(&want, &t, *line, "let binding")?;
                    if let Ty::App(..) = self.prune(&want) {
                        self.check_app(&want, *line)?;
                    }
                    t = want;
                }
                if *tuple {
                    let parts: Vec<Ty> = (0..names.len()).map(|_| self.fresh()).collect();
                    self.unify(&Ty::Tuple(parts.clone()), &t, *line, "tuple destructuring")?;
                    // SplitTuple pushes the elements in order; store them back to front.
                    self.emit(Op::SplitTuple(self.n16(names.len(), *line)?), *line);
                    for (i, n) in names.iter().enumerate() {
                        self.note_local(n, &parts[i], *line);
                    }
                    let slots: Vec<u16> = names.iter().enumerate().map(|(i, n)| self.declare_local(n, parts[i].clone(), *mutable)).collect();
                    for slot in slots.iter().rev() {
                        self.emit(Op::StoreLocal(*slot), *line);
                    }
                } else {
                    self.note_local(&names[0], &t, *line);
                    let slot = self.declare_local(&names[0], t, *mutable);
                    self.emit(Op::StoreLocal(slot), *line);
                }
                Ok(false)
            }
            Stmt::Assign { name, value, line } => {
                let Some((slot, ty, mutable)) = self.lookup(name) else {
                    return self.err(*line, format!("unknown variable `{name}`"));
                };
                if !mutable {
                    let c = self.ctx.last().unwrap();
                    let captured = c.kind == FnKind::Lifted;
                    let why = if c.closure && captured {
                        " (closures capture variables by value: they are read-only copies; return the new value instead)"
                    } else if captured {
                        " (variables captured by a concurrent block are read-only copies)"
                    } else {
                        "; declare it with `let mut`"
                    };
                    return self.err(*line, format!("cannot assign to `{name}`{why}"));
                }
                // `x = push(x, ..)` and friends: evaluate the other arguments into
                // temporaries first, then *move* x into the call so its container
                // stays uniquely owned and is updated in place instead of copied.
                if let ExprKind::Call { path, targs, args } = &value.kind {
                    let in_place = matches!(path.as_slice(), [f] if ["push", "set", "remove", "map_set"].contains(&f.as_str()));
                    if in_place && targs.is_empty() && matches!(args.first(), Some(Expr { kind: ExprKind::Var(v), .. }) if v == name) {
                        self.push_scope();
                        let mut new_args = vec![args[0].clone()];
                        for (i, a) in args[1..].iter().enumerate() {
                            let simple = matches!(&a.kind, ExprKind::Int(_) | ExprKind::Str(_) | ExprKind::Bool(_))
                                || matches!(&a.kind, ExprKind::Var(v) if v != name);
                            if simple {
                                new_args.push(a.clone());
                                continue;
                            }
                            let t = self.expr(a)?;
                            let tmp = format!("$arg{i}");
                            let s = self.declare_local(&tmp, t, false);
                            self.emit(Op::StoreLocal(s), a.line);
                            new_args.push(Expr { kind: ExprKind::Var(tmp), line: a.line });
                        }
                        self.pending_take = Some(slot);
                        let call = Expr { kind: ExprKind::Call { path: path.clone(), targs: vec![], args: new_args }, line: value.line };
                        let t = self.expr(&call)?;
                        self.pending_take = None;
                        self.unify(&ty, &t, *line, &format!("assignment to `{name}`"))?;
                        self.emit(Op::StoreLocal(slot), *line);
                        self.pop_scope();
                        return Ok(false);
                    }
                }
                let t = self.expr_with(value, Some(&ty))?;
                self.unify(&ty, &t, *line, &format!("assignment to `{name}`"))?;
                self.emit(Op::StoreLocal(slot), *line);
                Ok(false)
            }
            Stmt::Expr(e) => self.expr_stmt(e),
            Stmt::Return(e, line) => {
                let ret = self.ctx.last().unwrap().ret.clone();
                let t = match e {
                    Some(e) => self.expr_with(e, Some(&ret))?,
                    None => {
                        self.emit(Op::Unit, *line);
                        Ty::Unit
                    }
                };
                let ret = self.ctx.last().unwrap().ret.clone();
                self.unify(&ret, &t, *line, "return value")?;
                self.emit(Op::Ret, *line);
                Ok(true)
            }
            Stmt::While { cond, body, line } => {
                let start = self.here();
                let jfs = self.cond_false(cond, *line, "while condition")?;
                self.cx().loops.push(Loop { breaks: vec![], continues: vec![] });
                self.block_stmt(body)?;
                self.emit(Op::Jump(start as u32), *line);
                let end = self.here();
                for j in jfs {
                    self.patch(j, end);
                }
                let lp = self.cx().loops.pop().unwrap();
                for b in lp.breaks {
                    self.patch(b, end);
                }
                for c in lp.continues {
                    self.patch(c, start);
                }
                Ok(false)
            }
            Stmt::For { var, iter, body, line } => {
                let it = self.expr(iter)?;
                let elem = self.fresh();
                self.unify(&Ty::List(Box::new(elem.clone())), &it, *line, "for loop over")?;
                self.push_scope();
                // list, index and element occupy three consecutive slots for ForNext.
                let list = self.temp_typed(Ty::List(Box::new(elem.clone())));
                self.emit(Op::StoreLocal(list), *line);
                let i = self.temp_typed(Ty::Int);
                let zero = self.konst(Const::Int(0));
                self.emit(Op::Const(zero), *line);
                self.emit(Op::StoreLocal(i), *line);
                self.note_local(var, &elem, *line);
                let v = self.declare_local(var, elem, false);
                debug_assert!(i == list + 1 && v == list + 2);
                let top = self.emit(Op::ForNext(list, 0), *line);
                self.cx().loops.push(Loop { breaks: vec![], continues: vec![] });
                self.block_stmt(body)?;
                self.emit(Op::Jump(top as u32), *line);
                let end = self.here();
                self.cx().code[top] = Op::ForNext(list, end as u32);
                let lp = self.cx().loops.pop().unwrap();
                for b in lp.breaks {
                    self.patch(b, end);
                }
                for c in lp.continues {
                    self.patch(c, top);
                }
                self.pop_scope();
                Ok(false)
            }
            Stmt::Ensure { cond, err, line } => {
                let ct = self.expr(cond)?;
                self.unify(&Ty::Bool, &ct, *line, "ensure condition")?;
                let jt = self.emit(Op::JumpIfTrue(0), *line);
                let et = self.expr(err)?;
                let ok = self.fresh();
                let ret = self.ctx.last().unwrap().ret.clone();
                self.unify(&ret, &Ty::Result(Box::new(ok), Box::new(et)), *line, "`ensure` needs the function to return Result<_, E> where E is the error's type")?;
                self.emit(Op::MakeVariant(1, true), *line);
                self.emit(Op::Ret, *line);
                let end = self.here();
                self.patch(jt, end);
                Ok(false)
            }
            Stmt::Assert { cond, msg, line } => {
                let ct = self.expr(cond)?;
                self.unify(&Ty::Bool, &ct, *line, "assert condition")?;
                let jt = self.emit(Op::JumpIfTrue(0), *line);
                let mt = self.expr(msg)?;
                self.unify(&Ty::Str, &mt, *line, "assert message")?;
                self.emit(Op::Trap, *line);
                let end = self.here();
                self.patch(jt, end);
                Ok(false)
            }
            Stmt::Break(line) | Stmt::Continue(line) => {
                if self.ctx.last().unwrap().loops.is_empty() {
                    return self.err(*line, "`break`/`continue` outside a loop (loops do not cross concurrent blocks)");
                }
                let j = self.emit(Op::Jump(0), *line);
                let lp = self.cx().loops.last_mut().unwrap();
                if matches!(s, Stmt::Break(_)) {
                    lp.breaks.push(j);
                } else {
                    lp.continues.push(j);
                }
                Ok(true)
            }
        }
    }

    // ---------- expressions ----------

    fn expr(&mut self, e: &Expr) -> CResult<Ty> {
        let t = self.expr_inner(e)?;
        self.types.insert(e as *const Expr as usize, t.clone());
        Ok(t)
    }

    /// `expr` with an expected type: a closure literal or a function
    /// reference takes its parameter types and effects from it.
    fn expr_with(&mut self, e: &Expr, expect: Option<&Ty>) -> CResult<Ty> {
        let t = match &e.kind {
            ExprKind::Lambda { params, ret, body } => self.lambda(params, ret.as_ref(), body, e.line, expect)?,
            ExprKind::Var(n) if self.lookup(n).is_none() && self.is_fn_name(n) => self.fn_ref(n, e.line, expect)?,
            ExprKind::Path(p) if p.len() == 1 && self.is_fn_name(&p[0]) => self.fn_ref(&p[0], e.line, expect)?,
            _ => return self.expr(e),
        };
        self.types.insert(e as *const Expr as usize, t.clone());
        Ok(t)
    }

    fn is_fn_name(&self, n: &str) -> bool {
        self.funcs.get(n).is_some_and(|s| s.kind != FuncKind::Test) || self.gfuncs.contains_key(n)
    }

    /// A closure literal: lifted into its own function whose parameters are
    /// the captured variables (by value, read-only) followed by its own
    /// parameters. Its value is a variant of the closure enum of its type
    /// carrying the captures (see `closures_finalize`). A closure is pure
    /// unless the expected function type lists effects.
    fn lambda(&mut self, params: &[(String, Option<TypeExpr>)], ret_te: Option<&TypeExpr>, body: &Expr, line: u32, expect: Option<&Ty>) -> CResult<Ty> {
        let exp = expect.map(|t| self.prune(t)).filter(|t| matches!(t, Ty::Fn(..)));
        let (exp_ps, exp_r, exp_e) = match &exp {
            Some(Ty::Fn(p, r, e)) => (Some(p.clone()), Some((**r).clone()), Some(e.clone())),
            _ => (None, None, None),
        };
        if let (Some(ps), Some(x)) = (&exp_ps, &exp) {
            if ps.len() != params.len() {
                return self.err(line, format!("closure takes {} parameter(s), but the expected function type `{x}` takes {}; match the parameter count", params.len(), ps.len()));
            }
        }
        let mut ptys = Vec::new();
        for (i, (n, te)) in params.iter().enumerate() {
            let t = match te {
                Some(te) => self.texpr(te)?,
                None => match &exp_ps {
                    Some(ps) => ps[i].clone(),
                    None => self.fresh(),
                },
            };
            if let (Some(ps), Some(_)) = (&exp_ps, te) {
                self.unify(&ps[i], &t, line, &format!("closure parameter `{n}`"))?;
            }
            ptys.push(t);
        }
        let ret = match ret_te {
            Some(te) => self.texpr(te)?,
            None => exp_r.clone().unwrap_or_else(|| self.fresh()),
        };
        if let (Some(r), Some(_)) = (&exp_r, ret_te) {
            self.unify(r, &ret, line, "closure result")?;
        }
        let mut names = HashSet::new();
        names_in_expr(body, &mut names);
        for (n, _) in params {
            names.remove(n);
        }
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort();
        let caps: Vec<(String, u16, Ty)> = names.into_iter().filter_map(|n| self.lookup(&n).map(|(slot, ty, _)| (n, slot, ty))).collect();
        let effects = exp_e.unwrap_or_default();
        let parent = self.ctx.last_mut().unwrap();
        parent.lifted += 1;
        let name = format!("{}$closure{}", parent.name, parent.lifted);
        let mut cparams: Vec<(String, Ty)> = caps.iter().map(|(n, _, t)| (n.clone(), t.clone())).collect();
        cparams.extend(params.iter().map(|p| p.0.clone()).zip(ptys.iter().cloned()));
        let mut ctx = self.new_ctx(&name, FnKind::Lifted, effects.clone(), ret.clone(), cparams.clone());
        ctx.closure = true;
        self.ctx.push(ctx);
        for (n, _, t) in &caps {
            self.declare_local(n, t.clone(), false);
        }
        for ((n, _), t) in params.iter().zip(&ptys) {
            self.note_local(n, t, line);
            self.declare_local(n, t.clone(), false);
        }
        // Budget scopes are lexical, a closure runs where it is called.
        let budgets = std::mem::take(&mut self.budget_stack);
        let t = match &body.kind {
            ExprKind::Block(b) => self.block_expect(b, Some(&ret)),
            _ => self.expr_with(body, Some(&ret)),
        };
        self.budget_stack = budgets;
        let t = t?;
        self.unify(&ret, &t, body.line, "closure result")?;
        self.emit(Op::Ret, line);
        let mut c = self.ctx.pop().unwrap();
        let idx = self.out.len() as u32;
        self.replay.insert(idx, std::mem::take(&mut c.replay));
        self.take_fixups(idx, &mut c);
        let nlocals = self.local_count(c.max, line)?;
        let slot_tags = self.slot_tags(&c);
        let rt = self.prune(&ret);
        self.out.push(Some(ir::Function {
            name,
            kind: FnKind::Lifted,
            params: c.params,
            ret: rt.clone(),
            locals: nlocals,
            code: c.code,
            lines: c.lines,
            effects: effects.clone(),
            budget: None,
            slot_tags,
            slot_seal: 0,
        }));
        let rt = self.embed(rt);
        let fty = Ty::Fn(ptys.iter().map(|t| self.prune(t)).collect(), Box::new(rt), effects);
        for (_, slot, _) in &caps {
            self.emit(Op::LoadLocal(*slot), line);
        }
        let k = self.n16(caps.len(), line)?;
        if k > 0 {
            self.emit(Op::MakeTuple(k), line);
        }
        let id = self.lambdas.len();
        self.lambdas.push(LambdaInfo { ty: fty.clone(), target: Target::Fn(idx), ncaps: k });
        let pc = self.emit(Op::MakeVariant(0, k > 0), line);
        self.cx().fixups.push((pc, Fix::Lambda(id)));
        Ok(fty)
    }

    /// A declared function used as a value (`map(xs, double)`): a closure
    /// without captures. Its type lists the function's effects, or those of
    /// the expected function type when they cover them.
    fn fn_ref(&mut self, name: &str, line: u32, expect: Option<&Ty>) -> CResult<Ty> {
        let (params, ret, effects, target) = if let Some(sig) = self.funcs.get(name) {
            (sig.params.clone(), sig.ret.clone(), sig.effects.clone(), Target::Fn(sig.idx))
        } else {
            let g = self.gfuncs[name].clone();
            let vars: Vec<Ty> = g.decl.tparams.iter().map(|_| self.fresh()).collect();
            let env: HashMap<String, Ty> = g.decl.tparams.iter().cloned().zip(vars.iter().cloned()).collect();
            let req = self.inst_reqs.len();
            self.inst_reqs.push(InstReq { name: name.to_string(), targs: vars, file: self.file.clone(), line, resolved: None });
            (g.params.iter().map(|t| subst_params(t, &env)).collect(), subst_params(&g.ret, &env), g.effects.clone(), Target::Inst(req))
        };
        let mut effs = effects;
        effs.sort();
        effs.dedup();
        let exp = expect.map(|t| self.prune(t)).filter(|t| matches!(t, Ty::Fn(..)));
        if let Some(Ty::Fn(_, _, e)) = &exp {
            if let Some(x) = effs.iter().find(|x| !effect_allowed(e, x)) {
                let want = exp.as_ref().unwrap();
                return self.err(line, format!("function `{name}` needs capability `{x}`, but the expected function type `{want}` does not allow it; add `{x}` to its `requires(..)`"));
            }
            effs = e.clone();
        }
        let fty = Ty::Fn(params, Box::new(ret), effs);
        if let Some(x) = &exp {
            self.unify(x, &fty, line, &format!("function `{name}` as a value"))?;
        }
        let id = self.lambdas.len();
        self.lambdas.push(LambdaInfo { ty: fty.clone(), target, ncaps: 0 });
        let pc = self.emit(Op::MakeVariant(0, false), line);
        self.cx().fixups.push((pc, Fix::Lambda(id)));
        Ok(fty)
    }

    /// Call a function value already on the stack (`desc` names it in messages).
    fn call_value(&mut self, desc: &str, fty: &Ty, args: &[Expr], line: u32) -> CResult<Ty> {
        match self.prune(fty) {
            Ty::Fn(ps, r, effs) => {
                self.check_effects(&effs, line, desc)?;
                self.args_against(desc, &ps, args, line)?;
                let pc = self.emit(Op::Call(u32::MAX, self.n16(args.len() + 1, line)?), line);
                let t = Ty::Fn(ps, r.clone(), effs);
                self.cx().fixups.push((pc, Fix::Apply(t.clone())));
                self.cx().replay.fn_edges.push((t, line));
                Ok(*r)
            }
            Ty::Var(_) => self.err(line, format!("cannot infer the function type of `{desc}`; annotate it, e.g. `{desc}: fn(Int) -> Int`")),
            t => self.err(line, format!("`{desc}` is not a function (`{t}`); only values of a function type can be called")),
        }
    }

    fn expr_inner(&mut self, e: &Expr) -> CResult<Ty> {
        let line = e.line;
        match &e.kind {
            ExprKind::Int(n) => {
                let k = self.konst(Const::Int(*n));
                self.emit(Op::Const(k), line);
                Ok(Ty::Int)
            }
            ExprKind::Str(s) => {
                let k = self.konst(Const::Str(s.clone()));
                self.emit(Op::Const(k), line);
                Ok(Ty::Str)
            }
            ExprKind::Bool(b) => {
                let k = self.konst(Const::Bool(*b));
                self.emit(Op::Const(k), line);
                Ok(Ty::Bool)
            }
            ExprKind::Dur(ms) => {
                let k = self.konst(Const::Dur(*ms));
                self.emit(Op::Const(k), line);
                Ok(Ty::Dur)
            }
            ExprKind::Unit => {
                self.emit(Op::Unit, line);
                Ok(Ty::Unit)
            }
            ExprKind::Var(n) => {
                if let Some((slot, ty, _)) = self.lookup(n) {
                    if self.pending_take == Some(slot) {
                        self.pending_take = None;
                        self.emit(Op::TakeLocal(slot), line);
                    } else {
                        self.emit(Op::LoadLocal(slot), line);
                    }
                    return Ok(ty);
                }
                if n == "None" {
                    self.emit(Op::MakeVariant(0, false), line);
                    let t = self.fresh();
                    let t = self.embed(t);
                    return Ok(Ty::Option(Box::new(t)));
                }
                if self.is_fn_name(n) {
                    return self.fn_ref(n, line, None);
                }
                if self.externs.contains_key(n) {
                    return self.err(line, format!("extern `{n}` cannot be used as a value: host calls stay visible at the call site; wrap it in a closure, e.g. `|x| {n}(x)`"));
                }
                if crate::hints::BUILTINS.contains(&n.as_str()) {
                    return self.err(line, format!("builtin `{n}` cannot be used as a value; wrap it in a closure, e.g. `|x| {n}(x)`"));
                }
                self.err(line, format!("unknown variable `{n}`"))
            }
            ExprKind::Path(path) if path.len() == 1 && self.is_fn_name(&path[0]) => self.fn_ref(&path[0], line, None),
            ExprKind::Path(path) => {
                let (ety, tag, payload) = self.variant_of(path, line)?;
                if payload.is_some() {
                    return self.err(line, format!("variant `{}` carries a value; write `{}(...)`", path.join("."), path.join(".")));
                }
                self.emit(Op::MakeVariant(tag, false), line);
                Ok(ety)
            }
            ExprKind::Call { path, targs, args } => self.call(path, targs, args, line),
            ExprKind::Lambda { params, ret, body } => self.lambda(params, ret.as_ref(), body, line, None),
            ExprKind::Apply { callee, args } => {
                let t = self.expr(callee)?;
                self.call_value("function value", &t, args, line)
            }
            ExprKind::Budget { limits, body } => self.budget_scope(limits, body, line),
            ExprKind::Field(obj, f) => {
                let t = self.expr(obj)?;
                match self.prune(&t) {
                    Ty::Record(r) => {
                        let fields = &self.records[&r];
                        match fields.iter().position(|(n, _)| n == f) {
                            Some(i) => {
                                let ft = fields[i].1.clone();
                                self.emit(Op::FieldGet(self.n16(i, line)?), line);
                                Ok(ft)
                            }
                            None => self.err(line, format!("record `{r}` has no field `{f}`")),
                        }
                    }
                    Ty::App(r, args) if self.gtypes.get(&r).is_some_and(|g| !g.is_enum) => {
                        let fields = self.app_fields(&r, &args)?;
                        match fields.iter().position(|(n, _)| n == f) {
                            Some(i) => {
                                self.emit(Op::FieldGet(self.n16(i, line)?), line);
                                Ok(fields[i].1.clone().unwrap_or(Ty::Unit))
                            }
                            None => self.err(line, format!("record `{r}` has no field `{f}`")),
                        }
                    }
                    Ty::Var(_) => self.err(line, format!("cannot infer the record type for `.{f}`; add a type annotation")),
                    Ty::Param(p) => self.err(line, format!("`.{f}` on a value of type parameter `{p}`: generic code cannot look inside its type parameters; take a function parameter such as `get: fn({p}) -> T`")),
                    t => self.err(line, format!("`{t}` has no fields")),
                }
            }
            ExprKind::TupleIdx(obj, i) => {
                let t = self.expr(obj)?;
                match self.prune(&t) {
                    Ty::Tuple(ts) if (*i as usize) < ts.len() => {
                        self.emit(Op::TupleGet(*i), line);
                        Ok(ts[*i as usize].clone())
                    }
                    t => self.err(line, format!("`{t}` has no element .{i}")),
                }
            }
            ExprKind::Index(obj, idx) => {
                let t = self.expr(obj)?;
                let elem = self.fresh();
                self.unify(&Ty::List(Box::new(elem.clone())), &t, line, "indexing")?;
                let it = self.expr(idx)?;
                self.unify(&Ty::Int, &it, line, "list index")?;
                self.emit(Op::Index, line);
                Ok(elem)
            }
            ExprKind::Binary(op, l, r) => self.binary(*op, l, r, line),
            ExprKind::Neg(a) => {
                let t = self.expr(a)?;
                match self.prune(&t) {
                    Ty::Int | Ty::Dur => {
                        self.emit(Op::Neg, line);
                        Ok(t)
                    }
                    t => self.err(line, format!("cannot negate `{t}`")),
                }
            }
            ExprKind::Not(a) => {
                let t = self.expr(a)?;
                self.unify(&Ty::Bool, &t, line, "`!` operand")?;
                self.emit(Op::Not, line);
                Ok(Ty::Bool)
            }
            ExprKind::If { cond, then, els } => {
                let jfs = self.cond_false(cond, line, "if condition")?;
                let tt = self.block(then)?;
                match els {
                    Some(els) => {
                        let jend = self.emit(Op::Jump(0), line);
                        let l = self.here();
                        for j in &jfs {
                            self.patch(*j, l);
                        }
                        let et = self.expr(els)?;
                        let end = self.here();
                        self.patch(jend, end);
                        self.join(&tt, &et, line, "if/else branches")
                    }
                    None => {
                        self.emit(Op::Pop, line);
                        let jend = self.emit(Op::Jump(0), line);
                        let l = self.here();
                        for j in &jfs {
                            self.patch(*j, l);
                        }
                        let end = self.here();
                        self.patch(jend, end);
                        self.emit(Op::Unit, line);
                        Ok(Ty::Unit)
                    }
                }
            }
            ExprKind::Match { scrut, arms } => self.matche(scrut, arms, line),
            ExprKind::Block(b) => self.block(b),
            ExprKind::List(es) => {
                let elem = self.fresh();
                for x in es {
                    let t = self.expr(x)?;
                    self.unify(&elem, &t, x.line, "list element")?;
                }
                self.emit(Op::MakeList(self.n16(es.len(), line)?), line);
                let elem = self.embed(elem);
                Ok(Ty::List(Box::new(elem)))
            }
            ExprKind::Tuple(es) => {
                let mut ts = Vec::new();
                for x in es {
                    ts.push(self.expr(x)?);
                }
                self.emit(Op::MakeTuple(self.n16(es.len(), line)?), line);
                let ts = ts.into_iter().map(|t| self.embed(t)).collect();
                Ok(Ty::Tuple(ts))
            }
            ExprKind::Record { name, fields } if self.gtypes.get(name).is_some_and(|g| !g.is_enum) => {
                let g = self.gtypes[name].clone();
                let vars: Vec<Ty> = g.tparams.iter().map(|_| self.fresh()).collect();
                let decl = self.app_fields(name, &vars)?;
                for (f, _) in fields {
                    if !decl.iter().any(|(n, _)| n == f) {
                        return self.err(line, format!("record `{name}` has no field `{f}`"));
                    }
                    if fields.iter().filter(|(n, _)| n == f).count() > 1 {
                        return self.err(line, format!("field `{f}` given twice"));
                    }
                }
                for (f, ft) in &decl {
                    let Some((_, v)) = fields.iter().find(|(n, _)| n == f) else {
                        return self.err(line, format!("missing field `{f}` in `{name}`"));
                    };
                    let ft = ft.clone().unwrap_or(Ty::Unit);
                    let t = self.expr_with(v, Some(&ft))?;
                    self.unify(&ft, &t, v.line, &format!("field `{f}`"))?;
                }
                self.emit(Op::MakeRecord(self.n16(decl.len(), line)?), line);
                let t = Ty::App(name.clone(), vars);
                self.check_app(&t, line)?;
                Ok(t)
            }
            ExprKind::Record { name, fields } => {
                let Some(decl) = self.records.get(name).cloned() else {
                    return self.err(line, format!("unknown record type `{name}`"));
                };
                for (f, _) in fields {
                    if !decl.iter().any(|(n, _)| n == f) {
                        return self.err(line, format!("record `{name}` has no field `{f}`"));
                    }
                    if fields.iter().filter(|(n, _)| n == f).count() > 1 {
                        return self.err(line, format!("field `{f}` given twice"));
                    }
                }
                for (f, ft) in &decl {
                    let Some((_, v)) = fields.iter().find(|(n, _)| n == f) else {
                        return self.err(line, format!("missing field `{f}` in `{name}`"));
                    };
                    let t = self.expr(v)?;
                    self.unify(ft, &t, v.line, &format!("field `{f}`"))?;
                }
                self.emit(Op::MakeRecord(self.n16(decl.len(), line)?), line);
                Ok(Ty::Record(name.clone()))
            }
            ExprKind::Try(inner) => {
                let t = self.expr(inner)?;
                let tmp = self.temp_typed(t.clone());
                self.emit(Op::StoreLocal(tmp), line);
                let ret = self.ctx.last().unwrap().ret.clone();
                let (fail_tag, ok_t) = match self.prune(&t) {
                    Ty::Result(a, b) => {
                        let any = self.fresh();
                        self.unify(&ret, &Ty::Result(Box::new(any), b.clone()), line, "`?` needs the enclosing function to return Result with the same error type")?;
                        (1u16, *a)
                    }
                    Ty::Option(a) => {
                        let any = self.fresh();
                        self.unify(&ret, &Ty::Option(Box::new(any)), line, "`?` on Option needs the enclosing function to return Option")?;
                        (0u16, *a)
                    }
                    t => return self.err(line, format!("`?` applies to Result or Option, not `{t}`")),
                };
                self.emit(Op::LoadLocal(tmp), line);
                self.emit(Op::TagIs(fail_tag), line);
                let jf = self.emit(Op::JumpIfFalse(0), line);
                self.emit(Op::LoadLocal(tmp), line);
                self.emit(Op::Ret, line);
                let ok = self.here();
                self.patch(jf, ok);
                self.emit(Op::LoadLocal(tmp), line);
                self.emit(Op::Payload, line);
                Ok(ok_t)
            }
            ExprKind::Parallel(es) => {
                if es.is_empty() {
                    return self.err(line, "empty `parallel` block");
                }
                let mut ts = Vec::new();
                for x in es {
                    ts.push(self.spawn_lifted(LiftBody::Expr(x), x.line)?);
                }
                self.emit(Op::AwaitAll(self.n16(es.len(), line)?), line);
                let ts = ts.into_iter().map(|t| self.embed(t)).collect();
                Ok(Ty::Tuple(ts))
            }
            ExprKind::Race(es) => {
                if es.is_empty() {
                    return self.err(line, "empty `race` block");
                }
                self.hazard(line, "`race`", "its winner depends on timing, so a resume can take another branch");
                let t = self.fresh();
                for x in es {
                    let bt = self.spawn_lifted(LiftBody::Expr(x), x.line)?;
                    self.unify(&t, &bt, x.line, "race branches")?;
                }
                self.emit(Op::Race(self.n16(es.len(), line)?), line);
                Ok(t)
            }
            ExprKind::Timeout { dur, body } => {
                self.hazard(line, "`timeout`", "its outcome depends on timing, so a resume can take another branch");
                let t = self.spawn_lifted(LiftBody::Block(body), line)?;
                let dt = self.expr(dur)?;
                self.unify(&Ty::Dur, &dt, line, "timeout duration")?;
                self.emit(Op::AwaitTimeout, line);
                let t = self.embed(t);
                Ok(Ty::Option(Box::new(t)))
            }
            ExprKind::Retry { attempts, backoff, body } => {
                let at = self.expr(attempts)?;
                self.unify(&Ty::Int, &at, line, "retry attempts")?;
                self.push_scope();
                let a = self.temp();
                self.emit(Op::StoreLocal(a), line);
                let i = self.temp();
                let zero = self.konst(Const::Int(0));
                let one = self.konst(Const::Int(1));
                self.emit(Op::Const(zero), line);
                self.emit(Op::StoreLocal(i), line);
                let (fidx, caps, t) = self.lift(LiftBody::Block(body), line)?;
                self.cx().replay.edges.push((fidx, line));
                let (ok, er) = (self.fresh(), self.fresh());
                self.unify(&Ty::Result(Box::new(ok), Box::new(er)), &t, line, "a `retry` body must produce a Result")?;
                let r = self.temp();
                let top = self.here();
                for s in &caps {
                    self.emit(Op::LoadLocal(*s), line);
                }
                self.emit(Op::Call(fidx, self.n16(caps.len(), line)?), line);
                self.emit(Op::StoreLocal(r), line);
                self.emit(Op::LoadLocal(i), line);
                self.emit(Op::Const(one), line);
                self.emit(Op::Add, line);
                self.emit(Op::StoreLocal(i), line);
                self.emit(Op::LoadLocal(r), line);
                self.emit(Op::TagIs(0), line);
                let j_ok = self.emit(Op::JumpIfTrue(0), line);
                self.emit(Op::LoadLocal(i), line);
                self.emit(Op::LoadLocal(a), line);
                self.emit(Op::Lt, line);
                let j_out = self.emit(Op::JumpIfFalse(0), line);
                if self.meter_retries {
                    // Another attempt follows: count it against `max_retries`.
                    self.emit(Op::RetryTick, line);
                } else {
                    self.uncounted_retries = true;
                }
                if let Some(b) = backoff {
                    let bt = self.expr(b)?;
                    self.unify(&Ty::Dur, &bt, line, "retry backoff")?;
                    self.emit(Op::Builtin(Builtin::Sleep, 1), line);
                    self.emit(Op::Pop, line);
                }
                self.emit(Op::Jump(top as u32), line);
                let done = self.here();
                self.patch(j_ok, done);
                self.patch(j_out, done);
                self.emit(Op::LoadLocal(r), line);
                self.pop_scope();
                Ok(t)
            }
            ExprKind::Spawn(inner) => {
                let t = self.spawn_lifted(LiftBody::Expr(inner), line)?;
                let t = self.embed(t);
                Ok(Ty::Task(Box::new(t)))
            }
            ExprKind::Await(inner) => {
                let t = self.expr(inner)?;
                let v = self.fresh();
                self.unify(&Ty::Task(Box::new(v.clone())), &t, line, "`await` operand")?;
                self.emit(Op::Await, line);
                Ok(v)
            }
            ExprKind::Checkpoint { name, body } => self.checkpoint(name, body, line),
        }
    }

    /// `checkpoint "name" { body }`: the body is lifted like a `retry` body
    /// (own scope, captures by value) and bracketed by the journal ops:
    ///
    /// ```text
    /// Const(name); CkptEnter(f); JumpIfTrue(end); <captures>; Call(f); CkptLeave(f); end:
    /// ```
    fn checkpoint(&mut self, name: &str, body: &Block, line: u32) -> CResult<Ty> {
        if self.ctx[0].kind == FnKind::Fn {
            let f = self.ctx[0].name.clone();
            return self.err(line, format!("`checkpoint` is not allowed in pure `fn {f}`; make it a `task`"));
        }
        if self.ctx.iter().any(|c| c.closure) {
            return self.err(line, format!("`checkpoint \"{name}\"` is not allowed inside a closure: a closure can run anywhere, so its step key would depend on the caller; move the step into a `task` and call it"));
        }
        let ok = !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
        if !ok {
            return self.err(line, format!("checkpoint name `{name}` must be 1-64 characters from A-Z a-z 0-9 _ - ."));
        }
        let (fidx, caps, t) = self.lift(LiftBody::Block(body), line)?;
        let rt = self.prune(&t);
        if rt.contains_secret() {
            return self.err(line, format!("checkpoint `{name}` cannot return a secret (`{rt}`): journals are stored in clear; fetch the secret again after the checkpoint"));
        }
        if rt.contains_task() {
            return self.err(line, format!("checkpoint `{name}` cannot return a task handle (`{rt}`); await it inside the checkpoint"));
        }
        if rt.contains_fn() {
            return self.err(line, format!("checkpoint `{name}` cannot return a function value (`{rt}`): journals hold plain data and a closure may capture a secret; return the data and build the closure after the checkpoint"));
        }
        let k = self.konst(Const::Str(name.to_string()));
        self.emit(Op::Const(k), line);
        self.emit(Op::CkptEnter(fidx), line);
        let j = self.emit(Op::JumpIfTrue(0), line);
        for s in &caps {
            self.emit(Op::LoadLocal(*s), line);
        }
        self.emit(Op::Call(fidx, self.n16(caps.len(), line)?), line);
        self.emit(Op::CkptLeave(fidx), line);
        let end = self.here();
        self.patch(j, end);
        self.cx().replay.has_ckpt = true;
        let file = self.file.clone();
        self.ckpts.push((fidx, file, line, name.to_string()));
        Ok(t)
    }

    /// Closure conversion (defunctionalization). Every function type `F` of
    /// the program becomes an enum whose variants are the closures and
    /// function references of type `F` (payload: the captured values as a
    /// tuple), and a dispatch function `$apply[F](f, args..)` that matches on
    /// the variant and calls the closure's lifted body with captures and
    /// arguments. Calls of function values become calls of the dispatch
    /// function. The IR therefore has no function values, every call target
    /// is static (the verifier keeps proving effects), and the VM, Cranelift
    /// and every other backend run closures without support of their own.
    fn closures_finalize(&mut self) -> CResult<()> {
        let mut order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, (Ty, Vec<usize>)> = HashMap::new();
        for (i, l) in self.lambdas.iter().enumerate() {
            let t = close(&self.subst, &l.ty);
            let k = t.to_string();
            groups.entry(k.clone()).or_insert_with(|| {
                order.push(k.clone());
                (t, vec![])
            }).1.push(i);
        }
        for (_, _, f) in &self.fixups {
            if let Fix::Apply(t) = f {
                let t = close(&self.subst, t);
                let k = t.to_string();
                groups.entry(k.clone()).or_insert_with(|| {
                    order.push(k.clone());
                    (t, vec![])
                });
            }
        }
        let resolved = |r: usize, reqs: &[InstReq]| -> u32 { reqs[r].resolved.expect("generic instances are resolved before closures") };
        let targets: Vec<u32> = self.lambdas.iter().map(|l| match l.target {
            Target::Fn(i) => i,
            Target::Inst(r) => resolved(r, &self.inst_reqs),
        }).collect();
        let mut tag_of = vec![0u16; self.lambdas.len()];
        let mut apply: HashMap<String, u32> = HashMap::new();
        for k in &order {
            let (t, members) = groups[k].clone();
            let Ty::Fn(ps, r, effs) = &t else { unreachable!("closure groups have function types") };
            if members.len() > u16::MAX as usize {
                return Err(Diag { file: self.file.clone(), line: 0, col: 0, msg: format!("too many closures of type `{k}`") });
            }
            let mut variants = Vec::new();
            for (j, &m) in members.iter().enumerate() {
                tag_of[m] = j as u16;
                let target = targets[m];
                let f = self.out[target as usize].as_ref().expect("closure target compiled");
                let nc = self.lambdas[m].ncaps as usize;
                let payload = (nc > 0).then(|| Ty::Tuple(f.params[..nc].iter().map(|p| close(&self.subst, &p.1)).collect()));
                variants.push((f.name.clone(), payload));
            }
            self.enums.insert(k.clone(), variants);
            self.enum_order.push(k.clone());
            let most = members.iter().map(|&m| self.lambdas[m].ncaps as usize).max().unwrap_or(0);
            // Slots of `$apply` and arguments of the calls it makes.
            self.n16(1 + ps.len() + most, 0)?;
            let p = ps.len() as u16;
            let mut code = Vec::new();
            if members.is_empty() {
                let c = self.konst(Const::Str(format!("internal: no closure of type `{k}` exists")));
                code.push(Op::Const(c));
                code.push(Op::Trap);
            }
            for (j, &m) in members.iter().enumerate() {
                let jf = if j + 1 < members.len() {
                    code.push(Op::LoadLocal(0));
                    code.push(Op::TagIs(j as u16));
                    code.push(Op::JumpIfFalse(0));
                    Some(code.len() - 1)
                } else {
                    None
                };
                let nc = self.lambdas[m].ncaps;
                if nc > 0 {
                    code.push(Op::LoadLocal(0));
                    code.push(Op::Payload);
                    code.push(Op::SplitTuple(nc));
                }
                for a in 0..p {
                    code.push(Op::LoadLocal(1 + a));
                }
                code.push(Op::Call(targets[m], nc + p));
                code.push(Op::Ret);
                if let Some(jf) = jf {
                    code[jf] = Op::JumpIfFalse(code.len() as u32);
                }
            }
            let idx = self.out.len() as u32;
            let name = format!("$apply[{k}]");
            let mut params = vec![("f".to_string(), t.clone())];
            params.extend(ps.iter().enumerate().map(|(i, t)| (format!("a{i}"), t.clone())));
            self.replay.insert(idx, Replay { edges: members.iter().map(|&m| (targets[m], 0)).collect(), file: self.file.clone(), name: name.clone(), ..Replay::default() });
            let lines = vec![0; code.len()];
            self.out.push(Some(ir::Function {
                name,
                kind: FnKind::Lifted,
                params,
                ret: (**r).clone(),
                locals: 1 + p,
                code,
                lines,
                effects: effs.clone(),
                budget: None,
                slot_tags: vec![],
                slot_seal: 0,
            }));
            apply.insert(k.clone(), idx);
        }
        for (fi, pc, fix) in std::mem::take(&mut self.fixups) {
            let f = self.out[fi as usize].as_mut().expect("patched function compiled");
            f.code[pc] = match (fix, f.code[pc]) {
                (Fix::Lambda(id), Op::MakeVariant(_, has)) => Op::MakeVariant(tag_of[id], has),
                (Fix::Apply(t), Op::Call(_, argc)) => Op::Call(apply[&close(&self.subst, &t).to_string()], argc),
                (Fix::Inst(r), Op::Call(_, argc)) => Op::Call(resolved(r, &self.inst_reqs), argc),
                (_, op) => unreachable!("fixup on unexpected op {op:?}"),
            };
        }
        for info in self.replay.values_mut() {
            for (r, line) in std::mem::take(&mut info.inst_edges) {
                info.edges.push((resolved(r, &self.inst_reqs), line));
            }
            for (t, line) in std::mem::take(&mut info.fn_edges) {
                info.edges.push((apply[&close(&self.subst, &t).to_string()], line));
            }
        }
        Ok(())
    }

    /// The IR form of a checked type: generic instances become nominal
    /// records/enums (`Box<Int>`, created on first use), function types the
    /// closure enum of `closures_finalize`, open variables `Unit`.
    fn lower_ty(&mut self, t: &Ty) -> Ty {
        let t = close(&self.subst, t);
        self.lower_closed(&t)
    }

    fn lower_closed(&mut self, t: &Ty) -> Ty {
        match t {
            Ty::App(n, args) => {
                let low: Vec<Ty> = args.iter().map(|a| self.lower_closed(a)).collect();
                let name = format!("{n}<{}>", low.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", "));
                let is_enum = self.gtypes[n].is_enum;
                let known = if is_enum { self.enums.contains_key(&name) } else { self.records.contains_key(&name) };
                if !known {
                    // Register first: an instance may refer to itself.
                    let fields = self.app_fields(n, args).unwrap_or_default();
                    if is_enum {
                        self.enums.insert(name.clone(), vec![]);
                        self.enum_order.push(name.clone());
                        let vs = fields.into_iter().map(|(v, t)| (v, t.map(|t| self.lower_closed(&t)))).collect();
                        self.enums.insert(name.clone(), vs);
                    } else {
                        self.records.insert(name.clone(), vec![]);
                        self.record_order.push(name.clone());
                        let fs = fields.into_iter().map(|(f, t)| (f, self.lower_closed(&t.unwrap_or(Ty::Unit)))).collect();
                        self.records.insert(name.clone(), fs);
                    }
                }
                if is_enum { Ty::Enum(name) } else { Ty::Record(name) }
            }
            Ty::Fn(..) => {
                let k = t.to_string();
                if !self.enums.contains_key(&k) {
                    self.enums.insert(k.clone(), vec![]);
                    self.enum_order.push(k.clone());
                }
                Ty::Enum(k)
            }
            Ty::List(a) => Ty::List(Box::new(self.lower_closed(a))),
            Ty::Map(a) => Ty::Map(Box::new(self.lower_closed(a))),
            Ty::Option(a) => Ty::Option(Box::new(self.lower_closed(a))),
            Ty::Task(a) => Ty::Task(Box::new(self.lower_closed(a))),
            Ty::Secret(a) => Ty::Secret(Box::new(self.lower_closed(a))),
            Ty::Result(a, b) => Ty::Result(Box::new(self.lower_closed(a)), Box::new(self.lower_closed(b))),
            Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(|t| self.lower_closed(t)).collect()),
            Ty::Param(_) | Ty::Var(_) => Ty::Unit,
            t => t.clone(),
        }
    }

    /// Record something that must not run in replayed code of a durable function.
    fn hazard(&mut self, line: u32, what: &str, why: &'static str) {
        self.cx().replay.hazards.push((line, what.to_string(), why));
    }

    /// Replay safety (SPEC §11.1). A function is *durable* when its replayed
    /// code (everything outside checkpoint bodies) reaches a checkpoint,
    /// directly or through calls and concurrent blocks. Replayed code runs
    /// again on every resume, so in durable functions, and in everything they
    /// call from replayed code, it must not contain host calls (except
    /// `secret` externs, whose opaque values cannot steer control flow),
    /// `now_ms`, `sleep`, `race`, `timeout` or `await_any`.
    fn replay_check(&self) -> Vec<Diag> {
        let mut durable: HashSet<u32> = self.replay.iter().filter(|(_, r)| r.has_ckpt).map(|(i, _)| *i).collect();
        loop {
            let more: Vec<u32> = self.replay.iter().filter(|(i, r)| !durable.contains(i) && r.edges.iter().any(|(g, _)| durable.contains(g))).map(|(i, _)| *i).collect();
            if more.is_empty() {
                break;
            }
            durable.extend(more);
        }
        // Everything replayed code of a durable function reaches, with the
        // durable function it is reached from (for the message).
        let mut root: HashMap<u32, u32> = durable.iter().map(|d| (*d, *d)).collect();
        let mut order: Vec<u32> = durable.iter().copied().collect();
        order.sort();
        let mut queue = order.clone();
        while let Some(f) = queue.pop() {
            let r = root[&f];
            if let Some(info) = self.replay.get(&f) {
                for (g, _) in &info.edges {
                    if !root.contains_key(g) {
                        root.insert(*g, r);
                        queue.push(*g);
                    }
                }
            }
        }
        let base = |n: &str| n.split('$').next().unwrap_or(n).to_string();
        let mut fs: Vec<(&u32, &u32)> = root.iter().collect();
        fs.sort();
        let mut out = Vec::new();
        for (f, r) in fs {
            let Some(info) = self.replay.get(f) else { continue };
            let durable_name = base(&self.replay[r].name);
            for (line, what, why) in &info.hazards {
                // A concurrent block of the durable function itself reads as that function.
                let msg = if durable.contains(f) || base(&info.name) == durable_name {
                    format!("{what} in durable `{durable_name}` is not replay-safe: {why} on resume; move it into a `checkpoint` block")
                } else {
                    format!(
                        "{what} in `{}` is not replay-safe: durable `{durable_name}` calls it outside a checkpoint, and {why} on resume; move the call into a `checkpoint` block",
                        base(&info.name)
                    )
                };
                out.push(Diag { file: info.file.clone(), line: *line, col: 0, msg });
            }
        }
        out.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
        out.dedup_by(|a, b| a.file == b.file && a.line == b.line && a.msg == b.msg);
        out
    }

    /// Checkpoint types settle only after inference: check them once more.
    fn ckpt_types_check(&self) -> Vec<Diag> {
        let mut out = Vec::new();
        for (f, file, line, name) in &self.ckpts {
            let Some(Some(func)) = self.out.get(*f as usize) else { continue };
            let t = close(&self.subst, &func.ret);
            if t.contains_secret() || t.contains_task() || t.contains_fn() {
                out.push(Diag { file: file.clone(), line: *line, col: 0, msg: format!("checkpoint `{name}` cannot return `{t}`: journals hold plain data, never secrets, task handles or function values") });
            }
        }
        out
    }

    /// `+`, comparisons and the like on a secret would reveal it.
    fn no_secret_operand(&self, op: BinOp, t: &Ty, line: u32) -> CResult<()> {
        let t = self.prune(t);
        if t.contains_fn() {
            return self.err(line, format!("operator {op:?} cannot use function values (`{t}`): functions have no order or equality, and a closure may capture a secret"));
        }
        if let Ty::Param(p) = &t {
            let need = match op {
                BinOp::Eq | BinOp::Ne => Some("Eq"),
                BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => Some("Ord"),
                _ => None,
            };
            if let Some(b) = need {
                if self.param_has(p, b) {
                    return Ok(());
                }
                return self.err(line, format!("operator {op:?} needs the bound `{b}` on type parameter `{p}`; declare `<{p}: {b}>` or take a function parameter such as `cmp: fn({p}, {p}) -> Bool`"));
            }
            return self.err(line, format!("operator {op:?} is not defined for type parameter `{p}`: generic code cannot inspect its type parameters; take a function parameter such as `f: fn({p}, {p}) -> {p}`"));
        }
        if !t.contains_secret() {
            return Ok(());
        }
        match op {
            BinOp::Add => self.err(line, format!("`+` cannot use a secret (`{t}`): concatenation would reveal it; pass the secret to a tool parameter declared `Secret<T>`")),
            _ => self.err(line, format!("operator {op:?} cannot compare secrets (`{t}`): the result would leak information about the secret")),
        }
    }

    fn binary(&mut self, op: BinOp, l: &Expr, r: &Expr, line: u32) -> CResult<Ty> {
        if matches!(op, BinOp::And | BinOp::Or) {
            let lt = self.expr(l)?;
            self.unify(&Ty::Bool, &lt, line, "logical operand")?;
            let j = if op == BinOp::And { self.emit(Op::JumpIfFalse(0), line) } else { self.emit(Op::JumpIfTrue(0), line) };
            let rt = self.expr(r)?;
            self.unify(&Ty::Bool, &rt, line, "logical operand")?;
            let jend = self.emit(Op::Jump(0), line);
            let short = self.here();
            self.patch(j, short);
            let k = self.konst(Const::Bool(op == BinOp::Or));
            self.emit(Op::Const(k), line);
            let end = self.here();
            self.patch(jend, end);
            return Ok(Ty::Bool);
        }
        // `a + b + c` over strings: push every operand, then one ConcatN.
        if op == BinOp::Add {
            let mut parts = Vec::new();
            flatten_add(l, &mut parts);
            flatten_add(r, &mut parts);
            if parts.len() > 2 {
                let first = self.expr(parts[0])?;
                self.no_secret_operand(op, &first, line)?;
                if self.prune(&first) == Ty::Str {
                    for p in &parts[1..] {
                        let t = self.expr(p)?;
                        self.no_secret_operand(op, &t, line)?;
                        self.unify(&Ty::Str, &t, line, "string concatenation")?;
                    }
                    self.emit(Op::ConcatN(self.n16(parts.len(), line)?), line);
                    return Ok(Ty::Str);
                }
                // Not a string chain: fold left-to-right like the generic path.
                let mut acc = first;
                for p in &parts[1..] {
                    let t = self.expr(p)?;
                    self.no_secret_operand(op, &t, line)?;
                    self.unify(&acc, &t, line, "operands")?;
                    let pt = self.prune(&acc);
                    if !matches!(pt, Ty::Int | Ty::Dur) {
                        return self.err(line, format!("operator Add is not defined for `{pt}`"));
                    }
                    self.emit(Op::Add, line);
                    acc = pt;
                }
                return Ok(acc);
            }
        }
        let lt = self.expr(l)?;
        self.no_secret_operand(op, &lt, line)?;
        let rt = self.expr(r)?;
        self.no_secret_operand(op, &rt, line)?;
        self.unify(&lt, &rt, line, "operands")?;
        let t = self.prune(&lt);
        let (code, ok, res) = match op {
            BinOp::Add => (Op::Add, matches!(t, Ty::Int | Ty::Dur | Ty::Str), t.clone()),
            BinOp::Sub => (Op::Sub, matches!(t, Ty::Int | Ty::Dur), t.clone()),
            BinOp::Mul => (Op::Mul, t == Ty::Int, t.clone()),
            BinOp::Div => (Op::Div, t == Ty::Int, t.clone()),
            BinOp::Mod => (Op::Mod, t == Ty::Int, t.clone()),
            BinOp::Eq => (Op::Eq, !matches!(t, Ty::Task(_)) && (!self.has_param(&t) || self.satisfies(&t, "Eq")), Ty::Bool),
            BinOp::Ne => (Op::Ne, !matches!(t, Ty::Task(_)) && (!self.has_param(&t) || self.satisfies(&t, "Eq")), Ty::Bool),
            BinOp::Lt => (Op::Lt, matches!(t, Ty::Int | Ty::Dur | Ty::Str) || self.satisfies_param(&t, "Ord"), Ty::Bool),
            BinOp::Le => (Op::Le, matches!(t, Ty::Int | Ty::Dur | Ty::Str) || self.satisfies_param(&t, "Ord"), Ty::Bool),
            BinOp::Gt => (Op::Gt, matches!(t, Ty::Int | Ty::Dur | Ty::Str) || self.satisfies_param(&t, "Ord"), Ty::Bool),
            BinOp::Ge => (Op::Ge, matches!(t, Ty::Int | Ty::Dur | Ty::Str) || self.satisfies_param(&t, "Ord"), Ty::Bool),
            BinOp::And | BinOp::Or => unreachable!(),
        };
        if !ok {
            if self.has_param(&t) {
                return self.err(line, format!("operator {op:?} is not defined for `{t}`: generic code cannot inspect values of a type parameter; take a function parameter that does it"));
            }
            return self.err(line, format!("operator {:?} is not defined for `{t}`", op));
        }
        self.emit(code, line);
        Ok(res)
    }

    /// Does rigid type parameter `p` carry bound `b`? `Ord` implies `Eq`.
    fn param_has(&self, p: &str, b: &str) -> bool {
        self.pbounds.get(p).is_some_and(|bs| bs.iter().any(|x| x == b || (b == "Eq" && x == "Ord")))
    }

    /// `t` is a rigid type parameter with bound `b`.
    fn satisfies_param(&self, t: &Ty, b: &str) -> bool {
        matches!(self.prune(t), Ty::Param(p) if self.param_has(&p, b))
    }

    /// Does type `t` meet bound `b`? Unsettled variables pass: the instance
    /// is checked again with its concrete type arguments.
    fn satisfies(&self, t: &Ty, b: &str) -> bool {
        let t = self.prune(t);
        if let Ty::Param(p) = &t {
            return self.param_has(p, b);
        }
        if matches!(t, Ty::Var(_)) {
            return true;
        }
        let inner = |t: &Ty| self.satisfies(t, b);
        match b {
            "Ord" => matches!(t, Ty::Int | Ty::Dur | Ty::Str | Ty::Never),
            // Equality and text are structural: no secrets, no function
            // values; equality also no task handles.
            _ => {
                if t.contains_secret() || t.contains_fn() || (b == "Eq" && t.contains_task()) {
                    return false;
                }
                match &t {
                    Ty::List(a) | Ty::Map(a) | Ty::Option(a) | Ty::Task(a) => inner(a),
                    Ty::Result(x, y) => inner(x) && inner(y),
                    Ty::Tuple(ts) | Ty::App(_, ts) => ts.iter().all(inner),
                    _ => true,
                }
            }
        }
    }

    /// Check the type arguments of a call of generic `name` against its bounds.
    fn check_bounds(&self, name: &str, targs: &[Ty], line: u32) -> CResult<()> {
        let Some(g) = self.gfuncs.get(name) else { return Ok(()) };
        for ((tp, bs), t) in g.decl.tparams.iter().zip(&g.decl.bounds).zip(targs) {
            for b in bs {
                if !self.satisfies(t, b) {
                    let t = self.prune(t);
                    // Name only what is actually wrong with this type, so the
                    // diagnostic code matches it (secret-leak vs. generic).
                    let why = if b == "Ord" {
                        "only `Int`, `Dur` and `Str` are ordered"
                    } else if t.contains_secret() {
                        "a secret cannot be compared or turned into text"
                    } else if t.contains_fn() {
                        "function values have no equality and no text form"
                    } else {
                        "task handles cannot be compared"
                    };
                    let fix = if let Ty::Param(p) = &t { format!("; add the bound to `{p}`: `<{p}: {b}>`") } else { format!("; call `{name}` with a type that meets `{b}`") };
                    return self.err(line, format!("type argument `{t}` of `{name}` does not meet the bound `{tp}: {b}`: {why}{fix}"));
                }
            }
        }
        Ok(())
    }

    fn has_param(&self, t: &Ty) -> bool {
        match self.prune(t) {
            Ty::Param(_) => true,
            Ty::List(a) | Ty::Map(a) | Ty::Option(a) | Ty::Task(a) | Ty::Secret(a) => self.has_param(&a),
            Ty::Result(a, b) => self.has_param(&a) || self.has_param(&b),
            Ty::Tuple(ts) | Ty::App(_, ts) => ts.iter().any(|t| self.has_param(t)),
            Ty::Fn(ps, r, _) => ps.iter().any(|t| self.has_param(t)) || self.has_param(&r),
            _ => false,
        }
    }

    /// Field (or variant payload) types of a generic record/enum instance.
    fn app_fields(&self, name: &str, args: &[Ty]) -> CResult<Vec<(String, Option<Ty>)>> {
        let g = &self.gtypes[name];
        let env: HashMap<String, Ty> = g.tparams.iter().cloned().zip(args.iter().cloned()).collect();
        g.fields.iter().map(|(f, te)| Ok((f.clone(), te.as_ref().map(|t| self.texpr_in(t, &env)).transpose()?))).collect()
    }

    /// `budget(limits) { body }`: the body runs as its own fiber in a new
    /// budget scope nested in the current ones (SPEC §8.1).
    fn budget_scope(&mut self, limits: &[(String, Expr)], body: &Block, line: u32) -> CResult<Ty> {
        let b = self.budget_limits(limits, false)?;
        if b == ir::Budget::default() {
            return self.err(line, format!("a `budget(..)` scope needs at least one limit ({BUDGET_KEYS})"));
        }
        self.check_narrowing(&b, line)?;
        if b.timeout_ms.is_some() {
            self.hazard(line, "`budget(timeout: ..)`", "its outcome depends on timing, so a resume can take another branch");
        }
        self.budget_stack.push((b.clone(), line));
        let r = self.lift(LiftBody::Block(body), line);
        self.budget_stack.pop();
        let (fidx, caps, t) = r?;
        if let Some(Some(f)) = self.out.get_mut(fidx as usize) {
            f.budget = Some(b);
        }
        self.cx().replay.edges.push((fidx, line));
        for s in &caps {
            self.emit(Op::LoadLocal(*s), line);
        }
        self.emit(Op::BudgetSpawn(fidx, self.n16(caps.len(), line)?), line);
        self.emit(Op::BudgetAwait, line);
        let t = self.embed(t);
        Ok(Ty::Result(Box::new(t), Box::new(Ty::Enum("BudgetError".into()))))
    }

    /// The enum type (a fresh instance for generic enums), tag and payload
    /// type of `Enum.Variant`.
    fn variant_of(&mut self, path: &[String], line: u32) -> CResult<(Ty, u16, Option<Ty>)> {
        let [en, vn] = path else {
            return self.err(line, format!("unknown name `{}`", path.join(".")));
        };
        if let Some(g) = self.gtypes.get(en).filter(|g| g.is_enum).cloned() {
            let Some(i) = g.fields.iter().position(|(n, _)| n == vn) else {
                return self.err(line, format!("enum `{en}` has no variant `{vn}`"));
            };
            let vars: Vec<Ty> = g.tparams.iter().map(|_| self.fresh()).collect();
            let payload = self.app_fields(en, &vars)?[i].1.clone();
            return Ok((Ty::App(en.clone(), vars), self.n16(i, line)?, payload));
        }
        let Some(vs) = self.enums.get(en) else {
            return self.err(line, format!("unknown enum `{en}`"));
        };
        match vs.iter().position(|(n, _)| n == vn) {
            Some(i) => Ok((Ty::Enum(en.clone()), self.n16(i, line)?, vs[i].1.clone())),
            None => self.err(line, format!("enum `{en}` has no variant `{vn}`")),
        }
    }

    fn call(&mut self, path: &[String], targs: &[TypeExpr], args: &[Expr], line: u32) -> CResult<Ty> {
        if path.len() == 2 {
            if !targs.is_empty() {
                return self.err(line, format!("a variant takes no type arguments; the type of `{}` is inferred from its value", path.join(".")));
            }
            let (ety, tag, payload) = self.variant_of(path, line)?;
            let Some(pt) = payload else {
                return self.err(line, format!("variant `{}` carries no value", path.join(".")));
            };
            if args.len() != 1 {
                return self.err(line, "a variant takes exactly one value");
            }
            let t = self.expr_with(&args[0], Some(&pt))?;
            self.unify(&pt, &t, line, "variant payload")?;
            self.emit(Op::MakeVariant(tag, true), line);
            self.check_app(&ety, line)?;
            return Ok(ety);
        }
        let name = path[0].as_str();
        // A local function value called by name: `f(x)`. A local that is not
        // a function keeps calls of a declared function of the same name working.
        if let Some((slot, ty, _)) = self.lookup(name) {
            let pt = self.prune(&ty);
            let declared = self.funcs.contains_key(name) || self.gfuncs.contains_key(name) || self.externs.contains_key(name) || crate::hints::BUILTINS.contains(&name) || ["Some", "Ok", "Err"].contains(&name);
            if matches!(pt, Ty::Fn(..)) || !declared {
                if !targs.is_empty() {
                    return self.err(line, format!("`{name}` is a function value; it takes no type arguments"));
                }
                self.emit(Op::LoadLocal(slot), line);
                return self.call_value(name, &pt, args, line);
            }
        }
        if !targs.is_empty() && !self.gfuncs.contains_key(name) {
            return self.err(line, format!("`{name}` is not generic and takes no type arguments; remove `<..>`"));
        }
        if let Some(g) = self.gfuncs.get(name).cloned() {
            if !targs.is_empty() && targs.len() != g.decl.tparams.len() {
                return self.err(line, format!("`{name}` takes {} type argument(s), got {}; write `{name}<{}>(..)` or leave them out to infer them", g.decl.tparams.len(), targs.len(), g.decl.tparams.join(", ")));
            }
            let vars: Vec<Ty> = g.decl.tparams.iter().map(|_| self.fresh()).collect();
            for (v, te) in vars.iter().zip(targs) {
                let t = self.texpr(te)?;
                self.unify(v, &t, te.line(), &format!("type argument of `{name}`"))?;
            }
            let env: HashMap<String, Ty> = g.decl.tparams.iter().cloned().zip(vars.iter().cloned()).collect();
            let params: Vec<Ty> = g.params.iter().map(|t| subst_params(t, &env)).collect();
            let ret = subst_params(&g.ret, &env);
            self.check_effects(&g.effects, line, name)?;
            self.args_against(name, &params, args, line)?;
            let req = self.inst_reqs.len();
            self.inst_reqs.push(InstReq { name: name.to_string(), targs: vars, file: self.file.clone(), line, resolved: None });
            let pc = self.emit(Op::Call(u32::MAX, self.n16(args.len(), line)?), line);
            self.cx().fixups.push((pc, Fix::Inst(req)));
            self.cx().replay.inst_edges.push((req, line));
            return Ok(ret);
        }
        match name {
            "Some" | "Ok" | "Err" => {
                if args.len() != 1 {
                    return self.err(line, format!("`{name}` takes one value"));
                }
                let t = self.expr(&args[0])?;
                let t = self.embed(t);
                let (tag, ty) = match name {
                    "Some" => (1, Ty::Option(Box::new(t))),
                    "Ok" => (0, Ty::Result(Box::new(t), Box::new(self.fresh()))),
                    _ => (1, Ty::Result(Box::new(self.fresh()), Box::new(t))),
                };
                self.emit(Op::MakeVariant(tag, true), line);
                return Ok(ty);
            }
            _ => {}
        }
        if let Some(sig) = self.funcs.get(name) {
            let (idx, params, ret, effects, kind) = (sig.idx, sig.params.clone(), sig.ret.clone(), sig.effects.clone(), sig.kind);
            if kind == FuncKind::Test {
                return self.err(line, "tests cannot be called");
            }
            self.check_effects(&effects, line, name)?;
            self.args_against(name, &params, args, line)?;
            self.emit(Op::Call(idx, self.n16(args.len(), line)?), line);
            self.cx().replay.edges.push((idx, line));
            return Ok(ret);
        }
        if let Some(sig) = self.externs.get(name) {
            let (idx, params, ret, effect) = (sig.idx, sig.params.clone(), sig.ret.clone(), sig.effect.clone());
            self.check_effects(std::slice::from_ref(&effect), line, name)?;
            self.args_against(name, &params, args, line)?;
            self.emit(Op::Extern(idx, self.n16(args.len(), line)?), line);
            // Reading a secret is free of side effects and its opaque value
            // cannot steer control flow: safe to repeat on resume.
            if !effect.starts_with("secret.") {
                self.hazard(line, &format!("call of `{name}`"), "it would run again");
            }
            return Ok(ret);
        }
        self.builtin(name, args, line)
    }

    fn args_against(&mut self, name: &str, params: &[Ty], args: &[Expr], line: u32) -> CResult<()> {
        if params.len() != args.len() {
            return self.err(line, format!("`{name}` takes {} argument(s), got {}", params.len(), args.len()));
        }
        for (i, (p, a)) in params.iter().zip(args).enumerate() {
            let t = self.expr_with(a, Some(p))?;
            let (pt, at) = (self.prune(p), self.prune(&t));
            if at.contains_secret() && !pt.contains_secret() && (TEXT_SINKS.contains(&name) || !self.has_var(&pt)) {
                if TEXT_SINKS.contains(&name) {
                    return self.err(a.line, format!("`{name}` would reveal a secret (`{at}`): secret values cannot be turned into text, printed or logged"));
                }
                return self.err(a.line, format!("argument {} of `{name}` expects `{pt}`, found `{at}`: a secret can only be passed to a parameter declared `Secret<T>`", i + 1));
            }
            self.unify(p, &t, a.line, &format!("argument {} of `{name}`", i + 1))?;
        }
        Ok(())
    }

    fn has_var(&self, t: &Ty) -> bool {
        match self.prune(t) {
            Ty::Var(_) | Ty::Param(_) => true,
            Ty::List(a) | Ty::Map(a) | Ty::Option(a) | Ty::Task(a) | Ty::Secret(a) => self.has_var(&a),
            Ty::Result(a, b) => self.has_var(&a) || self.has_var(&b),
            Ty::Tuple(ts) | Ty::App(_, ts) => ts.iter().any(|t| self.has_var(t)),
            Ty::Fn(ps, r, _) => ps.iter().any(|t| self.has_var(t)) || self.has_var(&r),
            _ => false,
        }
    }

    fn builtin(&mut self, name: &str, args: &[Expr], line: u32) -> CResult<Ty> {
        // Signatures with placeholders Var(0..) instantiated fresh per call.
        let v = |i| Box::new(Ty::Var(i));
        let (b, params, ret): (Builtin, Vec<Ty>, Ty) = match name {
            "push" => (Builtin::Push, vec![Ty::List(v(0)), Ty::Var(0)], Ty::List(v(0))),
            "get" => (Builtin::Get, vec![Ty::List(v(0)), Ty::Int], Ty::Option(v(0))),
            "set" => (Builtin::Set, vec![Ty::List(v(0)), Ty::Int, Ty::Var(0)], Ty::List(v(0))),
            "remove" => (Builtin::Remove, vec![Ty::List(v(0)), Ty::Int], Ty::List(v(0))),
            "range" => (Builtin::Range, vec![Ty::Int], Ty::List(Box::new(Ty::Int))),
            "map_new" => (Builtin::MapNew, vec![], Ty::Map(v(0))),
            "map_with_capacity" => (Builtin::MapWithCapacity, vec![Ty::Int], Ty::Map(v(0))),
            "map_get" => (Builtin::MapGet, vec![Ty::Map(v(0)), Ty::Str], Ty::Option(v(0))),
            "map_set" => (Builtin::MapSet, vec![Ty::Map(v(0)), Ty::Str, Ty::Var(0)], Ty::Map(v(0))),
            "map_has" => (Builtin::MapHas, vec![Ty::Map(v(0)), Ty::Str], Ty::Bool),
            "map_keys" => (Builtin::MapKeys, vec![Ty::Map(v(0))], Ty::List(Box::new(Ty::Str))),
            "str" => (Builtin::ToStr, vec![Ty::Var(0)], Ty::Str),
            "print" => (Builtin::Print, vec![Ty::Str], Ty::Unit),
            "join" => (Builtin::Join, vec![Ty::List(Box::new(Ty::Task(v(0))))], Ty::List(v(0))),
            "await_any" => (Builtin::AwaitAny, vec![Ty::List(Box::new(Ty::Task(v(0))))], Ty::Tuple(vec![Ty::Int, Ty::Var(0)])),
            "cancel" => (Builtin::Cancel, vec![Ty::Task(v(0))], Ty::Unit),
            "sleep" => (Builtin::Sleep, vec![Ty::Dur], Ty::Unit),
            "json_str" => (Builtin::JsonStr, vec![Ty::Str], Ty::Str),
            "json_get_str" => (Builtin::JsonGetStr, vec![Ty::Str, Ty::Str], Ty::Option(Box::new(Ty::Str))),
            "now_ms" => (Builtin::NowMs, vec![], Ty::Int),
            "len" => {
                if args.len() != 1 {
                    return self.err(line, "`len` takes one argument");
                }
                let t = self.expr(&args[0])?;
                return match self.prune(&t) {
                    Ty::List(_) | Ty::Map(_) | Ty::Str => {
                        self.emit(Op::Builtin(Builtin::Len, 1), line);
                        Ok(Ty::Int)
                    }
                    t => self.err(line, format!("`len` needs a List, Map or Str, not `{t}`")),
                };
            }
            _ => return self.err(line, format!("unknown function `{name}`")),
        };
        let fresh: Vec<Ty> = (0..3).map(|_| self.fresh()).collect();
        let inst = |t: &Ty| -> Ty { instantiate(t, &fresh) };
        let params: Vec<Ty> = params.iter().map(inst).collect();
        let ret = inst(&ret);
        self.args_against(name, &params, args, line)?;
        if TEXT_SINKS.contains(&name) {
            if let Some(t) = params.iter().map(|p| self.prune(p)).find(Ty::contains_secret) {
                return self.err(line, format!("`{name}` would reveal a secret (`{t}`): secret values cannot be turned into text, printed or logged"));
            }
            if let Some(t) = params.iter().map(|p| self.prune(p)).find(Ty::contains_fn) {
                return self.err(line, format!("`{name}` cannot turn a function value into text (`{t}`): a closure may capture a secret"));
            }
            if let Some(t) = params.iter().map(|p| self.prune(p)).find(|t| self.has_param(t) && !self.satisfies(t, "Show")) {
                return self.err(line, format!("`{name}` cannot turn a value of a type parameter into text (`{t}`) without the bound `Show`; declare `<T: Show>` or take a function parameter such as `show: fn(T) -> Str`"));
            }
        }
        match b {
            Builtin::NowMs => self.hazard(line, "`now_ms()`", "it returns a different value"),
            Builtin::Sleep => self.hazard(line, "`sleep`", "it would wait again"),
            Builtin::AwaitAny => self.hazard(line, "`await_any`", "the task that finishes first depends on timing, so a resume can take another branch"),
            _ => {}
        }
        self.emit(Op::Builtin(b, self.n16(args.len(), line)?), line);
        Ok(ret)
    }

    fn matche(&mut self, scrut: &Expr, arms: &[(Pattern, Expr)], line: u32) -> CResult<Ty> {
        self.matche_mode(scrut, arms, line, false)
    }

    /// `as_stmt`: the match value is discarded, so arms leave nothing on the
    /// stack (no Unit/Pop pair per arm).
    fn matche_mode(&mut self, scrut: &Expr, arms: &[(Pattern, Expr)], line: u32, as_stmt: bool) -> CResult<Ty> {
        // A plain local variable is matched in place; anything else goes
        // through a temporary.
        let direct = match &scrut.kind {
            ExprKind::Var(n) => self.lookup(n),
            _ => None,
        };
        let (st, tmp) = match direct {
            Some((slot, ty, _)) => {
                self.types.insert(scrut as *const Expr as usize, ty.clone());
                self.push_scope();
                (ty, slot)
            }
            None => {
                let st = self.expr(scrut)?;
                self.push_scope();
                let tmp = self.temp_typed(st.clone());
                self.emit(Op::StoreLocal(tmp), line);
                (st, tmp)
            }
        };
        let st = self.prune(&st);
        let mut result = Ty::Never;
        let mut ends = Vec::new();
        let mut covered: HashSet<u16> = HashSet::new();
        let mut catch_all = false;
        let n_variants = match &st {
            Ty::Option(_) | Ty::Result(_, _) => Some(2usize),
            Ty::Enum(en) => Some(self.enums[en].len()),
            Ty::App(en, _) if self.gtypes.get(en).is_some_and(|g| g.is_enum) => Some(self.gtypes[en].fields.len()),
            Ty::Bool => Some(2),
            _ => None,
        };
        for (arm_ix, (pat, body)) in arms.iter().enumerate() {
            let last_arm = arm_ix + 1 == arms.len();
            if catch_all {
                return self.err(body.line, "unreachable match arm after a catch-all pattern");
            }
            self.push_scope();
            let mut jf = None;
            match pat {
                Pattern::Wildcard => catch_all = true,
                Pattern::Bind(n) => {
                    catch_all = true;
                    self.emit(Op::LoadLocal(tmp), line);
                    let s = self.declare_local(n, st.clone(), false);
                    self.emit(Op::StoreLocal(s), line);
                }
                Pattern::Int(_) | Pattern::Str(_) | Pattern::Bool(_) => {
                    let (k, t, tag) = match pat {
                        Pattern::Int(n) => (Const::Int(*n), Ty::Int, None),
                        Pattern::Str(s) => (Const::Str(s.clone()), Ty::Str, None),
                        Pattern::Bool(b) => (Const::Bool(*b), Ty::Bool, Some(*b as u16)),
                        _ => unreachable!(),
                    };
                    self.unify(&t, &st, line, "match pattern")?;
                    if let Some(tag) = tag {
                        covered.insert(tag);
                    }
                    self.emit(Op::LoadLocal(tmp), line);
                    let ki = self.konst(k);
                    self.emit(Op::Const(ki), line);
                    self.emit(Op::Eq, line);
                    jf = Some(self.emit(Op::JumpIfFalse(0), line));
                }
                Pattern::Variant { path, bind } => {
                    let (tag, payload) = self.pattern_variant(&st, path, line)?;
                    // The arm that completes exhaustiveness needs no test: its
                    // variant is the only one left.
                    let only_left = last_arm && !covered.contains(&tag) && n_variants.is_some_and(|n| covered.len() + 1 == n);
                    covered.insert(tag);
                    if only_left {
                        catch_all = true;
                    } else {
                        self.emit(Op::LoadLocal(tmp), line);
                        self.emit(Op::TagIs(tag), line);
                        jf = Some(self.emit(Op::JumpIfFalse(0), line));
                    }
                    match (bind, payload) {
                        (Some(b), Some(pt)) => {
                            self.emit(Op::LoadLocal(tmp), line);
                            self.emit(Op::Payload, line);
                            let s = self.declare_local(b, pt, false);
                            self.emit(Op::StoreLocal(s), line);
                        }
                        (Some(_), None) => return self.err(line, format!("`{}` carries no value to bind", path.join("."))),
                        (None, Some(_)) => return self.err(line, format!("`{}` carries a value; bind it as `{}(x)` or `{}(_)`", path.join("."), path.join("."), path.join("."))),
                        (None, None) => {}
                    }
                }
            }
            let bt = if as_stmt {
                match &body.kind {
                    ExprKind::Block(b) => {
                        self.block_stmt(b)?;
                        Ty::Unit
                    }
                    _ => {
                        self.expr_stmt(body)?;
                        Ty::Unit
                    }
                }
            } else {
                self.expr(body)?
            };
            if !as_stmt {
                result = self.join(&result, &bt, body.line, "match arms")?;
            }
            self.pop_scope();
            ends.push(self.emit(Op::Jump(0), line));
            if let Some(j) = jf {
                let next = self.here();
                self.patch(j, next);
            }
        }
        let exhaustive = catch_all || n_variants.is_some_and(|n| covered.len() >= n);
        if !exhaustive {
            return self.err(line, format!("match on `{st}` is not exhaustive; add the missing cases or `_ =>`"));
        }
        if !catch_all {
            let k = self.konst(Const::Str("internal: no match arm taken".into()));
            self.emit(Op::Const(k), line);
            self.emit(Op::Trap, line);
        }
        let end = self.here();
        for j in ends {
            self.patch(j, end);
        }
        self.pop_scope();
        Ok(result)
    }

    fn pattern_variant(&mut self, st: &Ty, path: &[String], line: u32) -> CResult<(u16, Option<Ty>)> {
        let last = path.last().unwrap().as_str();
        match (st, path.len()) {
            (Ty::Option(t), 1) => match last {
                "None" => Ok((0, None)),
                "Some" => Ok((1, Some((**t).clone()))),
                _ => self.err(line, format!("`{last}` is not a variant of Option")),
            },
            (Ty::Result(a, b), 1) => match last {
                "Ok" => Ok((0, Some((**a).clone()))),
                "Err" => Ok((1, Some((**b).clone()))),
                _ => self.err(line, format!("`{last}` is not a variant of Result")),
            },
            (Ty::Enum(en), _) => {
                if path.len() == 2 && path[0] != *en {
                    return self.err(line, format!("pattern `{}` does not belong to `{en}`", path.join(".")));
                }
                let full = [en.clone(), last.to_string()];
                let (_, tag, p) = self.variant_of(&full, line)?;
                Ok((tag, p))
            }
            (Ty::App(en, args), _) if self.gtypes.get(en).is_some_and(|g| g.is_enum) => {
                if path.len() == 2 && path[0] != *en {
                    return self.err(line, format!("pattern `{}` does not belong to `{en}`", path.join(".")));
                }
                let fields = self.app_fields(en, args)?;
                match fields.iter().position(|(n, _)| n == last) {
                    Some(i) => Ok((self.n16(i, line)?, fields[i].1.clone())),
                    None => self.err(line, format!("enum `{en}` has no variant `{last}`")),
                }
            }
            (Ty::Var(_), _) => self.err(line, "cannot infer the matched type; add a type annotation"),
            (Ty::Param(p), _) => self.err(line, format!("cannot match on a value of type parameter `{p}`: generic code cannot inspect its type parameters; take a function parameter that does it")),
            (t, _) => self.err(line, format!("pattern `{}` does not fit `{t}`", path.join("."))),
        }
    }
}

/// `LoadLocal a` whose value is never read again (a is dead after the op on
/// every path) becomes `TakeLocal a`: the value moves instead of being
/// cloned now and dropped when the slot is overwritten or the frame returns.
/// Plain slots (Unit/Int/Bool/Dur/Task by static type) are left alone: their
/// copy is free and the move would add a store. Same length, same targets.
/// Liveness is conservative: writes that happen on one path only
/// (ForNext, UnwrapOrJump, MapGetJump) kill nothing.
pub fn move_last_reads(code: &[Op], slot_tags: &[u16]) -> Vec<Op> {
    let last = last_reads(code, slot_tags);
    code.iter().zip(&last).map(|(op, &l)| match *op {
        Op::LoadLocal(a) if l => Op::TakeLocal(a),
        o => o,
    }).collect()
}

/// Per op: true for a `LoadLocal a` of a non-plain slot that is dead after
/// the op on every path (see `move_last_reads`).
fn last_reads(code: &[Op], slot_tags: &[u16]) -> Vec<bool> {
    let n = code.len();
    let nl = code.iter().flat_map(|o| op_locals(*o)).map(|l| l as usize + 1).max().unwrap_or(0);
    if nl == 0 {
        return vec![false; n];
    }
    let words = nl.div_ceil(64);
    // (uses, defs) per op.
    let ud = |op: Op| -> (Vec<u16>, Vec<u16>) {
        match op {
            Op::StoreLocal(a) | Op::StoreLoad(a) => (vec![], vec![a]),
            Op::TakeLocal(a) => (vec![a], vec![a]),
            Op::MovePayload(a, b) => (vec![a], vec![b]),
            Op::UnwrapOrJump(..) | Op::MapGetJump(..) => (vec![], vec![]),
            Op::ForNext(b, _) => (vec![b, b + 1, b + 2], vec![]),
            o => (op_locals(o), vec![]),
        }
    };
    let succ = |pc: usize| -> Vec<usize> {
        let mut v = Vec::with_capacity(2);
        match code[pc] {
            Op::Ret | Op::Trap => {}
            Op::Jump(t) => v.push(t as usize),
            Op::JumpIfFalse(t) | Op::JumpIfTrue(t) | Op::JumpIfNotLt(t) | Op::ForNext(_, t) | Op::JumpIfNotTag(_, t) | Op::UnwrapOrJump(_, t) | Op::MapGetJump(_, t) => {
                v.push(t as usize);
                v.push(pc + 1);
            }
            _ => v.push(pc + 1),
        }
        v.retain(|&s| s < n);
        v
    };
    let set = |b: &mut [u64], l: u16| b[l as usize / 64] |= 1 << (l % 64);
    let clr = |b: &mut [u64], l: u16| b[l as usize / 64] &= !(1u64 << (l % 64));
    let mut live_in = vec![vec![0u64; words]; n];
    let mut changed = true;
    while changed {
        changed = false;
        for pc in (0..n).rev() {
            let mut out = vec![0u64; words];
            for s in succ(pc) {
                for (o, i) in out.iter_mut().zip(&live_in[s]) {
                    *o |= *i;
                }
            }
            let (u, d) = ud(code[pc]);
            for l in d {
                clr(&mut out, l);
            }
            for l in u {
                set(&mut out, l);
            }
            if out != live_in[pc] {
                live_in[pc] = out;
                changed = true;
            }
        }
    }
    let plain = |l: u16| match slot_tags.get(l as usize) {
        Some(&t) => matches!(t & 0xFF, 0 | 1 | 2 | 4 | 10),
        None => true,
    };
    let mut out = vec![false; n];
    for pc in 0..n {
        let Op::LoadLocal(a) = code[pc] else { continue };
        if plain(a) {
            continue;
        }
        out[pc] = !succ(pc).iter().any(|&s| live_in[s][a as usize / 64] >> (a % 64) & 1 == 1);
    }
    out
}

/// Locals an op reads or writes.
fn op_locals(op: Op) -> Vec<u16> {
    match op {
        Op::LoadLocal(a) | Op::TakeLocal(a) | Op::StoreLocal(a) | Op::StoreLoad(a) | Op::IncLocal(a, _) | Op::LoadField(a, _)
        | Op::LoadPayload(a) | Op::LenLocal(a) | Op::UpdLocal(_, a) | Op::UnwrapOrJump(a, _) | Op::MapGetJump(a, _) => vec![a],
        Op::LoadLocal2(a, b) | Op::IndexLL(a, b) | Op::MovePayload(a, b) => vec![a, b],
        Op::ForNext(b, _) => vec![b, b + 1, b + 2],
        _ => vec![],
    }
}

fn flatten_add<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match &e.kind {
        ExprKind::Binary(BinOp::Add, l, r) => {
            flatten_add(l, out);
            flatten_add(r, out);
        }
        _ => out.push(e),
    }
}

fn instantiate(t: &Ty, fresh: &[Ty]) -> Ty {
    match t {
        Ty::Var(i) => fresh[*i as usize].clone(),
        Ty::List(a) => Ty::List(Box::new(instantiate(a, fresh))),
        Ty::Map(a) => Ty::Map(Box::new(instantiate(a, fresh))),
        Ty::Option(a) => Ty::Option(Box::new(instantiate(a, fresh))),
        Ty::Task(a) => Ty::Task(Box::new(instantiate(a, fresh))),
        Ty::Secret(a) => Ty::Secret(Box::new(instantiate(a, fresh))),
        Ty::Result(a, b) => Ty::Result(Box::new(instantiate(a, fresh)), Box::new(instantiate(b, fresh))),
        Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(|t| instantiate(t, fresh)).collect()),
        t => t.clone(),
    }
}

/// `TakeLocal a; <argument loads>; Builtin(push|set|remove|map_set); StoreLocal a`
/// becomes `<argument loads>; UpdLocal(b, a)`: the container in local `a` is
/// updated in place. The argument loads must not touch `a` and must push
/// exactly the remaining arguments; no jump may land inside the sequence.
fn update_in_place(code: &[Op], lines: &[u32]) -> (Vec<Op>, Vec<u32>) {
    let mut target = vec![false; code.len() + 1];
    for op in code {
        match *op {
            Op::Jump(t) | Op::JumpIfFalse(t) | Op::JumpIfTrue(t) | Op::ForNext(_, t) => target[t as usize] = true,
            _ => {}
        }
    }
    let mut keep = vec![true; code.len()];
    let mut repl: Vec<Option<Op>> = vec![None; code.len()];
    let mut i = 0;
    while i < code.len() {
        if let Op::TakeLocal(a) = code[i] {
            let mut j = i + 1;
            let mut pushed = 0u16;
            let mut ok = true;
            while j < code.len() && !target[j] {
                match code[j] {
                    Op::LoadLocal(x) if x != a => pushed += 1,
                    Op::Const(_) | Op::Unit => pushed += 1,
                    _ => break,
                }
                j += 1;
            }
            if j + 1 < code.len() && !target[j] && !target[j + 1] {
                if let (Op::Builtin(b, argc), Op::StoreLocal(dst)) = (code[j], code[j + 1]) {
                    let fits = matches!(b, Builtin::Push | Builtin::Set | Builtin::Remove | Builtin::MapSet);
                    if fits && dst == a && argc == pushed + 1 && ok {
                        keep[i] = false;
                        repl[j] = Some(Op::UpdLocal(b, a));
                        keep[j + 1] = false;
                        i = j + 2;
                        continue;
                    }
                }
            }
            ok = false;
            let _ = ok;
        }
        i += 1;
    }
    let mut map = vec![0u32; code.len() + 1];
    let mut out = vec![];
    let mut out_lines = vec![];
    for k in 0..code.len() {
        map[k] = out.len() as u32;
        if keep[k] {
            out.push(repl[k].unwrap_or(code[k]));
            out_lines.push(lines[k]);
        }
    }
    map[code.len()] = out.len() as u32;
    for op in &mut out {
        *op = match *op {
            Op::Jump(t) => Op::Jump(map[t as usize]),
            Op::JumpIfFalse(t) => Op::JumpIfFalse(map[t as usize]),
            Op::JumpIfTrue(t) => Op::JumpIfTrue(map[t as usize]),
            Op::ForNext(b, t) => Op::ForNext(b, map[t as usize]),
            o => o,
        };
    }
    (out, out_lines)
}

/// Peephole pass: fuse common op sequences into superinstructions. A sequence
/// is only fused when none of its inner ops is a jump target.
pub fn fuse(code: &[Op], lines: &[u32], consts: &[Const], slot_tags: &[u16]) -> (Vec<Op>, Vec<u32>) {
    let (code, lines) = update_in_place(code, lines);
    let (code, lines) = (code.as_slice(), lines.as_slice());
    // A last read stays a separate LoadLocal so `move_last_reads` can make
    // it a move (LoadLocal2 has no move form).
    let last = last_reads(code, slot_tags);
    let mut target = vec![false; code.len() + 1];
    for op in code {
        match *op {
            Op::Jump(t) | Op::JumpIfFalse(t) | Op::JumpIfTrue(t) | Op::ForNext(_, t) | Op::JumpIfNotTag(_, t) => target[t as usize] = true,
            _ => {}
        }
    }
    let free = |i: usize, n: usize| i + n <= code.len() && (1..n).all(|k| !target[i + k]);
    let mut out = Vec::with_capacity(code.len());
    let mut out_lines = Vec::with_capacity(code.len());
    let mut map = vec![0u32; code.len() + 1];
    let mut i = 0;
    while i < code.len() {
        let (op, n) = match code[i..] {
            [Op::LoadLocal(a), Op::Const(c), Op::Add, Op::StoreLocal(b), ..] if a == b && free(i, 4) => match consts[c as usize] {
                Const::Int(k) if i32::try_from(k).is_ok() => (Op::IncLocal(a, k as i32), 4),
                _ => (code[i], 1),
            },
            // Keep `LoadLocal a; FieldGet/Payload/Len` fusable (the fused op reads
            // the local in place: no clone of the aggregate on the stack).
            [Op::StoreLocal(a), Op::LoadLocal(b), Op::FieldGet(_) | Op::Payload | Op::Builtin(Builtin::Len, 1), ..] if a == b && free(i, 3) => (code[i], 1),
            [Op::StoreLocal(a), Op::LoadLocal(b), ..] if a == b && free(i, 2) => (Op::StoreLoad(a), 2),
            [Op::Lt, Op::JumpIfFalse(t), ..] if free(i, 2) => (Op::JumpIfNotLt(t), 2),
            [Op::TagIs(t), Op::JumpIfFalse(j), ..] if free(i, 2) => (Op::JumpIfNotTag(t, j), 2),
            [Op::LoadLocal(a), Op::LoadLocal(b), Op::Index, ..] if free(i, 3) => (Op::IndexLL(a, b), 3),
            [Op::LoadLocal(a), Op::FieldGet(f), ..] if free(i, 2) => (Op::LoadField(a, f), 2),
            [Op::LoadLocal(a), Op::Payload, Op::StoreLocal(b), ..] if free(i, 3) => (Op::MovePayload(a, b), 3),
            [Op::LoadLocal(a), Op::Payload, ..] if free(i, 2) => (Op::LoadPayload(a), 2),
            [Op::LoadLocal(a), Op::Builtin(Builtin::Len, 1), ..] if free(i, 2) => (Op::LenLocal(a), 2),
            [Op::LoadLocal(_), Op::LoadLocal(_), Op::Builtin(Builtin::Len, 1), ..] => (code[i], 1),
            [Op::LoadLocal(a), Op::LoadLocal(b), ..] if free(i, 2) && !last[i] && !last[i + 1] => (Op::LoadLocal2(a, b), 2),
            _ => (code[i], 1),
        };
        for k in 0..n {
            map[i + k] = out.len() as u32;
        }
        out.push(op);
        out_lines.push(lines[i]);
        i += n;
    }
    map[code.len()] = out.len() as u32;
    for op in &mut out {
        *op = match *op {
            Op::Jump(t) => Op::Jump(map[t as usize]),
            Op::JumpIfFalse(t) => Op::JumpIfFalse(map[t as usize]),
            Op::JumpIfTrue(t) => Op::JumpIfTrue(map[t as usize]),
            Op::JumpIfNotLt(t) => Op::JumpIfNotLt(map[t as usize]),
            Op::ForNext(b, t) => Op::ForNext(b, map[t as usize]),
            Op::JumpIfNotTag(g, t) => Op::JumpIfNotTag(g, map[t as usize]),
            o => o,
        };
    }
    // Match on a temporary Option: StoreLoad(t); JumpIfNotTag(1, j); MovePayload(t, r)
    // where `t` appears nowhere else → UnwrapOrJump(r, j); with a preceding
    // map_get → MapGetJump(r, j). Rebuilt with a fresh index map.
    let uses = |slot: u16, code: &[Op]| code.iter().filter(|o| op_locals(**o).contains(&slot)).count();
    let mut i = 0;
    let mut out2: Vec<Op> = Vec::with_capacity(out.len());
    let mut lines2: Vec<u32> = Vec::with_capacity(out.len());
    let mut tmap = vec![0u32; out.len() + 1];
    let mut target2 = vec![false; out.len() + 1];
    for op in &out {
        match *op {
            Op::Jump(t) | Op::JumpIfFalse(t) | Op::JumpIfTrue(t) | Op::JumpIfNotLt(t) | Op::ForNext(_, t) | Op::JumpIfNotTag(_, t) => target2[t as usize] = true,
            _ => {}
        }
    }
    while i < out.len() {
        let pat = match out[i..] {
            [Op::Builtin(Builtin::MapGet, 2), Op::StoreLoad(t), Op::JumpIfNotTag(1, j), Op::MovePayload(t2, r), ..]
                if t == t2 && !target2[i + 1] && !target2[i + 2] && !target2[i + 3] && uses(t, &out) == 2 => Some((Op::MapGetJump(r, j), 4)),
            [Op::StoreLoad(t), Op::JumpIfNotTag(1, j), Op::MovePayload(t2, r), ..]
                if t == t2 && !target2[i + 1] && !target2[i + 2] && uses(t, &out) == 2 => Some((Op::UnwrapOrJump(r, j), 3)),
            _ => None,
        };
        let (op, n) = pat.unwrap_or((out[i], 1));
        for k in 0..n {
            tmap[i + k] = out2.len() as u32;
        }
        out2.push(op);
        lines2.push(out_lines[i]);
        i += n;
    }
    tmap[out.len()] = out2.len() as u32;
    for op in &mut out2 {
        *op = match *op {
            Op::Jump(t) => Op::Jump(tmap[t as usize]),
            Op::JumpIfFalse(t) => Op::JumpIfFalse(tmap[t as usize]),
            Op::JumpIfTrue(t) => Op::JumpIfTrue(tmap[t as usize]),
            Op::JumpIfNotLt(t) => Op::JumpIfNotLt(tmap[t as usize]),
            Op::ForNext(b, t) => Op::ForNext(b, tmap[t as usize]),
            Op::JumpIfNotTag(g, t) => Op::JumpIfNotTag(g, tmap[t as usize]),
            Op::UnwrapOrJump(r, t) => Op::UnwrapOrJump(r, tmap[t as usize]),
            Op::MapGetJump(r, t) => Op::MapGetJump(r, tmap[t as usize]),
            o => o,
        };
    }
    let mut out = out2;
    let out_lines = lines2;
    // Jump threading: a jump to an unconditional jump goes straight to its end.
    let resolve = |mut t: u32, code: &[Op]| {
        for _ in 0..16 {
            match code.get(t as usize) {
                Some(Op::Jump(u)) if *u != t => t = *u,
                _ => break,
            }
        }
        t
    };
    let snapshot = out.clone();
    for op in &mut out {
        *op = match *op {
            Op::Jump(t) => Op::Jump(resolve(t, &snapshot)),
            Op::JumpIfFalse(t) => Op::JumpIfFalse(resolve(t, &snapshot)),
            Op::JumpIfTrue(t) => Op::JumpIfTrue(resolve(t, &snapshot)),
            Op::JumpIfNotLt(t) => Op::JumpIfNotLt(resolve(t, &snapshot)),
            Op::JumpIfNotTag(g, t) => Op::JumpIfNotTag(g, resolve(t, &snapshot)),
            Op::UnwrapOrJump(r, t) => Op::UnwrapOrJump(r, resolve(t, &snapshot)),
            Op::MapGetJump(r, t) => Op::MapGetJump(r, resolve(t, &snapshot)),
            o => o,
        };
    }
    (out, out_lines)
}

pub(crate) fn readonly_call<'e>(e: &'e Expr, readonly: &dyn Fn(&str) -> bool) -> Option<&'e Expr> {
    let call = match &e.kind {
        ExprKind::Try(inner) => inner.as_ref(),
        _ => e,
    };
    match &call.kind {
        ExprKind::Call { path, .. } if path.len() == 1 && readonly(&path[0]) => Some(call),
        _ => None,
    }
}

/// Automatic parallelization of independent read-only calls.
///
/// 1. Consecutive `let x = ro_call(..)[?]` whose arguments do not use any
///    name bound earlier in the run become `spawn`s, awaited in the
///    original order (`let x = (await t)[?]`).
/// 2. `for v in xs { acc = push(acc, ro_call(..v..)[?]) }` spawns every
///    call first and collects the results in list order.
///
/// Results, their order and `?` semantics are unchanged; an early failure
/// cancels the speculative siblings (structured concurrency). Only calls
/// declared `readonly` qualify, so no observable effect is reordered.
pub(crate) fn autopar<'s>(stmts: &'s [Stmt], readonly: &dyn Fn(&str) -> bool) -> Vec<std::borrow::Cow<'s, Stmt>> {
    use std::borrow::Cow;
    let mut out: Vec<Cow<'s, Stmt>> = Vec::with_capacity(stmts.len());
    let mut i = 0;
    let mut counter = 0usize;
    let mut fresh = |p: &str| {
        counter += 1;
        format!("${p}{}_{}", counter, stmts.len())
    };
    while i < stmts.len() {
        // Pattern 2: loop over a list collecting read-only results.
        if let Stmt::For { var, iter, body, line } = &stmts[i] {
            if body.tail.is_none() && body.stmts.len() == 1 {
                if let Stmt::Assign { name: acc, value, .. } = &body.stmts[0] {
                    if let ExprKind::Call { path, args, .. } = &value.kind {
                        if path.len() == 1 && path[0] == "push" && args.len() == 2 && matches!(&args[0].kind, ExprKind::Var(a) if a == acc) {
                            if let Some(call) = readonly_call(&args[1], readonly) {
                                let mut used = HashSet::new();
                                names_in_expr(call, &mut used);
                                if !used.contains(acc) {
                                    let l = *line;
                                    let ts = fresh("tasks");
                                    let t = fresh("t");
                                    let ex = |k: ExprKind| Expr { kind: k, line: l };
                                    out.push(Cow::Owned(Stmt::Let { names: vec![ts.clone()], tuple: false, mutable: true, ty: None, value: ex(ExprKind::List(vec![])), line: l }));
                                    out.push(Cow::Owned(Stmt::For {
                                        var: var.clone(),
                                        iter: iter.clone(),
                                        body: Block { stmts: vec![Stmt::Assign { name: ts.clone(), value: ex(ExprKind::Call { path: vec!["push".into()], targs: vec![], args: vec![ex(ExprKind::Var(ts.clone())), ex(ExprKind::Spawn(Box::new(call.clone())))] }), line: l }], tail: None, line: l },
                                        line: l,
                                    }));
                                    let mut got = ex(ExprKind::Await(Box::new(ex(ExprKind::Var(t.clone())))));
                                    if matches!(args[1].kind, ExprKind::Try(_)) {
                                        got = ex(ExprKind::Try(Box::new(got)));
                                    }
                                    out.push(Cow::Owned(Stmt::For {
                                        var: t.clone(),
                                        iter: ex(ExprKind::Var(ts.clone())),
                                        body: Block { stmts: vec![Stmt::Assign { name: acc.clone(), value: ex(ExprKind::Call { path: vec!["push".into()], targs: vec![], args: vec![ex(ExprKind::Var(acc.clone())), got] }), line: l }], tail: None, line: l },
                                        line: l,
                                    }));
                                    i += 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }
        // Pattern 1: a run of independent read-only lets.
        let mut run: Vec<&Stmt> = vec![];
        let mut bound: HashSet<String> = HashSet::new();
        let mut j = i;
        while j < stmts.len() {
            let Stmt::Let { names, tuple: false, value, .. } = &stmts[j] else { break };
            let Some(call) = readonly_call(value, readonly) else { break };
            let mut used = HashSet::new();
            names_in_expr(call, &mut used);
            if used.iter().any(|n| bound.contains(n)) || bound.contains(&names[0]) {
                break;
            }
            bound.insert(names[0].clone());
            run.push(&stmts[j]);
            j += 1;
        }
        if run.len() < 2 {
            out.push(Cow::Borrowed(&stmts[i]));
            i += 1;
            continue;
        }
        let mut awaits = vec![];
        for st in &run {
            let Stmt::Let { names, mutable, ty, value, line, .. } = st else { unreachable!() };
            let l = *line;
            let call = readonly_call(value, readonly).unwrap().clone();
            let t = fresh("p");
            out.push(Cow::Owned(Stmt::Let { names: vec![t.clone()], tuple: false, mutable: false, ty: None, value: Expr { kind: ExprKind::Spawn(Box::new(call)), line: l }, line: l }));
            let mut got = Expr { kind: ExprKind::Await(Box::new(Expr { kind: ExprKind::Var(t), line: l })), line: l };
            if matches!(value.kind, ExprKind::Try(_)) {
                got = Expr { kind: ExprKind::Try(Box::new(got)), line: l };
            }
            awaits.push(Stmt::Let { names: names.clone(), tuple: false, mutable: *mutable, ty: ty.clone(), value: got, line: l });
        }
        out.extend(awaits.into_iter().map(Cow::Owned));
        i = j;
    }
    out
}

