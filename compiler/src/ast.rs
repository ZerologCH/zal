//! Untyped syntax tree produced by the parser.

#[derive(Clone, Debug)]
pub struct Module {
    pub name: String,
    pub file: String,
    /// Legacy `import a.b.c`: every name of the loaded module joins one shared
    /// (global) namespace, as in ZAL 0.1/0.2.
    pub imports: Vec<(String, u32)>,
    /// ZAL 0.3 `import "path.zal" [as alias] [{ a, B }]`: a separate namespace.
    pub uses: Vec<Use>,
    pub items: Vec<Item>,
}

/// One path import (`import "lib/http.zal" as http { get }`).
#[derive(Clone, Debug)]
pub struct Use {
    /// The path as written, relative to the importing file or an import root.
    pub path: String,
    /// `as alias`; without it the alias is the file stem (`http` for `lib/http.zal`).
    pub alias: Option<String>,
    /// Selectively imported names, usable unqualified: (name, line, col).
    pub names: Vec<(String, u32, u32)>,
    pub line: u32,
    /// Column of the path string.
    pub col: u32,
    /// `pub import "x.zal" { a, B }` (ZAL 0.5): the listed names become public
    /// members of the importing module as well (a re-export).
    pub public: bool,
}

impl Use {
    /// The name under which members are reached (`alias.member`).
    pub fn alias_name(&self) -> String {
        self.alias.clone().unwrap_or_else(|| {
            let stem = self.path.rsplit('/').next().unwrap_or(&self.path);
            stem.strip_suffix(".zal").unwrap_or(stem).to_string()
        })
    }
}

#[derive(Clone, Debug)]
pub enum Item {
    /// `public`: declared `pub` (visible through path imports, ZAL 0.3).
    /// `tparams`: type parameters (`struct Box<T> { .. }`, ZAL 0.4).
    Record { name: String, tparams: Vec<String>, fields: Vec<(String, TypeExpr)>, line: u32, public: bool },
    Enum { name: String, tparams: Vec<String>, variants: Vec<(String, Option<TypeExpr>)>, line: u32, public: bool },
    /// `readonly`: no observable side effects; may run concurrently and out of order.
    Extern { kind: String, name: String, params: Vec<(String, TypeExpr)>, ret: TypeExpr, readonly: bool, line: u32, public: bool },
    Func(FuncDecl),
}

