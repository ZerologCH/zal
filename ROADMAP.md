# Roadmap

This is the plan for the next ZAL releases. It is a statement of intent, not a
promise: scope and order can change as we learn, and there are no fixed dates.
Shipped work moves to [CHANGELOG.md](CHANGELOG.md).

Until 1.0, minor releases (0.x) may break the language, the IR format and the
host protocol. Each such break is listed in the changelog with a migration note.

## Released

- **0.5.0**: type-parameter bounds (`Eq`, `Ord`, `Show`), module re-exports
  (`pub import`), per-scope `max_parallel`, memory budgets (`max_alloc_bytes`,
  `BudgetError.Memory`), cross-module rename in `zal lsp`, `unsafe fn
  Vm::set_native` and `zal_aot::run`, and the 0.4.x soundness and host-cap
  fixes. Details in [CHANGELOG.md](CHANGELOG.md).
- **0.4.2**: host-cap enforcement across resume, started tasks counted as
  steps, `max_parallel: 0` and extreme time limits handled cleanly, IR verifier
  hardening for unreachable ops and `zal ir`.
- **0.4.1**: memory-safety fixes for native backends (runtime tag checks in
  Cranelift, operand-depth bound, host/argument type checks) and timer/memory
  fixes across all backends.
- **0.1.0 (2026-11-07)**: stage-0 compiler with type, effect and capability
  checking; IR v1 with a verifier; VM with structured concurrency and budgets;
  JSONL host protocol; Cranelift and native x86-64 backends; `zal fmt` and
  `zal check --json`.

## 0.2–0.5 capabilities (shipped)

All features below are implemented and shipped in 0.5.0:

- **Durable workflows & secrets (0.2):** `checkpoint` journaling and replay on
  resume (`FileJournalStore`, `JournalStore` trait, host protocol v2, static
  replay-safety checks) and `Secret<T>` / `secret.*` with static leak checks
  and runtime redaction (SPEC §11–12, SECURITY.md).
- **Modules & language server (0.3, 0.5):** path imports with namespaces, `pub`
  visibility, re-exports (`pub import`), cycle detection, `$ZAL_PATH` search,
  and `zal lsp` (diagnostics with fix hints, hover, go-to-definition,
  completion, formatting, code actions, cross-module rename; SPEC §1, §14).
  Agent eval v2 ships 31 tasks with offline reference verification on VM and
  Cranelift (`tests/agent-eval`).
- **Generics, closures & budgets (0.4, 0.5):** monomorphized generics with
  `Eq`/`Ord`/`Show` bounds, effect-checked closures, nested narrowing
  `budget(..)` scopes with timeout, step, tool-call, retry, token, micro-cost,
  per-scope `max_parallel`, and `max_alloc_bytes` limits, plus a per-crate
  `unsafe` inventory (SPEC §8.1, §13, SECURITY.md).

Still open from these areas: record-field rename in `zal lsp`, editor packages
with syntax highlighting, and measured external-model runs of agent eval v2.

## Towards 1.0: stability

- Freeze the language core, IR v1 and host protocol v2, with a compatibility
  promise for the 1.x line.
- Prebuilt release binaries for Linux x86-64, with checksums.
- A standard library of common workflow patterns (fan-out, fan-in, retries
  with jitter, circuit breakers) written in ZAL.
- Expanded test suites: more differential tests between the VM and the native
  backends, and longer fuzzing runs.

## Later and optional

- More native targets beyond x86-64 (for example aarch64) through Cranelift,
  after the backend interface is stable. The VM and Cranelift are the primary
  backends; ZAL's own x86-64 code generator is optional and frozen at 0.1.
- Self-hosting: the compiler front end rewritten in ZAL. This is optional and
  not a precondition for anything above (see [BOOTSTRAP.md](BOOTSTRAP.md)).

## Licensing

ZAL is published under the Business Source License 1.1 (see
[LICENSE](LICENSE)). Each version becomes Apache License 2.0 four years after
its release: 0.1.0 was released on 2026-11-07 and converts on 2030-11-07.
Personal and home-lab use, learning and research, and open source projects are
free. Organizations that want to use ZAL in production or integrate it into
their products or infrastructure need a commercial license; contact us at
info@zerolog.ch.

## Feedback

Ideas and bug reports are welcome as GitHub issues. Security issues: see
[SECURITY.md](SECURITY.md).
