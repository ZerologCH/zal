# Changelog

## 0.5.0 — 2026-12-28

Type-parameter bounds, module re-exports, per-scope `max_parallel`, memory
budgets, cross-module LSP rename, faster VM dispatch, and `unsafe` marking on
`Vm::set_native` / `zal_aot::run`. Includes all 0.4.1 and 0.4.2 security and
host-cap fixes.

Breaking changes (what to update):

- **`BudgetError.Memory`:** exhaustive `match` expressions on `BudgetError`
  must add a `BudgetError.Memory` arm or a `_` arm.
- **Durable runs across the 0.4 → 0.5 upgrade:** adding `BudgetError.Memory`
  changes the IR of programs with nested `budget(..)` scopes, so recompiling
  such a program with 0.5 changes its journal fingerprint and refuses to resume
  a 0.4.x journal. Finish in-flight runs on 0.4.x, or resume them with the
  `.zir.json` saved when they started.
- **`Vm::set_native` and `zal_aot::run` are now `unsafe fn`:** Rust embedders
  installing machine-code tables must wrap the call in `unsafe { .. }` and
  uphold that the table was compiled from the same `Program` and stays alive
  and executable for as long as the `Vm` holds it.
- **New public struct fields (`zal_ir::Program::uncounted_retries`,
  `zal_ir::Budget::max_alloc_bytes`, `zal_vm::Usage::alloc_bytes`):** Rust code
  constructing those structs by hand with exhaustive literals must set the new
  fields or add `..Default::default()` (`zal_compiler::compile` and
  `Program::from_json` are unchanged; JSON IR stays backward-compatible and
  omits absent fields).

New in 0.5.0:

- Bounds on type parameters of functions: `fn max<T: Ord>(..)`,
  `fn contains<T: Eq>(..)`, `fn label<T: Show>(..)`, combined with `+`
  (`<T: Ord + Show, U>`). `Eq` allows `==`/`!=` (also on `List<T>`,
  `Option<T>`, tuples and generic instances of `T`), `Ord` allows `<`, `<=`,
  `>`, `>=` and implies `Eq`, `Show` allows `str`, `print` and the other text
  sinks. Type arguments are checked against the bounds at every call site;
  generic code that passes its own type parameters on must declare at least
  the callee's bounds. Secrets and function values meet no bound, task
  handles do not meet `Eq`, only `Int`, `Dur` and `Str` meet `Ord`, so bounds
  never open a way to compare or print a secret. Records and enums take no
  bounds (only functions inspect values). Diagnostics with code `generic`
  and a fix (`declare <T: Ord>`, `add the bound to U`). Unbounded generics
  behave and compile as in 0.4.
- Re-exports: `pub import "core/math.zal" { double, Point }` makes the listed
  names public members of the importing module too (`api.double(..)`,
  `api.Point { .. }`, also in selective imports `import "api.zal" { double }`).
  Chains resolve (a facade can re-export what another module re-exports);
  re-exported members keep their source's identity (no wrapper, same IR).
  A re-export must list its names and only path imports can be re-exported;
  private names stay private (`is private to module`).
- `max_parallel` in nested budget scopes: `budget(max_parallel: 2) { .. }`
  bounds the host calls in flight that were started inside the scope
  (including its spawned and parallel fibers). Calls wait for a slot; a full
  scope never blocks calls outside it. Like every budget key it only narrows:
  a wider literal than an enclosing scope or the workflow budget is a compile
  error.
- Memory budgets: `budget(max_alloc_bytes: 16_000_000) { .. }` (also in the
  workflow `budget { }` and as policy cap `max_alloc_bytes`) fails the scope
  with `BudgetError.Memory` once the bytes allocated through data-sized
  operations (string results, list elements, map entries) cross the limit.
  Charged before allocating, so a runaway `s = s + s` stops at the limit.
  Cumulative and identical on VM and Cranelift (fibers under a memory limit
  run interpreted). Journals of runs without the key are unchanged
  (`alloc_bytes` only appears when charged).
