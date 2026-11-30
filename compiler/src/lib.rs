//! ZAL stage-0 compiler: source → AST → module/name resolution → typed/effect-checked → ZAL IR (v1, or v2 for ZAL 0.2 features).

#![forbid(unsafe_code)]

pub mod ast;
pub mod check;
pub mod fmt;
pub mod hints;
pub mod lexer;
pub mod lastuse;
pub mod modules;
pub mod native;
pub mod parser;

use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Diag {
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub msg: String,
}

impl std::fmt::Display for Diag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.col > 0 {
            write!(f, "{}:{}:{}: error: {}", self.file, self.line, self.col, self.msg)
        } else {
            write!(f, "{}:{}: error: {}", self.file, self.line, self.msg)
        }
    }
}

pub fn parse_source(src: &str, file: &str) -> Result<ast::Module, Diag> {
    let toks = lexer::lex(src, file)?;
    parser::parse(&toks, file)
}

/// Compile a single in-memory source (no imports). Used by tests and benchmarks.
pub fn compile_source(src: &str, file: &str) -> Result<zal_ir::Program, Vec<Diag>> {
    let m = parse_source(src, file).map_err(|e| vec![e])?;
    if let Some((imp, line)) = m.imports.first() {
        return Err(vec![Diag { file: file.into(), line: *line, col: 0, msg: format!("import `{imp}` needs a file path; use compile_file") }]);
    }
    if let Some(u) = m.uses.first() {
        return Err(vec![Diag { file: file.into(), line: u.line, col: u.col, msg: format!("import \"{}\" needs a file path; use compile_file", u.path) }]);
    }
    check::compile(&[m])
}

/// Default import roots for `file`: its directory, `./zal-src`, then `$ZAL_PATH`.
pub fn default_roots(file: &Path) -> Vec<PathBuf> {
    let mut roots = vec![];
    if let Some(dir) = file.parent() {
        roots.push(if dir.as_os_str().is_empty() { PathBuf::from(".") } else { dir.to_path_buf() });
    }
    roots.push(PathBuf::from("zal-src"));
    if let Ok(p) = std::env::var("ZAL_PATH") {
        roots.extend(std::env::split_paths(&p));
    }
    roots
}

/// Load `path` and, transitively, every import (`import a.b.c` from the
/// roots, `import "file.zal"` relative to the importing file, then the
/// roots). The entry module comes first. The modules are returned as parsed,
/// before name resolution (for tools that show source names).
pub fn load_modules(path: &Path, roots: &[PathBuf]) -> Result<Vec<ast::Module>, Diag> {
    Ok(modules::load_files(path, roots)?.units.into_iter().map(|u| u.ast).collect())
}

/// Resolve names across modules and compile; diagnostics use source names.
pub fn compile_loaded(l: &modules::Loaded, fuse: bool) -> Result<(zal_ir::Program, modules::Resolved), Vec<Diag>> {
    let r = modules::resolve(l)?;
    match check::analyze(&r.modules, fuse, &r.host_names).result {
        Ok((p, _)) => Ok((p, r)),
        Err(ds) => Err(ds.into_iter().map(|d| r.demangle(d)).collect()),
    }
}

/// Everything an editor needs from one check run.
pub struct Analysis {
    pub loaded: Option<modules::Loaded>,
    pub resolved: Option<modules::Resolved>,
    pub program: Option<zal_ir::Program>,
    pub diags: Vec<Diag>,
    /// Local bindings with inferred types (source type names).
    pub locals: Vec<LocalInfo>,
}

/// A parameter, `let` or `for` binding with its inferred type, as source text.
#[derive(Clone, Debug)]
pub struct LocalInfo {
    pub file: String,
    pub line: u32,
    pub name: String,
    pub ty: String,
}

/// Load, resolve and check with a custom source reader (open editor buffers).
/// Never fails: problems are reported in `diags`.
pub fn analyze_with(path: &Path, roots: &[PathBuf], read: &mut modules::Reader<'_>) -> Analysis {
    let loaded = match modules::load(path, roots, read) {
        Ok(l) => l,
        Err(d) => return Analysis { loaded: None, resolved: None, program: None, diags: vec![d], locals: vec![] },
    };
    let r = match modules::resolve(&loaded) {
        Ok(r) => r,
        Err(ds) => return Analysis { loaded: Some(loaded), resolved: None, program: None, diags: ds, locals: vec![] },
    };
    let a = check::analyze(&r.modules, false, &r.host_names);
    let locals = a
        .locals
        .into_iter()
        .map(|l| {
            let map = r.modules.iter().position(|m| m.file == l.file).map(|i| &r.display[i]).unwrap_or(&r.display[0]);
            LocalInfo { ty: modules::demangle_text(&l.ty.to_string(), map), file: l.file, line: l.line, name: l.name }
        })
        .collect();
    let (program, diags) = match a.result {
        Ok((p, _)) => (Some(p), vec![]),
        Err(ds) => (None, ds.into_iter().map(|d| r.demangle(d)).collect()),
    };
    Analysis { loaded: Some(loaded), resolved: Some(r), program, diags, locals }
}

pub fn compile_file(path: &Path, roots: &[PathBuf]) -> Result<zal_ir::Program, Vec<Diag>> {
    compile_file_opts(path, roots, std::env::var("ZAL_NO_FUSE").is_err())
}

/// Like `compile_file`, choosing whether the peephole pass runs.
pub fn compile_file_opts(path: &Path, roots: &[PathBuf], fuse: bool) -> Result<zal_ir::Program, Vec<Diag>> {
    let l = modules::load_files(path, roots).map_err(|e| vec![e])?;
    compile_loaded(&l, fuse).map(|(p, _)| p)
}

/// Compile to native code: returns the generated Rust source (see `native`).
pub fn native_source(path: &Path, roots: &[PathBuf]) -> Result<String, Vec<Diag>> {
    let l = modules::load_files(path, roots).map_err(|e| vec![e])?;
    let r = modules::resolve(&l)?;
    let (prog, types) = check::analyze(&r.modules, false, &r.host_names).result.map_err(|ds| ds.into_iter().map(|d| r.demangle(d)).collect::<Vec<_>>())?;
    native::generate(&r.modules, &prog, &types)
        .map(|n| n.source)
        .map_err(|m| vec![Diag { file: path.display().to_string(), line: 0, col: 0, msg: m }])
}
