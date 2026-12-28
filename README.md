# ZAL — ZeroLog Agent Language

ZAL is a small, statically typed language for agent workflows: task graphs,
tool calls, concurrency, budgets and capability requests. Programs are checked
before they run (types, effects, declared capabilities), compiled to a
versioned IR, and executed by a VM that sends every side effect through an
external authorization point.

```zal
module examples.build_verify

type Artifact = { id: Str, size: Int }
type Report = { passed: Bool, findings: Int }

extern tool build(repo: Str) -> Result<Artifact, Str>
extern tool test(a: Artifact) -> Result<Report, Str>
extern tool security_scan(a: Artifact) -> Result<Report, Str>
extern tool preview(a: Artifact) -> Result<Str, Str>

workflow build_and_verify(repo: Str) -> Result<Str, Str>
    requires tool.build, tool.test, tool.security_scan, tool.preview
    budget { timeout: 30min, max_parallel: 8, max_tool_calls: 50 }
{
    let artifact = retry(3, backoff: 10ms) { build(repo) }?
    let (tests, scan) = parallel { test(artifact), security_scan(artifact) }
    let t = tests?
    let s = scan?
    ensure t.passed, "tests failed"
    ensure s.passed && s.findings == 0, "security scan found " + str(s.findings) + " issue(s)"
    preview(artifact)
}
```

## Status

Version 0.5.0, stage 0, working and tested:

- compiler (types, effects, capabilities), IR v1/v2/v3 with verifier, VM;
- **generics and bounds** (0.4, 0.5): `fn map<T, U>(..)`, `fn max<T: Ord>(..)`,
  `fn label<T: Ord + Show>(..)`, `struct Pair<A, B>`, `enum Either<L, R>` with
  inference, explicit type arguments and use across modules; monomorphized, so
  generic code runs as fast as hand-written code; `Secret<T>` and function
  values meet no bound (SPEC §13);
- **closures** (0.4): `|x| x + 1`, functions as values, effect-checked
  function types `fn(A) -> R` / `task(A) -> R requires(..)`; secrets stay
  sealed through generics and closures (SPEC §13);
- **nested and memory budgets** (0.4, 0.5): `budget(max_tokens: ..,
  max_cost_micros: .., max_steps: .., max_parallel: .., max_alloc_bytes: ..,
  timeout: ..) { .. }` → `Result<T, BudgetError>`, only narrowing, host-reported
  token/cost accounting, preserved across checkpoint + resume (SPEC §8.1);
- **durable workflows** (0.2): `checkpoint "step" { ... }` journals completed
  steps and replays them on resume (`zal run --run-id <id> --journal <dir>`),
  with a static replay-safety check and host protocol v2 (SPEC §11);
- **secrets** (0.2): `Secret<T>` from `extern secret` through the broker,
  statically leak-checked and redacted at run time (SPEC §12);
- **modules and re-exports** (0.3, 0.5): `import "lib/http.zal" as http { get }`
  and `pub import "core/math.zal" { double, Point }` with one namespace per
  module, `pub` visibility, cycle detection and `$ZAL_PATH` search; same names
  in different modules do not collide (SPEC §1);
- **language server** (0.3, 0.5): `zal lsp` with diagnostics (codes, ranges,
  fix hints), hover, go-to-definition across modules, completion, formatting,
  quick fixes, and cross-module rename (`textDocument/rename`, SPEC §14);
- primary backends: the **VM** and **Cranelift** machine code (`--backend
  cranelift`, JIT or AOT via `zal build … --backend cranelift -o app` against
  `libzal_aot.a`, `cargo build --release -p zal-aot`). Both run every 0.2–0.5
  feature identically (differential crash/resume tests, VM-vs-Cranelift
  parity suites, identical step counts for budgets);
- ZAL's **own x86-64 code generator** (`--backend x64`: own encoder, W^X JIT
  memory, own ELF object writer) is **optional and frozen at 0.1**: it keeps
  running 0.1 programs and refuses IR v2 programs (`checkpoint`, `Secret<T>`)
  with a clear error. The older `zal native` (Rust source on `zal-rt`) is a
  frozen reference backend as well;
- automatic parallelization of independent `readonly` tool calls;
- `zal fmt`, `zal check --json` with fix hints and diagnostic codes, agent
  cheat sheet (docs/AGENTS.md);
- agent eval v2 (tests/agent-eval): 31 tasks in eight categories whose
  reference solutions are verified offline on the VM and Cranelift, plus a harness for pass@1 / repair@2 runs against OpenAI-compatible,
  Anthropic and Gemini models (no model results reported yet; the earlier
  8-task study is in REPORT-v1-2026-11-08.md);
- VM vs native differential suite (tests/differential) and IR fuzzing.

