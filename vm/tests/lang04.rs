// ZAL 0.4 language tests: generics, closures, nested and token/cost budgets.
// (Plain comments: backends/cranelift/tests/lang04_cranelift.rs includes this
// file inside a module and shadows `Vm` with a Cranelift-backed wrapper, so
// every test here is also a VM-vs-Cranelift parity test.)

use std::time::Duration;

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

fn int(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        v => panic!("expected Int, got {v}"),
    }
}

fn run_int(src: &str, entry: &str, args: Vec<Value>, host: MockHost, g: &[&str]) -> i64 {
    let p = compile(src);
    let mut vm = Vm::new(&p, host, grants(g));
    int(&vm.run(entry, args).unwrap_or_else(|e| panic!("{e}")))
}

fn usage(tokens: u64, cost_micros: u64) -> MockTool {
    MockTool { result: Some(serde_json::json!("answer")), usage: Usage { tokens, cost_micros, ..Usage::default() }, ..Default::default() }
}

// ---------------------------------------------------------------- generics

const HOF: &str = r#"
module t
struct Pair<A, B> { first: A, second: B }
enum Either<L, R> { Left(L), Right(R) }

fn map<T, U>(xs: List<T>, f: fn(T) -> U) -> List<U> {
    let mut out: List<U> = []
    for x in xs { out = push(out, f(x)) }
    out
}
fn filter<T>(xs: List<T>, keep: fn(T) -> Bool) -> List<T> {
    let mut out: List<T> = []
    for x in xs {
        if keep(x) { out = push(out, x) }
    }
    out
}
fn fold<T, A>(xs: List<T>, init: A, step: fn(A, T) -> A) -> A {
    let mut acc = init
    for x in xs { acc = step(acc, x) }
    acc
}
fn compose<A, B, C>(f: fn(A) -> B, g: fn(B) -> C) -> fn(A) -> C { |x| g(f(x)) }
fn swap<A, B>(p: Pair<A, B>) -> Pair<B, A> { Pair { first: p.second, second: p.first } }
fn either_len(e: Either<Str, List<Int>>) -> Int {
    match e {
        Either.Left(s) => len(s),
        Either.Right(xs) => len(xs),
    }
}
fn double(x: Int) -> Int { x * 2 }
fn make_adder(n: Int) -> fn(Int) -> Int { |x| x + n }

fn main() -> Int {
    let xs = range(10)
    let ys = map(xs, |x| x * x)
    let evens = filter(ys, |x| x % 2 == 0)
    let sum = fold(evens, 0, |a, x| a + x)
    let f = compose(double, make_adder(3))
    let p = swap(Pair { first: 1, second: "a" })
    let strs = map<Int, Str>(xs, |x| str(x))
    sum + f(10) + len(p.first) + either_len(Either.Left("abc")) + either_len(Either.Right([1, 2])) + len(strs)
}
"#;

#[test]
fn generics_and_higher_order_functions() {
    // 120 (even squares) + 23 (2*10+3) + 1 + 3 + 2 + 10
    assert_eq!(run_int(HOF, "main", vec![], MockHost::default(), &[]), 159);
}

#[test]
fn generic_programs_stay_ir_v1_and_monomorphize() {
    let p = compile(HOF);
    assert_eq!(p.ir_version, 1, "generics and closures need no IR support");
    assert!(p.function("map<Int, Int>").is_some() && p.function("map<Int, Str>").is_some());
    assert!(p.function("map").is_none(), "generic templates are not emitted");
    assert!(p.record("Pair<Int, Str>").is_some() && p.record("Pair<Str, Int>").is_some());
    assert!(p.enum_def("Either<Str, List<Int>>").is_some());
    assert!(p.functions.iter().any(|f| f.name == "$apply[fn(Int) -> Int]"));
    p.verify().unwrap();
}

#[test]
fn generic_recursion_and_explicit_type_arguments() {
    let src = r#"
module t
enum Tree<T> { Leaf, Node((Tree<T>, T, Tree<T>)) }
fn insert(t: Tree<Int>, v: Int) -> Tree<Int> {
    match t {
        Tree.Leaf => Tree.Node((Tree.Leaf, v, Tree.Leaf)),
        Tree.Node(n) => if v < n.1 { Tree.Node((insert(n.0, v), n.1, n.2)) } else { Tree.Node((n.0, n.1, insert(n.2, v))) },
    }
}
fn walk<T>(t: Tree<T>, acc: List<T>) -> List<T> {
    match t {
        Tree.Leaf => acc,
        Tree.Node(n) => walk(n.2, push(walk(n.0, acc), n.1)),
    }
}
fn first<T>(xs: List<T>, fallback: T) -> T {
    match get(xs, 0) {
        Some(x) => x,
        None => fallback,
    }
}
fn main() -> Int {
    let mut t: Tree<Int> = Tree.Leaf
    for v in [5, 2, 8, 1, 9] { t = insert(t, v) }
    let sorted = walk(t, [])
    sorted[0] * 10000 + sorted[4] * 1000 + first<Int>([], 7) * 10 + len(first<Str>(["xy"], ""))
}
"#;
    assert_eq!(run_int(src, "main", vec![], MockHost::default(), &[]), 10000 + 9000 + 70 + 2);
}

#[test]
fn generic_diagnostics_have_codes_and_fix_hints() {
    let cases: &[(&str, &str, &str)] = &[
        ("module t\nfn add<T>(a: T, b: T) -> T { a + b }", "type parameter `T`", "f: fn(T, T) -> T"),
        ("module t\nfn show<T>(x: T) -> Str { str(x) }", "type parameter", "show: fn(T) -> Str"),
        ("module t\nfn same<T>(a: T, b: T) -> Bool { a == b }", "type parameter `T`", "fn(T, T)"),
        ("module t\nfn id<T>(x: T) -> T { x }\nfn f() -> Int { id<Int, Str>(1) }", "takes 1 type argument(s), got 2", "id<T>"),
        ("module t\nstruct Box<T> { v: T }\nfn f(b: Box) -> Int { 1 }", "takes 1 type argument(s), got 0", "Box<T>"),
        ("module t\nfn f() -> Int { len<Int>([]) }", "is not generic", "remove `<..>`"),
        ("module t\nfn grow<T>(x: T) -> Int { grow(Some(x)) }\nfn f() -> Int { grow(1) }", "does not terminate", "larger type argument"),
    ];
    for (src, msg, fix) in cases {
        let m = zal_compiler::parse_source(src, "t.zal").unwrap();
        let err = compile_err(src);
        assert!(err.contains(msg), "{src}\n  want: {msg}\n  got:  {err}");
        let d = zal_compiler::Diag { file: "t.zal".into(), line: 1, col: 0, msg: err.split(" | ").next().unwrap().into() };
        assert_eq!(zal_compiler::hints::code(&d.msg), "generic", "{}", d.msg);
        let hint = zal_compiler::hints::hint(&d, &[m]).unwrap_or_default();
        assert!(hint.contains(fix), "{src}\n  hint: {hint}");
    }
}

// ---------------------------------------------------------------- closures

