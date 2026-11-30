# Changelog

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