Memory safety, honestly: `zal-ir`, `zal-compiler`, `zal-lsp` and
`zal-prof` contain no `unsafe` (`#![forbid(unsafe_code)]`). `zal-cli` denies
`unsafe` at the crate root and allows it only when installing JIT tables via
`unsafe fn Vm::set_native`. The VM, the Cranelift glue and the runtimes deny
`unsafe` at the crate root and allow it only on listed items: unchecked operand
stack after IR verification, the native-code ABI, the allocators; the frozen
x64 JIT is unchanged. The inventory per crate and item is in
[SECURITY.md](SECURITY.md#unsafe-code). `tools/miri.sh` runs the VM tests under
Miri with strict provenance.

Performance, honestly: the 0.4.1/0.5 Cranelift JIT checks every value tag at
run time for memory safety, which trades peak integer-loop speed for soundness;
measure on your own workload before assuming speedups.

## Build and try

```sh
cargo build --release
Z=target/release/zal
$Z check examples/build_verify.zal
$Z run   examples/build_verify.zal --entry build_and_verify --args '["example-repo"]' \
         --mock examples/build_verify.mock.json --policy examples/build_verify.policy.json --stats
$Z test  examples/dag_pipeline.zal --mock examples/dag_pipeline.mock.json
$Z ir    examples/build_verify.zal          # bytecode listing
$Z fmt   examples/build_verify.zal --check  # canonical formatting (--write: in place; comments are kept)
$Z check --json examples/build_verify.zal   # one JSON diagnostic per line with a fix `hint`; exit 1 on errors
cargo test                                   # full suite
$Z native examples/dag_pipeline.zal          # native binary (prints its path)
$Z fmt examples/dag_pipeline.zal             # canonical formatting
$Z check --json examples/build_verify.zal    # machine-readable diagnostics
$Z run tests/modules/app/main.zal --entry total --args '[7]'   # four modules, own namespaces
$Z lsp                                       # language server on stdio (configure it in the editor)

# durable run: crash in the second deploy, then resume (build/test are replayed)
J=$(mktemp -d)
$Z run examples/durable_deploy.zal --entry release --args '["shop", ["eu-west", "us-east"]]' \
       --mock examples/durable_deploy.crash.mock.json --policy examples/durable_deploy.policy.json \
       --run-id rel-42 --journal $J --stats      # fails: mock crash in `deploy`
$Z run examples/durable_deploy.zal --entry release --args '["shop", ["eu-west", "us-east"]]' \
       --mock examples/durable_deploy.mock.json --policy examples/durable_deploy.policy.json \
       --run-id rel-42 --journal $J --stats      # resumes: 3 checkpoints replayed
$Z run examples/secret_api_call.zal --entry post_status --args '["deployed"]' \
       --mock examples/secret_api_call.mock.json --policy examples/secret_api_call.policy.json
```

Without `--policy` nothing is granted and a run with effects is refused.

## Documents

- [SPEC.md](SPEC.md) — the language as implemented
- [ARCHITECTURE.md](ARCHITECTURE.md) — compiler, IR, VM, host ABI
- [SECURITY.md](SECURITY.md) — capability model
- [BOOTSTRAP.md](BOOTSTRAP.md) — why stage 0 is Rust and what self-hosting would mean
- `docs/decisions/`, `docs/rfcs/` — design decisions (German)
- [ROADMAP.md](ROADMAP.md) — planned releases
- [CHANGELOG.md](CHANGELOG.md) — shipped changes
- [CONTRIBUTING.md](CONTRIBUTING.md) — contribution rules and test commands
- Project page: [zerolog.ch/zal](https://zerolog.ch/zal)

## License

ZAL is source-available under the [Business Source License 1.1](LICENSE).

- **Free:** personal use and home labs, learning and research, and open source
  projects not run by an organization for its business.
- **Commercial license required:** production use by organizations, including
  integrating ZAL into their products, services, internal systems or
  infrastructure, or offering it as a hosted service. Contact us at
  info@zerolog.ch.
- **Becomes open source:** each version converts to the Apache License 2.0 four
  years after its release: 0.1.0 was released on 2026-11-07 and converts on
  2030-11-07.

## Related ZeroLog Projects

More public repositories from [ZerologCH](https://github.com/ZerologCH) and free tools at [zerolog.ch/public-good](https://zerolog.ch/public-good):

- [zerolog-migrate](https://github.com/ZerologCH/zerolog-migrate) (MIT) - Offline WebAssembly VMware ESXi-to-Proxmox VE migration planner and local Rust runner.
- [monitoring-converter](https://github.com/ZerologCH/monitoring-converter) (MIT) - Local-first Rust/WASM monitoring and alerting converter across 11 platforms.
- [proxy-converter](https://github.com/ZerologCH/proxy-converter) (MIT) - Local-first Rust/WASM reverse proxy and Kubernetes Ingress/Gateway API converter across 12 platforms.
- [pipeline-converter](https://github.com/ZerologCH/pipeline-converter) (MIT) - Local-first Rust/WASM CI/CD pipeline converter across 12 platforms.
- [policy-converter](https://github.com/ZerologCH/policy-converter) (MIT) - Local-first Rust/WASM Windows GPO to Intune and PowerShell DSC converter.
- [native-music-player](https://github.com/ZerologCH/native-music-player) (MIT) - Native Rust music player for Windows, Linux, and Android 16 without Electron.
