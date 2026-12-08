// The verify-stack-cli skill accounts for every numbered e2e scenario: drive.sh runs each one
// with its prerequisites and a feature page drives it, or it is listed as excluded in both
// drive.sh and the map. drive.sh itself runs here, against stubs that build and start nothing.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

const skill = '.cursor/skills/verify-stack-cli';
const features = `${skill}/features`;
const scenarios = readdirSync('tests/e2e').filter(f => /^\d+-.+\.sh$/.test(f)).map(f => f.slice(0, -3));
// What the skill documents: the original four run in order through the one chosen; every other
// driven scenario runs after the first only.
const originals = ['1-independent-checkouts', '2-wrong-instance', '3-leases', '4-mcp'];
const prerequisitesThen = name => originals.includes(name)
  ? originals.slice(0, originals.indexOf(name) + 1) : [originals[0], name];

const drive = readFileSync(`${skill}/drive.sh`, 'utf8');
// Top-level arrays (`name=(a b c)` at the start of a line).
const arrays = Object.fromEntries([...drive.matchAll(/^(\w+)=\(([^)]*)\)$/gm)]
  .map(([, name, items]) => [name, items.split(/\s+/).filter(Boolean)]));
const excluded = arrays.excluded ?? [];
const arrayed = Object.entries(arrays).filter(([name]) => name !== 'excluded').flatMap(([, names]) => names);
// The argument's case, clause by clause (comment lines aside): each must read
// `PATTERN[|PATTERN...]) BODY ;;`, however it is indented.
const caseBody = drive.match(/^case "\$\{1:-\}" in\n([\s\S]*?)^esac$/m)?.[1];
const clauses = (caseBody ?? '').split(/;;[ \t]*(?:\n|$)/)
  .map(clause => clause.split('\n').filter(line => !/^\s*#/.test(line)).join('\n').trim()).filter(Boolean);
const labels = clauses.flatMap(clause => clause.match(/^([^\s()]+)\)\s/)?.[1].split('|') ?? []);

// Runs drive.sh ARG with stubs on PATH: git names a scratch root, cargo builds nothing (the
// binary is a script there), mise is only looked up, and the root's native.sh and jq record
// which scenarios drive.sh runs and which it requires to have passed.
function dispatch(arg) {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-drive-'));
  try {
    const bin = path.join(dir, 'bin');
    const root = path.join(dir, 'root');
    const log = path.join(dir, 'log');
    for (const d of [bin, log, path.join(root, 'tests/e2e'), path.join(root, 'target/verification/build/debug')]) mkdirSync(d, { recursive: true });
    const stub = (file, body) => writeFileSync(file, `#!/bin/sh\n${body}\n`, { mode: 0o755 });
    stub(path.join(bin, 'git'), `case "$*" in
  *'rev-parse --show-toplevel') printf '%s\\n' "$DRIVE_ROOT" ;;
  'rev-parse HEAD') echo 0000000000000000000000000000000000000000 ;;
  'status --porcelain') ;;
  *) echo "unexpected: git $*" >&2; exit 64 ;;
esac`);
    stub(path.join(bin, 'cargo'), 'printf "%s\\n" "$*" >>"$DRIVE_LOG/built"');
    stub(path.join(bin, 'mise'), 'exit 0');
    // drive.sh asks jq, once per expected scenario, whether results.jsonl records it as passed.
    stub(path.join(bin, 'jq'), `while [ $# -gt 0 ]; do
  if [ "$1" = --arg ] && [ "$2" = name ]; then printf '%s\\n' "$3" >>"$DRIVE_LOG/expected"; fi
  shift
done`);
    stub(path.join(root, 'target/verification/build/debug/stack'), 'echo "stack (stub)"');
    stub(path.join(root, 'tests/e2e/native.sh'), 'shift; printf "%s\\n" "$@" >>"$DRIVE_LOG/scenarios"');
    const result = spawnSync('bash', [`${skill}/drive.sh`, arg], { encoding: 'utf8', timeout: 30000,
      env: { PATH: `${bin}:/usr/bin:/bin`, HOME: dir, CARGO: path.join(bin, 'cargo'), DRIVE_ROOT: root, DRIVE_LOG: log } });
    const lines = name => existsSync(path.join(log, name))
      ? readFileSync(path.join(log, name), 'utf8').split('\n').filter(Boolean) : null;
    return { status: result.status, stderr: result.stderr, built: lines('built'), scenarios: lines('scenarios'), expected: lines('expected') };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
const dispatched = Object.fromEntries([...new Set([...scenarios, ...labels.filter(l => l !== '*'), ...arrayed, ...excluded, 'pass2'])]
  .map(arg => [arg, dispatch(arg)]));
const driven = Object.keys(dispatched).filter(arg => dispatched[arg].scenarios !== null && arg !== 'pass2');

// Relative links in a Markdown file, resolved against its directory, without their anchors.
const links = file => [...readFileSync(file, 'utf8').matchAll(/\]\(([^)\s]+)\)/g)].map(([, href]) => href)
  .filter(href => !/^[a-z][a-z0-9+.-]*:/i.test(href) && !href.startsWith('#'))
  .map(href => path.normalize(path.join(path.dirname(file), href.split('#')[0])));
const index = readFileSync(`${features}/README.md`, 'utf8');
const [map, exclusions] = index.split(/^## Excluded scenarios$/m);
const pages = [...map.matchAll(/^- \[[^\]]*\]\(([^)\s]+)\)/gm)].map(([, href]) => path.normalize(path.join(features, href)));
const paged = pages.filter(page => existsSync(page))
  .flatMap(page => [...readFileSync(page, 'utf8').matchAll(/drive\.sh (\d+-[\w-]+)/g)].map(([, name]) => name));
