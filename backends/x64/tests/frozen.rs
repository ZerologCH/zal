//! The x64 backend is frozen at ZAL 0.1 (IR v1): IR v2 programs are refused
//! with a clear error, 0.1 programs keep compiling.

use zal_backend_x64::{aot_object, jit_program, RtFns};

fn compile(src: &str) -> zal_ir::Program {
    zal_compiler::compile_source(src, "t.zal").unwrap()
}

fn assert_refused(p: &zal_ir::Program, feat: &str) {
    for e in [jit_program(p, &RtFns::from_runtime()).map(drop).expect_err("refused"), aot_object(p).map(drop).expect_err("refused")] {
        assert!(e.starts_with("unsupported by backend x64") && e.contains(feat) && e.contains("--backend cranelift"), "{e}");
    }
}

#[test]
fn checkpoint_programs_are_refused_cleanly() {
    assert_refused(&compile("module t\nextern tool b() -> Int\ntask f() -> Int requires tool.b { checkpoint \"b\" { b() } }\n"), "checkpoint");
}

#[test]
fn secret_programs_are_refused_cleanly() {
    let p = compile("module t\nextern secret k() -> Secret<Str>\nextern tool u(k: Secret<Str>) -> Int\ntask f() -> Int requires secret.k, tool.u { u(k()) }\n");
    assert_refused(&p, "Secret<T>");
}

#[test]
fn zal_0_1_programs_still_compile() {
    let p = compile("module t\nfn f(n: Int) -> Int {\n    let mut s = 0\n    for i in range(n) { s = s + i }\n    s\n}\n");
    assert_eq!(p.ir_version, 1);
    assert!(jit_program(&p, &RtFns::from_runtime()).is_ok());
    assert!(aot_object(&p).is_ok());
}
