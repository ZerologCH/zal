//! Symbol lookup over the loaded modules: hover, go-to-definition and
//! completion. Works on the parsed (unresolved) ASTs so everything is shown
//! with source names; the module graph comes from `zal_compiler::modules`.

use std::path::PathBuf;

use serde_json::{json, Value};
use zal_compiler::ast::*;
use zal_compiler::hints::{BUILTINS, BUILTIN_TYPES};
use zal_compiler::lexer::KEYWORDS;
use zal_compiler::modules::Loaded;
use zal_compiler::LocalInfo;

/// Builtin functions with their signatures (SPEC §10, §12).
pub const BUILTIN_SIGS: &[(&str, &str)] = &[
    ("len", "len(x: List<T> | Map<T> | Str) -> Int"),
    ("push", "push(xs: List<T>, x: T) -> List<T>"),
    ("get", "get(xs: List<T>, i: Int) -> Option<T>"),
    ("set", "set(xs: List<T>, i: Int, x: T) -> List<T>"),
    ("remove", "remove(xs: List<T>, i: Int) -> List<T>"),
    ("range", "range(n: Int) -> List<Int>"),
    ("map_new", "map_new() -> Map<T>"),
    ("map_with_capacity", "map_with_capacity(n: Int) -> Map<T>"),
    ("map_get", "map_get(m: Map<T>, k: Str) -> Option<T>"),
    ("map_set", "map_set(m: Map<T>, k: Str, v: T) -> Map<T>"),
    ("map_has", "map_has(m: Map<T>, k: Str) -> Bool"),
    ("map_keys", "map_keys(m: Map<T>) -> List<Str>"),
    ("str", "str(x: T) -> Str   (not for Secret<T>)"),
    ("print", "print(s: Str) -> Unit"),
    ("join", "join(ts: List<Task<T>>) -> List<T>"),
    ("await_any", "await_any(ts: List<Task<T>>) -> (Int, T)   (not replay-safe)"),
    ("cancel", "cancel(t: Task<T>) -> Unit"),
    ("sleep", "sleep(d: Dur) -> Unit   (not replay-safe outside a checkpoint)"),
    ("json_str", "json_str(s: Str) -> Str"),
    ("json_get_str", "json_get_str(json: Str, key: Str) -> Option<Str>"),
    ("now_ms", "now_ms() -> Int   (not replay-safe outside a checkpoint)"),
    ("Some", "Some(x: T) -> Option<T>"),
    ("Ok", "Ok(x: T) -> Result<T, E>"),
    ("Err", "Err(e: E) -> Result<T, E>"),
];

