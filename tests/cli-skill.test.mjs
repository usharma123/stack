// The verify-stack-cli skill accounts for every numbered e2e scenario: drive.sh runs it after its
// documented prerequisites and fails unless it is recorded as passed, and its feature page tells
// the reader to run it; or it is excluded in both drive.sh and the feature map.
//
// drive.sh runs as a copy in a scratch directory, from there, with a PATH of stubs, and git may not
// look above that directory. The git stub names the scratch directory as the repository, cargo
// builds a script, mise is only looked up, and a stub native.sh checks the binary it is given and
// writes the results each case asks for. drive.sh's own jq predicate then reads them with the real
// jq (the runner images of the Native job list it; without jq on PATH that test skips).
//
// Not checked here: what native.sh and the scenarios do (CI runs them), drive.sh's build command,
// doctor.log and source.log, shell syntax beyond the case forms parsed below, Markdown beyond
// inline links and reference definitions, and the `(or pass2)` hints on the feature pages.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { accessSync, constants, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

const skill = '.cursor/skills/verify-stack-cli';
const features = `${skill}/features`;
const scenarios = readdirSync('tests/e2e').filter(f => /^\d+-.+\.sh$/.test(f)).map(f => f.slice(0, -3));

// What the skill documents: the original four run in order through the one asked for; `pass2`
// runs the first, then 13, 14 and 15; any other driven scenario runs after the first only. The
// scenarios a run requires to pass are the ones asked for.
const originals = ['1-independent-checkouts', '2-wrong-instance', '3-leases', '4-mcp'];
const pass2 = ['13-port-isolation', '14-run-logs-cursor', '15-mcp-eof'];
const runFor = arg => arg === 'pass2' ? [originals[0], ...pass2]
  : originals.includes(arg) ? originals.slice(0, originals.indexOf(arg) + 1) : [originals[0], arg];
const requiredFor = arg => arg === 'pass2' ? pass2 : [arg];
// Which feature page tells the reader to run which scenarios.
const pages = {
  'independent-checkouts.md': ['1-independent-checkouts'],
  'service-identity.md': ['2-wrong-instance'],
  'leases.md': ['3-leases'],
  'mcp.md': ['4-mcp', '15-mcp-eof'],
  'configuration-generation.md': ['6-configuration-generation'],
  'deleted-project.md': ['7-deleted-project'],
  'occupied-port.md': ['9-occupied-port'],
  'field-regressions.md': ['11-field-regressions'],
  'locale-independent-postgres.md': ['12-locale-independent-postgres'],
  'port-isolation.md': ['13-port-isolation'],
  'run-and-logs.md': ['14-run-logs-cursor'],
};

const drive = readFileSync(`${skill}/drive.sh`, 'utf8');
// Top-level arrays (`name=(a b c)` at the start of a line).
const arrays = Object.fromEntries([...drive.matchAll(/^(\w+)=\(([^)]*)\)$/gm)]
  .map(([, name, items]) => [name, items.split(/\s+/).filter(Boolean)]));
