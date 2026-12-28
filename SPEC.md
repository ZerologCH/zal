# ZAL Language Specification — v0.5 (stage-0)

Status: implemented by the stage-0 compiler in `compiler/` and the VM in `vm/`.
Everything in this document is covered by the test suite (`cargo test`) unless
marked *reserved*. Nothing here describes features that do not exist yet.

## 1. Source files and modules

A source file has the extension `.zal`, is UTF-8, and starts with a module
header, followed by its imports:

```zal
module app.release
import "lib/http.zal" as http          // own namespace: http.get(..), http.Response
import "lib/util.zal" { slugify }      // alias `util`, plus `slugify` unqualified
import scheduler.dag                   // legacy form: shared namespace
```

**Path imports (0.3).** `import "<path>" [as <alias>] [{ name, ... }]` loads
`<path>` (`.zal` is appended when missing) relative to the importing file;
when it is not there, the import roots are tried in order: `--root`, the entry
file's directory, `./zal-src`, then every directory of `$ZAL_PATH`. Absolute
paths are used as they are. The module keeps its **own namespace**:

- its public members are reached through the alias: `http.get(url)`,
  `http.Response`, `http.Status.Ok`, `http.Response { .. }`, and in patterns
  `http.Status.Ok`;
- names listed in `{ }` are also visible unqualified;
- without `as`, the alias is the file name without `.zal` (`util` above);
- an alias cannot be used as a variable or parameter name, and two imports
  cannot share an alias.

**Visibility.** Only declarations marked `pub` (`pub fn`, `pub task`,
`pub workflow`, `pub type`, `pub struct`, `pub enum`, `pub extern`) can be
reached from another module; everything else is private to its file. Accessing
a private or missing member is a compile error naming the module, with a fix
hint. Two modules may declare the same name (`helper`, `Config`) without
conflict. A name listed in `{ }` must not also be declared in the importing
module or be imported from a second module.

**Re-exports (0.5).** `pub import "<path>" [as <alias>] { name, ... }` also
makes the listed names public members of the importing module, so a facade
module can collect an API: after `pub import "core/math.zal" { double, Point }`
in `api.zal`, importers write `api.double(..)`, `api.Point { .. }` or
`import "api.zal" { double }`. A re-exported member is the original
declaration (same IR name, no wrapper); chains of re-exports resolve. A
re-export lists its names (there is no glob form), only path imports can be
re-exported, and a private name cannot be passed on.

**Externs across modules.** An extern names a host operation; its host name
and effect (`tool.build`) do not depend on the module. Several modules may
declare the same host extern if the declarations agree exactly; they then
refer to one host operation. Diverging declarations are an error.

**Import cycles** are compile errors that print the chain of files
(`import cycle: main.zal -> a.zal -> b.zal -> a.zal`).

**Legacy imports.** `import a.b.c` loads `a/b/c.zal` from the first import
root that has it; the file must declare `module a.b.c`. All top-level names of
the entry module and of every module loaded this way share one global
namespace (declaring a name twice is an error) and `pub` has no effect there;
0.1/0.2 programs keep compiling unchanged. Cycles consisting only of legacy
imports remain allowed.

The resolution of modules is the same in `zal check`, `zal build`, `zal run`
(VM and machine-code backends), `zal ir` and `zal lsp`. Implementation note:
declarations of path-imported modules are renamed to `<module>__<name>` in the
IR (externs keep their host names); diagnostics use source names.

Comments start with `//` and run to the end of the line.

## 2. Lexical structure

- Identifiers: letter or `_`, then letters, digits, `_`.
- Integers: decimal, `_` allowed as separator (`10_000`). 64-bit signed.
- Durations: an integer immediately followed by `ms`, `s`, `min` or `h` (`250ms`, `30min`).
- Strings: `"..."` with escapes `\n \t \" \\`.
- Keywords: `module import type enum fn task workflow extern requires budget let mut
  if else while for in return match parallel race timeout retry spawn await ensure
  true false assert break continue`. `test` is contextual (only before a string at
  the top level), so a tool may be called `test`. `checkpoint` is contextual too
  (only directly before a string, §11); `checkpoint(...)` stays an ordinary call.
  `pub` (before a declaration), `struct` (before `Name {`) and `as` (in an
  import) are contextual as well and stay usable as names.

Newlines are not tokens, but a call `f(...)`, an index `x[...]` and a binary `-`
do not continue across a line break. `a\n(b)` is two statements.

