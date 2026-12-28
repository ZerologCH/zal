//! ZAL 0.3 modules: path imports, namespaces, visibility, cycles, roots.

use std::path::{Path, PathBuf};

use zal_compiler::{compile_file, hints, load_modules};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn compile(p: &Path, roots: &[PathBuf]) -> zal_ir::Program {
    compile_file(p, roots).unwrap_or_else(|ds| panic!("{}", ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n")))
}

/// Every case is a directory with `main.zal` whose first two lines name the
/// expected diagnostic and fix hint (substrings).
#[test]
fn golden_module_errors() {
    let dir = repo().join("tests/golden/modules");
    let mut n = 0;
    let mut cases: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect();
    cases.sort();
    for case in cases {
        let main = case.join("main.zal");
        let src = std::fs::read_to_string(&main).unwrap();
        let mut lines = src.lines();
        let want = lines.next().and_then(|l| l.strip_prefix("// expect-error: ")).unwrap_or_else(|| panic!("{} lacks expect-error", main.display()));
        let want_hint = lines.next().and_then(|l| l.strip_prefix("// expect-hint: ")).unwrap_or_else(|| panic!("{} lacks expect-hint", main.display()));
        let roots = vec![case.clone()];
        let ds = match compile_file(&main, &roots) {
            Ok(_) => panic!("{} compiled but should fail with: {want}", main.display()),
            Err(ds) => ds,
        };
        let got = ds.iter().map(|d| d.msg.clone()).collect::<Vec<_>>().join(" | ");
        assert!(got.contains(want), "{}:\n  want: {want}\n  got:  {got}", case.display());
        let mods = load_modules(&main, &roots).unwrap_or_default();
        let hint = ds.iter().find(|d| d.msg.contains(want)).and_then(|d| hints::hint(d, &mods)).unwrap_or_default();
        assert!(hint.contains(want_hint), "{} hint:\n  want: {want_hint}\n  got:  {hint}", case.display());
        n += 1;
    }
    assert!(n >= 10, "expected golden module cases, found {n}");
}

#[test]
fn same_names_in_different_modules_do_not_collide() {
    let main = repo().join("tests/modules/app/main.zal");
    let p = compile(&main, &[main.parent().unwrap().to_path_buf()]);
    let names: Vec<&str> = p.functions.iter().map(|f| f.name.as_str()).collect();
    for n in ["helper", "lib_math__helper", "lib_text__helper", "total", "release", "lib_tools__announce"] {
        assert!(names.contains(&n), "missing function {n} in {names:?}");
    }
    let mut uniq = names.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), names.len(), "function names are unique");
    let recs: Vec<&str> = p.records.iter().map(|r| r.name.as_str()).collect();
    assert!(recs.contains(&"Config") && recs.contains(&"lib_config__Config"), "{recs:?}");
    // Externs keep the host's names; the host never sees mangling.
    let mut ext: Vec<(&str, &str)> = p.externs.iter().map(|x| (x.name.as_str(), x.effect.as_str())).collect();
    ext.sort();
    assert_eq!(ext, [("api_key", "secret.api_key"), ("build", "tool.build"), ("call_api", "tool.call_api"), ("deploy", "tool.deploy")]);
    p.verify().unwrap();
}