- `zal lsp`: rename (`textDocument/rename` with `prepareRename`). Renames a
  function, task, workflow, type, enum, enum variant or local and every
  reference in the program of the open file (the entry and all modules it
  loads): each occurrence is resolved in its own file and only renamed when
  it means the same declaration, so qualified uses (`math.add`), selective
  imports and bare calls follow, while comments, strings, shadowing locals and
  longer names stay. Refused with a reason: externs (host names), record
  fields (not yet), builtins, keywords, invalid names and clashes with an
  existing declaration of the module.
- VM interpreter fast paths (raw stack pointers after IR verification, Rc
  clone/drop fast paths, single-allocation string building), debug-build
  per-op stack/local re-checks (`debug_check_op`), and `tools/miri.sh` for
  running VM tests under Miri with strict provenance.
- `zal ir` verifies IR before disassembling; IR verifier also rejects
  `max_parallel: 0` and functions whose last op falls through.

## 0.4.2 — 2026-12-28

Limits that only the host sets now hold in more cases. See SECURITY.md,
"Advisories".

Breaking for Rust embedders:

- `zal_ir::Program` has a new `pub uncounted_retries: bool` field (JSON IR
  stays backward-compatible and omits it when `false`). Code using
  `zal_compiler::compile` or `Program::from_json` is unchanged; Rust code that
  builds a `zal_ir::Program { .. }` literal by hand must set
  `uncounted_retries: false` (or `true` for uncounted `retry` blocks).

Fixed:

- A started task (`spawn`, a `parallel` branch, a budget scope, ..) counts as
  one step. A task that only starts tasks was never stopped by `max_steps`, only
  by the time limit. Programs with many tasks reach a step limit earlier than
  before.
- A host cap on retries no longer passes silently when the program has `retry`
  blocks but no counter: the run is refused with a message that says what to
  do. The IR carries the optional `uncounted_retries` field for this; the IR
  version is unchanged.
- Checkpoints record what they spent whenever a limit counts it, also when only
  the host sets that limit. After a resume the host's caps on steps, tokens and
  cost used to start at zero for programs without 0.4 budgets, and the cap on
  tool calls in every program. The program's own `max_tool_calls` still counts
  one process.
- A cap of 0 parallel calls traps instead of waiting forever, and a time limit
  too large for the clock means no limit instead of a panic.
- The IR verifier also checks the indices of ops that no path reaches. Such an
  op with a wrong index made the native code generators panic.

## 0.4.1 — 2026-12-23

Security fixes. Everybody should update: time limits could be exceeded on every
backend. It is urgent if you use a native backend (`--backend cranelift` or
`x64`, `zal build`, `Vm::set_native`) or keep one `Vm` for several runs. The IR format is unchanged. See SECURITY.md, "Advisories".

Breaking for source that compiled before:

- Records and enums can no longer be named like a built-in type (`Int`, `Bool`,
  `Str`, `Unit`, `Dur`, `List`, `Map`, `Option`, `Result`, `Task`, `Secret`,
  `Never`). Rename the type.
- A branch that does not return no longer makes the parts of a container fit
  any type: in `if c { Some({ return 1 }) } else { Some(2) }` the payload is an
  `Int`. Programs that used it as another type were wrong and are refused.
- More than 65535 elements, fields, variants or arguments, or more than 65534
  locals in one function, are errors.

Fixed:

- The IR verifier rejects functions whose operand stack is deeper than 2^20
  (`MAX_OPERAND_DEPTH`). A crafted `.zir.json` file could make the native stack
  reservation wrap to 0.
- The native dispatcher and runtime hold no Rust reference across machine
  code, which may move the stack buffer.
- The layout probe of the native backends reads pointers as pointers, not as
  integers.
- Host answers and run arguments are checked against their declared type, in
  depth, for every backend; a wrong type traps the run.
- The compiler and the IR verifier refuse more than 65535 elements, fields,
  variants, arguments or locals instead of cutting the count to 16 bits.