## 3. Grammar (EBNF)

```ebnf
file      = "module" dotted { import } { item } ;
import    = "import" dotted                                   (* legacy, shared namespace *)
          | [ "pub" ] "import" STRING [ "as" IDENT ] [ "{" IDENT { "," IDENT } "}" ] ;
item      = [ "pub" ] ( record | enum | extern | func ) | test ;
tparams    = "<" IDENT { "," IDENT } ">" ;                    (* 0.4, §13: records and enums *)
fn_tparams = "<" tparam { "," tparam } ">" ;                  (* 0.5, §13: functions *)
tparam     = IDENT [ ":" bound { "+" bound } ] ;
bound      = "Eq" | "Ord" | "Show" ;
record    = "type" IDENT [ tparams ] "=" "{" [ field { "," field } [","] ] "}"
          | "struct" IDENT [ tparams ] "{" [ field { "," field } [","] ] "}" ;
field     = IDENT ":" type ;
enum      = "enum" IDENT [ tparams ] "{" [ variant { "," variant } [","] ] "}" ;
variant   = IDENT [ "(" type ")" ] ;
extern    = "extern" KIND IDENT params "->" type ;          (* KIND: tool net file secret worker deploy *)
func      = ("fn" | "task" | "workflow") IDENT [ fn_tparams ] params [ "->" type ] { clause } block ;
test      = "test" STRING { clause } block ;
clause    = "requires" effect { "," effect }
          | "budget" "{" [ IDENT ":" expr { "," IDENT ":" expr } ] "}" ;
effect    = KIND "." ( IDENT | "*" ) ;
params    = "(" [ IDENT ":" type { "," IDENT ":" type } ] ")" ;
type      = [ ALIAS "." ] IDENT [ "<" type { "," type } ">" ] | "(" [ type { "," type } ] ")"
          | "fn" "(" [ type { "," type } ] ")" [ "->" type ]                  (* pure function type *)
          | "task" "(" [ type { "," type } ] ")" [ "->" type ]
            [ "requires" "(" effect { "," effect } ")" ] ;                   (* effectful function type *)

block     = "{" { stmt } [ expr ] "}" ;
stmt      = "let" ["mut"] ( IDENT | "(" IDENT { "," IDENT } ")" ) [ ":" type ] "=" expr
          | IDENT "=" expr
          | "return" [ expr ]
          | "while" expr block
          | "for" IDENT "in" expr block
          | "ensure" expr "," expr
          | "assert" expr [ "," expr ]
          | "break" | "continue"
          | expr ;
expr      = binary ;                                        (* precedence below *)
unary     = ( "-" | "!" | "await" | "spawn" ) unary | postfix ;
postfix   = primary { "?" | "." IDENT | "." INT | "[" expr "]" | "(" args ")" } ;  (* call of a function value *)
primary   = INT | DUR | STRING | "true" | "false" | "(" ")" | "(" expr ")"
          | "(" expr "," expr { "," expr } ")" | "[" [ expr { "," expr } ] "]"
          | block | if | match
          | "parallel" "{" expr { [","] expr } "}"
          | "race" "{" expr { [","] expr } "}"
          | "timeout" "(" expr ")" block
          | "retry" "(" expr [ "," "backoff" ":" expr ] ")" block
          | "checkpoint" STRING block                       (* §11 *)
          | "budget" "(" IDENT ":" expr { "," IDENT ":" expr } ")" block   (* §8.1 *)
          | closure
          | path [ "<" type { "," type } ">" ] [ "(" args ")" ]
          | [ ALIAS "." ] UPPER_IDENT "{" fieldinit { "," fieldinit } "}" ;
closure   = ( "||" | "|" [ IDENT [ ":" type ] { "," IDENT [ ":" type ] } ] "|" )
            ( expr | "->" type block ) ;                    (* §13 *)
path      = [ ALIAS "." ] IDENT { "." IDENT } ;                (* ALIAS: an import alias *)
if        = "if" expr block [ "else" ( if | block ) ] ;
match     = "match" expr "{" { pattern "=>" expr [","] } "}" ;
pattern   = "_" | IDENT | INT | "-" INT | STRING | "true" | "false"
          | [ ALIAS "." ] UPPER_PATH [ "(" IDENT ")" ] ;
```

