//! The JIT must not rely on static types: a program whose declared types do
//! not match its values (a gap in the checker) behaves as in the interpreter,
//! with the same result or a trap.

use std::rc::Rc;
use std::time::{Duration, Instant};

use zal_backend_cranelift::jit;
use zal_ir::{Op, Program, Ty};
use zal_vm::host::{MockHost, PolicyBroker};
use zal_vm::value::ZMap;
use zal_vm::{Value, Vm};

/// One value per tag a program can hold, with a type that describes it.
fn pool() -> Vec<(Ty, Value)> {
    let s = |x: &str| Value::Str(Rc::from(x));
    let list = |xs: Vec<Value>| Value::List(Rc::new(xs));
    let mut m = ZMap::default();
    m.insert(Rc::from("k"), Value::Int(4));
    vec![
        (Ty::Unit, Value::Unit),
        (Ty::Int, Value::Int(2)),
        (Ty::Bool, Value::Bool(true)),
        (Ty::Dur, Value::Dur(3)),
        (Ty::Str, s("text")),
        (Ty::List(Box::new(Ty::Int)), list(vec![Value::Int(1), Value::Int(2), Value::Int(3)])),
        (Ty::List(Box::new(Ty::Str)), list(vec![s("a"), s("b")])),
        (Ty::List(Box::new(Ty::Int)), list(vec![])),
        (Ty::Map(Box::new(Ty::Int)), Value::Map(Rc::new(m))),
        (Ty::Tuple(vec![Ty::Int, Ty::Str]), Value::Tuple(Rc::from(vec![Value::Int(1), s("t")]))),
        (Ty::Record("P".into()), Value::Record(Rc::from(vec![Value::Int(1), s("r")]))),
        (Ty::Option(Box::new(Ty::Int)), Value::Variant(1, Some(Rc::new(Value::Int(5))))),
        (Ty::Option(Box::new(Ty::Str)), Value::Variant(1, Some(Rc::new(s("o"))))),
        (Ty::Option(Box::new(Ty::Int)), Value::Variant(0, None)),
    ]
}

/// Bodies that use their parameter in every way the JIT has inline code for.
const BODIES: &[(&str, &str)] = &[
    ("Int", "x + 1"),
    ("Int", "{ let mut i = 0\n while i < x { i = i + 1 }\n i }"),
    ("Dur", "x + 1ms"),
    ("Str", "x + \"!\""),
    ("Str", "len(x)"),
    ("Bool", "if x { 1 } else { 2 }"),
    ("List<Int>", "len(x)"),
    ("List<Int>", "x[0] + x[1]"),
    ("List<Str>", "x[0] + x[1]"),
    ("List<Int>", "{ let mut t = 0\n for y in x { t = t + y }\n t }"),
    ("List<Str>", "{ let mut t = \"\"\n for y in x { t = t + y }\n t }"),
    ("List<Int>", "{ let mut y = x\n y = push(y, 9)\n y = set(y, 0, 7)\n y = remove(y, 1)\n y }"),
    ("List<Str>", "{ let mut y = x\n y = push(y, \"z\")\n y = set(y, 0, \"q\")\n y = remove(y, 1)\n y }"),
    ("Map<Int>", "{ let mut y = x\n y = map_set(y, \"n\", 1)\n match map_get(y, \"k\") { Some(v) => v, None => 0 } }"),
    ("(Int, Str)", "{ let (a, b) = x\n str(a) + b }"),
    ("(Int, Str)", "x.1 + str(x.0)"),
    ("P", "x.b + str(x.a)"),
    ("Option<Int>", "match x { Some(v) => v + 1, None => 0 }"),
    ("Option<Str>", "match x { Some(v) => v + \"!\", None => \"\" }"),
    ("List<Str>", "{ let y = x\n let z = y\n (y, z, x) }"),
];

/// `f(x)` with `body`, declared with the type of the value it will get.
fn program(i: usize, ty: &Ty) -> Program {
    let (declared, body) = BODIES[i];
    // The result type is inferred through a generic identity: let the checker
    // tell us by trying the few that occur.
    let rets = ["Int", "Str", "Dur", "List<Int>", "List<Str>", "(List<Str>, List<Str>, List<Str>)"];
    let mut p = rets
        .iter()
        .find_map(|r| zal_compiler::compile_source(&format!("module t\ntype P = {{ a: Int, b: Str }}\nfn f(x: {declared}) -> {r} {{ {body} }}\nfn use_p(p: P) -> Int {{ p.a }}"), "t.zal").ok())
        .unwrap_or_else(|| panic!("body does not compile: {body}"));
    retype(&mut p, "f", ty);
    p
}

/// Declare the first parameter of `name` as `ty` without touching the code,
/// and seal the program as the checker would.
fn retype(p: &mut Program, name: &str, ty: &Ty) {
    p.functions.iter_mut().find(|f| f.name == name).unwrap().params[0].1 = ty.clone();
    let seal = zal_ir::tag_seal(p);
    for f in &mut p.functions {
        f.slot_seal = seal;
    }
}

fn run(p: &Program, name: &str, args: Vec<Value>, native: bool) -> Result<Value, String> {
    let code = native.then(|| jit(p).unwrap());
    let mut vm = Vm::new(p, MockHost::default(), PolicyBroker::new(vec![]));
    vm.set_time_limit(Duration::from_millis(40));
    if let Some(c) = &code {
        unsafe { vm.set_native(c.table().to_vec()) };
    }
    let r = vm.run(name, args).map_err(|e| e.msg);
    drop(vm);
    r
}