- The Cranelift JIT no longer uses the checker's static types to skip tag
  checks. Every value's tag is read at run time before its payload is used,
  copied or dropped, so a gap in the type checker cannot become a memory error.
  This costs some speed.
- Checker: code that does not return fits any type only as a whole, not inside
  `Some`, `Ok`, tuples and other containers; instances of generic functions are
  found by their types, not by the types' text.
- Tasks started by machine code (`spawn`, `parallel`) are charged to the
  budgets of their parent. With a native backend they escaped `budget(..)`
  scopes and the host's caps on steps, retries, tokens and cost.
- `JitCode` (Cranelift backend) is no longer `Send`: it owns constants with
  plain reference counts.
- x64: the result of `+`, `-` and `*` counts as an Int only when both operands
  are known to be. Chained `Dur` arithmetic could give a wrong result.
- `JsonlHost`: a late answer to a cancelled call no longer breaks the handshake
  of the next durable run.
- A `Vm` used again after a trapped run starts clean: calls, timers and waiting
  calls of the old run are cancelled, and `max_tool_calls` counts one run.
  `stats` and `output` still add up over runs.
- The time limit of a run holds for programs that only start and await short
  tasks; the clock was read only inside longer turns.
- `timeout(d)`, `budget(timeout: ..)` and `sleep` fire while other code
  computes. They waited until every task was blocked, so a computing body ran
  past its limit.
- With an allocation guard (`Vm::set_alloc_guard`) every function runs
  interpreted; machine code did not ask the guard.
- `range(n)` without memory for `n` elements traps instead of panicking or
  aborting.
- The CLI and executables from `zal build` run programs on a stack of up to 4 GiB
  (reserved, not touched); only far deeper nested values than before still
  end the process.

Known limits, open in 0.4.1 (details in SECURITY.md, "Known limits"):

- The host's cap on retries has no effect unless the program names `max_retries`.
- After a resume, the host's caps can start at zero.
- The step cap does not stop tasks that only start further tasks; the time limit
  does.
- A malformed IR file can make the native backends panic while they compile it.
- Compiling very large declarations and functions can take minutes.
- A host cap of 0 parallel calls can wait forever, and `Vm::set_time_limit` panics
  on a duration too large for the clock.

Known limits for embedders:

- `Vm::set_native` is a safe function although it runs the machine code it is
  given. The caller must pass a table that was compiled from the same program
  and keep the code alive as long as the `Vm`. It will become `unsafe`.
- Dropping, comparing and printing a value recurse once per nesting level. Run
  a `Vm` for programs you do not trust on a thread with a large stack and with
  a memory limit.

## 0.4.0 — unreleased (0.4.0-dev)

Generics and closures in user code, nested budgets with step, retry, token
and cost limits, an `unsafe` audit and a fixed timing flake. 0.1–0.3 programs
compile and run unchanged, with identical IR.

- Generics: type parameters on `fn`, `task`, `workflow`, `struct`/`type` and
  `enum` (`fn map<T, U>(..)`, `struct Pair<A, B>`, `enum Either<L, R>`), type
  inference at call sites and in literals, explicit type arguments
  (`map<Int, Str>(..)`), generic members across modules (`lib.Box<Int>`,
  `lib.map(..)`). Generic bodies are checked once with abstract type
  parameters (no operators, patterns, fields or text conversion on them), then
  monomorphized; instances are plain IR (`map<Int, Str>`, `Pair<Int, Str>`).
  Diagnostics with the new code `generic` and a fix: wrong type-argument
  count, operations on type parameters, non-terminating instantiation.
- Closures and function values: `|x| x + 1`, `|a: Int, b: Int| -> Int { .. }`,
  `|| ..`, declared functions as values (`map(xs, double)`, `lib.twice`),
  calls of computed values (`make_adder(1)(2)`). Captures are by value and
  read-only. Function types `fn(A) -> R` (pure) and
  `task(A) -> R requires(tool.x)` (effects listed); closures take their
  effects from the expected type and are pure otherwise, so no closure can
  hide an effect. Closures are defunctionalized into enums plus static
  dispatch functions: the VM, Cranelift and the IR verifier need no new
  mechanism. Diagnostic code `closure`.
