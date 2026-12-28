//! ZAL 0.3 multi-module programs (`tests/modules/app`): the VM and Cranelift
//! machine code agree on results, host calls and the checkpoint journal,
//! including a crash and resume whose steps live in another module and a
//! `Secret<Str>` that crosses module boundaries.

use std::path::{Path, PathBuf};

use serde_json::json;
use zal_vm::host::{MockHost, MockTool, PolicyBroker};
use zal_vm::value::str_val;
use zal_vm::{InMemoryJournalStore, JournalStore, Value};

const KEY: &str = "sk-live-modules-7";

fn app() -> zal_ir::Program {
    let main = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/modules/app/main.zal");
    let roots: Vec<PathBuf> = vec![main.parent().unwrap().to_path_buf()];
    zal_compiler::compile_file(&main, &roots).unwrap_or_else(|ds| panic!("{}", ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n")))
}

fn host(mark: &str) -> MockHost {
    let mut h = MockHost::default();
    h.record = true;
    h.tools.insert("build".into(), MockTool { suffix: Some("@1.0".into()), ..Default::default() });
    h.tools.insert("deploy".into(), MockTool { suffix: Some(mark.into()), ..Default::default() });
    h.tools.insert("api_key".into(), MockTool { result: Some(json!(KEY)), ..Default::default() });
    h.tools.insert("call_api".into(), MockTool { result: Some(json!({"ok": "msg-1"})), ..Default::default() });
    h
}

fn grants() -> PolicyBroker {
    PolicyBroker::new(["tool.build", "tool.deploy", "secret.api_key", "tool.call_api"].iter().map(|s| s.to_string()).collect())
}

fn run_pure(p: &zal_ir::Program, cranelift: bool, entry: &str, args: Vec<Value>) -> String {
    let code = cranelift.then(|| zal_backend_cranelift::jit(p).expect("cranelift compiles the module program"));
    let mut vm = zal_vm::Vm::new(p, MockHost::default(), PolicyBroker::new(vec![]));
    if let Some(c) = &code {
        assert!(c.table().iter().all(|f| f.is_some()), "every function has machine code");
        unsafe { vm.set_native(c.table().to_vec()) };
    }
    vm.run(entry, args).map(|v| v.to_string()).unwrap_or_else(|e| format!("error: {}", e.msg))
}

#[test]
fn pure_functions_across_modules_agree() {
    let p = app();
    for (entry, args, want) in [
        ("total", vec![Value::Int(7)], "1063"),
        ("total", vec![Value::Int(-3)], "1003"),
        ("describe", vec![str_val("ada"), Value::Int(3)], "[<ada>!] / high 3 / <ada>"),
        ("describe", vec![str_val("bo"), Value::Int(0)], "[<bo>!] / low / <bo>"),
    ] {
        let vm = run_pure(&p, false, entry, args.clone());
        let cl = run_pure(&p, true, entry, args);
        assert_eq!(vm, cl, "{entry}: VM and Cranelift diverge");
        assert_eq!(vm, want, "{entry}");
    }
}

#[derive(Debug, PartialEq)]
struct Trace {
    result: Result<String, String>,
    calls: Vec<String>,
    journal: Vec<(String, serde_json::Value)>,
}

/// Run 1 stops at the second `deploy` (a host ceiling of 3 tool calls stands
/// in for the crash); run 2 resumes with the same run id.
fn crash_and_resume(cranelift: bool) -> (Trace, Trace) {
    let p = app();
    let code = cranelift.then(|| zal_backend_cranelift::jit(&p).unwrap());
    let store = InMemoryJournalStore::new();
    let regions = Value::List(vec![str_val("eu"), str_val("us")].into());
    let mut out = vec![];
    for run in 0..2 {
        let mut broker = grants();
        if run == 0 {
            broker.caps.max_tool_calls = Some(3);
        }
        let mut vm = zal_vm::Vm::new(&p, host(if run == 0 { "/first" } else { "/resumed" }), broker);
        if let Some(c) = &code {
            unsafe { vm.set_native(c.table().to_vec()) };
        }
        vm.set_journal("mods", Box::new(store.clone())).unwrap();
        let result = vm.run("release", vec![str_val("app"), regions.clone()]).map(|v| v.to_string()).map_err(|e| e.msg);
        let journal = store.clone().list("mods").unwrap().into_iter().filter(|(k, _)| k != "$run").map(|(k, e)| (k, e.value)).collect();
        out.push(Trace { result, calls: vm.host.log.clone(), journal });
    }
    let second = out.pop().unwrap();
    let first = out.pop().unwrap();
    (first, second)
}

#[test]
fn crash_and_resume_across_modules_agree() {
    let vm = crash_and_resume(false);
    let cl = crash_and_resume(true);
    assert_eq!(vm, cl, "VM and Cranelift diverge");
    let (first, second) = vm;
    assert!(first.result.as_ref().unwrap_err().contains("more than 3 tool calls"), "{:?}", first.result);
    assert_eq!(first.calls, ["build", "api_key", "deploy"]);
    // Reading a secret is replay-safe and repeats; journaled steps do not.
    assert_eq!(second.calls, ["api_key", "deploy", "call_api"], "resume runs only the unfinished steps");
    assert_eq!(second.result, Ok("#0([app@1.0/first, app@1.0/resumed, msg-1])".to_string()));
    let keys: Vec<&str> = second.journal.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["build#0", "deploy#0", "deploy#1", "announce#0"]);
    // The secret crossed two module boundaries but never reached the journal.
    let dump = format!("{:?}", second.journal);
    assert!(!dump.contains(KEY), "secret leaked into the journal: {dump}");
}
