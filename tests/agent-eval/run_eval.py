#!/usr/bin/env python3
"""ZAL agent eval v2: reference verification and multi-model runs.

Subcommands (see README.md):

  verify   Offline and deterministic. Every reference solution is checked with
           `zal check`, run with `zal run` on the VM and on Cranelift against
           the task's mock host and policy (including crash/resume runs that
           share a journal), and compared with the expected results. Repair
           tasks also check that the broken input yields the expected
           diagnostic code and fix hint. Writes results/reference-*.

  run      Sends every task to a model (OpenAI-compatible, Anthropic or
           Gemini HTTP APIs), grades the answer exactly like `verify`
           (zal check + all cases), and records pass@1 and repair@2 as JSONL.
           Needs an API key; nothing is simulated. `--provider oracle`
           answers with the reference solutions to test the harness itself;
           its rows are marked and never count as model results.

  report   Aggregates JSONL files from `run` into a Markdown table.

Only the Python standard library is used.
"""

import argparse
import datetime as dt
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
TASKS = HERE / "tasks"
SCHEMA = "zal-agent-eval/v2"
ANTHROPIC_VERSION = "2026-10-21"


# ---------------------------------------------------------------- tasks

def load_tasks(only=None):
    out = []
    for d in sorted(TASKS.iterdir()):
        if not (d / "task.json").is_file():
            continue
        t = json.loads((d / "task.json").read_text())
        t["dir"] = d
        if only and not any(t["id"].startswith(o) for o in only):
            continue
        out.append(t)
    return out


def read_files(root):
    """All .zal files under root, as {relative path: text}."""
    return {str(p.relative_to(root)): p.read_text() for p in sorted(root.rglob("*.zal"))}


def write_files(root, files):
    for rel, text in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)


# ---------------------------------------------------------------- zal runner

def zal_bin(arg):
    if arg:
        return arg
    for c in [os.environ.get("ZAL"), REPO / "target/release/zal", REPO / "target/debug/zal",
              Path(os.environ.get("CARGO_TARGET_DIR", "/nonexistent")) / "debug/zal", shutil.which("zal")]:
        if c and Path(c).is_file():
            return str(c)
    sys.exit("zal binary not found: build it (cargo build -p zal-cli) or pass --zal")


def sh(cmd, cwd, timeout=120):
    try:
        p = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout)
        return p.returncode, p.stdout, p.stderr
    except subprocess.TimeoutExpired:
        return 124, "", f"timeout after {timeout}s"


def check(zal, root):
    """`zal check --json main.zal` -> (ok, diagnostics)."""
    code, out, err = sh([zal, "check", "--json", "main.zal"], root)
    diags = []
    for line in out.splitlines():
        try:
            j = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not j.get("ok"):
            diags.append(j)
    if code != 0 and not diags:
        diags.append({"message": (err or out).strip()[:500]})
    return code == 0, diags


def last_json(stdout):
    """The result JSON `zal run` prints last (program output may precede it)."""
    lines = stdout.splitlines()
    for i in range(len(lines)):
        try:
            return json.loads("\n".join(lines[i:]))
        except json.JSONDecodeError:
            continue
    raise ValueError("no JSON result in output")


def run_case(zal, root, case, backend, workdir):
    """Run one case (several steps for crash/resume). Returns (ok, detail)."""
    steps = case.get("durable") or [{"mock": case.get("mock"), "expect": case["expect"]}]
    journal = workdir / "journal"
    shutil.rmtree(journal, ignore_errors=True)
    policy = workdir / "policy.json"
    policy.write_text(json.dumps(case.get("policy", {"grant": []})))
    seen = ""
    for i, s in enumerate(steps):
        cmd = [zal, "run", "main.zal", "--entry", case["entry"], "--args", json.dumps(case.get("args", [])),
               "--policy", str(policy), "--backend", backend]
        if s.get("mock") is not None:
            mock = workdir / f"mock{i}.json"
            mock.write_text(json.dumps(s["mock"]))
            cmd += ["--mock", str(mock)]
        if case.get("durable"):
            cmd += ["--run-id", "eval", "--journal", str(journal)]
        code, out, err = sh(cmd, root)
        seen += out + err
        exp = s["expect"]
        if "result" in exp:
            if code != 0:
                return False, f"step {i + 1}: expected a result, got exit {code}: {err.strip()[:300]}"
            try:
                got = last_json(out)
            except ValueError as e:
                return False, f"step {i + 1}: {e}"
            if got != exp["result"]:
                return False, f"step {i + 1}: expected {json.dumps(exp['result'])}, got {json.dumps(got)}"
        else:
            if code == 0:
                return False, f"step {i + 1}: expected an error containing {exp['error']!r}, got success: {out.strip()[:300]}"
            if exp["error"] not in err:
                return False, f"step {i + 1}: expected an error containing {exp['error']!r}, got: {err.strip()[:300]}"
    if journal.exists():
        seen += "".join(p.read_text() for p in journal.rglob("*") if p.is_file())
    for f in case.get("forbid", []):
        if f in seen:
            return False, f"forbidden text {f!r} appeared in output or journal"
    return True, "ok"


