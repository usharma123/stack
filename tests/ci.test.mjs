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

test('the services job installs the mise builds stack setup installs, by the same checksums', () => {
  const setup = readFileSync('src/setup.rs', 'utf8');
  const assets = Object.fromEntries([...setup.matchAll(/\("(linux|macos)", "(\w+)"\) => Some\(\("([\w-]+)", "([0-9a-f]{64})"\)\)/g)]
    .map(([, os, arch, asset, sha]) => [`${os === 'macos' ? 'darwin' : 'linux'}-${arch === 'x86_64' ? 'x64' : 'arm64'}`, { asset, sha }]));
  assert.equal(Object.keys(assets).length, 4, 'src/setup.rs names four mise builds');
  const services = jobs(workflows['validate.yml']).find(j => j.name === 'services').text;
  assert.match(services, /uses: actions\/setup-node@[0-9a-f]{40}[\s\S]*?node-version: '24\.16\.0'[\s\S]*?node --test tests\/provider-boundary\.test\.mjs/);
  const rows = [...services.matchAll(/platform: ([\w-]+), mise: ([\w-]+), mise_sha256: ([0-9a-f]{64})/g)];
  assert.deepEqual(rows.map(r => r[1]).sort(), ['darwin-arm64', 'linux-arm64', 'linux-x64'], 'services platforms');
  for (const [, platform, mise, sha] of rows) {
    assert.equal(mise, assets[platform].asset, `${platform}: CI installs ${mise}, stack setup ${assets[platform].asset}`);
    assert.equal(sha, assets[platform].sha, `${platform}: checksum differs from stack setup's`);
    if (platform.startsWith('linux-')) assert.match(mise, /-musl$/, `${platform}: the static build`);
  }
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

// GitHub's expression syntax, the subset ci.yml uses: string, number and boolean literals,
// context paths, ! == != && ||, parentheses, format() and startsWith(). Strings compare and
// startsWith() matches ignoring case, as GitHub's do; anything else throws.
function evaluate(expression, context) {
  const tokens = [];
  const lexer = /\s*(?:('(?:[^']|'')*')|(\d+)|(true|false|null)\b|([A-Za-z_][\w-]*(?:\.[A-Za-z_][\w-]*)*)|(==|!=|&&|\|\||[!(),]))\s*/y;
  while (lexer.lastIndex < expression.length) {
    const at = lexer.lastIndex;
    const m = lexer.exec(expression);
    assert.ok(m && m[0].length, `unsupported expression syntax at: ${expression.slice(at)}`);
    if (m[1]) tokens.push({ value: m[1].slice(1, -1).replace(/''/g, "'") });
    else if (m[2]) tokens.push({ value: Number(m[2]) });
    else if (m[3]) tokens.push({ value: JSON.parse(m[3]) });
    else if (m[4]) tokens.push({ name: m[4] });
    else tokens.push({ op: m[5] });
  }
  const text = v => v === null ? '' : String(v);
  const truthy = v => !(v === false || v === null || v === 0 || v === '' || Number.isNaN(v));
  const number = v => v === null ? 0 : typeof v === 'boolean' ? Number(v) : typeof v === 'string' ? (v.trim() === '' ? 0 : Number(v)) : v;
  const equal = (a, b) => typeof a === 'string' && typeof b === 'string' ? a.toLowerCase() === b.toLowerCase()
    : typeof a === typeof b ? a === b : number(a) === number(b);
  const functions = {
    // GitHub's format(): {N} for an argument that exists, {{ and }} for braces; anything else throws.
    format: (pattern, ...args) => text(pattern).replace(/\{\{|\}\}|\{(\d+)\}|[{}]/g, (token, i) => {
      if (token === '{{') return '{';
      if (token === '}}') return '}';
      assert.ok(i !== undefined, `format(): unsupported brace in ${pattern}`);
      assert.ok(Number(i) < args.length, `format(): {${i}} but ${args.length} argument(s) in ${pattern}`);
      return text(args[Number(i)]);
    }),
    startsWith: (a, b) => text(a).toLowerCase().startsWith(text(b).toLowerCase()),
  };
  let i = 0;
  const peek = op => tokens[i]?.op === op;
  const take = op => { assert.ok(peek(op), `expected ${op}`); i++; };
  const primary = () => {
    const token = tokens[i++];
    assert.ok(token, 'unexpected end of expression');
    if (token.op === '(') { const v = or(); take(')'); return v; }
    if (token.op === '!') return !truthy(primary());
    if ('value' in token) return token.value;
    assert.ok(token.name, `unexpected ${token.op}`);
    if (peek('(')) {
      take('(');
      const args = [];
      while (!peek(')')) { args.push(or()); if (!peek(')')) take(','); }
      take(')');
      assert.ok(functions[token.name], `unsupported function ${token.name}`);
      return functions[token.name](...args);
    }
    return token.name.split('.').reduce((v, key) => v?.[key] ?? null, context);
  };
  const comparison = () => {
    let v = primary();
    while (peek('==') || peek('!=')) { const op = tokens[i++].op; const r = primary(); v = op === '==' ? equal(v, r) : !equal(v, r); }
    return v;
  };
  const and = () => { let v = comparison(); while (peek('&&')) { i++; const r = comparison(); v = truthy(v) ? r : v; } return v; };
  const or = () => { let v = and(); while (peek('||')) { i++; const r = and(); v = truthy(v) ? v : r; } return v; };
  const value = or();
  assert.equal(i, tokens.length, 'trailing tokens in expression');
  return value;
}

// A workflow value with `${{ }}`: one expression alone gives its value, otherwise a string.
function interpolate(template, context) {
  const parts = template.split(/\$\{\{([\s\S]*?)\}\}/);
  if (parts.length === 3 && parts[0] === '' && parts[2] === '') return evaluate(parts[1], context);
  return parts.map((part, n) => n % 2 ? (v => v === null ? '' : String(v))(evaluate(part, context)) : part).join('');
}

test('concurrency: a pull request replaces only its own runs, and no main or tag run is ever replaced', () => {
  const block = workflows['ci.yml'].match(/^concurrency:\n((?:  .*\n)+)/m)[1];
  const value = key => {
    const m = block.match(new RegExp(`^  ${key}: (?:>-\\n((?:    .*\\n)+)|(.*)\\n)`, 'm'));
    assert.ok(m, `concurrency has no ${key}`);
    return m[1] ? m[1].split('\n').map(l => l.trim()).filter(Boolean).join(' ') : m[2];
  };
  assert.deepEqual([...block.matchAll(/^  ([\w-]+):/gm)].map(m => m[1]), ['group', 'cancel-in-progress']);
  const group = value('group');
  const cancel = value('cancel-in-progress');

  const repository = 'usharma123/stack';
  // A run's context; `attempt` > 1 is a rerun, with its original's run ID and SHA.
  const pr = (number, head, base, run, { fork = false, payload = true, attempt = 1 } = {}) => ({ github: {
    event_name: 'pull_request', ref: `refs/pull/${number}/merge`, ref_name: `${number}/merge`, head_ref: head, base_ref: base,
    sha: `merge${run}`, run_id: String(run), run_attempt: String(attempt), repository,
    // GitHub documents that a fork's pull request event can arrive with an empty payload.
    event: payload ? { pull_request: { number, head: { ref: head, repo: { full_name: fork ? 'someone/stack' : repository } }, base: { ref: base } } } : {},
  } });
  const dispatch = (ref, sha, run, attempt = 1) => ({ github: {
    event_name: 'workflow_dispatch', ref, ref_name: ref.replace(/^refs\/(heads|tags)\//, ''), head_ref: '', base_ref: '',
    sha, run_id: String(run), run_attempt: String(attempt), repository, event: {},
  } });
  const push = (sha, run, attempt = 1) => ({ github: {
    event_name: 'push', ref: 'refs/heads/main', ref_name: 'main', head_ref: '', base_ref: '', sha, run_id: String(run), run_attempt: String(attempt), repository, event: {},
  } });

  // [description, context, expected group class (same class = same group), cancels in progress]
  const cases = [
    ['PR 5 (topic into main)', pr(5, 'topic', 'main', 1), 'pr5', true],
    ['PR 5, a newer push', pr(5, 'topic', 'main', 2), 'pr5', true],
    ['PR 5, a rerun of that push', pr(5, 'topic', 'main', 2, { attempt: 2 }), 'pr5', true],
    ['PR 6 (Topic into main: head differs only in case)', pr(6, 'Topic', 'main', 3), 'pr6', true],
    ['PR 7 (topic into Main: base differs only in case)', pr(7, 'topic', 'Main', 4), 'pr7', true],
    ['PR 8 (topic into another base)', pr(8, 'topic', 'release', 5), 'pr8', true],
    ['PR 9 (a fork\'s topic into main)', pr(9, 'topic', 'main', 6, { fork: true }), 'pr9', true],
    ['PR 10 (a fork\'s main into main)', pr(10, 'main', 'main', 7, { fork: true }), 'pr10', true],
    ['PR 11 (a fork\'s, empty payload)', pr(11, 'topic', 'main', 40, { fork: true, payload: false }), 'pr11', true],
    ['PR 12 (a fork\'s, empty payload)', pr(12, 'topic', 'main', 41, { fork: true, payload: false }), 'pr12', true],
    ['PR 50', pr(50, 'pr-5', 'main', 8), 'pr50', true],
    ['dispatch on topic', dispatch('refs/heads/topic', 'a', 10), 'dispatch-topic', true],
    ['dispatch on topic, newer', dispatch('refs/heads/topic', 'b', 11), 'dispatch-topic', true],
    ['dispatch on Topic (case only: the same group, accepted)', dispatch('refs/heads/Topic', 'c', 16), 'dispatch-topic', true],
    ['dispatch on pr-5', dispatch('refs/heads/pr-5', 'a', 12), 'dispatch-pr-5', true],
    ['dispatch on 5', dispatch('refs/heads/5', 'a', 14), 'dispatch-5', true],
    ['dispatch on 20', dispatch('refs/heads/20', 'a', 15), 'dispatch-20', true],
    ['dispatch on Main (case only: treated as main)', dispatch('refs/heads/Main', 'a', 13), 'run13', false],
    ['main push at a', push('a', 20), 'run20', false],
    ['main push at a, another run', push('a', 21), 'run21', false],
    ['main push at a, a rerun of run 21', push('a', 21, 2), 'run21', false],
    ['main push at b', push('b', 22), 'run22', false],
    ['main dispatch at a', dispatch('refs/heads/main', 'a', 23), 'run23', false],
    ['tag dispatch v0.1.28 at a', dispatch('refs/tags/v0.1.28', 'a', 30), 'run30', false],
    ['tag dispatch v0.1.28 at a, another run', dispatch('refs/tags/v0.1.28', 'a', 31), 'run31', false],
  ];
  const evaluated = cases.map(([name, context, cls, cancels]) => {
    const g = interpolate(group, context);
    const c = interpolate(cancel, context);
    assert.equal(typeof g, 'string', name);
    assert.match(g, /^ci-.+/, `${name}: group ${g}`);
    assert.equal(c, cancels, `${name}: cancel-in-progress`);
    return { name, cls, g: g.toLowerCase() }; // GitHub compares group names ignoring case.
  });
  for (const a of evaluated) for (const b of evaluated) {
    assert.equal(a.g === b.g, a.cls === b.cls, `${a.name} (${a.g}) and ${b.name} (${b.g}) ${a.cls === b.cls ? 'must' : 'must not'} share a group`);
  }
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
