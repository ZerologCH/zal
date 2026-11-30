# Agent eval v2 — report

Two kinds of results, kept apart. Only measured values are listed.

## 1. Reference verification (offline, deterministic)

**Update for 0.4.0-dev (2026-11-30):** 31 tasks (new: `29_generic_pipeline`
in *generics*, `30_token_budget` in *budgets*, `31_repair_closure_effect` in
*diagnostics*), 78 cases, **156/156 case runs pass** on the VM and on
Cranelift machine code (`cargo test -p zal-backend-cranelift --test
agent_eval`, library path, in-memory journal); the repair task's broken input
yields the expected `effect` diagnostic and fix hint. The table below is the
0.3 measurement with the CLI.

Measured 2026-11-30 on the build host (x86_64, 32 cores), debug build of
`zal` from this commit, `python3 tests/agent-eval/run_eval.py verify`:

| category | tasks | passed |
|---|---|---|
| types-results | 6 | 6 |
| concurrency | 8 | 8 |
| durable | 5 | 5 |
| secrets | 3 | 3 |
| modules | 2 | 2 |
| diagnostics | 4 | 4 |
| **total** | **28** | **28** |

- 72 cases, each run on the VM and on Cranelift machine code: **144/144 case
  runs pass**; results identical on both backends (each is compared with the
  same expected JSON).
- 7 crash/resume cases (two runs sharing one journal) show that finished
  checkpoints are replayed and not executed again (the step results carry a
  marker of the run that produced them).
- 7 cases forbid secret values; none appeared in stdout, stderr or the
  journal files.
- All 4 repair inputs are rejected with the expected diagnostic code
  (`effect`, `durable`, `secret-leak`, `module-private`) and fix hint.
- Wall time of the full verification: 11.0 s.
- The same 28 references pass `cargo test -p zal-backend-cranelift --test
  agent_eval` (library path, in-memory journal): 144 case runs.

Raw data: `results/reference-verification.jsonl`, `results/reference-summary.json`.

## 2. Harness self-test

`run_eval.py run --provider oracle` (answers with the reference solutions)
passes 28/28 at pass@1. This only shows that prompting, file extraction,
grading and the JSONL output work end to end. It is **not** a model result.

## 3. Model runs (pass@1, repair@2)

No model has been run against v2 yet: this commit adds the tasks and the
adapters (OpenAI-compatible, Anthropic, Gemini), but no API run was made, so
there are no scores. Results will be added here from the JSONL files of real
runs (`run_eval.py report results/run-*.jsonl`), with provider, model, date
and run id.

| provider | model | date | tasks | pass@1 | repair@2 |
|---|---|---|---|---|---|
| — | — | — | — | — | — |

## Earlier study

`REPORT-v1-2026-11-08.md`: the first 8 tasks (now 01–08 here), one small
model, 7/8 compiled on the first attempt and 8/8 after one repair round. That
study used a different protocol (agents with tool access and up to four
check rounds) and is not comparable with v2 pass@1 / repair@2.
