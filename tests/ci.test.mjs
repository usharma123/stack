// Policies the workflows must keep, read from their text: what actionlint and zizmor do not
// enforce on their own, or what only this repository requires.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync, readdirSync } from 'node:fs';

const dir = '.github/workflows';
const workflows = Object.fromEntries(readdirSync(dir).filter(f => /\.ya?ml$/.test(f))
  .map(f => [f, readFileSync(`${dir}/${f}`, 'utf8')]));

// The `run:` scripts of a workflow, each with the line it starts on.
function runScripts(text) {
  const lines = text.split('\n');
  const scripts = [];
  for (let i = 0; i < lines.length; i++) {
    const m = lines[i].match(/^(\s*)(?:- )?run:\s?(.*)$/);
    if (!m) continue;
    const line = i + 1;
    const indent = m[1].length;
    const body = [m[2]];
    if (/^[|>][-+]?\s*$/.test(m[2])) {
      while (i + 1 < lines.length && (lines[i + 1].trim() === '' || lines[i + 1].match(/^\s*/)[0].length > indent)) body.push(lines[++i]);
    }
    scripts.push({ line, text: body.join('\n') });
  }
  return scripts;
}

// The jobs of a workflow: name and text, from two-space keys under `jobs:`.
function jobs(text) {
  const after = text.split(/^jobs:\n/m)[1] ?? '';
  return after.split(/^(?=  [A-Za-z0-9_-]+:\s*$)/m).filter(j => /^  [A-Za-z0-9_-]+:/.test(j))
    .map(j => ({ name: j.match(/^  ([A-Za-z0-9_-]+):/)[1], text: j }));
}

test('every workflow starts with no permissions, and every job asks for its own', () => {
  for (const [file, text] of Object.entries(workflows)) {
    assert.match(text, /^permissions: \{\}$/m, `${file}: no top-level permissions: {}`);
    for (const job of jobs(text)) assert.match(job.text, /^    permissions:/m, `${file}: job ${job.name} declares no permissions`);
  }
});

test('only the release jobs that need them may write or mint tokens', () => {
  const allowed = { 'release.yml': { 'id-token: write': ['publish'], 'contents: write': ['github-release'] } };
  for (const [file, text] of Object.entries(workflows)) {
    for (const job of jobs(text)) {
      for (const grant of job.text.match(/^\s+[a-z-]+: write/gm) ?? []) {
        const scope = grant.trim();
        assert.ok(allowed[file]?.[scope]?.includes(job.name), `${file}: job ${job.name} is granted ${scope}`);
      }
    }
  }
});

