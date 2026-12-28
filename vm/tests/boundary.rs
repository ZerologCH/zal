//! Values from outside (host answers, run arguments, journal entries) are
//! checked against the declared type before a program sees them: machine code
//! relies on declared types. Interpreter and native dispatch must agree.

use std::rc::Rc;
use std::time::Instant;

use zal_ir::{Extern, Program};
use zal_vm::host::PolicyBroker;
use zal_vm::native::fake;
use zal_vm::value::{conforms, SecretBox, ZMap};
use zal_vm::*;

const DECLS: &str = "module t
type P = { a: Int, b: Str }
enum E { A, B(Int) }
enum Two { I(Int), S(Str) }
";

/// Every declared type with one value of it.
fn good() -> Vec<(&'static str, Value)> {
    let s = |x: &str| Value::Str(Rc::from(x));
    let some = |v| Value::Variant(1, Some(Rc::new(v)));
    let mut m = ZMap::default();
    m.insert(Rc::from("k"), Value::Int(1));
    vec![
        ("Unit", Value::Unit),
        ("Int", Value::Int(7)),
        ("Bool", Value::Bool(true)),
        ("Str", s("x")),
        ("Dur", Value::Dur(5)),
        ("List<Int>", Value::List(Rc::new(vec![Value::Int(1), Value::Int(2)]))),
        ("Map<Int>", Value::Map(Rc::new(m))),
        ("(Int, Str)", Value::Tuple(Rc::from(vec![Value::Int(1), s("y")]))),
        ("P", Value::Record(Rc::from(vec![Value::Int(1), s("z")]))),
        // `Some(x)`, `Err(x)` and an enum's second variant look alike in memory;
        // the payload types keep the samples apart.
        ("Option<Bool>", some(Value::Bool(false))),
        ("Result<Int, Str>", Value::Variant(0, Some(Rc::new(Value::Int(4))))),
        ("E", some(Value::Int(3))),
    ]
}

/// Values that fit no declared type above, or only look right on the outside.
fn malformed() -> Vec<(&'static str, Value)> {
    let i = || Value::Int(1);
    vec![
        ("List<Int>", Value::List(Rc::new(vec![i(), Value::Bool(true)]))),
        ("Map<Int>", Value::Map(Rc::new([(Rc::from("k"), Value::Unit)].into_iter().collect()))),
        ("(Int, Str)", Value::Tuple(Rc::from(vec![i()]))),
        ("(Int, Str)", Value::Tuple(Rc::from(vec![i(), i()]))),
        ("P", Value::Record(Rc::from(vec![i()]))),
        ("P", Value::Record(Rc::from(vec![i(), i()]))),
        ("Option<Str>", Value::Variant(1, None)),
        ("Option<Str>", Value::Variant(0, Some(Rc::new(i())))),
        ("Option<Str>", Value::Variant(2, None)),
        ("Result<Int, Str>", Value::Variant(0, Some(Rc::new(Value::Unit)))),
        ("E", Value::Variant(0, Some(Rc::new(i())))),
        ("E", Value::Variant(1, None)),
        ("E", Value::Variant(9, None)),
        ("Int", Value::Task(0)),
        ("Str", Value::Secret(Rc::new(SecretBox::new(&serde_json::json!("hidden"))))),
    ]
}

/// (declared type, value, fits): every type against the value of every type,
/// plus the malformed values.
fn cases() -> Vec<(&'static str, Value, bool)> {
    let mut out = vec![];
    for (ti, (ty, _)) in good().into_iter().enumerate() {
        out.extend(good().into_iter().enumerate().map(|(vi, (_, v))| (ty, v, ti == vi)));
    }
    out.extend(malformed().into_iter().map(|(ty, v)| (ty, v, false)));
    out
}

/// Answers every call with one value, at once or on the next poll.
struct Fixed {
    v: Value,
    later: bool,
    ready: Vec<(u64, Result<Value, String>)>,
}

