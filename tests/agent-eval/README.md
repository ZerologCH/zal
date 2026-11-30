# Agent eval v2

31 curated tasks that agents typically write in ZAL, each with a reference
solution, a mock host, a capability policy and expected results. The suite
answers two separate questions and keeps them apart:

1. **Is the language and toolchain right?** `run_eval.py verify` runs every
   reference solution offline and deterministically: `zal check`, then every
   case with `zal run` on the VM and on Cranelift machine code. Nothing here
   involves a model.
2. **How well do models write ZAL?** `run_eval.py run` sends the tasks to a
   model, grades the answers the same way and records pass@1 and repair@2.
   This needs an API key and spends real tokens. Results only exist for runs
   that were actually made; see REPORT.md.

## Layout

```
tasks/<id>/task.json          task text, interface, cases, expected results
tasks/<id>/reference/*.zal    reference solution (main.zal + lib/ for module tasks)
tasks/<id>/broken/*.zal       repair tasks only: the defective input
run_eval.py                   harness (Python 3 standard library only)
results/                      reference-verification.jsonl, reference-summary.json
REPORT.md                     measured results
REPORT-v1-2026-11-08.md       the earlier 8-task study (one model)
```

`backends/cranelift/tests/agent_eval.rs` checks the same 31 references inside
`cargo test` through the library (VM and Cranelift, in-memory journal), so the
CLI path and the library path verify each other.

## Taxonomy

| id | title | category | difficulty | cases | crash/resume | secret leak check |
|---|---|---|---|---|---|---|
| 01_summarise | Research step with readonly reads | concurrency | easy | 2 |  |  |
| 02_retry | Deploy with retry, backoff and timeout | concurrency | medium | 2 |  |  |
| 03_parallel | Parallel test fan-out | concurrency | easy | 3 |  |  |
| 04_dag | Build DAG with parallel checks | concurrency | medium | 3 |  |  |
| 05_map | Label counting with Map and a pure fn | types-results | medium | 2 |  |  |
| 06_race | Race two providers with fallback | concurrency | easy | 2 |  |  |
| 07_state | Enum state machine | types-results | easy | 3 |  |  |
| 08_resume | Resumable batch with a Map of finished items | durable | medium | 2 |  |  |
| 09_triage | Issue triage with enums and records | types-results | medium | 3 |  |  |
| 10_result_chain | Result chaining with ? and fallbacks | types-results | easy | 5 |  |  |
| 11_validate_plan | Plan validation in a pure fn | types-results | medium | 5 |  |  |
| 12_json_extract | Typed record from a JSON payload | types-results | easy | 3 |  |  |
| 13_fanout_budget | Fan-out inside a tool-call budget | concurrency | hard | 4 |  |  |
| 14_race_timeout | Deadline with cache fallback | concurrency | medium | 3 |  |  |
| 15_retry_classify | Retry only transient errors | concurrency | medium | 3 |  |  |
| 16_durable_release | Durable release with crash and resume | durable | hard | 3 | yes |  |
| 17_durable_batch | Idempotent durable batch | durable | hard | 2 | yes |  |
| 18_durable_approval | Durable approval workflow | durable | medium | 3 | yes |  |
| 19_durable_saga | Saga with compensation | durable | hard | 3 | yes |  |
| 20_secret_api | API call with a broker secret | secrets | easy | 2 |  | yes |
| 21_least_privilege | Least-privilege autoscaler | secrets | medium | 3 |  |  |
| 22_secret_durable | Durable sync with a secret | secrets | hard | 2 | yes | yes |
| 23_modules_tool_libs | Orchestrator over two tool libraries | modules | medium | 2 |  |  |
| 24_modules_durable_secret | Durable steps and secrets in a library module | modules | hard | 2 | yes | yes |
| 25_repair_capability | Repair: missing capability | diagnostics | easy | 1 |  |  |
| 26_repair_replay | Repair: replay-unsafe call | diagnostics | medium | 2 | yes |  |
| 27_repair_secret_leak | Repair: secret leak into a log | diagnostics | medium | 1 |  | yes |
| 28_repair_private_module | Repair: private member of another module | diagnostics | medium | 1 |  |  |
| 29_generic_pipeline | Generic helpers with closures (0.4) | generics | medium | 3 |  |  |
| 30_token_budget | Token budget around an LLM step (0.4) | budgets | hard | 2 |  |  |
| 31_repair_closure_effect | Repair: effect hidden in a pure closure (0.4) | diagnostics | medium | 1 |  |  |

