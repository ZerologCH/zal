// Durable execution: `checkpoint`, journal stores, replay safety, host protocol v2.
// (Plain comments: backends/cranelift/tests/durable_cranelift.rs includes this
// file inside a module and shadows `Vm` with a Cranelift-backed wrapper.)

use std::time::Duration;

use serde_json::json;
use zal_vm::host::{MockHost, MockTool, PolicyBroker};
#[allow(unused_imports)]
use zal_vm::*;

fn compile(src: &str) -> zal_ir::Program {
    zal_compiler::compile_source(src, "test.zal").unwrap_or_else(|ds| panic!("{}", ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n")))
}

fn compile_err(src: &str) -> String {
    match zal_compiler::compile_source(src, "test.zal") {
        Ok(_) => panic!("compiled but should not:\n{src}"),
        Err(ds) => ds.iter().map(|d| d.msg.clone()).collect::<Vec<_>>().join(" | "),
    }
}

fn s(x: &str) -> Value {
    zal_vm::value::str_val(x)
}

fn ok(v: Value) -> Value {
    Value::Variant(0, Some(v.into()))
}

fn grants(g: &[&str]) -> PolicyBroker {
    PolicyBroker::new(g.iter().map(|x| x.to_string()).collect())
}

fn mock(tools: &[(&str, MockTool)]) -> MockHost {
    let mut h = MockHost::default();
    h.record = true;
    for (n, t) in tools {
        h.tools.insert(n.to_string(), t.clone());
    }
    h
}

fn suffix(x: &str) -> MockTool {
    MockTool { suffix: Some(x.into()), ..Default::default() }
}

fn crash() -> MockTool {
    MockTool { crash_first: 1, ..Default::default() }
}

fn keys(store: &mut InMemoryJournalStore, run: &str) -> Vec<String> {
    store.list(run).unwrap().into_iter().map(|(k, _)| k).filter(|k| k != "$run").collect()
}

const SHIP: &str = "module t
extern tool build(repo: Str) -> Result<Str, Str>
extern tool deploy(artifact: Str) -> Result<Str, Str>

workflow ship(repo: Str) -> Result<Str, Str> requires tool.build, tool.deploy {
    let a = checkpoint \"build\" { build(repo) }?
    let d = checkpoint \"deploy\" { deploy(a) }?
    Ok(d)
}
";

#[test]
fn checkpoint_without_journal_just_runs_the_body() {
    let p = compile(SHIP);
    assert_eq!(p.ir_version, 2, "checkpoint is an IR v2 feature");
    let mut vm = Vm::new(&p, mock(&[("build", suffix("-art")), ("deploy", suffix("-live"))]), grants(&["tool.build", "tool.deploy"]));
    assert_eq!(vm.run("ship", vec![s("repo")]).unwrap(), ok(s("repo-art-live")));
    assert_eq!(vm.host.log, ["build", "deploy"]);
    assert_eq!((vm.stats.journaled, vm.stats.replayed), (0, 0));
}

#[test]
fn programs_without_v2_features_stay_ir_v1() {
    let p = compile("module t\nfn f(x: Int) -> Int { x + 1 }\n");
    assert_eq!(p.ir_version, 1);
    assert!(p.to_json().contains("\"ir_version\": 1"));
}

#[test]
fn crash_after_step_one_resumes_at_step_two_and_never_reruns_step_one() {
    let p = compile(SHIP);
    let store = InMemoryJournalStore::new();
    let g = || grants(&["tool.build", "tool.deploy"]);

    // Run 1: build succeeds and is journaled, then the deploy tool crashes.
    let mut vm = Vm::new(&p, mock(&[("build", suffix("-art")), ("deploy", crash())]), g());
    vm.set_journal("run-1", Box::new(store.clone())).unwrap();
    let e = vm.run("ship", vec![s("repo")]).unwrap_err();
    assert!(e.msg.contains("mock crash in `deploy`"), "{}", e.msg);
    assert_eq!(vm.host.log, ["build", "deploy"]);
    assert_eq!(vm.stats.journaled, 1);
    assert_eq!(keys(&mut store.clone(), "run-1"), ["build#0"]);

    // Run 2 (resume): build is replayed from the journal, only deploy runs.
    let mut vm = Vm::new(&p, mock(&[("build", suffix("-WRONG")), ("deploy", suffix("-live"))]), g());
    vm.set_journal("run-1", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("ship", vec![s("repo")]).unwrap(), ok(s("repo-art-live")));
    assert_eq!(vm.host.log, ["deploy"], "step 1 must not reach the host again");
    assert_eq!((vm.stats.replayed, vm.stats.journaled), (1, 1));

    // Run 3: everything replayed, no host call at all.
    let mut vm = Vm::new(&p, mock(&[]), g());
    vm.set_journal("run-1", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("ship", vec![s("repo")]).unwrap(), ok(s("repo-art-live")));
    assert!(vm.host.log.is_empty());
    assert_eq!(keys(&mut store.clone(), "run-1"), ["build#0", "deploy#0"]);
}

#[test]
fn checkpoints_in_a_loop_get_one_key_per_iteration() {
    // The budget stops run 1 after two tool calls: a crash in the third iteration.
    let src = "module t
extern tool work(i: Int) -> Int

workflow w() -> Int requires tool.work budget { max_tool_calls: 2 } {
    let mut sum = 0
    for i in range(3) {
        sum = sum + checkpoint \"step\" { work(i) }
    }
    sum
}
";
    let p = compile(src);
    let store = InMemoryJournalStore::new();
    let echo = MockTool { echo: true, ..Default::default() };
    let mut vm = Vm::new(&p, mock(&[("work", echo.clone())]), grants(&["tool.work"]));
    vm.set_journal("loop", Box::new(store.clone())).unwrap();
    let e = vm.run("w", vec![]).unwrap_err();
    assert!(e.msg.contains("more than 2 tool calls"), "{}", e.msg);
    assert_eq!(keys(&mut store.clone(), "loop"), ["step#0", "step#1"]);

    let mut vm = Vm::new(&p, mock(&[("work", echo)]), grants(&["tool.work"]));
    vm.set_journal("loop", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("w", vec![]).unwrap(), Value::Int(3));
    assert_eq!(vm.host.log, ["work"]);
    assert_eq!(keys(&mut store.clone(), "loop"), ["step#0", "step#1", "step#2"]);
}

#[test]
fn keys_follow_fibers_and_nesting_not_scheduling() {
    let src = "module t
extern tool x(i: Int) -> Int

workflow w() -> Int requires tool.x {
    let (a, b) = parallel { checkpoint \"s\" { x(1) }, checkpoint \"s\" { x(2) } }
    let c = checkpoint \"outer\" {
        let i = checkpoint \"inner\" { x(3) }
        let (p, q) = parallel { checkpoint \"p\" { x(4) }, checkpoint \"deep\" { x(5) } }
        i + p + q
    }
    a + b + c
}
";
    let p = compile(src);
    let store = InMemoryJournalStore::new();
    let echo = || MockTool { echo: true, latency: Duration::from_millis(1), ..Default::default() };
    let mut vm = Vm::new(&p, mock(&[("x", echo())]), grants(&["tool.x"]));
    vm.set_journal("tree", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("w", vec![]).unwrap(), Value::Int(15));
    let mut ks = keys(&mut store.clone(), "tree");
    ks.sort();
    assert_eq!(ks, ["@0/s#0", "@1/s#0", "outer#0", "outer#0/@0/p#0", "outer#0/@1/deep#0", "outer#0/inner#0"]);

    // Fully replayed: no host call, same result.
    let mut vm = Vm::new(&p, mock(&[]), grants(&["tool.x"]));
    vm.set_journal("tree", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("w", vec![]).unwrap(), Value::Int(15));
    assert!(vm.host.log.is_empty());
    assert_eq!(vm.stats.replayed, 3, "top-level checkpoints only; nested ones are inside a replayed body");
}

#[test]
fn a_replayed_body_does_not_shift_the_keys_of_later_branches() {
    // Step "a" spawns branches inside its body; on resume the body does not run,
    // yet the branch of step "b" must keep its key `@0/b#0`.
    let src = "module t
extern tool x(i: Int) -> Int
extern tool y(i: Int) -> Int

workflow w() -> Int requires tool.x, tool.y {
    let a = checkpoint \"a\" {
        let (p, q) = parallel { x(1), x(2) }
        p + q
    }
    let (b, _) = parallel { checkpoint \"b\" { y(a) }, 0 }
    b
}
";
    let p = compile(src);
    let store = InMemoryJournalStore::new();
    let echo = MockTool { echo: true, ..Default::default() };
    let mut vm = Vm::new(&p, mock(&[("x", echo.clone()), ("y", crash())]), grants(&["tool.x", "tool.y"]));
    vm.set_journal("shift", Box::new(store.clone())).unwrap();
    assert!(vm.run("w", vec![]).is_err());
    assert_eq!(keys(&mut store.clone(), "shift"), ["a#0"]);

    let mut vm = Vm::new(&p, mock(&[("y", echo)]), grants(&["tool.x", "tool.y"]));
    vm.set_journal("shift", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("w", vec![]).unwrap(), Value::Int(3));
    assert_eq!(vm.host.log, ["y"]);
    assert_eq!(keys(&mut store.clone(), "shift"), ["a#0", "@0/b#0"]);
}

#[test]
fn an_err_result_completes_the_checkpoint() {
    let src = "module t
extern tool flaky() -> Result<Int, Str>

workflow w() -> Result<Int, Str> requires tool.flaky {
    let r = checkpoint \"try\" { flaky() }
    match r {
        Ok(v) => Ok(v),
        Err(e) => Err(\"gave up: \" + e),
    }
}
";
    let p = compile(src);
    let store = InMemoryJournalStore::new();
    let fail = MockTool { fail_first: 9, ..Default::default() };
    let mut vm = Vm::new(&p, mock(&[("flaky", fail)]), grants(&["tool.flaky"]));
    vm.set_journal("err", Box::new(store.clone())).unwrap();
    let want = Value::Variant(1, Some(s("gave up: mock failure").into()));
    assert_eq!(vm.run("w", vec![]).unwrap(), want);
    let mut vm = Vm::new(&p, mock(&[]), grants(&["tool.flaky"]));
    vm.set_journal("err", Box::new(store.clone())).unwrap();
    assert_eq!(vm.run("w", vec![]).unwrap(), want);
    assert!(vm.host.log.is_empty());
}

#[test]
fn resume_needs_the_same_program_and_arguments() {
    let p = compile(SHIP);
    let store = InMemoryJournalStore::new();
    let g = || grants(&["tool.build", "tool.deploy"]);
    let tools = || mock(&[("build", suffix("-a")), ("deploy", suffix("-b"))]);
    let mut vm = Vm::new(&p, tools(), g());
    vm.set_journal("same", Box::new(store.clone())).unwrap();
    vm.run("ship", vec![s("one")]).unwrap();

    let mut vm = Vm::new(&p, tools(), g());
    vm.set_journal("same", Box::new(store.clone())).unwrap();
    let e = vm.run("ship", vec![s("two")]).unwrap_err();
    assert!(e.msg.contains("different program, entry or arguments"), "{}", e.msg);

    let other = compile(&SHIP.replace("Ok(d)", "Ok(d + \"!\")"));
    let mut vm = Vm::new(&other, tools(), g());
    vm.set_journal("same", Box::new(store.clone())).unwrap();
    assert!(vm.run("ship", vec![s("one")]).unwrap_err().msg.contains("different program"));
    assert!(vm.host.log.is_empty(), "a refused resume runs nothing");
}

#[test]
fn a_journal_entry_of_the_wrong_type_is_reported_not_trusted() {
    let p = compile(SHIP);
    let mut store = InMemoryJournalStore::new();
    let g = || grants(&["tool.build", "tool.deploy"]);
    let mut vm = Vm::new(&p, mock(&[("build", suffix("-a")), ("deploy", crash())]), g());
    vm.set_journal("bad", Box::new(store.clone())).unwrap();
    let _ = vm.run("ship", vec![s("r")]);
    // Tamper: a second entry can only be added, so start a fresh run id whose
    // journal holds a mistyped step result next to a valid header.
    let header = store.get("bad", "$run").unwrap().unwrap();
    store.put("bad2", "$run", header).unwrap();
    store.put("bad2", "build#0", JournalEntry { value: json!(42) }).unwrap();
    let mut vm = Vm::new(&p, mock(&[]), g());
    vm.set_journal("bad2", Box::new(store.clone())).unwrap();
    let e = vm.run("ship", vec![s("r")]).unwrap_err();
    assert!(e.msg.contains("journal entry `build#0` does not fit"), "{}", e.msg);
}

#[test]
fn file_journal_crash_and_resume() {
    let dir = std::env::temp_dir().join(format!("zal-durable-{}-file", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let p = compile(SHIP);
    let g = || grants(&["tool.build", "tool.deploy"]);
    let mut vm = Vm::new(&p, mock(&[("build", suffix("-art")), ("deploy", crash())]), g());
    vm.set_journal("file-run", Box::new(FileJournalStore::open(&dir).unwrap())).unwrap();
    assert!(vm.run("ship", vec![s("r")]).is_err());
    let text = std::fs::read_to_string(dir.join("file-run.jsonl")).unwrap();
    assert!(text.ends_with("{\"key\":\"build#0\",\"value\":{\"ok\":\"r-art\"}}\n"), "{text}");

    let mut vm = Vm::new(&p, mock(&[("deploy", suffix("-live"))]), g());
    vm.set_journal("file-run", Box::new(FileJournalStore::open(&dir).unwrap())).unwrap();
    assert_eq!(vm.run("ship", vec![s("r")]).unwrap(), ok(s("r-art-live")));
    assert_eq!(vm.host.log, ["deploy"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_run_ids_are_refused() {
    let p = compile(SHIP);
    let mut vm = Vm::new(&p, mock(&[]), grants(&[]));
    assert!(vm.set_journal("../etc", Box::new(InMemoryJournalStore::new())).is_err());
}

#[test]
fn checkpoint_rules() {
    let head = "module t\nextern tool t() -> Int\n";
    for (body, want) in [
        ("fn f() -> Int { checkpoint \"a\" { 1 } }", "`checkpoint` is not allowed in pure `fn f`"),
        ("task f() -> Int { checkpoint \"bad name\" { 1 } }", "checkpoint name `bad name` must be"),
        ("task f() -> Int { checkpoint \"a#1\" { 1 } }", "checkpoint name `a#1` must be"),
        ("task f() -> Int requires tool.t { let h = checkpoint \"h\" { spawn t() }\n await h }", "checkpoint `h` cannot return a task handle"),
        ("task f() -> Int { let mut n = 0\n let _ = checkpoint \"a\" { n = 1 }\n n }", "cannot assign to `n`"),
    ] {
        let got = compile_err(&format!("{head}{body}\n"));
        assert!(got.contains(want), "want: {want}\ngot:  {got}");
    }
    // `checkpoint` stays usable as a name.
    compile("module t\nextern tool checkpoint(s: Str) -> Int\ntask f() -> Int requires tool.checkpoint { checkpoint(\"x\") }\n");
}

#[test]
fn checkpoint_body_returns_and_question_marks_stay_inside() {
    let src = "module t
extern tool get() -> Result<Int, Str>

task f() -> Int requires tool.get {
    let r = checkpoint \"a\" {
        let v = get()?
        if v > 5 { return Ok(100) }
        Ok(v)
    }
    match r { Ok(v) => v, Err(_) => -1 }
}
";
    let p = compile(src);
    let h = mock(&[("get", MockTool { result: Some(json!({"ok": 7})), ..Default::default() })]);
    let mut vm = Vm::new(&p, h, grants(&["tool.get"]));
    assert_eq!(vm.run("f", vec![]).unwrap(), Value::Int(100));
    let h = mock(&[("get", MockTool { fail_first: 1, ..Default::default() })]);
    let mut vm = Vm::new(&p, h, grants(&["tool.get"]));
    assert_eq!(vm.run("f", vec![]).unwrap(), Value::Int(-1));
}

#[test]
fn verifier_refuses_v2_ops_in_a_v1_program() {
    let mut p = compile(SHIP);
    p.ir_version = 1;
    assert!(p.verify().unwrap_err().contains("needs ir_version 2"));
    let back = zal_ir::Program::from_json(&compile(SHIP).to_json()).unwrap();
    assert!(back.verify().is_ok());
}