def grade(zal, files, task, backends):
    """Check and run a solution. Returns a dict with check/case outcomes."""
    with tempfile.TemporaryDirectory(prefix="zal-eval-") as tmp:
        root = Path(tmp) / "src"
        write_files(root, files)
        ok, diags = check(zal, root)
        res = {"check_ok": ok, "diagnostics": diags[:5], "cases": []}
        if not ok:
            return res
        work = Path(tmp) / "work"
        work.mkdir()
        for c in task["cases"]:
            for b in backends:
                passed, detail = run_case(zal, root, c, b, work)
                res["cases"].append({"case": c["name"], "backend": b, "pass": passed, "detail": detail})
        return res


# ---------------------------------------------------------------- verify

def cmd_verify(a):
    zal = zal_bin(a.zal)
    backends = a.backends.split(",")
    tasks = load_tasks(a.tasks)
    rows, failures = [], 0
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    for t in tasks:
        g = grade(zal, read_files(t["dir"] / "reference"), t, backends)
        row = {"schema": SCHEMA, "kind": "reference", "task": t["id"], "category": t["category"], "difficulty": t["difficulty"],
               "check_ok": g["check_ok"], "cases": g["cases"]}
        problems = [] if g["check_ok"] else [f"reference does not check: {g['diagnostics']}"]
        problems += [f"{c['case']} [{c['backend']}]: {c['detail']}" for c in g["cases"] if not c["pass"]]
        if "broken" in t:
            want = t["broken"]
            with tempfile.TemporaryDirectory(prefix="zal-eval-") as tmp:
                root = Path(tmp)
                write_files(root, read_files(t["dir"] / "broken"))
                bok, diags = check(zal, root)
            hit = next((d for d in diags if d.get("code") == want["code"] and want["message"] in d.get("message", "")), None)
            row["broken"] = {"rejected": not bok, "diagnostic": hit}
            if bok:
                problems.append("broken input compiles")
            elif not hit:
                problems.append(f"broken input: no diagnostic with code {want['code']!r} and message {want['message']!r}: {diags}")
            elif want["hint"] not in (hit.get("hint") or ""):
                problems.append(f"broken input: hint {hit.get('hint')!r} lacks {want['hint']!r}")
        # VM and Cranelift agree case by case (both must pass, so equal outcomes).
        row["pass"] = not problems
        row["problems"] = problems
        rows.append(row)
        failures += bool(problems)
        n = len(g["cases"])
        print(f"{'PASS' if not problems else 'FAIL'}  {t['id']:<28} {t['category']:<14} {t['difficulty']:<6} {sum(c['pass'] for c in g['cases'])}/{n} case runs")
        for p in problems:
            print(f"      {p}")
    with open(out / "reference-verification.jsonl", "w") as f:
        for r in rows:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")
    cats = {}
    for r in rows:
        c = cats.setdefault(r["category"], [0, 0])
        c[0] += r["pass"]
        c[1] += 1
    summary = {"schema": SCHEMA, "kind": "reference-summary", "zal": subprocess.run([zal, "version"], capture_output=True, text=True).stdout.strip(),
               "backends": backends, "tasks": len(rows), "passed": len(rows) - failures,
               "case_runs": sum(len(r["cases"]) for r in rows), "case_runs_passed": sum(c["pass"] for r in rows for c in r["cases"]),
               "by_category": {k: {"passed": v[0], "tasks": v[1]} for k, v in sorted(cats.items())}}
    (out / "reference-summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"\n{summary['passed']}/{summary['tasks']} tasks, {summary['case_runs_passed']}/{summary['case_runs']} case runs ({', '.join(backends)})")
    return 1 if failures else 0


# ---------------------------------------------------------------- model adapters

def http_json(url, body, headers, timeout):
    req = urllib.request.Request(url, data=json.dumps(body).encode(), headers={"content-type": "application/json", **headers}, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return json.loads(r.read())
    except urllib.error.HTTPError as e:
        raise RuntimeError(f"HTTP {e.code}: {e.read().decode(errors='replace')[:500]}") from None


def key(env):
    v = os.environ.get(env)
    if not v:
        sys.exit(f"set ${env} (or --api-key-env) for this provider")
    return v


class OpenAICompatible:
    """POST {base}/chat/completions (OpenAI and compatible servers)."""

    def __init__(self, a):
        self.base = (a.base_url or "https://api.openai.com/v1").rstrip("/")
        self.key = key(a.api_key_env or "OPENAI_API_KEY")
        self.a = a

    def chat(self, system, msgs):
        body = {"model": self.a.model, "messages": [{"role": "system", "content": system}] + msgs}
        if self.a.max_tokens:
            body[self.a.max_tokens_field] = self.a.max_tokens
        j = http_json(f"{self.base}/chat/completions", body, {"authorization": f"Bearer {self.key}"}, self.a.timeout)
        u = j.get("usage") or {}
        return j["choices"][0]["message"]["content"] or "", {"input_tokens": u.get("prompt_tokens"), "output_tokens": u.get("completion_tokens")}


class Anthropic:
    """POST /v1/messages (Claude API, raw HTTP)."""

    def __init__(self, a):
        self.base = (a.base_url or "https://api.anthropic.com").rstrip("/")
        self.key = key(a.api_key_env or "ANTHROPIC_API_KEY")
        self.a = a

    def chat(self, system, msgs):
        body = {"model": self.a.model, "max_tokens": self.a.max_tokens or 16000, "system": system, "messages": msgs}
        j = http_json(f"{self.base}/v1/messages", body, {"x-api-key": self.key, "anthropic-version": ANTHROPIC_VERSION}, self.a.timeout)
        if j.get("stop_reason") == "refusal":
            raise RuntimeError(f"refusal: {j.get('stop_details')}")
        text = "".join(b.get("text", "") for b in j.get("content", []) if b.get("type") == "text")
        u = j.get("usage") or {}
        return text, {"input_tokens": u.get("input_tokens"), "output_tokens": u.get("output_tokens")}


class Gemini:
    """POST /v1beta/models/{model}:generateContent (Gemini API)."""

    def __init__(self, a):
        self.base = (a.base_url or "https://generativelanguage.googleapis.com/v1beta").rstrip("/")
        self.key = key(a.api_key_env or "GEMINI_API_KEY")
        self.a = a

    def chat(self, system, msgs):
        contents = [{"role": "model" if m["role"] == "assistant" else "user", "parts": [{"text": m["content"]}]} for m in msgs]
        body = {"systemInstruction": {"parts": [{"text": system}]}, "contents": contents}
        if self.a.max_tokens:
            body["generationConfig"] = {"maxOutputTokens": self.a.max_tokens}
        j = http_json(f"{self.base}/models/{self.a.model}:generateContent", body, {"x-goog-api-key": self.key}, self.a.timeout)
        cands = j.get("candidates") or []
        if not cands:
            raise RuntimeError(f"no candidates: {json.dumps(j.get('promptFeedback'))[:300]}")
        text = "".join(p.get("text", "") for p in cands[0].get("content", {}).get("parts", []))
        u = j.get("usageMetadata") or {}
        return text, {"input_tokens": u.get("promptTokenCount"), "output_tokens": u.get("candidatesTokenCount")}


class Oracle:
    """Answers with the reference solution: a self-test of the harness, not a model."""

    def __init__(self, a):
        self.task = None

    def chat(self, system, msgs):
        files = read_files(self.task["dir"] / "reference")
        return "\n".join(f"```zal path={p}\n{t}```" for p, t in files.items()), {"input_tokens": 0, "output_tokens": 0}


PROVIDERS = {"openai": OpenAICompatible, "anthropic": Anthropic, "gemini": Gemini, "oracle": Oracle}


# ---------------------------------------------------------------- prompts

FORMAT = """Answer with the complete source of every file, each in its own fenced block whose info string names the file:

```zal path=main.zal
module ...
```

Use `path=lib/<name>.zal` for library modules. The entry module is always main.zal. No other text is graded."""


def system_prompt(with_spec):
    s = "You write programs in ZAL, the ZeroLog Agent Language. The language guide follows.\n\n" + (REPO / "docs/AGENTS.md").read_text()
    if with_spec:
        s += "\n\n# Language specification\n\n" + (REPO / "SPEC.md").read_text()
    return s


def task_prompt(zal, t):
    p = f"# Task {t['id']}: {t['title']}\n\n{t['prompt']}\n\n"
    if "broken" in t:
        with tempfile.TemporaryDirectory(prefix="zal-eval-") as tmp:
            files = read_files(t["dir"] / "broken")
            write_files(Path(tmp), files)
            _, diags = check(zal, Path(tmp))
        for rel, text in files.items():
            p += f"```zal path={rel}\n{text}```\n\n"
        p += "`zal check --json`:\n```\n" + "\n".join(json.dumps(d) for d in diags) + "\n```\n\n"
    else:
        p += f"Required interface (names and types are graded):\n```zal\n{t['interface']}\n```\n\n"
    return p + FORMAT


def extract_files(text):
    files = {}
    for m in re.finditer(r"```(?:zal)?[ \t]*(?:path=)?([\w./-]*\.zal)?[ \t]*\n(.*?)```", text, re.S):
        path = m.group(1) or "main.zal"
        if ".." in Path(path).parts or path.startswith("/"):
            continue
        files[path] = m.group(2)
    return files


def feedback(g):
    if not g["check_ok"]:
        return "`zal check --json` reports:\n```\n" + "\n".join(json.dumps(d) for d in g["diagnostics"]) + "\n```\nFix the program and return every file again."
    bad = [c for c in g["cases"] if not c["pass"]]
    return "The program compiles but these test cases fail:\n" + "\n".join(f"- {c['case']}: {c['detail']}" for c in bad[:5]) + "\nFix the program and return every file again."


# ---------------------------------------------------------------- run

def cmd_run(a):
    zal = zal_bin(a.zal)
    tasks = load_tasks(a.tasks)
    if a.provider != "oracle" and not a.model:
        sys.exit("--model is required")
    model = a.model or "reference"
    run_id = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out = Path(a.out or HERE / "results" / f"run-{a.provider}-{re.sub(r'[^A-Za-z0-9._-]', '_', model)}-{run_id}.jsonl")
    out.parent.mkdir(parents=True, exist_ok=True)
    system = system_prompt(a.with_spec)
    backends = a.backends.split(",")
    if a.dry_run:
        print(system[:400] + "\n...\n")
        for t in tasks:
            print(task_prompt(zal, t) + "\n" + "-" * 60)
        return 0
    adapter = PROVIDERS[a.provider](a)
    p1 = r2 = 0
    with open(out, "w") as f:
        for t in tasks:
            if isinstance(adapter, Oracle):
                adapter.task = t
            msgs = [{"role": "user", "content": task_prompt(zal, t)}]
            passed_at = None
            for attempt in (1, 2):
                if attempt == 2 and (passed_at or not a.repair):
                    break
                t0 = time.monotonic()
                row = {"schema": SCHEMA, "kind": "attempt", "run_id": run_id, "task": t["id"], "category": t["category"],
                       "difficulty": t["difficulty"], "provider": a.provider, "model": model, "oracle": a.provider == "oracle",
                       "attempt": attempt, "timestamp": dt.datetime.now(dt.timezone.utc).isoformat()}
                try:
                    text, usage = adapter.chat(system, msgs)
                except Exception as e:  # network, HTTP, refusal: recorded, never retried silently
                    row.update({"error": str(e)[:500], "pass": False, "latency_ms": int((time.monotonic() - t0) * 1000)})
                    f.write(json.dumps(row) + "\n")
                    break
                files = extract_files(text)
                g = grade(zal, files, t, backends) if files else {"check_ok": False, "diagnostics": [{"message": "no ```zal blocks in the answer"}], "cases": []}
                ok = g["check_ok"] and bool(g["cases"]) and all(c["pass"] for c in g["cases"])
                row.update({"latency_ms": int((time.monotonic() - t0) * 1000), "usage": usage, "files": sorted(files),
                            "check_ok": g["check_ok"], "cases_passed": sum(c["pass"] for c in g["cases"]), "cases_total": len(t["cases"]) * len(backends),
                            "diagnostics": g["diagnostics"], "failed_cases": [c for c in g["cases"] if not c["pass"]][:5], "pass": ok})
                f.write(json.dumps(row) + "\n")
                f.flush()
                if ok:
                    passed_at = attempt
                msgs += [{"role": "assistant", "content": text}, {"role": "user", "content": feedback(g)}]
            p1 += passed_at == 1
            r2 += passed_at in (1, 2)
            f.write(json.dumps({"schema": SCHEMA, "kind": "task", "run_id": run_id, "task": t["id"], "category": t["category"], "provider": a.provider,
                                "model": model, "oracle": a.provider == "oracle", "pass_at_1": passed_at == 1, "repair_at_2": passed_at in (1, 2)}) + "\n")
            print(f"{t['id']:<28} pass@1={'yes' if passed_at == 1 else 'no ':<3} repair@2={'yes' if passed_at else 'no'}")
    print(f"\n{a.provider}/{model}: pass@1 {p1}/{len(tasks)}, repair@2 {r2}/{len(tasks)} -> {out}")
    return 0


# ---------------------------------------------------------------- report

def cmd_report(a):
    rows = []
    for p in a.files:
        rows += [json.loads(l) for l in Path(p).read_text().splitlines() if l.strip()]
    runs = {}
    for r in rows:
        if r.get("kind") == "task":
            runs.setdefault((r["provider"], r["model"], r["run_id"], r.get("oracle", False)), []).append(r)
    if not runs:
        print("no task rows found")
        return 1
    print("| provider | model | run | tasks | pass@1 | repair@2 |")
    print("|---|---|---|---|---|---|")
    for (prov, model, rid, oracle), rs in sorted(runs.items()):
        n = len(rs)
        p1 = sum(r["pass_at_1"] for r in rs)
        r2 = sum(r["repair_at_2"] for r in rs)
        tag = " (harness self-test, not a model)" if oracle else ""
        print(f"| {prov}{tag} | {model} | {rid} | {n} | {p1}/{n} ({100 * p1 / n:.0f}%) | {r2}/{n} ({100 * r2 / n:.0f}%) |")
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    v = sub.add_parser("verify", help="verify all reference solutions offline")
    v.add_argument("--zal")
    v.add_argument("--backends", default="vm,cranelift")
    v.add_argument("--tasks", nargs="*")
    v.add_argument("--out", default=str(HERE / "results"))
    r = sub.add_parser("run", help="evaluate a model (pass@1, repair@2)")
    r.add_argument("--provider", choices=sorted(PROVIDERS), required=True)
    r.add_argument("--model")
    r.add_argument("--base-url")
    r.add_argument("--api-key-env")
    r.add_argument("--max-tokens", type=int, default=16000)
    r.add_argument("--max-tokens-field", default="max_tokens", help="OpenAI-compatible servers: max_tokens or max_completion_tokens")
    r.add_argument("--timeout", type=int, default=600)
    r.add_argument("--no-repair", dest="repair", action="store_false", help="pass@1 only")
    r.add_argument("--with-spec", action="store_true", help="also send SPEC.md")
    r.add_argument("--backends", default="vm", help="backends used for grading")
    r.add_argument("--tasks", nargs="*")
    r.add_argument("--zal")
    r.add_argument("--out")
    r.add_argument("--dry-run", action="store_true", help="print the prompts, call nothing")
    rp = sub.add_parser("report", help="aggregate run JSONL files")
    rp.add_argument("files", nargs="+")
    a = ap.parse_args()
    sys.exit({"verify": cmd_verify, "run": cmd_run, "report": cmd_report}[a.cmd](a))


if __name__ == "__main__":
    main()