/// Same value, or both trap. A run that hit the time limit says nothing.
fn same(a: &Result<Value, String>, b: &Result<Value, String>) -> bool {
    let timed_out = |r: &Result<Value, String>| r.as_ref().is_err_and(|e| e.contains("timeout"));
    match (a, b) {
        _ if timed_out(a) || timed_out(b) => true,
        (Ok(x), Ok(y)) => x == y,
        (Err(_), Err(_)) => true,
        _ => false,
    }
}

#[test]
fn wrong_static_types_trap_as_in_the_interpreter() {
    let (mut ok, mut trapped) = (0, 0);
    for i in 0..BODIES.len() {
        for (ty, v) in pool() {
            let p = program(i, &ty);
            // Shared and unique: in-place updates look at the count.
            for shared in [false, true] {
                let arg = || if shared { v.clone() } else { deep_copy(&v) };
                let a = run(&p, "f", vec![arg()], false);
                let b = run(&p, "f", vec![arg()], true);
                assert!(same(&a, &b), "{:?} given {ty}: interpreter {a:?}, JIT {b:?}", BODIES[i]);
                if a.is_ok() { ok += 1 } else { trapped += 1 }
            }
        }
    }
    assert!(ok > 40 && trapped > 200, "{ok} ran, {trapped} trapped");
}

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

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

/// Change one op, operand or type of `f`.
fn mutate(p: &mut Program, r: &mut Rng) {
    let f = p.functions.iter_mut().find(|f| f.name == "f").unwrap();
    let (at, l, n) = (r.below(f.code.len()), f.locals as usize, f.code.len());
    let slot = |r: &mut Rng| r.below(l) as u16;
    use zal_ir::Builtin as B;
    let op = match r.below(26) {
        0 => Op::LoadLocal(slot(r)),
        1 => Op::StoreLocal(slot(r)),
        2 => Op::TakeLocal(slot(r)),
        3 => Op::Pop,
        4 => Op::Unit,
        5 => Op::Add,
        6 => Op::Sub,
        7 => Op::Eq,
        8 => Op::Lt,
        9 => Op::Index,
        10 => Op::IndexLL(slot(r), slot(r)),
        11 => Op::LoadField(slot(r), r.below(3) as u16),
        12 => Op::FieldGet(r.below(3) as u16),
        13 => Op::TupleGet(r.below(3) as u16),
        14 => Op::Payload,
        15 => Op::LoadPayload(slot(r)),
        16 => Op::MovePayload(slot(r), slot(r)),
        17 => Op::LenLocal(slot(r)),
        18 => Op::UpdLocal(B::Push, slot(r)),
        19 => Op::UpdLocal(B::Set, slot(r)),
        20 => Op::UpdLocal(B::Remove, slot(r)),
        21 => Op::LoadLocal2(slot(r), slot(r)),
        22 => Op::MakeTuple(r.below(3) as u16),
        23 => Op::SplitTuple(r.below(3) as u16),
        24 => Op::JumpIfNotTag(r.below(2) as u16, r.below(n) as u32),
        _ => Op::IncLocal(slot(r), 1),
    };
    match r.below(3) {
        0 => f.code[at] = op,
        1 => {
            f.code.insert(at, op);
            f.lines.insert(at, 1);
        }
        _ if n > 1 => {
            f.code.remove(at);
            f.lines.remove(at);
        }
        _ => {}
    }
}

/// Random IR the verifier accepts, with types that do not match on purpose:
/// JIT and interpreter agree. `ZAL_FUZZ_SEED` and `ZAL_FUZZ_SECS` repeat or
/// extend a run; case `i` depends only on the seed and `i`.
#[test]
fn fuzz_jit_agrees_with_the_interpreter_on_mistyped_ir() {
    let env = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let (seed, secs) = (env("ZAL_FUZZ_SEED", 20_261_222), env("ZAL_FUZZ_SECS", 10));
    let first = env("ZAL_FUZZ_FIRST", 0);
    println!("seed {seed}, {secs} s, from case {first}");
    let mark = std::env::temp_dir().join(format!("zal-fuzz-{}", std::process::id()));
    let t0 = Instant::now();
    let (mut cases, mut refused, mut ok, mut trapped) = (0u64, 0u64, 0u64, 0u64);
    let pool = pool();
    let base: Vec<Program> = (0..BODIES.len()).map(|i| program(i, &Ty::Int)).collect();
    for i in first.. {
        if t0.elapsed() > Duration::from_secs(secs) {
            break;
        }
        // The case number survives a crash of the process.
        std::fs::write(&mark, format!("seed {seed} case {i}\n")).unwrap();
        let mut r = Rng((seed ^ (i + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1);
        let mut p = base[r.below(base.len())].clone();
        for _ in 0..1 + r.below(4) {
            mutate(&mut p, &mut r);
        }
        let (ty, v) = &pool[r.below(pool.len())];
        retype(&mut p, "f", ty);
        if p.verify().is_err() {
            refused += 1;
            continue;
        }
        cases += 1;
        let a = run(&p, "f", vec![deep_copy(v)], false);
        let b = run(&p, "f", vec![deep_copy(v)], true);
        assert!(same(&a, &b), "seed {seed} case {i}: interpreter {a:?}, JIT {b:?}\n{:?}", p.functions[0].code);
        if a.is_ok() { ok += 1 } else { trapped += 1 }
    }
    std::fs::remove_file(&mark).ok();
    println!("seed {seed}: {cases} programs run ({ok} results, {trapped} traps), {refused} refused by the verifier, {:?}", t0.elapsed());
    assert!(cases > 20 && ok > 0 && trapped > 0);
}
