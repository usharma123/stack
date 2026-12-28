import { test } from 'node:test';
import assert from 'node:assert/strict';
import { cpSync, mkdtempSync, mkdirSync, writeFileSync, existsSync, readdirSync, readFileSync, rmSync } from 'node:fs';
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
  ['A.cfg', '0.6', 0, 10, '-', 11],
  ['B.cfg', '0.1', 12, 30, 'Inv', 30],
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

const SKILLS = readFileSync('verification/check.sh', 'utf8').match(/\|\| skills=\(([^)]+)\)$/m)[1].split(/\s+/).filter(Boolean);
const listed = SKILLS.flatMap(skill => readFileSync(`.cursor/skills/verify-stack-${skill}/rust-tests.txt`, 'utf8')
  .split('\n').filter(line => line !== '' && !line.startsWith('#')));

test('a local run fails when a listed Rust test does not pass', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-verify-rust-'));
  try {
    const cargo = path.join(dir, 'cargo');
    const run = result => {
      writeFileSync(cargo, `#!/bin/sh\nwhile [ "$1" != --exact ]; do shift; done\nshift\nfor name; do echo "test $name ... ${result}"; done\n`, { mode: 0o755 });
      return spawnSync('bash', ['-c', 'source verification/lib.sh && EVIDENCE=$EV && verify_rust_list .cursor/skills/verify-stack-session/rust-tests.txt'],
        { env: { ...process.env, CARGO: cargo, EV: dir, VERIFY_SKIP_RUST: '' }, encoding: 'utf8', timeout: 60000, killSignal: 'SIGKILL' });
    };
    const passed = run('ok');
    assert.equal(passed.status, 0, passed.stderr);
    const ignored = run('ignored');
    assert.equal(ignored.status, 1);
    assert.match(ignored.stderr, /did not pass/);
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('Checks fails unless its Nextest report shows every listed Rust test passed', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-verify-junit-'));
  try {
    const report = path.join(dir, 'junit.xml');
    const cases = listed.map(entry => {
      const [, target, name] = entry.match(/^(?:tests\/(\S+)\.rs |(?=src\/main\.rs ))?(?:src\/main\.rs )?(\S+)$/);
      const binary = target ? `stack::${target}` : entry.startsWith('src/main.rs ') ? 'stack::bin/stack' : 'stack';
      return `        <testcase name="${name}" classname="${binary}" timestamp="2026-12-28T14:09:16.103-05:00" time="0.016"/>`;
    });
    const ran = lines => {
      writeFileSync(report, `<testsuites name="nextest-run">\n    <testsuite name="stack">\n${lines.join('\n')}\n    </testsuite>\n</testsuites>\n`);
      return spawnSync('verification/rust-ran.sh', [report], { encoding: 'utf8', timeout: 60000, killSignal: 'SIGKILL' });
    };
    const all = ran(cases);
    assert.equal(all.status, 0, all.stderr);
    assert.equal(all.stdout, `${new Set(listed).size} tests of ${SKILLS.length} verify skills passed\n`);
    writeFileSync(report, readFileSync(report, 'utf8').replace('</testsuites>\n', ''));
    assert.equal(spawnSync('verification/rust-ran.sh', [report], { timeout: 60000 }).status, 2, 'a report cut short');
    const name = cases[0].match(/name="([^"]+)"/)[1];
    for (const [why, lines] of [
      ['absent', cases.filter(line => !line.includes(`"${name}"`))],
      ['failed', cases.map(line => line.includes(`"${name}"`) ? line.replace('/>', '>\n            <failure type="test failure"/>\n        </testcase>') : line)],
      ['in another binary', cases.map(line => line.includes(`"${name}"`) ? line.replace('classname="', 'classname="other') : line)],
    ]) {
      const result = ran(lines);
      assert.equal(result.status, 1, why);
      assert.ok(result.stderr.includes(name), why);
    }
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('every skill\'s check fails when its model does', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-verify-models-'));
  try {
    for (const tree of ['verification', '.cursor/skills']) cpSync(tree, path.join(dir, tree), { recursive: true });
    const env = { ...process.env, GIT_CEILING_DIRECTORIES: path.dirname(dir), PATH: `${dir}/bin:${process.env.PATH}`, VERIFY_TLA_JAR: path.join(dir, 'jar'), VERIFY_SKIP_RUST: '1', VERIFY_SKIP_MODELS: '', VERIFY_TLC_JOBS: '1' };
    for (const args of [['init', '-q'], ['-c', 'user.name=t', '-c', 'user.email=t@localhost', 'commit', '-q', '--allow-empty', '-m', 'x']]) {
      assert.equal(spawnSync('git', ['-C', dir, ...args], { env }).status, 0);
    }
    mkdirSync(path.join(dir, 'bin'));
    writeFileSync(path.join(dir, 'jar'), '');
    const sha = readFileSync('verification/lib.sh', 'utf8').match(/^TLA_SHA256=(\w+)$/m)[1];
    writeFileSync(path.join(dir, 'bin/sha256sum'), `#!/bin/sh\necho "${sha}  $1"\n`, { mode: 0o755 });
    writeFileSync(path.join(dir, 'bin/java'), '#!/bin/sh\nexit 75\n', { mode: 0o755 });
    for (const skill of SKILLS) {
      const result = spawnSync(path.join(dir, 'verification/check.sh'), [skill], { env, encoding: 'utf8', timeout: 60000, killSignal: 'SIGKILL' });
      assert.equal(result.status, 1, `${skill}: ${result.stdout}${result.stderr}`);
      assert.match(result.stdout, /exit 75 .* MISMATCH$/m, skill);
    }
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('a model is checked unless nothing it reads has changed since the base commit', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-verify-changed-'));
  try {
    const env = { PATH: process.env.PATH, HOME: dir, GIT_CONFIG_GLOBAL: '/dev/null', GIT_CONFIG_NOSYSTEM: '1' };
    const git = (...args) => {
      const result = spawnSync('git', ['-C', dir, '-c', 'user.name=t', '-c', 'user.email=t@localhost', ...args], { env, encoding: 'utf8', timeout: 60000 });
      assert.equal(result.status, 0, result.stderr);
      return result.stdout.trim();
    };
    const write = (file, text, mode = 0o644) => {
      mkdirSync(path.dirname(path.join(dir, file)), { recursive: true });
      writeFileSync(path.join(dir, file), text, { mode });
      git('add', '-A');
      git('commit', '-qm', file);
      return git('rev-parse', 'HEAD');
    };
    git('init', '-q');
    git('remote', 'add', 'origin', dir);
    write('verification/check-changed.sh', readFileSync('verification/check-changed.sh', 'utf8'), 0o755);
    write('verification/check.sh', '#!/bin/sh\necho "checked $1"\n', 0o755);
    write('.github/workflows/validate.yml', 'a');
    write('.cursor/skills/verify-stack-b/check.sh', '#!/bin/sh\n', 0o755);
    const first = write('.cursor/skills/verify-stack-a/check.sh', '#!/bin/sh\n', 0o755);
    const checked = (base, skill = 'a') => {
      const result = spawnSync(path.join(dir, 'verification/check-changed.sh'), [skill], { env: { ...env, BASE: base }, encoding: 'utf8', timeout: 60000 });
      assert.equal(result.status, 0, result.stderr);
      return result.stdout.includes(`checked ${skill}`);
    };
    const code = write('src/session.rs', 'changed');
    const allowed = write('verification/notes/a.sh', 'changed');
    assert.equal(checked(first), false, 'only files no model reads changed');
    for (const base of ['', '0'.repeat(40), 'f'.repeat(40)]) assert.equal(checked(base), true, `base '${base}'`);
    assert.equal(checked(first, 'unknown'), true, 'an unknown skill is left to check.sh, which refuses it');
    const model = write('.cursor/skills/verify-stack-a/A.tla', 'changed');
    assert.deepEqual([checked(code), checked(allowed, 'b')], [true, false], 'one skill changed');
    const runner = write('verification/lib.sh', 'changed');
    assert.equal(checked(model, 'b'), true, 'the runner changed');
    write('.github/workflows/validate.yml', 'b');
    assert.equal(checked(runner, 'b'), true, 'the workflow changed');
    for (const file of ['.gitattributes', '.cursor/.gitattributes']) {
      const base = git('rev-parse', 'HEAD');
      write(file, '*.tsv text eol=crlf\n');
      assert.equal(checked(base, 'b'), true, `${file} changed`);
    }
  } finally { rmSync(dir, { recursive: true, force: true }); }
});