const excluded = arrays.excluded ?? [];
// Every `case` on the argument; there must be exactly one, read up to its `esac`.
const dispatchCases = [...drive.matchAll(/\bcase\s+"?\$\{?1\b[^\n]*\bin\b/g)];
const caseBody = dispatchCases.length === 1 ? drive.slice(dispatchCases[0].index).match(/\bin\b[^\n]*\n([\s\S]*?)^\s*esac\b/m)?.[1] : undefined;

// The case's clauses: each `PATTERN[|PATTERN...]) BODY ;;`, the rest of a `;;` line blank or a
// comment, comment lines between clauses; anything else is a form this test does not read.
function clausesOf(body) {
  const problems = [];
  if (/;&/.test(body)) problems.push('a `;&` or `;;&` fall-through');
  if (/^[ \t]*[^#\n]*\bcase\b.*\bin\b/m.test(body)) problems.push('a nested `case`');
  const pieces = body.split(';;');
  const clauses = [];
  pieces.forEach((piece, i) => {
    let lines = piece.split('\n');
    if (i > 0) {
      if (!/^\s*(#.*)?$/.test(lines[0])) problems.push(`text after \`;;\` on its line: ${lines[0].trim()}`);
      lines = lines.slice(1);
    }
    while (lines.length && /^\s*(#.*)?$/.test(lines[0])) lines.shift();
    if (!lines.length) {
      if (i < pieces.length - 1) problems.push('an empty clause');
      return;
    }
    const label = lines[0].match(/^\s*([A-Za-z0-9_.*-]+(?:\|[A-Za-z0-9_.*-]+)*)\)(?:\s|$)/);
    if (!label) problems.push(`a clause that does not start \`PATTERN)\`: ${lines[0].trim()}`);
    else clauses.push(label[1].split('|'));
    if (i === pieces.length - 1) problems.push('a last clause without `;;`');
  });
  return { labels: clauses.flat(), problems };
}
const { labels, problems } = clausesOf(caseBody ?? '');

// jq from the caller's PATH, linked into the stubs' directory; none, and a stand-in takes its place.
const jq = (process.env.PATH ?? '').split(path.delimiter).filter(Boolean).map(dir => path.join(dir, 'jq')).find(file => {
  try { accessSync(file, constants.X_OK); return statSync(file).isFile(); } catch { return false; }
});

// Run a copy of drive.sh with ARG in a scratch directory, from there. `odd` is a scenario whose
// result the stub native.sh writes as `result` (`missing`: no line at all); every other one passed.
function dispatch(arg, odd = '', result = 'passed') {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-drive-'));
  try {
    const bin = path.join(dir, 'bin');
    const root = path.join(dir, 'root');
    const log = path.join(dir, 'log');
    for (const d of [bin, log, path.join(root, 'tests/e2e'), path.join(root, skill)]) mkdirSync(d, { recursive: true });
    copyFileSync(`${skill}/drive.sh`, path.join(root, skill, 'drive.sh'));
    const stub = (file, body) => writeFileSync(file, `#!/bin/sh\n${body}\n`, { mode: 0o755 });
    stub(path.join(bin, 'git'), `case "$*" in
  *'rev-parse --show-toplevel') printf '%s\\n' "$DRIVE_ROOT" ;;
  'rev-parse HEAD') echo 0000000000000000000000000000000000000000 ;;
  'status --porcelain') ;;
  *) echo "unexpected: git $*" >&2; exit 64 ;;
esac`);
    stub(path.join(bin, 'cargo'), `printf '%s\\n' "$*" >>"$DRIVE_LOG/built"
dir=
while [ $# -gt 0 ]; do
  if [ "$1" = --target-dir ]; then dir=$2; fi
  shift
done
[ -n "$dir" ] || { echo 'cargo (stub): no --target-dir' >&2; exit 64; }
mkdir -p "$dir/debug" && printf '#!/bin/sh\\necho "stack (stub)"\\n' >"$dir/debug/stack" && chmod +x "$dir/debug/stack"`);
    stub(path.join(bin, 'mise'), 'exit 0');
    if (jq) symlinkSync(jq, path.join(bin, 'jq'));
    else stub(path.join(bin, 'jq'), 'exit 0');
    stub(path.join(root, 'tests/e2e/native.sh'), `binary=$1
shift
printf '%s\\n' "$@" >>"$DRIVE_LOG/scenarios"
[ "$("$binary" --version 2>/dev/null)" = "stack (stub)" ] || { echo "native.sh (stub): $binary is not the binary drive.sh built" >&2; exit 3; }
[ -n "$STACK_E2E_RESULTS" ] || { echo 'native.sh (stub): no STACK_E2E_RESULTS' >&2; exit 3; }
for name in "$@"; do
  result=passed
  if [ "$name" = "$DRIVE_ODD" ]; then result=$DRIVE_ODD_RESULT; fi
  if [ "$result" != missing ]; then printf '{"scenario":"%s","result":"%s","seconds":0}\\n' "$name" "$result" >>"$STACK_E2E_RESULTS"; fi
done
: >"$DRIVE_LOG/finished"`);
    const run = spawnSync('bash', [path.join(root, skill, 'drive.sh'), arg], { cwd: root, encoding: 'utf8', timeout: 30000,
      env: { PATH: `${bin}:/usr/bin:/bin`, HOME: dir, GIT_CEILING_DIRECTORIES: dir, CARGO: 'cargo', DRIVE_ROOT: root, DRIVE_LOG: log, DRIVE_ODD: odd, DRIVE_ODD_RESULT: result } });
    const lines = name => existsSync(path.join(log, name)) ? readFileSync(path.join(log, name), 'utf8').split('\n').filter(Boolean) : null;
    return { status: run.status, output: `${run.stdout ?? ''}${run.stderr ?? ''}${run.error ?? ''}`, built: lines('built'), scenarios: lines('scenarios'), finished: existsSync(path.join(log, 'finished')) };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
const probes = [...new Set([...scenarios, ...labels.filter(l => l !== '*'), ...Object.values(arrays).flat(), 'pass2', '', 'no-such-scenario'])];
const dispatched = Object.fromEntries(probes.map(arg => [arg, dispatch(arg)]));
const driven = scenarios.filter(name => dispatched[name].scenarios !== null);

// Link destinations in a Markdown file, resolved against its directory: inline links with an
// optional title, and reference definitions. Code is skipped; any other `](` fails the test.
function links(file) {
  let text = readFileSync(file, 'utf8').replace(/^```[\s\S]*?^```/gm, '').replace(/`[^`\n]*`/g, '');
  const found = [];
  text = text.replace(/\[[^\]\n]*\]\(\s*(<[^>\n]*>|[^\s()<>]+)(?:\s+(?:"[^"\n]*"|'[^'\n]*'))?\s*\)/g, (_, to) => { found.push(to); return ''; });
  assert.ok(!text.includes(']('), `${file}: a link this test cannot read`);
  for (const [, to] of text.matchAll(/^ {0,3}\[[^\]\n]+\]:\s*(<[^>\n]*>|\S+)/gm)) found.push(to);
  return found.map(to => to.replace(/^<(.*)>$/, '$1')).filter(to => !/^[a-z][a-z0-9+.-]*:/i.test(to) && !to.startsWith('#'))
    .map(to => path.normalize(path.join(path.dirname(file), decodeURI(to.split('#')[0]))));
}
const index = readFileSync(`${features}/README.md`, 'utf8');
const [map, exclusions] = index.split(/^## Excluded scenarios$/m);
const listed = [...(exclusions ?? '').matchAll(/`(\d+-[\w-]+)`/g)].map(([, name]) => name);

test('drive.sh dispatches with one case on its argument, every clause in a form this test reads', () => {
  assert.ok(scenarios.length > 0, 'no numbered scenario in tests/e2e');
  assert.equal(dispatchCases.length, 1, 'drive.sh should have exactly one `case` on its argument');
  assert.ok(caseBody !== undefined, 'the case has no `esac`');
  assert.deepEqual(problems, [], 'drive.sh case');
  for (const label of labels) {
    assert.ok(scenarios.includes(label) || label === 'pass2' || label === '*', `drive.sh case ${label} is not a scenario in tests/e2e, pass2 or *`);
  }
  assert.deepEqual([...labels.filter(l => scenarios.includes(l))].sort(), [...driven].sort(), 'the case labels are the scenarios drive.sh runs');
});

test('drive.sh runs each driven scenario after its documented prerequisites, and refuses anything else', () => {
  assert.ok(driven.length > 0, 'drive.sh drove nothing');
  for (const arg of [...driven, 'pass2']) {
    const run = dispatched[arg];
    assert.equal(run.status, 0, `drive.sh ${arg}: ${run.output}`);
    assert.equal(run.built?.length, 1, `drive.sh ${arg} did not build the binary once`);
    assert.deepEqual(run.scenarios, runFor(arg), `drive.sh ${arg}: scenarios run`);
    assert.ok(run.finished, `drive.sh ${arg}: native.sh (stub) did not finish`);
  }
  for (const arg of [...scenarios.filter(name => !driven.includes(name)), '', 'no-such-scenario']) {
    const run = dispatched[arg];
    assert.equal(run.status, 2, `drive.sh '${arg}' should refuse it: ${run.output}`);
    assert.equal(run.built, null, `drive.sh '${arg}' built the binary`);
    assert.equal(run.scenarios, null, `drive.sh '${arg}' ran scenarios`);
    assert.match(run.output, /features\/README\.md/, `drive.sh '${arg}' does not point at the feature map`);
  }
});

test('drive.sh fails unless each scenario it was asked for is recorded as passed', { skip: !jq && 'jq is not on PATH' }, () => {
  for (const arg of [...driven, 'pass2']) {
    for (const required of requiredFor(arg)) {
      for (const result of ['skipped', 'missing']) {
        const run = dispatch(arg, required, result);
        assert.deepEqual(run.scenarios, runFor(arg), `drive.sh ${arg}: scenarios run`);
        assert.ok(run.finished, `drive.sh ${arg}: native.sh (stub) did not finish: ${run.output}`);
        assert.notEqual(run.status, 0, `drive.sh ${arg} succeeded with ${required} ${result}`);
      }
    }
  }
});

test('every numbered scenario is driven and its feature page runs it, or it is excluded in drive.sh and the map', () => {
  const linked = map.split('\n').filter(line => line.startsWith('- ')).map(line => {
    const found = [...line.matchAll(/\]\(([^)\s]+)\)/g)].map(([, to]) => to);
    assert.equal(found.length, 1, `features/README.md: one page per entry: ${line}`);
    return path.normalize(found[0]);
  });
  assert.deepEqual([...linked].sort(), Object.keys(pages).sort(), 'the pages features/README.md links');
  for (const [page, want] of Object.entries(pages)) {
    const said = [...readFileSync(`${features}/${page}`, 'utf8').matchAll(/drive\.sh\s+([^\s`)]+)/g)].map(([, arg]) => arg);
    assert.deepEqual([...said].sort(), [...want].sort(), `${page}: the drive.sh commands it gives`);
  }
  assert.deepEqual(Object.values(pages).flat().sort(), [...driven].sort(), 'each driven scenario is on exactly one page');
  for (const name of scenarios) {
    if (driven.includes(name)) {
      assert.ok(!excluded.includes(name) && !listed.includes(name), `${name}: driven but excluded`);
    } else {
      assert.ok(excluded.includes(name), `${name}: neither run by drive.sh nor in its excluded array`);
      assert.ok(listed.includes(name), `${name}: excluded in drive.sh but not listed under Excluded scenarios`);
    }
  }
});

test('drive.sh and the map name only scenarios that exist, and every relative link resolves', () => {
  for (const name of [...Object.values(arrays).flat(), ...excluded, ...listed]) {
    assert.ok(scenarios.includes(name), `${name} is not a scenario in tests/e2e`);
  }
  for (const file of [`${skill}/SKILL.md`, `${features}/README.md`, ...readdirSync(features).filter(f => f.endsWith('.md')).map(f => `${features}/${f}`)]) {
    for (const target of links(file)) assert.ok(existsSync(target), `${file} links ${target}, which does not exist`);
  }
});
