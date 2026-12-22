# Security model

1. **ZAL requests, it never grants.** `requires` is checked statically so a
   program cannot even compile a call it did not declare, but the authoritative
   decision is made outside the program by the `Broker`, before the run
   (preflight over all concrete declared effects) and again on every call.
2. **Fail closed.** No policy means no grants. Broker errors, unknown effects,
   host failures and IR version mismatches abort the run.
3. **Wildcards are not pre-approved.** `requires tool.*` compiles, but each
   concrete `tool.x` is authorized per call.
4. **The VM is not a sandbox.** It has no file, network or process access of
   its own; all effects go through `Host`. Isolation of tools stays with the
   embedding host (sandboxing, network egress control, credential handling).
5. **Pure functions.** `fn` cannot have effects, which keeps decision logic
   testable and replayable.
6. **No shared mutable state between fibers** by construction (§7 of SPEC).
7. **Resource limits.** Budgets bound wall time, in-flight host calls, call
   count and (0.4) steps, retries, tokens and cost; call depth is capped at
   10 000 frames; integer overflow traps.
8. **Secrets (since 0.2).** A secret enters a run only through an
   `extern secret name() -> Secret<T>`, i.e. with the effect `secret.name`,
   which the broker must grant (preflight and per call; no policy, no secret).
   `Secret<T>` is opaque to the program: the checker rejects `str`, `print`,
   `json_str`, `+` and comparisons on secrets, passing one to a parameter not
   declared `Secret<T>`, workflow parameters or results containing secrets,
   checkpoint results containing secrets, and secret record fields or enum
   payloads (SPEC §12). At run time secrets are their own value kind: `Debug`,
   `Display` and every JSON conversion except the host argument path print
   `<redacted>`, errors never quote them, the VM refuses to journal them, and
   their bytes are zeroed when the last reference drops. There is no secret
   literal, so no plaintext in IR. Limits: the tool that receives a secret
   sees it in clear (that is the point), and copies made by the JSON layer at
   the host boundary are not zeroed.
9. **Durable runs (since 0.2).** Journals hold checkpoint results as plain
   JSON and are bound to a fingerprint of program, entry and arguments; a
   resume with anything else is refused. Run ids are validated before they
   name a file (no path separators, no leading dot). Code outside checkpoints
   re-runs on resume, so the checker rejects side effects and nondeterminism
   there (SPEC §11.1). Protect journal directories like any other state: they
   contain tool results.

10. **Generics and closures (since 0.4).** A generic body is checked with
    its type parameters abstract: no operator, comparison, pattern, field or
    text conversion applies to a value of a type parameter, so generic code
    cannot reveal a `Secret<T>` it is handed; every instance is then checked
    again with concrete types. Instances of generic records and enums may not
    hold secrets or function values. A closure may capture a secret, so
    function values are opaque like secrets (no text conversion, comparison,
    record field, extern/workflow boundary or checkpoint result). Function
    types carry their effects (`task(..) requires(..)`); a closure can only
    use the effects of its type and calling it needs them, so effects cannot
    hide in closures. Closures compile to enums plus static dispatch
    functions: the IR keeps static call targets, and the verifier's effect
    proof covers closures like every other call.
11. **Budgets (since 0.4).** Nested `budget(..)` scopes can only narrow: usage
    is charged to every enclosing scope and the workflow budget, and a
    statically wider inner literal is a compile error. Token and cost usage
    comes from the host; negative or malformed usage is a host failure (fail
    closed), arithmetic is integer and saturating. Broker caps bound every
    budget key. Journaled checkpoints carry their body's usage, so a resume
    cannot reset spending by replaying.

## Unsafe code

The language core and tooling forbid `unsafe` at the crate root.
Crates that need it for machine code, an allocator or C FFI deny it at the
crate root (`#![deny(unsafe_code)]`) and allow it only on the items listed
here; the compiler enforces that no other code uses `unsafe`. The conditions
are documented at the main entry points, not at every single site. Counted as
`unsafe { }` blocks, `unsafe fn`, `unsafe impl` and `unsafe extern` in `src/`
(tests excluded), as of 0.4.1.

