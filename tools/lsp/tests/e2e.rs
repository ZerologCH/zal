//! End to end: the `zal-lsp` binary driven over real pipes with a JSON-RPC
//! session (initialize → didOpen with an error → publishDiagnostics +
//! codeAction → fixed file → hover, definition, completion, formatting →
//! shutdown → exit).

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

const TOOLS: &str = "module lib.tools

pub extern tool build(repo: Str) -> Result<Str, Str>
pub extern tool deploy(artifact: Str, key: Secret<Str>) -> Result<Str, Str>
pub extern secret token() -> Secret<Str>

pub task ship(key: Secret<Str>, artifact: Str) -> Result<Str, Str>
    requires tool.deploy
{
    checkpoint \"deploy\" { deploy(artifact, key) }
}

fn internal() -> Int {
    1
}
";

const CFG: &str = "module lib.cfg

pub type Config = { name: Str, retries: Int }
";

const GOOD: &str = "module app

import \"lib/tools.zal\" as tools
import \"lib/cfg.zal\" as cfg { Config }

workflow release(repo: Str) -> Result<Str, Str>
    requires tool.build, tool.deploy, secret.token
{
    let key = tools.token()
    let c = Config { name: repo, retries: 2 }
    let art = checkpoint \"build\" { tools.build(c.name) }?
    tools.ship(key, art)
}
";

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: i64,
    /// Notifications received while waiting for responses.
    notes: Vec<Value>,
}