impl Host for Fixed {
    fn call(&mut self, id: u64, _: &Extern, _: Vec<Value>, _: &Program) -> Reply {
        if self.later {
            self.ready.push((id, Ok(self.v.clone())));
            return Reply::Pending;
        }
        Reply::Done(Ok(self.v.clone()))
    }
    fn poll(&mut self, _: Option<Instant>, _: &Program) -> Vec<(u64, Result<Value, String>)> {
        std::mem::take(&mut self.ready)
    }
    fn cancel(&mut self, _: u64) {}
}

fn compile(body: &str) -> Program {
    zal_compiler::compile_source(&format!("{DECLS}{body}"), "t.zal").unwrap_or_else(|e| panic!("{body}\n{e:?}"))
}

fn vm(p: &Program, host: Fixed, native: bool) -> Vm<'_, Fixed, PolicyBroker> {
    let mut vm = Vm::new(p, host, PolicyBroker::new(vec!["tool.*".into()]));
    if native {
        unsafe { vm.set_native(fake::table(p)) };
    }
    vm
}

#[test]
fn host_answers_must_have_the_declared_type() {
    for (ty, v, fits) in cases() {
        let p = compile(&format!("extern tool get() -> {ty}\ntask f() -> {ty} requires tool.get {{ get() }}"));
        for (later, native) in [(false, false), (false, true), (true, false), (true, true)] {
            let r = vm(&p, Fixed { v: v.clone(), later, ready: vec![] }, native).run("f", vec![]);
            match r {
                Ok(got) => assert!(fits && got == v, "{ty}: accepted {got} (later {later}, native {native})"),
                Err(e) => {
                    assert!(!fits, "{ty}: refused its own value: {}", e.msg);
                    assert!(e.msg.contains("does not have the declared type"), "{ty}: {}", e.msg);
                    assert!(!e.msg.contains("hidden"), "{}", e.msg);
                }
            }
        }
    }
}

#[test]
fn run_arguments_must_have_the_declared_type() {
    for (ty, v, fits) in cases() {
        let p = compile(&format!("fn f(x: {ty}) -> {ty} {{ x }}"));
        for native in [false, true] {
            let r = vm(&p, Fixed { v: Value::Unit, later: false, ready: vec![] }, native).run("f", vec![v.clone()]);
            match r {
                Ok(got) => assert!(fits && got == v, "{ty}: accepted {got}"),
                Err(e) => assert!(!fits && e.msg.contains("argument `x` of `f`"), "{ty}: {}", e.msg),
            }
        }
    }
}

#[test]
fn journal_entries_must_have_the_declared_type() {
    // A resumed run decodes the stored result through the step's type.
    let p = compile("extern tool get() -> Int\nworkflow w() -> Int requires tool.get { checkpoint \"s\" { get() } }");
    for native in [false, true] {
        let store = InMemoryJournalStore::new();
        let run = || {
            let mut vm = vm(&p, Fixed { v: Value::Int(5), later: false, ready: vec![] }, native);
            vm.set_journal("r", Box::new(store.clone())).unwrap();
            vm.run("w", vec![])
        };
        assert_eq!(run().unwrap(), Value::Int(5));
        assert_eq!(run().unwrap(), Value::Int(5), "replayed");
        let broken = InMemoryJournalStore::new();
        for (k, mut e) in store.clone().list("r").unwrap() {
            if e.value == serde_json::json!(5) {
                e.value = serde_json::json!("five");
            }
            broken.clone().put("r", &k, e).unwrap();
        }
        let mut vm = vm(&p, Fixed { v: Value::Int(5), later: false, ready: vec![] }, native);
        vm.set_journal("r", Box::new(broken)).unwrap();
        let e = vm.run("w", vec![]).unwrap_err();
        assert!(e.msg.contains("does not fit the checkpoint's type"), "{}", e.msg);
    }
}

/// `v` through every way in, interpreted and native.
fn every_way_in(ty: &str, v: &Value, fits: bool) {
    let p = compile(&format!("fn f(x: {ty}) -> Int {{ 1 }}\nextern tool get() -> {ty}\ntask g() -> Int requires tool.get {{ let x = get()\n 1 }}"));
    for native in [false, true] {
        let host = |later| Fixed { v: v.clone(), later, ready: vec![] };
        let got = [
            vm(&p, host(false), native).run("f", vec![v.clone()]).is_ok(),
            vm(&p, host(false), native).run("g", vec![]).is_ok(),
            vm(&p, host(true), native).run("g", vec![]).is_ok(),
        ];
        assert_eq!(got, [fits; 3], "{ty}: {v} (argument, answer at once, later answer; native {native})");
    }
}

