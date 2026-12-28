//! ZAL 0.3 modules: loading both import forms, import cycles, and name
//! resolution with one namespace per module.
//!
//! Two import forms coexist:
//!
//! * `import a.b.c` (ZAL 0.1/0.2) loads `<root>/a/b/c.zal`; every name of that
//!   module joins the shared *global* namespace, exactly as before.
//! * `import "lib/http.zal" as http { get }` loads a file relative to the
//!   importing file (then the import roots). The module keeps its own
//!   namespace: other modules reach its `pub` declarations as `http.get(..)`,
//!   `http.Response`, `http.Status.Ok`, or unqualified when listed in `{ }`.
//!
//! Resolution runs on the AST before the checker: every declaration of a
//! path-imported module gets a mangled name (`<module>__<name>`, a valid
//! identifier for every backend) and every reference is rewritten to it. The
//! checker, the IR, the VM and the machine-code backends therefore see one
//! flat namespace without collisions. Externs keep their host name (the host
//! dispatches on it), and diagnostics are translated back to source names.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::ast::*;
use crate::{parse_source, Diag};

/// One loaded source file.
#[derive(Clone, Debug)]
pub struct Unit {
    pub path: PathBuf,
    pub ast: Module,
    /// Shares the global namespace: the entry module and every module loaded
    /// by a legacy `import a.b.c`.
    pub global: bool,
    /// Mangling prefix of its declarations (empty when `global`).
    pub prefix: String,
    /// Target unit of each `ast.uses[i]`.
    pub uses: Vec<usize>,
    /// Target unit of each `ast.imports[i]`.
    pub legacy: Vec<usize>,
}

/// A program as loaded from disk (or an editor's buffers); `units[0]` is the entry.
#[derive(Clone, Debug, Default)]
pub struct Loaded {
    pub units: Vec<Unit>,
}

/// Source provider: the file system for the CLI, open buffers for the LSP.
pub type Reader<'a> = dyn FnMut(&Path) -> std::io::Result<String> + 'a;

/// Absolute, `.`/`..`-free form of `p` (symlinks resolved when the file exists).
pub fn normalize(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c.as_os_str()),
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Edge {
    Legacy,
    Path,
}

struct LoaderState<'r, 'a> {
    roots: &'r [PathBuf],
    read: &'r mut Reader<'a>,
    units: Vec<Unit>,
    by_path: HashMap<PathBuf, usize>,
    /// DFS stack: (unit, kind of the edge that led to it).
    stack: Vec<(usize, Edge)>,
    /// Legacy module name -> unit (one file per legacy name, as in 0.2).
    legacy_names: HashMap<String, usize>,
}

/// Load `entry` and everything it imports, transitively.
pub fn load(entry: &Path, roots: &[PathBuf], read: &mut Reader<'_>) -> Result<Loaded, Diag> {
    let mut st = LoaderState { roots, read, units: vec![], by_path: HashMap::new(), stack: vec![], legacy_names: HashMap::new() };
    let src = (st.read)(entry).map_err(|e| Diag { file: entry.display().to_string(), line: 0, col: 0, msg: format!("cannot read: {e}") })?;
    st.visit(entry, src, Edge::Path)?;
    let mut units = st.units;
    // Global = entry plus every target of a legacy import.
    units[0].global = true;
    let targets: Vec<usize> = units.iter().flat_map(|u| u.legacy.clone()).collect();
    for t in targets {
        units[t].global = true;
    }
    assign_prefixes(&mut units);
    Ok(Loaded { units })
}

/// Load from the file system.
pub fn load_files(entry: &Path, roots: &[PathBuf]) -> Result<Loaded, Diag> {
    load(entry, roots, &mut |p: &Path| std::fs::read_to_string(p))
}

impl LoaderState<'_, '_> {
    fn visit(&mut self, path: &Path, src: String, via: Edge) -> Result<usize, Diag> {
        let ast = parse_source(&src, &path.display().to_string())?;
        let idx = self.units.len();
        self.by_path.insert(normalize(path), idx);
        self.units.push(Unit { path: path.to_path_buf(), ast: ast.clone(), global: false, prefix: String::new(), uses: vec![], legacy: vec![] });
        self.stack.push((idx, via));
        // Legacy imports first, in source order, then path imports.
        for (name, line) in &ast.imports {
            let t = self.legacy(idx, name, *line)?;
            self.units[idx].legacy.push(t);
        }
        for u in &ast.uses {
            let t = self.path_import(idx, u)?;
            self.units[idx].uses.push(t);
        }
        self.stack.pop();
        Ok(idx)
    }

