# ZAL cheat sheet for agents

Write ZAL that passes `zal check` on the first try. Target: stage-0 compiler (`target/release/zal`).
`SPEC.md` is the authority. Complete programs below are files in `docs/agents-examples/`;
each one passes `zal check`. Blocks marked `fragment` are not standalone.

## 1. File skeleton

```text
fragment: first lines of a file
module agents.research_step        // required, first line
import "lib/tracker.zal" as tracker // optional: a module with its own namespace
```

- Imports come right after `module`. Prefer `import "path.zal" as name`: the path is relative to the importing file (then `--root`, `./zal-src`, `$ZAL_PATH`); members are `name.f(...)`, `name.Type`, `name.Enum.Variant`. Section 14.
- `import a.b` (legacy) loads `a/b.zal` from the import roots into one shared namespace; the file must declare `module a.b`.
- Within one module (and across legacy imports) a name may be declared only once. Comments are `//`.

Complete: `01_skeleton.zal`.

## 2. Types

| Type | Literals and notes |
|---|---|
| `Int` | `42`, `10_000`; 64-bit; `%`, `/` trap on zero |
| `Bool` | `true`, `false`; `&&` `\|\|` `!` |
| `Str` | `"a\n"`; concatenate with `+`; `len(s)`; `str(x)` converts |
| `Unit` | `()`; a missing return type means `Unit` |
| `Dur` | `250ms`, `5s`, `2min`, `1h`; `+ -`, comparison |
| `List<T>` | `[1, 2]`, `[]`; value semantics |
| `Map<T>` | keys are `Str`; `map_new()` |
| `Option<T>` | `Some(x)`, `None` |
| `Result<T, E>` | `Ok(x)`, `Err(e)` |
| `(A, B)` | tuple; `t.0`; `let (a, b) = t` |
| `Task<T>` | from `spawn`; do not name a record `Task` |
| `Secret<T>` | from `extern secret` only; opaque (section 10) |
| record | `type Node = { id: Str, n: Int }`; `Node { id: "a", n: 1 }`; `node.id` |
| enum | `enum Mode { Fast, Safe(Int) }`; `Mode.Fast`, `Mode.Safe(3)` |

- Signatures are explicit. Empty `[]`, `map_new()`, `None` need context (`let mut m: Map<Int> = map_new()`).
- Bindings are immutable unless `let mut`. Reassign with `x = expr`, no `let`.

## 3. Declaring tools

```text
fragment
extern tool read_file(path: Str) -> Result<Str, Str> readonly
extern tool write_file(path: Str, body: Str) -> Result<Unit, Str>
```

- The kind is one of `tool net file secret worker deploy`. Calls need the effect `tool.read_file`.
- `extern secret name() -> Secret<Str>` must return a `Secret` (section 10).
- A tool's own failures are `Err` values of the declared `Result`. Infrastructure failure traps the run.
- `readonly` promises no side effects. Only then can the compiler run calls concurrently (section 8).
- Never call an extern from `fn`. Call it from a `task` or `workflow`.

Complete: `02_tools.zal`.

## 4. fn, task, workflow

| Kind | `requires` | Calls tools | `budget` |
|---|---|---|---|
| `fn` | forbidden | no | no |
| `task` | yes | yes | no |
| `workflow` | yes | yes | yes (entry point) |
| `test "name"` | optional | not callable | no |

```text
fragment
task copy_one(src: Str, dst: Str) -> Result<Int, Str>
    requires tool.read_file, tool.write_file
{
    let body = read_file(src)?
    write_file(dst, body)?
    Ok(len(body))
}
```

```text
fragment
workflow copy_all(a: Str, b: Str) -> Result<Int, Str>
    requires tool.read_file, tool.write_file
    budget { timeout: 2min, max_parallel: 2, max_tool_calls: 10 }
{
    let n1 = copy_one(a, "out/" + a)?
    Ok(n1)
}
```

- Effects are checked transitively: a caller must list every effect of every task it calls.
- `requires tool.*` covers every `tool` effect. Prefer explicit lists.
- `budget` keys: `timeout`, `max_parallel`, `max_tool_calls`; literal values only. `test` blocks run under `zal test` only.

Complete: `02_tools.zal`.

## 5. Error handling