#[test]
fn a_shared_payload_does_not_hide_the_outer_value() {
    let var = |t: u16, x: &Rc<Value>| Value::Variant(t, Some(x.clone()));
    let list = |xs: Vec<Value>| Value::List(Rc::new(xs));
    let int = Rc::new(Value::Int(42));
    let parts: Rc<[Value]> = Rc::from(vec![Value::Int(1), Value::Str(Rc::from("b"))]);
    let (tuple, record) = (Value::Tuple(parts.clone()), Value::Record(parts));
    // (element type, right element, wrong element over the same allocation)
    let pairs = [
        ("Result<Int, Str>", var(0, &int), var(1, &int)),
        ("Result<Int, Str>", var(0, &int), var(99, &int)),
        ("Option<Int>", var(1, &int), var(0, &int)),
        ("Option<Int>", var(1, &int), Value::Variant(1, None)),
        ("Two", var(0, &int), var(1, &int)),
        ("P", record.clone(), tuple.clone()),
        ("(Int, Str)", tuple, record),
    ];
    for (ty, good, bad) in pairs {
        every_way_in(&format!("List<{ty}>"), &list(vec![good.clone(), good.clone()]), true);
        for xs in [vec![good.clone(), bad.clone()], vec![bad.clone(), good.clone()]] {
            every_way_in(&format!("List<{ty}>"), &list(xs.clone()), false);
            // One level deeper, itself shared, and as map values.
            let inner = list(xs.clone());
            every_way_in(&format!("List<List<{ty}>>"), &list(vec![inner.clone(), inner]), false);
            let m: ZMap = xs.into_iter().enumerate().map(|(i, x)| (Rc::from(i.to_string().as_str()), x)).collect();
            every_way_in(&format!("Map<{ty}>"), &Value::Map(Rc::new(m)), false);
        }
    }
}

/// `v` without any shared allocation.
fn deep_copy(v: &Value) -> Value {
    match v {
        Value::Str(s) => Value::Str(Rc::from(&**s)),
        Value::List(xs) => Value::List(Rc::new(xs.iter().map(deep_copy).collect())),
        Value::Map(m) => Value::Map(Rc::new(m.iter().map(|(k, x)| (Rc::from(&**k), deep_copy(x))).collect())),
        Value::Tuple(xs) => Value::Tuple(xs.iter().map(deep_copy).collect::<Vec<_>>().into()),
        Value::Record(xs) => Value::Record(xs.iter().map(deep_copy).collect::<Vec<_>>().into()),
        Value::Variant(t, Some(x)) => Value::Variant(*t, Some(Rc::new(deep_copy(x)))),
        v => v.clone(),
    }
}