#[test]
fn closures_capture_by_value() {
    let src = r#"
module t
fn main() -> Int {
    let mut base = 10
    let add = |x: Int| -> Int { x + base }
    base = 1000
    let fs = [add, |x| x * 2, add]
    let mut total = 0
    for f in fs { total = total + f(1) }
    total + (|a: Int, b: Int| a - b)(9, 4)
}
"#;
    // The closure saw base = 10 when it was created: 11 + 2 + 11 + 5.
    assert_eq!(run_int(src, "main", vec![], MockHost::default(), &[]), 29);
}

#[test]
fn closures_cannot_assign_captured_variables() {
    let e = compile_err("module t\nfn f() -> Int {\n    let mut n = 0\n    let inc = || { n = n + 1\n n }\n    inc()\n}");
    assert!(e.contains("cannot assign to `n`") && e.contains("closures capture variables by value"), "{e}");
}

#[test]
fn effectful_closures_need_an_effectful_function_type() {
    let src = r#"
module t
extern tool fetch(u: Str) -> Result<Str, Str>
task each(xs: List<Str>, f: task(Str) -> Result<Str, Str> requires(tool.fetch)) -> Int requires tool.fetch {
    let mut n = 0
    for x in xs {
        match f(x) {
            Ok(v) => { n = n + len(v) },
            Err(_) => {},
        }
    }
    n
}
task main() -> Int requires tool.fetch {
    each(["a", "bb"], |u| fetch(u))
}
"#;
    let h = mock(&[("fetch", MockTool { echo: true, ..Default::default() })]);
    assert_eq!(run_int(src, "main", vec![], h, &["tool.fetch"]), 3);

    // A pure function type: the closure may not hide the tool call.
    let pure = "module t\nextern tool fetch(u: Str) -> Result<Str, Str>\nfn each(f: fn(Str) -> Result<Str, Str>) -> Int { 0 }\ntask main() -> Int requires tool.fetch { each(|u| fetch(u)) }";
    let e = compile_err(pure);
    assert!(e.contains("needs capability `tool.fetch`") && e.contains("requires(tool.fetch)"), "{e}");
    // Calling an effectful function value needs the effect at the call site.
    let caller = "module t\ntask run(f: task(Str) -> Str requires(tool.x)) -> Str { f(\"a\") }";
    assert!(compile_err(caller).contains("needs capability `tool.x`"));
    // Function types must agree on effects.
    let mismatch = "module t\nextern tool x(a: Str) -> Str\ntask g(a: Str) -> Str requires tool.x { x(a) }\nfn h(f: fn(Str) -> Str) -> Int { 0 }\nfn k() -> Int { h(g) }";
    assert!(compile_err(mismatch).contains("needs capability `tool.x`, but the expected function type"));
}

#[test]
fn function_values_are_opaque() {
    let cases: &[(&str, &str)] = &[
        ("module t\nfn f() -> Str { str(|x: Int| x) }", "cannot turn a function value into text"),
        ("module t\nfn f() -> Bool { let a = |x: Int| x\n a == a }", "cannot use function values"),
        ("module t\nstruct S { f: fn(Int) -> Int }", "cannot hold a function value"),
        ("module t\nstruct Box<T> { v: T }\nfn f() -> Int { let b = Box { v: |x: Int| x }\n 1 }", "cannot hold a function value"),
        ("module t\nworkflow w(f: fn(Int) -> Int) -> Int { 1 }", "cannot take or return a function value"),
        ("module t\nextern tool t(f: fn(Int) -> Int) -> Int", "cannot take or return a function value"),
        ("module t\ntask f() -> Int { let g = checkpoint \"c\" { |x: Int| x }\n 1 }", "cannot return a function value"),
        ("module t\ntask f() -> Int { let g = || checkpoint \"c\" { 1 }\n g() }", "not allowed inside a closure"),
        ("module t\nextern tool t(a: Int) -> Int\nfn f() -> Int { let g = t\n 1 }", "cannot be used as a value"),
        ("module t\nfn f(g: Int) -> Int { g(1) }", "is not a function"),
        ("module t\nfn f() -> Int { let g = |h| h(1)\n 1 }", "cannot infer the function type"),
    ];
    for (src, want) in cases {
        let e = compile_err(src);
        assert!(e.contains(want), "{src}\n  want: {want}\n  got:  {e}");
    }
}

#[test]
fn closures_and_generics_keep_secrets_sealed() {
    let leaks: &[(&str, &str)] = &[
        // Through a generic function: `str` on T is refused for every T.
        ("module t\nextern secret key() -> Secret<Str>\nfn show<T>(x: T) -> Str { str(x) }\ntask f() -> Str requires secret.key { show(key()) }", "type parameter"),
        // Through a generic struct or enum: instances cannot hold secrets.
        ("module t\nextern secret key() -> Secret<Str>\nstruct Box<T> { v: T }\ntask f() -> Int requires secret.key { let b = Box { v: key() }\n 1 }", "cannot hold a secret"),
        ("module t\nextern secret key() -> Secret<Str>\nenum Opt<T> { No, Yes(T) }\ntask f() -> Int requires secret.key { let b = Opt.Yes(key())\n 1 }", "cannot hold a secret"),
        ("module t\nstruct Box<T> { v: T }\nfn f(b: Box<Secret<Str>>) -> Int { 1 }", "cannot hold a secret"),
        // Through a closure parameter: the concrete type is checked in the body.
        ("module t\nextern secret key() -> Secret<Str>\nfn apply<T>(x: T, f: fn(T) -> Str) -> Str { f(x) }\ntask f() -> Str requires secret.key { apply(key(), |s| str(s)) }", "would reveal a secret"),
        // A closure that captured a secret is as opaque as the secret.
        ("module t\nextern secret key() -> Secret<Str>\ntask f() -> Str requires secret.key { let k = key()\n let g = || k\n str(g) }", "function value"),
        ("module t\nextern secret key() -> Secret<Str>\nfn id<T>(x: T) -> T { x }\nworkflow w() -> Secret<Str> requires secret.key { id(key()) }", "cannot return a secret"),
    ];
    for (src, want) in leaks {
        let e = compile_err(src);
        assert!(e.contains(want), "{src}\n  want: {want}\n  got:  {e}");
    }
    // Allowed: secrets pass through generic code and closures to a tool
    // parameter declared Secret<T>, and stay redacted everywhere else.
    let src = r#"
module t
extern secret api_key() -> Secret<Str>
extern tool call(key: Secret<Str>, body: Str) -> Result<Str, Str>
fn id<T>(x: T) -> T { x }
task each(xs: List<Str>, send: task(Str) -> Result<Str, Str> requires(tool.call)) -> Int requires tool.call {
    let mut ok = 0
    for x in xs {
        match send(x) {
            Ok(_) => { ok = ok + 1 },
            Err(_) => {},
        }
    }
    ok
}
task main() -> Int requires secret.api_key, tool.call {
    let k = id(api_key())
    each(["a", "b"], |b| call(k, b))
}
"#;
    let p = compile(src);
    assert_eq!(p.ir_version, 2);
    let mut h = mock(&[("call", MockTool { echo: true, echo_arg: 1, ..Default::default() })]);
    h.tools.insert("api_key".into(), MockTool { result: Some(serde_json::json!("s3cr3t")), ..Default::default() });
    let mut vm = Vm::new(&p, h, grants(&["secret.api_key", "tool.call"]));
    assert_eq!(int(&vm.run("main", vec![]).unwrap()), 2);
    // The tool saw the key in clear (that is the point) ...
    assert_eq!(vm.host.arg_log.iter().filter(|a| a["key"] == "s3cr3t").count(), 2);
    assert!(!vm.output.iter().any(|o| o.contains("s3cr3t")));
}

