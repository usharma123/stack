// Shared by the Node tests (not itself a test: tests/*.test.mjs does not match it).
import { spawn } from 'node:child_process';

// spawnSync's result, without blocking the event loop, so independent tests in one file can wait
// on their children at once: { pid, status, signal, stdout, stderr, error }. `timeout` and
// `killSignal` behave as spawnSync's (SIGTERM by default); stdin is a pipe given `input` (or
// nothing), as spawnSync's is.
export function run(command, args, { input, timeout, killSignal = 'SIGTERM', ...options } = {}) {
  return new Promise(resolve => {
    const child = spawn(command, args, { ...options, stdio: 'pipe' });
    let stdout = '';
    let stderr = '';
    let error;
    child.stdout.setEncoding('utf8').on('data', chunk => { stdout += chunk; });
    child.stderr.setEncoding('utf8').on('data', chunk => { stderr += chunk; });
    const timer = timeout ? setTimeout(() => { error = Object.assign(new Error(`spawn ${command} ETIMEDOUT`), { code: 'ETIMEDOUT' }); child.kill(killSignal); }, timeout) : undefined;
    child.on('error', e => {
      error = e;
      if (child.pid === undefined) { clearTimeout(timer); resolve({ pid: undefined, status: null, signal: null, stdout, stderr, error }); }
    });
    child.stdin.on('error', () => {});
    child.stdin.end(input ?? '');
    child.on('close', (status, signal) => {
      clearTimeout(timer);
      resolve({ pid: child.pid, status, signal, stdout, stderr, error });
    });
  });
}

// Map ITEMS through the async FN, at most LIMIT at a time; results in ITEMS' order.
export async function pool(items, limit, fn) {
  const results = new Array(items.length);
  let next = 0;
  const worker = async () => { while (next < items.length) { const i = next++; results[i] = await fn(items[i], i); } };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, worker));
  return results;
}
