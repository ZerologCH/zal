//! Request dispatch, open documents and diagnostics.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use zal_compiler::modules::{normalize, Loaded};
use zal_compiler::{hints, Diag, LocalInfo};

use crate::fixes;
use crate::index::{Ctx, Sym};
use zal_compiler::ast::Item;
use crate::rpc::write_message;
use crate::text::{chain_at, char_to_utf16, find_word, in_code, line_of, path_to_uri, token_len, uri_to_path, utf16_to_char};

struct Doc {
    text: String,
    path: PathBuf,
}

/// Result of the last check of one document.
#[derive(Default)]
struct Checked {
    /// Last successfully loaded module graph (kept across syntax errors).
    loaded: Option<Loaded>,
    locals: Vec<LocalInfo>,
    /// Published diagnostics (LSP JSON), for code actions.
    diags: Vec<Value>,
}

pub struct Server<W: Write> {
    out: W,
    docs: HashMap<String, Doc>,
    checked: HashMap<String, Checked>,
    root: Option<PathBuf>,
    initialized: bool,
    shutdown: bool,
}

pub enum Flow {
    Continue,
    Exit(i32),
}

const SERVER_NOT_INITIALIZED: i64 = -32002;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
/// LSP `RequestFailed`: the request was valid but cannot be carried out.
const REQUEST_FAILED: i64 = -32803;
const SUPPORTED: &[&str] = &["textDocument/hover", "textDocument/definition", "textDocument/completion", "textDocument/formatting", "textDocument/codeAction", "textDocument/rename", "textDocument/prepareRename"];

impl<W: Write> Server<W> {
    pub fn new(out: W) -> Self {
        Server { out, docs: HashMap::new(), checked: HashMap::new(), root: None, initialized: false, shutdown: false }
    }

    fn send(&mut self, v: Value) -> io::Result<()> {
        write_message(&mut self.out, &v)
    }

