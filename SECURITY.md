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
   count, (0.4) steps, retries, tokens and cost, and (0.5) memory allocation,
   with the gaps listed under "Known limits"; call depth is capped at
   10 000 frames; integer overflow traps. Time limits are checked at least every
   512 loop steps or calls and every 64 scheduler turns; a single built-in or a
   synchronous host call is not interrupted. Hosts can add their own limits:
   `set_time_limit`, `set_interrupt` and `set_alloc_guard`.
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

10. **Generics and closures (since 0.4; bounds since 0.5).** A generic body is
    checked with its type parameters abstract: only operations permitted by
    declared bounds (`Eq`, `Ord`, `Show`) apply to a value of a type parameter
    (unbounded parameters allow no operator, comparison, pattern, field or text
    conversion). `Secret<T>` and function values meet no bound (`Eq`, `Ord`,
    `Show`), so generic code cannot compare, print or reveal a `Secret<T>` it
    is handed; every instance is then checked again with concrete types.
    Instances of generic records and enums may not hold secrets or function
    values. A closure may capture a secret, so function values are opaque like
    secrets (no text conversion, comparison, record field, extern/workflow
    boundary or checkpoint result). Function types carry their effects
    (`task(..) requires(..)`); a closure can only use the effects of its type
    and calling it needs them, so effects cannot hide in closures. Closures
    compile to enums plus static dispatch functions: the IR keeps static call
    targets, and the verifier's effect proof covers closures like every other
    call.
11. **Budgets (since 0.4).** Nested `budget(..)` scopes can only narrow: usage
    is charged to every enclosing scope and the workflow budget, and a
    statically wider inner literal is a compile error. Token and cost usage
    comes from the host; negative or malformed usage is a host failure (fail
    closed), arithmetic is integer and saturating. Broker caps bound the budget
    keys, except where "Known limits" says otherwise. In a run with
    such limits, journaled checkpoints carry their body's usage: a resume
    charges a replayed checkpoint to the enclosing scopes and the host's caps
    again. A run-wide `max_tool_calls` that the program names is not part of
    that; it counts the calls of the current process.

## Known limits

- **A host cap on retries needs a program that counts them.** The compiler
  counts retries only in programs that name `max_retries`. The VM refuses to run
  any other program with a `retry` block under such a cap. The
  `uncounted_retries` flag is a claim made by the IR file: IR files written
  before 0.4.2 do not set it, and a crafted IR file can omit it too, in which
  case the retry cap has no effect. Compile untrusted source yourself, or limit
  steps, tool calls and time.
- **After a resume, the host's caps count what the finished checkpoints
  recorded.** Usage is missing if a checkpoint was cut off, if a task outlived
  its checkpoint (its work after the checkpoint finishes is not recorded in that
  checkpoint), if the journal was written by 0.4.1 or older for an IR v1/v2
  program (even with host caps set), or if the earlier run had no metered limit
  (for example, only `timeout`, `max_parallel`, or the program's own
  `max_tool_calls`). Do not rely on host caps when resuming journals written
  before 0.4.2. The time limit starts again with every resume, and so does a
  `max_tool_calls` that only the program names. Hosts that need a hard total
  over many resumes must count themselves.
- **Awaiting a task and running a built-in are not steps**, however much the
  built-in does. Always set a time limit as well.
- **The frozen `zal native` reference backend reads only `timeout_ms`,
  `max_parallel` and `max_tool_calls` from policy caps**; it ignores
  `max_steps`, `max_retries`, `max_tokens`, `max_cost_micros` and
  `max_alloc_bytes`.
- **Very large declarations and functions can take minutes to compile**, most of
  all with Cranelift. No budget covers compiling. Limit its time and memory from
  outside for source and IR files you do not trust.
- For IR files from someone you do not trust, the `vm` backend stays the safer
  choice: no machine code is generated from them.

## Unsafe code

The language core and tooling forbid `unsafe` at the crate root unless they
install JIT tables or interface with C/allocators.
Crates that need it for machine code, an allocator or C FFI deny it at the
crate root (`#![deny(unsafe_code)]`) and allow it only on the items listed
here; the compiler enforces that no other code uses `unsafe`. The conditions
are documented at the main entry points, not at every single site. Counted as
`unsafe { }` blocks, `unsafe fn` definitions and pointer types, `unsafe impl`
and `unsafe extern` in `src/` (tests excluded), as of 0.5.0.

| Crate | Root attribute | Sites | Where and why |
|---|---|---|---|
| `zal-ir`, `zal-compiler`, `zal-lsp`, `zal-prof` | `forbid` | 0 | — |
| `zal-cli` | `deny` (`lib.rs`: `forbid`) | 3 | `main.rs` (3): installing JIT-compiled function tables via `unsafe fn Vm::set_native` |
| `zal-vm` | `deny` | 155 | `native.rs` (34) and `rt.rs` (22): the `extern "C"` runtime ABI that Cranelift code calls (raw context, operand stack pointer) and the layout probe; `lib.rs` (79): `unsafe fn set_native`, the interpreter loop on raw stack pointers after IR verification (`exec_loop`), moving values between fiber stacks (`spawn_from`) and the native dispatcher (`exec_mixed*`, `op_entry`, `sched_op`, `tick_entry`); `alloc.rs` (5): the size-class `GlobalAlloc`; `value.rs` (15): the reference-count fast path for clone and drop, and string building in one allocation |
| `zal-backend-cranelift` | `deny` | 3 | calling JIT-compiled function pointers, freeing JIT memory, reading a JIT-owned constant at code generation |
| `zal-backend-x64` (frozen at 0.1) | — | 9 | own W^X JIT memory (`mmap`/`mprotect`) and function pointers; its `unsafe` is unchanged since 0.1 |
| `zal-rt` (frozen reference backend) | `deny` | 8 | size-class `GlobalAlloc` (5), string concatenation into one uninitialised `Rc<str>` (2), the executor's no-op waker (1) |
| `zal-aot` | `deny` | 5 | `unsafe fn run`, installing linked native table via `Vm::set_native`, reading linked IR/table symbols, and C `main` entry point of AOT executables |

