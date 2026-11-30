// `Secret<T>` and the `secret.*` effect: static leak checks and runtime redaction.
// (Plain comments: backends/cranelift/tests/durable_cranelift.rs includes this
// file inside a module and shadows `Vm` with a Cranelift-backed wrapper.)

use serde_json::json;
use zal_vm::host::{MockHost, MockTool, PolicyBroker};
#[allow(unused_imports)]
use zal_vm::*;

const PLAIN: &str = "sk-live-4f1c9e";

const API: &str = "module t
extern secret api_key() -> Secret<Str>
extern tool call_api(key: Secret<Str>, body: Str) -> Result<Str, Str>

task send(key: Secret<Str>, body: Str) -> Result<Str, Str> requires tool.call_api {
    let k: Secret<Str> = key
    call_api(k, body)
}

workflow w(body: Str) -> Result<Str, Str> requires secret.api_key, tool.call_api {
    let key = api_key()
    send(key, body)
}

workflow durable(body: Str) -> Result<Str, Str> requires secret.api_key, tool.call_api {
    let sent = checkpoint \"send\" { call_api(api_key(), body) }?
    let again = checkpoint \"confirm\" { call_api(api_key(), sent) }?
    Ok(again)
}
";

fn compile(src: &str) -> zal_ir::Program {
    zal_compiler::compile_source(src, "test.zal").unwrap_or_else(|ds| panic!("{}", ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n")))
}

fn host(call_api: MockTool) -> MockHost {
    let mut h = MockHost::default();
    h.record = true;
    h.tools.insert("api_key".into(), MockTool { result: Some(json!(PLAIN)), ..Default::default() });
    h.tools.insert("call_api".into(), call_api);
    h
}

fn sent() -> MockTool {
    MockTool { result: Some(json!({"ok": "sent"})), ..Default::default() }
}

fn grants(g: &[&str]) -> PolicyBroker {
    PolicyBroker::new(g.iter().map(|x| x.to_string()).collect())
}

fn ok(x: &str) -> Value {
    Value::Variant(0, Some(zal_vm::value::str_val(x).into()))
}

#[test]
fn secret_reaches_the_tool_through_declared_parameters_only() {
    let p = compile(API);
    assert_eq!(p.ir_version, 2);
    assert!(!p.to_json().contains(PLAIN), "no plaintext in IR constants");
    let mut vm = Vm::new(&p, host(sent()), grants(&["secret.api_key", "tool.call_api"]));
    assert_eq!(vm.run("w", vec![zal_vm::value::str_val("hello")]).unwrap(), ok("sent"));
    assert_eq!(vm.host.log, ["api_key", "call_api"]);
    // The mock host is the tool side: it receives the value in clear.
    assert_eq!(vm.host.arg_log[1], json!({"key": PLAIN, "body": "hello"}));
}

#[test]
fn no_policy_means_no_secret() {
    let p = compile(API);
    let mut vm = Vm::new(&p, host(sent()), grants(&["tool.call_api"]));
    let e = vm.run("w", vec![zal_vm::value::str_val("x")]).unwrap_err();
    assert!(e.msg.contains("preflight denied") && e.msg.contains("secret.api_key"), "{}", e.msg);
    assert!(vm.host.log.is_empty(), "fail closed: nothing ran");
}

#[test]
fn secrets_never_appear_in_errors_traces_or_journals() {
    let p = compile(API);
    // A crashing tool: the run's error and trace must not carry the key.
    let mut vm = Vm::new(&p, host(MockTool { crash_first: 1, ..Default::default() }), grants(&["secret.api_key", "tool.call_api"]));
    let e = vm.run("w", vec![zal_vm::value::str_val("x")]).unwrap_err();
    let text = format!("{e} {e:?}");
    assert!(text.contains("mock crash") && !text.contains(PLAIN), "{text}");

    // A durable run: the journal holds the results, never the secret.
    let store = InMemoryJournalStore::new();
    let mut vm = Vm::new(&p, host(sent()), grants(&["secret.api_key", "tool.call_api"]));
    vm.set_journal("s1", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("durable", vec![zal_vm::value::str_val("b")]).unwrap(), ok("sent"));
    assert_eq!(vm.host.arg_log[1]["key"], PLAIN);
    let all = format!("{:?}", store.clone().list("s1").unwrap());
    assert!(all.contains("send#0") && !all.contains(PLAIN), "{all}");
}

#[test]
fn runtime_values_are_redacted() {
    let p = compile(API);
    let x = zal_ir::Ty::Secret(Box::new(zal_ir::Ty::Str));
    let v = zal_vm::value::from_json(&json!(PLAIN), &x, &p).unwrap();
    assert_eq!(v.to_string(), "<redacted>");
    assert!(!format!("{v:?}").contains(PLAIN));
    assert_eq!(zal_vm::value::to_json(&v, &x, &p), json!("<redacted>"));
    assert_eq!(zal_vm::value::to_json_host(&v, &x, &p), json!(PLAIN));
    // A secret inside a tuple is redacted the same way.
    let t = zal_ir::Ty::Tuple(vec![zal_ir::Ty::Int, x.clone()]);
    let tv = Value::Tuple(vec![Value::Int(1), v.clone()].into());
    assert_eq!(zal_vm::value::to_json(&tv, &t, &p), json!([1, "<redacted>"]));
    assert!(zal_vm::value::has_secret(&tv));
    // A malformed secret is refused without quoting it.
    let e = zal_vm::value::from_json(&json!({"oops": PLAIN}), &x, &p).unwrap_err();
    assert!(!e.contains(PLAIN), "{e}");
    let r = zal_ir::Ty::Result(Box::new(x), Box::new(zal_ir::Ty::Str));
    let e = zal_vm::value::from_json(&json!({"nope": PLAIN}), &r, &p).unwrap_err();
    assert!(!e.contains(PLAIN), "{e}");
}

#[test]
fn leaks_are_compile_errors() {
    let head = "module t
extern secret api_key() -> Secret<Str>
extern tool call_api(key: Secret<Str>, body: Str) -> Result<Str, Str>
extern tool log(msg: Str) -> Int
";
    let cases = [
        ("task f() -> Str requires secret.api_key { str(api_key()) }", "`str` would reveal a secret (`Secret<Str>`)"),
        ("task f() -> Str requires secret.api_key { \"Bearer \" + api_key() }", "`+` cannot use a secret (`Secret<Str>`)"),
        ("task f() -> Str requires secret.api_key { let k = api_key()\n \"a\" + \"b\" + k }", "`+` cannot use a secret"),
        ("task f() requires secret.api_key { print(api_key()) }", "`print` would reveal a secret"),
        ("task f() -> Str requires secret.api_key { json_str(api_key()) }", "`json_str` would reveal a secret"),
        ("task f() -> Bool requires secret.api_key { api_key() == api_key() }", "cannot compare secrets"),
        ("task f() -> Int requires secret.api_key, tool.log { log(api_key()) }", "argument 1 of `log` expects `Str`, found `Secret<Str>`: a secret can only be passed to a parameter declared `Secret<T>`"),
        ("task f() -> Result<Str, Str> requires secret.api_key, tool.call_api { call_api(api_key(), api_key()) }", "argument 2 of `call_api` expects `Str`, found `Secret<Str>`"),
        ("task f() -> Secret<Str> requires secret.api_key { checkpoint \"k\" { api_key() } }", "checkpoint `k` cannot return a secret"),
        ("task f() -> Int requires secret.api_key { let p = checkpoint \"k\" { (1, api_key()) }\n p.0 }", "checkpoint `k` cannot return a secret"),
        ("workflow f() -> Secret<Str> requires secret.api_key { api_key() }", "workflow `f` cannot return a secret"),
        ("workflow f(k: Secret<Str>) -> Int { 1 }", "workflow `f` cannot take a secret"),
        ("type Creds = { user: Str, pass: Secret<Str> }", "field `pass` of `Creds` cannot hold a secret"),
        ("enum Auth { Token(Secret<Str>) }", "variant `Auth.Token` cannot carry a secret"),
        ("extern secret plain() -> Str", "`extern secret plain` must return `Secret<T>`"),
        ("task f() -> Str requires secret.api_key { let s: Str = api_key()\n s }", "expected `Str`, found `Secret<Str>`"),
        ("task f() -> Int requires secret.api_key { len(api_key()) }", "`len` needs a List, Map or Str, not `Secret<Str>`"),
        ("task f(k: Secret<Secret<Str>>) -> Int { 1 }", "a secret cannot hold another secret"),
        ("task f() -> Str { api_key() }", "needs capability `secret.api_key`"),
    ];
    for (body, want) in cases {
        let src = format!("{head}{body}\n");
        let got = match zal_compiler::compile_source(&src, "t.zal") {
            Ok(_) => panic!("compiled but should leak-fail:\n{body}"),
            Err(ds) => ds.iter().map(|d| d.msg.clone()).collect::<Vec<_>>().join(" | "),
        };
        assert!(got.contains(want), "want: {want}\ngot:  {got}\n--\n{body}");
    }
}

#[test]
fn secrets_may_flow_through_containers_and_results_without_leaking() {
    let src = "module t
extern secret maybe_key() -> Option<Secret<Str>>
extern tool use_keys(keys: List<Secret<Str>>) -> Int

task f() -> Int requires secret.maybe_key, tool.use_keys {
    let mut keys: List<Secret<Str>> = []
    match maybe_key() {
        Some(k) => { keys = push(keys, k) },
        None => {}
    }
    let (n, ks) = parallel { len(keys), keys }
    use_keys(ks) + n
}
";
    let p = compile(src);
    let mut h = MockHost::default();
    h.record = true;
    h.tools.insert("maybe_key".into(), MockTool { result: Some(json!(PLAIN)), ..Default::default() });
    h.tools.insert("use_keys".into(), MockTool { result: Some(json!(10)), ..Default::default() });
    let mut vm = Vm::new(&p, h, grants(&["secret.maybe_key", "tool.use_keys"]));
    assert_eq!(vm.run("f", vec![]).unwrap(), Value::Int(11));
    assert_eq!(vm.host.arg_log[1], json!({"keys": [PLAIN]}));
}

#[test]
fn secret_externs_are_replay_safe_outside_checkpoints() {
    // Reading a secret has no side effect and its opaque value cannot steer
    // control flow, so durable code may fetch it again on every resume.
    let src = "module t
extern secret token() -> Secret<Str>
extern tool deploy(k: Secret<Str>, x: Str) -> Result<Str, Str>

workflow w(x: Str) -> Result<Str, Str> requires secret.token, tool.deploy {
    let k = token()
    let a = checkpoint \"first\" { deploy(k, x) }?
    checkpoint \"second\" { deploy(k, a) }
}
";
    let p = compile(src);
    let store = InMemoryJournalStore::new();
    let mk = || {
        let mut h = host(MockTool::default());
        h.tools.insert("token".into(), MockTool { result: Some(json!(PLAIN)), ..Default::default() });
        h.tools.insert("deploy".into(), MockTool { echo_arg: 1, echo: true, ..Default::default() });
        h
    };
    let mut vm = Vm::new(&p, mk(), grants(&["secret.token", "tool.deploy"]));
    vm.set_journal("tok", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("w", vec![zal_vm::value::str_val("v1")]).unwrap(), ok("v1"));
    // Resume: both steps replay; only the secret is fetched again.
    let mut vm = Vm::new(&p, mk(), grants(&["secret.token", "tool.deploy"]));
    vm.set_journal("tok", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("w", vec![zal_vm::value::str_val("v1")]).unwrap(), ok("v1"));
    assert_eq!(vm.host.log, ["token"]);
    assert!(!format!("{:?}", store.clone().list("tok").unwrap()).contains(PLAIN));
}

#[test]
fn ir_v1_files_with_a_plain_secret_extern_still_load() {
    // 0.1 allowed `extern secret k() -> Str`; such IR v1 files keep loading,
    // while IR v2 requires the result to be a `Secret`.
    let mut p = compile("module t\nextern tool k() -> Str\ntask t() -> Str requires tool.k { k() }\n");
    p.externs[0].effect = "secret.k".into();
    for f in &mut p.functions {
        f.effects = vec!["secret.k".into()];
    }
    assert_eq!(p.ir_version, 1);
    assert!(p.verify().is_ok());
    p.ir_version = 2;
    assert!(p.verify().unwrap_err().contains("must return Secret<T>"));
}
