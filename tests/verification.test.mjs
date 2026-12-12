// verification/lib.sh checks the TLC jar against its pinned SHA-256 on every download and every
// use of a cached copy: a jar that does not match never runs. verify_model runs every config,
// within VERIFY_TLC_JOBS worker slots, and reports them in table order.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, existsSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';

const tlaJar = env => spawnSync('bash', ['-c', 'source verification/lib.sh && tla_jar'],
  { env: { ...process.env, ...env }, encoding: 'utf8', timeout: 60000, killSignal: 'SIGKILL' });

test('a cached jar that does not match the pinned checksum stops the run and is kept for inspection', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-tla-'));
  try {
    const jar = path.join(dir, 'tla2tools.jar');
    writeFileSync(jar, 'not the pinned jar');
    const result = tlaJar({ VERIFY_TLA_JAR: jar, VERIFY_TLA_URL: 'file:///nonexistent' });
    assert.notEqual(result.status, 0, result.stderr);
    assert.match(result.stderr, /does not match sha256 936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88; delete it/);
    assert.equal(readFileSync(jar, 'utf8'), 'not the pinned jar', 'never replaced silently');
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('a download that does not match the pinned checksum is discarded, leaving no jar', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-tla-'));
  try {
    const served = path.join(dir, 'served.jar');
    writeFileSync(served, 'a tampered jar');
    const jar = path.join(dir, 'cache', 'tla2tools.jar');
    const result = tlaJar({ VERIFY_TLA_JAR: jar, VERIFY_TLA_URL: `file://${served}` });
    assert.notEqual(result.status, 0, result.stderr);
    assert.match(result.stderr, /downloaded tla2tools\.jar does not match sha256/);
    assert.deepEqual(readdirSync(path.dirname(jar)), [], 'neither the jar nor a partial download is left');
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('a failed download is reported and leaves nothing behind', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-tla-'));
  try {
    const jar = path.join(dir, 'cache', 'tla2tools.jar');
    const result = tlaJar({ VERIFY_TLA_JAR: jar, VERIFY_TLA_URL: `file://${path.join(dir, 'missing.jar')}` });
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /cannot download/);
    assert.ok(!existsSync(jar));
    assert.deepEqual(readdirSync(path.dirname(jar)), []);
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

// verify_model against a stand-in `java` on PATH: each config's `<name>.fake` says how long it
// runs, its exit code, its distinct states and the invariant it reports (- for a pass). The
// stand-in records when each config starts and ends, with the JVM flags it was given.
const FAKE_JAVA = `#!/usr/bin/env bash
cfg= flags= workers=
while [ $# -gt 0 ]; do
  case $1 in
    -config) cfg=$2; shift ;;
    -workers) workers=$2; shift ;;
    -XX:*|-Xmx*) flags="$flags $1" ;;
    -Djava.io.tmpdir=*) [ -d "\${1#*=}" ] && echo "$1" >>"$FAKE_DIR/tmpdirs" ;;
  esac
  shift
done
echo "$workers" >"$FAKE_DIR/$cfg.workers"
echo "start $cfg$flags" >>"$FAKE_DIR/events"
read -r delay code states inv <"$FAKE_DIR/\${cfg%.cfg}.fake"
if [ "$delay" = forever ]; then echo $$ >>"$FAKE_DIR/pids"; exec sleep 60; fi
sleep "$delay"
[ "$inv" = - ] || echo "Error: Invariant $inv is violated."
echo "10 states generated, $states distinct states found, 0 states left on queue."
[ "$inv" != - ] || echo "Model checking completed. No error has been found."
echo "end $cfg" >>"$FAKE_DIR/events"
exit "$code"
`;

// A skill directory with the configs `rows` lists ([config, delay, exit, states, invariant,
// expected states]), and the stand-in java; returns the paths.
const fakeSkill = rows => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-verify-'));
  const skill = path.join(dir, 'skill'), bin = path.join(dir, 'bin'), evidence = path.join(dir, 'evidence');
  for (const d of [skill, bin, evidence]) mkdirSync(d);
  writeFileSync(path.join(bin, 'java'), FAKE_JAVA, { mode: 0o755 });
  const table = ['config\texit\tviolated\tdistinct_states'];
  for (const [cfg, delay, code, states, inv, expected] of rows) {
    writeFileSync(path.join(skill, cfg), '');
    writeFileSync(path.join(dir, `${cfg.replace(/\.cfg$/, '')}.fake`), `${delay} ${code} ${states} ${inv}\n`);
    table.push(`${cfg}\t${code}\t${inv}\t${expected ?? states}`);
  }
  writeFileSync(path.join(skill, 'expected.tsv'), table.join('\n'));
  return { dir, skill, bin, evidence };
};

const VERIFY = 'source verification/lib.sh && tla_jar() { :; } && EVIDENCE=$EV && verify_model "$SKILL" Spec.tla';
const verifyModel = (fake, jobs, script = VERIFY) => spawnSync('bash', ['-c', script], {
  env: { ...process.env, PATH: `${fake.bin}:${process.env.PATH}`, FAKE_DIR: fake.dir, EV: fake.evidence, SKILL: fake.skill, VERIFY_TLC_JOBS: jobs },
  encoding: 'utf8', timeout: 60000, killSignal: 'SIGKILL' });
const events = fake => readFileSync(path.join(fake.dir, 'events'), 'utf8').trim().split('\n');
const workers = (fake, cfg) => Number(readFileSync(path.join(fake.dir, `${cfg}.workers`), 'utf8'));

const ROWS = [
  ['A.cfg', '0.6', 0, 10, '-', 11], // a mismatch, reported first, and the others still run
  ['B.cfg', '0.1', 12, 30, 'Inv', 30],
  // Outlasts the first look for finished configs (one a second), so A starts alone and D after.
  ['C.cfg', '1.5', 0, 20, '-', 20],
  ['D.cfg', '0.1', 0, 5, '-', 5],
];
const SUMMARY = [
  'config\texit\tviolated\tdistinct_states\tverdict',
  'A.cfg\t0\t-\t10\tMISMATCH', 'B.cfg\t12\tInv\t30\tok', 'C.cfg\t0\t-\t20\tok', 'D.cfg\t0\t-\t5\tok', '',
].join('\n');

test('with one job, configs run one at a time in table order with the usual JVM flags, all of them after a mismatch', () => {
  const fake = fakeSkill(ROWS);
  try {
    const result = verifyModel(fake, '1', `${VERIFY} C.cfg`);
    assert.equal(workers(fake, 'C.cfg'), 1, 'a serial run keeps a single worker');
    assert.equal(result.status, 1, result.stderr);
    assert.deepEqual(events(fake), ['start A.cfg -XX:+UseParallelGC', 'end A.cfg', 'start B.cfg -XX:+UseParallelGC', 'end B.cfg',
      'start C.cfg -XX:+UseParallelGC', 'end C.cfg', 'start D.cfg -XX:+UseParallelGC', 'end D.cfg']);
    assert.equal(readFileSync(path.join(fake.evidence, 'summary.tsv'), 'utf8'), SUMMARY);
    assert.deepEqual(result.stdout.trim().split('\n').map(line => line.split(/\s+/)[0]), ['A.cfg', 'B.cfg', 'C.cfg', 'D.cfg']);
    assert.match(result.stderr, /expected exit 0, -, 11 distinct states/);
  } finally { rmSync(fake.dir, { recursive: true, force: true }); }
});

test('with several jobs, configs run at once, largest first, and are reported and summarised in table order', () => {
  const fake = fakeSkill(ROWS);
  try {
    const result = verifyModel(fake, '2');
    assert.equal(result.status, 1, result.stderr);
    const log = events(fake);
    assert.ok(ROWS.every(([cfg]) => workers(fake, cfg) === 1), 'no parallel search unless requested');
    const starts = log.filter(e => e.startsWith('start '));
    for (const s of starts) assert.match(s, /^start [A-D]\.cfg -XX:\+UseSerialGC -Xmx[0-9]+m$/);
    const started = starts.map(e => e.split(' ')[1]);
    assert.deepEqual([started.slice(0, 2).sort(), ...started.slice(2)], [['B.cfg', 'C.cfg'], 'A.cfg', 'D.cfg'], 'largest expected state count first');
    let running = 0, most = 0;
    for (const e of log) { running += e.startsWith('start ') ? 1 : -1; most = Math.max(most, running); }
    assert.equal(most, 2, 'two at once, never more');
    const tmpdirs = readFileSync(path.join(fake.dir, 'tmpdirs'), 'utf8').trim().split('\n');
    assert.equal(new Set(tmpdirs).size, 4, 'each config has a java.io.tmpdir of its own, which exists');
    assert.equal(readFileSync(path.join(fake.evidence, 'summary.tsv'), 'utf8'), SUMMARY);
    assert.deepEqual(result.stdout.trim().split('\n').map(line => line.split(/\s+/)[0]), ['A.cfg', 'B.cfg', 'C.cfg', 'D.cfg']);
    assert.match(result.stderr, /expected exit 0, -, 11 distinct states/);
  } finally { rmSync(fake.dir, { recursive: true, force: true }); }
});

test('an exhaustive search can take two slots while counterexamples and mismatches keep exact counts', () => {
  const fake = fakeSkill(ROWS);
  try {
    // B and C start first. The single remaining slot cannot fit A, whose count is wrong.
    const result = verifyModel(fake, '3', `${VERIFY} A.cfg`);
    assert.equal(result.status, 1, result.stderr);
    assert.deepEqual(ROWS.map(([cfg]) => workers(fake, cfg)), [2, 1, 1, 1]);
    let active = 0;
    for (const event of events(fake)) {
      const [verb, cfg] = event.split(' ');
      active += (verb === 'start' ? 1 : -1) * workers(fake, cfg);
      assert.ok(active >= 0 && active <= 3, `${event}: ${active} workers`);
    }
    assert.equal(active, 0);
    assert.equal(readFileSync(path.join(fake.evidence, 'summary.tsv'), 'utf8'), SUMMARY);
  } finally { rmSync(fake.dir, { recursive: true, force: true }); }
});

test('even a named counterexample runs with a single worker', () => {
  const fake = fakeSkill([['B.cfg', '0.1', 12, 30, 'Inv']]);
  try {
    const result = verifyModel(fake, '4', `${VERIFY} B.cfg`);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(workers(fake, 'B.cfg'), 1);
  } finally { rmSync(fake.dir, { recursive: true, force: true }); }
});

test('a parallel run that is stopped stops every TLC it started', () => {
  const fake = fakeSkill([['A.cfg', 'forever', 0, 1, '-'], ['B.cfg', 'forever', 0, 2, '-'], ['C.cfg', 'forever', 0, 3, '-']]);
  try {
    const result = verifyModel(fake, '2', `(${VERIFY}) & vm=$!
      until [ "$(cat "$FAKE_DIR/pids" 2>/dev/null | wc -l)" -ge 2 ]; do sleep 0.1; done
      kill -TERM "$vm"; status=0; wait "$vm" || status=$?; echo "status=$status"`);
    assert.match(result.stdout, /status=143/, result.stderr);
    const pids = readFileSync(path.join(fake.dir, 'pids'), 'utf8').trim().split('\n').map(Number);
    assert.equal(pids.length, 2, 'the third never started');
    for (const pid of pids) assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' }, `TLC ${pid} still running`);
  } finally { rmSync(fake.dir, { recursive: true, force: true }); }
});

// verification/check.sh with VERIFY_SKIP_MODELS=1, the Rust regressions alone, against a stand-in
// cargo: it reports every test it is asked for as passing, but for one named FAKE_FAIL, and
// records the target directory of each build. Each skill's real list is read.
const FAKE_CARGO = `#!/usr/bin/env bash
dir=
while [ $# -gt 0 ] && [ "$1" != --exact ]; do
  [ "$1" = --target-dir ] && dir=$2
  shift
done
echo "$dir" >>"$FAKE_DIR/target-dirs"
shift
for name in "$@"; do
  [ "$name" = "$FAKE_FAIL" ] && { echo "test $name ... FAILED"; exit 101; }
  echo "test $name ... ok"
done
`;
const SKILLS = readFileSync('verification/check.sh', 'utf8').match(/\|\| skills=\(([^)]+)\)$/m)[1].split(/\s+/).filter(Boolean);
const listed = skill => readFileSync(`.cursor/skills/verify-stack-${skill}/rust-tests.txt`, 'utf8')
  .split('\n').filter(line => line !== '' && !line.startsWith('#'));
const rustOnly = (env, args = []) => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-verify-rust-'));
  writeFileSync(path.join(dir, 'cargo'), FAKE_CARGO, { mode: 0o755 });
  const result = spawnSync('verification/check.sh', args, {
    env: { ...process.env, CARGO: path.join(dir, 'cargo'), FAKE_DIR: dir, FAKE_FAIL: '', VERIFY_SKIP_MODELS: '1', VERIFY_SKIP_RUST: '', VERIFY_TARGET_DIR: undefined, ...env },
    encoding: 'utf8', timeout: 120000, killSignal: 'SIGKILL' });
  for (const [, evidence] of result.stdout.matchAll(/^Evidence: (.*)$/gm)) rmSync(evidence, { recursive: true, force: true });
  const dirs = existsSync(path.join(dir, 'target-dirs')) ? readFileSync(path.join(dir, 'target-dirs'), 'utf8').trim().split('\n') : [];
  rmSync(dir, { recursive: true, force: true });
  return { ...result, dirs };
};

test('VERIFY_SKIP_MODELS=1 runs every skill\'s Rust list, checks no model, and reports each skill\'s count', () => {
  const result = rustOnly({ VERIFY_TARGET_DIR: '/elsewhere/target' });
  assert.equal(result.status, 0, result.stderr);
  assert.equal((result.stdout.match(/^Models skipped \(VERIFY_SKIP_MODELS=1\)$/gm) ?? []).length, SKILLS.length);
  const summary = result.stdout.split('Rust regressions passed, by skill:\n')[1].split('\n').slice(0, SKILLS.length);
  assert.deepEqual(summary, SKILLS.map(skill => `  ${skill}: ${listed(skill).length}`));
  for (const skill of SKILLS) assert.ok(listed(skill).length > 0, `${skill} lists no Rust test`);
  assert.ok(result.dirs.length > 0 && result.dirs.every(d => d === '/elsewhere/target'), `built in ${result.dirs}`);
  assert.match(result.stdout, new RegExp(`^All verification passed: ${SKILLS.join(' ')}$`, 'm'));
});

test('without VERIFY_TARGET_DIR the Rust tests build in target/verification/build, as always', () => {
  const result = rustOnly({}, ['pgtemplate']);
  assert.equal(result.status, 0, result.stderr);
  const root = spawnSync('git', ['rev-parse', '--show-toplevel'], { encoding: 'utf8' }).stdout.trim();
  assert.deepEqual(result.dirs, [path.join(root, 'target/verification/build')]);
});

test('in the Rust-only run, a listed test that does not pass fails the run', () => {
  const [failing] = listed('session');
  const result = rustOnly({ FAKE_FAIL: failing.replace(/^(tests\/\S+|src\/main\.rs) /, '') });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /^Rust regressions failed: session$/m);
  // The skills after the failing one still run, so one run reports every failure.
  for (const skill of ['pgtemplate', 'session', 'snapshot', 'endpoints', 'bundles', 'ports-mcp']) {
    assert.match(result.stdout, new RegExp(`^== ${skill}$`, 'm'));
  }
  assert.doesNotMatch(result.stdout, /All verification passed|Rust regressions passed/);
});

test('VERIFY_SKIP_MODELS=1 with VERIFY_SKIP_RUST=1 refuses to check nothing', () => {
  const result = rustOnly({ VERIFY_SKIP_RUST: '1' });
  assert.equal(result.status, 2);
  assert.match(result.stderr, /would check nothing/);
});

test('every skill\'s check.sh checks its model and then its own Rust list', () => {
  for (const skill of SKILLS) {
    const lines = readFileSync(`.cursor/skills/verify-stack-${skill}/check.sh`, 'utf8').split('\n');
    const models = lines.filter(line => line.startsWith('verify_model '));
    assert.equal(models.length, 1, `${skill}: verify_model`);
    if (skill === 'ports-mcp') {
      assert.equal(models[0], 'verify_model "$skill" PortAndMcpContract.tla FALSE.cfg');
      const table = readFileSync('.cursor/skills/verify-stack-ports-mcp/expected.tsv', 'utf8');
      assert.match(table, /^FALSE\.cfg\t0\t-\t[1-9]\d*$/m, 'only an exhaustive baseline may use two workers');
    } else {
      assert.match(models[0], /^verify_model "\$skill" \w+\.tla$/, `${skill}: one worker per config`);
    }
    assert.ok(lines.indexOf('verify_rust_list "$skill/rust-tests.txt"') > lines.indexOf(models[0]), `${skill}: verify_rust_list after the model`);
  }
});