test('every action is pinned by a full commit SHA, or is this repository at the running commit', () => {
  for (const [file, text] of Object.entries(workflows)) {
    for (const [, ref] of text.matchAll(/^\s*(?:- )?uses:\s*(\S+)/gm)) {
      assert.ok(/^\$\//.test(ref) || /^[\w.-]+\/[\w./-]+@[0-9a-f]{40}$/.test(ref), `${file}: uses ${ref}`);
    }
    for (const [line, ref] of text.matchAll(/^\s*(?:- )?uses:\s*([^\s$][^\s#]*@[0-9a-f]{40})(.*)$/gm)) {
      assert.match(line, /# v\d+(\.\d+)*$/, `${file}: ${ref} names no version tag in a comment`);
    }
  }
});

test('no run script interpolates an expression; values reach scripts through env', () => {
  for (const [file, text] of Object.entries(workflows)) {
    for (const script of runScripts(text)) {
      assert.ok(!script.text.includes('${{'), `${file}:${script.line}: expression in a run script`);
    }
  }
});

// The services job proves the packaged binary needs nothing else: the clean-machine smoke runs
// before anything is installed on the runner, nothing is downloaded but through Stack (and the
// Rust toolchain), and the real servers the Rust tests use are Stack's own releases.
test('the services job installs nothing on its runners but through the packaged binary', () => {
  const services = jobs(workflows['validate.yml']).find(j => j.name === 'services').text;
  const rows = [...services.matchAll(/^ +- \{ runner: [\w.-]+, platform: ([\w-]+), registry: (true|false), clone: (\w+) \}$/gm)];
  assert.deepEqual(rows.map(r => r[1]).sort(), ['darwin-arm64', 'linux-arm64', 'linux-x64'], 'services platforms');
  assert.doesNotMatch(services, /fetch-verified\.sh|curl [^\n]*-o|apt-get install(?! -yqq xfsprogs)|brew install/, 'a download or install outside Stack');
  const at = (pattern) => { const i = services.search(pattern); assert.ok(i >= 0, `no ${pattern}`); return i; };
  assert.ok(at(/bash tests\/e2e\/clean-machine\.sh dist-bin\/stack/) < at(/rustup toolchain install/), 'the smoke runs before the toolchain is installed');
  assert.ok(at(/scripts\/ci\/service-releases\.sh dist-bin\/stack /) < at(/--test worktree_isolation -- --nocapture/), 'the releases are installed before the tests that use them');
  assert.match(services, /echo "STACK_TEST_RELEASES=\$RUNNER_TEMP\/service-releases\/releases" >> "\$GITHUB_ENV"/, 'the tests are told where the releases are');
  assert.ok(at(/scripts\/ci\/service-releases\.sh dist-bin\/stack /) < at(/STACK_TEST_PG_BIN="\$pg_bin" PATH="\$pg_bin:\$valkey_bin:\$PATH" cargo \+1\.93\.1 test --locked --lib /), 'the library tests run on the installed Postgres and Valkey');
});

// The whole-tree gate and the runtime tripwire run on every pull request: the lint job runs both
// self-tests and the gate, and every services platform runs every tripwire scenario against its
// packaged binary.
const [gate, tripwire] = ['verification/no-mise', 'tests/e2e/no-mise-tripwire'];
test('lint runs the retired-tool gate and both self-tests; services runs every tripwire scenario', () => {
  const lint = jobs(workflows['validate.yml']).find(j => j.name === 'lint').text;
  const runs = runScripts(lint).map(r => r.text.trim());
  for (const script of [`${gate}/self-test.sh`, `${tripwire}/self-test.sh`]) {
    assert.ok(runs.includes(script), `lint does not run ${script}`);
  }
  assert.ok(runs.some(r => r === `${gate}/gate.sh` || r === `${gate}/gate.sh --enforce`), 'lint does not run the gate');
  const services = jobs(workflows['validate.yml']).find(j => j.name === 'services').text;
  assert.ok(runScripts(services).some(r => r.text.trim() === `${tripwire}/run.sh --network dist-bin/stack`),
    'services does not run every tripwire scenario against the packaged binary');
});

test('the release keeps one ordered queue and promotes only the tested main artifact', () => {
  const release = workflows['release.yml'];
  assert.match(release, /^concurrency:\n  group: npm-release\n  queue: max\n  cancel-in-progress: false$/m);
  assert.match(release, /git merge-base --is-ancestor HEAD origin\/main/, 'the ancestry gate');
  assert.match(release, /node scripts\/promote\.mjs select/);
  assert.equal((release.match(/node scripts\/promote\.mjs verify dist\/\*\.tgz/g) ?? []).length, 2, 'both jobs verify the package');
  assert.equal((release.match(/digest-mismatch: error/g) ?? []).length, 2, 'both downloads refuse a digest mismatch');
  assert.doesNotMatch(release, /cargo (build|test)|npm pack \.\/npm/, 'the release never rebuilds');
});

test('the CI check that gates merging depends on all of validation', () => {
  const ci = workflows['ci.yml'];
  assert.match(ci, /uses: \$\/\.github\/workflows\/validate\.yml$/m);
  assert.match(ci, /needs: validate/);
});

test('the formal verification jobs run every skill the verifier knows', () => {
  const known = readFileSync('verification/check.sh', 'utf8').match(/\|\| skills=\(([^)]+)\)$/m)[1].split(/\s+/).filter(Boolean);
  const skillRoot = '.cursor/skills';
  const onDisk = readdirSync(skillRoot)
    .filter(name => name.startsWith('verify-stack-') && existsSync(`${skillRoot}/${name}/check.sh`))
    .map(name => name.slice('verify-stack-'.length));
  assert.deepEqual(known.sort(), onDisk.sort());
  const formal = jobs(workflows['validate.yml']).find(j => j.name === 'formal').text;
  const listed = formal.match(/skill: \[([^\]]+)\]/)[1].split(',').map(s => s.trim());
  assert.deepEqual(listed.sort(), onDisk);
  assert.match(formal, /STACK_REQUIRE_PSQL: '1'/);
});