    fn cycle(&self, from: usize, to: usize, edge: Edge, line: u32, col: u32) -> Result<(), Diag> {
        let Some(pos) = self.stack.iter().position(|(u, _)| *u == to) else { return Ok(()) };
        // Cycles of only legacy imports were legal in 0.1/0.2 (one namespace).
        let any_path = edge == Edge::Path || self.stack[pos + 1..].iter().any(|(_, e)| *e == Edge::Path);
        if !any_path {
            return Ok(());
        }
        let mut chain: Vec<String> = self.stack[pos..].iter().map(|(u, _)| self.units[*u].ast.file.clone()).collect();
        chain.push(self.units[to].ast.file.clone());
        Err(Diag { file: self.units[from].ast.file.clone(), line, col, msg: format!("import cycle: {}", chain.join(" -> ")) })
    }

    fn legacy(&mut self, from: usize, name: &str, line: u32) -> Result<usize, Diag> {
        let file = self.units[from].ast.file.clone();
        if let Some(&t) = self.legacy_names.get(name) {
            self.cycle(from, t, Edge::Legacy, line, 0)?;
            return Ok(t);
        }
        let rel: PathBuf = name.split('.').collect::<PathBuf>().with_extension("zal");
        for r in self.roots {
            let cand = r.join(&rel);
            if let Some(&t) = self.by_path.get(&normalize(&cand)) {
                self.cycle(from, t, Edge::Legacy, line, 0)?;
                self.legacy_names.insert(name.to_string(), t);
                return Ok(t);
            }
            let src = match (self.read)(&cand) {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Diag { file, line, col: 0, msg: format!("cannot read import `{name}` ({}): {e}", cand.display()) }),
            };
            let t = self.visit(&cand, src, Edge::Legacy)?;
            let declared = &self.units[t].ast.name;
            if declared != name {
                return Err(Diag { file, line, col: 0, msg: format!("`{}` declares `module {declared}`, expected `{name}`", cand.display()) });
            }
            self.legacy_names.insert(name.to_string(), t);
            return Ok(t);
        }
        Err(Diag { file, line, col: 0, msg: format!("import `{name}` not found (looked for {} under {:?})", rel.display(), self.roots) })
    }

    fn path_import(&mut self, from: usize, u: &Use) -> Result<usize, Diag> {
        let file = self.units[from].ast.file.clone();
        let base = self.units[from].path.parent().map(Path::to_path_buf).unwrap_or_default();
        let spec = if u.path.ends_with(".zal") { u.path.clone() } else { format!("{}.zal", u.path) };
        let p = Path::new(&spec);
        let mut cands = vec![if p.is_absolute() { p.to_path_buf() } else { base.join(p) }];
        if !p.is_absolute() {
            cands.extend(self.roots.iter().map(|r| r.join(p)));
        }
        let mut tried = vec![];
        for cand in cands {
            if let Some(&t) = self.by_path.get(&normalize(&cand)) {
                self.cycle(from, t, Edge::Path, u.line, u.col)?;
                return Ok(t);
            }
            match (self.read)(&cand) {
                Ok(src) => return self.visit(&cand, src, Edge::Path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let c = cand.display().to_string();
                    if !tried.contains(&c) {
                        tried.push(c);
                    }
                }
                Err(e) => return Err(Diag { file, line: u.line, col: u.col, msg: format!("cannot read module `{}` ({}): {e}", u.path, cand.display()) }),
            }
        }
        Err(Diag { file, line: u.line, col: u.col, msg: format!("module `{}` not found (looked in {})", u.path, tried.join(", ")) })
    }
}

/// `<module name with _ for .>__`, unique per file and against global names.
fn assign_prefixes(units: &mut [Unit]) {
    let globals: HashSet<String> = units.iter().filter(|u| u.global).flat_map(|u| u.ast.items.iter().map(|i| i.name().to_string())).collect();
    let mut taken: HashSet<String> = HashSet::new();
    for u in units.iter_mut().filter(|u| !u.global) {
        let base: String = u.ast.name.chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
        let mut prefix = format!("{base}__");
        let mut n = 2;
        while taken.contains(&prefix) || u.ast.items.iter().any(|i| globals.contains(&format!("{prefix}{}", i.name()))) {
            prefix = format!("{base}_{n}__");
            n += 1;
        }
        taken.insert(prefix.clone());
        u.prefix = prefix;
    }
}