/// Short documentation for keywords and contextual words.
pub const KEYWORD_DOCS: &[(&str, &str)] = &[
    ("checkpoint", "`checkpoint \"step\" { body }` — durable step (SPEC §11). In a durable run the body's result is journaled; on resume the journal entry is replayed instead of running the body again. The result type must be journalable (no `Secret<T>`, no `Task<T>`)."),
    ("parallel", "`parallel { a, b, ... }` — run the branches concurrently and return a tuple of their results (SPEC §7)."),
    ("race", "`race { a, b, ... }` — run the branches concurrently, return the first result and cancel the rest (SPEC §7)."),
    ("retry", "`retry(n, backoff: d) { body }` — run a `Result`-producing body up to n times (SPEC §7)."),
    ("timeout", "`timeout(d) { body }` — fail the body after duration d (SPEC §7)."),
    ("spawn", "`spawn f(..)` — start a task and return `Task<T>`; collect it with `await` or `join` (SPEC §7)."),
    ("await", "`await t` — wait for a `Task<T>` and yield T."),
    ("ensure", "`ensure cond, err` — return `Err(err)` from the enclosing function unless cond holds."),
    ("requires", "`requires kind.name, ...` — effects a task or workflow may use (capabilities, SPEC §5)."),
    ("budget", "`budget { timeout: 30s, max_parallel: 4, max_tool_calls: 20, max_tokens: 50_000 }` — limits of a workflow run; `budget(max_steps: 10_000, max_cost_micros: 2_000_000) { body }` — a nested scope that can only narrow the enclosing budgets and yields `Result<T, BudgetError>` (SPEC §8). Keys: timeout, max_tool_calls, max_steps, max_retries, max_tokens, max_cost_micros (1 USD = 1_000_000)."),
    ("BudgetError", "`enum BudgetError { Timeout, Steps, ToolCalls, Retries, Tokens, Cost }` — the limit a `budget(..) { }` scope exceeded (SPEC §8.1)."),
    ("workflow", "`workflow` — an entry point with effects and an optional budget; may contain checkpoints."),
    ("task", "`task` — a function that may use effects declared with `requires`."),
    ("fn", "`fn` — a pure function: no effects, no checkpoints. `fn(A) -> B` is the type of a pure function value; `task(A) -> B requires(tool.x)` one that may use the listed effects. Closures: `|x| x + 1`, `|a: Int, b: Int| -> Int { a + b }` (SPEC §13)."),
    ("extern", "`extern KIND name(params) -> T` — a host function; calling it needs the effect `KIND.name`."),
    ("import", "`import \"path.zal\" as m { a, B }` — load a module with its own namespace; reach its `pub` members as `m.x` (ZAL 0.3). `import a.b.c` is the legacy form with one shared namespace."),
    ("pub", "`pub` — make a declaration visible to modules that import this one (ZAL 0.3)."),
    ("struct", "`struct Name { a: T }` — another spelling of `type Name = { a: T }`."),
    ("module", "`module a.b` — the module header of every ZAL file."),
    ("Secret", "`Secret<T>` — an opaque secret (SPEC §12). Enters a run only through `extern secret`, can only be passed to parameters declared `Secret<T>`, never printed, compared, concatenated, journaled or returned from a workflow."),
    ("match", "`match x { pattern => expr, ... }` — must be exhaustive."),
];

pub const EFFECT_KINDS: &[&str] = &["tool", "net", "file", "secret", "worker", "deploy"];