#[test]
fn one_host_extern_declared_in_two_modules() {
    let dir = std::env::temp_dir().join(format!("zal-mod-ext-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("tools.zal"), "module lib.tools\npub extern tool build(repo: Str) -> Result<Str, Str>\npub task twice(r: Str) -> Result<Str, Str> requires tool.build { build(r) }\n").unwrap();
    std::fs::write(dir.join("main.zal"), "module m\nimport \"tools.zal\" as tools\nextern tool build(repo: Str) -> Result<Str, Str>\nworkflow w() -> Result<Str, Str> requires tool.build {\n    let a = build(\"x\")?\n    tools.twice(a)\n}\n").unwrap();
    let p = compile(&dir.join("main.zal"), std::slice::from_ref(&dir));
    assert_eq!(p.externs.len(), 1, "{:?}", p.externs);
    assert_eq!(p.externs[0].name, "build");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn import_roots_and_selective_imports() {
    let main = repo().join("tests/modules/rooted/main.zal");
    let err = compile_file(&main, &[main.parent().unwrap().to_path_buf()]).unwrap_err();
    assert!(err[0].msg.contains("module `shared/greet.zal` not found"), "{}", err[0]);
    let p = compile(&main, &[main.parent().unwrap().to_path_buf(), repo().join("tests/modules/vendor")]);
    assert!(p.function("both").is_some());
    assert!(p.function("shared_greet__hello").is_some());
}

#[test]
fn legacy_programs_are_unchanged() {
    // `import a.b` keeps the shared namespace and the unmangled names.
    let main = repo().join("examples/dag_pipeline.zal");
    let p = compile(&main, &[repo().join("zal-src"), main.parent().unwrap().to_path_buf()]);
    assert!(p.functions.iter().all(|f| !f.name.contains("__")), "legacy imports are not mangled");
}

#[test]
fn pub_struct_and_as_stay_usable_as_names() {
    let src = "module t\nfn as(pub: Int, struct: Int) -> Int { pub + struct }\nfn f() -> Int { as(1, 2) }\n";
    zal_compiler::compile_source(src, "t.zal").unwrap();
    // `struct` is another spelling of a record type; `pub` marks visibility.
    let src = "module t\npub struct Point { x: Int, y: Int }\npub fn norm1(p: Point) -> Int { p.x + p.y }\n";
    let p = zal_compiler::compile_source(src, "t.zal").unwrap();
    assert_eq!(p.records[0].name, "Point");
}

#[test]
fn fmt_keeps_imports_and_visibility() {
    let src = "module t\nimport  \"lib/a.zal\"  as a {x,  Y}\nimport core.util\nimport \"b.zal\"\npub   struct P { x: Int }\npub fn f(p: a.Y) -> Int { a.g(p.x) + x() + b.h() }\npub enum E { A }\n";
    let out = zal_compiler::fmt::format_source(src, "t.zal").unwrap();
    assert_eq!(
        out,
        "module t\n\nimport \"lib/a.zal\" as a { x, Y }\nimport core.util\nimport \"b.zal\"\n\npub type P = { x: Int }\n\npub fn f(p: a.Y) -> Int {\n    a.g(p.x) + x() + b.h()\n}\n\npub enum E { A }\n"
    );
}

#[test]
fn diagnostics_use_source_names() {
    let main = repo().join("tests/modules/app/main.zal");
    let dir = std::env::temp_dir().join(format!("zal-mod-diag-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    for f in ["lib/math.zal", "lib/text.zal", "lib/config.zal", "lib/tools.zal"] {
        std::fs::copy(main.parent().unwrap().join(f), dir.join(f)).unwrap();
    }
    let src = std::fs::read_to_string(&main).unwrap().replace("math.add(square(n), helper(n))", "math.add(square(n), text.shout(\"x\"))");
    std::fs::write(dir.join("main.zal"), src).unwrap();
    let ds = compile_file(&dir.join("main.zal"), std::slice::from_ref(&dir)).unwrap_err();
    let msg = &ds[0].msg;
    assert!(msg.contains("argument 2 of `math.add`") && !msg.contains("__"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn agent_guide_examples_compile() {
    let dir = repo().join("docs/agents-examples");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "zal")).collect();
    files.push(dir.join("09_modules/main.zal"));
    files.sort();
    for f in &files {
        compile(f, &[f.parent().unwrap().to_path_buf()]);
    }
    assert!(files.len() >= 9, "{files:?}");
}

#[test]
fn reexports_pass_members_on_through_chains() {
    let main = repo().join("tests/modules/reexport/main.zal");
    let p = compile(&main, &[main.parent().unwrap().to_path_buf()]);
    // Re-exported members keep the mangled name of their source module.
    for n in ["total", "reexport_core_math__double", "reexport_core_more__triple", "reexport_core_more__sum", "reexport_facade__quad"] {
        assert!(p.function(n).is_some(), "missing function {n}");
    }
    assert!(p.records.iter().any(|r| r.name == "reexport_core_math__Point"), "Point is re-exported, not copied");
    assert!(p.functions.iter().all(|f| !f.name.contains("facade__double")), "no wrapper function per re-export");
}

#[test]
fn reexport_syntax_errors_and_fmt() {
    let e = zal_compiler::parse_source("module t\npub import \"x.zal\"\n", "t.zal").unwrap_err();
    assert!(e.msg.contains("a re-export lists the names it passes on"), "{e}");
    let e = zal_compiler::parse_source("module t\npub import a.b\n", "t.zal").unwrap_err();
    assert!(e.msg.contains("only path imports can be re-exported"), "{e}");
    let src = "module t\n\npub import \"lib/x.zal\" as x { a, B }\nimport \"y.zal\"\n";
    let out = zal_compiler::fmt::format_source(src, "t.zal").unwrap();
    assert!(out.contains("pub import \"lib/x.zal\" as x { a, B }"), "{out}");
    assert!(out.contains("\nimport \"y.zal\""), "{out}");
}
