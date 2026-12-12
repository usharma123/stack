// The verify-stack-cli skill accounts for every numbered e2e scenario: drive.sh runs it after its
// documented prerequisites and fails unless it is recorded as passed, and its feature page tells
// the reader to run it; or it is excluded in both drive.sh and the feature map.
//
// drive.sh runs as a copy in a scratch directory, from there, with a PATH of stubs, and git may not
// look above that directory. The git stub names the scratch directory as the repository when asked
// from the copy's own directory, cargo builds a script and a stub
// native.sh checks the binary it is given and writes the results each case asks for. drive.sh's
// own jq predicate then reads them with the real jq (the runner images of the Native job list it;
// without jq on PATH that test skips). Every path is taken from this file's own checkout.
//
// What this test does not understand or check:
// - drive.sh is read as text, for one `case "$1"` with simple `label) ... ;;` clauses. Comments
//   and `;` inside quotes are set aside first. Heredocs or multi-line strings containing `;;` or
//   `esac`, line continuations, functions, and aliases of the argument (such as `arg=$1`) are not
//   understood, and a clause hidden by them is not detected. A string containing `case "$1" in`
//   is taken for a case.
// - Markdown: a command inside an HTML comment counts as given, a wrong path to drive.sh, a link
//   masked by a fence nested in a four-backtick fence, undefined references and heading fragments
//   are not checked. Whether a
//   page's prose matches what its scenario does is not checked; that is a human review.
// - The harness is stubbed, so the spelling of `STACK_E2E_EVIDENCE`, whether the results path is
//   per run, the real native.sh's field names, and what native.sh and the scenarios do (CI runs
//   them) are not checked. Nor are drive.sh's build command beyond its `--target-dir`, doctor.log,
//   source.log, or the
//   `(or pass2)` hints on the feature pages.
// - Nor are transcript.log or SKILL.md's prose about the runs.
// - The readers recognise the spelling drive.sh and the pages use today. They are there to catch
//   ordinary drift (a scenario added, renamed or dropped; a page or command out of step), not an
//   edit written to get past them: a clause on the `case` line itself, a nested `case` whose `in`
//   is on the next line, a `#` after an escaped space, a map entry inside a code fence, a second
//   page for one scenario that the map does not link, the exclusion list under a later heading,
//   or a new array declared with a trailing `;` are not detected. Nor are a second argument on a
//   documented command, what drive.sh does with two arguments, or a repeated array member.
//   Quoting an array member, a parenthesised link title and a reference-style map entry are
//   rejected though harmless, and a link written inside a two-backtick code span is followed.
// - Refusal is probed with every excluded scenario, one unknown name, and the empty and omitted
//   argument. Results are varied only for the scenarios asked for, not their prerequisites.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { accessSync, constants, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { pool, run } from './support/run.mjs';

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const at = file => path.join(repo, file);
const read = file => readFileSync(at(file), 'utf8');

const skill = '.cursor/skills/verify-stack-cli';
const features = `${skill}/features`;
const scenarios = readdirSync(at('tests/e2e')).filter(f => /^\d+-.+\.sh$/.test(f) && statSync(at(`tests/e2e/${f}`), { throwIfNoEntry: false })?.isFile()).map(f => f.slice(0, -3));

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
  'service-identity.md': ['2-wrong-instance', '8-identity-probe'],
  'leases.md': ['3-leases'],
  'mcp.md': ['4-mcp', '15-mcp-eof'],
  'configuration-generation.md': ['6-configuration-generation'],
  'deleted-project.md': ['7-deleted-project'],
  'occupied-port.md': ['9-occupied-port'],
  'secrets.md': ['10-secrets'],
  'field-regressions.md': ['11-field-regressions'],
  'locale-independent-postgres.md': ['12-locale-independent-postgres'],
  'port-isolation.md': ['13-port-isolation'],
  'run-and-logs.md': ['14-run-logs-cursor', '16-task-deadline'],
};

// drive.sh as this test reads it: comments dropped and `;` inside quotes blanked, so neither ends a
// clause or names a case; everything else as written, line breaks included.
function code(sh) {
  let out = '';
  let quote = '';
  for (let i = 0; i < sh.length; i++) {
    let c = sh[i];
    if (quote) {
      if (c === quote) quote = '';
      else if (c === '\\' && quote === '"') { out += c; c = sh[++i] ?? ''; }
      out += c === ';' ? '_' : c;
    } else if (c === '#' && (i === 0 || /[\s;&|()]/.test(sh[i - 1]))) {
      while (i + 1 < sh.length && sh[i + 1] !== '\n') i++;
    } else {
      if (c === '"' || c === "'") quote = c;
      else if (c === '\\') { out += c; c = sh[++i] ?? ''; }
      out += c;
    }
  }
  return out;
}
const drive = code(read(`${skill}/drive.sh`));
// Top-level arrays (`name=(a b c)` at the start of a line).
const arrays = Object.fromEntries([...drive.matchAll(/^(\w+)=\(([^)]*)\)[ \t]*$/gm)]
  .map(([, name, items]) => [name, items.split(/\s+/).filter(Boolean)]));