Binary precedence, lowest first: `||`, `&&`, `== !=`, `< <= > >=`, `+ -`, `* / %`.
All are left-associative. In the head of `if`, `while`, `for` and `match`,
`Name {` starts the body, not a record literal; wrap the literal in parentheses.
Expressions, blocks, types and patterns nest at most 512 levels deep; deeper
nesting is a compile error.

## 4. Types

| Type | Values |
|---|---|
| `Int` | 64-bit signed; overflow and division by zero trap |
| `Bool`, `Str`, `Unit` | `Unit` is written `()` |
| `Dur` | milliseconds; `+ -` and comparison |
| `List<T>`, `Map<T>` | value semantics; `Map` keys are `Str`, iteration is key order |
| `Option<T>` | `Some(x)`, `None` |
| `Result<T, E>` | `Ok(x)`, `Err(e)` |
| `(A, B, ...)` | tuples, `.0`, `.1`, destructured by `let (a, b) = ...` |
| `Task<T>` | handle of a concurrently running computation |
| `Secret<T>` | opaque secret value (§12); `T` may not contain `Secret` or `Task` |
| records, enums | nominal; declared with `type` and `enum`, optionally generic (`Box<T>`, §13) |
| `fn(A, B) -> R` | pure function value (closure or function reference, §13) |
| `task(A) -> R requires(e, ..)` | function value that may use the listed effects |
| `BudgetError` | built-in enum of programs with `budget(..)` scopes: `Timeout`, `Steps`, `ToolCalls`, `Retries`, `Tokens`, `Cost`, `Memory` (0.5) |

Type inference is local (unification). Function signatures are explicit; a
missing return type means `Unit`. Empty containers and `None` take their type
from context; where nothing constrains them, annotate (`let m: Map<Int> = map_new()`).

All values are immutable. `List`, `Map` and records are shared copy-on-write;
`x = push(x, v)` (also `set`, `remove`, `map_set`) updates in place when `x`
holds the only reference, which the compiler arranges by moving `x` into the call.

## 5. Functions and effects

There are three callable kinds and tests:

- `fn` is **pure**: it may not declare `requires` and may not call anything that
  has effects. It may call `print` (debug output).
- `task` is a unit of work that may have effects.
- `workflow` is an entry point; it may additionally declare a `budget`.
- `test "name" { ... }` is run by `zal test` and cannot be called.

An `extern KIND name(...) -> T` declares a host operation with the effect
`KIND.name`. Every function declares the effects it may use with `requires`.
The checker enforces, statically and transitively:

1. calling an extern needs its effect in the caller's `requires`;
2. calling a task/workflow needs all of the callee's declared effects;
3. `KIND.*` covers every effect of that kind.

Static effects are a *request*, never a grant. See §9.

An `extern secret` must return `Secret<T>` (or an `Option`/`Result` of it), so
a secret is opaque from the moment it enters the run (§12).

## 6. Statements and expressions

- Blocks are expressions; their value is the trailing expression or `()`.
- `if` without `else` has type `Unit`. Branches that `return`, `break` or
  `continue` have the bottom type and unify with anything.
- `match` must be exhaustive for `Bool`, `Option`, `Result` and enums; `Int`
  and `Str` matches need `_` or a binding. Arms after a catch-all are rejected.
  Variant payloads are bound as `Some(x)`, `Color.Rgb(v)`, or ignored with `(_)`.
- `e?` on `Result<T, E>` yields `T` or returns `Err(e)` from the enclosing
  function, which must return `Result<_, E>`. On `Option<T>` it returns `None`.
- `ensure cond, err` returns `Err(err)` when `cond` is false.
- `assert cond, msg` traps the run (tests, invariants).
- `for x in list` iterates a `List`. `range(n)` produces `[0, ..., n-1]`.

## 7. Concurrency

ZAL uses structured, cooperative concurrency on fibers.

| Construct | Type | Meaning |
|---|---|---|
| `parallel { a, b, c }` | `(A, B, C)` | run all branches concurrently, wait for all |
| `race { a, b }` | `T` | first finished branch wins; the others are cancelled |
| `timeout(d) { body }` | `Option<T>` | `Some(v)` if `body` finishes within `d`, else cancel and `None` |
| `retry(n [, backoff: d]) { body }` | `Result<T, E>` | run `body` up to `n` times until `Ok`, sleeping `d` between attempts |
| `spawn e` | `Task<T>` | start `e` concurrently |
| `await t` | `T` | wait for a task |
| `join(ts)` | `List<T>` | wait for all tasks in a list |
| `await_any(ts)` | `(Int, T)` | index and value of a finished task (cancelled tasks are skipped) |
| `cancel(t)` | `Unit` | cancel a task and everything it started |
| `sleep(d)` | `Unit` | suspend for `d` |