Categories: **types-results** (records, enums, `Result`, `Option`, pattern
matching, error messages), **concurrency** (fan-out, `race`, `timeout`,
retries, budgets), **durable** (`checkpoint` workflows, crash and resume,
idempotency, compensation), **secrets** (`Secret<T>`, least-privilege policies,
negative checks against leaks), **modules** (tool libraries and orchestrators
with `import "..." as ...`), **generics** (generic helpers with closures,
0.4), **budgets** (nested token/cost budgets, 0.4), **diagnostics**
(single-shot repair from `zal check --json` output with codes and fix hints).

## task.json

```json
{
  "id": "16_durable_release", "title": "...", "category": "durable", "difficulty": "hard",
  "prompt": "what to build, including exact result and error texts",
  "interface": "extern declarations and the entry signature the answer must use",
  "cases": [
    {"name": "no crash", "entry": "release", "args": ["app", ["eu"]],
     "mock": {"tools": {...}}, "policy": {"grant": [...], "caps": {...}},
     "expect": {"result": {"ok": ["eu"]}}},
    {"name": "crash, resume", "entry": "release", "args": [...], "policy": {...},
     "durable": [{"mock": {...crash_at...}, "expect": {"error": "mock crash in `deploy`"}},
                 {"mock": {...}, "expect": {"result": {...}}}],
     "forbid": ["text that must not appear in output, errors or the journal"]}
  ],
  "broken": {"code": "effect", "message": "...", "hint": "..."}
}
```

- `expect.result` is compared with the JSON that `zal run` prints;
  `expect.error` must be a substring of the error.
- `durable` runs the steps one after another with the same `--run-id` and
  journal directory; each step has its own mock (e.g. `crash_at`), so the
  results show which run executed which step.
- `forbid` is checked against stdout, stderr and the journal files.
- `broken` (repair tasks): the defective input must be rejected with this
  diagnostic code, message and hint.

Mock tools understand `result`, `echo`, `echo_arg`, `suffix`, `fail_first`,
`crash_first`, `crash_at`, `latency_ms` (see `vm/src/host.rs`).

## Running

```sh
cargo build -p zal-cli
python3 tests/agent-eval/run_eval.py verify                 # VM + Cranelift, writes results/
python3 tests/agent-eval/run_eval.py verify --backends vm   # VM only

# model runs: one JSONL file per run under results/
export ANTHROPIC_API_KEY=...   # or OPENAI_API_KEY / GEMINI_API_KEY
python3 tests/agent-eval/run_eval.py run --provider anthropic --model claude-opus-5-5
python3 tests/agent-eval/run_eval.py run --provider openai --model <model> [--base-url http://host:port/v1]
python3 tests/agent-eval/run_eval.py run --provider gemini --model <model>
python3 tests/agent-eval/run_eval.py run --provider anthropic --model claude-opus-5-5 --dry-run   # show prompts only
python3 tests/agent-eval/run_eval.py report tests/agent-eval/results/run-*.jsonl
```

`--provider oracle` answers with the reference solutions. It tests the harness
end to end (prompting, file extraction, grading, JSONL) and its rows carry
`"oracle": true`; `report` labels them as a self-test. They are never model
results.

## Method of model runs

- System prompt: `docs/AGENTS.md` (plus `SPEC.md` with `--with-spec`). User
  prompt: task text and required interface; repair tasks get the broken files
  and the `zal check --json` output instead.
- The answer must contain fenced ````zal path=...```` blocks; they are written to
  a temporary directory and graded: `zal check`, then every case (VM by
  default, `--backends vm,cranelift` for both).
- **pass@1**: the first answer passes the check and all cases.
- **repair@2**: pass@1, or the second answer passes after one feedback turn
  with the diagnostics or the failing cases (`--no-repair` disables it).
- One sample per task; API errors and refusals are recorded as failures with
  the error text, never retried silently.

JSONL rows (`schema: zal-agent-eval/v2`): `kind: "attempt"` per answer
(`task`, `category`, `difficulty`, `provider`, `model`, `attempt`,
`check_ok`, `cases_passed`, `cases_total`, `diagnostics`, `failed_cases`,
`usage` tokens, `latency_ms`, `pass`, `error`), and `kind: "task"` per task
(`pass_at_1`, `repair_at_2`).
