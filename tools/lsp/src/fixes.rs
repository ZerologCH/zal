//! Compiler fix hints as LSP quick fixes (`textDocument/codeAction`).
//!
//! Only hints with a mechanical edit become code actions; the rest stay in the
//! diagnostic (`data.hint`).

use serde_json::{json, Value};
use zal_compiler::ast::{FuncKind, Item};
use zal_compiler::lexer::{lex, Tok, Token};

use crate::index::Ctx;
use crate::text::{char_to_utf16, find_word, line_of, path_to_uri};

/// One edit in a file: 0-based line, char columns.
#[derive(Clone, Debug)]
pub struct Edit {
    pub uri: String,
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub text: String,
}

pub struct Fix {
    pub title: String,
    pub edits: Vec<Edit>,
    pub preferred: bool,
}

/// Source text of a file (open buffer or disk).
pub type Source<'a> = dyn Fn(&std::path::Path) -> Option<String> + 'a;

pub fn to_json(f: &Fix, diag: &Value, texts: &dyn Fn(&str) -> String) -> Value {
    let mut changes = serde_json::Map::new();
    for e in &f.edits {
        let text = texts(&e.uri);
        let l = line_of(&text, e.line);
        let r = json!({"start": {"line": e.line, "character": char_to_utf16(l, e.start)}, "end": {"line": e.line, "character": char_to_utf16(l, e.end)}});
        changes.entry(e.uri.clone()).or_insert_with(|| json!([])).as_array_mut().unwrap().push(json!({"range": r, "newText": e.text}));
    }
    json!({"title": f.title, "kind": "quickfix", "diagnostics": [diag], "isPreferred": f.preferred, "edit": {"changes": changes}})
}

fn tick(s: &str, n: usize) -> Option<String> {
    s.split('`').nth(2 * n + 1).map(str::to_string)
}

/// Char column (0-based) just after the token at `i`.
fn tok_end(text: &str, t: &Token) -> usize {
    let l = line_of(text, t.line as usize - 1);
    t.col as usize - 1 + crate::text::token_len(l, t.col as usize - 1)
}