/// What a name at a position refers to.
pub enum Sym<'a> {
    Item { unit: usize, item: &'a Item },
    Variant { unit: usize, item: &'a Item, idx: usize },
    Field { unit: usize, item: &'a Item, idx: usize },
    Local(&'a LocalInfo),
    Alias { target: usize, path: String },
    Effect { unit: usize, item: &'a Item },
    Builtin(&'static str),
    Keyword(&'static str),
}

pub struct Ctx<'a> {
    pub loaded: &'a Loaded,
    pub locals: &'a [LocalInfo],
    /// File name of the entry unit as the compiler reports it.
    pub file: String,
}

pub fn ty_str(t: &TypeExpr) -> String {
    t.to_string()
}

fn params_str(ps: &[(String, TypeExpr)]) -> String {
    ps.iter().map(|(n, t)| format!("{n}: {}", ty_str(t))).collect::<Vec<_>>().join(", ")
}

fn vis(p: bool) -> &'static str {
    if p {
        "pub "
    } else {
        ""
    }
}

/// One-line (or short) declaration text.
pub fn signature(item: &Item) -> String {
    match item {
        Item::Func(f) => {
            let kw = match f.kind {
                FuncKind::Fn => "fn",
                FuncKind::Task => "task",
                FuncKind::Workflow => "workflow",
                FuncKind::Test => return format!("test {:?}", f.name),
            };
            let mut s = format!("{}{kw} {}{}({})", vis(f.public), f.name, bounded_tparams_text(&f.tparams, &f.bounds), params_str(&f.params));
            if let Some(r) = &f.ret {
                s.push_str(&format!(" -> {}", ty_str(r)));
            }
            if !f.requires.is_empty() {
                s.push_str(&format!("\n    requires {}", f.requires.join(", ")));
            }
            if !f.budget.is_empty() {
                s.push_str(&format!("\n    budget {{ {} }}", f.budget.iter().map(|(k, _)| format!("{k}: ..")).collect::<Vec<_>>().join(", ")));
            }
            s
        }
        Item::Extern { kind, name, params, ret, readonly, public, .. } => {
            format!("{}extern {kind} {name}({}) -> {}{}", vis(*public), params_str(params), ty_str(ret), if *readonly { " readonly" } else { "" })
        }
        Item::Record { name, tparams, fields, public, .. } => format!("{}type {name}{} = {{ {} }}", vis(*public), tparams_text(tparams), params_str(fields)),
        Item::Enum { name, tparams, variants, public, .. } => {
            let vs: Vec<String> = variants.iter().map(|(v, t)| t.as_ref().map_or(v.clone(), |t| format!("{v}({})", ty_str(t)))).collect();
            format!("{}enum {name}{} {{ {} }}", vis(*public), tparams_text(tparams), vs.join(", "))
        }
    }
}

fn walk_expr(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    let b = |bl: &Block, f: &mut dyn FnMut(&Expr)| walk_block(bl, f);
    match &e.kind {
        ExprKind::Call { args, .. } => args.iter().for_each(|a| walk_expr(a, f)),
        ExprKind::Field(a, _) | ExprKind::TupleIdx(a, _) | ExprKind::Neg(a) | ExprKind::Not(a) | ExprKind::Try(a) | ExprKind::Spawn(a) | ExprKind::Await(a) => walk_expr(a, f),
        ExprKind::Index(a, c) | ExprKind::Binary(_, a, c) => {
            walk_expr(a, f);
            walk_expr(c, f);
        }
        ExprKind::If { cond, then, els } => {
            walk_expr(cond, f);
            b(then, f);
            if let Some(x) = els {
                walk_expr(x, f);
            }
        }
        ExprKind::Match { scrut, arms } => {
            walk_expr(scrut, f);
            arms.iter().for_each(|(_, a)| walk_expr(a, f));
        }
        ExprKind::Block(bl) | ExprKind::Checkpoint { body: bl, .. } => b(bl, f),
        ExprKind::Lambda { body, .. } => walk_expr(body, f),
        ExprKind::Apply { callee, args } => {
            walk_expr(callee, f);
            args.iter().for_each(|a| walk_expr(a, f));
        }
        ExprKind::Budget { limits, body } => {
            limits.iter().for_each(|(_, a)| walk_expr(a, f));
            b(body, f);
        }
        ExprKind::List(es) | ExprKind::Tuple(es) | ExprKind::Parallel(es) | ExprKind::Race(es) => es.iter().for_each(|a| walk_expr(a, f)),
        ExprKind::Record { fields, .. } => fields.iter().for_each(|(_, a)| walk_expr(a, f)),
        ExprKind::Timeout { dur, body } => {
            walk_expr(dur, f);
            b(body, f);
        }
        ExprKind::Retry { attempts, backoff, body } => {
            walk_expr(attempts, f);
            if let Some(x) = backoff {
                walk_expr(x, f);
            }
            b(body, f);
        }
        _ => {}
    }
}

fn walk_block(b: &Block, f: &mut dyn FnMut(&Expr)) {
    for s in &b.stmts {
        match s {
            Stmt::Let { value, .. } | Stmt::Assign { value, .. } | Stmt::Expr(value) | Stmt::Return(Some(value), _) => walk_expr(value, f),
            Stmt::While { cond, body, .. } => {
                walk_expr(cond, f);
                walk_block(body, f);
            }
            Stmt::For { iter, body, .. } => {
                walk_expr(iter, f);
                walk_block(body, f);
            }
            Stmt::Ensure { cond, err, .. } | Stmt::Assert { cond, msg: err, .. } => {
                walk_expr(cond, f);
                walk_expr(err, f);
            }
            _ => {}
        }
    }
    if let Some(t) = &b.tail {
        walk_expr(t, f);
    }
}

/// Step names of the `checkpoint`s in a function body.
pub fn checkpoints(f: &FuncDecl) -> Vec<String> {
    let mut out = vec![];
    walk_block(&f.body, &mut |e| {
        if let ExprKind::Checkpoint { name, .. } = &e.kind {
            out.push(name.clone());
        }
    });
    out
}

fn mentions_secret(t: &TypeExpr) -> bool {
    match t {
        TypeExpr::Name(n, a, _) => n == "Secret" || a.iter().any(mentions_secret),
        TypeExpr::Tuple(ts, _) => ts.iter().any(mentions_secret),
        TypeExpr::Fn { params, ret, .. } => params.iter().any(mentions_secret) || ret.as_deref().is_some_and(mentions_secret),
    }
}

impl<'a> Ctx<'a> {
    fn unit(&self, i: usize) -> &'a Module {
        &self.loaded.units[i].ast
    }

    pub fn file_of(&self, unit: usize) -> PathBuf {
        self.loaded.units[unit].path.clone()
    }

    fn own(&self, unit: usize, name: &str) -> Option<&'a Item> {
        self.unit(unit).items.iter().find(|i| i.name() == name && !matches!(i, Item::Func(f) if f.kind == FuncKind::Test))
    }

    /// Unit reached by `alias` from `unit`.
    pub fn alias(&self, unit: usize, alias: &str) -> Option<(usize, &'a Use)> {
        let u = &self.loaded.units[unit];
        u.ast.uses.iter().position(|x| x.alias_name() == alias).map(|i| (u.uses[i], &u.ast.uses[i]))
    }

    /// Unqualified name as seen from `unit` (own, selective imports, legacy namespace).
    pub fn lookup(&self, unit: usize, name: &str) -> Option<(usize, &'a Item)> {
        if let Some(i) = self.own(unit, name) {
            return Some((unit, i));
        }
        let u = &self.loaded.units[unit];
        for (k, us) in u.ast.uses.iter().enumerate() {
            if us.names.iter().any(|n| n.0 == name) {
                if let Some(i) = self.own(u.uses[k], name) {
                    return Some((u.uses[k], i));
                }
            }
        }
        let legacy: Vec<usize> = if u.global { (0..self.loaded.units.len()).filter(|&g| self.loaded.units[g].global).collect() } else { u.legacy.clone() };
        legacy.into_iter().find_map(|g| self.own(g, name).map(|i| (g, i)))
    }

    /// A type name as written in `unit` (`Config` or `cfg.Config`).
    fn type_item(&self, unit: usize, name: &str) -> Option<(usize, &'a Item)> {
        match name.split_once('.') {
            Some((a, m)) => {
                let (t, _) = self.alias(unit, a)?;
                self.own(t, m).map(|i| (t, i))
            }
            None => self.lookup(unit, name),
        }
    }

    /// The local `name` visible on 1-based `line` of the entry file.
    pub fn local(&self, name: &str, line: u32) -> Option<&'a LocalInfo> {
        let start = self
            .unit(0)
            .items
            .iter()
            .filter_map(|i| if let Item::Func(f) = i { Some(f.line) } else { None })
            .filter(|l| *l <= line)
            .max()?;
        self.locals.iter().rfind(|l| l.file == self.file && l.name == name && l.line >= start && l.line <= line)
    }

    pub fn resolve(&self, chain: &[String], line: u32, line_text: &str) -> Option<Sym<'a>> {
        let w = chain.last()?.as_str();
        match chain {
            [_] => {
                if let Some(l) = self.local(w, line) {
                    return Some(Sym::Local(l));
                }
                if let Some((unit, item)) = self.lookup(0, w) {
                    return Some(Sym::Item { unit, item });
                }
                if let Some((t, u)) = self.alias(0, w) {
                    return Some(Sym::Alias { target: t, path: u.path.clone() });
                }
                if let Some((n, _)) = BUILTIN_SIGS.iter().find(|(n, _)| *n == w) {
                    return Some(Sym::Builtin(n));
                }
                KEYWORD_DOCS.iter().find(|(k, _)| *k == w).map(|(k, _)| Sym::Keyword(k))
            }
            [a, _] => {
                if let Some((t, _)) = self.alias(0, a) {
                    return self.own(t, w).map(|item| Sym::Item { unit: t, item });
                }
                if EFFECT_KINDS.contains(&a.as_str()) && line_text.contains("requires") {
                    let item = self.loaded.units.iter().enumerate().find_map(|(ui, u)| {
                        u.ast.items.iter().find(|i| matches!(i, Item::Extern { kind, name, .. } if kind == a && name == w)).map(|i| (ui, i))
                    })?;
                    return Some(Sym::Effect { unit: item.0, item: item.1 });
                }
                if let Some((unit, item @ Item::Enum { variants, .. })) = self.lookup(0, a) {
                    return variants.iter().position(|v| v.0 == w).map(|idx| Sym::Variant { unit, item, idx });
                }
                let l = self.local(a, line)?;
                let (unit, item) = self.type_item(0, &l.ty)?;
                if let Item::Record { fields, .. } = item {
                    return fields.iter().position(|f| f.0 == w).map(|idx| Sym::Field { unit, item, idx });
                }
                None
            }
            [a, e, _] => {
                let (t, _) = self.alias(0, a)?;
                match self.own(t, e)? {
                    item @ Item::Enum { variants, .. } => variants.iter().position(|v| v.0 == w).map(|idx| Sym::Variant { unit: t, item, idx }),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn where_(&self, unit: usize) -> String {
        if unit == 0 {
            String::new()
        } else {
            format!("\n\nmodule `{}` — {}", self.unit(unit).name, self.loaded.units[unit].path.display())
        }
    }

    /// Markdown for a hover.
    pub fn hover(&self, s: &Sym) -> String {
        let code = |t: &str| format!("```zal\n{t}\n```");
        match s {
            Sym::Item { unit, item } => {
                let mut out = code(&signature(item));
                match item {
                    Item::Func(f) => {
                        if !f.requires.is_empty() {
                            out.push_str(&format!("\n\neffects: {}", f.requires.iter().map(|r| format!("`{r}`")).collect::<Vec<_>>().join(", ")));
                        } else if f.kind == FuncKind::Fn {
                            out.push_str("\n\npure: no effects");
                        }
                        let cps = checkpoints(f);
                        if !cps.is_empty() {
                            out.push_str(&format!("\n\ndurable: checkpoints {} (journaled, replayed on resume)", cps.iter().map(|c| format!("`\"{c}\"`")).collect::<Vec<_>>().join(", ")));
                        }
                        if f.params.iter().any(|p| mentions_secret(&p.1)) {
                            out.push_str("\n\ntakes a `Secret<T>`: the value stays opaque (never printed, journaled or compared)");
                        }
                    }
                    Item::Extern { kind, name, readonly, ret, .. } => {
                        out.push_str(&format!("\n\neffect: `{kind}.{name}` (callers need `requires {kind}.{name}`)"));
                        if *readonly {
                            out.push_str("\n\nreadonly: may run concurrently and out of order");
                        }
                        if mentions_secret(ret) {
                            out.push_str("\n\nreturns a `Secret<T>` from the broker; reading it is replay-safe");
                        }
                    }
                    _ => {}
                }
                out.push_str(&self.where_(*unit));
                out
            }
            Sym::Variant { unit, item, idx } => {
                let Item::Enum { name, variants, .. } = item else { return String::new() };
                let (v, t) = &variants[*idx];
                let mut s = code(&format!("{name}.{v}{}", t.as_ref().map(|t| format!("({})", ty_str(t))).unwrap_or_default()));
                s.push_str(&format!("\n\nvariant of `{}`{}", name, self.where_(*unit)));
                s
            }
            Sym::Field { unit, item, idx } => {
                let Item::Record { name, fields, .. } = item else { return String::new() };
                let (f, t) = &fields[*idx];
                format!("{}\n\nfield of `{name}`{}", code(&format!("{f}: {}", ty_str(t))), self.where_(*unit))
            }
            Sym::Local(l) => {
                let mut s = code(&format!("{}: {}", l.name, l.ty));
                if l.ty.contains("Secret<") {
                    s.push_str("\n\nsecret: opaque; pass it only to `Secret<T>` parameters");
                }
                s
            }
            Sym::Alias { target, path } => {
                let m = self.unit(*target);
                let pubs: Vec<String> = m.items.iter().filter(|i| i.is_public()).map(|i| format!("- `{}`", signature(i).lines().next().unwrap_or(""))).collect();
                format!("{}\n\nmodule `{}` — {}\n\npublic:\n{}", code(&format!("import \"{path}\"")), m.name, self.loaded.units[*target].path.display(), if pubs.is_empty() { "(none)".into() } else { pubs.join("\n") })
            }
            Sym::Effect { unit, item } => format!("{}\n\nthe effect of this extern{}", code(&signature(item)), self.where_(*unit)),
            Sym::Builtin(n) => {
                let sig = BUILTIN_SIGS.iter().find(|(b, _)| b == n).map(|(_, s)| *s).unwrap_or(n);
                format!("{}\n\nbuiltin", code(sig))
            }
            Sym::Keyword(k) => KEYWORD_DOCS.iter().find(|(x, _)| x == k).map(|(_, d)| d.to_string()).unwrap_or_default(),
        }
    }

    /// Declaration site: (unit, 1-based line, name to find on that line).
    pub fn definition(&self, s: &Sym) -> Option<(usize, u32, String)> {
        match s {
            Sym::Item { unit, item } | Sym::Effect { unit, item } => Some((*unit, item.line(), item.name().to_string())),
            Sym::Variant { unit, item, idx } => {
                let Item::Enum { variants, .. } = item else { return None };
                Some((*unit, item.line(), variants[*idx].0.clone()))
            }
            Sym::Field { unit, item, idx } => {
                let Item::Record { fields, .. } = item else { return None };
                Some((*unit, item.line(), fields[*idx].0.clone()))
            }
            Sym::Local(l) => Some((0, l.line, l.name.clone())),
            Sym::Alias { target, .. } => Some((*target, 1, self.unit(*target).name.split('.').next_back().unwrap_or("").to_string())),
            Sym::Builtin(_) | Sym::Keyword(_) => None,
        }
    }

    /// Completion items for the text before the cursor.
    pub fn complete(&self, before: &str, line: u32) -> Vec<Value> {
        let item = |label: &str, kind: u32, detail: &str| json!({"label": label, "kind": kind, "detail": detail});
        let kind_of = |i: &Item| match i {
            Item::Func(_) => 3,
            Item::Extern { .. } => 3,
            Item::Record { .. } => 22,
            Item::Enum { .. } => 13,
        };
        let trimmed = before.trim_end_matches(|c: char| crate::text::is_ident(c));
        // Member access: `x.` / `a.E.`
        if let Some(head) = trimmed.strip_suffix('.') {
            let cs: Vec<char> = head.chars().collect();
            let chain = crate::text::chain_at(head, cs.len()).map(|c| c.0).unwrap_or_default();
            if let [k] = chain.as_slice() {
                if k == "BudgetError" {
                    return zal_ir::BUDGET_ERRORS.iter().map(|v| item(v, 20, &format!("BudgetError.{v}"))).collect();
                }
                if EFFECT_KINDS.contains(&k.as_str()) && before.contains("requires") {
                    let mut v: Vec<Value> = self.loaded.units.iter().flat_map(|u| u.ast.items.iter()).filter_map(|i| match i {
                        Item::Extern { kind, name, .. } if kind == k => Some(item(name, 20, &signature(i))),
                        _ => None,
                    }).collect();
                    v.push(item("*", 20, &format!("every `{k}` effect")));
                    return v;
                }
            }
            return match self.resolve(&chain, line, before) {
                Some(Sym::Alias { target, .. }) => self.unit(target).items.iter().filter(|i| i.is_public()).map(|i| item(i.name(), kind_of(i), &signature(i))).collect(),
                Some(Sym::Item { item: Item::Enum { name, variants, .. }, .. }) => {
                    variants.iter().map(|(v, t)| item(v, 20, &format!("{name}.{v}{}", t.as_ref().map(|t| format!("({})", ty_str(t))).unwrap_or_default()))).collect()
                }
                // `Box<Int>` -> the generic record `Box`.
                Some(Sym::Local(l)) => match self.type_item(0, l.ty.split('<').next().unwrap_or(&l.ty)) {
                    Some((_, Item::Record { fields, .. })) => fields.iter().map(|(f, t)| item(f, 5, &ty_str(t))).collect(),
                    _ => vec![],
                },
                _ => vec![],
            };
        }
        if before.trim_start().starts_with("requires") || before.contains(" requires ") {
            return EFFECT_KINDS.iter().map(|k| item(&format!("{k}."), 9, "effect kind")).collect();
        }
        let mut out: Vec<Value> = vec![];
        let mut seen = std::collections::HashSet::new();
        let mut add = |v: Value, seen: &mut std::collections::HashSet<String>| {
            if seen.insert(v["label"].as_str().unwrap_or("").to_string()) {
                out.push(v);
            }
        };
        let start = self.unit(0).items.iter().filter_map(|i| if let Item::Func(f) = i { Some(f.line) } else { None }).filter(|l| *l <= line).max().unwrap_or(u32::MAX);
        for l in self.locals.iter().rev().filter(|l| l.file == self.file && l.line >= start && l.line <= line) {
            add(item(&l.name, 6, &l.ty), &mut seen);
        }
        let u = &self.loaded.units[0];
        let mut names: Vec<(usize, &Item)> = vec![];
        let globals: Vec<usize> = (0..self.loaded.units.len()).filter(|&g| self.loaded.units[g].global).collect();
        for g in globals {
            names.extend(self.unit(g).items.iter().map(|i| (g, i)));
        }
        for (k, us) in u.ast.uses.iter().enumerate() {
            for (n, _, _) in &us.names {
                if let Some(i) = self.own(u.uses[k], n) {
                    names.push((u.uses[k], i));
                }
            }
            add(item(&us.alias_name(), 9, &format!("import \"{}\"", us.path)), &mut seen);
        }
        for (_, i) in names {
            if !matches!(i, Item::Func(f) if f.kind == FuncKind::Test) {
                add(item(i.name(), kind_of(i), &signature(i)), &mut seen);
            }
        }
        for (n, sig) in BUILTIN_SIGS {
            add(item(n, 3, sig), &mut seen);
        }
        for t in BUILTIN_TYPES {
            add(item(t, 7, "builtin type"), &mut seen);
        }
        add(item("BudgetError", 13, "enum BudgetError { Timeout, Steps, ToolCalls, Retries, Tokens, Cost }"), &mut seen);
        for k in KEYWORDS.iter().chain(["checkpoint", "pub", "struct", "test", "as"].iter()) {
            add(item(k, 14, "keyword"), &mut seen);
        }
        debug_assert!(BUILTINS.iter().all(|b| BUILTIN_SIGS.iter().any(|(n, _)| n == b)));
        out
    }
}