- `Secret<T>` stays sealed through generics and closures: no text
  conversion/comparison on type parameters, no secrets or function values in
  generic record/enum instances, function values are opaque (no `str`,
  `==`, record fields, extern/workflow boundary or checkpoint results), no
  `checkpoint` inside a closure.
- Nested budgets: `budget(timeout: .., max_steps: .., max_tool_calls: ..,
  max_retries: .., max_tokens: .., max_cost_micros: ..) { body }` yields
  `Result<T, BudgetError>` (`Timeout`, `Steps`, `ToolCalls`, `Retries`,
  `Tokens`, `Cost`). Usage is charged to every enclosing scope, so inner
  budgets only narrow; statically wider, zero or negative literals are
  compile errors with fix hints. Workflow budgets and broker caps accept the
  new keys. Hosts report tokens and integer micro-unit cost per call (JSONL
  `"usage"`, `Host::usage`, mock `"usage"`). Checkpoints journal their body's
  usage and replay charges it again, so accounting survives crash and resume in
  programs that use these budgets.
  New IR v3 (`BudgetSpawn`, `BudgetAwait`, `RetryTick`, new `Budget` fields);
  VM and Cranelift count steps identically (`Stats::steps`).
- `zal fmt` and `zal lsp`: type parameters, function types, closures,
  explicit type arguments and budget scopes; hover shows generic signatures
  and inferred closure/instance types; completion of `BudgetError` variants
  and of fields of generic records. LSP rename is still open.
- `unsafe` audit: every crate either forbids `unsafe` or denies it at the
  root and allows it only on listed items (JIT/FFI boundary, allocators);
  inventory with reasons in SECURITY.md. The frozen x64 backend is unchanged.
- Fixed the `parallel_branches_overlap` flake: overlap is now proven by the
  scheduler's in-flight count (`Stats::max_inflight`) instead of a 120 ms
  wall-clock bound; the autopar tests use the same deterministic check.
- Agent eval: 31 tasks (new: generic pipeline, token budget, repair of an
  effect hidden in a pure closure).

## 0.3.0 — unreleased (0.3.0-dev)

Modules with namespaces, a language server and agent eval v2. 0.1/0.2
programs compile and run unchanged (legacy `import a.b` keeps the shared
namespace; IR stays v1 unless 0.2 features are used).

- Path imports: `import "lib/http.zal" as http { get }` loads a module relative
  to the importing file (then `--root`, `./zal-src`, `$ZAL_PATH`) with its own
  namespace; members are `http.get(..)`, `http.Response`, `http.Status.Ok`,
  also in record literals, types and patterns; names in `{ }` are imported
  unqualified; the alias defaults to the file stem (SPEC §1).
- Visibility: `pub fn`, `pub task`, `pub workflow`, `pub type`, `pub struct`,
  `pub enum`, `pub extern`; private or missing members are compile errors with
  fix hints. `struct Name { .. }` is another spelling of `type Name = { .. }`.
  `pub`, `struct` and `as` are contextual words.
- Same names in different modules do not collide: declarations of
  path-imported modules are renamed to `<module>__<name>` in the IR; externs
  keep their host names and may be declared in several modules with the same
  signature. Diagnostics show source names (`math.add`, `cfg.Config`).
- Import cycles are errors with the file chain; duplicate declarations in a
  module are reported before member lookups.
- `zal lsp` and the new crate `zal-lsp` (`#![forbid(unsafe_code)]`, JSON-RPC
  2.0 over stdio on `serde_json` + `std::io`): diagnostics with codes, ranges
  and hints, hover, go-to-definition across import aliases, completion,
  formatting, quick fixes from compiler hints (SPEC §14).