- `e?` on `Result<T, E>`: yields `T`, or returns `Err(e)`. The enclosing fn must return `Result<_, E>` with the same `E`.
- `e?` on `Option<T>`: yields `T`, or returns `None`.
- `ensure cond, err`: returns `Err(err)` when `cond` is false.
- `assert cond, msg`: traps. Use in tests.
- `match` must be exhaustive for `Bool`, `Option`, `Result` and enums. Use `_ =>` otherwise.
- Patterns are one level deep: `Some(x)`, `Err(_)`, `Mode.Safe(n)`. Nested `Some(Ok(x))` is rejected; match twice.

```text
fragment
fn fetch_size(url: Str) -> Result<Int, Str> {
    let body = fetch(url)?
    ensure len(body) > 0, "empty body"
    Ok(len(body))
}

let size = match fetch_size(u) {
    Ok(n) => n
    Err(e) => 0
}
```

Complete: `01_skeleton.zal`.

## 6. Lists and maps

```text
fragment
let mut xs: List<Int> = []
xs = push(xs, 1)                  // push returns a new list: assign it
let first = xs[0]                 // traps when out of range
let maybe = get(xs, 0)            // Option<Int>
for x in xs { total = total + x }

let mut m: Map<Int> = map_new()
m = map_set(m, "k", 1)
let n = match map_get(m, "k") {   // map_get returns Option: always match it
    Some(v) => v
    None => 0
}
```

- Also: `len`, `set(xs, i, v)`, `remove(xs, i)`, `range(n)` (`0..n-1`), `map_has`, `map_keys`.
- Write `xs = set(xs, i, v)`; `xs[i] = v` is not valid syntax.

Complete: `03_collections.zal`.

## 7. Concurrency

| Construct | Type | Use |
|---|---|---|
| `parallel { a, b }` | `(A, B)` | run all, wait for all |
| `race { a, b }` | `T` | first finished wins, others cancelled |
| `timeout(5s) { body }` | `Option<T>` | `None` if the body is too slow |
| `retry(3, backoff: 250ms) { body }` | `Result<T, E>` | body must be a `Result`; re-run on `Err` |
| `spawn e` / `await t` | `Task<T>` / `T` | start now, collect later |
| `await_any(ts)` | `(Int, T)` | index and value of the first finished task |
| `cancel(t)`, `sleep(d)`, `join(ts)` | | cancel; wait; wait for a list of tasks |

- Blocks in `parallel`, `race`, `timeout`, `retry` and `spawn` capture outer variables read-only. Assigning to them is an error.
- `return` and `?` inside those blocks leave the block, not the function. That is how `retry` re-runs a failing step.
- Child tasks not awaited are cancelled when their parent finishes.

```text
fragment
let (x, y) = parallel {
    fetch(a)
    fetch(b)
}
let t1 = spawn fetch(a)
let r1 = await t1
let (k, first) = await_any(tasks)  // tasks: List<Task<Result<Str, Str>>>
```

Complete: `04_concurrency.zal`.

## 8. Automatic parallelization of readonly calls

Write sequentially. ZAL runs independent `readonly` calls concurrently.

- A run of consecutive `let x = ro(..)` or `let x = ro(..)?` whose arguments do not use a name bound earlier in the run.
- `for v in xs { acc = push(acc, ro(..)) }` (also with `?`) when the call does not use `acc`.
- Results, order and `?` semantics do not change. Non-`readonly` calls are never reordered.
- Caveat: if an earlier call fails, later calls of the same run may already have started. They count towards `max_tool_calls`.

Complete: `05_readonly_fanout.zal`.

## 9. Durable workflows: checkpoint

Wrap every side effect of a long workflow in `checkpoint "step" { ... }`. Run it with
`zal run ... --run-id <id> --journal <dir>`; after a crash the same command resumes and
replays finished steps instead of calling their tools again.

```text
fragment
let a = checkpoint "build" { build(repo) }?       // type of the body: Result<Artifact, Str>
for r in regions {
    let url = checkpoint "deploy" { deploy(a, r) }? // keys deploy#0, deploy#1, ...
    urls = push(urls, url)
}
```

- The body is its own block like `retry`: outer variables are read-only, `return`/`?` leave the body.
- Outside checkpoints of such a workflow, these are compile errors: tool calls, `now_ms()`, `sleep`, `race`, `timeout`, `await_any`. Move them into a checkpoint. `extern secret` calls are fine anywhere.
- A checkpoint may not return a `Secret` or a `Task`. Not allowed in `fn`.
- Names: letters, digits, `_ - .` (no spaces, no `#`).

Complete: `07_durable.zal`.

## 10. Secrets