Rules:

1. **Isolation.** Each branch of `parallel`/`race`, the body of `timeout`/`retry`
   and the operand of `spawn` is compiled as its own function. Outer variables
   are captured *by value* and are read-only inside; assigning to one is a
   compile error. ZAL fibers therefore never share mutable state.
2. **Own scope.** `return` and `?` inside such a block leave the block, not the
   enclosing function. This is what makes `retry(3) { build(x)? ... }` retry on
   any failing step.
3. **Structured lifetime.** When a task finishes, every child it started and did
   not await is cancelled. Cancelling a task cancels its children and cancels
   its in-flight host call.
4. Awaiting a cancelled task traps. Fibers are preempted every 4096 operations,
   so a busy loop cannot starve siblings.

### 7.1 Automatic parallelization of read-only calls

An extern declared `readonly` promises no observable side effects:

```zal
extern tool read_file(path: Str) -> Result<Str, Str> readonly
```

The compiler then runs independent read-only calls concurrently, even when
the program is written sequentially:

- a run of consecutive `let x = ro(..)` / `let x = ro(..)?` statements whose
  arguments do not use a name bound earlier in the run;
- `for v in xs { acc = push(acc, ro(..)) }` (also with `?`) when the call
  does not use `acc`.

Results, their order and `?` semantics are unchanged. Difference to strictly
sequential execution: when an earlier call fails, later calls of the same run
may already have started (they are cancelled); they count towards
`max_tool_calls`. Calls that are not `readonly` are never reordered.

## 8. Budgets

```zal
workflow w() requires tool.build budget { timeout: 30min, max_parallel: 8, max_tool_calls: 200 } { ... }
```

Budgets are literal and apply to the run whose entry is the workflow:

- `timeout` aborts the run when the wall-clock deadline passes.
- `max_parallel` bounds concurrent in-flight host calls. Further calls wait
  (backpressure) instead of failing.
- `max_tool_calls` aborts the run on the first call over the limit.

Since 0.4 a workflow budget may also limit `max_steps`, `max_retries`,
`max_tokens` and `max_cost_micros` (below); crossing one traps the run like
`max_tool_calls`. A broker's caps (`"caps": {"max_tokens": ..}` in a policy)
are ceilings for every key in the VM and Cranelift/x64 backends (the frozen
`zal native` reference backend enforces only `timeout_ms`, `max_parallel` and
`max_tool_calls`). Under a cap on `max_retries` the VM refuses a
program with `retry` blocks that does not name `max_retries` itself, because
nothing would count them (SECURITY.md, "Known limits"). Budgets of nested workflows called from another
workflow are not enforced (*reserved*: use a `budget(..)` scope instead).

### 8.1 Nested budget scopes (0.4)

```zal
let r = budget(max_tokens: 20_000, max_cost_micros: 500_000, timeout: 2min) {
    summarise(docs)?
}
match r {
    Ok(summary) => publish(summary),
    Err(e) => fallback(e),        // e: BudgetError
}
```

`budget(limits) { body }` has the type `Result<T, BudgetError>` where `T` is
the body's type. The body is compiled like a `checkpoint` body (§7 rules 1–2:
own function, captures read-only, `return`/`?` leave the body) and runs as its
own fiber in a new budget scope. Keys (each a positive literal):

| Key | Counts | Unit |
|---|---|---|
| `timeout` | wall time of the scope | duration |
| `max_steps` | calls, started tasks (since 0.4.2) and taken backward jumps (loop iterations) of every fiber in the scope | steps |
| `max_tool_calls` | extern calls started in the scope | calls |
| `max_retries` | repeated `retry` attempts (the first attempt is not a retry) | attempts |
| `max_tokens` | tokens the host reports for calls made in the scope | tokens |
| `max_cost_micros` | cost the host reports, as an integer (1 USD = 1_000_000) | micro-units |
| `max_alloc_bytes` | bytes allocated by data-sized operations in the scope (0.5, below) | bytes |