| Crate | Root attribute | Sites | Where and why |
|---|---|---|---|
| `zal-ir`, `zal-compiler`, `zal-cli`, `zal-lsp`, `zal-prof` | `forbid` | 0 | — |
| `zal-vm` | `deny` | 72 | `native.rs` (34) and `rt.rs` (22): the `extern "C"` runtime ABI that Cranelift code calls (raw context, operand stack pointer); `lib.rs` (10): unchecked operand-stack access in the interpreter loop after IR verification (`exec_loop`), moving values between fiber stacks (`spawn_from`, `take_top`) and the native dispatcher entry points (`exec_mixed*`, `op_entry`, `sched_op`, `tick_entry`); `alloc.rs` (5): the size-class `GlobalAlloc`; `value.rs` (1): moving stack values into one `Rc<[Value]>` |
| `zal-backend-cranelift` | `deny` | 3 | calling JIT-compiled function pointers, freeing JIT memory, reading a JIT-owned constant at code generation |
| `zal-backend-x64` (frozen at 0.1) | — | 10 | own W^X JIT memory (`mmap`/`mprotect`) and function pointers; its `unsafe` is unchanged since 0.1 |
| `zal-rt` (frozen reference backend) | `deny` | 8 | size-class `GlobalAlloc` (5), string concatenation into one uninitialised `Rc<str>` (2), the executor's no-op waker (1) |
| `zal-aot` | `deny` | 2 | C `main` entry point of AOT executables and reading the linked IR/code table |

The 0.4 features (generics, closures, nested and token/cost budgets) added no
`unsafe`: generics and closures are compile-time transformations, budgets are
safe code in `vm/src/budget.rs` and the scheduler.

## Advisories

### 2026-12-22: memory safety of the native backends (fixed in 0.4.1)

**Affected:** 0.1.0 up to and including 0.4.0-dev, with a native backend:
`--backend cranelift` or `--backend x64`, executables made with
`zal build --backend ..`, and Rust hosts that call `Vm::set_native`.

**What can happen:**

1. A crafted `.zir.json` file can pass the IR verifier and make the runtime
   reserve too little stack for native code, which may then write past the end
   of a heap buffer. Running such a file from someone you do not trust could
   crash the process or, at worst, run code.
2. With the Cranelift JIT, a host answer or a run argument whose type differs
   from the declared one was used without a check and could corrupt memory.
   This concerns embedded hosts and mocks that return such values. Answers of a
   JSON host process and arguments on the command line were always checked.
3. With the Cranelift JIT, ZAL source could be accepted although its static
   types did not match its values, because of gaps in the type checker and with
   extremely large declarations. The JIT relied on those types and could corrupt
   memory. This concerns source from someone you do not trust.

We found these by reading the code. We have not executed them and know of no
case where they were used.

**Limits that did not hold** (confirmed by running programs):

4. With the Cranelift JIT and in Cranelift executables, tasks started with
   `spawn` or `parallel` were not charged to the enclosing budgets. A program
   could exceed `budget(..)` limits and the host's caps on steps, tool calls,
   tokens and cost. Capabilities were still checked for every call.
5. On every backend, including `vm`, a program that only starts and awaits short
   tasks could run past its time limit.

**The default backend `vm`** is not affected by 1 to 4 in practice: it reads value
tags at run time, reserves the stack correctly and charges every task. It is
affected by 5.

**What to do:** update to 0.4.1 and rebuild executables made with `zal build`.
Until then, use the `vm` backend for source, IR files and hosts you do not
trust. From 0.4.1 on, the JIT reads every value's tag at run time and does not
depend on the type checker for memory safety. Some source is refused that
compiled before, see CHANGELOG.md.

0.4.1 also fixes undefined behaviour in the native dispatcher and in the layout
probe of the native backends; we know of no program that turns it into a fault.
The Cranelift code handle `JitCode` can no longer be sent to another thread.
Hosts that keep one `Vm` for several runs should update too: after a trapped
run, calls and timers of the old run could reach the next one.

Report vulnerabilities to info@zerolog.ch.