    fn reply(&mut self, id: &Value, result: Value) -> io::Result<()> {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    fn error(&mut self, id: &Value, code: i64, msg: &str) -> io::Result<()> {
        self.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}}))
    }

    fn notify(&mut self, method: &str, params: Value) -> io::Result<()> {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    pub fn handle(&mut self, msg: Value) -> io::Result<Flow> {
        let Some(method) = msg.get("method").and_then(Value::as_str).map(str::to_string) else {
            return Ok(Flow::Continue); // a response to a server request; none are sent
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let id = msg.get("id").cloned();
        if method == "exit" {
            return Ok(Flow::Exit(if self.shutdown { 0 } else { 1 }));
        }
        let Some(id) = id else {
            self.notification(&method, &params)?;
            return Ok(Flow::Continue);
        };
        if method != "initialize" && !self.initialized {
            self.error(&id, SERVER_NOT_INITIALIZED, "server not initialized")?;
            return Ok(Flow::Continue);
        }
        if self.shutdown {
            self.error(&id, INVALID_REQUEST, "server is shutting down")?;
            return Ok(Flow::Continue);
        }
        let result = match method.as_str() {
            "initialize" => Some(self.initialize(&params)),
            "shutdown" => {
                self.shutdown = true;
                Some(Value::Null)
            }
            "textDocument/hover" => self.hover(&params),
            "textDocument/definition" => self.definition(&params),
            "textDocument/completion" => self.completion(&params),
            "textDocument/formatting" => self.formatting(&params),
            "textDocument/codeAction" => self.code_action(&params),
            "textDocument/prepareRename" => self.prepare_rename(&params),
            "textDocument/rename" => match self.rename(&params) {
                Ok(v) => Some(v),
                Err(m) => {
                    self.error(&id, REQUEST_FAILED, &m)?;
                    return Ok(Flow::Continue);
                }
            },
            _ => None,
        };
        match result {
            Some(r) => self.reply(&id, r)?,
            None if method.starts_with("textDocument/") && SUPPORTED.contains(&method.as_str()) => self.error(&id, INVALID_PARAMS, "missing textDocument or position")?,
            None => self.error(&id, METHOD_NOT_FOUND, &format!("method not supported: {method}"))?,
        }
        Ok(Flow::Continue)
    }

    fn initialize(&mut self, p: &Value) -> Value {
        self.initialized = true;
        let root = p.get("rootUri").and_then(Value::as_str).or_else(|| p.pointer("/workspaceFolders/0/uri").and_then(Value::as_str));
        self.root = root.and_then(uri_to_path).or_else(|| p.get("rootPath").and_then(Value::as_str).map(PathBuf::from));
        json!({
            "capabilities": {
                "textDocumentSync": {"openClose": true, "change": 1, "save": {"includeText": false}},
                "hoverProvider": true,
                "definitionProvider": true,
                "completionProvider": {"triggerCharacters": ["."], "resolveProvider": false},
                "documentFormattingProvider": true,
                "codeActionProvider": {"codeActionKinds": ["quickfix"]},
                "renameProvider": {"prepareProvider": true}
            },
            "serverInfo": {"name": "zal-lsp", "version": env!("CARGO_PKG_VERSION")}
        })
    }

    fn notification(&mut self, method: &str, p: &Value) -> io::Result<()> {
        if !self.initialized && method != "initialized" {
            return Ok(());
        }
        let uri = p.pointer("/textDocument/uri").and_then(Value::as_str).unwrap_or("").to_string();
        match method {
            "textDocument/didOpen" => {
                let text = p.pointer("/textDocument/text").and_then(Value::as_str).unwrap_or("").to_string();
                let Some(path) = uri_to_path(&uri) else { return Ok(()) };
                self.docs.insert(uri.clone(), Doc { text, path });
                self.recheck_all(&uri)?;
            }
            "textDocument/didChange" => {
                // Full sync: the last change holds the whole text.
                if let Some(text) = p.get("contentChanges").and_then(Value::as_array).and_then(|a| a.last()).and_then(|c| c.get("text")).and_then(Value::as_str) {
                    if let Some(d) = self.docs.get_mut(&uri) {
                        d.text = text.to_string();
                    }
                }
                self.recheck_all(&uri)?;
            }
            "textDocument/didSave" => self.recheck_all(&uri)?,
            "textDocument/didClose" => {
                self.docs.remove(&uri);
                self.checked.remove(&uri);
                self.notify("textDocument/publishDiagnostics", json!({"uri": uri, "diagnostics": []}))?;
                let others: Vec<String> = self.docs.keys().cloned().collect();
                for o in others {
                    self.check(&o)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Check `first`, then every other open document (they may import it).
    fn recheck_all(&mut self, first: &str) -> io::Result<()> {
        if !self.docs.contains_key(first) {
            return Ok(());
        }
        self.check(first)?;
        let others: Vec<String> = self.docs.keys().filter(|u| *u != first).cloned().collect();
        for o in others {
            self.check(&o)?;
        }
        Ok(())
    }

    fn roots(&self, file: &Path) -> Vec<PathBuf> {
        let mut roots = vec![file.parent().map(Path::to_path_buf).unwrap_or_default()];
        if let Some(r) = &self.root {
            roots.push(r.join("zal-src"));
            roots.push(r.clone());
        }
        roots.push(PathBuf::from("zal-src"));
        if let Ok(p) = std::env::var("ZAL_PATH") {
            roots.extend(std::env::split_paths(&p));
        }
        roots
    }

    fn open_texts(&self) -> HashMap<PathBuf, String> {
        self.docs.values().map(|d| (normalize(&d.path), d.text.clone())).collect()
    }

    fn check(&mut self, uri: &str) -> io::Result<()> {
        let Some(doc) = self.docs.get(uri) else { return Ok(()) };
        let path = doc.path.clone();
        let text = doc.text.clone();
        let open = self.open_texts();
        let mut read = |p: &Path| match open.get(&normalize(p)) {
            Some(t) => Ok(t.clone()),
            None => std::fs::read_to_string(p),
        };
        let a = zal_compiler::analyze_with(&path, &self.roots(&path), &mut read);
        let me = normalize(&path);
        let mods: Vec<zal_compiler::ast::Module> = a.loaded.as_ref().map(|l| l.units.iter().map(|u| u.ast.clone()).collect()).unwrap_or_default();
        let mut diags = vec![];
        for d in &a.diags {
            diags.push(self.lsp_diag(d, &me, &text, a.loaded.as_ref(), &mods));
        }
        let entry = self.checked.entry(uri.to_string()).or_default();
        // Keep the last good picture while the user is mid-edit.
        if a.resolved.is_some() {
            entry.locals = a.locals;
        }
        if a.loaded.is_some() {
            entry.loaded = a.loaded;
        }
        entry.diags = diags.clone();
        self.notify("textDocument/publishDiagnostics", json!({"uri": uri, "diagnostics": diags}))
    }

    /// LSP diagnostic. Problems in other files are shown on the import that
    /// leads to them, with the real location as related information.
    fn lsp_diag(&self, d: &Diag, me: &Path, text: &str, loaded: Option<&Loaded>, mods: &[zal_compiler::ast::Module]) -> Value {
        let hint = hints::hint(d, mods);
        let code = hints::code(&d.msg);
        let in_me = d.file.is_empty() || normalize(Path::new(&d.file)) == me;
        let (range, msg, related) = if in_me {
            (range_of(text, d), d.msg.clone(), None)
        } else {
            let line = self.import_line(d, loaded, text);
            let l = line_of(text, line);
            let s = l.len() - l.trim_start().len();
            let r = json!({"start": {"line": line, "character": char_to_utf16(l, s)}, "end": {"line": line, "character": char_to_utf16(l, l.chars().count())}});
            let other = Path::new(&d.file);
            let other_text = std::fs::read_to_string(other).unwrap_or_default();
            let rel = json!([{"location": {"uri": path_to_uri(&normalize(other)), "range": range_of(&other_text, d)}, "message": d.msg}]);
            (r, format!("in imported module {}:{}: {}", d.file, d.line, d.msg), Some(rel))
        };
        let mut v = json!({"range": range, "severity": 1, "code": code, "source": "zal", "message": msg, "data": {"hint": hint}});
        if let Some(r) = related {
            v["relatedInformation"] = r;
        }
        v
    }

    /// 0-based line of the import in the open document through which `d.file` is reached.
    fn import_line(&self, d: &Diag, loaded: Option<&Loaded>, text: &str) -> usize {
        let target = normalize(Path::new(&d.file));
        if let Some(l) = loaded {
            let entry = &l.units[0];
            let reaches = |start: usize| {
                let mut seen = vec![false; l.units.len()];
                let mut stack = vec![start];
                while let Some(u) = stack.pop() {
                    if std::mem::replace(&mut seen[u], true) {
                        continue;
                    }
                    if normalize(&l.units[u].path) == target {
                        return true;
                    }
                    stack.extend(l.units[u].uses.iter().chain(&l.units[u].legacy));
                }
                false
            };
            for (i, u) in entry.ast.uses.iter().enumerate() {
                if reaches(entry.uses[i]) {
                    return u.line as usize - 1;
                }
            }
            for (i, (_, line)) in entry.ast.imports.iter().enumerate() {
                if reaches(entry.legacy[i]) {
                    return *line as usize - 1;
                }
            }
        }
        // Not loaded (the import itself failed): first import line naming the file.
        let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        text.lines().position(|l| l.trim_start().starts_with("import") && l.contains(stem)).or_else(|| text.lines().position(|l| l.trim_start().starts_with("import"))).unwrap_or(0)
    }

    fn pos(p: &Value) -> Option<(String, usize, usize)> {
        let uri = p.pointer("/textDocument/uri")?.as_str()?.to_string();
        let line = p.pointer("/position/line")?.as_u64()? as usize;
        let ch = p.pointer("/position/character")?.as_u64()? as usize;
        Some((uri, line, ch))
    }

    fn ctx(&self, uri: &str) -> Option<Ctx<'_>> {
        let c = self.checked.get(uri)?;
        let loaded = c.loaded.as_ref()?;
        Some(Ctx { loaded, locals: &c.locals, file: loaded.units[0].ast.file.clone() })
    }

    fn hover(&self, p: &Value) -> Option<Value> {
        let (uri, line, ch) = Self::pos(p)?;
        let (Some(doc), Some(ctx)) = (self.docs.get(&uri), self.ctx(&uri)) else { return Some(Value::Null) };
        let l = line_of(&doc.text, line);
        let ci = utf16_to_char(l, ch);
        let Some((chain, s, e)) = chain_at(l, ci) else { return Some(Value::Null) };
        let Some(sym) = ctx.resolve(&chain, line as u32 + 1, l) else { return Some(Value::Null) };
        Some(json!({
            "contents": {"kind": "markdown", "value": ctx.hover(&sym)},
            "range": {"start": {"line": line, "character": char_to_utf16(l, s)}, "end": {"line": line, "character": char_to_utf16(l, e)}}
        }))
    }

    fn text_of(&self, path: &Path) -> Option<String> {
        let n = normalize(path);
        self.docs.values().find(|d| normalize(&d.path) == n).map(|d| d.text.clone()).or_else(|| std::fs::read_to_string(path).ok())
    }

    fn definition(&self, p: &Value) -> Option<Value> {
        let (uri, line, ch) = Self::pos(p)?;
        let (Some(doc), Some(ctx)) = (self.docs.get(&uri), self.ctx(&uri)) else { return Some(Value::Null) };
        let l = line_of(&doc.text, line);
        let ci = utf16_to_char(l, ch);
        // On an import path: the module file.
        if l.trim_start().starts_with("import") {
            if let Some(u) = ctx.loaded.units[0].ast.uses.iter().position(|u| u.line as usize == line + 1) {
                let t = ctx.loaded.units[0].uses[u];
                let q0 = l.find('"').map(|b| l[..b].chars().count()).unwrap_or(usize::MAX);
                let q1 = l.rfind('"').map(|b| l[..b].chars().count()).unwrap_or(0);
                if ci >= q0 && ci <= q1 {
                    let path = normalize(&ctx.file_of(t));
                    return Some(json!({"uri": path_to_uri(&path), "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}}));
                }
            }
        }
        let Some((chain, _, _)) = chain_at(l, ci) else { return Some(Value::Null) };
        let Some(sym) = ctx.resolve(&chain, line as u32 + 1, l) else { return Some(Value::Null) };
        let Some((unit, dline, name)) = ctx.definition(&sym) else { return Some(Value::Null) };
        let path = if unit == 0 { doc.path.clone() } else { ctx.file_of(unit) };
        let text = if unit == 0 { doc.text.clone() } else { self.text_of(&path).unwrap_or_default() };
        let tl = line_of(&text, dline.saturating_sub(1) as usize);
        let skip = ["fn", "task", "workflow", "type", "struct", "enum", "extern", "let", "for", "pub", "mut"];
        let mut c = find_word(tl, &name, 0);
        // Skip a keyword-equal name match (`fn fn_x` cannot happen; `type T` can).
        if skip.contains(&name.as_str()) {
            c = c.and_then(|c0| find_word(tl, &name, c0 + 1));
        }
        let c = c.unwrap_or(0);
        let r = json!({"start": {"line": dline.saturating_sub(1), "character": char_to_utf16(tl, c)}, "end": {"line": dline.saturating_sub(1), "character": char_to_utf16(tl, c + name.chars().count())}});
        Some(json!({"uri": path_to_uri(&normalize(&path)), "range": r}))
    }

    /// The symbol under the cursor as a rename target: its definition key
    /// (file, line, name), the word's range and the symbol kind check.
    fn rename_target(&self, p: &Value) -> Result<(String, (PathBuf, u32, String), Value), String> {
        let (uri, line, ch) = Self::pos(p).ok_or("missing textDocument or position")?;
        let doc = self.docs.get(&uri).ok_or("document is not open")?;
        let ctx = self.ctx(&uri).ok_or("the program does not load; fix the import errors first")?;
        let l = line_of(&doc.text, line);
        let ci = utf16_to_char(l, ch);
        if !in_code(l, ci) {
            return Err("nothing to rename inside a comment or string".into());
        }
        let (chain, s, e) = chain_at(l, ci).ok_or("no name at the cursor")?;
        let sym = ctx.resolve(&chain, line as u32 + 1, l).ok_or("no ZAL declaration found for this name")?;
        match &sym {
            Sym::Builtin(_) | Sym::Keyword(_) => return Err("builtins and keywords cannot be renamed".into()),
            Sym::Alias { .. } => return Err("rename an import alias by editing its `as` clause".into()),
            Sym::Effect { .. } | Sym::Item { item: Item::Extern { .. }, .. } => return Err("an extern's name is the host operation's name; rename it in the host first".into()),
            Sym::Field { .. } => return Err("renaming record fields is not supported yet".into()),
            _ => {}
        }
        let (unit, dline, name) = ctx.definition(&sym).ok_or("no declaration for this name")?;
        let path = if unit == 0 { normalize(&doc.path) } else { normalize(&ctx.file_of(unit)) };
        let range = json!({"start": {"line": line, "character": char_to_utf16(l, s)}, "end": {"line": line, "character": char_to_utf16(l, e)}});
        Ok((name.clone(), (path, dline, name), range))
    }

    fn prepare_rename(&self, p: &Value) -> Option<Value> {
        match self.rename_target(p) {
            Ok((name, _, range)) => Some(json!({"range": range, "placeholder": name})),
            Err(_) => Some(Value::Null),
        }
    }

    /// Rename a declaration and every reference in the program of the open
    /// file (the entry and all modules it loads). Each occurrence is resolved
    /// in its own file and only renamed when it means the same declaration.
    fn rename(&self, p: &Value) -> Result<Value, String> {
        let new = p.get("newName").and_then(Value::as_str).ok_or("missing newName")?.to_string();
        if !new.starts_with(|c: char| c.is_alphabetic() || c == '_') || !new.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Err(format!("`{new}` is not a valid ZAL name"));
        }
        if zal_compiler::lexer::KEYWORDS.contains(&new.as_str()) {
            return Err(format!("`{new}` is a keyword"));
        }
        let (old, key, _) = self.rename_target(p)?;
        if new == old {
            return Ok(json!({"changes": {}}));
        }
        let (uri, _, _) = Self::pos(p).ok_or("missing position")?;
        let ctx = self.ctx(&uri).ok_or("program not loaded")?;
        // A clash with another declaration of the same module would change
        // what other references mean.
        let def_unit = (0..ctx.loaded.units.len()).find(|&u| normalize(&self.unit_path(&uri, &ctx, u)) == key.0);
        if let Some(u) = def_unit {
            if ctx.loaded.units[u].ast.items.iter().any(|i| i.name() == new) {
                return Err(format!("`{new}` is already declared in this module"));
            }
        }
        let open = self.open_texts();
        let mut changes = serde_json::Map::new();
        for u in 0..ctx.loaded.units.len() {
            let path = self.unit_path(&uri, &ctx, u);
            let text = self.text_of(&path).unwrap_or_default();
            if !text.contains(old.as_str()) {
                continue;
            }
            // Resolve occurrences with this file as the entry.
            let mut read = |q: &Path| match open.get(&normalize(q)) {
                Some(t) => Ok(t.clone()),
                None => std::fs::read_to_string(q),
            };
            let a = zal_compiler::analyze_with(&path, &self.roots(&path), &mut read);
            let Some(loaded) = a.loaded.as_ref() else { continue };
            let fctx = Ctx { loaded, locals: &a.locals, file: loaded.units[0].ast.file.clone() };
            let mut edits = vec![];
            for (li, l) in text.lines().enumerate() {
                let mut from = 0;
                while let Some(c) = find_word(l, &old, from) {
                    from = c + 1;
                    if !in_code(l, c) {
                        continue;
                    }
                    let Some((chain, s, e)) = chain_at(l, c) else { continue };
                    let hit = match fctx.resolve(&chain, li as u32 + 1, l).and_then(|sym| fctx.definition(&sym)) {
                        Some((du, dl, dn)) => {
                            let dp = if du == 0 { normalize(&path) } else { normalize(&fctx.file_of(du)) };
                            (dp, dl, dn) == key
                        }
                        // The declaration itself (`enum E { Low }` variants
                        // do not resolve on their own line).
                        None => normalize(&path) == key.0 && li as u32 + 1 == key.1,
                    };
                    if hit {
                        edits.push(json!({"range": {"start": {"line": li, "character": char_to_utf16(l, s)}, "end": {"line": li, "character": char_to_utf16(l, e)}}, "newText": new}));
                    }
                }
            }
            if !edits.is_empty() {
                changes.insert(path_to_uri(&normalize(&path)), Value::Array(edits));
            }
        }
        Ok(json!({"changes": changes}))
    }

    fn unit_path(&self, uri: &str, ctx: &Ctx<'_>, u: usize) -> PathBuf {
        if u == 0 {
            self.docs.get(uri).map(|d| d.path.clone()).unwrap_or_default()
        } else {
            ctx.file_of(u)
        }
    }

    fn completion(&self, p: &Value) -> Option<Value> {
        let (uri, line, ch) = Self::pos(p)?;
        let (Some(doc), Some(ctx)) = (self.docs.get(&uri), self.ctx(&uri)) else { return Some(json!([])) };
        let l = line_of(&doc.text, line);
        let ci = utf16_to_char(l, ch);
        let before: String = l.chars().take(ci).collect();
        Some(json!({"isIncomplete": false, "items": ctx.complete(&before, line as u32 + 1)}))
    }

    fn formatting(&self, p: &Value) -> Option<Value> {
        let uri = p.pointer("/textDocument/uri").and_then(Value::as_str)?;
        let Some(doc) = self.docs.get(uri) else { return Some(Value::Null) };
        Some(match zal_compiler::fmt::format_source(&doc.text, &doc.path.display().to_string()) {
            Ok(out) if out == doc.text => json!([]),
            Ok(out) => {
                let lines: Vec<&str> = doc.text.split('\n').collect();
                let last = lines.len() - 1;
                let end = char_to_utf16(lines[last], lines[last].chars().count());
                json!([{"range": {"start": {"line": 0, "character": 0}, "end": {"line": last, "character": end}}, "newText": out}])
            }
            // Unparseable input is left alone; diagnostics already report it.
            Err(_) => Value::Null,
        })
    }

    fn code_action(&self, p: &Value) -> Option<Value> {
        let uri = p.pointer("/textDocument/uri").and_then(Value::as_str)?;
        let Some(doc) = self.docs.get(uri) else { return Some(json!([])) };
        let ctx = self.ctx(uri);
        let req = p.pointer("/context/diagnostics").and_then(Value::as_array).cloned().unwrap_or_default();
        let published = self.checked.get(uri).map(|c| c.diags.clone()).unwrap_or_default();
        let range = p.get("range").cloned().unwrap_or(Value::Null);
        // Diagnostics named by the client, or every published one in the range.
        let diags: Vec<Value> = if req.is_empty() {
            let (a, b) = (range.pointer("/start/line").and_then(Value::as_u64).unwrap_or(0), range.pointer("/end/line").and_then(Value::as_u64).unwrap_or(u64::MAX));
            published.into_iter().filter(|d| d.pointer("/range/start/line").and_then(Value::as_u64).is_some_and(|l| l >= a && l <= b)).collect()
        } else {
            req
        };
        let source = |path: &Path| self.text_of(path);
        let texts = |u: &str| if u == uri { doc.text.clone() } else { uri_to_path(u).and_then(|p| self.text_of(&p)).unwrap_or_default() };
        let mut out = vec![];
        for d in diags {
            let msg = d.get("message").and_then(Value::as_str).unwrap_or("");
            // The hint comes from our own published copy when the client dropped `data`.
            let hint = d.pointer("/data/hint").and_then(Value::as_str).map(str::to_string).or_else(|| {
                self.checked.get(uri).and_then(|c| c.diags.iter().find(|x| x.get("message") == d.get("message")).and_then(|x| x.pointer("/data/hint")).and_then(Value::as_str).map(str::to_string))
            });
            let Some(hint) = hint else { continue };
            let line = d.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0) as usize;
            let lt = line_of(&doc.text, line);
            let s = utf16_to_char(lt, d.pointer("/range/start/character").and_then(Value::as_u64).unwrap_or(0) as usize);
            let e = utf16_to_char(lt, d.pointer("/range/end/character").and_then(Value::as_u64).unwrap_or(0) as usize);
            for f in fixes::fixes(uri, &doc.text, ctx.as_ref(), msg, &hint, line, s, e, &source) {
                out.push(fixes::to_json(&f, &d, &texts));
            }
        }
        Some(Value::Array(out))
    }
}

/// Range of a diagnostic in `text`: the token at its column, else the first
/// backticked name of the message found on the line, else the whole line.
pub fn range_of(text: &str, d: &Diag) -> Value {
    let line = d.line.saturating_sub(1) as usize;
    let l = line_of(text, line);
    let n = l.chars().count();
    let (s, e) = if d.line == 0 {
        (0, 0)
    } else if d.col > 0 {
        let s = (d.col as usize - 1).min(n);
        (s, (s + token_len(l, s).max(1)).min(n.max(s)))
    } else {
        let names: Vec<String> = d.msg.split('`').skip(1).step_by(2).map(str::to_string).collect();
        let found = names.iter().find_map(|w| {
            let last = w.rsplit('.').next().unwrap_or(w);
            let start = l.find(w.as_str()).map(|b| l[..b].chars().count()).filter(|&c| find_word(l, w.split('.').next().unwrap_or(w), c) == Some(c));
            match start {
                Some(c) => Some((c, c + w.chars().count())),
                None => find_word(l, last, 0).map(|c| (c, c + last.chars().count())),
            }
        });
        found.unwrap_or_else(|| {
            let s = n - l.trim_start().chars().count();
            (s, n)
        })
    };
    json!({"start": {"line": line, "character": char_to_utf16(l, s)}, "end": {"line": line, "character": char_to_utf16(l, e)}})
}
