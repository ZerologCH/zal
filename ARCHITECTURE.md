# Architecture

```text
 .zal source ──► lexer ─► parser ─► AST ─► check+lower ─► ZAL IR v1 (JSON, versioned)
                                         (types, effects,                │
                                          capabilities,                   ▼
                                          lambda lifting)        ZAL VM (vm/)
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
| `compiler/` | `zal-compiler` | lexer, parser, AST, type/effect checker fused with bytecode emission, module loader |
| `vm/` | `zal-vm` | stack VM with cooperative fibers, host ABI (`Host`, `Broker`), JSON marshalling |
| `backends/cranelift/` | `zal-backend-cranelift` | primary machine-code backend: verified IR → Cranelift → JIT or AOT object |
| `backends/x64/` | `zal-backend-x64` | own x86-64 encoder/JIT/ELF writer; **optional, frozen at 0.1 (IR v1)** |
| `runtime/aot/` | `zal-aot` | `libzal_aot.a`: runtime for AOT executables (VM dispatcher + host) |
| `rt/` | `zal-rt` | runtime of the frozen reference backend `zal native` (generated Rust) |
| `tools/cli/` | `zal-cli` | `zal check / build / ir / run / test / bench` |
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

## Compiler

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

## IR

`ir/src/lib.rs` defines the IR. It is versioned (`ir_version`, currently 1);
the VM refuses other versions. IR v1 is stack bytecode plus static facts per
function (effects, budget, param/return types) and extern signatures. A
graph-shaped IR for whole-workflow optimization is a Phase 3 research item, not
part of v1.

## Backends

The VM and Cranelift are the primary backends: both run every language
feature, and the language suite runs on both (`backends/cranelift/tests/
language_cranelift.rs`). The own x86-64 backend (RFC 0002 backend B) is
optional and frozen at ZAL 0.1: it keeps compiling IR v1 programs and receives
no new language features. New targets (e.g. aarch64) would come through
Cranelift.

## Unsafe code

| Crate | `unsafe` sites | What for |
|---|---|---|
| `zal-ir`, `zal-compiler`, `zal-cli`, `zal-prof` | 0 | `#![forbid(unsafe_code)]` |
| `zal-vm` | 68 (`native.rs` 32, `rt.rs` 20, `lib.rs` 10, `alloc.rs` 5, `value.rs` 1) | unchecked operand-stack access proven by the IR verifier, the `extern "C"` runtime ABI for machine code, the size-class allocator, moving values into one `Rc<[Value]>` |
| `zal-backend-cranelift` | 4 | calling JIT-compiled function pointers, JIT memory |
| `zal-backend-x64` (frozen) | 10 | own W^X JIT memory (`mmap`/`mprotect`), function pointers |
| `zal-rt`, `zal-aot` | 8, 2 | allocator and C entry point of the frozen reference backend and AOT executables |

Counted as `unsafe { }` blocks, `unsafe fn` and `unsafe impl` in `src/`
(tests excluded).
