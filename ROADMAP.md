# Roadmap

This is the plan for the next ZAL releases. It is a statement of intent, not a
promise: scope and order can change as we learn, and there are no fixed dates.
Shipped work moves to [CHANGELOG.md](CHANGELOG.md).

Until 1.0, minor releases (0.x) may break the language, the IR format and the
host protocol. Each such break is listed in the changelog with a migration note.

## Released

**0.1.0 (2026-11-07)**: stage-0 compiler with type, effect and capability
checking; IR v1 with a verifier; VM with structured concurrency and budgets;
JSONL host protocol; Cranelift and native x86-64 backends; `zal fmt` and
`zal check --json`. Details in the changelog.

## 0.2: durable workflows (implemented, 0.2.0-dev)

The goal is workflows that survive a crash or restart without repeating work
that already finished. All of this is implemented on the main branch and
listed in the changelog; it ships with the 0.2.0 release.

- `checkpoint`: journal the results of completed steps per run and replay
  them on resume, so a restarted workflow continues where it stopped
  (SPEC §11).
- Replay safety checks: the compiler rejects calls that make durable code
  non-replayable (host calls, `now_ms()`, `sleep`, `race`, `timeout`,
  `await_any`) outside checkpoints (SPEC §11.1).
- A reference journal store on the local file system, behind a small storage
  interface (`JournalStore`) so hosts can plug in their own.
- Host protocol v2 with run IDs and resume handshakes. The v1 protocol keeps
  working for workflows without checkpoints.
- Also in 0.2: `Secret<T>` and the `secret.*` effect (SPEC §12, SECURITY.md).

## 0.3: editor support and modules (implemented, 0.3.0-dev)

Implemented on the main branch and listed in the changelog; ships with the
0.3.0 release.

- Modules with their own namespaces: `import "lib/http.zal" as http { get }`,
  `pub` visibility, cycle detection, `$ZAL_PATH` search; same names in
  different modules no longer clash (SPEC §1).
- A language server (`zal lsp`): diagnostics with codes, ranges and fix hints,
  hover with types and effects, go to definition across modules, completion,
  formatting, and the fix hints as code actions (SPEC §14).
- Agent eval v2: 28 tasks with reference solutions verified on the VM and
  Cranelift, and a harness for measuring models (tests/agent-eval).

Still open: editor packages with syntax highlighting for common editors and
the first measured model runs of agent eval v2.

## 0.4: richer language (implemented, 0.4.0-dev)

Implemented on the main branch and listed in the changelog; ships with the
0.4.0 release.

- Generics in user code: type parameters on functions, tasks, workflows,
  records and enums, inferred or explicit type arguments, across modules;
  monomorphized, so VM and Cranelift run plain code (SPEC §13).
- Closures and function values with effect-checked function types
  (`fn(A) -> R`, `task(A) -> R requires(..)`); `Secret<T>` stays sealed
  through generics and closures (SPEC §13).
- Nested budgets: `budget(..) { }` scopes that can only narrow the enclosing
  budget, with step, tool-call, retry, token and cost limits (integer
  micro-units), host-reported usage and accounting that survives checkpoint
  and resume (SPEC §8.1).
- An `unsafe` audit with a per-crate inventory (SECURITY.md).

Still open: rename in the language server, bounds on type parameters,
per-scope `max_parallel`, memory budgets.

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