impl Client {
    fn start() -> Client {
        let mut child = Command::new(env!("CARGO_BIN_EXE_zal-lsp")).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("spawn zal-lsp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Client { child, stdin, stdout, next: 1, notes: vec![] }
    }

    fn send(&mut self, v: &Value) {
        let body = serde_json::to_string(v).unwrap();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut len = 0;
        loop {
            let mut line = String::new();
            assert!(self.stdout.read_line(&mut line).unwrap() > 0, "server closed stdout");
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some(v) = line.strip_prefix("Content-Length: ") {
                len = v.parse().unwrap();
            }
        }
        let mut buf = vec![0; len];
        self.stdout.read_exact(&mut buf).unwrap();
        serde_json::from_slice(&buf).unwrap()
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let m = self.recv();
            if m.get("id") == Some(&json!(id)) {
                assert!(m.get("error").is_none(), "{method} failed: {m}");
                return m["result"].clone();
            }
            self.notes.push(m);
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Next `publishDiagnostics` for `uri`.
    fn diagnostics(&mut self, uri: &str) -> Vec<Value> {
        loop {
            let m = match self.notes.iter().position(|n| n["method"] == "textDocument/publishDiagnostics" && n["params"]["uri"] == uri) {
                Some(i) => self.notes.remove(i),
                None => self.recv(),
            };
            if m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri {
                return m["params"]["diagnostics"].as_array().unwrap().clone();
            }
            if m.get("method").is_some() {
                continue;
            }
            panic!("unexpected message {m}");
        }
    }
}

fn uri(p: &Path) -> String {
    format!("file://{}", p.display())
}

fn workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("zal-lsp-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    std::fs::write(dir.join("lib/tools.zal"), TOOLS).unwrap();
    std::fs::write(dir.join("lib/cfg.zal"), CFG).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn pos(u: &str, line: usize, ch: usize) -> Value {
    json!({"textDocument": {"uri": u}, "position": {"line": line, "character": ch}})
}

/// Position of `needle` (plus `off` chars) in `text`.
fn at(text: &str, needle: &str, off: usize) -> (usize, usize) {
    for (i, l) in text.lines().enumerate() {
        if let Some(c) = l.find(needle) {
            return (i, c + off);
        }
    }
    panic!("`{needle}` not in text");
}

fn hover_text(c: &mut Client, u: &str, text: &str, needle: &str, off: usize) -> String {
    let (l, ch) = at(text, needle, off);
    let h = c.request("textDocument/hover", pos(u, l, ch));
    h["contents"]["value"].as_str().unwrap_or_else(|| panic!("no hover at `{needle}`: {h}")).to_string()
}

#[test]
fn full_session_over_pipes() {
    let dir = workspace("e2e");
    let main = dir.join("main.zal");
    let main_uri = uri(&main);
    let mut c = Client::start();

    let init = c.request("initialize", json!({"processId": null, "rootUri": uri(&dir), "capabilities": {}}));
    let caps = &init["capabilities"];
    for k in ["hoverProvider", "definitionProvider", "documentFormattingProvider"] {
        assert_eq!(caps[k], true, "{k}");
    }
    assert_eq!(caps["completionProvider"]["triggerCharacters"], json!(["."]));
    assert_eq!(caps["codeActionProvider"]["codeActionKinds"], json!(["quickfix"]));
    c.notify("initialized", json!({}));

    // 1. A file with a missing capability.
    let bad = GOOD.replace("requires tool.build, tool.deploy, secret.token", "requires tool.deploy, secret.token");
    c.notify("textDocument/didOpen", json!({"textDocument": {"uri": main_uri, "languageId": "zal", "version": 1, "text": bad}}));
    let ds = c.diagnostics(&main_uri);
    assert_eq!(ds.len(), 1, "{ds:?}");
    let d = &ds[0];
    assert_eq!(d["code"], "effect");
    assert_eq!(d["source"], "zal");
    assert!(d["message"].as_str().unwrap().contains("calling `tools.build` needs capability `tool.build`"), "{d}");
    assert_eq!(d["data"]["hint"], "add `requires tool.build` to `release`");
    // The range covers `tools.build` on its line.
    let (l, ch) = at(&bad, "tools.build", 0);
    assert_eq!(d["range"], json!({"start": {"line": l, "character": ch}, "end": {"line": l, "character": ch + "tools.build".len()}}));

    // 2. The hint as a quick fix.
    let acts = c.request("textDocument/codeAction", json!({"textDocument": {"uri": main_uri}, "range": d["range"], "context": {"diagnostics": [d]}}));
    let act = &acts.as_array().unwrap()[0];
    assert_eq!(act["kind"], "quickfix");
    assert_eq!(act["title"], "Add `requires tool.build` to `release`");
    let edit = &act["edit"]["changes"][&main_uri][0];
    assert_eq!(edit["newText"], ", tool.build");
    let (rl, rc) = at(&bad, "secret.token", "secret.token".len());
    assert_eq!(edit["range"]["start"], json!({"line": rl, "character": rc}));

    // 3. The fixed file: no diagnostics.
    let fixed = bad.replace("secret.token\n", "secret.token, tool.build\n");
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": main_uri, "version": 2}, "contentChanges": [{"text": fixed}]}));
    assert_eq!(c.diagnostics(&main_uri), Vec::<Value>::new());
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": main_uri, "version": 3}, "contentChanges": [{"text": GOOD}]}));
    assert!(c.diagnostics(&main_uri).is_empty());
    c.notify("textDocument/didSave", json!({"textDocument": {"uri": main_uri}}));
    assert!(c.diagnostics(&main_uri).is_empty());

    // 4. Hover: extern effect, durable task, secret local, record field, keyword.
    let h = hover_text(&mut c, &main_uri, GOOD, "tools.build", 7);
    assert!(h.contains("pub extern tool build(repo: Str) -> Result<Str, Str>") && h.contains("effect: `tool.build`"), "{h}");
    let h = hover_text(&mut c, &main_uri, GOOD, "tools.ship", 7);
    assert!(h.contains("pub task ship(key: Secret<Str>, artifact: Str)") && h.contains("checkpoints `\"deploy\"`") && h.contains("Secret<T>"), "{h}");
    assert!(h.contains("module `lib.tools`"), "{h}");
    let h = hover_text(&mut c, &main_uri, GOOD, "tools.ship(key", 11);
    assert!(h.contains("key: Secret<Str>"), "{h}");
    let h = hover_text(&mut c, &main_uri, GOOD, "c.name)", 2);
    assert!(h.contains("name: Str") && h.contains("field of `Config`"), "{h}");
    let h = hover_text(&mut c, &main_uri, GOOD, "checkpoint", 0);
    assert!(h.contains("durable step"), "{h}");
    let h = hover_text(&mut c, &main_uri, GOOD, "as tools", 4);
    assert!(h.contains("import \"lib/tools.zal\"") && h.contains("ship") && !h.contains("internal"), "{h}");

    // 5. Go to definition across the alias.
    let (l, ch) = at(GOOD, "tools.ship", 7);
    let def = c.request("textDocument/definition", pos(&main_uri, l, ch));
    assert_eq!(def["uri"], uri(&dir.join("lib/tools.zal")));
    let (dl, dc) = at(TOOLS, "ship(", 0);
    assert_eq!(def["range"]["start"], json!({"line": dl, "character": dc}));
    let (l, ch) = at(GOOD, "Config {", 1);
    let def = c.request("textDocument/definition", pos(&main_uri, l, ch));
    assert_eq!(def["uri"], uri(&dir.join("lib/cfg.zal")));
    let (l, ch) = at(GOOD, "key, art", 0);
    let def = c.request("textDocument/definition", pos(&main_uri, l, ch));
    assert_eq!((def["uri"].as_str().unwrap(), def["range"]["start"]["line"].as_u64().unwrap()), (main_uri.as_str(), at(GOOD, "let key", 0).0 as u64));

    // 6. Completion: members after `tools.`, fields after `c.`, keywords.
    let typing = GOOD.replace("    tools.ship(key, art)", "    tools.\n    c.\n    tools.ship(key, art)");
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": main_uri, "version": 4}, "contentChanges": [{"text": typing}]}));
    let _ = c.diagnostics(&main_uri);
    let l = typing.lines().position(|x| x == "    tools.").unwrap();
    let items = c.request("textDocument/completion", pos(&main_uri, l, 10));
    let labels: Vec<&str> = items["items"].as_array().unwrap().iter().map(|i| i["label"].as_str().unwrap()).collect();
    for want in ["build", "deploy", "token", "ship"] {
        assert!(labels.contains(&want), "missing {want}: {labels:?}");
    }
    assert!(!labels.contains(&"internal"), "private member offered: {labels:?}");
    let items = c.request("textDocument/completion", pos(&main_uri, l + 1, 6));
    let labels: Vec<&str> = items["items"].as_array().unwrap().iter().map(|i| i["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["name", "retries"]);
    let items = c.request("textDocument/completion", pos(&main_uri, l + 2, 4));
    let labels: Vec<&str> = items["items"].as_array().unwrap().iter().map(|i| i["label"].as_str().unwrap()).collect();
    for want in ["key", "art", "checkpoint", "parallel", "map_get", "Secret", "tools", "Config", "release"] {
        assert!(labels.contains(&want), "missing {want}: {labels:?}");
    }

    // 7. Formatting via `zal fmt`.
    let messy = "module app\nimport \"lib/cfg.zal\"   as cfg\nfn  f( x:Int )->Int{x+1}\n";
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": main_uri, "version": 5}, "contentChanges": [{"text": messy}]}));
    assert!(c.diagnostics(&main_uri).is_empty());
    let edits = c.request("textDocument/formatting", json!({"textDocument": {"uri": main_uri}, "options": {"tabSize": 4, "insertSpaces": true}}));
    assert_eq!(edits[0]["newText"], "module app\n\nimport \"lib/cfg.zal\" as cfg\n\nfn f(x: Int) -> Int {\n    x + 1\n}\n");

    // 8. Private access: diagnostic plus a fix in the other module.
    let private = "module app\nimport \"lib/tools.zal\" as tools\nfn f() -> Int { tools.internal() }\n";
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": main_uri, "version": 6}, "contentChanges": [{"text": private}]}));
    let ds = c.diagnostics(&main_uri);
    assert_eq!(ds[0]["code"], "module-private", "{ds:?}");
    let acts = c.request("textDocument/codeAction", json!({"textDocument": {"uri": main_uri}, "range": ds[0]["range"], "context": {"diagnostics": ds}}));
    let edit = &acts[0]["edit"]["changes"][uri(&dir.join("lib/tools.zal"))][0];
    assert_eq!(edit["newText"], "pub ");
    assert_eq!(edit["range"]["start"], json!({"line": at(TOOLS, "fn internal", 0).0, "character": 0}));

    // 9. Problems inside an imported module are shown on its import.
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": main_uri, "version": 7}, "contentChanges": [{"text": GOOD}]}));
    assert!(c.diagnostics(&main_uri).is_empty());
    let tools_uri = uri(&dir.join("lib/tools.zal"));
    let broken = TOOLS.replace("fn internal() -> Int {\n    1\n}", "fn internal() -> Int {\n    \"one\"\n}");
    c.notify("textDocument/didOpen", json!({"textDocument": {"uri": tools_uri, "languageId": "zal", "version": 1, "text": broken}}));
    let mut got_import = false;
    for _ in 0..2 {
        let m = c.recv();
        if m["params"]["uri"] == main_uri {
            let d = &m["params"]["diagnostics"][0];
            assert!(d["message"].as_str().unwrap().starts_with("in imported module"), "{d}");
            assert_eq!(d["range"]["start"]["line"], 2, "the `import \"lib/tools.zal\"` line");
            assert_eq!(d["relatedInformation"][0]["location"]["uri"], tools_uri);
            got_import = true;
        }
    }
    assert!(got_import, "main.zal shows the imported module's error");
    c.notify("textDocument/didClose", json!({"textDocument": {"uri": tools_uri}}));

    // 10. Shutdown and exit with code 0.
    assert_eq!(c.request("shutdown", Value::Null), Value::Null);
    c.notify("exit", Value::Null);
    let status = c.child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn protocol_errors() {
    let mut c = Client::start();
    // Requests before `initialize` fail with ServerNotInitialized.
    c.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "textDocument/hover", "params": {}}));
    assert_eq!(c.recv()["error"]["code"], -32002);
    c.request("initialize", json!({"capabilities": {}}));
    c.send(&json!({"jsonrpc": "2.0", "id": 7, "method": "workspace/symbol", "params": {}}));
    assert_eq!(c.recv()["error"]["code"], -32601);
    c.send(&json!({"jsonrpc": "2.0", "id": 8, "method": "textDocument/hover", "params": {}}));
    assert_eq!(c.recv()["error"]["code"], -32602);
    // `exit` without `shutdown`: exit code 1.
    c.notify("exit", Value::Null);
    assert_eq!(c.child.wait().unwrap().code(), Some(1));
}

/// ZAL 0.4 in the editor: diagnostics with the `generic` code and fix,
/// hover on generic signatures and inferred closure types, completion of
/// `BudgetError` variants, formatting of closures and budget scopes.
#[test]
fn generics_closures_and_budgets_in_the_editor() {
    let dir = workspace("w04");
    let main = dir.join("main.zal");
    let main_uri = uri(&main);
    let mut c = Client::start();
    c.request("initialize", json!({"processId": null, "rootUri": uri(&dir), "capabilities": {}}));
    c.notify("initialized", json!({}));

    let bad = "module app\nfn add<T>(a: T, b: T) -> T { a + b }\n";
    c.notify("textDocument/didOpen", json!({"textDocument": {"uri": main_uri, "languageId": "zal", "version": 1, "text": bad}}));
    let ds = c.diagnostics(&main_uri);
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert_eq!(ds[0]["code"], "generic");
    assert!(ds[0]["data"]["hint"].as_str().unwrap().contains("fn(T, T) -> T"), "{}", ds[0]);

    let good = "module app\nfn map<T, U>(xs: List<T>, f: fn(T) -> U) -> List<U> {\n    let mut out: List<U> = []\n    for x in xs {\n        out = push(out, f(x))\n    }\n    out\n}\nfn main() -> Int {\n    let double = |x: Int| x * 2\n    let ys = map(range(3), double)\n    let r = budget(max_steps: 1000) { len(ys) }\n    match r {\n        Ok(n) => n,\n        Err(e) => match e {\n            BudgetError.Steps => -1,\n            _ => -2,\n        },\n    }\n}\n";
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": main_uri, "version": 2}, "contentChanges": [{"text": good}]}));
    assert!(c.diagnostics(&main_uri).is_empty());
    let h = hover_text(&mut c, &main_uri, good, "map(range", 1);
    assert!(h.contains("fn map<T, U>(xs: List<T>, f: fn(T) -> U) -> List<U>"), "{h}");
    let h = hover_text(&mut c, &main_uri, good, "let double", 5);
    assert!(h.contains("fn(Int) -> Int"), "{h}");

    let (l, ch) = at(good, "BudgetError.Steps", "BudgetError.".len());
    let items = c.request("textDocument/completion", pos(&main_uri, l, ch));
    let labels: Vec<&str> = items["items"].as_array().unwrap().iter().filter_map(|i| i["label"].as_str()).collect();
    assert!(labels.contains(&"Tokens") && labels.contains(&"Cost"), "{labels:?}");

    let messy = "module app\nfn f() -> Int {\n    let g = |x:Int|->Int{x+1}\n    match budget(max_tokens:5){g(1)} { Ok(v) => v, Err(_) => 0 }\n}\n";
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": main_uri, "version": 3}, "contentChanges": [{"text": messy}]}));
    let edits = c.request("textDocument/formatting", json!({"textDocument": {"uri": main_uri}, "options": {"tabSize": 4, "insertSpaces": true}}));
    let out = edits[0]["newText"].as_str().unwrap();
    assert!(out.contains("let g = |x: Int| -> Int { x + 1 }") && out.contains("budget(max_tokens: 5) { g(1) }"), "{out}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Apply LSP text edits (single-line ranges, UTF-16 = chars for ASCII).
fn apply(text: &str, edits: &[Value]) -> String {
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    let mut es: Vec<&Value> = edits.iter().collect();
    es.sort_by_key(|e| (std::cmp::Reverse(e["range"]["start"]["line"].as_u64().unwrap()), std::cmp::Reverse(e["range"]["start"]["character"].as_u64().unwrap())));
    for e in es {
        let l = e["range"]["start"]["line"].as_u64().unwrap() as usize;
        let (s, t) = (e["range"]["start"]["character"].as_u64().unwrap() as usize, e["range"]["end"]["character"].as_u64().unwrap() as usize);
        lines[l].replace_range(s..t, e["newText"].as_str().unwrap());
    }
    lines.join("\n") + "\n"
}

#[test]
fn rename_across_modules_keeps_the_program_compiling() {
    let dir = workspace("rename");
    let lib = "module lib.math\n\npub type Point = { x: Int, y: Int }\n\npub fn add(a: Int, b: Int) -> Int {\n    a + b\n}\n\n// add is documented here\npub fn twice(p: Point) -> Int {\n    add(p.x, p.y) + add(p.x, p.y)\n}\n";
    std::fs::write(dir.join("lib/math.zal"), lib).unwrap();
    let main = dir.join("main.zal");
    let main_uri = uri(&main);
    let src = "module app\n\nimport \"lib/math.zal\" as math { add }\n\nfn add2(n: Int) -> Int {\n    let total = math.add(n, 2)\n    let msg = \"add\"\n    add(total, len(msg))\n}\n\nfn other(add_x: Int) -> Int {\n    add_x\n}\n";
    std::fs::write(&main, src).unwrap();
    let mut c = Client::start();
    c.request("initialize", json!({"processId": null, "rootUri": uri(&dir), "capabilities": {}}));
    c.notify("initialized", json!({}));
    c.notify("textDocument/didOpen", json!({"textDocument": {"uri": main_uri, "languageId": "zal", "version": 1, "text": src}}));
    assert!(c.diagnostics(&main_uri).is_empty());

    let (l, ch) = at(src, "math.add", "math.".len() + 1);
    let prep = c.request("textDocument/prepareRename", pos(&main_uri, l, ch));
    assert_eq!(prep["placeholder"], "add", "{prep}");
    let mut p = pos(&main_uri, l, ch);
    p["newName"] = json!("plus");
    let we = c.request("textDocument/rename", p);
    let changes = we["changes"].as_object().unwrap();
    let lib_uri = uri(&dir.join("lib/math.zal"));
    let main_new = apply(src, changes[&main_uri].as_array().unwrap());
    let lib_new = apply(lib, changes[&lib_uri].as_array().unwrap());
    // Declaration, both calls in lib; import list, qualified and bare call in main.
    assert_eq!(changes[&lib_uri].as_array().unwrap().len(), 3, "{lib_new}");
    assert_eq!(changes[&main_uri].as_array().unwrap().len(), 3, "{main_new}");
    // Comments, strings and longer names stay.
    assert!(lib_new.contains("// add is documented here"), "{lib_new}");
    assert!(main_new.contains("\"add\"") && main_new.contains("add_x") && main_new.contains("fn add2"), "{main_new}");
    std::fs::write(dir.join("lib/math.zal"), &lib_new).unwrap();
    std::fs::write(&main, &main_new).unwrap();
    zal_compiler::compile_file(&main, &[dir.clone()]).unwrap_or_else(|ds| panic!("{}\n{main_new}\n{lib_new}", ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n")));

    // A local, a clash and a builtin.
    let src2 = "module app\n\nfn f(n: Int) -> Int {\n    let total = n + 1\n    total * total\n}\n\nfn g() -> Int {\n    1\n}\n";
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": main_uri, "version": 2}, "contentChanges": [{"text": src2}]}));
    assert!(c.diagnostics(&main_uri).is_empty());
    let (l, ch) = at(src2, "total * total", 1);
    let mut p = pos(&main_uri, l, ch);
    p["newName"] = json!("sum");
    let we = c.request("textDocument/rename", p);
    let edits = we["changes"][&main_uri].as_array().unwrap();
    assert_eq!(edits.len(), 3, "let + two uses");
    let (l, ch) = at(src2, "fn f", 3);
    let mut p = pos(&main_uri, l, ch);
    p["newName"] = json!("g");
    c.send(&json!({"jsonrpc": "2.0", "id": 900, "method": "textDocument/rename", "params": p}));
    let r = loop {
        let m = c.recv();
        if m.get("id") == Some(&json!(900)) {
            break m;
        }
    };
    assert!(r["error"]["message"].as_str().unwrap_or("").contains("already declared"), "{r}");
    let _ = std::fs::remove_dir_all(&dir);
}
