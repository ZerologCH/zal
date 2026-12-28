//! ZAL 0.4 on Cranelift machine code: the VM's 0.4 suite (`vm/tests/lang04.rs`:
//! generics, closures, nested and token/cost budgets) re-runs with every
//! function JIT-compiled, plus differential tests that compare the VM and
//! Cranelift on results and on the exact step count budgets are charged in.

mod cl_vm {
    use std::ops::{Deref, DerefMut};

    use zal_vm::{Broker, Host};

    /// A VM with the Cranelift table installed (the VM drops before the code).
    /// Unlike the language suite, compilation must succeed: these tests are
    /// only meaningful if the functions really run as machine code.
    pub struct Vm<'p, H: Host, B: Broker>(zal_vm::Vm<'p, H, B>, #[allow(dead_code)] zal_backend_cranelift::JitCode);

    impl<'p, H: Host, B: Broker> Vm<'p, H, B> {
        pub fn new(p: &'p zal_ir::Program, host: H, broker: B) -> Self {
            let mut vm = zal_vm::Vm::new(p, host, broker);
            let code = zal_backend_cranelift::jit(p).expect("cranelift compiles every IR v1-v3 program");
            assert!(code.table().iter().all(|f| f.is_some()), "every function has machine code");
            unsafe { vm.set_native(code.table().to_vec()) };
            Vm(vm, code)
        }
    }

    impl<'p, H: Host, B: Broker> Deref for Vm<'p, H, B> {
        type Target = zal_vm::Vm<'p, H, B>;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl<'p, H: Host, B: Broker> DerefMut for Vm<'p, H, B> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }
}

mod lang04 {
    #[allow(unused_macros)]
    macro_rules! env {
        ("CARGO_MANIFEST_DIR") => {
            concat!(std::env!("CARGO_MANIFEST_DIR"), "/../../vm")
        };
    }
    #[allow(unused_imports)]
    use super::cl_vm::Vm;
    include!("../../../vm/tests/lang04.rs");
}

/// Steps (calls, started tasks, and taken backward jumps) are counted identically by the
/// interpreter and by machine code, so `max_steps` decides the same on both.
#[test]
fn step_counts_match_the_interpreter() {
    use zal_vm::host::{MockHost, PolicyBroker};
    let src = "module t
fn fib(n: Int) -> Int { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }
fn spin(n: Int) -> Int {
    let mut i = 0
    let mut acc = 0
    while i < n {
        for x in [1, 2, 3] { acc = acc + x }
        i = i + 1
    }
    acc
}
fn compose(f: fn(Int) -> Int, g: fn(Int) -> Int) -> fn(Int) -> Int { |x| g(f(x)) }
fn main(n: Int) -> Int {
    let h = compose(|x| x + 1, |x| x * 2)
    let r = budget(max_steps: 50000) { spin(n) }
    let s = match r {
        Ok(v) => v,
        Err(_) => -1,
    }
    fib(15) + h(n) + s
}";
    let p = zal_compiler::compile_source(src, "t.zal").unwrap();
    let code = zal_backend_cranelift::jit(&p).unwrap();
    for n in [10i64, 3000, 20000] {
        let mut seen = vec![];
        for native in [false, true] {
            let mut vm = zal_vm::Vm::new(&p, MockHost::default(), PolicyBroker::new(vec![]));
            if native {
                unsafe { vm.set_native(code.table().to_vec()) };
            }
            let v = vm.run("main", vec![zal_vm::Value::Int(n)]).unwrap();
            seen.push((v.to_string(), vm.stats.steps));
        }
        assert_eq!(seen[0], seen[1], "n = {n}: VM vs Cranelift (result, steps)");
        assert!(seen[0].1 > 0);
    }
}
