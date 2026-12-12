import { describe, test as nodeTest } from 'node:test';
import assert from 'node:assert/strict';
import { closeSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, openSync, writeFileSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { execFileSync, spawn } from 'node:child_process';
import { run } from './support/run.mjs';

// Most of these tests wait on grace periods and stalled children rather than compute, and each
// keeps its own scratch directories and processes, so they are declared here and run four at a
// time at the end of the file.
const tests = [];
const test = (...args) => tests.push(args);
// A test that asserts a bound of 10 seconds or less on its own elapsed time runs after the
// others, one at a time, so a busy runner cannot spend its bound for it.
const alone = [];
test.alone = (...args) => alone.push(args);

test('pilot discards inherited Stack state and isolates HOME', () => {
  execFileSync('python3', ['-c', `
from pathlib import Path
from pilot import isolated_env

keys = ['STACK_STATE_DIR', 'STACK_CACHE_DIR', 'STACK_DATA_DIR']
env = isolated_env(Path('/tmp/isolated'), {**dict.fromkeys(keys, '/sentinel'), 'PATH': '/usr/bin'})
assert env['PATH'] == '/usr/bin'
assert env['HOME'] == '/tmp/isolated/h'
for key in keys:
    assert env[key].startswith('/tmp/isolated/h/'), key
`], { cwd: 'eval/harness' });
});

test('native runner passes Stack only the variables it names, before any Stack invocation', async () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-harness-'));
  let work;
  try {
    const capture = path.join(dir, 'capture.json');
    const isolated = ['STACK_STATE_DIR', 'STACK_CACHE_DIR', 'STACK_DATA_DIR', 'HOME', 'XDG_DATA_HOME'];
    const keys = [...isolated, 'STACK_E2E_WORK', 'CALLER_TOOL_STATE_DIR', 'LANG', 'STACK_E2E_KEEP_THIS'];
    // Capture only test-related paths, never credentials from the inherited environment.
    writeFileSync(path.join(dir, 'stack'), `#!/usr/bin/env python3\nimport os,json\njson.dump({k:os.environ.get(k) for k in ${JSON.stringify(keys)}},open(${JSON.stringify(capture)},'w'))\nprint('stack fixture')\n`, { mode: 0o755 });
    writeFileSync(path.join(dir, 'jq'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
    const result = await run('bash', ['tests/e2e/native.sh', path.join(dir, 'stack'), '__isolation_probe_missing'], {
      encoding: 'utf8', env: { ...process.env, ...Object.fromEntries([...isolated, 'CALLER_TOOL_STATE_DIR'].map(k => [k, '/sentinel'])),
        LANG: 'C', STACK_E2E_KEEP_THIS: 'kept', PATH: `${dir}:${process.env.PATH}` }
    });
    // No service scenario runs; the intentionally missing name ends after the version probe.
    assert.notEqual(result.status, 0);
    const env = JSON.parse(readFileSync(capture));
    work = path.dirname(env.STACK_E2E_WORK);
    for (const key of isolated) assert.ok(env[key]?.startsWith(`${work}/`), `${key}: ${env[key]}`);
    assert.equal(env.CALLER_TOOL_STATE_DIR, null, 'a variable the runner does not name reached Stack');
    assert.equal(env.LANG, 'C');
    assert.equal(env.STACK_E2E_KEEP_THIS, 'kept');
  } finally {
    if (work) rmSync(work, { recursive: true, force: true });
    rmSync(dir, { recursive: true, force: true });
  }
});

// A scratch e2e environment: STACK_E2E_* naming fresh directories, with `stack` on PATH being the
// shell script given (run with the arguments it was called with).
function e2eFixture(stackScript) {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-e2e-bound-'));
  for (const sub of ['bin', 'w', 't']) mkdirSync(path.join(dir, sub));
  writeFileSync(path.join(dir, 'bin', 'stack'), `#!/usr/bin/env bash\n${stackScript}\n`, { mode: 0o755 });
  const env = {
    ...process.env,
    STACK_E2E_BIN: path.join(dir, 'bin'), STACK_E2E_WORK: path.join(dir, 'w'), STACK_E2E_TMP: path.join(dir, 't'),
    STACK_E2E_ASSERT: path.resolve('tests/e2e/assert.sh'), STACK_E2E_WAIT_SECONDS: '2',
  };
  return { dir, env };
}

test('the loopback HTTP fixtures serve requests without reverse DNS', async () => {
  // Let each scenario write its real service command, then stop at compile before any downloads.
  const { dir, env } = e2eFixture('exit 42');
  try {
    // Inject only into the service process. Port zero avoids a port race. Handle one queued
    // request on the real listening socket in place of the infinite loop.
    writeFileSync(path.join(dir, 'sitecustomize.py'), `
import http.client, os, socket, socketserver
def forbidden(host):
    raise AssertionError("reverse DNS for " + host)
socket.getfqdn = socket.gethostbyaddr = forbidden
def serve_one(server):
    host, port = server.socket.getsockname()
    if host != "127.0.0.1" or (server.server_name, server.server_port) != (host, port):
        raise AssertionError("wrong bound address")
    client = http.client.HTTPConnection(host, port, timeout=5)
    client.request("GET", os.environ["TEST_URL"])
    server.handle_request()
    response = client.getresponse()
    if response.status != 200:
        raise AssertionError(response.status)
    print(response.read().decode())
socketserver.BaseServer.serve_forever = serve_one
`);
    for (const [scenario, manifest, url, expected] of [
      ['8-identity-probe', 'webid-probe-override/bundle.toml', '/identity', 'stack-test'],
      ['11-field-regressions', 'appR/stack.toml', '/sample.txt', 'fixture'],
      ['13-port-isolation', 'portP1/stack.toml', '/sample.txt', 'fixture'],
      ['14-run-logs-cursor', 'appQ/stack.toml', '/say/again/2', 'again\nagain\nok'],
    ]) {
      const made = await run('bash', [`tests/e2e/${scenario}.sh`], {
        env: { ...env, STACK_E2E_EXAMPLES: path.resolve('examples') }, timeout: 30000,
      });
      assert.equal(made.status, 42, made.stderr);
      const file = path.join(env.STACK_E2E_WORK, manifest);
      const cwd = path.dirname(file);
      const service = readFileSync(file, 'utf8').match(/^run = "([^"]+)"$/m);
      assert.ok(service, `missing service command in ${manifest}`);
      const command = service[1].replace('{{bundle_dir}}', '.');
      if (url === '/sample.txt') writeFileSync(path.join(cwd, 'sample.txt'), 'fixture');
      const probe = await run('sh', ['-c', command], {
        cwd, env: { PATH: env.PATH, PYTHONPATH: dir, PORT: '0', STACK_IDENTITY_WEB: 'stack-test', TEST_URL: url }, timeout: 15000,
      });
      assert.equal(probe.status, 0, `${scenario}: ${probe.stderr}`);
      assert.equal(probe.stdout.replace(/^Serving HTTP .*\n/, ''), expected + '\n', scenario);
      if (manifest.endsWith('bundle.toml')) assert.ok(!existsSync(path.join(cwd, '__pycache__')), 'server changed its locked bundle');
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a not_ready timeout without a completed probe cannot pass the identity scenario', async () => {
  // Both warm starts, status and exec give the expected answers. Only the refused up
  // omits the probe, and its error alone cannot distinguish that from a real refusal.
  const { dir, env } = e2eFixture(`case "$1" in
    compile) echo '{"data":{"ports":{"web":21111}}}' ;;
    up)
      if [[ "$2" == --timeout ]]; then
        echo '{"ok":false,"error":{"code":"timed_out","details":[{"cause":{"code":"not_ready","details":[{"service":"web"}]}}]}}'
        exit 1
      fi
      echo '{"ok":true,"data":{"checks":[{"ready":true,"identity":"instance","service":"web","port":22222}]}}' ;;
    status|exec)
      if [[ "$PWD" == */appF ]]; then echo stack-test; exit 0; fi
      reason="identity probe reached a different instance (reported 'stack-test')"
      if [[ "$1" == status ]]; then
        jq -n --arg reason "$reason" '{ok:true,data:{healthy:false,checks:[{service:"web",ready:false,reason_code:"wrong_instance",reason:$reason}]}}'
      else
        jq -n --arg reason "$reason" '{ok:false,error:{code:"service_unavailable",details:[{service:"web",reason:$reason}]}}'
      fi
      exit 1 ;;
    *) exit 99 ;;
  esac`);
  try {
    const result = await run('bash', ['tests/e2e/8-identity-probe.sh'], {
      env: { ...env, STACK_E2E_EXAMPLES: path.resolve('examples') },
    });
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /up never completed an identity probe/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// Whether a process with this PID exists.
function exists(pid) { try { process.kill(pid, 0); return true; } catch { return false; } }

// Whether the file lists PIDs (each line's first word) and every one is gone.
function allGone(file) {
  const pids = existsSync(file) ? readFileSync(file, 'utf8').split('\n').filter(Boolean).map(line => Number(line.split(' ')[0])) : [];
  return pids.length > 0 && pids.every(pid => Number.isInteger(pid) && pid > 0 && !exists(pid));
}

// A client that ignores both its input's end and TERM, and first appends its PID and start time
// to the file, as `record_pid` does.
const stalledClient = (file) => `bash -c 'trap "" TERM; echo $$ $(ps -o lstart= -p $$) >>${file}; for ((i=0; i<300; i++)); do sleep 0.2; done'`;

// Run BODY in bash after sourcing assert.sh, with a `diagnose` that prints DIAGNOSIS.
function probeIn(env, body) {
  return run('bash', ['-c', `source "$STACK_E2E_ASSERT"; diagnose() { echo DIAGNOSIS; }; ${body}`],
    { encoding: 'utf8', env, timeout: 30000 });
}

// Resolve once the file exists, or reject after the limit.
async function appeared(file, ms = 10000) {
  for (const deadline = Date.now() + ms; Date.now() < deadline; await new Promise(r => setTimeout(r, 50))) {
    if (existsSync(file) && readFileSync(file, 'utf8').includes('\n')) return;
  }
  throw new Error(`${file} never appeared`);
}

test.alone('within stops a stalled client, shows the diagnosis and fails within its bound', async () => {
  const { dir, env } = e2eFixture('exit 0');
  try {
    const pids = path.join(dir, 'stalled.pids');
    const stalled = stalledClient(pids);
    const started = Date.now();
    const result = await probeIn(env, `within 1 ${stalled} </dev/null; echo unreachable`);
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /DIAGNOSIS[\s\S]*FAIL: still running after 1s, stopped: bash -c/);
    assert.doesNotMatch(result.stdout, /unreachable/);
    assert.ok(Date.now() - started < 10000, 'within outlived its bound');
    assert.ok(allGone(pids), 'the stalled client survived');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('eventually reports a timeout, within preserves IO and status, and exit stops tracked processes', async () => {
  const { dir, env } = e2eFixture('exit 0');
  try {
    const probe = (body) => probeIn(env, body);
    let result = await probe(`eventually 1 'the file appeared' test -e ${path.join(dir, 'never')}`);
    assert.equal(result.status, 1);
    assert.match(result.stderr, /DIAGNOSIS[\s\S]*FAIL: the file appeared \(not within 1s\)/);

    // Within its bound a command keeps its input, output and status.
    result = await probe(`out=$(echo in | within 5 cat); [[ $out == in ]] || exit 9; within 5 sh -c 'exit 3' || echo "status $?"`);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout, 'status 3\n');

    // A refusal run under `within` is checked quietly: no ERR-trap report from its failing return.
    result = await probe(`expect_error usage within 5 sh -c 'echo "{\\"ok\\":false,\\"error\\":{\\"code\\":\\"usage\\"}}"; exit 2'`);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stderr, '');

    // Whatever way a scenario ends, what it tracked is stopped, and its exit status kept.
    const tracked = path.join(dir, 'tracked.pids');
    result = await probe(`${stalledClient(tracked)} & track $!; track_pids ${tracked}; sleep 0.5; exit 7`);
    assert.equal(result.status, 7);
    assert.ok(allGone(tracked), 'a tracked process outlived the scenario');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a nested git init cannot reconfigure the repository running the harness', async () => {
  const { dir, env } = e2eFixture('exit 0');
  try {
    const caller = path.join(dir, 'caller');
    const git = path.join(caller, '.git');
    const config = path.join(git, 'config');
    execFileSync('git', ['init', '-q', caller], { env: { HOME: dir, PATH: process.env.PATH } });
    const before = readFileSync(config, 'utf8');
    const result = await probeIn({
      ...env, GIT_DIR: git, GIT_COMMON_DIR: git, GIT_WORK_TREE: dir, GIT_INDEX_FILE: path.join(dir, 'index'),
    }, 'git -C "$STACK_E2E_WORK" init -q');
    assert.equal(result.status, 0, result.stderr);
    assert.equal(readFileSync(config, 'utf8'), before);
    assert.ok(existsSync(path.join(env.STACK_E2E_WORK, '.git', 'HEAD')));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('scenario 15 stops an MCP server that never finishes after its input ends, and reports it', async () => {
  // compile and install succeed; mcp ignores its input's end and TERM.
  const { dir, env } = e2eFixture(`case "$1" in mcp) trap '' TERM; echo $$ >>"$STACK_E2E_TMP/fake.pids"; while :; do sleep 0.2; done ;; esac`);
  try {
    const started = Date.now();
    const result = await run('bash', ['tests/e2e/15-mcp-eof.sh'], { encoding: 'utf8', env: { ...env, STACK_E2E_MCP_SECONDS: '2' }, timeout: 60000 });
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /--- .*mcp-order[\s\S]*FAIL: still running after 2s, stopped: stack mcp/);
    assert.ok(Date.now() - started < 30000, 'the scenario outlived its bound');
    assert.ok(allGone(path.join(dir, 't', 'fake.pids')), 'the stalled server survived the scenario');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('scenario 14 stops a stalled run call and reports it', async () => {
  // compile and up succeed with one ready service; run ignores TERM and never ends.
  const { dir, env } = e2eFixture(`case "$1" in
  up) mkdir -p .stack; printf '{"provider":{"state_dir":"%s"}}' "$PWD/.stack" >.stack/session.json
      echo '{"ok":true,"data":{"checks":[{"service":"talk","ready":true,"port":9}]}}' ;;
  run) trap '' TERM; echo $$ >>"$STACK_E2E_TMP/fake.pids"; while :; do sleep 0.2; done ;;
esac`);
  try {
    const started = Date.now();
    const result = await run('bash', ['tests/e2e/14-run-logs-cursor.sh'], { encoding: 'utf8', env: { ...env, STACK_E2E_CALL_SECONDS: '2' }, timeout: 60000 });
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /FAIL: still running after 2s, stopped: stack run args --timeout 3 --json -q x/);
    assert.ok(Date.now() - started < 30000, 'the scenario outlived its bound');
    assert.ok(allGone(path.join(dir, 't', 'fake.pids')), 'the stalled call survived the scenario');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// Only the diagnostic listing is synthetic. The harness still tracks its jobs
// using the host's ps.
function snapshotFixture(dir, body) {
  const ps = execFileSync('sh', ['-c', 'command -v ps'], { encoding: 'utf8' }).trim();
  writeFileSync(path.join(dir, 'bin', 'ps'), `#!/bin/sh
if [ "$1" != -A ]; then exec "${ps}" "$@"; fi
${body}
`, { mode: 0o755 });
}

test.alone('scenario 16 keeps its warm-up failure and bounds a stuck ps', async () => {
  const { dir, env } = e2eFixture(`
    [[ "$*" == compile ]] && exit 0
    [[ "$*" == 'run warm' ]] || exit 99
    echo cold-start-failure >&2
    exit 37`);
  try {
    snapshotFixture(dir, 'exec sleep 30');
    const started = Date.now();
    const result = await run('bash', ['tests/e2e/16-task-deadline.sh'], { env, timeout: 15000 });
    assert.equal(result.status, 37, result.stderr);
    assert.match(result.stderr, /snapshot unavailable: ps exceeded 5s/);
    assert.equal(result.stderr.split('cold-start-failure').length - 1, 1, result.stderr);
    const elapsed = Date.now() - started;
    assert.ok(elapsed >= 5000 && elapsed < 10000, `snapshot ended after ${elapsed} ms`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test.alone('scenario 16 gives warm-up its own allowance and keeps stderr out of descendants', async () => {
  const { dir, env } = e2eFixture('');
  try {
    snapshotFixture(dir, `echo '80000001 5 80000001 123 S Mon Jan 1 00:00:00 2024 probe'
echo '80000002 5 80000002 123 Z Mon Jan 1 00:00:00 2024 worker'
echo '80000003 5 80000003 123 S Mon Jan 1 00:00:00 2024 in-session'
echo '80000004 5 80000004 0 S Mon Jan 1 00:00:00 2024 unrelated'`);
    writeFileSync(path.join(dir, 'bin', 'stack'), `#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path
tmp = Path(os.environ['STACK_E2E_TMP'])
args = sys.argv[1:]
def identity(fd):
    s = os.fstat(fd)
    return str((s.st_dev, s.st_ino))
if args == ['compile']:
    (tmp / 'stderr').write_text(identity(2))
    sys.exit(0)
original = (tmp / 'stderr').read_text()
for fd in range(3, 64):
    try:
        if identity(fd) == original:
            (tmp / 'leak').write_text(str((args, fd)))
            sys.exit(99)
    except OSError:
        pass
if args == ['run', 'warm']:
    time.sleep(2.5)
    sys.exit(0)
if args == ['mcp']:
    messages = [json.loads(line) for line in sys.stdin]
    assert messages[-1]['params']['arguments']['timeout_secs'] == 3
    print('{"id":2,"result":{"isError":true}}')
    sys.exit(0)
probe = os.environ['PROBE']
assert args == ['run'] + (['--json'] if probe == 'json' else []) + ['--timeout', '3s', 'probe']
base = 'deadline-' + probe
(tmp / base).write_text('began\\nbegan-worker\\n')
(tmp / (base+'.proc')).write_text('80000001 80000001 5 fixture\\n')
(tmp / (base+'.worker.proc')).write_text('80000002 80000002 80000001 fixture\\n')
print('session cleanup confirmed' if probe == 'plain' else
    '{"error":{"code":"timed_out","details":[{"timed_out":true,"cleanup":{"status":"confirmed"}}]}}')
sys.exit(124)
`);
    const result = await run('bash', ['tests/e2e/16-task-deadline.sh'], {
      env: { ...env, STACK_E2E_CALL_SECONDS: '2', STACK_E2E_WARMUP_SECONDS: '8' }, timeout: 15000,
    });
    assert.equal(result.status, 1, result.stderr);
    assert.ok(!existsSync(path.join(dir, 't', 'leak')), 'a saved stderr descriptor reached Stack');
    assert.match(result.stderr, /FAIL: mcp:/);
    assert.match(result.stderr, /80000002 5 80000002 123 Z .* worker/);
    assert.match(result.stderr, /80000003 .* in-session/);
    assert.doesNotMatch(result.stderr, /unrelated/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test.alone('within forgets a client once it ends, and stop_child ends one that ignores TERM', async () => {
  const { dir, env } = e2eFixture('exit 0');
  try {
    // A client that ended, successfully or not, is no longer tracked.
    let result = await probeIn(env, `within 5 true; within 5 sh -c 'exit 3' || true; out=$(within 5 true); ls -A "$E2E_TRACKED"; echo end`);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout, 'end\n');

    // stop_child sends TERM, then KILL, collects the child and forgets it, within its grace.
    const pids = path.join(dir, 'child.pids');
    const started = Date.now();
    result = await probeIn(env, `${stalledClient(pids)} & child=$!; track $child
      until [[ -s ${pids} ]]; do sleep 0.1; done
      stop_child $child
      if alive $child "$(started $child)"; then echo survived; fi
      ls -A "$E2E_TRACKED"; echo end`);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout, 'end\n');
    assert.ok(Date.now() - started < 10000, 'stop_child outlived its grace');
    assert.ok(allGone(pids), 'the child that ignores TERM survived');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('cleanup signals a recorded PID only while the same process holds it', async () => {
  const { dir, env } = e2eFixture('exit 0');
  // A scratch process standing in for one that took a PID after a tracked process ended.
  const bystander = spawn('sleep', ['60'], { stdio: 'ignore' });
  try {
    const recorded = path.join(dir, 'recorded.pids');
    const stale = 'Thu Jan 1 00:00:00 1970';
    writeFileSync(recorded, `${bystander.pid} ${stale}\n`);
    const result = await probeIn(env, `${stalledClient(recorded)} & track_pids ${recorded}
      track ${bystander.pid}; echo '${stale}' >"$E2E_TRACKED/${bystander.pid}"
      until [[ $(wc -l <${recorded}) -ge 2 ]]; do sleep 0.1; done; exit 5`);
    assert.equal(result.status, 5, result.stderr);
    const stalled = Number(readFileSync(recorded, 'utf8').trim().split('\n')[1].split(' ')[0]);
    assert.ok(!exists(stalled), 'the recorded process survived');
    assert.ok(exists(bystander.pid), 'cleanup signalled a process that took a recorded PID');
  } finally {
    bystander.kill('SIGKILL');
    rmSync(dir, { recursive: true, force: true });
  }
});

test('cleanup checks identity before both signals and never revisits a PID it saw exit', async () => {
  const { dir, env } = e2eFixture('exit 0');
  try {
    // The PID names cannot identify real processes. One was stale to begin with, one
    // disappears and one changes hands while the last process ignores TERM.
    const result = await probeIn(env, `
      started() {
        echo "$1" >>"$T/inspected"
        if [[ "$1" == reused && -e "$T/ticks" ]]; then echo new; else echo old; fi
      }
      kill() {
        if [[ "$1" == -0 ]]; then [[ "$2" != gone ]]; else echo "$*"; fi
      }
      sleep() { echo "$1" >>"$T/ticks"; }
      halt stale earlier gone old reused old stubborn old`);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout, '-TERM gone\n-TERM reused\n-TERM stubborn\n-KILL stubborn\n');
    assert.equal(readFileSync(path.join(env.STACK_E2E_TMP, 'ticks'), 'utf8'), '0.1\n'.repeat(20));
    assert.equal(readFileSync(path.join(env.STACK_E2E_TMP, 'inspected'), 'utf8'), 'stale\ngone\nreused\nstubborn\nreused\nstubborn\n');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// Run CALL (STALLED naming a client that ignores TERM) in a scenario shell, send TERM once the
// client runs, to the shell alone or to its process group as a terminal or CI cancel does, and
// return how the shell ended, how long after the signal, and whether the client is gone.
async function cancel(call, group) {
  const { dir, env } = e2eFixture('exit 0');
  const output = path.join(dir, 'stdout');
  const stdoutFile = openSync(output, 'w');
  try {
    const pids = path.join(dir, 'cancelled.pids');
    const shell = spawn('bash', ['-c', `source "$STACK_E2E_ASSERT"; ${call.replace('STALLED', () => stalledClient(pids))}; echo unreachable`],
      { env, stdio: ['ignore', stdoutFile, 'ignore'], detached: true, timeout: 45000, killSignal: 'SIGKILL' });
    const ended = new Promise(resolve => shell.on('exit', (code, signal) => resolve({ code, signal })));
    await appeared(pids);
    const [client] = readFileSync(pids, 'utf8').trim().split(/\s+/);
    // A PID written by the client can precede the parent's track call. Send the signal only
    // once within has entered its tracked wait, which is the phase this test exercises.
    await appeared(path.join(env.STACK_E2E_TMP, `tracked.${shell.pid}`, client));
    const started = Date.now();
    process.kill(group ? -shell.pid : shell.pid, 'SIGTERM');
    const { code, signal } = await ended;
    return { code, signal, seconds: (Date.now() - started) / 1000, stdout: readFileSync(output, 'utf8'), gone: allGone(pids) };
  } finally {
    closeSync(stdoutFile);
    rmSync(dir, { recursive: true, force: true });
  }
}

// Bash runs the EXIT trap, then ends by the signal.
const cancelled = ({ code, signal }) => signal === 'SIGTERM' || code === 143;

test.alone('a scenario cancelled while within waits stops the client', async () => {
  for (const call of ['within 30 STALLED', 'out=$(within 30 STALLED)', 'echo | within 30 STALLED >/dev/null']) {
    const result = await cancel(call, true);
    assert.ok(cancelled(result) && !/unreachable/.test(result.stdout), `${call}: ${JSON.stringify(result)}`);
    assert.ok(result.seconds < 10, `${call}: cleanup outlived its grace: ${result.seconds}s`);
    assert.ok(result.gone, `${call}: the client survived the cancelled scenario`);
  }
  // A signal to the scenario's shell alone is taken at once while within runs in that shell.
  const result = await cancel('within 30 STALLED', false);
  assert.ok(cancelled(result) && result.seconds < 10 && result.gone, JSON.stringify(result));
});

test('a cancelled shell waiting on a command substitution exits after within stops the client', async () => {
  // Bash takes the signal after both within's polling and its stop grace.
  const result = await cancel('out=$(within 3 STALLED)', false);
  assert.ok(cancelled(result) && result.seconds < 20 && result.gone, JSON.stringify(result));
});

test('scenarios 14 and 15 stop a setup command that stalls, and report it', async () => {
  for (const [scenario, stalls] of [['14-run-logs-cursor', 'compile'], ['15-mcp-eof', 'install']]) {
    const { dir, env } = e2eFixture(`case "$1" in ${stalls}) trap '' TERM; echo $$ >>"$STACK_E2E_TMP/fake.pids"; while :; do sleep 0.2; done ;; esac`);
    try {
      const started = Date.now();
      const result = await run('bash', [`tests/e2e/${scenario}.sh`], { encoding: 'utf8', env: { ...env, STACK_E2E_SETUP_SECONDS: '1' }, timeout: 60000 });
      assert.equal(result.status, 1, result.stderr);
      assert.match(result.stderr, new RegExp(`FAIL: still running after 1s, stopped: stack ${stalls}`));
      assert.ok(Date.now() - started < 30000, `${scenario} outlived its bound`);
      assert.ok(allGone(path.join(dir, 't', 'fake.pids')), `${scenario}: the stalled ${stalls} survived`);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

test('native runner stops a stalled down during cleanup, keeps its output and fails the run', async () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-harness-'));
  let work;
  try {
    const pids = path.join(dir, 'stalled.pids');
    const hang = `trap '' TERM; echo $$ >>${pids}; while :; do sleep 0.2; done`;
    // --version leaves one fixture checkout for cleanup.
    writeFileSync(path.join(dir, 'stack'), `#!/usr/bin/env bash
case "$*" in
  --version) mkdir -p "$STACK_E2E_WORK/appZ"; touch "$STACK_E2E_WORK/appZ/stack.toml"; echo 'stack fixture' ;;
  *' down --json') echo 'down started'; ${hang} ;;
esac
`, { mode: 0o755 });
    writeFileSync(path.join(dir, 'jq'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
    const env = { ...process.env, PATH: `${dir}:${process.env.PATH}`, STACK_E2E_CLEANUP_SECONDS: '1' };
    delete env.STACK_E2E_REGISTRY;
    delete env.STACK_E2E_KEEP;
    const started = Date.now();
    // Scenario 5 is skipped without a registry, so the run itself passes.
    const result = await run('bash', ['tests/e2e/native.sh', path.join(dir, 'stack'), '5-oci'], { encoding: 'utf8', env, timeout: 60000 });
    work = result.stderr.match(/work dir kept: (\S+)/)?.[1];
    assert.match(result.stdout, /5-oci: SKIPPED/);
    assert.equal(result.status, 1, result.stderr);
    assert.ok(work, result.stderr);
    const log = 'cleanup-down-appZ.out';
    assert.match(result.stderr, /cleanup: still running after 1s, stopped:/);
    assert.ok(result.stderr.includes(`--- ${path.join(work, log)}\ndown started`));
    assert.equal(readFileSync(path.join(work, log), 'utf8'), 'down started\n');
    assert.ok(Date.now() - started < 30000, 'cleanup outlived its bound');
    assert.ok(allGone(pids), 'the stalled down survived cleanup');
  } finally {
    if (work) rmSync(work, { recursive: true, force: true });
    rmSync(dir, { recursive: true, force: true });
  }
});

test('the clean-machine smoke stops a stalled Stack that ignores TERM, itself and not a wrapper, and fails', async () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-smoke-bound-'));
  let work;
  try {
    const pids = path.join(dir, 'stalled.pids');
    // setup ignores TERM and never ends, after recording its PID and its parent's.
    writeFileSync(path.join(dir, 'stack'), `#!/usr/bin/env bash
case "$*" in
  --version) echo 'stack fixture' ;;
  '--json setup') trap '' TERM; echo "$$ $PPID" >>${pids}; while :; do sleep 0.2; done ;;
esac
`, { mode: 0o755 });
    const started = Date.now();
    const result = await run('bash', ['tests/e2e/clean-machine.sh', path.join(dir, 'stack')],
      { encoding: 'utf8', env: { ...process.env, STACK_SMOKE_SECONDS: '1' }, timeout: 60000 });
    work = result.stderr.match(/work dir kept: (\S+)/)?.[1];
    assert.equal(result.status, 1, result.stderr);
    assert.ok(work, result.stderr);
    assert.match(result.stderr, /stack --json setup: still running after 1s, stopped/);
    assert.match(result.stderr, /FAIL: stack setup did not succeed/);
    assert.ok(Date.now() - started < 30000, 'the smoke outlived its bound');
    const [pid, parent] = readFileSync(pids, 'utf8').trim().split(' ').map(Number);
    // Stack's parent is the smoke's own shell: no subshell or env between them to survive it.
    assert.equal(parent, result.pid, 'the stalled Stack was not the smoke\'s background job itself');
    assert.ok(allGone(pids), 'the stalled Stack survived the smoke');
    // Nothing started from the fixture's directory (Stack, or a wrapper naming it) outlives the run.
    const survivors = execFileSync('ps', ['-A', '-o', 'pid=,command='], { encoding: 'utf8' })
      .split('\n').filter(line => line.includes(dir));
    assert.deepEqual(survivors, [], `processes outlived the smoke (stalled Stack ${pid})`);
  } finally {
    if (work) rmSync(work, { recursive: true, force: true });
    rmSync(dir, { recursive: true, force: true });
  }
});

// A fake Stack whose `--json setup` starts a client that ignores TERM, in the background without
// detaching, then waits for it: Stack itself ends on TERM, and what it started does not. Each
// appends its PID and process group to LEADER and CHILD; Stack also its parent's group.
const leaderWithChild = (dir) => `#!/usr/bin/env bash
case "$*" in
  --version) echo 'stack fixture' ;;
  '--json setup')
    bash -c 'trap "" TERM; echo "$$ $(ps -o pgid= -p $$)" >>${dir}/child.pids; while :; do sleep 0.2; done' &
    echo "$$ $(ps -o pgid= -p $$) $(ps -o pgid= -p $PPID)" >>${dir}/leader.pids
    wait ;;
esac
`;

// Each line of the file, as numbers.
const fields = (file) => readFileSync(file, 'utf8').trim().split(/\s+/).map(Number);

// Assert Stack led a process group of its own, apart from the smoke's, holding the client it
// started, and that neither they nor anything started from the fixture's directory survived.
function assertGroupStopped(dir) {
  const [leader, leaderGroup, runnerGroup] = fields(path.join(dir, 'leader.pids'));
  const [child, childGroup] = fields(path.join(dir, 'child.pids'));
  assert.equal(leaderGroup, leader, 'Stack did not lead a process group of its own');
  assert.notEqual(runnerGroup, leader, 'Stack shared the smoke\'s process group');
  assert.equal(childGroup, leader, 'the client Stack started was not in Stack\'s group');
  assert.ok(!exists(leader) && !exists(child), `Stack ${leader} or its client ${child} survived the smoke`);
  const survivors = execFileSync('ps', ['-A', '-o', 'pid=,command='], { encoding: 'utf8' })
    .split('\n').filter(line => line.includes(dir));
  assert.deepEqual(survivors, [], 'processes outlived the smoke');
}

test('the clean-machine smoke stops what a stalled Stack started in its group, though Stack ends on TERM and that ignores it', async () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-smoke-group-'));
  let work;
  try {
    writeFileSync(path.join(dir, 'stack'), leaderWithChild(dir), { mode: 0o755 });
    const started = Date.now();
    const result = await run('bash', ['tests/e2e/clean-machine.sh', path.join(dir, 'stack')],
      { encoding: 'utf8', env: { ...process.env, STACK_SMOKE_SECONDS: '1' }, timeout: 60000 });
    work = result.stderr.match(/work dir kept: (\S+)/)?.[1];
    assert.equal(result.status, 1, result.stderr);
    assert.ok(work, result.stderr);
    assert.match(result.stderr, /stack --json setup: still running after 1s, stopped/);
    assert.doesNotMatch(result.stderr, /still has members after KILL/);
    assert.ok(Date.now() - started < 30000, 'the smoke outlived its bound');
    assertGroupStopped(dir);
  } finally {
    if (work) rmSync(work, { recursive: true, force: true });
    rmSync(dir, { recursive: true, force: true });
  }
});

test('the clean-machine smoke, interrupted while Stack runs, stops Stack\'s group and fails', async () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-smoke-cancel-'));
  let work;
  try {
    writeFileSync(path.join(dir, 'stack'), leaderWithChild(dir), { mode: 0o755 });
    const smoke = spawn('bash', ['tests/e2e/clean-machine.sh', path.join(dir, 'stack')],
      { env: { ...process.env, STACK_SMOKE_SECONDS: '60' }, stdio: ['ignore', 'ignore', 'pipe'] });
    let stderr = '';
    smoke.stderr.on('data', chunk => { stderr += chunk; });
    const ended = new Promise(resolve => smoke.on('exit', (code, signal) => resolve({ code, signal })));
    await appeared(path.join(dir, 'child.pids'));
    await appeared(path.join(dir, 'leader.pids'));
    const started = Date.now();
    // To the smoke alone: Stack, in a group of its own, is reached only through the smoke's cleanup.
    process.kill(smoke.pid, 'SIGTERM');
    const { code, signal } = await ended;
    work = stderr.match(/work dir kept: (\S+)/)?.[1];
    // The cleanup fails the run whenever it had a Stack command to stop.
    assert.equal(code, 1, `${signal} ${stderr}`);
    assert.ok(work, stderr);
    assert.ok(Date.now() - started < 15000, 'the cancelled smoke outlived its grace');
    assertGroupStopped(dir);
  } finally {
    if (work) rmSync(work, { recursive: true, force: true });
    rmSync(dir, { recursive: true, force: true });
  }
});

// A fake Stack that passes every step of the smoke, with TCP listeners standing in for Postgres
// and Redis, except that its first down behaves as FAULT says. Every call is appended to DIR/calls.
function passingStack(dir, fault) {
  writeFileSync(path.join(dir, 'listener.js'), `const fs = require('fs');
const server = require('net').createServer(socket => socket.end()).listen(0, '127.0.0.1', () => {
  fs.writeFileSync(process.argv[2] + '.new', String(server.address().port));
  fs.renameSync(process.argv[2] + '.new', process.argv[2]);
});
`);
  const ok = (data) => `echo '{"ok":true,"data":${data}}'`;
  const versions = '[{"kind":"service","name":"postgres","tool":"postgres","resolved":"17.12"},{"kind":"service","name":"redis","tool":"valkey","resolved":"8.1.12"}]';
  return `#!/usr/bin/env bash
d=${dir}
echo "$*" >>"$d/calls"
store="$HOME/.local/share/stack/store"
start_listener() {
  '${process.execPath}' "$d/listener.js" "$d/$1.port" </dev/null >/dev/null 2>&1 &
  echo $! >"$d/$1.pid"
  until [ -s "$d/$1.port" ]; do sleep 0.05; done
}
stop_listeners() {
  local s pid tries
  for s in postgres redis; do
    pid=$(cat "$d/$s.pid"); tries=0
    kill -KILL "$pid" 2>/dev/null || true
    while kill -0 "$pid" 2>/dev/null && [ "$tries" -lt 100 ]; do sleep 0.05; tries=$((tries + 1)); done
  done
}
first_down() { [ "$(grep -cx -- '--json down' "$d/calls")" -eq 1 ]; }
case "$*" in
  --version) echo 'stack fixture' ;;
  '--json setup') ${ok('{"installed":false}')} ;;
  '--json doctor'|'--json compile --locked') ${ok('{}')} ;;
  '--json compile') : >stack.lock; ${ok(`{"versions":${versions}}`)} ;;
  '--json install')
    mkdir -p "$store/postgres" "$store/valkey"
    ${ok(`{"steps":[{"step":"install","detail":{"installed":["valkey@8.1.12","postgres@17.12"]}}],"versions":${versions}}`)} ;;
  '--json up --timeout 10m')
    start_listener postgres; start_listener redis
    printf '{"ok":true,"data":{"checks":[{"service":"postgres","ready":true,"identity":"instance","pid":%s,"port":%s},{"service":"redis","ready":true,"identity":"instance","pid":%s,"port":%s}]}}\\n' \
      "$(cat "$d/postgres.pid")" "$(cat "$d/postgres.port")" "$(cat "$d/redis.pid")" "$(cat "$d/redis.port")" ;;
  '--json exec --require-all -- sh -c '*)
    printf '{"ok":true,"data":{"exit_code":0,"stdout":"42\\\\nPONG\\\\npostgresql://postgres@127.0.0.1:%s/postgres\\\\nredis://127.0.0.1:%s\\\\n"}}\\n' "$(cat "$d/postgres.port")" "$(cat "$d/redis.port")" ;;
  '--json exec -- sh -c command -v psql; command -v redis-cli')
    printf '{"ok":true,"data":{"exit_code":0,"stdout":"%s\\\\n%s\\\\n"}}\\n' "$store/postgres/bin/psql" "$store/valkey/bin/redis-cli" ;;
  'run smoke') printf '42\\nPONG\\n' ;;
  '--json down')
    fault=${fault}
    first_down || fault=none
    case "$fault" in
      fails) echo '{"ok":false,"error":{"code":"start_failed"}}'; exit 1 ;;
      unconfirmed) stop_listeners; ${ok('{"confirmed":false}')} ;;
      leaves-listener) ${ok('{"confirmed":true}')} ;;
      *) stop_listeners; ${ok('{"confirmed":true}')} ;;
    esac ;;
  '--json status')
    if [ "${fault}" = healthy-status ]; then ${ok('{"session":{},"healthy":true}')}; else ${ok('{"session":null,"healthy":false}')}; fi ;;
  *) echo "unexpected: $*" >&2; exit 64 ;;
esac
`;
}

// The smoke fails, after its own down, when Stack ran a retired tool or left one of its files.
// The fake finds the retired tools' names as the stand-ins first on its PATH (all but `standin`).
for (const [misdeed, says, script] of [
  ['runs a retired tool', /Stack ran a retired tool/, 'for f in "${PATH%%:*}"/*; do [ "${f##*/}" = standin ] || "$f" --version || true; done'],
  ['leaves a retired tool\'s directory', /files of a retired tool were left: .*\/home\/\.config\//, 'for f in "${PATH%%:*}"/*; do [ "${f##*/}" = standin ] || mkdir -p "$HOME/.config/${f##*/}"; done'],
]) {
  test(`the clean-machine smoke fails when Stack ${misdeed}`, async () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'stack-smoke-retired-'));
    let work;
    try {
      // The misdeed happens during doctor; everything else passes.
      const stack = passingStack(dir, 'none').replace(`'--json doctor'|'--json compile --locked')`, `'--json doctor') ${script} 2>/dev/null; echo '{"ok":true,"data":{}}' ;;\n  '--json compile --locked')`);
      writeFileSync(path.join(dir, 'stack'), stack, { mode: 0o755 });
      const result = await run('bash', ['tests/e2e/clean-machine.sh', path.join(dir, 'stack')],
        { encoding: 'utf8', env: { ...process.env, STACK_SMOKE_SECONDS: '20' }, timeout: 60000 });
      work = result.stderr.match(/work dir kept: (\S+)/)?.[1];
      assert.equal(result.status, 1, result.stderr);
      assert.match(result.stderr, says);
    } finally {
      if (work) { await run('chmod', ['-R', 'u+w', work]); rmSync(work, { recursive: true, force: true }); }
      rmSync(dir, { recursive: true, force: true });
    }
  });
}

const faults = { none: '', fails: 'fails', unconfirmed: 'is not confirmed', 'leaves-listener': 'leaves the service processes and ports',
  'healthy-status': 'leaves status healthy' };
for (const [fault, says] of Object.entries(faults)) {
  test(`the clean-machine smoke ${fault === 'none' ? 'passes, with one down' : `runs its own down after a first down that ${says}`}`, async () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'stack-smoke-down-'));
    let work;
    try {
      writeFileSync(path.join(dir, 'stack'), passingStack(dir, fault), { mode: 0o755 });
      const result = await run('bash', ['tests/e2e/clean-machine.sh', path.join(dir, 'stack')],
        { encoding: 'utf8', env: { ...process.env, STACK_SMOKE_SECONDS: '20' }, timeout: 60000 });
      work = result.stderr.match(/work dir kept: (\S+)/)?.[1];
      const downs = readFileSync(path.join(dir, 'calls'), 'utf8').split('\n').filter(line => line === '--json down');
      if (fault === 'none') {
        assert.equal(result.status, 0, result.stderr);
        assert.match(result.stdout, /clean-machine smoke passed/);
        assert.equal(downs.length, 1);
      } else {
        assert.equal(result.status, 1, result.stderr);
        assert.ok(work, result.stderr);
        assert.match(result.stderr, /FAIL: /);
        assert.equal(downs.length, 2, 'the smoke did not run its own down after the failed check');
        assert.ok(existsSync(path.join(work, 'out', 'cleanup-down.out')));
      }
      for (const service of ['postgres', 'redis']) {
        assert.ok(!exists(Number(readFileSync(path.join(dir, `${service}.pid`), 'utf8'))), `the ${service} listener survived`);
      }
    } finally {
      if (work) rmSync(work, { recursive: true, force: true });
      rmSync(dir, { recursive: true, force: true });
    }
  });
}

// The shard lists, as tests/e2e/native-shards.sh names them.
const shardsScript = readFileSync('tests/e2e/native-shards.sh', 'utf8');
const listed = name => shardsScript.match(new RegExp(`^${name}=\\(([^)]*)\\)`, 'm'))[1].split(/\s+/).filter(Boolean);
const EXCLUSIVE = listed('exclusive');
const SHARD_A = [...listed('parallel_a'), ...EXCLUSIVE];
const SHARD_B = ['8-fixture-b', '10-fixture-b', '12-fixture-b', '14-fixture-b'];

// A scratch copy of the native runners whose scenario files are fixtures: each logs to
// $STACK_E2E_FIXTURE_LOG a `begin` (its PID, Stack state, work and HOME directories) and an `end` event,
// sleeps $STACK_E2E_FIXTURE_SECONDS (B's $STACK_E2E_FIXTURE_B_SECONDS), runs $STACK_E2E_FIXTURE_HOOK when it is
// $STACK_E2E_FIXTURE_HOOK_AT, leaves a checkout whose `down` stalls when it is $STACK_E2E_FIXTURE_STALL_AT, and fails
// when it is $STACK_E2E_FIXTURE_FAIL. Only `stack` is stubbed.
function shardFixture(names = [...SHARD_A, ...SHARD_B]) {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-shards-'));
  const tree = path.join(dir, 'tree');
  const bin = path.join(dir, 'bin');
  mkdirSync(path.join(tree, 'tests/e2e'), { recursive: true });
  mkdirSync(bin);
  for (const script of ['native.sh', 'native-shards.sh']) copyFileSync(`tests/e2e/${script}`, path.join(tree, 'tests/e2e', script));
  for (const name of names) writeFileSync(path.join(tree, 'tests/e2e', `${name}.sh`), `#!/usr/bin/env bash
set -euo pipefail
name=$(basename "$0" .sh)
now() { perl -MTime::HiRes=time -e 'printf "%.3f", time'; }
printf '{"event":"begin","name":"%s","at":%s,"pid":%s,"state":"%s","work":"%s","home":"%s"}\\n' \\
  "$name" "$(now)" "$$" "$STACK_STATE_DIR" "$STACK_E2E_WORK" "$HOME" >>"$STACK_E2E_FIXTURE_LOG"
echo "fixture $name"
case "$name" in *-fixture-b) sleep "\${STACK_E2E_FIXTURE_B_SECONDS:-0.2}" ;; *) sleep "\${STACK_E2E_FIXTURE_SECONDS:-0.2}" ;; esac
if [ "$name" = "\${STACK_E2E_FIXTURE_HOOK_AT:-}" ]; then eval "$STACK_E2E_FIXTURE_HOOK"; fi
if [ "$name" = "\${STACK_E2E_FIXTURE_STALL_AT:-}" ]; then mkdir -p "$STACK_E2E_WORK/app-stall"; : >"$STACK_E2E_WORK/app-stall/stack.toml"; fi
printf '{"event":"end","name":"%s","at":%s}\\n' "$name" "$(now)" >>"$STACK_E2E_FIXTURE_LOG"
[ "$name" != "\${STACK_E2E_FIXTURE_FAIL:-}" ]
`);
  writeFileSync(path.join(bin, 'stack'), `#!/usr/bin/env bash
case "$*" in
  --version) echo 'stack fixture' ;;
  *'/app-stall/ down --json') while :; do sleep 0.2; done ;;
esac
`, { mode: 0o755 });
  const log = path.join(dir, 'log.jsonl');
  const env = { ...process.env, PATH: `${bin}:${process.env.PATH}`, STACK_E2E_FIXTURE_LOG: log, STACK_E2E_RESULTS: path.join(dir, 'results.jsonl'), STACK_E2E_CLEANUP_SECONDS: '1' };
  for (const key of ['STACK_E2E_REGISTRY', 'STACK_E2E_KEEP', 'STACK_E2E_EVIDENCE', 'STACK_E2E_STATE_DIR', 'STACK_E2E_WORK_DIR', 'STACK_E2E_GATE', 'STACK_E2E_GATE_ROLE', 'STACK_E2E_EXCLUSIVE']) delete env[key];
  const events = () => existsSync(log) ? readFileSync(log, 'utf8').split('\n').filter(Boolean).map(line => JSON.parse(line)) : [];
  const records = () => existsSync(env.STACK_E2E_RESULTS) ? readFileSync(env.STACK_E2E_RESULTS, 'utf8').split('\n').filter(Boolean).map(line => JSON.parse(line)) : [];
  // Whatever a run kept (it names it when it does not pass), and the scratch directory.
  const remove = output => {
    const kept = output.match(/kept: shared state and results (\S+); shard A (\S+); shard B (\S+)/);
    for (const d of kept ? kept.slice(1) : []) rmSync(d, { recursive: true, force: true });
    for (const [, d] of output.matchAll(/work dir kept: (\S+)/g)) rmSync(d, { recursive: true, force: true });
    rmSync(dir, { recursive: true, force: true });
  };
  return { dir, tree, env, events, records, remove, binary: path.join(bin, 'stack') };
}
const runShards = (f, extra = {}, timeout = 60000) =>
  run('bash', [path.join(f.tree, 'tests/e2e/native-shards.sh'), f.binary], { encoding: 'utf8', env: { ...f.env, ...extra }, timeout });
// Each scenario's [begin, end] times, by name; fails unless each began and ended once.
function spans(events, names) {
  const out = {};
  for (const name of names) {
    const begins = events.filter(e => e.event === 'begin' && e.name === name);
    const ends = events.filter(e => e.event === 'end' && e.name === name);
    assert.equal(begins.length, 1, `${name} began ${begins.length} times`);
    assert.equal(ends.length, 1, `${name} ended ${ends.length} times`);
    out[name] = [begins[0].at, ends[0].at];
  }
  return out;
}
const overlap = ([a0, a1], [b0, b1]) => a0 < b1 && b0 < a1;

test('native runner with no scenario arguments runs every scenario file, in its glob order', async () => {
  const names = ['1-first', '2-wrong-instance', '10-tenth', '9-ninth', '3-third'];
  const f = shardFixture(names);
  let output = '';
  try {
    const result = await run('bash', [path.join(f.tree, 'tests/e2e/native.sh'), f.binary], { encoding: 'utf8', env: f.env, timeout: 60000 });
    output = result.stdout + result.stderr;
    assert.equal(result.status, 0, output);
    const expected = execFileSync('bash', ['-c', 'cd "$1" && for t in [0-9]*-*.sh; do echo "${t%.sh}"; done', '_', path.join(f.tree, 'tests/e2e')],
      { encoding: 'utf8', env: f.env }).split('\n').filter(Boolean);
    assert.deepEqual(expected.toSorted(), names.toSorted());
    assert.deepEqual(f.events().filter(e => e.event === 'begin').map(e => e.name), expected);
    assert.deepEqual(f.records().map(r => r.scenario), expected);
  } finally {
    f.remove(output);
  }
});

test('native shards run at once on one Stack state, each in its own work directory, and exclusive scenarios alone', async () => {
  const f = shardFixture();
  let output = '';
  try {
    // B's scenarios outlast A's, so without the gate one would be running when each exclusive one starts.
    const result = await runShards(f, { STACK_E2E_FIXTURE_SECONDS: '0.3', STACK_E2E_FIXTURE_B_SECONDS: '1' });
    output = result.stdout + result.stderr;
    assert.equal(result.status, 0, output);
    const events = f.events();
    const at = spans(events, [...SHARD_A.filter(n => n !== '5-oci'), ...SHARD_B]);
    const begins = names => events.filter(e => e.event === 'begin' && names.includes(e.name));
    const [a, b] = [begins(SHARD_A), begins(SHARD_B)];
    assert.deepEqual(a.map(e => e.name), SHARD_A.filter(n => n !== '5-oci'));
    assert.deepEqual(EXCLUSIVE, ['13-port-isolation', '3-leases', '7-deleted-project']);
    assert.deepEqual(a.slice(-EXCLUSIVE.length).map(e => e.name), EXCLUSIVE);
    assert.equal(new Set([...a, ...b].map(e => e.state)).size, 1, 'the shards did not share one Stack state directory');
    for (const key of ['work', 'home']) {
      const [ours, theirs] = [new Set(a.map(e => e[key])), new Set(b.map(e => e[key]))];
      assert.ok(ours.size === 1 && theirs.size === 1 && [...ours][0] !== [...theirs][0], `${key}: ${[...ours]} and ${[...theirs]}`);
    }
    assert.ok(a.some(x => b.some(y => overlap(at[x.name], at[y.name]))), 'the shards never ran at the same time');
    for (const name of EXCLUSIVE) {
      for (const other of SHARD_B) assert.ok(at[other][1] <= at[name][0], `${name} ran before ${other} ended`);
    }
    // Every line of output is a shard's, and each shard reported its result.
    for (const line of result.stdout.split('\n').filter(Boolean)) assert.match(line, /^(\[A\] |\[B\] |shard A: exit 0; shard B: exit 0$)/);
    assert.match(result.stdout, /^\[A\] --- 13-port-isolation: passed$/m);
    assert.match(result.stdout, /^\[B\] --- 14-fixture-b: passed$/m);
    // One record per scenario file; scenario 5 skipped as native.sh skips it without a registry.
    const records = f.records();
    assert.deepEqual(records.map(r => r.scenario).toSorted(), [...SHARD_A, ...SHARD_B].toSorted());
    assert.deepEqual(records.find(r => r.scenario === '5-oci'), { scenario: '5-oci', result: 'skipped', reason: 'no OCI registry' });
    // A passing run removes both work directories and the shared state.
    for (const d of [...a, ...b].flatMap(e => [path.dirname(e.work), e.state])) assert.ok(!existsSync(d), `${d} survived`);
  } finally {
    f.remove(output);
  }
});

test('native shards keep the work directory of a shard that ended until the other ends', async () => {
  const f = shardFixture();
  let output = '';
  try {
    // B ends long before A's last scenario, which then looks for every work directory either shard used.
    const hook = 'grep -o \'"work":"[^"]*"\' "$STACK_E2E_FIXTURE_LOG" | cut -d\'"\' -f4 | while read -r w; do [ -d "$w" ] || echo "$w" >>"$STACK_E2E_FIXTURE_LOG.gone"; done';
    const result = await runShards(f, { STACK_E2E_FIXTURE_SECONDS: '0.3', STACK_E2E_FIXTURE_B_SECONDS: '0.05', STACK_E2E_FIXTURE_HOOK_AT: '7-deleted-project', STACK_E2E_FIXTURE_HOOK: hook });
    output = result.stdout + result.stderr;
    assert.equal(result.status, 0, output);
    const at = spans(f.events(), [...SHARD_B, '7-deleted-project']);
    assert.ok(SHARD_B.every(name => at[name][1] < at['7-deleted-project'][0]), 'shard B had not ended when A\'s last scenario ran');
    assert.ok(!existsSync(`${f.env.STACK_E2E_FIXTURE_LOG}.gone`), `removed while the other shard ran: ${existsSync(`${f.env.STACK_E2E_FIXTURE_LOG}.gone`) && readFileSync(`${f.env.STACK_E2E_FIXTURE_LOG}.gone`, 'utf8')}`);
  } finally {
    f.remove(output);
  }
});

test('native shards finish the exclusive scenarios even if B exits before installing its cleanup trap', async () => {
  const f = shardFixture();
  let output = '';
  try {
    const native = path.join(f.tree, 'tests/e2e/native.sh');
    writeFileSync(native, '[ "$STACK_E2E_GATE_ROLE" != follow ] || exit 17\n' + readFileSync(native, 'utf8'));
    const result = await runShards(f);
    output = result.stdout + result.stderr;
    assert.equal(result.status, 1, output);
    assert.match(result.stdout, /^shard A: exit 0; shard B: exit 17$/m);
    spans(f.events(), EXCLUSIVE);
    for (const name of SHARD_B) assert.ok(result.stderr.includes(`${name}: no result`), output);
  } finally {
    f.remove(output);
  }
});

// A shard that fails, at a scenario or only in its cleanup, fails the run; the other runs to its end.
for (const [shard, failing, other] of [['A', '13-port-isolation', SHARD_B], ['B', '10-fixture-b', SHARD_A.filter(n => n !== '5-oci')]]) {
  test(`native shards fail when shard ${shard} alone fails a scenario, and run the other to its end`, async () => {
    const f = shardFixture();
    let output = '';
    try {
      const result = await runShards(f, { STACK_E2E_FIXTURE_FAIL: failing });
      output = result.stdout + result.stderr;
      assert.equal(result.status, 1, output);
      assert.match(result.stdout, shard === 'A' ? /^shard A: exit 1; shard B: exit 0$/m : /^shard A: exit 0; shard B: exit 1$/m);
      spans(f.events(), other);
      assert.match(result.stderr, new RegExp(`^  ${failing}: .*"result":"failed"`, 'm'));
    } finally {
      f.remove(output);
    }
  });
  test(`native shards fail when shard ${shard} alone exits non-zero though every scenario passed`, async () => {
    const f = shardFixture();
    let output = '';
    try {
      // Its cleanup's down stalls: native.sh stops it and fails, after recording every scenario passed.
      const result = await runShards(f, { STACK_E2E_FIXTURE_STALL_AT: failing });
      output = result.stdout + result.stderr;
      assert.equal(result.status, 1, output);
      assert.match(result.stdout, shard === 'A' ? /^shard A: exit 1; shard B: exit 0$/m : /^shard A: exit 0; shard B: exit 1$/m);
      assert.match(result.stdout, /cleanup: still running after 1s, stopped/);
      assert.doesNotMatch(result.stderr, /did not report every scenario/);
      assert.equal(f.records().length, SHARD_A.length + SHARD_B.length);
      spans(f.events(), [...SHARD_A.filter(n => n !== '5-oci'), ...SHARD_B]);
    } finally {
      f.remove(output);
    }
  });
}

// What a scenario's hook does to its shard's results (before native.sh appends its own record),
// and what the run must then report. Both shards exit 0 in each.
const forged = {
  'drops a record': ['grep -v \'"10-fixture-b"\' "$STACK_E2E_RESULTS" >"$STACK_E2E_RESULTS.new" || true; mv "$STACK_E2E_RESULTS.new" "$STACK_E2E_RESULTS"', ['10-fixture-b: no result']],
  'repeats a record': ['printf \'{"scenario":"14-fixture-b","result":"passed","seconds":0}\\n\' >>"$STACK_E2E_RESULTS"', ['14-fixture-b: 2 results']],
  'replaces a record by a skip': ['grep -v \'"10-fixture-b"\' "$STACK_E2E_RESULTS" >"$STACK_E2E_RESULTS.new" || true; mv "$STACK_E2E_RESULTS.new" "$STACK_E2E_RESULTS"; printf \'{"scenario":"10-fixture-b","result":"skipped","reason":"no OCI registry"}\\n\' >>"$STACK_E2E_RESULTS"',
    ['10-fixture-b: {"scenario":"10-fixture-b","result":"skipped","reason":"no OCI registry"}']],
  'replaces a record by a near name and a line of two values': ['grep -v \'"10-fixture-b"\' "$STACK_E2E_RESULTS" >"$STACK_E2E_RESULTS.new" || true; mv "$STACK_E2E_RESULTS.new" "$STACK_E2E_RESULTS"; printf \'%s\\n\' \'{"scenario":"10-fixture-b ","result":"passed","seconds":0}\' \'{"scenario":"10-fixture-b","result":"passed","seconds":0} {}\' >>"$STACK_E2E_RESULTS"',
    ['10-fixture-b: no result', 'not a scenario of tests/e2e: {"scenario":"10-fixture-b ","result":"passed","seconds":0}', 'not one JSON value: {"scenario":"10-fixture-b","result":"passed","seconds":0} {}']],
};
for (const [what, [hook, reported]] of Object.entries(forged)) {
  test(`native shards fail when a shard ${what} in its results, naming the scenario`, async () => {
    const f = shardFixture();
    let output = '';
    try {
      const result = await runShards(f, { STACK_E2E_FIXTURE_HOOK_AT: '8-fixture-b', STACK_E2E_FIXTURE_HOOK: hook });
      output = result.stdout + result.stderr;
      assert.equal(result.status, 1, output);
      assert.match(result.stdout, /^shard A: exit 0; shard B: exit 0$/m);
      const problems = result.stderr.split('\n').filter(line => line.startsWith('  ')).map(line => line.slice(2));
      assert.deepEqual(problems.toSorted(), reported.toSorted());
    } finally {
      f.remove(output);
    }
  });
}

async function stopShards(lateWriter) {
  const f = shardFixture();
  let stdout = '', stderr = '';
  let shards, drained;
  try {
    if (lateWriter) {
      // Force the fork race: TERM has already reached this scenario's group
      // when the new child inherits the FIFO. It has the default TERM action.
      for (const name of SHARD_B) {
        const scenario = path.join(f.tree, 'tests/e2e', `${name}.sh`);
        const late = `trap 'sleep 60 & echo "$!" >"$STACK_E2E_FIXTURE_LOG.child"; echo late-writer; exit 143' TERM`;
        writeFileSync(scenario, late + '\n' + readFileSync(scenario, 'utf8'));
      }
    }
    shards = spawn('bash', [path.join(f.tree, 'tests/e2e/native-shards.sh'), f.binary],
      { env: { ...f.env, STACK_E2E_FIXTURE_SECONDS: '60', STACK_E2E_FIXTURE_B_SECONDS: '60' }, stdio: ['ignore', 'pipe', 'pipe'] });
    shards.stdout.on('data', chunk => { stdout += chunk; });
    shards.stderr.on('data', chunk => { stderr += chunk; });
    const ended = new Promise(resolve => shards.on('exit', (code, signal) => resolve({ code, signal })));
    drained = new Promise(resolve => shards.on('close', resolve));
    const running = () => f.events().filter(e => e.event === 'begin');
    for (const deadline = Date.now() + 20000; running().length < 2; await new Promise(r => setTimeout(r, 50))) {
      assert.ok(Date.now() < deadline, 'both shards never started a scenario');
    }
    const pids = running().map(e => e.pid);
    const started = Date.now();
    process.kill(shards.pid, 'SIGTERM');
    const { code, signal } = await ended;
    assert.equal(code, 1, `${signal} ${stderr}`);
    assert.ok(Date.now() - started < 15000, 'the stopped run outlived its grace');
    for (const pid of pids) assert.ok(!exists(pid), `scenario ${pid} outlived the run`);
    if (lateWriter) assert.ok(allGone(`${f.env.STACK_E2E_FIXTURE_LOG}.child`), 'late FIFO writer outlived the run');
    await drained;
    if (lateWriter) assert.match(stdout, /^\[B\] late-writer$/m);
    assert.match(stderr, /native-shards: stopped by TERM/);
    assert.match(stderr, /kept: shared state and results/);
  } finally {
    if (shards?.exitCode === null && shards.signalCode === null) shards.kill('SIGTERM');
    await drained;
    f.remove(stderr);
  }
}

test('native shards, sent TERM, stop both shards and wait for them before exiting', () => stopShards(false));
test('native shards, sent TERM, drain a FIFO writer forked after the group signal', () => stopShards(true));

describe('harness', { concurrency: 4 }, () => {
  for (const args of tests) nodeTest(...args);
});

describe('harness, one at a time', () => {
  for (const args of alone) nodeTest(...args);
});