```text
fragment
extern secret api_key() -> Secret<Str>
extern tool call_api(key: Secret<Str>, body: Str) -> Result<Str, Str>
...
    requires secret.api_key, tool.call_api
{
    let key = api_key()
    call_api(key, body)
}
```

- Pass a secret only to parameters declared `Secret<T>` (tools, tasks, `fn`s).
- Never `str(key)`, `"Bearer " + key`, `print(key)`, `key == x`. Let the tool build the header.
- A workflow cannot take or return a secret; records and enums cannot hold one.

Complete: `08_secret.zal`.

## 11. Common mistakes

Messages are copied from `zal check` output, the wording of `compiler/src/check.rs` and `tests/golden/errors/*.zal`. The `file:line:` prefix is omitted.

| Compiler says | Cause | Fix |
|---|---|---|
| `calling `build` needs capability `tool.build`; add `requires tool.build` to `w`` | caller lacks the effect | add it to `requires` |
| `calling `inner` needs capability `tool.deploy`; add `requires tool.deploy` to `outer`` | callee's effect is not transitively declared | add the callee's effect to the caller |
| `calling `build` needs capability `tool.build`; `fn f` is pure; only a `task` or `workflow` may use effects` | tool call inside `fn` | make it a `task` |
| `` `fn f` is pure and cannot declare `requires`; make it a `task` `` | `requires` on `fn` | make it a `task` |
| `cannot assign to `x`; declare it with `let mut`` | reassigning an immutable binding | `let mut x = ...` |
| `cannot assign to `n` (variables captured by a concurrent block are read-only copies)` | assigning a captured variable in `parallel`/`spawn`/etc. | return the value from the block |
| `` `break`/`continue` outside a loop (loops do not cross concurrent blocks) `` | `break` in a block | move the loop inside the block |
| `only a `workflow` can declare a budget` | `budget` on `task` | move it to a `workflow` |
| `unknown effect kind in `requires proxmox.root`` | kind not in the list in section 3 | use a valid kind |
| `match on `Color` is not exhaustive; add the missing cases or `_ =>`` | missing arm | add the arm or `_ =>` |
| `return value of `f`: expected `Int`, found `Str`` | type mismatch | fix the value or signature |
| `` `?` needs the enclosing function to return Result with the same error type: expected `Int`, found `Str` `` | `?` into a different `E` | change `E` or map the error |
| `` a `retry` body must produce a Result: expected `Result<?1, ?2>`, found `Int` `` | `retry` body is not a `Result` | return a `Result` from the body |
| `operands: expected `Option<Int>`, found `Int`` | `map_get` used as a value | `match` the `Option` |
| `` `List<Int>` has no fields `` | `xs.len` | use `len(xs)` |
| `record `A` has no field `z`` | typo or wrong record | fix the field name |
| `let binding: expected `Int`, found `Str`` | annotation mismatch | fix the annotation or value |
| `return value of `f`: expected `Int`, found `Unit`` | `if` without `else` used as the value (type `Unit`) | add `else` |
| `expected `)`, found `(`` | nested pattern `Some(Ok(x))` | match twice |
| `expected an expression, found `=`` | `xs[0] = 3` | `xs = set(xs, 0, 3)` |
| `expected an expression, found keyword `mut`` | `mut x = 1` | `let mut x = 1` |
| *(no error)* | `push(xs, 1)` without assignment: the list is discarded | `xs = push(xs, 1)` |
| `` call of `deploy` in durable `w` is not replay-safe: it would run again on resume; move it into a `checkpoint` block `` | tool call outside a checkpoint in a workflow that has checkpoints | `checkpoint "deploy" { deploy(x) }` |
| `` `now_ms()` in durable `w` is not replay-safe: it returns a different value on resume; ... `` | time read outside a checkpoint | `let t = checkpoint "start" { now_ms() }` |
| `` `str` would reveal a secret (`Secret<Str>`): ... `` | converting a secret to text | pass it to a `Secret<Str>` parameter |
| `` `+` cannot use a secret (`Secret<Str>`): ... `` | `"Bearer " + key` | let the tool add the prefix |
| `` argument 1 of `post` expects `Str`, found `Secret<Str>`: a secret can only be passed to a parameter declared `Secret<T>` `` | secret into a plain parameter | declare the parameter `Secret<Str>` |
| `` checkpoint `k` cannot return a secret (`Secret<Str>`): ... `` | secret as a checkpoint result | fetch the secret after the checkpoint |

| `` `clean` is private to module `names` ("lib/names.zal") `` | the member is not `pub` | call a `pub` member, or add `pub` in that file |
| `` module `math` ("math.zal") has no `ad` `` | typo in `alias.member` | use the name from the hint |
| `` module `lib/x.zal` not found (looked in ...) `` | wrong import path | the path is relative to the importing file |
| `import cycle: main.zal -> a.zal -> b.zal -> a.zal` | two modules import each other | move the shared part into a third module |
| `` `helper` is imported from "util.zal" and also declared in this module `` | name in `{ }` collides with a local declaration | drop it from `{ }` and use `util.helper` |
| `` `math` is the alias of an import and cannot name a variable `` | `let math = ...` with `import ... as math` | rename the variable |

## 12. Pre-submit checklist

1. `module` is the first line, imports follow directly.
2. Every tool and task called is in `requires` (transitively).
3. No `requires`, tool call or `budget { }` clause in `fn`.
4. Reassigned variables are `let mut`. No `xs[i] = v`.
5. `?` only inside functions returning `Result` with the same `E`.
6. Every `match` is exhaustive. Every `map_get`/`get` result is matched.
7. With checkpoints: every tool call of the workflow sits inside a checkpoint.
8. Secrets only flow into `Secret<T>` parameters.
9. Members used from another module are `pub` there; call them as `alias.name`.
10. Closures that call tools are passed where the type says
    `task(..) -> T requires(tool.x)`; a `fn(..)` closure is pure.
11. Generic code never uses `+`, `==`, `str` or `match` on a type parameter;
    take a function parameter for that.
12. Inner `budget(..)` limits are at most the outer ones; match the
    `Result<T, BudgetError>`.
13. Run `zal check file.zal` (or keep `zal lsp` running in the editor).

## 13. Worked example

A research step: three readonly reads, a readonly grep, a summary through a tool. Each tool is declared, the workflow lists them in `requires`, and the budget bounds the run. The three reads are written one after another and run concurrently (section 8).

```zal
module agents.research_step

// A small research step: read three sources, grep them, summarise via a tool.
type Summary = { text: Str, sources: Int }

extern tool read_file(path: Str) -> Result<Str, Str> readonly
extern tool grep(pattern: Str, text: Str) -> Result<Str, Str> readonly
extern tool summarise(text: Str) -> Result<Str, Str>

workflow research_step(a: Str, b: Str, c: Str, pattern: Str) -> Result<Summary, Str>
    requires tool.read_file, tool.grep, tool.summarise
    budget { timeout: 5min, max_parallel: 4, max_tool_calls: 20 }
{
    // The three reads are independent and readonly: ZAL runs them concurrently.
    let fa = read_file(a)?
    let fb = read_file(b)?
    let fc = read_file(c)?
    let hits = grep(pattern, fa + "\n" + fb + "\n" + fc)?
    ensure len(hits) > 0, "no matches for " + pattern
    let text = summarise(hits)?
    Ok(Summary { text: text, sources: 3 })
}
```

File: `docs/agents-examples/06_research_step.zal` (`zal check` passes).

> Since 2026-11-08: `return`, `break` and `continue` may stand directly as a
> `match` arm (`Err(e) => return Err(e),`); wrapping them in `{ }` is no longer needed.

## 14. Modules: path imports and `pub`

```text
fragment: lib/tracker.zal
module lib.tracker
pub type Ticket = { id: Str, title: Str }
pub extern tool create_issue(title: Str) -> Result<Str, Str>
fn label(title: Str) -> Str { "[agent] " + title }     // private
pub task open(title: Str) -> Result<Ticket, Str> requires tool.create_issue { ... }
```

```text
fragment: main.zal
module agents.modules
import "lib/tracker.zal" as tracker { open }   // `open` also unqualified
fn label(t: tracker.Ticket) -> Str { t.id }     // no clash with tracker's label
workflow w(t: Str) -> Result<Str, Str> requires tool.create_issue {
    let a = open(t)?                             // selective import
    let b = tracker.open(t)?                     // qualified
    Ok(label(a) + b.id)
}
```

- Only `pub` declarations are visible outside their file: `pub fn/task/workflow/type/struct/enum/extern`.
- Qualified forms: `alias.f(x)`, `alias.Type`, `alias.Type { a: 1 }`, `alias.Enum.Variant`, and the same in patterns.
- The caller still needs the effects of everything it calls: `requires tool.create_issue` names the host effect, not the module.
- An extern may be declared in several modules with the identical signature; it is one host tool.
- No cycles between modules; no variable may be called like an alias.

Complete: `09_modules/main.zal` with `09_modules/lib/tracker.zal`.

## 15. Generics and closures (0.4)

```zal
fn map<T, U>(xs: List<T>, f: fn(T) -> U) -> List<U> {
    let mut out: List<U> = []
    for x in xs {
        out = push(out, f(x))
    }
    out
}

struct Ranked<T> { item: T, score: Int }
enum Either<L, R> { Left(L), Right(R) }

fn lengths(words: List<Str>) -> List<Int> { map(words, |w| len(w)) }
fn as_text(xs: List<Int>) -> List<Str> { map<Int, Str>(xs, |x| str(x)) }
fn make_adder(n: Int) -> fn(Int) -> Int { |x| x + n }
```

- Type parameters go after the name: `fn f<T>`, `task t<T>`, `struct S<T>`,
  `type R<T> = { .. }`, `enum E<T>`. Write generic types with their arguments
  (`Ranked<Str>`, `lib.Box<Int>`); type arguments of calls are inferred, or
  explicit: `map<Int, Str>(..)`.
- Inside generic code a value of type `T` can be stored, passed, returned and
  put in lists, but not added, compared, matched, printed or converted with
  `str` (it may be a secret). Take a function parameter: `show: fn(T) -> Str`,
  `same: fn(T, T) -> Bool`.
- Closures: `|x| x + 1`, `|a: Int, b: Int| -> Int { a + b }`, `|| 42`. They
  capture variables by value when created; assigning to a captured variable
  is an error (return the new value instead). A declared `fn`/`task` is a
  value too: `map(xs, double)`, `lib.twice`. Call values like functions:
  `f(x)`, `make_adder(1)(2)`.
- Function types: `fn(A) -> R` is pure; `task(A) -> R requires(tool.fetch)`
  may call `fetch`. A closure gets parameter types and effects from where it
  is passed (parameter, annotated `let`, return type); without that it is
  pure. Calling a `task(..)` value needs its effects in your `requires`.
- Not allowed: `str`/`print`/`==` on function values, function values in
  record fields, enum payloads, extern or workflow signatures and checkpoint
  results, `Secret` or function values inside generic record/enum instances
  (`Box<Secret<Str>>`), `checkpoint` inside a closure.
- Unannotated closure parameters need context: `let f = |x| x * 2` works
  (`*` fixes `Int`), `let g = |h| h(1)` does not (annotate `h: fn(Int) -> Int`).

Files: `docs/agents-examples/10_generics_closures.zal`.

## 16. Nested budgets: tokens, cost, steps (0.4)

```zal
workflow article(topic: Str) -> Result<Str, Str>
    requires tool.llm
    budget { timeout: 10min, max_tokens: 200_000, max_cost_micros: 5_000_000 }
{
    let attempt = budget(max_tokens: 50_000, max_cost_micros: 1_000_000) { draft(topic) }
    match attempt {
        Ok(text) => text,
        Err(e) => match e {
            BudgetError.Tokens => Err("draft needed too many tokens"),
            _ => Err("draft stopped by its budget"),
        },
    }
}
```

- `budget(k: v, ..) { body }` returns `Result<T, BudgetError>`; `BudgetError`
  is `Timeout | Steps | ToolCalls | Retries | Tokens | Cost | Memory`. The body is its
  own scope like a `checkpoint` body (`return` and `?` leave the body).
- Keys: `timeout` (duration), `max_steps` (calls + started tasks + loop iterations),
  `max_tool_calls`, `max_retries` (repeated `retry` attempts), `max_tokens`,
  `max_cost_micros` (integer, 1 USD = 1_000_000), `max_alloc_bytes` (0.5:
  bytes of strings, list elements and map entries created in the scope,
  charged before allocating). `max_parallel` on a workflow and (0.5) on
  nested scopes. The workflow `budget { }` accepts the new keys too; crossing one
  there stops the run.
- An inner budget can only narrow: usage counts against every enclosing
  scope. A literal above an enclosing literal is a compile error; so are 0
  and negative values.
- Tokens and cost come from the host (`"usage":{"tokens":..,"cost_micros":..}`
  with each result). Checkpoints remember their usage, so after a crash and
  resume the budget still counts what the replayed steps spent.
- In durable workflows `budget(timeout: ..)` must sit inside a checkpoint
  (like `timeout`); the other limits are fine anywhere.

Files: `docs/agents-examples/11_nested_budget.zal`.