/// The program after name resolution, ready for `check`.
#[derive(Clone, Debug)]
pub struct Resolved {
    /// Rewritten modules, in unit order (entry first).
    pub modules: Vec<Module>,
    /// Mangled extern name -> host name.
    pub host_names: HashMap<String, String>,
    /// Per unit: mangled name -> name as written in that unit's source.
    pub display: Vec<HashMap<String, String>>,
}

impl Resolved {
    /// Translate mangled names in a diagnostic back to source names, as seen
    /// from the file the diagnostic points into.
    pub fn demangle(&self, mut d: Diag) -> Diag {
        let map = self.modules.iter().position(|m| m.file == d.file).map(|i| &self.display[i]).unwrap_or(&self.display[0]);
        d.msg = demangle_text(&d.msg, map);
        d
    }
}

/// Replace every identifier-shaped word found in `map`.
pub fn demangle_text(s: &str, map: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut word = String::new();
    let flush = |w: &mut String, out: &mut String| {
        if !w.is_empty() {
            out.push_str(map.get(w.as_str()).map(String::as_str).unwrap_or(w));
            w.clear();
        }
    };
    for c in s.chars() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DeclKind {
    Type,
    Enum,
    Extern,
    Func,
}

/// Declarations of one unit: name -> (kind, public, line). Tests are not declarations.
pub fn decls(m: &Module) -> HashMap<String, (DeclKind, bool, u32)> {
    let mut out = HashMap::new();
    for it in &m.items {
        let k = match it {
            Item::Record { .. } => DeclKind::Type,
            Item::Enum { .. } => DeclKind::Enum,
            Item::Extern { .. } => DeclKind::Extern,
            Item::Func(f) if f.kind == FuncKind::Test => continue,
            Item::Func(_) => DeclKind::Func,
        };
        out.entry(it.name().to_string()).or_insert((k, it.is_public(), it.line()));
    }
    out
}

struct Scope<'l> {
    loaded: &'l Loaded,
    unit: usize,
    decls: Vec<HashMap<String, (DeclKind, bool, u32)>>,
    /// Unqualified name -> mangled name.
    names: HashMap<String, String>,
    /// Alias -> unit.
    aliases: HashMap<String, usize>,
    file: String,
    errors: Vec<Diag>,
    /// Type parameters of the declaration being resolved (never renamed).
    tparams: HashSet<String>,
    /// Local bindings in scope (a local shadows a function of the same name
    /// when it is used as a value).
    locals: Vec<HashSet<String>>,
    /// Per unit: names it re-exports (`pub import .. { a }`) -> mangled target.
    reexports: Vec<HashMap<String, String>>,
}

