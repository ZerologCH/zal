# Agent guide

The guide for agents that write ZAL is [AGENTS.md](AGENTS.md): file skeleton,
types, tools and effects, error handling, concurrency, durable workflows,
secrets, modules, common mistakes, a pre-submit checklist and worked examples
(the eval harness, `tests/agent-eval/run_eval.py run`, hands that file to
models as the language guide). Compiling examples live in
[agents-examples/](agents-examples/).

ZAL 0.5 at a glance (details in AGENTS.md §15–16 and SPEC §8.1, §13):

| Feature | Write | Remember |
|---|---|---|
| Generic function | `fn map<T, U>(xs: List<T>, f: fn(T) -> U) -> List<U>` | no `+`, `==`, `str`, `match` on `T`; take a function parameter |
| Bounded generic (0.5) | `fn max_of<T: Ord>(xs: List<T>, init: T) -> T` | `Eq`: `==`/`!=`, `Ord`: `<`.. (Int, Dur, Str), `Show`: `str`/`print`; no other bounds |
| Generic type | `struct Ranked<T> { item: T, score: Int }`, `enum Either<L, R> { .. }` | write the arguments: `Ranked<Str>`; no secrets or functions inside |
| Explicit type arguments | `map<Int, Str>(xs, f)` | usually inferred |
| Closure | `\|x\| x + 1`, `\|a: Int\| -> Int { a * 2 }`, `\|\| 42` | captures by value, read-only |
| Pure function type | `fn(Int) -> Int` | the closure may not call tools |
| Effectful function type | `task(Str) -> Result<Str, Str> requires(tool.fetch)` | callers need `requires tool.fetch` |
| Nested budget | `budget(max_tokens: 50_000) { .. }` | yields `Result<T, BudgetError>`; only narrows |
| Budget keys | `timeout`, `max_steps`, `max_tool_calls`, `max_retries`, `max_tokens`, `max_cost_micros`, `max_alloc_bytes` | cost is integer micro-units; alloc is cumulative bytes (0.5) |

Diagnostics of these features carry the codes `generic`, `closure`, `effect`
and `budget` in `zal check --json`, and end in the fix (also in `hint`).
