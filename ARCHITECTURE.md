# Architecture

```text
 .zal source ──► lexer ─► parser ─► AST ─► modules ─► check+lower ─► ZAL IR v1/v2/v3 (JSON, versioned)
                                         (types, effects,                │
                                          capabilities, generics,         ▼
                                          closures, lambda lifting)  ZAL VM (vm/)
                                                                  fibers, timers,
                                                                  budgets, traps
                                                                       │ every extern call
                                                     ┌─────────────────┴───────────────┐
                                                     ▼                                 ▼
                                             Broker::authorize                    Host::call
                                       (external policy authority,         (tool proxy: JSONL process,
                                        fail closed, per call)              in-process mock for tests)
```

## Crates

| Path | Crate | Role |
|---|---|---|
| `ir/` | `zal-ir` | IR v1 data model, JSON (de)serialization, version check, disassembler |
| `compiler/` | `zal-compiler` | lexer, parser, AST, module loader and name resolution (`modules.rs`), type/effect checker fused with bytecode emission, formatter, fix hints and diagnostic codes |
| `vm/` | `zal-vm` | stack VM with cooperative fibers, host ABI (`Host`, `Broker`, protocol v2), JSON marshalling, journal stores (`JournalStore`, in-memory, file) |
| `backends/cranelift/` | `zal-backend-cranelift` | primary machine-code backend: verified IR → Cranelift → JIT or AOT object |
| `backends/x64/` | `zal-backend-x64` | own x86-64 encoder/JIT/ELF writer; **optional, frozen at 0.1 (IR v1)**, refuses IR v2 |
| `runtime/aot/` | `zal-aot` | `libzal_aot.a`: runtime for AOT executables (VM dispatcher + host) |
| `rt/` | `zal-rt` | runtime of the frozen reference backend `zal native` (generated Rust) |
| `tools/cli/` | `zal-cli` | `zal check / fmt / build / ir / run / test / bench / lsp` |
| `tools/lsp/` | `zal-lsp` | language server: JSON-RPC 2.0 over stdio on `serde_json` + `std::io`, diagnostics, hover, definition, completion, formatting, code actions |
| `zal-src/` | — | ZAL code: the orchestration logic itself (`scheduler/dag.zal`) |

## Where logic lives

The rule from the development plan: orchestration decisions are ZAL code; the
VM only provides mechanisms.

| Concern | Lives in |
|---|---|
| DAG validation (duplicates, unknown deps, cycles) | `zal-src/scheduler/dag.zal` |
| Ready-queue policy, fan-out limit, input routing | `zal-src/scheduler/dag.zal` |
| Per-node retry policy, fail-fast cancellation | `zal-src/scheduler/dag.zal` |
| Fibers, run queue, timers, await/race/timeout primitives | VM |
| Budget enforcement (deadline, in-flight limit, call count) | VM (declared in ZAL) |
| Capability decision | external broker (`Broker` trait) |
| Side effects (tools, network, files, secrets) | host adapters behind `Host` |
| Which steps are durable, their names | ZAL code (`checkpoint`) |
| Step keys, journal replay and writes | VM (`CkptEnter`/`CkptLeave`), storage behind `JournalStore` |
| Secret plaintext | only in `Value::Secret` and the host argument path |

## Compiler

Modules (`modules.rs`) run before the checker. The loader follows both import
forms from the entry file, detects cycles (with the file chain) and reads
sources through a callback, so the language server can supply unsaved
buffers. Name resolution then gives every path-imported module its own
namespace: its declarations are renamed to `<module>__<name>` (valid
identifiers for the VM, Cranelift and native code) and every reference in the
AST is rewritten, after checking `pub` visibility and selective imports.
Externs keep their host names (several modules may declare the same one).
The checker, IR, VM and backends therefore see one flat namespace without
collisions, and diagnostics are translated back to the names used in the file
they point into. Legacy `import a.b` modules keep sharing the global
namespace unchanged. Resolution tracks local bindings and type parameters, so
a declared function used as a value (`map(xs, lib.twice)`) is renamed while a
local of the same name and a type parameter `T` are not.

Generics (0.4) are monomorphized inside the checker. A generic function is
checked once with rigid type parameters (`Ty::Param`: no operator, pattern,
field or text conversion applies) and its code discarded; each call records
an instantiation request with fresh type variables, and after the main pass a
worklist compiles every instance (`map<Int, Str>`) with concrete types,
including instances reached from instances (bounded nesting depth). Generic
records and enums are `Ty::App(name, args)` during checking; field and tag
positions do not depend on the arguments, so code is emitted directly, and
the IR gets one nominal record/enum per instance (`Pair<Int, Str>`).