const listed = [...(exclusions ?? '').matchAll(/`(\d+-[\w-]+)`/g)].map(([, name]) => name);

test('drive.sh has the argument case, every clause in the form this test reads, and an exclusion list', () => {
  assert.ok(scenarios.length > 0, 'no numbered scenario in tests/e2e');
  assert.ok(caseBody, 'no `case "${1:-}" in ... esac` in drive.sh');
  for (const clause of clauses) assert.match(clause, /^[^\s()]+\)\s/, `unrecognized case syntax in drive.sh: ${clause.split('\n')[0]}`);
  for (const label of labels) {
    assert.ok(scenarios.includes(label) || label === 'pass2' || label === '*', `drive.sh case ${label} is not a scenario in tests/e2e, pass2 or *`);
  }
  assert.ok(excluded.length > 0, 'no excluded array in drive.sh');
  assert.ok(exclusions !== undefined && listed.length > 0, 'no Excluded scenarios list in features/README.md');
});

test('drive.sh runs each driven scenario after its prerequisites and requires only it to pass', () => {
  assert.ok(driven.length > 0, 'drive.sh drove nothing');
  for (const name of driven) {
    const run = dispatched[name];
    assert.equal(run.status, 0, `drive.sh ${name}: ${run.stderr}`);
    assert.equal(run.built?.length, 1, `drive.sh ${name} did not build the binary once`);
    assert.deepEqual(run.scenarios, prerequisitesThen(name), `drive.sh ${name}: scenarios run`);
    assert.deepEqual(run.expected, [name], `drive.sh ${name}: scenarios required to pass`);
  }
  const pass2 = dispatched.pass2;
  assert.ok(arrays.pass2?.length > 0, 'no pass2 array in drive.sh');
  assert.equal(pass2.status, 0, pass2.stderr);
  assert.deepEqual(pass2.scenarios, [originals[0], ...arrays.pass2], 'drive.sh pass2: scenarios run');
  assert.deepEqual(pass2.expected, arrays.pass2, 'drive.sh pass2: scenarios required to pass');
});

test('every numbered scenario is driven and on a feature page, or excluded in drive.sh and the map', () => {
  for (const name of scenarios) {
    const run = dispatched[name];
    if (driven.includes(name)) {
      assert.ok(!excluded.includes(name), `${name}: drive.sh runs it but also excludes it`);
      assert.ok(arrayed.includes(name), `${name}: drive.sh runs it but it is in no drive.sh array`);
      assert.ok(paged.includes(name), `${name}: no feature page linked from features/README.md runs drive.sh ${name}`);
      assert.ok(!listed.includes(name), `${name}: driven but listed under Excluded scenarios`);
    } else {
      assert.ok(excluded.includes(name), `${name}: neither run by drive.sh nor in its excluded array`);
      assert.equal(run.status, 2, `drive.sh ${name} should refuse it`);
      assert.equal(run.built, null, `drive.sh ${name} built the binary for a scenario it does not run`);
      assert.match(run.stderr, /features\/README\.md/, `drive.sh ${name} does not point at the feature map`);
      assert.ok(listed.includes(name), `${name}: excluded in drive.sh but not listed under Excluded scenarios`);
      assert.ok(!paged.includes(name), `${name}: excluded but a feature page drives it`);
    }
  }
});

test('drive.sh and the map name only scenarios that exist, and every link resolves', () => {
  for (const name of [...arrayed, ...excluded, ...paged, ...listed]) {
    assert.ok(scenarios.includes(name), `${name} is not a scenario in tests/e2e`);
  }
  for (const name of arrayed) assert.ok(driven.includes(name), `${name}: in a drive.sh array but drive.sh does not run it`);
  for (const name of excluded) assert.ok(!driven.includes(name), `${name}: excluded but drive.sh runs it`);
  for (const file of [`${skill}/SKILL.md`, `${features}/README.md`, ...pages.filter(existsSync)]) {
    for (const target of links(file)) assert.ok(existsSync(target), `${file} links ${target}, which does not exist`);
  }
  const onDisk = readdirSync(features).filter(f => f.endsWith('.md') && f !== 'README.md').map(f => path.join(features, f));
  assert.deepEqual([...onDisk].sort(), [...new Set(pages)].sort(), 'feature pages on disk and linked from features/README.md');
});