const excluded = arrays.excluded ?? [];
// Every `case` on the argument; there must be exactly one, read up to an `esac` on a line of its own.
const dispatchCases = [...drive.matchAll(/\bcase\s+"?\$\{?1\b[^\n]*\bin\b/g)];
const caseBody = dispatchCases.length === 1 ? drive.slice(dispatchCases[0].index).match(/\bin\b[^\n]*\n([\s\S]*?)^[ \t]*esac[ \t]*$/m)?.[1] : undefined;

// The case's clauses: each `PATTERN[|PATTERN...]) BODY ;;`, nothing after `;;` on its line, blank
// lines between clauses; anything else is a form this test does not read.
function clausesOf(body) {
  const problems = [];
  if (/;&/.test(body)) problems.push('a `;&` or `;;&` fall-through');
  if (/\bcase\b[^\n]*\bin\b/.test(body)) problems.push('a nested `case`');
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

// Run a copy of drive.sh with ARG (none when undefined) in a scratch directory, from there. `odd`
// is a scenario whose result the stub native.sh writes as `result` (`missing`: no line at all);
// every other one passed. The stub then exits with `exit`.
async function dispatch(arg, { odd = '', result = 'passed', exit = 0 } = {}) {
  // The space is there so that an unquoted path in drive.sh splits, whatever TMPDIR is.
  const dir = mkdtempSync(path.join(tmpdir(), 'stack drive-'));
  try {
    const bin = path.join(dir, 'bin');
    const root = path.join(dir, 'root');
    const log = path.join(dir, 'log');
    for (const d of [bin, log, path.join(root, 'tests/e2e'), path.join(root, skill)]) mkdirSync(d, { recursive: true });
    copyFileSync(at(`${skill}/drive.sh`), path.join(root, skill, 'drive.sh'));
    const stub = (file, body) => writeFileSync(file, `#!/bin/sh\n${body}\n`, { mode: 0o755 });
    // Arguments are compared one by one, so a path split at a space is not put back together.
    stub(path.join(bin, 'git'), `if [ $# -eq 4 ] && [ "$1" = -C ] && [ "$2" = "$DRIVE_DIR" ] && [ "$3" = rev-parse ] && [ "$4" = --show-toplevel ]; then printf '%s\\n' "$DRIVE_ROOT"
elif [ $# -eq 2 ] && [ "$1" = rev-parse ] && [ "$2" = HEAD ]; then echo 0000000000000000000000000000000000000000
elif [ $# -eq 2 ] && [ "$1" = status ] && [ "$2" = --porcelain ]; then :
else echo "unexpected: git $*" >&2; exit 64
fi`);
    stub(path.join(bin, 'cargo'), `printf '%s\\n' "$*" >>"$DRIVE_LOG/built"
dir=
while [ $# -gt 0 ]; do
  if [ "$1" = --target-dir ]; then dir=$2; fi
  shift
done
[ -n "$dir" ] || { echo 'cargo (stub): no --target-dir' >&2; exit 64; }
mkdir -p "$dir/debug" && printf '#!/bin/sh\\necho "stack (stub)"\\n' >"$dir/debug/stack" && chmod +x "$dir/debug/stack"`);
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
  if [ "$result" = duplicate ]; then
    printf '{"scenario":"%s","result":"passed"}\\n' "$name" >>"$STACK_E2E_RESULTS"
    result=passed
  fi
  if [ "$result" != missing ]; then printf '{"scenario":"%s","result":"%s","seconds":0}\\n' "$name" "$result" >>"$STACK_E2E_RESULTS"; fi
done
: >"$DRIVE_LOG/finished"
exit "$DRIVE_EXIT"`);
    const ran = await run('bash', [path.join(root, skill, 'drive.sh'), ...(arg === undefined ? [] : [arg])], { cwd: root, encoding: 'utf8', timeout: 30000,
      env: { PATH: `${bin}:/usr/bin:/bin`, HOME: dir, GIT_CEILING_DIRECTORIES: dir, CARGO: 'cargo', DRIVE_ROOT: root, DRIVE_DIR: path.join(root, skill), DRIVE_LOG: log,
        DRIVE_ODD: odd, DRIVE_ODD_RESULT: result, DRIVE_EXIT: String(exit) } });
    const lines = name => existsSync(path.join(log, name)) ? readFileSync(path.join(log, name), 'utf8').split('\n').filter(Boolean) : null;
    return { status: ran.status, signal: ran.signal, output: `${ran.stdout ?? ''}${ran.stderr ?? ''}${ran.error ?? ''}`, built: lines('built'), scenarios: lines('scenarios'), finished: existsSync(path.join(log, 'finished')) };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
const probes = [...new Set([...scenarios, ...labels.filter(l => l !== '*'), ...Object.values(arrays).flat(), 'pass2', '', 'no-such-scenario'])];
// Each run waits on its own scratch directory's stubs, so four run at a time.
const DISPATCHES = 4;
const [omitted, ...probed] = await pool([undefined, ...probes], DISPATCHES, arg => dispatch(arg));
const dispatched = Object.fromEntries(probes.map((arg, i) => [arg, probed[i]]));
const driven = scenarios.filter(name => dispatched[name].scenarios !== null);

// Link destinations in Markdown text: inline links with an optional title or `<destination>`, and
// reference definitions. Code spans and ``` fences are skipped; any other `](` fails the test.
function destinations(text, where) {
  text = text.replace(/^```[\s\S]*?^```/gm, '').replace(/`[^`\n]*`/g, '');
  const found = [];
  text = text.replace(/\[[^\]\n]*\]\(\s*(<[^>\n]*>|[^\s()<>]+)(?:\s+(?:"[^"\n]*"|'[^'\n]*'))?\s*\)/g, (_, to) => { found.push(to); return ''; });
  assert.ok(!text.includes(']('), `${where}: a link this test cannot read`);
  for (const [, to] of text.matchAll(/^ {0,3}\[[^\]\n]+\]:\s*(<[^>\n]*>|\S+)/gm)) found.push(to);
  return found.map(to => to.replace(/^<(.*)>$/, '$1'));
}
// The relative links in FILE, resolved against its directory, without their fragments.
const links = file => destinations(read(file), file).filter(to => !/^[a-z][a-z0-9+.-]*:/i.test(to) && !to.startsWith('#'))
  .map(to => path.normalize(path.join(path.dirname(file), decodeURI(to.split('#')[0]))));
const index = read(`${features}/README.md`);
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
  for (const [arg, run] of [...[...scenarios.filter(name => !driven.includes(name)), '', 'no-such-scenario'].map(arg => [arg, dispatched[arg]]), ['(no argument)', omitted]]) {
    assert.equal(run.status, 2, `drive.sh '${arg}' should refuse it: ${run.output}`);
    assert.equal(run.built, null, `drive.sh '${arg}' built the binary`);
    assert.equal(run.scenarios, null, `drive.sh '${arg}' ran scenarios`);
    assert.match(run.output, /features\/README\.md/, `drive.sh '${arg}' does not point at the feature map`);
  }
});

test('drive.sh fails unless each scenario it was asked for is recorded as passed', { skip: !jq && 'jq is not on PATH' }, async () => {
  const cases = [...driven, 'pass2'].flatMap(arg => requiredFor(arg).flatMap(required => ['skipped', 'failed', 'missing', 'duplicate'].map(result => ({ arg, required, result }))));
  const runs = await pool(cases, DISPATCHES, ({ arg, required, result }) => dispatch(arg, { odd: required, result }));
  for (const [i, { arg, required, result }] of cases.entries()) {
    const run = runs[i];
    assert.deepEqual(run.scenarios, runFor(arg), `drive.sh ${arg}: scenarios run`);
    assert.ok(run.finished, `drive.sh ${arg}: native.sh (stub) did not finish: ${run.output}`);
    assert.ok(Number.isInteger(run.status) && run.status !== 0, `drive.sh ${arg} did not exit non-zero with ${required} ${result} (status ${run.status}, signal ${run.signal})`);
  }
});

test('drive.sh fails when native.sh fails, even with every result passed', async () => {
  const args = [...driven, 'pass2'];
  const runs = await pool(args, DISPATCHES, arg => dispatch(arg, { exit: 23 }));
  for (const [i, arg] of args.entries()) {
    const run = runs[i];
    assert.ok(run.finished, `drive.sh ${arg}: native.sh (stub) did not finish: ${run.output}`);
    assert.ok(Number.isInteger(run.status) && run.status !== 0, `drive.sh ${arg} did not exit non-zero after native.sh exited 23 (status ${run.status}, signal ${run.signal})`);
  }
});

test('every numbered scenario is driven and its feature page runs it, or it is excluded in drive.sh and the map', () => {
  const linked = map.split('\n').filter(line => line.startsWith('- ')).map(line => {
    const found = destinations(line, 'features/README.md');
    assert.equal(found.length, 1, `features/README.md: one page per entry: ${line}`);
    return path.normalize(found[0]);
  });
  assert.deepEqual([...linked].sort(), Object.keys(pages).sort(), 'the pages features/README.md links');
  for (const [page, want] of Object.entries(pages)) {
    const said = [...read(`${features}/${page}`).matchAll(/drive\.sh\s+([^\s`)]+)/g)].map(([, arg]) => arg);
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
  for (const file of [`${skill}/SKILL.md`, ...readdirSync(at(features)).filter(f => f.endsWith('.md')).map(f => `${features}/${f}`)]) {
    for (const target of links(file)) assert.ok(existsSync(at(target)), `${file} links ${target}, which does not exist`);
  }
});