Closures (0.4) are lambda-lifted like concurrent blocks (captures by value
become the first parameters) and then defunctionalized: each function type
becomes an enum whose variants are its closures (payload: the captured
values), and a dispatch function `$apply[<type>]` matches on the variant and
calls the lifted body. Closure literals, function references and calls of
function values are emitted with placeholder operands and patched once all
types are settled. The IR has no function values and only static call targets,
so the verifier's effect proof, the VM, Cranelift and the durable machinery
need nothing new. Function types carry effects; a closure takes them from the
expected type and is pure otherwise.

One pass per function: every expression is typed by unification and lowered to
stack bytecode in the same walk. Concurrent blocks are lambda-lifted into
separate functions whose parameters are the captured variables, which is how the
"no shared mutable state between fibers" rule is enforced. A peephole turns
`x = push(x, ...)` into a move so copy-on-write containers are updated in place.

## VM

- Values: `Rc`-shared immutable data; one thread; no GC pauses (reference counting).
- Fibers: one operand stack + frames each. Blocking ops (`await`, `race`,
  `timeout`, `sleep`, `join`, `await_any`) re-execute on wake; host waits are
  keyed by call id, so spurious wakes cannot resume a fiber without its result.
- Scheduler: FIFO ready queue, timer heap, host poll with deadline. Synchronous
  host replies continue without a context switch.
- Structured concurrency: finishing or cancelling a fiber cancels its children
  and their in-flight host calls.
- Traps carry a ZAL stack trace (function, line).

- Budgets (`vm/src/budget.rs`, IR v3): every fiber carries its meters,
  outermost first: the run's meter (workflow limits on steps, retries,
  tokens, cost), one per enclosing `budget(..)` scope, one per open
  checkpoint body of a durable run. `BudgetSpawn` starts the scope's fiber
  with a new scope meter; spawned fibers inherit their parent's meters.
  Usage is charged to all meters of the fiber that caused it: tool calls when
  issued, tokens/cost when the host reports them (`Host::usage`), retries at
  `RetryTick`, steps from the preemption counter (exactly the events the
  interpreter and Cranelift code already count: calls and taken backward
  jumps) at every slice limit, checkpoint boundary and turn end. A crossed
  scope limit marks the meter failed and wakes the scope's awaiter, whose
  `BudgetAwait` cancels the scope's fibers and pushes `Err(BudgetError.X)`;
  fibers of a failed scope park until cancelled. Checkpoint meters are
  journaled with the result and charged again on replay.

- Durable runs (`Vm::set_journal`): `CkptEnter` pops the step name, computes
  the key from the fiber's scope stack and either pushes the replayed value and
  `true` or the key and `false`; `JumpIfTrue` skips the body call on a hit;
  `CkptLeave` journals the body's result under the key. Each fiber keeps its
  own scope stack (checkpoint bodies, spawn index), so keys never depend on
  scheduling. Cranelift code reaches both ops through the generic `zal_rt_op`
  path, i.e. the same interpreter code.

## IR

`ir/src/lib.rs` defines the IR. It is versioned (`ir_version` 1, 2 or 3); the
VM reads all three and refuses others. IR v3 (0.4) adds `BudgetSpawn`,
`BudgetAwait`, `RetryTick` and the step/retry/token/cost fields of `Budget`. IR v1 is stack bytecode plus static facts per
function (effects, budget, param/return types) and extern signatures. IR v2
adds `CkptEnter`/`CkptLeave` and `Ty::Secret`; the compiler writes v1 for every
program without them, and the verifier refuses v2 features in a v1 file. A
graph-shaped IR for whole-workflow optimization is a Phase 3 research item, not
part of v1/v2.

## Backends

The VM and Cranelift are the primary backends: both run every language
feature, and the test suites run on both (`backends/cranelift/tests/
language_cranelift.rs`, `durable_cranelift.rs`). The own x86-64 backend
(RFC 0002 backend B) is optional and frozen at ZAL 0.1: it keeps compiling IR
v1 programs and returns `unsupported by backend x64: …` for IR v2 programs
instead of generating code. New targets (e.g. aarch64) would come through
Cranelift.

## Unsafe code

`unsafe` is confined to machine-code, allocator and FFI boundaries; `zal-cli`
denies it at the crate root and allows it only when installing JIT tables via
`unsafe fn Vm::set_native`, and every other language/tooling crate forbids it.
The inventory per crate and item, with the reason for each, is in
[SECURITY.md](SECURITY.md#unsafe-code). The 0.2–0.5 language features added no
`unsafe` to the compiler or IR.