impl Item {
    /// Declared name (tests: their description string).
    pub fn name(&self) -> &str {
        match self {
            Item::Record { name, .. } | Item::Enum { name, .. } | Item::Extern { name, .. } => name,
            Item::Func(f) => &f.name,
        }
    }
    pub fn line(&self) -> u32 {
        match self {
            Item::Record { line, .. } | Item::Enum { line, .. } | Item::Extern { line, .. } => *line,
            Item::Func(f) => f.line,
        }
    }
    pub fn is_public(&self) -> bool {
        match self {
            Item::Record { public, .. } | Item::Enum { public, .. } | Item::Extern { public, .. } => *public,
            Item::Func(f) => f.public,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuncKind {
    Fn,
    Task,
    Workflow,
    Test,
}

#[derive(Clone, Debug)]
pub struct FuncDecl {
    pub kind: FuncKind,
    pub name: String,
    /// Type parameters (`fn map<T, U>(..)`, ZAL 0.4); empty for ordinary functions.
    pub tparams: Vec<String>,
    /// Bounds per type parameter (`fn max<T: Ord>(..)`, ZAL 0.5), parallel to
    /// `tparams`; an empty list means unbounded.
    pub bounds: Vec<Vec<String>>,
    pub params: Vec<(String, TypeExpr)>,
    pub ret: Option<TypeExpr>,
    pub requires: Vec<String>,
    pub budget: Vec<(String, Expr)>,
    pub body: Block,
    pub line: u32,
    pub public: bool,
}

#[derive(Clone, Debug)]
pub enum TypeExpr {
    /// A qualified name keeps its dot: `http.Response`.
    Name(String, Vec<TypeExpr>, u32),
    Tuple(Vec<TypeExpr>, u32),
    /// Function type (ZAL 0.4): `fn(Int) -> Int` is pure,
    /// `task(Str) -> Str requires(tool.build)` may use the listed effects.
    Fn { params: Vec<TypeExpr>, ret: Option<Box<TypeExpr>>, effects: Vec<String>, line: u32 },
}

impl std::fmt::Display for TypeExpr {
    /// Source form, as `zal fmt` writes it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |ts: &[TypeExpr]| ts.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", ");
        match self {
            TypeExpr::Name(n, args, _) if args.is_empty() => write!(f, "{n}"),
            TypeExpr::Name(n, args, _) => write!(f, "{n}<{}>", list(args)),
            TypeExpr::Tuple(ts, _) => write!(f, "({})", list(ts)),
            TypeExpr::Fn { params, ret, effects, .. } => {
                write!(f, "{}({})", if effects.is_empty() { "fn" } else { "task" }, list(params))?;
                if let Some(r) = ret {
                    write!(f, " -> {r}")?;
                }
                if !effects.is_empty() {
                    write!(f, " requires({})", effects.join(", "))?;
                }
                Ok(())
            }
        }
    }
}

/// `<T, U>` after a declaration name (empty without type parameters).
/// Type parameters with their bounds: `<T: Eq + Show, U>`.
pub fn bounded_tparams_text(tparams: &[String], bounds: &[Vec<String>]) -> String {
    if tparams.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = tparams
        .iter()
        .enumerate()
        .map(|(i, t)| match bounds.get(i) {
            Some(b) if !b.is_empty() => format!("{t}: {}", b.join(" + ")),
            _ => t.clone(),
        })
        .collect();
    format!("<{}>", parts.join(", "))
}

pub fn tparams_text(tparams: &[String]) -> String {
    if tparams.is_empty() {
        String::new()
    } else {
        format!("<{}>", tparams.join(", "))
    }
}

impl TypeExpr {
    pub fn line(&self) -> u32 {
        match self {
            TypeExpr::Name(_, _, l) | TypeExpr::Tuple(_, l) | TypeExpr::Fn { line: l, .. } => *l,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub tail: Option<Box<Expr>>,
    pub line: u32,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Let { names: Vec<String>, tuple: bool, mutable: bool, ty: Option<TypeExpr>, value: Expr, line: u32 },
    Assign { name: String, value: Expr, line: u32 },
    Expr(Expr),
    Return(Option<Expr>, u32),
    While { cond: Expr, body: Block, line: u32 },
    For { var: String, iter: Expr, body: Block, line: u32 },
    Ensure { cond: Expr, err: Expr, line: u32 },
    Assert { cond: Expr, msg: Expr, line: u32 },
    Break(u32),
    Continue(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

#[derive(Clone, Debug)]
pub enum Pattern {
    /// `Ok(x)`, `None`, `Color.Red`, `Color.Rgb(v)`; binding `_` is allowed.
    Variant { path: Vec<String>, bind: Option<String> },
    Int(i64),
    Str(String),
    Bool(bool),
    Bind(String),
    Wildcard,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub line: u32,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Int(i64),
    Str(String),
    Bool(bool),
    Dur(i64),
    Unit,
    Var(String),
    /// `Enum.Variant` without payload.
    Path(Vec<String>),
    /// `targs`: explicit type arguments (`map<Int, Str>(xs, f)`), usually empty.
    Call { path: Vec<String>, targs: Vec<TypeExpr>, args: Vec<Expr> },
    Field(Box<Expr>, String),
    TupleIdx(Box<Expr>, u16),
    Index(Box<Expr>, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    If { cond: Box<Expr>, then: Block, els: Option<Box<Expr>> },
    Match { scrut: Box<Expr>, arms: Vec<(Pattern, Expr)> },
    Block(Block),
    List(Vec<Expr>),
    Tuple(Vec<Expr>),
    Record { name: String, fields: Vec<(String, Expr)> },
    Try(Box<Expr>),
    Parallel(Vec<Expr>),
    Race(Vec<Expr>),
    Timeout { dur: Box<Expr>, body: Block },
    Retry { attempts: Box<Expr>, backoff: Option<Box<Expr>>, body: Block },
    Spawn(Box<Expr>),
    Await(Box<Expr>),
    /// `checkpoint "name" { body }`: durable step (SPEC §11).
    Checkpoint { name: String, body: Block },
    /// Closure (ZAL 0.4): `|x| x + 1`, `|a: Int, b: Int| -> Int { a + b }`.
    Lambda { params: Vec<(String, Option<TypeExpr>)>, ret: Option<TypeExpr>, body: Box<Expr> },
    /// Call of a computed function value: `compose(f, g)(x)`, `(pick(k))(v)`.
    Apply { callee: Box<Expr>, args: Vec<Expr> },
    /// Nested budget scope (ZAL 0.4): `budget(max_tokens: 5000) { body }`
    /// has the type `Result<T, BudgetError>`.
    Budget { limits: Vec<(String, Expr)>, body: Block },
}
