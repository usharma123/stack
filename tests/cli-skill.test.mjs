// The verify-stack-cli skill accounts for every numbered e2e scenario: each one has a drive.sh
// case and a feature page that drives it, or is listed as excluded in both drive.sh and the map.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync, readdirSync } from 'node:fs';

const skill = '.cursor/skills/verify-stack-cli';
const scenarios = readdirSync('tests/e2e').filter(f => /^\d+-.+\.sh$/.test(f)).map(f => f.slice(0, -3));
const isScenario = name => /^\d+-/.test(name);

const drive = readFileSync(`${skill}/drive.sh`, 'utf8');
// Top-level arrays (`name=(a b c)` at the start of a line): every one but `excluded` is driven.
const arrays = Object.fromEntries([...drive.matchAll(/^(\w+)=\(([^)]*)\)$/gm)]
  .map(([, name, items]) => [name, items.split(/\s+/).filter(Boolean)]));
const excluded = arrays.excluded ?? [];
const arrayed = Object.entries(arrays).filter(([name]) => name !== 'excluded').flatMap(([, names]) => names);
// The scenario names of the argument's case labels.
const cases = drive.match(/^case "\$\{1:-\}" in\n([\s\S]*?)^esac$/m)?.[1] ?? '';
const labels = [...cases.matchAll(/^ {2}([^\s()]+)\)/gm)].flatMap(([, label]) => label.split('|')).filter(isScenario);

const index = readFileSync(`${skill}/features/README.md`, 'utf8');
const [map, exclusions = ''] = index.split(/^## Excluded scenarios$/m);
const pages = [...map.matchAll(/\]\(([\w-]+\.md)\)/g)].map(([, page]) => page);
const paged = pages.filter(page => existsSync(`${skill}/features/${page}`))
  .flatMap(page => [...readFileSync(`${skill}/features/${page}`, 'utf8').matchAll(/drive\.sh (\d+-[\w-]+)/g)].map(([, name]) => name));
const listed = [...exclusions.matchAll(/`(\d+-[\w-]+)`/g)].map(([, name]) => name);

test('the parsers find the scenarios, drive.sh cases, feature pages and exclusions', () => {
  assert.ok(scenarios.length > 0, 'no numbered scenario in tests/e2e');
  assert.ok(labels.length > 0, 'no scenario case in drive.sh');
  assert.ok(excluded.length > 0 && listed.length > 0, 'no exclusion list in drive.sh or features/README.md');
  assert.ok(paged.length > 0, 'no feature page names a drive.sh scenario');
});

test('every numbered scenario is driven and on a feature page, or excluded in drive.sh and the map', () => {
  for (const name of scenarios) {
    const driven = labels.includes(name);
    assert.notEqual(driven, excluded.includes(name),
      `${name}: ${driven ? 'both a drive.sh case and excluded' : 'neither a drive.sh case nor excluded in drive.sh'}`);
    if (driven) {
      assert.ok(arrayed.includes(name), `${name}: a drive.sh case but in no drive.sh array`);
      assert.ok(paged.includes(name), `${name}: no feature page linked from features/README.md runs drive.sh ${name}`);
      assert.ok(!listed.includes(name), `${name}: driven but listed under Excluded scenarios`);
    } else {
      assert.ok(listed.includes(name), `${name}: excluded in drive.sh but not listed under Excluded scenarios`);
      assert.ok(!arrayed.includes(name) && !paged.includes(name), `${name}: excluded but still mapped`);
    }
  }
});

test('drive.sh and the feature map name only scenarios that exist, and link every page', () => {
  for (const name of [...labels, ...arrayed.filter(isScenario), ...excluded, ...paged, ...listed]) {
    assert.ok(scenarios.includes(name), `${name} is not a scenario in tests/e2e`);
  }
  for (const name of arrayed.filter(isScenario)) assert.ok(labels.includes(name), `${name}: in a drive.sh array but has no case`);
  for (const page of pages) assert.ok(existsSync(`${skill}/features/${page}`), `features/README.md links missing ${page}`);
  const onDisk = readdirSync(`${skill}/features`).filter(f => f.endsWith('.md') && f !== 'README.md');
  assert.deepEqual([...onDisk].sort(), [...new Set(pages)].sort(), 'feature pages on disk and linked from features/README.md');
});
