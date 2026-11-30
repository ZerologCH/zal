// JSONL tool host that speaks host protocol v2 (durable runs, SPEC §9).
// Answers the hello, then every call with its first argument (as Ok for
// Result-returning tools). It logs `run_id`/`checkpoint` of each call to
// stderr: a real adapter uses them as an idempotency key for its tool.
import readline from 'node:readline';

const pending = new Map();
const rl = readline.createInterface({ input: process.stdin });
const send = (m) => process.stdout.write(JSON.stringify(m) + '\n');

rl.on('line', (line) => {
  const msg = JSON.parse(line);
  if (msg.hello) {
    const { run_id, resume, completed } = msg.hello;
    process.stderr.write(`host: run ${run_id}${resume ? `, resuming after ${completed.join(', ')}` : ''}\n`);
    send({ hello: { protocol: 2 } });
    return;
  }
  if (msg.cancel) {
    clearTimeout(pending.get(msg.id));
    pending.delete(msg.id);
    return;
  }
  process.stderr.write(`host: ${msg.tool} in ${msg.checkpoint ?? '(top level)'} of ${msg.run_id}\n`);
  const first = Object.values(msg.args)[0];
  const t = setTimeout(() => {
    pending.delete(msg.id);
    send({ id: msg.id, ok: { ok: first } });
  }, 5);
  pending.set(msg.id, t);
});