/// Edit that adds effect `eff` to the `requires` clause of function `fname`.
fn add_requires(uri: &str, text: &str, ctx: &Ctx, fname: &str, eff: &str) -> Option<Edit> {
    let (u, item) = ctx.lookup(0, fname)?;
    if u != 0 {
        return None;
    }
    let Item::Func(f) = item else { return None };
    let toks = lex(text, "lsp").ok()?;
    // The declaration's name token, then scan the header up to the body `{`.
    let mut i = toks.iter().position(|t| t.line == f.line && t.tok == Tok::Ident(f.name.clone()))?;
    let mut depth = 0i32;
    let mut last_req: Option<usize> = None;
    let mut in_req = false;
    while i < toks.len() {
        match &toks[i].tok {
            Tok::Sym("(") | Tok::Sym("<") => depth += 1,
            Tok::Sym(")") | Tok::Sym(">") => depth -= 1,
            Tok::Kw("requires") => in_req = true,
            Tok::Kw("budget") => {
                in_req = false;
                // Skip the budget block.
                while i < toks.len() && toks[i].tok != Tok::Sym("}") {
                    i += 1;
                }
            }
            Tok::Sym("{") if depth == 0 => {
                let line = toks[i].line as usize - 1;
                return Some(match last_req {
                    Some(j) => {
                        let t = &toks[j];
                        let c = tok_end(text, t);
                        Edit { uri: uri.into(), line: t.line as usize - 1, start: c, end: c, text: format!(", {eff}") }
                    }
                    None => {
                        let c = toks[i].col as usize - 1;
                        let before = line_of(text, line).chars().take(c).collect::<String>();
                        let sep = if before.ends_with(' ') { "" } else { " " };
                        Edit { uri: uri.into(), line, start: c, end: c, text: format!("{sep}requires {eff} ") }
                    }
                });
            }
            Tok::Ident(_) | Tok::Sym("*") if in_req => last_req = Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Quick fixes for one diagnostic.
/// `line`/`start`/`end`: 0-based diagnostic range in chars on one line.
#[allow(clippy::too_many_arguments)]
pub fn fixes(uri: &str, text: &str, ctx: Option<&Ctx>, msg: &str, hint: &str, line: usize, start: usize, end: usize, source: &Source) -> Vec<Fix> {
    let mut out = vec![];
    let edit = |l: usize, s: usize, e: usize, t: &str| Edit { uri: uri.into(), line: l, start: s, end: e, text: t.into() };
    // "did you mean `x`?" — replace the word under the diagnostic.
    if let Some(rest) = hint.strip_prefix("did you mean `") {
        let sug = rest.split('`').next().unwrap_or("");
        let word = line_of(text, line).chars().skip(start).take(end - start).collect::<String>();
        let repl = if word.contains('.') { sug.to_string() } else { sug.rsplit('.').next().unwrap_or(sug).to_string() };
        if !repl.is_empty() && end > start {
            out.push(Fix { title: format!("Replace with `{repl}`"), edits: vec![edit(line, start, end, &repl)], preferred: true });
        }
    }
    // "add `requires e` to `f`"
    if let (Some(ctx), Some(rest)) = (ctx, hint.strip_prefix("add `requires ")) {
        let eff = rest.split('`').next().unwrap_or("");
        let f = tick(hint, 1).unwrap_or_default();
        if let Some(e) = add_requires(uri, text, ctx, &f, eff) {
            out.push(Fix { title: format!("Add `requires {eff}` to `{f}`"), edits: vec![e], preferred: true });
        }
    }
    // "change `fn f` to `task f` and add `requires e`"
    if let (Some(ctx), Some(rest)) = (ctx, hint.strip_prefix("change `fn ")) {
        let f = rest.split('`').next().unwrap_or("");
        if let Some((0, Item::Func(fd))) = ctx.lookup(0, f) {
            let l = fd.line as usize - 1;
            if let Some(c) = find_word(line_of(text, l), "fn", 0) {
                let mut edits = vec![edit(l, c, c + 2, "task")];
                if let Some(eff) = hint.split("add `requires ").nth(1).and_then(|r| r.split('`').next()) {
                    if let Some(e) = add_requires(uri, text, ctx, f, eff) {
                        edits.push(e);
                    }
                }
                out.push(Fix { title: format!("Make `{f}` a task"), edits, preferred: true });
            }
        }
    }
    // Budgets only on workflows.
    if hint.starts_with("change the function to a `workflow`") {
        let l = line_of(text, line);
        if let Some(c) = find_word(l, "task", 0) {
            out.push(Fix { title: "Make it a workflow".into(), edits: vec![edit(line, c, c + 4, "workflow")], preferred: false });
        } else if let Some(c) = find_word(l, "fn", 0) {
            out.push(Fix { title: "Make it a workflow".into(), edits: vec![edit(line, c, c + 2, "workflow")], preferred: false });
        }
    }
    // "declare it with `let mut x = ...`"
    if hint.starts_with("declare it with `let mut ") {
        let name = tick(msg, 0).unwrap_or_default();
        if let Some(l) = ctx.and_then(|c| c.local(&name, line as u32 + 1)) {
            let ll = l.line as usize - 1;
            if let Some(c) = find_word(line_of(text, ll), "let", 0) {
                out.push(Fix { title: format!("Make `{name}` mutable"), edits: vec![edit(ll, c + 3, c + 3, " mut")], preferred: true });
            }
        }
    }
    // "insert `x` here"
    if let Some(rest) = hint.strip_prefix("insert `") {
        let tok = rest.split('`').next().unwrap_or("");
        out.push(Fix { title: format!("Insert `{tok}`"), edits: vec![edit(line, start, start, tok)], preferred: true });
    }
    // Missing module header.
    if hint.starts_with("add `module <name>`") {
        let stem = uri.rsplit('/').next().and_then(|f| f.strip_suffix(".zal")).unwrap_or("main");
        out.push(Fix { title: format!("Add `module {stem}`"), edits: vec![edit(0, 0, 0, &format!("module {stem}\n\n"))], preferred: true });
    }
    // "wrap the call in `checkpoint ...`": single-line calls only.
    if hint.starts_with("wrap the call in `checkpoint") {
        let f = tick(msg, 0).unwrap_or_default();
        let fl = f.rsplit('.').next().unwrap_or(&f).to_string();
        let l = line_of(text, line);
        let cs: Vec<char> = l.chars().collect();
        if let Some(s) = find_word(l, &fl, 0) {
            // Include an `alias.` qualifier before the name.
            let mut s0 = s;
            if f.contains('.') {
                let q = f.len() - fl.len();
                s0 = s.saturating_sub(q);
            }
            let mut i = s + fl.chars().count();
            if cs.get(i) == Some(&'(') {
                let mut depth = 0;
                while i < cs.len() {
                    match cs[i] {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                if i < cs.len() {
                    let call: String = cs[s0..=i].iter().collect();
                    out.push(Fix { title: format!("Wrap `{fl}` in a checkpoint"), edits: vec![edit(line, s0, i + 1, &format!("checkpoint \"{fl}\" {{ {call} }}"))], preferred: true });
                }
            }
        }
    }
    // "mark it public in \"path\"": edit the other module.
    if let (Some(ctx), true) = (ctx, hint.starts_with("mark it public in")) {
        let member = tick(msg, 0).unwrap_or_default();
        let alias = tick(msg, 1).unwrap_or_default();
        if let Some((t, _)) = ctx.alias(0, &alias) {
            let tm = &ctx.loaded.units[t].ast;
            if let Some(item) = tm.items.iter().find(|i| i.name() == member && !matches!(i, Item::Func(f) if f.kind == FuncKind::Test)) {
                let path = ctx.file_of(t);
                if let Some(src) = source(&path) {
                    let l = item.line() as usize - 1;
                    let lt = line_of(&src, l);
                    let kw = ["fn", "task", "workflow", "type", "struct", "enum", "extern"].iter().filter_map(|k| find_word(lt, k, 0)).min();
                    if let Some(c) = kw {
                        let e = Edit { uri: path_to_uri(&path), line: l, start: c, end: c, text: "pub ".into() };
                        out.push(Fix { title: format!("Make `{member}` public in {}", path.display()), edits: vec![e], preferred: true });
                    }
                }
            }
        }
    }
    out
}