#[test]
fn closures_across_modules_and_generic_members() {
    let dir = std::env::temp_dir().join(format!("zal-w3-mod-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("lib.zal"),
        "module lib\npub struct Box<T> { v: T }\npub fn map<T, U>(b: Box<T>, f: fn(T) -> U) -> Box<U> { Box { v: f(b.v) } }\npub fn twice(x: Int) -> Int { x * 2 }\nfn hidden(x: Int) -> Int { x }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.zal"),
        "module app\nimport \"lib.zal\" as lib\nfn main() -> Int {\n    let b: lib.Box<Int> = lib.Box { v: 20 }\n    let c = lib.map(b, lib.twice)\n    let d = lib.map(c, |x| str(x))\n    c.v + len(d.v)\n}\n",
    )
    .unwrap();
    let r = zal_compiler::compile_file(&dir.join("main.zal"), &[]);
    let _ = std::fs::remove_dir_all(&dir);
    let p = r.unwrap_or_else(|ds| panic!("{}", ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n")));
    let mut vm = Vm::new(&p, MockHost::default(), grants(&[]));
    assert_eq!(int(&vm.run("main", vec![]).unwrap()), 42);
}

// ---------------------------------------------------------------- budgets

const BUDGETS: &str = r#"
module t
extern tool ask(q: Str) -> Str
extern tool flaky(x: Int) -> Result<Int, Str>

fn code(e: BudgetError) -> Int {
    match e {
        BudgetError.Timeout => -1,
        BudgetError.Steps => -2,
        BudgetError.ToolCalls => -3,
        BudgetError.Retries => -4,
        BudgetError.Tokens => -5,
        BudgetError.Cost => -6,
        BudgetError.Memory => -7,
    }
}
fn spin(n: Int) -> Int {
    let mut i = 0
    while i < n { i = i + 1 }
    i
}
fn steps(n: Int) -> Int {
    let r = budget(max_steps: 10000) { spin(n) }
    match r {
        Ok(v) => v,
        Err(e) => code(e),
    }
}
task asks(n: Int) -> Int requires tool.ask {
    let mut i = 0
    while i < n {
        ask("q")
        i = i + 1
    }
    i
}
task calls(n: Int) -> Int requires tool.ask {
    match budget(max_tool_calls: 3) { asks(n) } {
        Ok(v) => v,
        Err(e) => code(e),
    }
}
task tokens(n: Int) -> Int requires tool.ask {
    match budget(max_tokens: 100) { asks(n) } {
        Ok(v) => v,
        Err(e) => code(e),
    }
}
task cost(n: Int) -> Int requires tool.ask {
    match budget(max_cost_micros: 2500) { asks(n) } {
        Ok(v) => v,
        Err(e) => code(e),
    }
}
task nested_inner_fails() -> Int requires tool.ask {
    let outer = budget(max_tokens: 100) {
        let inner = budget(max_tokens: 50) { asks(2) }
        match inner {
            Ok(v) => v,
            Err(e) => code(e) * 10,
        }
    }
    match outer {
        Ok(v) => v,
        Err(e) => code(e),
    }
}
task nested_outer_fails() -> Int requires tool.ask {
    let outer = budget(max_tokens: 60) {
        let inner = budget(max_steps: 1000000) { asks(2) }
        match inner {
            Ok(v) => v,
            Err(e) => code(e) * 10,
        }
    }
    match outer {
        Ok(v) => v,
        Err(e) => code(e),
    }
}
task retries() -> Int requires tool.flaky {
    match budget(max_retries: 2) { retry(5) { flaky(1) } } {
        Ok(x) => match x {
            Ok(v) => v,
            Err(_) => -100,
        },
        Err(e) => code(e),
    }
}
task slow() -> Int {
    match budget(timeout: 50ms) {
        sleep(5s)
        1
    } {
        Ok(v) => v,
        Err(e) => code(e),
    }
}
workflow capped() -> Int requires tool.ask budget { max_tokens: 50 } { asks(3) }
"#;

fn budget_host() -> MockHost {
    mock(&[("ask", usage(40, 1000)), ("flaky", MockTool { echo: true, fail_first: 4, ..Default::default() })])
}

fn budget_run(entry: &str, args: Vec<Value>) -> (Result<Value, String>, Vec<String>) {
    let p = compile(BUDGETS);
    let mut vm = Vm::new(&p, budget_host(), grants(&["tool.ask", "tool.flaky"]));
    let r = vm.run(entry, args).map_err(|e| e.msg);
    let log = vm.host.log.clone();
    (r, log)
}

#[test]
fn nested_budgets_are_ir_v3() {
    let p = compile(BUDGETS);
    assert_eq!(p.ir_version, 3);
    assert_eq!(p.v3_feature(), Some("nested budget"));
    assert!(p.enum_def("BudgetError").is_some());
    // Programs without the new budgets keep their version.
    assert_eq!(compile("module t\nfn f() -> Int { 1 }").ir_version, 1);
}

#[test]
fn step_budget() {
    assert_eq!(budget_run("steps", vec![Value::Int(100)]).0.unwrap(), Value::Int(100));
    assert_eq!(budget_run("steps", vec![Value::Int(1_000_000)]).0.unwrap(), Value::Int(-2));
}

#[test]
fn tool_call_budget_stops_before_the_call() {
    assert_eq!(budget_run("calls", vec![Value::Int(3)]).0.unwrap(), Value::Int(3));
    let (r, log) = budget_run("calls", vec![Value::Int(10)]);
    assert_eq!(r.unwrap(), Value::Int(-3));
    assert_eq!(log.len(), 3, "the call over the limit must not reach the host");
}

#[test]
fn token_and_cost_budgets_count_host_usage() {
    assert_eq!(budget_run("tokens", vec![Value::Int(2)]).0.unwrap(), Value::Int(2));
    let (r, log) = budget_run("tokens", vec![Value::Int(10)]);
    assert_eq!(r.unwrap(), Value::Int(-5));
    assert_eq!(log.len(), 3, "the third answer crosses 100 tokens");
    assert_eq!(budget_run("cost", vec![Value::Int(2)]).0.unwrap(), Value::Int(2));
    assert_eq!(budget_run("cost", vec![Value::Int(3)]).0.unwrap(), Value::Int(-6));
}

#[test]
fn inner_budgets_only_narrow() {
    assert_eq!(budget_run("nested_inner_fails", vec![]).0.unwrap(), Value::Int(-50));
    assert_eq!(budget_run("nested_outer_fails", vec![]).0.unwrap(), Value::Int(-5));
}

#[test]
fn retry_and_timeout_budgets() {
    assert_eq!(budget_run("retries", vec![]).0.unwrap(), Value::Int(-4));
    let t = std::time::Instant::now();
    assert_eq!(budget_run("slow", vec![]).0.unwrap(), Value::Int(-1));
    assert!(t.elapsed() < Duration::from_secs(4), "the scope's sleep was not cancelled");
}

#[test]
fn workflow_token_budget_traps_the_run() {
    let (r, _) = budget_run("capped", vec![]);
    assert_eq!(r.unwrap_err(), "budget exceeded: more than 50 tokens");
}

#[test]
fn host_caps_tighten_token_budgets() {
    let p = compile(BUDGETS);
    let mut broker = grants(&["tool.ask"]);
    broker.caps.max_tokens = Some(10);
    let mut vm = Vm::new(&p, budget_host(), broker);
    assert_eq!(vm.run("capped", vec![]).unwrap_err().msg, "budget exceeded: more than 10 tokens");
}

// ------------------------------- limits that only the host sets (ZAL 0.4.2)

/// A program that names no limit itself, so it is IR v1 or v2.
const PLAIN: &str = r#"
module t
extern tool ask(q: Str) -> Str
extern tool flaky(x: Int) -> Result<Int, Str>
fn again() -> Int { let t = spawn again()
    await t }
fn tasks(n: Int) -> Int { let mut i = 0
    while i < n { let t = spawn one()
        i = i + await t }
    i }
fn one() -> Int { 1 }
task tries(n: Int) -> Result<Int, Str> requires tool.flaky { retry(n) { flaky(5) } }
task steps3() -> Int requires tool.ask {
    let a = checkpoint "s1" { len(ask("a")) + tasks(50) }
    let b = checkpoint "s2" { len(ask("b")) + tasks(50) }
    let c = checkpoint "s3" { len(ask("c")) + tasks(50) }
    a + b + c
}
"#;

#[test]
fn a_host_step_cap_stops_a_task_that_only_starts_tasks() {
    let p = compile(PLAIN);
    let mut broker = grants(&[]);
    broker.caps.max_steps = Some(1000);
    let mut vm = Vm::new(&p, mock(&[]), broker);
    vm.set_time_limit(Duration::from_secs(60));
    assert_eq!(vm.run("again", vec![]).unwrap_err().msg, "budget exceeded: more than 1000 steps");
    assert!(vm.stats.steps <= 1100, "{} steps before the cap held", vm.stats.steps);
}

#[test]
fn a_started_task_is_one_step() {
    let p = compile(PLAIN);
    let mut vm = Vm::new(&p, mock(&[]), grants(&[]));
    assert_eq!(int(&vm.run("tasks", vec![Value::Int(10)]).unwrap()), 10);
    // Ten tasks and ten loop iterations.
    assert_eq!(vm.stats.steps, 20);
}

#[test]
fn a_host_retry_cap_is_refused_when_nothing_would_count_retries() {
    let broker = || {
        let mut b = grants(&["tool.flaky"]);
        b.caps.max_retries = Some(1);
        b
    };
    let host = || mock(&[("flaky", MockTool { echo: true, fail_first: 100, ..Default::default() })]);
    let p = compile(PLAIN);
    assert!(p.uncounted_retries);
    assert_eq!(p.ir_version, 2, "the note does not change the IR version");
    // Also after a round trip through an IR file.
    let q = zal_ir::Program::from_json(&p.to_json()).unwrap();
    for p in [&p, &q] {
        let mut vm = Vm::new(p, host(), broker());
        let e = vm.run("tries", vec![Value::Int(5)]).unwrap_err().msg;
        assert!(e.contains("compiled without a retry counter"), "{e}");
        assert!(vm.host.log.is_empty(), "nothing ran");
    }
    // A program that names `max_retries` counts, and the host's cap wins.
    let src = "module t\nextern tool flaky(x: Int) -> Result<Int, Str>\n\
               workflow w() -> Result<Int, Str> requires tool.flaky budget { max_retries: 50 } { retry(40) { flaky(5) } }";
    let p = compile(src);
    assert!(!p.uncounted_retries);
    let mut vm = Vm::new(&p, host(), broker());
    assert_eq!(vm.run("w", vec![]).unwrap_err().msg, "budget exceeded: more than 1 retries");
    assert_eq!(vm.host.log.len(), 2, "the first attempt and one retry");
    // Without `retry` there is nothing to count.
    let p = compile("module t\nfn f() -> Int { 1 }");
    assert_eq!(int(&Vm::new(&p, mock(&[]), broker()).run("f", vec![]).unwrap()), 1);
    // An uninstantiated generic with `retry` does not taint the program; an
    // instantiated one does.
    let unused = compile(
        "module t\nfn dead<T>(x: T) -> Result<T, Str> { retry(3) { Ok(x) } }\nfn ok() -> Int { 7 }",
    );
    assert!(!unused.uncounted_retries);
    assert_eq!(int(&Vm::new(&unused, host(), broker()).run("ok", vec![]).unwrap()), 7);
    let used = compile(
        "module t\nfn live<T>(x: T) -> Result<T, Str> { retry(3) { Ok(x) } }\nfn run() -> Result<Int, Str> { live(1) }",
    );
    assert!(used.uncounted_retries);
}

#[test]
fn resuming_uncounted_retries_program_matches_journal_without_the_flag() {
    let p = compile(PLAIN);
    assert!(p.uncounted_retries);
    assert!(p.to_json().contains("\"uncounted_retries\""));
    let old = zal_ir::Program { uncounted_retries: false, ..p.clone() };
    assert!(!old.to_json().contains("\"uncounted_retries\""));

    let store = InMemoryJournalStore::new();
    let mut b1 = grants(&["tool.ask"]);
    b1.caps.max_tool_calls = Some(1);
    let mut vm1 = Vm::new(&old, mock(&[("ask", usage(40, 7))]), b1);
    vm1.set_journal("r", Box::new(store.clone())).unwrap();
    assert_eq!(vm1.run("steps3", vec![]).unwrap_err().msg, "budget exceeded: more than 1 tool calls");

    let mut vm2 = Vm::new(&p, mock(&[("ask", usage(40, 7))]), grants(&["tool.ask"]));
    vm2.set_journal("r", Box::new(store)).unwrap();
    assert_eq!(int(&vm2.run("steps3", vec![]).unwrap()), 3 * (6 + 50));
    assert_eq!(vm2.stats.replayed, 1);
    assert_eq!(vm2.host.log.len(), 2, "checkpoint s1 replayed without re-running ask");
}

#[test]
fn a_step_budget_scope_stops_at_a_task_start() {
    let src = "module t
fn one() -> Int { 1 }
fn hit() -> Int {
    match budget(max_steps: 1) {
        let a = spawn one()
        let b = spawn one()
        await a + await b
    } {
        Ok(v) => v,
        Err(e) => match e { BudgetError.Steps => -3, _ => -9 },
    }
}
fn fit() -> Int {
    match budget(max_steps: 2) {
        let a = spawn one()
        let b = spawn one()
        await a + await b
    } {
        Ok(v) => v,
        Err(_) => -9,
    }
}";
    let p = compile(src);
    let mut vm = Vm::new(&p, mock(&[]), grants(&[]));
    assert_eq!(int(&vm.run("hit", vec![]).unwrap()), -3);
    assert_eq!(int(&vm.run("fit", vec![]).unwrap()), 2);
}

#[test]
fn budget_spawn_counts_as_one_step() {
    let src = "module t
fn one_scope() -> Int {
    match budget(max_steps: 10) { 1 } { Ok(v) => v, Err(_) => 0 }
}
fn two_scopes() -> Int {
    let a = match budget(max_steps: 10) { 1 } { Ok(v) => v, Err(_) => 0 }
    let b = match budget(max_steps: 10) { 1 } { Ok(v) => v, Err(_) => 0 }
    a + b
}";
    let p = compile(src);
    let mut vm = Vm::new(&p, mock(&[]), grants(&[]));
    assert_eq!(int(&vm.run("one_scope", vec![]).unwrap()), 1);
    assert_eq!(vm.stats.steps, 1);

    let mut vm2 = Vm::new(&p, mock(&[]), grants(&[]));
    assert_eq!(int(&vm2.run("two_scopes", vec![]).unwrap()), 2);
    assert_eq!(vm2.stats.steps, 2);

    let mut broker = grants(&[]);
    broker.caps.max_steps = Some(1);
    let mut vm3 = Vm::new(&p, mock(&[]), broker);
    let err = vm3.run("two_scopes", vec![]).unwrap_err();
    assert_eq!(err.msg, "budget exceeded: more than 1 steps");
    assert!(err.trace.iter().any(|l| l.contains("two_scopes (line 7)")), "{:?}", err.trace);
}

#[test]
fn calls_replayed_resets_when_a_vm_is_reused() {
    let src = "module t
extern tool ask(q: Str) -> Str
task steps3() -> Int requires tool.ask {
    let a = checkpoint \"s1\" { len(ask(\"a\")) }
    let b = checkpoint \"s2\" { len(ask(\"b\")) }
    let c = checkpoint \"s3\" { len(ask(\"c\")) }
    a + b + c
}
task two() -> Int requires tool.ask { len(ask(\"x\")) + len(ask(\"y\")) }";
    let p = compile(src);
    let store = InMemoryJournalStore::new();
    let cap2 = || {
        let mut b = grants(&["tool.ask"]);
        b.caps.max_tool_calls = Some(2);
        b
    };
    let mut seed = Vm::new(&p, mock(&[("ask", usage(1, 1))]), cap2());
    seed.set_journal("r", Box::new(store.clone())).unwrap();
    assert_eq!(seed.run("steps3", vec![]).unwrap_err().msg, "budget exceeded: more than 2 tool calls");

    let mut vm = Vm::new(&p, mock(&[("ask", usage(1, 1))]), cap2());
    vm.set_journal("r", Box::new(store)).unwrap();
    assert_eq!(vm.run("steps3", vec![]).unwrap_err().msg, "budget exceeded: more than 2 tool calls");
    assert_eq!(vm.stats.replayed, 2);

    // Reusing the same VM for a fresh run resets `calls_replayed`.
    vm.take_journal();
    assert_eq!(int(&vm.run("two", vec![]).unwrap()), 12);
}

#[test]
fn declared_max_tool_calls_stays_per_process_on_resume() {
    let src = "module t
extern tool ask(q: Str) -> Str
workflow w() -> Int requires tool.ask budget { max_tool_calls: 2 } {
    let a = checkpoint \"s1\" { len(ask(\"a\")) }
    let b = checkpoint \"s2\" { len(ask(\"b\")) }
    let c = checkpoint \"s3\" { len(ask(\"c\")) }
    a + b + c
}";
    let p = compile(src);
    let store = InMemoryJournalStore::new();
    // Set a wide host cap so `metered` is true and checkpoints journal usage;
    // the program's own `max_tool_calls: 2` must still ignore `calls_replayed`.
    let broker = || {
        let mut b = grants(&["tool.ask"]);
        b.caps.max_tool_calls = Some(100);
        b
    };

    let mut vm1 = Vm::new(&p, mock(&[("ask", usage(1, 1))]), broker());
    vm1.set_journal("r", Box::new(store.clone())).unwrap();
    assert_eq!(vm1.run("w", vec![]).unwrap_err().msg, "budget exceeded: more than 2 tool calls");
    assert_eq!(vm1.host.log.len(), 2);

    let mut vm2 = Vm::new(&p, mock(&[("ask", usage(1, 1))]), broker());
    vm2.set_journal("r", Box::new(store)).unwrap();
    assert_eq!(int(&vm2.run("w", vec![]).unwrap()), 18);
    assert_eq!(vm2.stats.replayed, 2);
    assert_eq!(vm2.host.log.len(), 1, "only checkpoint s3 ran in the resumed process");
}

#[test]
fn reset_run_cancels_old_calls_before_early_refusal() {
    struct CancelHost {
        inner: MockHost,
        cancelled: Vec<u64>,
    }
    impl zal_vm::Host for CancelHost {
        fn call(&mut self, id: u64, ext: &zal_ir::Extern, args: Vec<Value>, prog: &zal_ir::Program) -> zal_vm::Reply {
            self.inner.call(id, ext, args, prog)
        }
        fn poll(&mut self, until: Option<std::time::Instant>, prog: &zal_ir::Program) -> Vec<(u64, Result<Value, String>)> {
            self.inner.poll(until, prog)
        }
        fn cancel(&mut self, id: u64) {
            self.cancelled.push(id);
            self.inner.cancel(id);
        }
    }
    let src = r#"module t
extern tool hang(n: Int) -> Int
workflow bad() -> Int requires tool.hang {
    let (a, b) = parallel { hang(1), { sleep(1ms) 1 / (len("") * 1) } }
    a + b
}"#;
    let p = compile(src);
    let mut inner = MockHost::default();
    inner.tools.insert("hang".into(), MockTool { latency: Duration::from_secs(600), echo: true, ..Default::default() });
    let mut b = grants(&["tool.hang"]);
    b.caps.max_parallel = Some(4);
    let mut vm = Vm::new(&p, CancelHost { inner, cancelled: vec![] }, b);
    assert!(vm.run("bad", vec![]).is_err());
    assert!(vm.host.cancelled.is_empty(), "old call stays open until the next run");

    // Next run is refused early by `max_parallel: 0` (since `bad` has effects),
    // yet `reset_run` cancels the previous run's pending call before trapping.
    vm.broker.caps.max_parallel = Some(0);
    let err = vm.run("bad", vec![]).unwrap_err();
    assert!(err.msg.contains("`max_parallel` is 0"), "{}", err.msg);
    assert_eq!(vm.host.cancelled.len(), 1, "early refusal must cancel old in-flight calls");
}

#[test]
fn verifier_refuses_zero_max_parallel() {
    let mut p = compile("module t\nfn f() -> Int { 1 }");
    p.functions[0].budget = Some(zal_ir::Budget { max_parallel: Some(0), ..Default::default() });
    let e = p.verify().unwrap_err();
    assert!(e.contains("`max_parallel` 0"), "{e}");
    let mut vm = zal_vm::Vm::new(&p, mock(&[]), grants(&[]));
    let e = vm.run("f", vec![]).unwrap_err().msg;
    assert!(e.contains("`max_parallel` 0"), "{e}");
}

#[test]
fn host_caps_count_what_ran_before_a_resume() {
    let p = compile(PLAIN);
    assert!(p.ir_version < 3);
    // Each step asks for 40 tokens (cost 7) and takes more than 100 steps, so
    // the third one crosses each limit below. The limit cuts the first run.
    let run = |store: &InMemoryJournalStore, set: &dyn Fn(&mut zal_ir::Budget)| {
        let mut b = grants(&["tool.ask"]);
        set(&mut b.caps);
        let mut vm = Vm::new(&p, mock(&[("ask", usage(40, 7))]), b);
        vm.set_journal("r", Box::new(store.clone())).unwrap();
        let r = vm.run("steps3", vec![]).map_err(|e| e.msg);
        (r, vm.stats.replayed)
    };
    type Set = fn(&mut zal_ir::Budget);
    let cases: &[(Set, &str)] = &[
        (|b| b.max_tokens = Some(100), "budget exceeded: more than 100 tokens"),
        (|b| b.max_cost_micros = Some(20), "budget exceeded: cost above 20 micro-units"),
        (|b| b.max_tool_calls = Some(2), "budget exceeded: more than 2 tool calls"),
        (|b| b.max_steps = Some(250), "budget exceeded: more than 250 steps"),
    ];
    for (set, want) in cases {
        // Uninterrupted: the third step crosses the limit; two are journaled.
        let store = InMemoryJournalStore::new();
        let (r, _) = run(&store, set);
        assert_eq!(r.unwrap_err(), *want);
        // Resumed: the two steps count again, so the limit holds again.
        let (r, replayed) = run(&store, set);
        assert_eq!((r.unwrap_err().as_str(), replayed), (*want, 2));
        // Without the cap the same journal finishes.
        assert!(run(&store, &|_| {}).0.is_ok());
    }
}

#[test]
fn a_parallel_cap_of_zero_and_an_endless_time_limit_end_cleanly() {
    let p = compile(PLAIN);
    let mut broker = grants(&["tool.ask"]);
    broker.caps.max_parallel = Some(0);
    let mut vm = Vm::new(&p, mock(&[("ask", usage(1, 1))]), broker);
    let e = vm.run("steps3", vec![]).unwrap_err().msg;
    assert!(e.contains("`max_parallel` is 0"), "{e}");
    // Code that calls nothing still runs.
    assert_eq!(int(&vm.run("one", vec![]).unwrap()), 1);
    vm.set_time_limit(Duration::MAX);
    assert_eq!(int(&vm.run("one", vec![]).unwrap()), 1);
}

#[test]
fn budget_diagnostics() {
    let cases: &[(&str, &str)] = &[
        ("module t\nfn f() -> Int { match budget(max_tokens: 100) { budget(max_tokens: 500) { 1 } } { Ok(_) => 1, Err(_) => 0 } }", "inner budget `max_tokens: 500` exceeds the enclosing budget `max_tokens: 100`"),
        ("module t\nworkflow w() -> Int budget { max_steps: 10 } { match budget(max_steps: 20) { 1 } { Ok(v) => v, Err(_) => 0 } }", "exceeds the enclosing budget `max_steps: 10`"),
        ("module t\nfn f() -> Int { match budget(max_tokens: -5) { 1 } { Ok(v) => v, Err(_) => 0 } }", "needs a positive literal, got -5"),
        ("module t\nfn f() -> Int { match budget(max_tokens: 0) { 1 } { Ok(v) => v, Err(_) => 0 } }", "needs a positive literal, got 0"),
        ("module t\nworkflow w() -> Int budget { max_parallel: 2 } { match budget(max_parallel: 4) { 1 } { Ok(v) => v, Err(_) => 0 } }", "inner budget `max_parallel: 4` exceeds the enclosing budget `max_parallel: 2`"),
        ("module t\nfn f() -> Int { match budget(max_parallel: 0) { 1 } { Ok(v) => v, Err(_) => 0 } }", "needs a positive literal"),
        ("module t\nfn f() -> Int { match budget(max_cost: 2) { 1 } { Ok(v) => v, Err(_) => 0 } }", "unknown budget key `max_cost`"),
        ("module t\nfn f(n: Int) -> Int { match budget(max_tokens: n) { 1 } { Ok(v) => v, Err(_) => 0 } }", "needs a positive literal"),
    ];
    for (src, want) in cases {
        let e = compile_err(src);
        assert!(e.contains(want), "{src}\n  want: {want}\n  got:  {e}");
    }
    let m = zal_compiler::parse_source(cases[0].0, "t.zal").unwrap();
    let msg = compile_err(cases[0].0);
    let d = zal_compiler::Diag { file: "t.zal".into(), line: 2, col: 0, msg };
    assert_eq!(zal_compiler::hints::code(&d.msg), "budget");
    assert!(zal_compiler::hints::hint(&d, &[m]).unwrap_or_default().contains("use at most 100"));
}

#[test]
fn budget_accounting_survives_checkpoint_and_resume() {
    // Each step asks once (40 tokens). The run crashes in step 3; on resume
    // steps 1-2 are replayed from the journal and charged again, so the
    // scope fails at the same point it would have without the crash.
    let src = r#"
module t
extern tool ask(q: Str) -> Str
extern tool ping(n: Int) -> Int
task work() -> Int requires tool.ask, tool.ping {
    let a = checkpoint "s1" { ask("a")
 1 }
    let b = checkpoint "s2" { ask("b")
 2 }
    let c = checkpoint "s3" { ping(3) }
    let d = checkpoint "s4" { ask("d")
 4 }
    a + b + c + d
}
workflow w() -> Int requires tool.ask, tool.ping {
    match budget(max_tokens: 100) { work() } {
        Ok(v) => v,
        Err(e) => match e {
            BudgetError.Tokens => -5,
            _ => -9,
        },
    }
}
"#;
    let p = compile(src);
    let store = InMemoryJournalStore::new();
    let host = || mock(&[("ask", usage(40, 0)), ("ping", MockTool { echo: true, crash_first: 1, ..Default::default() })]);
    let mut vm = Vm::new(&p, host(), grants(&["tool.ask", "tool.ping"]));
    vm.set_journal("r1", Box::new(store.clone())).unwrap();
    assert!(vm.run("w", vec![]).unwrap_err().msg.contains("mock crash"));
    let mut s = store.clone();
    let entries = s.list("r1").unwrap();
    let s1 = entries.iter().find(|(k, _)| k.ends_with("s1#0")).expect("s1 journaled");
    let u = Usage::from_json(s1.1.usage.as_ref().expect("usage journaled")).unwrap();
    assert_eq!((u.tokens, u.tool_calls), (40, 1));
    assert!(u.steps > 0);
    // Resume: ping works now; s4's 40 tokens would make 120 > 100.
    let mut h = host();
    h.tools.get_mut("ping").unwrap().crash_first = 0;
    let mut vm = Vm::new(&p, h, grants(&["tool.ask", "tool.ping"]));
    vm.set_journal("r1", Box::new(store.clone())).unwrap();
    assert_eq!(int(&vm.run("w", vec![]).unwrap()), -5);
    assert_eq!(vm.stats.replayed, 2);
    assert_eq!(vm.host.log, ["ping", "ask"], "replayed steps did not run again");
}

// ------------------------------------------------- bounds (ZAL 0.5)

const BOUNDED: &str = r#"
module t
fn contains<T: Eq>(xs: List<T>, x: T) -> Bool {
    let mut found = false
    for y in xs { if y == x { found = true } }
    found
}
fn max_of<T: Ord>(xs: List<T>, init: T) -> T {
    let mut m = init
    for y in xs { if y > m { m = y } }
    m
}
fn label<T: Show>(x: T) -> Str { "v=" + str(x) }
fn same_list<T: Eq>(a: List<T>, b: List<T>) -> Bool { a == b }
fn index_of<T: Ord>(xs: List<T>, x: T) -> Int {
    if contains(xs, x) { 1 } else { 0 }
}
fn main() -> Int {
    let mut n = 0
    if contains([1, 2, 3], 2) { n = n + 1 }
    if !contains(["a", "b"], "c") { n = n + 10 }
    n = n + max_of([4, 9, 2], 0) * 100
    if max_of(["x", "z", "y"], "a") == "z" { n = n + 1000 }
    if label(7) == "v=7" { n = n + 10000 }
    if same_list([[1], [2]], [[1], [2]]) { n = n + 100000 }
    n + index_of([1, 2], 2) * 1000000
}
"#;

#[test]
fn bounded_type_parameters_compare_order_and_print() {
    assert_eq!(run_int(BOUNDED, "main", vec![], MockHost::default(), &[]), 1_111_911);
}

#[test]
fn bound_diagnostics_have_codes_and_fix_hints() {
    let cases: &[(&str, &str, &str)] = &[
        ("module t\nfn lt<T: Eq>(a: T, b: T) -> Bool { a < b }", "needs the bound `Ord`", "<T: Ord>"),
        ("module t\nfn eq<T: Show>(a: T, b: T) -> Bool { a == b }", "needs the bound `Eq`", "<T: Eq>"),
        ("module t\nfn f<T: Hash>(a: T) -> T { a }", "unknown bound `Hash`", "Eq, Ord, Show"),
        ("module t\nfn m<T: Ord>(a: T, b: T) -> Bool { a < b }\nfn f() -> Bool { m([1], [2]) }", "does not meet the bound `T: Ord`", "a type that meets `Ord`"),
        ("module t\nfn e<T: Eq>(a: T, b: T) -> Bool { a == b }\nfn f() -> Bool { e(|x: Int| x, |x: Int| x) }", "does not meet the bound `T: Eq`", "meets `Eq`"),
        ("module t\nfn e<T: Eq>(a: T, b: T) -> Bool { a == b }\nfn g<U>(a: U) -> Bool { e(a, a) }", "does not meet the bound `T: Eq`", "<U: Eq>"),
    ];
    for (src, msg, fix) in cases {
        let m = zal_compiler::parse_source(src, "t.zal").unwrap();
        let err = compile_err(src);
        assert!(err.contains(msg), "{src}\n  want: {msg}\n  got:  {err}");
        let first = err.split(" | ").next().unwrap();
        let d = zal_compiler::Diag { file: "t.zal".into(), line: 1, col: 0, msg: first.into() };
        assert_eq!(zal_compiler::hints::code(&d.msg), "generic", "{}", d.msg);
        let hint = zal_compiler::hints::hint(&d, &[m]).unwrap_or_default();
        assert!(hint.contains(fix), "{src}\n  hint: {hint}");
    }
}

#[test]
fn bounds_keep_secrets_sealed() {
    let src = "module t\nextern secret k() -> Secret<Str>\nfn e<T: Eq>(a: T, b: T) -> Bool { a == b }\ntask f() -> Bool requires secret.k { let x = k()\n e(x, x) }";
    let err = compile_err(src);
    assert!(err.contains("does not meet the bound `T: Eq`") || err.contains("secret"), "{err}");
    let src = "module t\nextern secret k() -> Secret<Str>\nfn s<T: Show>(a: T) -> Str { str(a) }\ntask f() -> Str requires secret.k { s(k()) }";
    let err = compile_err(src);
    assert!(err.contains("bound `T: Show`") || err.contains("secret"), "{err}");
}

#[test]
fn bounds_only_on_functions_and_formatted() {
    let err = zal_compiler::parse_source("module t\nstruct Box<T: Eq> { v: T }", "t.zal").map(|_| ()).unwrap_err();
    assert!(format!("{err:?}").contains("bounds belong on the functions"), "{err:?}");
    let src = "module t\n\nfn m<T: Ord + Show, U>(a: T, b: U) -> T {\n    a\n}\n";
    let out = zal_compiler::fmt::format_source(src, "t.zal").unwrap();
    assert!(out.contains("fn m<T: Ord + Show, U>("), "{out}");
}

// ------------------------------------------------ re-exports (ZAL 0.5)

#[test]
fn reexported_members_run_like_their_source() {
    // CARGO_MANIFEST_DIR is vm/ here and backends/cranelift/ when included there.
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let main = [base.join("../tests/modules/reexport/main.zal"), base.join("../../tests/modules/reexport/main.zal")].into_iter().find(|p| p.exists()).expect("fixture");
    let p = zal_compiler::compile_file(&main, &[main.parent().unwrap().to_path_buf()]).unwrap_or_else(|ds| panic!("{}", ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n")));
    let mut vm = Vm::new(&p, MockHost::default(), grants(&[]));
    assert_eq!(int(&vm.run("total", vec![Value::Int(1)]).unwrap()), 14);
}

// ------------------------------------- max_parallel per budget scope (ZAL 0.5)

const SCOPED_PARALLEL: &str = r#"
module t
extern tool slow(x: Int) -> Int
task three() -> Int requires tool.slow {
    let (a, b, c) = parallel { slow(1), slow(1), slow(1) }
    a + b + c
}
task narrow() -> Int requires tool.slow {
    match budget(max_parallel: 1) { three() } { Ok(v) => v, Err(_) => 0 - 1 }
}
task side_by_side() -> Int requires tool.slow {
    let (a, b) = parallel { narrow(), three() }
    a + b
}
"#;

fn slow_host() -> MockHost {
    mock(&[("slow", MockTool { echo: true, latency: Duration::from_millis(20), ..Default::default() })])
}

#[test]
fn max_parallel_in_a_budget_scope_serializes_its_calls() {
    let p = compile(SCOPED_PARALLEL);
    let mut vm = Vm::new(&p, slow_host(), grants(&["tool.slow"]));
    assert_eq!(int(&vm.run("narrow", vec![]).unwrap()), 3);
    assert_eq!(vm.stats.max_inflight, 1, "the scope allows one call in flight");
    assert!(vm.stats.deferred >= 2);
}

#[test]
fn a_full_scope_does_not_block_calls_outside_it() {
    let p = compile(SCOPED_PARALLEL);
    let mut vm = Vm::new(&p, slow_host(), grants(&["tool.slow"]));
    assert_eq!(int(&vm.run("side_by_side", vec![]).unwrap()), 6);
    // One call of the narrow scope plus the three unrestricted ones.
    assert_eq!(vm.stats.max_inflight, 4);
    assert_eq!(vm.stats.host_calls, 6);
}

#[test]
fn spawned_and_parallel_work_is_charged_to_the_scope() {
    // Regression (0.4 on Cranelift): a fiber spawned by native code did not
    // inherit its parent's budget meters, so `parallel` inside a scope ran
    // past the scope's token and tool-call limits.
    let src = r#"
module t
extern tool ask(q: Str) -> Str
task fan() -> Int requires tool.ask {
    match budget(max_tokens: 100) { parallel { ask("a"), ask("b"), ask("c") } } {
        Ok(_) => 1,
        Err(e) => match e {
            BudgetError.Tokens => -4,
            _ => -9,
        },
    }
}
task fan_calls() -> Int requires tool.ask {
    let r = budget(max_tool_calls: 2) {
        let t = spawn { ask("x") }
        let u = spawn { ask("y") }
        let v = spawn { ask("z") }
        await t
        await u
        await v
        0
    }
    match r {
        Ok(_) => 1,
        Err(e) => match e {
            BudgetError.ToolCalls => -2,
            _ => -9,
        },
    }
}
"#;
    let p = compile(src);
    let mut vm = Vm::new(&p, budget_host(), grants(&["tool.ask"]));
    assert_eq!(int(&vm.run("fan", vec![]).unwrap()), -4, "3 x 40 tokens > 100");
    let mut vm = Vm::new(&p, budget_host(), grants(&["tool.ask"]));
    assert_eq!(int(&vm.run("fan_calls", vec![]).unwrap()), -2, "3 calls > 2");
}

// ---------------------------------------------------------------- memory budget (0.5)

const MEMORY: &str = r#"
module t
fn grow(n: Int) -> Int {
    let mut s = "x"
    let mut i = 0
    while i < n {
        s = s + s
        i = i + 1
    }
    len(s)
}
fn fill(n: Int) -> Int {
    let mut xs: List<Int> = []
    for i in range(n) {
        xs = push(xs, i)
    }
    len(xs)
}
fn tag(e: BudgetError) -> Int {
    match e {
        BudgetError.Memory => -7,
        _ => -9,
    }
}
fn doubling(n: Int) -> Int {
    match budget(max_alloc_bytes: 100_000) { grow(n) } {
        Ok(v) => v,
        Err(e) => tag(e),
    }
}
fn listing(n: Int) -> Int {
    match budget(max_alloc_bytes: 100_000) { fill(n) } {
        Ok(v) => v,
        Err(e) => tag(e),
    }
}
fn nested(n: Int) -> Int {
    let outer = budget(max_alloc_bytes: 1_000_000) {
        let inner = budget(max_alloc_bytes: 1_000) { grow(n) }
        match inner {
            Ok(v) => v,
            Err(e) => tag(e) * 10,
        }
    }
    match outer {
        Ok(v) => v,
        Err(e) => tag(e),
    }
}
"#;

#[test]
fn a_memory_budget_stops_a_doubling_string() {
    let p = compile(MEMORY);
    let mut vm = Vm::new(&p, mock(&[]), grants(&[]));
    assert_eq!(int(&vm.run("doubling", vec![Value::Int(10)]).unwrap()), 1024, "1 KiB fits");
    // 16 MiB: the scope fails before allocating past its limit.
    let mut vm = Vm::new(&p, mock(&[]), grants(&[]));
    assert_eq!(int(&vm.run("doubling", vec![Value::Int(24)]).unwrap()), -7);
}

#[test]
fn a_memory_budget_counts_list_growth() {
    let p = compile(MEMORY);
    let mut vm = Vm::new(&p, mock(&[]), grants(&[]));
    assert_eq!(int(&vm.run("listing", vec![Value::Int(100)]).unwrap()), 100);
    let mut vm = Vm::new(&p, mock(&[]), grants(&[]));
    assert_eq!(int(&vm.run("listing", vec![Value::Int(100_000)]).unwrap()), -7);
}

#[test]
fn an_inner_memory_budget_fails_only_its_scope() {
    let p = compile(MEMORY);
    let mut vm = Vm::new(&p, mock(&[]), grants(&[]));
    assert_eq!(int(&vm.run("nested", vec![Value::Int(12)]).unwrap()), -70);
}

#[test]
fn memory_budget_keys_are_checked() {
    let e = compile_err("module t\nfn f() -> Int {\n    match budget(max_alloc_bytes: 0) { 1 } {\n        Ok(v) => v,\n        Err(_) => 0,\n    }\n}\n");
    assert!(e.contains("max_alloc_bytes"), "{e}");
    let e = compile_err("module t\nfn f() -> Int {\n    let r = budget(max_alloc_bytes: 100) {\n        let q = budget(max_alloc_bytes: 200) { 1 }\n        match q {\n            Ok(v) => v,\n            Err(_) => 0,\n        }\n    }\n    match r {\n        Ok(v) => v,\n        Err(_) => 0,\n    }\n}\n");
    assert!(e.contains("can only narrow"), "{e}");
}

#[test]
fn a_run_level_memory_cap_traps_the_run() {
    let p = compile(MEMORY);
    let mut b = grants(&[]);
    b.caps.max_alloc_bytes = Some(10_000);
    let mut vm = Vm::new(&p, mock(&[]), b);
    let e = vm.run("grow", vec![Value::Int(24)]).unwrap_err();
    assert!(e.msg.contains("allocated bytes"), "{}", e.msg);
}

#[test]
fn a_scope_timeout_stops_computation() {
    let src = "module t\nfn spin(n: Int) -> Int { let mut i = 0\n while i < n { i = i + 1 }\n i }\nfn f(n: Int) -> Int { match budget(timeout: 20ms) { spin(n) } { Ok(_) => 1, Err(e) => match e { BudgetError.Timeout => 0, _ => 9 } } }";
    let p = compile(src);
    let mut vm = Vm::new(&p, MockHost::default(), grants(&[]));
    vm.set_time_limit(Duration::from_secs(60));
    assert_eq!(int(&vm.run("f", vec![Value::Int(1 << 50)]).unwrap()), 0);
    assert_eq!(int(&vm.run("f", vec![Value::Int(10)]).unwrap()), 1);
}