`max_parallel` is allowed on a workflow and (since 0.5) on nested scopes, where it bounds the host calls in flight inside the scope; a full scope does not block calls outside it.

`max_alloc_bytes` (0.5, error `BudgetError.Memory`) is cumulative and
deterministic, not a live heap measurement: it charges the bytes of every
string a scope creates with `+`, interpolation, `str`, `json_str` or
`json_get_str`, 16 bytes per list element created (`[..]` literals, `push`,
`range`, `map_keys`) and the key plus slot size per `map_set`
(`map_with_capacity` charges its slots up front). The charge is made before
the allocation, so a scope whose program doubles a string fails at the limit
instead of exhausting the machine. Values received from host calls are not
charged (hosts bound their responses). Because allocations are counted in
the interpreter, a fiber under a memory limit runs interpreted even when the
program has machine code; other fibers keep their native code. A host can
cap every run with the policy cap `max_alloc_bytes`.

- **Only narrowing.** Usage is charged to the scope *and every enclosing scope*
  (and the workflow budget), so an inner scope can never allow more than an
  outer one: whichever limit is crossed first fails its own scope. When an
  inner literal exceeds a statically known enclosing literal (lexically
  enclosing `budget(..)` scopes and the workflow's `budget { }`), the
  compiler rejects it with a fix hint; zero or negative limits are errors.
- **Failure.** Crossing a limit cancels the scope's fibers and their in-flight
  host calls and yields `Err(BudgetError.<Kind>)`. A tool call over
  `max_tool_calls` is not started; a result that crosses `max_tokens` or
  `max_cost_micros` is not delivered. Steps are counted exactly and checked at
  least every 4096 steps, at every suspension and when the scope ends.
- **Accounting from the host.** A host reports usage with a result:
  `{"id":1,"ok":..,"usage":{"tokens":812,"cost_micros":2400}}` (JSONL host),
  `Host::usage` (embedders), `"usage"` in a mock tool. Negative or fractional
  values are host failures (fail closed). All arithmetic is integer and
  saturating, so VM and Cranelift account identically.
- **Durable runs.** A journaled checkpoint also records the usage of its body
  (`"usage"` in the journal line). On resume a replayed checkpoint charges it
  again, so a scope fails at the same point it would have without the crash.
  `budget(timeout: ..)` is timing-dependent and, like `timeout`, not allowed in
  replayed code of durable functions (§11.1); the other limits are.

Budget scopes, `RetryTick` and the new workflow limits are IR v3 (§9); every
other program keeps its IR version.

## 9. Execution model and host ABI

A program is compiled to ZAL IR v1 (`zal build`, `zal ir`). The VM loads IR,
checks `ir_version`, and executes the entry function:

1. **Preflight**: the broker must grant every concrete effect the entry declares;
   otherwise nothing runs.
2. **Per call**: every extern call is authorized by the broker again, then
   handed to the host. Denial traps the run (fail closed). A wildcard request
   (`tool.*`) is never pre-granted; each concrete call is checked.
3. Tool failures are ordinary `Err` values of the extern's declared `Result`
   type. Host/infrastructure failures trap the run.

Values cross the host boundary as JSON, by declared type: records ↔ objects,
`List`/tuples ↔ arrays, `Map` ↔ objects, `Option` ↔ `null`/value,
`Result` ↔ `{"ok": v}`/`{"err": e}`, enums ↔ `"Variant"` or
`{"variant": "V", "value": v}`, `Dur` ↔ milliseconds.

The JSONL host protocol (`zal run --host '<cmd>'`):

```text
→ {"id":1,"tool":"build","effect":"tool.build","args":{"repo":"x"}}
← {"id":1,"ok":{"ok":{"id":"art-1","size":4096}}}
← {"id":2,"error":"adapter unavailable"}          (infrastructure failure)
→ {"id":3,"cancel":true}
```

**Host protocol v2** is used for durable runs only (a run with a run id and
a journal, §11); every other run speaks v1 unchanged. A v2 run starts with a
handshake, and every request names the run and the enclosing checkpoint:

```text
→ {"hello":{"protocol":2,"run_id":"rel-42","resume":true,"completed":["build#0","test#0"]}}
← {"hello":{"protocol":2}}
→ {"id":1,"tool":"deploy","effect":"tool.deploy","args":{...},"run_id":"rel-42","checkpoint":"deploy#1"}
```

`completed` lists the step keys that will be replayed. `checkpoint` is the key
of the innermost checkpoint (or spawned branch) the call runs in, `null` at the
top level; together with `run_id` it is an idempotency key for the tool. A host
that does not answer the hello with protocol 2 within 10 s is refused (fail
closed). Parameters declared `Secret<T>` are sent in clear: the tool needs the
value, and the broker allowed the program to hand it over.

IR versions: the VM reads IR v1, v2 and v3. IR v2 adds `CkptEnter`/`CkptLeave`
and the `Secret` type; IR v3 adds `BudgetSpawn`/`BudgetAwait`/`RetryTick` and
the step, retry, token and cost limits of a budget. The compiler writes the
lowest version a program needs, so 0.1 programs keep producing identical IR
v1. Generics and closures need no IR support (§13).

## 10. Built-in functions

`len push get set remove range map_new map_with_capacity map_get map_set map_has map_keys str print
join await_any cancel sleep json_str`. `json_str(s)` returns `s` as a quoted, escaped JSON string; `json_get_str(doc, field)` reads a string field of a JSON object; `now_ms()` is wall-clock milliseconds (for timestamps only — it makes a function non-replayable). `xs[i]` traps when out of bounds; `get(xs, i)`
returns `Option`. `str` of an enum/Option/Result value prints `#tag(payload)` in
v0.1 because runtime values carry no type names.

## 11. Durable execution: `checkpoint`

```zal
workflow release(repo: Str) -> Result<Str, Str> requires tool.build, tool.deploy {
    let artifact = checkpoint "build" { build(repo) }?
    let url = checkpoint "deploy" { deploy(artifact) }?
    Ok(url)
}
```

`checkpoint "name" { body }` has the type of its body. The body is compiled
like a `retry` body (§7 rule 1–2): its own function, outer variables captured
read-only, `return` and `?` leave the body. Names are 1–64 characters from
`A-Z a-z 0-9 _ - .`. `checkpoint` is not allowed in `fn` (pure functions have
nothing to journal).

**Durable runs.** A run becomes durable when the host gives it a run id and a
journal (`zal run … --run-id <id> --journal <dir>`; embedders call
`Vm::set_journal`). Then:

1. On entry, the VM computes the checkpoint's *step key* (below). If the
   journal holds the key, the stored result is decoded by the body's type and
   returned; the body does not run, so none of its host calls happen again.
2. Otherwise the body runs. When it returns, its result (an `Err` too) is
   written to the journal *before* the run continues. A checkpoint whose body
   trapped or was cancelled is not journaled and runs again on resume.
3. Without a journal, `checkpoint` just runs its body.

**Step keys** are `name#n`, where `n` counts earlier checkpoints of the same
name in the same scope: `deploy#0`, `deploy#1`, … in a loop. A checkpoint body
is a scope named by its key (`outer#0/inner#0`); a fiber started by
`parallel`, `race`, `timeout`, `spawn` or the automatic parallelization of §7.1
is a scope named by its parent scope and spawn index (`@1/notify#0`,
`outer#0/@0/p#0`). Keys thus
depend only on each fiber's own control flow, never on scheduling order, and a
replayed body (which spawns nothing) does not shift later keys.

**Journal.** A journal maps `(run_id, key)` to the result as JSON of the
body's declared type (§9 rules). The first entry of a run, `$run`, binds it to
a fingerprint of the program, the entry and its arguments; resuming with a
different program or arguments is refused. Run ids are 1–128 characters from
`A-Z a-z 0-9 . _ -`, not starting with `.`. The reference file store writes
`<dir>/<run_id>.jsonl`, one `{"key":…,"value":…}` line per checkpoint, appended
with a single write and `fsync` before the run continues; a torn last line from
a crash is dropped (and the file rewritten via temp file, `fsync` and atomic
rename), damage elsewhere is reported. Checkpoint results may not contain
`Secret` or `Task` values (compile error; the VM refuses at run time as well).

### 11.1 Replay safety

On resume the code *outside* checkpoint bodies runs again. It must take the
same path, or the run would reach other step keys. A function is **durable**
when its code outside checkpoint bodies reaches a checkpoint, directly or
through calls and concurrent blocks. In durable functions, and in every
function they call or spawn outside a checkpoint body, the compiler rejects:

| Construct | Why |
|---|---|
| extern call (any kind except `secret`) | it would run again on every resume |
| `now_ms()` | returns a different value on resume |
| `sleep(d)` | would wait again on every resume |
| `race`, `timeout`, `await_any` | outcome depends on timing |

Inside a checkpoint body everything is allowed: the body's result is
journaled, so its side effects happen once (a body that itself contains
checkpoints is durable and follows the same rule). `secret` externs are allowed
everywhere: reading a secret has no side effect, and its opaque value cannot
steer control flow (§12). `retry` is allowed; wrap the step it retries in a
checkpoint. The diagnostic names the construct and the durable function, and
`zal check --json` suggests the checkpoint to add.

## 12. Secrets: `Secret<T>` and `secret.*`

```zal
extern secret api_key() -> Secret<Str>
extern tool call_api(key: Secret<Str>, body: Str) -> Result<Str, Str>

workflow post(text: Str) -> Result<Str, Str> requires secret.api_key, tool.call_api {
    call_api(api_key(), text)
}
```

A secret enters a run only through an `extern secret`, so it needs the effect
`secret.<name>` and the broker's grant (fail closed, §9). `Secret<T>` is
opaque: it unifies only with `Secret<T>`, has no fields, no operators and no
patterns other than a binding. The checker rejects every way a secret could
become visible:

- `str`, `print`, `json_str`, `json_get_str` of a value containing a secret;
- `+` (concatenation) and comparisons (`== != < <= > >=`) on secrets;
- passing a secret where a parameter is not declared `Secret<T>` (extern, task
  or `fn`);
- a workflow parameter or result containing a secret (arguments and results
  cross the run boundary in clear);
- a checkpoint result containing a secret (journals are plain data);
- a record field or enum payload of a secret type.

Secrets may be bound with `let`, passed to and returned from tasks and `fn`s,
captured by concurrent blocks, and kept in `Option`, `Result`, tuples and
lists. At run time a secret is a separate value kind: `Debug`, `Display`,
`str` and every JSON conversion except the host argument path print
`<redacted>`; errors that would quote JSON of a secret-typed value omit it; the
VM refuses to journal a secret; its bytes are zeroed when the last reference
drops (copies made by the JSON layer at the host boundary are outside the
VM's control). Secrets never occur in IR constants: there is no literal for
them.

## 13. Generics and closures (0.4)

```zal
struct Pair<A, B> { first: A, second: B }
enum Either<L, R> { Left(L), Right(R) }

fn map<T, U>(xs: List<T>, f: fn(T) -> U) -> List<U> {
    let mut out: List<U> = []
    for x in xs { out = push(out, f(x)) }
    out
}
fn make_adder(n: Int) -> fn(Int) -> Int { |x| x + n }

let lens = map(names, |s| len(s))           // T = Str, U = Int inferred
let strs = map<Int, Str>(range(3), |i| str(i))
```

**Generics.** `fn`, `task`, `workflow`, `struct`/`type` and `enum` take type
parameters. Type arguments are inferred at call sites and in literals; they
can be given explicitly (`map<Int, Str>(..)`, each argument a capitalized
type, tuple or function type). Generic types are written with their arguments
everywhere (`Box<Int>`, `lib.Box<Int>`); a wrong count is an error with the
expected form. Generic declarations work across modules like any other `pub`
member (`lib.map(..)`, `lib.Box<T>`).

A generic body is checked once with its type parameters held abstract: a value
of a type parameter can be stored, passed, returned and put into containers,
but no operator, comparison, pattern, field access or text conversion
(`str`, `print`, ..) applies to it, because it may be a secret, a function or
any other type. Generic code that needs such an operation takes a function
parameter (`eq: fn(T, T) -> Bool`, `show: fn(T) -> Str`). The compiler then
*monomorphizes*: every instance (`map<Int, Str>`, `Pair<Int, Str>`) is
compiled and checked with concrete types, which is what VM and Cranelift run.
Instances of generic records and enums may not hold a `Secret` or a function
value (records and enums can be printed and journaled, §12); a generic
function may receive and pass on a `Secret<T>`. Instantiation that does not
terminate (a generic function calling itself with an ever larger type
argument) is an error.

**Bounds (0.5).** A type parameter of a `fn`, `task` or `workflow` can carry
bounds: `fn max_of<T: Ord>(xs: List<T>, init: T) -> T`,
`fn contains<T: Eq>(..)`, `fn label<T: Show>(x: T) -> Str`, several joined
with `+` (`<T: Ord + Show, U>`). The bounds are fixed:

| bound | allows on `T` | met by |
|---|---|---|
| `Eq` | `==`, `!=` (also on `List<T>`, `Option<T>`, tuples, generic instances) | every type without a secret, function value or task handle |
| `Ord` | `<`, `<=`, `>`, `>=`; implies `Eq` | `Int`, `Dur`, `Str` |
| `Show` | `str`, `print`, `json_str` and the other text sinks | every type without a secret or function value |

Every call site checks its type arguments against the bounds; generic code
that passes its own type parameter on must declare at least the callee's
bounds (`fn g<U: Eq>(a: U) -> Bool { contains([a], a) }`). No bound is met
by `Secret<T>` or a function value, so bounds open no way to compare or print
a secret. Records and enums take no bounds. Instances are still compiled with
concrete types, so the checks of §12 apply again per instance.

**Closures and function values.** `|x| x + 1`, `|a: Int, b: Int| -> Int { a + b }`
and `|| 42` are closures; a declared `fn`/`task`/`workflow` used as a value
(`map(xs, double)`, `lib.twice`) is a function value without captures.
Closures capture the variables they use *by value* when they are created
(read-only copies, as in concurrent blocks, §7); assigning to a captured
variable is an error. A function value is called like a function (`f(x)`) or
directly (`make_adder(1)(2)`); a local that is not of a function type does not
shadow a declared function of the same name.

**Effects.** `fn(A) -> R` is pure. `task(A) -> R requires(tool.x, net.*)`
may use the listed effects, and calling a value of that type needs them in
the caller's `requires`. A closure takes its parameter types and its effects
from the expected type (a parameter, an annotated `let`, a return type);
without one it is pure. Its body may only use the effects of its type, so a
closure can never hide an effect. A declared task used as a value fits a
function type whose effects cover the task's. Function types unify only with
the same parameter, result and effect lists.

**Opaque.** A closure may capture a secret, so function values are as opaque
as secrets: no `str`/`print`/`json_str`, no `==`/`<`/`+`, not in record fields
or enum payloads, not as extern parameters or results, not as workflow
parameters or results, not as checkpoint results. `checkpoint` is not allowed
inside a closure (its step key would depend on the caller).

**Implementation.** Closures are *defunctionalized*: every function type of
the program becomes an enum whose variants are the closures of that type
(payload: the captured values), plus a dispatch function `$apply[<type>]`
that calls the closure's lifted body. Calls of function values are calls of
the dispatch function. The IR therefore keeps static call targets (the
verifier still proves effects), and generic and closure programs are plain
IR v1/v2 that every backend runs identically. The frozen `zal native` and x64
backends are not extended (`zal native` refuses generic and closure
programs).

Reserved for later versions: user-defined bounds (traits), closures
that capture by reference, glob imports.

## 14. Tooling: diagnostics and the language server

`zal check --json` prints one JSON object per diagnostic: `file`, `line`, `col`
(0 when only the line is known), `severity`, `message`, `hint` (a fix
suggestion or `null`) and `code`, a stable category: `syntax`, `type`,
`unknown-name`, `effect`, `budget`, `match`, `durable`, `secret-leak`,
`module-not-found`, `module-private`, `module-no-member`, `module-cycle`,
`module-syntax`, `name-collision`, `extern-conflict`, `generic` (type
parameters and arguments, 0.4), `closure` (function values and types, 0.4),
`check`. Diagnostics of 0.4 features end in their fix, which `hint` repeats. The message text
stays authoritative; codes group messages.

`zal lsp` (also the `zal-lsp` binary) is a Language Server (LSP 3.17, JSON-RPC
2.0 over stdio, full document sync). It publishes diagnostics with code, range
and hint on open, change and save (problems inside imported modules appear on
the import line), and answers hover (signatures, effects, checkpoints,
`Secret<T>`, inferred local types), go-to-definition (also through import
aliases), completion (keywords, effects, `alias.` members, enum variants,
record fields, builtins), formatting (the `zal fmt` formatter) and code actions
(fix hints as quick fixes). Open, unsaved buffers are used for imports. Since
0.4 hover shows generic signatures, inferred closure types (`fn(Int) -> Int`)
and instances (`Box<Int>`); completion offers `BudgetError` and its variants
and fields of generic records; `zal fmt` formats type parameters, function
types, closures and `budget(..)` scopes.