/// Re-exports of every unit, followed through chains (`a` re-exports what `b`
/// re-exports). A name resolves when its source declares it `pub` or
/// re-exports it in turn; anything else stays unresolved and is reported
/// where it is used ("has no", "is private").
fn reexports(l: &Loaded, decls: &[HashMap<String, (DeclKind, bool, u32)>]) -> Vec<HashMap<String, String>> {
    let mut out: Vec<HashMap<String, String>> = vec![HashMap::new(); l.units.len()];
    loop {
        let mut changed = false;
        for (ui, u) in l.units.iter().enumerate() {
            for (i, us) in u.ast.uses.iter().enumerate().filter(|(_, us)| us.public) {
                let t = u.uses[i];
                for (n, _, _) in &us.names {
                    if out[ui].contains_key(n) {
                        continue;
                    }
                    let target = match decls[t].get(n) {
                        Some((_, true, _)) => Some(l.mangle(t, n)),
                        Some(_) => None,
                        None => out[t].get(n).cloned(),
                    };
                    if let Some(m) = target {
                        out[ui].insert(n.clone(), m);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return out;
        }
    }
}

impl Loaded {
    pub fn mangle(&self, unit: usize, name: &str) -> String {
        format!("{}{name}", self.units[unit].prefix)
    }
}

/// Resolve names in every unit. Errors: private access, unknown members,
/// conflicting selective imports.
pub fn resolve(l: &Loaded) -> Result<Resolved, Vec<Diag>> {
    let all_decls: Vec<_> = l.units.iter().map(|u| decls(&u.ast)).collect();
    let all_reexports = reexports(l, &all_decls);
    let mut modules = Vec::new();
    let mut display = Vec::new();
    let mut errors = Vec::new();
    let mut host_names = HashMap::new();
    for u in &l.units {
        // Report duplicates first: member lookups below would pick one of them.
        let mut seen = HashSet::new();
        for it in &u.ast.items {
            if matches!(it, Item::Func(f) if f.kind == FuncKind::Test) {
                continue;
            }
            if !seen.insert(it.name()) {
                errors.push(Diag { file: u.ast.file.clone(), line: it.line(), col: 0, msg: format!("`{}` is declared twice", it.name()) });
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    for (ui, u) in l.units.iter().enumerate() {
        let mut sc = Scope { loaded: l, unit: ui, decls: all_decls.clone(), names: HashMap::new(), aliases: HashMap::new(), file: u.ast.file.clone(), errors: vec![], tparams: HashSet::new(), locals: vec![], reexports: all_reexports.clone() };
        sc.build();
        let mut m = u.ast.clone();
        sc.module(&mut m);
        for it in &m.items {
            if let Item::Extern { name, .. } = it {
                if !u.global {
                    host_names.insert(name.clone(), name[u.prefix.len()..].to_string());
                }
            }
        }
        display.push(sc.display());
        errors.append(&mut sc.errors);
        modules.push(m);
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(Resolved { modules, host_names, display })
}

impl Scope<'_> {
    fn build(&mut self) {
        let u = &self.loaded.units[self.unit];
        if u.global {
            for (gi, g) in self.loaded.units.iter().enumerate().filter(|(_, g)| g.global) {
                let _ = g;
                for n in self.decls[gi].keys() {
                    self.names.insert(n.clone(), n.clone());
                }
            }
        } else {
            for &t in &u.legacy {
                for n in self.decls[t].keys() {
                    self.names.insert(n.clone(), self.loaded.mangle(t, n));
                }
            }
        }
        for n in self.decls[self.unit].keys() {
            self.names.insert(n.clone(), self.loaded.mangle(self.unit, n));
        }
        let mut imported: HashMap<String, (usize, String)> = HashMap::new();
        for (i, us) in u.ast.uses.iter().enumerate() {
            let t = u.uses[i];
            self.aliases.insert(us.alias_name(), t);
            for (n, line, col) in &us.names {
                let Some(mangled) = self.member(t, &us.alias_name(), n, *line, *col) else {
                    continue;
                };
                if let Some((_, _, l)) = self.decls[self.unit].get(n) {
                    let msg = format!("`{n}` is imported from \"{}\" and also declared in this module (line {l})", us.path);
                    self.errors.push(Diag { file: self.file.clone(), line: *line, col: *col, msg });
                    continue;
                }
                if let Some((other, other_path)) = imported.get(n) {
                    if *other != t {
                        let msg = format!("`{n}` is imported from two modules (\"{other_path}\" and \"{}\")", us.path);
                        self.errors.push(Diag { file: self.file.clone(), line: *line, col: *col, msg });
                        continue;
                    }
                }
                imported.insert(n.clone(), (t, us.path.clone()));
                self.names.insert(n.clone(), mangled);
            }
        }
    }

    /// Mangled name of `alias.member`, or `None` after recording the error.
    fn member(&mut self, t: usize, alias: &str, member: &str, line: u32, col: u32) -> Option<String> {
        let path = self.loaded.units[self.unit].ast.uses.iter().find(|u| u.alias_name() == alias).map(|u| u.path.clone()).unwrap_or_default();
        match self.decls[t].get(member) {
            None if self.reexports[t].contains_key(member) => Some(self.reexports[t][member].clone()),
            None => {
                let msg = format!("module `{alias}` (\"{path}\") has no `{member}`");
                self.errors.push(Diag { file: self.file.clone(), line, col, msg });
                None
            }
            Some((_, false, _)) => {
                let msg = format!("`{member}` is private to module `{alias}` (\"{path}\")");
                self.errors.push(Diag { file: self.file.clone(), line, col, msg });
                None
            }
            Some(_) => Some(self.loaded.mangle(t, member)),
        }
    }

    fn display(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for (ti, t) in self.loaded.units.iter().enumerate().filter(|(_, t)| !t.global) {
            for n in self.decls[ti].keys() {
                out.insert(self.loaded.mangle(ti, n), format!("{}.{n}", t.ast.name));
            }
        }
        for (a, &t) in &self.aliases {
            for n in self.decls[t].keys() {
                out.insert(self.loaded.mangle(t, n), format!("{a}.{n}"));
            }
            for (n, m) in &self.reexports[t] {
                out.entry(m.clone()).or_insert_with(|| format!("{a}.{n}"));
            }
        }
        for (n, m) in &self.names {
            if n != m {
                out.insert(m.clone(), n.clone());
            }
        }
        out
    }

    fn name(&self, n: &str) -> String {
        self.names.get(n).cloned().unwrap_or_else(|| n.to_string())
    }

    /// `alias.member` as a mangled name; plain names through the scope.
    fn qualified(&mut self, n: &str, line: u32) -> String {
        match n.split_once('.') {
            Some((a, m)) if self.aliases.contains_key(a) => {
                let t = self.aliases[a];
                self.member(t, a, m, line, 0).unwrap_or_else(|| n.to_string())
            }
            _ => self.name(n),
        }
    }

    fn module(&mut self, m: &mut Module) {
        let prefix = self.loaded.units[self.unit].prefix.clone();
        let global = self.loaded.units[self.unit].global;
        let modname = m.name.clone();
        for it in &mut m.items {
            self.tparams.clear();
            self.locals = vec![HashSet::new()];
            match it {
                Item::Record { name, tparams, fields, .. } => {
                    *name = self.name(name);
                    self.tparams = tparams.iter().cloned().collect();
                    for (_, t) in fields {
                        self.ty(t);
                    }
                }
                Item::Enum { name, tparams, variants, .. } => {
                    *name = self.name(name);
                    self.tparams = tparams.iter().cloned().collect();
                    for (_, t) in variants.iter_mut() {
                        if let Some(t) = t {
                            self.ty(t);
                        }
                    }
                }
                Item::Extern { name, params, ret, .. } => {
                    *name = self.name(name);
                    for (_, t) in params {
                        self.ty(t);
                    }
                    self.ty(ret);
                }
                Item::Func(f) => {
                    if f.kind == FuncKind::Test {
                        if !global {
                            f.name = format!("{modname}: {}", f.name);
                        }
                    } else {
                        f.name = format!("{prefix}{}", f.name);
                    }
                    self.tparams = f.tparams.iter().cloned().collect();
                    for (n, t) in &mut f.params {
                        self.ty(t);
                        self.bind(n);
                    }
                    if let Some(t) = &mut f.ret {
                        self.ty(t);
                    }
                    for (_, e) in &mut f.budget {
                        self.expr(e);
                    }
                    self.block(&mut f.body);
                }
            }
        }
    }

    fn ty(&mut self, t: &mut TypeExpr) {
        match t {
            TypeExpr::Name(n, args, line) => {
                if !(args.is_empty() && self.tparams.contains(n.as_str())) {
                    *n = self.qualified(n, *line);
                }
                for a in args {
                    self.ty(a);
                }
            }
            TypeExpr::Tuple(ts, _) => ts.iter_mut().for_each(|t| self.ty(t)),
            TypeExpr::Fn { params, ret, .. } => {
                params.iter_mut().for_each(|t| self.ty(t));
                if let Some(r) = ret {
                    self.ty(r);
                }
            }
        }
    }

    fn bind(&mut self, n: &str) {
        if let Some(s) = self.locals.last_mut() {
            s.insert(n.to_string());
        }
    }

    fn is_local(&self, n: &str) -> bool {
        self.locals.iter().any(|s| s.contains(n))
    }

    fn block(&mut self, b: &mut Block) {
        self.locals.push(HashSet::new());
        for s in &mut b.stmts {
            self.stmt(s);
        }
        if let Some(t) = &mut b.tail {
            self.expr(t);
        }
        self.locals.pop();
    }

    fn stmt(&mut self, s: &mut Stmt) {
        match s {
            Stmt::Let { names, ty, value, .. } => {
                if let Some(t) = ty {
                    self.ty(t);
                }
                self.expr(value);
                for n in names.iter() {
                    self.bind(n);
                }
            }
            Stmt::Assign { value, .. } => self.expr(value),
            Stmt::Expr(e) => self.expr(e),
            Stmt::Return(Some(e), _) => self.expr(e),
            Stmt::While { cond, body, .. } => {
                self.expr(cond);
                self.block(body);
            }
            Stmt::For { var, iter, body, .. } => {
                self.expr(iter);
                self.locals.push(HashSet::from([var.clone()]));
                self.block(body);
                self.locals.pop();
            }
            Stmt::Ensure { cond, err, .. } | Stmt::Assert { cond, msg: err, .. } => {
                self.expr(cond);
                self.expr(err);
            }
            Stmt::Return(None, _) | Stmt::Break(_) | Stmt::Continue(_) => {}
        }
    }

    /// `[Enum, V]`, `[alias, Enum, V]`, `[alias, f]` -> mangled paths.
    fn path(&mut self, p: &mut Vec<String>, line: u32, call: bool) {
        let aliased = p.len() >= 2 && self.aliases.contains_key(&p[0]);
        if aliased {
            let t = self.aliases[&p[0]];
            let (a, member) = (p[0].clone(), p[1].clone());
            let is_fn = matches!(self.decls[t].get(&member), Some((DeclKind::Func, _, _)));
            if let Some(m) = self.member(t, &a, &member, line, 0) {
                let rest: Vec<String> = p[2..].to_vec();
                *p = std::iter::once(m).chain(rest).collect();
                // `alias.f` without a call is a function value (ZAL 0.4).
                if p.len() == 1 && !call && !is_fn {
                    self.errors.push(Diag { file: self.file.clone(), line, col: 0, msg: format!("`{a}.{member}` is not a value; call it, or name a variant (`{a}.{member}.Variant`)") });
                }
            }
        } else if !p.is_empty() && (p.len() >= 2 || call) {
            p[0] = self.name(&p[0]);
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        let line = e.line;
        match &mut e.kind {
            ExprKind::Call { path, targs, args } => {
                // A local function value called by name keeps its name.
                if !(path.len() == 1 && self.is_local(&path[0])) {
                    self.path(path, line, true);
                }
                targs.iter_mut().for_each(|t| self.ty(t));
                args.iter_mut().for_each(|a| self.expr(a));
            }
            ExprKind::Var(n) => {
                // A declared function used as a value (`map(xs, double)`).
                if !self.is_local(n) && n != "None" {
                    *n = self.name(n);
                }
            }
            ExprKind::Lambda { params, ret, body } => {
                let mut scope = HashSet::new();
                for (n, t) in params.iter_mut() {
                    if let Some(t) = t {
                        self.ty(t);
                    }
                    scope.insert(n.clone());
                }
                if let Some(r) = ret {
                    self.ty(r);
                }
                self.locals.push(scope);
                self.expr(body);
                self.locals.pop();
            }
            ExprKind::Apply { callee, args } => {
                self.expr(callee);
                args.iter_mut().for_each(|a| self.expr(a));
            }
            ExprKind::Budget { limits, body } => {
                limits.iter_mut().for_each(|(_, e)| self.expr(e));
                self.block(body);
            }
            ExprKind::Path(p) => self.path(p, line, false),
            ExprKind::Record { name, fields } => {
                *name = self.qualified(name, line);
                fields.iter_mut().for_each(|(_, v)| self.expr(v));
            }
            ExprKind::Field(a, _) | ExprKind::TupleIdx(a, _) | ExprKind::Neg(a) | ExprKind::Not(a) => self.expr(a),
            ExprKind::Try(a) | ExprKind::Spawn(a) | ExprKind::Await(a) => self.expr(a),
            ExprKind::Index(a, b) | ExprKind::Binary(_, a, b) => {
                self.expr(a);
                self.expr(b);
            }
            ExprKind::If { cond, then, els } => {
                self.expr(cond);
                self.block(then);
                if let Some(e) = els {
                    self.expr(e);
                }
            }
            ExprKind::Match { scrut, arms } => {
                self.expr(scrut);
                for (p, a) in arms {
                    let mut scope = HashSet::new();
                    match p {
                        Pattern::Variant { path, bind } => {
                            if path.len() >= 2 {
                                self.path(path, line, false);
                            }
                            if let Some(b) = bind {
                                scope.insert(b.clone());
                            }
                        }
                        Pattern::Bind(b) => {
                            scope.insert(b.clone());
                        }
                        _ => {}
                    }
                    self.locals.push(scope);
                    self.expr(a);
                    self.locals.pop();
                }
            }
            ExprKind::Block(b) => self.block(b),
            ExprKind::List(es) | ExprKind::Tuple(es) | ExprKind::Parallel(es) | ExprKind::Race(es) => es.iter_mut().for_each(|a| self.expr(a)),
            ExprKind::Timeout { dur, body } => {
                self.expr(dur);
                self.block(body);
            }
            ExprKind::Retry { attempts, backoff, body } => {
                self.expr(attempts);
                if let Some(b) = backoff {
                    self.expr(b);
                }
                self.block(body);
            }
            ExprKind::Checkpoint { body, .. } => self.block(body),
            ExprKind::Int(_) | ExprKind::Str(_) | ExprKind::Bool(_) | ExprKind::Dur(_) | ExprKind::Unit => {}
        }
    }
}
