//! ZAL 0.2 features on Cranelift machine code: the VM's durable-execution and
//! secret suites (`vm/tests/durable.rs`, `vm/tests/secret.rs`) re-run with
//! every function JIT-compiled, plus a differential crash/resume test that
//! compares the VM and Cranelift step by step.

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
            let code = zal_backend_cranelift::jit(p).expect("cranelift compiles every IR v2 program");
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

mod durable {
    #[allow(unused_imports)]
    use super::cl_vm::Vm;
    include!("../../../vm/tests/durable.rs");
}

mod secret {
    #[allow(unused_imports)]
    use super::cl_vm::Vm;
    include!("../../../vm/tests/secret.rs");
}

mod differential {
    use serde_json::json;
    use zal_vm::host::{MockHost, MockTool, PolicyBroker};
    use zal_vm::{InMemoryJournalStore, JournalStore, Value};

    const SRC: &str = "module t
extern tool build(repo: Str) -> Result<Str, Str>
extern tool test(artifact: Str) -> Result<Int, Str>
extern tool deploy(artifact: Str, region: Str) -> Result<Str, Str>

workflow release(repo: Str, regions: List<Str>) -> Result<List<Str>, Str>
    requires tool.build, tool.test, tool.deploy
{
    let artifact = checkpoint \"build\" { build(repo) }?
    let passed = checkpoint \"test\" { test(artifact) }?
    ensure passed > 0, \"no tests ran\"
    let mut urls: List<Str> = []
    for r in regions {
        let url = checkpoint \"deploy\" { retry(2) { deploy(artifact, r) } }?
        urls = push(urls, url)
    }
    Ok(urls)
}
";

    #[derive(Debug, PartialEq)]
    struct Trace {
        result: Result<String, String>,
        calls: Vec<String>,
        journal: Vec<(String, serde_json::Value)>,
    }

    /// `deploy` answers `<artifact><mark>`, so the result shows which run deployed.
    fn tools(mark: &str) -> MockHost {
        let mut h = MockHost::default();
        h.record = true;
        h.tools.insert("build".into(), MockTool { suffix: Some("@1.0".into()), ..Default::default() });
        h.tools.insert("test".into(), MockTool { result: Some(json!({"ok": 42})), ..Default::default() });
        h.tools.insert("deploy".into(), MockTool { suffix: Some(mark.into()), ..Default::default() });
        h
    }

    /// Run 1 is cut off at the second `deploy` (a host ceiling of 3 calls
    /// stands in for the crash); run 2 resumes with the same run id.
    fn crash_and_resume(cranelift: bool) -> (Trace, Trace) {
        let p = zal_compiler::compile_source(SRC, "t.zal").unwrap();
        let code = cranelift.then(|| zal_backend_cranelift::jit(&p).unwrap());
        let store = InMemoryJournalStore::new();
        let regions = Value::List(vec![zal_vm::value::str_val("eu"), zal_vm::value::str_val("us")].into());
        let mut out = vec![];
        for run in 0..2 {
            let mut broker = PolicyBroker::new(vec!["tool.build".into(), "tool.test".into(), "tool.deploy".into()]);
            if run == 0 {
                broker.caps.max_tool_calls = Some(3);
            }
            let mut vm = zal_vm::Vm::new(&p, tools(if run == 0 { "/first" } else { "/resumed" }), broker);
            if let Some(c) = &code {
                unsafe { vm.set_native(c.table().to_vec()) };
            }
            vm.set_journal("diff", Box::new(store.clone())).unwrap();
            let result = vm.run("release", vec![zal_vm::value::str_val("app"), regions.clone()]).map(|v| v.to_string()).map_err(|e| e.msg);
            let journal = store.clone().list("diff").unwrap().into_iter().filter(|(k, _)| k != "$run").map(|(k, e)| (k, e.value)).collect();
            out.push(Trace { result, calls: vm.host.log.clone(), journal });
        }
        let second = out.pop().unwrap();
        let first = out.pop().unwrap();
        (first, second)
    }

    #[test]
    fn vm_and_cranelift_crash_and_resume_identically() {
        let vm = crash_and_resume(false);
        let cl = crash_and_resume(true);
        assert_eq!(vm, cl, "VM and Cranelift diverge");
        let (first, second) = vm;
        assert!(first.result.as_ref().unwrap_err().contains("more than 3 tool calls"), "{:?}", first.result);
        assert_eq!(first.calls, ["build", "test", "deploy"]);
        assert_eq!(second.calls, ["deploy"], "resume runs only the unfinished step");
        assert_eq!(second.result, Ok("#0([app@1.0/first, app@1.0/resumed])".to_string()));
        let keys: Vec<&str> = second.journal.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["build#0", "test#0", "deploy#0", "deploy#1"]);
        let builds = first.calls.iter().chain(&second.calls).filter(|c| *c == "build").count();
        assert_eq!(builds, 1, "step 1 reached the host exactly once");
    }
}