- `zal check --json` gains a `code` field (stable diagnostic categories); fix
  hints moved from the CLI into `zal_compiler::hints`.
- `zal_compiler::analyze_with`: load, resolve and check with a custom source
  reader; returns diagnostics and inferred local types (for editors).
- `zal fmt` prints both import forms and `pub`.
- Agent eval v2 (tests/agent-eval): 28 tasks in six categories with reference
  solutions, cases, crash/resume runs and secret-leak checks; `run_eval.py
  verify` (offline, VM + Cranelift) and `run_eval.py run` (OpenAI-compatible,
  Anthropic, Gemini; pass@1 and repair@2). Reference verification: 28/28 tasks,
  144/144 case runs; no model results yet.
- Tests: golden module diagnostics with hints, VM vs Cranelift differential
  runs of a four-module program with crash/resume and a `Secret<Str>` across
  module boundaries, an end-to-end LSP session over pipes.

Migration: none required. Programs that used `pub`, `struct` or `as` as names
keep working. A file that both declares and imports (in `{ }`) the same name is
rejected; rename one of them.

## 0.2.0 — unreleased (0.2.0-dev)

Durable workflows and secrets. 0.1 programs compile to the same IR v1 as
before and run unchanged; only programs that use the new features need IR v2.

- `checkpoint "name" { ... }`: durable steps. With a run id and a journal
  (`zal run --run-id <id> --journal <dir>`, `Vm::set_journal`), completed
  checkpoints are journaled and replayed on resume instead of running again
  (SPEC §11). Deterministic step keys per loop iteration, nesting and fiber.
- Replay-safety checker: host calls, `now_ms`, `sleep`, `race`, `timeout` and
  `await_any` outside checkpoints of durable code are compile errors with fix
  hints (SPEC §11.1).
- `JournalStore` trait in `zal-vm` with `InMemoryJournalStore` and the
  crash-safe `FileJournalStore` (append + fsync, torn-tail recovery via temp
  file and atomic rename).
- Host protocol v2 for durable runs: hello handshake with run id and completed
  steps, `run_id` and `checkpoint` on every request. v1 is unchanged for every
  other run (SPEC §9).
- `Secret<T>` and `extern secret`: opaque secrets fetched through the broker,
  static leak checks (no `str`, `print`, `+`, comparison, non-secret
  parameters, workflow results, checkpoint results), redacted at run time and
  zeroed on drop (SPEC §12, SECURITY.md 8).
- IR v2 (`CkptEnter`/`CkptLeave`, `Ty::Secret`); the VM reads v1 and v2.
- The VM and the Cranelift backend run checkpoint and secret programs
  identically (differential crash/resume tests). The own x64 backend is frozen
  at 0.1 and refuses IR v2 programs with a clear error; `zal native` likewise.
- Mock host: `crash_first`, `crash_at` (simulated tool-proxy crashes) and
  argument recording.
- Docs: x64 backend marked optional and frozen; `unsafe` use broken down per
  crate; BSL change date for 0.1.0 corrected to 2030-11-07.

Migration: `extern secret` must now return `Secret<T>` (or an `Option`/`Result`
of it); declare such externs accordingly and pass the value to `Secret<T>`
parameters (IR v1 files compiled by 0.1 still load). `checkpoint` is a
contextual keyword (only directly before a string), so tools, tasks and
variables called `checkpoint` keep working. The differential program
`d20_extern_basic` dropped its plain-`Str` secret extern for this reason.

## 0.1.0 — 2026-11-07

- Stage-0 compiler: lexer, parser, type and effect checker, IR v1.
- VM with fibers, `parallel`, `race`, `timeout`, `retry`, `spawn/await`,
  `join`, `await_any`, `cancel`, `sleep`, budgets, broker/host ABI.
- JSONL host protocol and in-process mock host.
- `zal check/build/ir/run/test/bench`.
- ZAL DAG scheduler (`zal-src/scheduler/dag.zal`).
- Tests: golden diagnostics, runtime semantics, compiler fuzzing.
