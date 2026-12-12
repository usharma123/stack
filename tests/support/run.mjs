// Shared by the Node tests (not itself a test: tests/*.test.mjs does not match it).
import { spawn } from 'node:child_process';

// spawnSync's result, without blocking the event loop, so independent tests in one file can wait
// on their children at once: { pid, status, signal, stdout, stderr, error }. `timeout`,
// `killSignal` (SIGTERM by default) and `maxBuffer` (1 MiB by default) behave as spawnSync's: a
// child past either is killed and the result carries ETIMEDOUT or ENOBUFS. Like spawnSync, a
// killed child is reported when it exits, not when the last descendant holding its output
// closes it. stdin is a pipe given `input` (or nothing), as spawnSync's is.
export function run(command, args, { input, timeout, killSignal = 'SIGTERM', maxBuffer = 1024 * 1024, ...options } = {}) {
  return new Promise(resolve => {
    const child = spawn(command, args, { ...options, stdio: 'pipe' });
    let stdout = '';
    let stderr = '';
    let error;
    let bytes = 0;
    let done = false;
    let timer;
    const finish = (status, signal) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      child.stdout.destroy();
      child.stderr.destroy();
      resolve({ pid: child.pid, status, signal, stdout, stderr, error });
    };
    const stop = code => {
      if (error) return;
      error = Object.assign(new Error(`spawn ${command} ${code}`), { code });
      child.kill(killSignal);
    };
    const collect = add => chunk => {
      bytes += Buffer.byteLength(chunk);
      if (bytes > maxBuffer) return stop('ENOBUFS');
      add(chunk);
    };
    child.stdout.setEncoding('utf8').on('data', collect(chunk => { stdout += chunk; }));
    child.stderr.setEncoding('utf8').on('data', collect(chunk => { stderr += chunk; }));
    if (timeout) timer = setTimeout(() => stop('ETIMEDOUT'), timeout);
    child.on('error', e => {
      error = e;
      if (child.pid === undefined) finish(null, null);
    });
    child.stdin.on('error', () => {});
    child.stdin.end(input ?? '');
    // A child this helper killed is done when it exits; any other when its output has closed.
    child.on('exit', (status, signal) => { if (error) finish(status, signal); });
    child.on('close', finish);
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