#[test]
fn sharing_never_changes_the_answer() {
    // Random values built from a small pool, so they share heavily, against
    // random types: the answer equals the one for an unshared copy.
    let p = compile("fn f() -> Int { 1 }\ntype Q = { x: P, y: P }");
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rnd = |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % n as u64) as usize
    };
    use zal_ir::Ty;
    let (mut yes, mut no) = (0, 0);
    for _ in 0..4000 {
        let mut tys = vec![Ty::Int, Ty::Str, Ty::Record("P".into()), Ty::Record("Q".into()), Ty::Enum("E".into()), Ty::Enum("Two".into())];
        for _ in 0..4 {
            let (a, b) = (tys[rnd(tys.len())].clone(), tys[rnd(tys.len())].clone());
            tys.push(match rnd(5) {
                0 => Ty::List(Box::new(a)),
                1 => Ty::Option(Box::new(a)),
                2 => Ty::Result(Box::new(a), Box::new(b)),
                3 => Ty::Map(Box::new(a)),
                _ => Ty::Tuple(vec![a, b]),
            });
        }
        let ps: Rc<[Value]> = Rc::from(vec![Value::Int(1), Value::Str(Rc::from("s"))]);
        let mut pool = vec![Value::Int(1), Value::Str(Rc::from("s")), Value::Record(ps.clone()), Value::Tuple(ps)];
        let mut rcs: Vec<Rc<Value>> = pool.iter().cloned().map(Rc::new).collect();
        for _ in 0..8 {
            let (a, b) = (pool[rnd(pool.len())].clone(), pool[rnd(pool.len())].clone());
            let v = match rnd(6) {
                0 => Value::List(Rc::new(vec![a, b])),
                1 | 2 => Value::Variant(rnd(3) as u16, Some(rcs[rnd(rcs.len())].clone())),
                3 => Value::Map(Rc::new([(Rc::from("a"), a), (Rc::from("b"), b)].into_iter().collect())),
                4 => Value::Tuple(Rc::from(vec![a, b])),
                _ => Value::Record(Rc::from(vec![a, b])),
            };
            rcs.push(Rc::new(v.clone()));
            pool.push(v);
        }
        for ty in &tys {
            for v in &pool {
                let shared = conforms(v, ty, &p);
                assert_eq!(shared, conforms(&deep_copy(v), ty, &p), "{ty}: {v}");
                if shared { yes += 1 } else { no += 1 }
            }
        }
    }
    assert!(yes > 1000 && no > 1000, "{yes} accepted, {no} refused");
}

#[test]
fn shared_values_are_checked_once() {
    // 60 levels of `(x, x)`: 2^60 paths, 60 allocations.
    let (mut v, mut ty) = (Value::Int(1), zal_ir::Ty::Int);
    for _ in 0..60 {
        v = Value::List(Rc::new(vec![v.clone(), v]));
        ty = zal_ir::Ty::List(Box::new(ty));
    }
    let p = compile("fn f() -> Int { 1 }");
    assert!(conforms(&v, &ty, &p));
}

#[test]
fn oversized_declarations_are_compile_errors() {
    // Counts and tags have 16 bits in the IR; more must not be cut silently.
    let n = u16::MAX as usize + 1;
    let many = |f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<Vec<_>>().join(", ");
    let sources = [
        format!("type R = {{ {} }}\nfn f() -> Int {{ 1 }}", many(&|i| format!("a{i}: Int"))),
        format!("enum L {{ {} }}\nfn f() -> Int {{ 1 }}", many(&|i| format!("V{i}"))),
        format!("fn f() -> Int {{ len([{}]) }}", many(&|_| "1".into())),
        "fn f(t: (Int, Int)) -> Int { t.65537 }".to_string(),
    ];
    for src in sources {
        let e = zal_compiler::compile_source(&format!("module t\n{src}"), "t.zal").unwrap_err();
        let msg = format!("{e:?}");
        assert!(msg.contains("the limit is 65535") || msg.contains("out of range"), "{}", &msg[..msg.len().min(200)]);
    }
}

#[test]
fn too_many_locals_are_a_compile_error() {
    // The limit is 65534 slots, in a function, a closure and a spawned block.
    let lets = |n: usize| "let a = 1\n".repeat(n);
    let wrap: [&dyn Fn(String) -> String; 3] = [
        &|b| format!("fn f() -> Int {{\n{b}1 }}"),
        &|b| format!("fn f() -> Int {{ let g = || -> Int {{\n{b}1 }}\n g() }}"),
        &|b| format!("task f() -> Int {{ let t = spawn {{\n{b}1 }}\n await t }}"),
    ];
    for (i, w) in wrap.iter().enumerate() {
        let build = |n: usize| zal_compiler::compile_source(&format!("module t\n{}", w(lets(n))), "t.zal");
        assert!(build(65_534).is_ok(), "form {i}: the limit itself");
        for n in [65_535, 65_536, 65_600] {
            let e = format!("{:?}", build(n).unwrap_err());
            assert!(e.contains("function too large"), "form {i}, {n} locals: {}", &e[..e.len().min(200)]);
        }
    }
}
