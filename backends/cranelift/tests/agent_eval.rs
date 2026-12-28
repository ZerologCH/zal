//! Agent eval v2 (`tests/agent-eval/tasks`): every reference solution checks,
//! and every case gives the expected result on the VM and on Cranelift
//! machine code, including crash/resume runs that share a journal and
//! forbidden texts (secrets) that must not reach results, errors or the
//! journal. Repair tasks: the broken input yields the expected diagnostic.
//! `tests/agent-eval/run_eval.py verify` does the same through the CLI.

use std::path::{Path, PathBuf};

use serde_json::Value as J;
use zal_vm::host::{MockHost, PolicyBroker};
use zal_vm::value::{from_json, to_json};
use zal_vm::{InMemoryJournalStore, JournalStore};

fn tasks_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/agent-eval/tasks")
}

fn compile(main: &Path) -> Result<zal_ir::Program, String> {
    zal_compiler::compile_file(main, &[main.parent().unwrap().to_path_buf()]).map_err(|ds| ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n"))
}

/// Runs one case; returns a description of the first mismatch.
fn run_case(p: &zal_ir::Program, case: &J, cranelift: bool) -> Result<(), String> {
    let code = cranelift.then(|| zal_backend_cranelift::jit(p).expect("cranelift compiles every reference"));
    let entry = case["entry"].as_str().unwrap();
    let (_, f) = p.function(entry).ok_or(format!("no entry `{entry}`"))?;
    let args: Vec<_> = case["args"].as_array().map(|a| a.iter().zip(&f.params).map(|(j, (_, t))| from_json(j, t, p)).collect::<Result<_, _>>()).transpose()?.unwrap_or_default();
    let steps: Vec<J> = match case.get("durable") {
        Some(d) => d.as_array().unwrap().clone(),
        None => vec![serde_json::json!({"mock": case.get("mock").cloned().unwrap_or(J::Null), "expect": case["expect"]})],
    };
    let store = InMemoryJournalStore::new();
    let mut seen = String::new();
    for (i, s) in steps.iter().enumerate() {
        let host = if s["mock"].is_null() { MockHost::default() } else { MockHost::from_json(&s["mock"].to_string())? };
        let broker = PolicyBroker::from_json(&case.get("policy").cloned().unwrap_or(serde_json::json!({"grant": []})).to_string())?;
        let mut vm = zal_vm::Vm::new(p, host, broker);
        if let Some(c) = &code {
            unsafe { vm.set_native(c.table().to_vec()) };
        }
        if case.get("durable").is_some() {
            vm.set_journal("eval", Box::new(store.clone()))?;
        }
        let r = vm.run(entry, args.clone());
        let exp = &s["expect"];
        match (r, exp.get("result")) {
            (Ok(v), Some(want)) => {
                let got = to_json(&v, &f.ret, p);
                seen.push_str(&got.to_string());
                if &got != want {
                    return Err(format!("step {}: expected {want}, got {got}", i + 1));
                }
            }
            (Ok(v), None) => return Err(format!("step {}: expected an error containing {}, got {v}", i + 1, exp["error"])),
            (Err(e), Some(want)) => return Err(format!("step {}: expected {want}, got error {}", i + 1, e.msg)),
            (Err(e), None) => {
                seen.push_str(&e.msg);
                let sub = exp["error"].as_str().unwrap();
                if !e.msg.contains(sub) {
                    return Err(format!("step {}: expected an error containing {sub:?}, got {}", i + 1, e.msg));
                }
            }
        }
    }
    if case.get("durable").is_some() {
        seen.push_str(&format!("{:?}", store.clone().list("eval").unwrap()));
    }
    for f in case.get("forbid").and_then(J::as_array).into_iter().flatten() {
        let f = f.as_str().unwrap();
        if seen.contains(f) {
            return Err(format!("forbidden text {f:?} appeared in a result, an error or the journal"));
        }
    }
    Ok(())
}

#[test]
fn all_reference_solutions_pass_on_vm_and_cranelift() {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(tasks_dir()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.join("task.json").is_file()).collect();
    dirs.sort();
    assert_eq!(dirs.len(), 31, "the eval has 31 tasks");
    let mut problems = vec![];
    let mut runs = 0;
    for d in &dirs {
        let t: J = serde_json::from_str(&std::fs::read_to_string(d.join("task.json")).unwrap()).unwrap();
        let id = t["id"].as_str().unwrap();
        let p = match compile(&d.join("reference/main.zal")) {
            Ok(p) => p,
            Err(e) => {
                problems.push(format!("{id}: reference does not compile: {e}"));
                continue;
            }
        };
        for case in t["cases"].as_array().unwrap() {
            for cl in [false, true] {
                runs += 1;
                if let Err(e) = run_case(&p, case, cl) {
                    problems.push(format!("{id} / {} [{}]: {e}", case["name"].as_str().unwrap(), if cl { "cranelift" } else { "vm" }));
                }
            }
        }
        if let Some(want) = t.get("broken") {
            let main = d.join("broken/main.zal");
            match zal_compiler::compile_file(&main, &[main.parent().unwrap().to_path_buf()]) {
                Ok(_) => problems.push(format!("{id}: broken input compiles")),
                Err(ds) => {
                    let mods = zal_compiler::load_modules(&main, &[main.parent().unwrap().to_path_buf()]).unwrap_or_default();
                    let hit = ds.iter().find(|d| zal_compiler::hints::code(&d.msg) == want["code"].as_str().unwrap() && d.msg.contains(want["message"].as_str().unwrap()));
                    match hit {
                        None => problems.push(format!("{id}: no diagnostic {} / {} in {:?}", want["code"], want["message"], ds.iter().map(|d| &d.msg).collect::<Vec<_>>())),
                        Some(d) => {
                            let h = zal_compiler::hints::hint(d, &mods).unwrap_or_default();
                            if !h.contains(want["hint"].as_str().unwrap()) {
                                problems.push(format!("{id}: hint {h:?} lacks {}", want["hint"]));
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(problems.is_empty(), "{} of {runs} case runs or checks failed:\n{}", problems.len(), problems.join("\n"));
    eprintln!("agent eval: 31 tasks, {runs} case runs on VM and Cranelift");
}