The 0.4 features (generics, closures, nested and token/cost budgets) and 0.5
language features (bounds, re-exports, per-scope `max_parallel`, memory
budgets, LSP rename) added no `unsafe` to the compiler or IR.

The 0.5 interpreter works on raw stack pointers, so memory safety rests on
`Program::verify`. In debug builds the interpreter loop checks every op's stack
effect and locals a second time (`debug_check_op`), and the IR fuzz test runs
mutated programs through it. Ops that native code runs through the runtime ABI
do not pass this check. `tools/miri.sh` runs the VM tests under Miri with
strict provenance and says what that does not cover.

## Advisories

### 2026-12-28: limits of the host that did not hold (fixed in 0.4.2)

**Affected:** all versions up to and including 0.4.1, on every backend unless a
point says otherwise. The gaps were listed as known limits in 0.4.1.

1. The host's cap on retries had no effect unless the program itself named
   `max_retries`.
2. After a resume, the host's caps on steps, tokens, cost and retries started at
   zero for programs without 0.4 budgets, and the cap on tool calls in every
   program. Journals already written by 0.4.1 or older for IR v1/v2 programs
   (or written without a metered limit) still carry no usage when resumed on
   0.4.2.
3. The step cap did not stop tasks that only start further tasks. The time limit
   did.
4. A malformed IR file could make the native backends panic while they compile
   it. We know of no memory error from this.
5. A host cap of 0 parallel calls could wait forever, and `Vm::set_time_limit`
   panicked on a duration too large for the clock.

**What to do:** update to 0.4.2, compile saved IR files again, and do not rely
on host caps when resuming journals written before 0.4.2.

### 2026-12-23: memory safety of the native backends, limits (fixed in 0.4.1)

**Affected:**

- 1 to 3: 0.1.0 up to and including 0.4.0-dev with a native backend:
  `--backend cranelift` or `--backend x64`, executables made with
  `zal build --backend ..`, and Rust hosts that call `Vm::set_native`.
- 4: confirmed on 0.4.0-dev with the Cranelift and the x64 backend. Earlier
  versions were not tested for this point; treat them as affected.
- 5 and 6: 0.1.0 up to and including 0.4.0-dev on every backend, including `vm`
  (the allocation guard in 6 only with a native backend).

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

We found these by reading the code. On 0.1.0, 0.2.0-dev, 0.3.0-dev and 0.4.0-dev
we checked with one example of each that the verifier, the type checker or the
interpreter accepts such input, and that 0.4.1 refuses it. No native code ran in
these checks. We have not caused memory corruption with it and know of no case
where it was used.

**Limits that did not hold.** What we confirmed by running programs, all on
x86-64 Linux, is named in each point; the rest was found by reading the code.

4. Tasks started with `spawn`, `parallel` and similar blocks were not charged to
   the enclosing budgets. A program could exceed the host's cap on steps
   (confirmed on 0.4.0-dev with Cranelift and x64). By the code, the same holds
   for the caps on retries, tokens and cost, and with Cranelift for `budget(..)`
   scopes. By the code, the host's cap on tool calls still held, and
   capabilities were still checked for every call. 0.4.1 charges tasks to their
   parent's budgets. The host's cap on retries still had a gap in 0.4.1; from
   0.4.2 on, a program that does not count retries is refused under such a cap.
5. A program that only starts and awaits short tasks could run past its time
   limit, and `timeout(d)` did not stop a computing body (both confirmed on
   0.1.0, 0.2.0-dev, 0.3.0-dev and 0.4.0-dev with the `vm` backend). By the
   code, the same holds for `budget(timeout: ..)`.
6. A native backend did not ask the allocation guard of the host. `range(n)`
   with a huge `n` could end the process on every backend (confirmed on the same
   four versions with the `vm` backend), and so could very deeply nested values.

**The default backend `vm`** is not affected by 1 to 4 in practice: it reads value
tags at run time, reserves the stack correctly and charges every task.

**What to do:** update to 0.4.1 and rebuild executables made with `zal build`.
Until then, use the `vm` backend for source, IR files and hosts you do not
trust, and limit time and memory from outside the process. From 0.4.1 on, the
JIT reads every value's tag at run time and does not depend on the type checker
for memory safety. The `vm` backend stays the safer choice for IR files from
someone you do not trust, see "Known limits". Some source is refused that
compiled before, see CHANGELOG.md.

0.4.1 also fixes undefined behaviour in the native dispatcher and in the layout
probe of the native backends; we know of no program that turns it into a fault.
The Cranelift code handle `JitCode` can no longer be sent to another thread.
Hosts that keep one `Vm` for several runs should update too: after a trapped
run, calls and timers of the old run could reach the next one.

Report vulnerabilities to info@zerolog.ch.
