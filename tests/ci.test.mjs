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

// A job's `needs`, as a list.
function needs(job) {
  const m = job.text.match(/^    needs: (?:\[([^\]]*)\]|(\S+))$/m);
  return m ? (m[1] ?? m[2]).split(',').map(s => s.trim()).filter(Boolean) : [];
}

// A job's steps, following a YAML alias (`steps: *name`) to the anchored list it names.
function steps(text, job) {
  const alias = job.text.match(/^    steps: \*([\w-]+)$/m);
  if (!alias) {
    // A step that is itself an alias (`- *name`): the step anchored as `- &name`.
    return (job.text.split(/^    steps:.*$/m)[1] ?? '').replace(/^      - \*([\w-]+)$/gm, (_, name) => {
      const step = text.match(new RegExp(`^      - &${name}\n((?:        .*\n|\s*\n)+)`, 'm'));
      assert.ok(step, `job ${job.name}: no step anchored as ${name}`);
      return `      - ${step[1].trimStart()}`.trimEnd();
    });
  }
  const anchored = jobs(text).find(j => new RegExp(`^    steps: &${alias[1]}$`, 'm').test(j.text));
  assert.ok(anchored, `job ${job.name}: no steps anchored as ${alias[1]}`);
  return steps(text, anchored);
}

// A job's matrix legs: the product of its axes (`key: [a, b]`), or its `include:` rows, one leg
// for a job with no matrix. Any other matrix form throws, so none slips past the checks below.
function legs(job) {
  const strategy = job.text.match(/^    strategy:\n((?:      .*\n)+)/m);
  if (!strategy) return [{}];
  const matrix = strategy[1].split(/^      matrix:\n/m)[1];
  assert.ok(matrix !== undefined, `${job.name}: a strategy with no matrix`);
  const axes = [];
  const include = [];
  let inInclude = false;
  for (const line of matrix.split('\n')) {
    if (!line.trim() || /^\s*#/.test(line)) continue;
    if (!line.startsWith('        ')) break;
    let m;
    if (line === '        include:') inInclude = true;
    else if ((m = line.match(/^        ([\w-]+): \[([^\]]*)\]$/))) { inInclude = false; axes.push([m[1], m[2].split(',').map(v => v.trim())]); }
    else if (inInclude && (m = line.match(/^          - \{ (.*) \}$/))) include.push(Object.fromEntries(m[1].split(', ').map(kv => kv.split(': '))));
    else assert.fail(`${job.name}: unsupported matrix line: ${line}`);
  }
  assert.ok(!(axes.length && include.length), `${job.name}: a matrix with both axes and include rows`);
  if (include.length) return include;
  return axes.reduce((all, [key, values]) => all.flatMap(leg => values.map(v => ({ ...leg, [key]: v }))), [{}]);
}

// The runner a leg of a job takes.
function runner(job, leg) {
  const runsOn = job.text.match(/^    runs-on: (.*)$/m);
  assert.ok(runsOn, `${job.name}: no runs-on`);
  return interpolate(runsOn[1], { matrix: leg });
}

// A job-level mapping such as `env:`, as {key: raw value}, following a YAML alias (`env: *name`)
// to the mapping anchored as `<key>: &name` anywhere in the workflow, at any depth.
function mapping(text, job, key) {
  const alias = job.text.match(new RegExp(`^    ${key}: \\*([\\w-]+)$`, 'm'));
  const m = alias ? text.match(new RegExp(`^( +)[\\w-]+: &${alias[1]}\\n((?:\\1  .*\\n)+)`, 'm'))
    : job.text.match(new RegExp(`^(    )${key}:(?: &[\\w-]+)?\\n((?:      .*\\n)+)`, 'm'));
  assert.ok(m || !alias, `job ${job.name}: no mapping anchored as ${alias?.[1]}`);
  if (!m) return {};
  const depth = m[1].length + 2;
  return Object.fromEntries(m[2].split('\n').map(l => l.match(new RegExp(`^ {${depth}}([\\w-]+): ?(.*)$`))).filter(Boolean).map(([, k, v]) => [k, v]));
}

// Steps as objects of their own keys (`run: |` gives '|'), with `env:` and `with:` as objects.
function stepList(stepsText) {
  return stepsText.split(/^      - /m).slice(1).map(block => {
    const step = {};
    let parent = null;
    block.split('\n').forEach((line, n) => {
      const own = n === 0 ? line.match(/^([\w-]+):(?: (.*))?$/) : line.match(/^        ([\w-]+):(?: (.*))?$/);
      if (own) { parent = own[1]; step[own[1]] = own[2] === undefined || /^&[\w-]+$/.test(own[2]) ? {} : own[2]; return; }
      const child = line.match(/^          ([\w-]+): (.*)$/);
      if (child && typeof step[parent] === 'object') step[parent][child[1]] = child[2];
    });
    return step;
  });
}

// The steps a leg runs (their `if:` evaluated against its runner OS and matrix), each named by
// its action, its one-line command, or the name of a multi-line one.
function ran(text, job, leg, os) {
  return stepList(steps(text, job))
    .filter(step => step.if === undefined || truthy(interpolate(/\$\{\{/.test(step.if) ? step.if : `\${{ ${step.if} }}`, { runner: { os }, matrix: leg })))
    .map(step => step.uses?.replace(/@.*/, '') ?? (step.run && step.run !== '|' ? step.run : step.name));
}

const platforms = ['linux-x64', 'linux-arm64', 'darwin-x64', 'darwin-arm64'];
// Each platform's runner, release target and runner OS.
const native = {
  'linux-x64': { runner: 'ubuntu-24.04', target: 'x86_64-unknown-linux-musl', os: 'Linux' },
  'linux-arm64': { runner: 'ubuntu-24.04-arm', target: 'aarch64-unknown-linux-musl', os: 'Linux' },
  'darwin-x64': { runner: 'macos-15-intel', target: 'x86_64-apple-darwin', os: 'macOS' },
  'darwin-arm64': { runner: 'macos-15', target: 'aarch64-apple-darwin', os: 'macOS' },
};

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
  const validate = workflows['validate.yml'];
  const services = jobs(validate).filter(j => j.name.startsWith('services'));
  assert.deepEqual(services.map(j => j.name).sort(), ['services-darwin-arm64', 'services-linux-arm64', 'services-linux-x64']);
  const serviceRows = [];
  for (const job of services) {
    assert.match(steps(validate, job), /uses: actions\/setup-node@[0-9a-f]{40}[\s\S]*?node-version: '24\.16\.0'[\s\S]*?node --test tests\/provider-boundary\.test\.mjs/, job.name);
    const found = [...job.text.matchAll(/platform: ([\w-]+), mise: ([\w-]+), mise_sha256: ([0-9a-f]{64})/g)];
    assert.equal(found.length, 1, `${job.name}: one platform`);
    assert.equal(job.name, `services-${found[0][1]}`);
    assert.deepEqual(needs(job), [`build-${found[0][1]}`], `${job.name} waits for its own build`);
    serviceRows.push(...found);
  }
  for (const [, platform, mise, sha] of serviceRows) {
    assert.equal(mise, assets[platform].asset, `${platform}: CI installs ${mise}, stack setup ${assets[platform].asset}`);
    assert.equal(sha, assets[platform].sha, `${platform}: checksum differs from stack setup's`);
    if (platform.startsWith('linux-')) assert.match(mise, /-musl$/, `${platform}: the static build`);
  }
});

test('every platform runs every check, and builds its release binary once for package', () => {
  const validate = workflows['validate.yml'];
  const all = jobs(validate);
  const rust = 'rustup toolchain install 1.93.1 --profile minimal --component clippy --target "$TARGET"';
  const musl = os => os === 'Linux' ? ['Install musl toolchain'] : [];
  const setup = os => ['actions/checkout', 'actions/setup-node', rust, ...musl(os)];
  // The platform's environment, evaluated for a leg: exactly its target and platform.
  const environment = (job, leg, platform) => {
    const env = Object.fromEntries(Object.entries(mapping(validate, job, 'env')).map(([k, v]) => [k, interpolate(v, { matrix: leg })]));
    assert.deepEqual(env, { TARGET: native[platform].target, PLATFORM: platform }, `${job.name} (${platform}): environment`);
  };

  const checks = all.find(j => j.name === 'checks');
  assert.deepEqual(legs(checks).map(leg => leg.platform), platforms, 'checks platforms');
  for (const leg of legs(checks)) {
    const { os } = native[leg.platform];
    assert.equal(runner(checks, leg), native[leg.platform].runner, `checks (${leg.platform}): runner`);
    environment(checks, leg, leg.platform);
    assert.deepEqual(ran(validate, checks, leg, os), [
      ...setup(os),
      'node --test tests/*.test.mjs',
      'cargo +1.93.1 clippy --locked --all-targets -- -D warnings',
      ...(os === 'Linux' ? ['cargo +1.93.1 clippy --locked --all-targets --target "$TARGET" -- -D warnings'] : []),
      'cargo +1.93.1 test --locked --all-targets',
    ], `checks (${leg.platform}): the steps that run`);
  }
  const muslInstall = stepList(steps(validate, checks)).find(step => step.name === 'Install musl toolchain');
  assert.match(steps(validate, checks), /apt-get -qq install -y --no-download musl-tools/);
  assert.equal(muslInstall.if, "runner.os == 'Linux'");

  const builds = all.filter(j => j.name.startsWith('build'));
  assert.deepEqual(builds.map(j => j.name), platforms.map(p => `build-${p}`));
  for (const job of builds) {
    const platform = job.name.slice('build-'.length);
    const [leg, ...more] = legs(job);
    assert.equal(more.length, 0, `${job.name}: one leg`);
    assert.equal(leg.platform, platform, `${job.name}: its platform`);
    assert.equal(runner(job, leg), native[platform].runner, `${job.name}: runner`);
    environment(job, leg, platform);
    assert.deepEqual(ran(validate, job, leg, native[platform].os), [
      ...setup(native[platform].os),
      'cargo +1.93.1 build --locked --release --target "$TARGET"',
      'node scripts/artifact.mjs "$PLATFORM" "target/$TARGET/release/stack"',
      'actions/upload-artifact',
    ], `${job.name}: the steps that run`);
    const list = stepList(steps(validate, job));
    const build = list.find(step => step.run?.startsWith('cargo +1.93.1 build'));
    assert.deepEqual(build.env, { MACOSX_DEPLOYMENT_TARGET: "'13.0'" }, `${job.name}: build environment`);
    const upload = list.find(step => step.uses?.startsWith('actions/upload-artifact@'));
    assert.equal(interpolate(upload.with.name, { matrix: leg }), `native-${platform}`);
    assert.equal(interpolate(upload.with.path, { matrix: leg }), `artifacts/${platform}/`);
    assert.equal(upload.with['if-no-files-found'], 'error');
    assert.doesNotMatch(steps(validate, job), /actions\/cache|nextest|CARGO_PROFILE/, `${job.name}: built as the release always was`);
  }
  assert.deepEqual(needs(all.find(j => j.name === 'package')).sort(), builds.map(j => j.name).sort(), 'package waits for every build and nothing else');
});

test('install waits for macOS Services but runs whatever its result, once package succeeds', () => {
  const install = jobs(workflows['validate.yml']).find(j => j.name === 'install');
  assert.deepEqual(needs(install), ['package', 'services-darwin-arm64']);
  const condition = install.text.match(/^    if: (.*)$/m)[1];
  const runs = (pkg, services, cancelled = false) => truthy(interpolate(condition,
    { needs: { package: { result: pkg }, 'services-darwin-arm64': { result: services } }, $status: { cancelled, failed: pkg !== 'success' || services !== 'success' } }));
  assert.equal(runs('success', 'success'), true);
  assert.equal(runs('success', 'failure'), true, 'install runs when Services fails');
  assert.equal(runs('success', 'skipped'), true);
  assert.equal(runs('failure', 'success'), false);
  assert.equal(runs('skipped', 'success'), false);
  assert.equal(runs('success', 'success', true), false, 'a cancelled run stops');
  assert.deepEqual(legs(install).map(leg => runner(install, leg)), platforms.map(p => native[p].runner), 'install on every platform');
});

// Weighted by its macOS matrix legs, the largest set of validate jobs none of which waits on
// another (directly or not): the most macOS jobs one run can have in progress at once.
test('no run has more than four macOS jobs in progress at once', () => {
  const all = jobs(workflows['validate.yml']);
  const weight = job => legs(job).filter(leg => runner(job, leg).startsWith('macos-')).length;
  const ancestors = new Map();
  const ancestorsOf = name => {
    if (!ancestors.has(name)) {
      const job = all.find(j => j.name === name);
      assert.ok(job, `no job ${name}`);
      ancestors.set(name, new Set(needs(job).flatMap(n => [n, ...ancestorsOf(n)])));
    }
    return ancestors.get(name);
  };
  const mac = all.filter(j => weight(j) > 0);
  assert.deepEqual(Object.fromEntries(mac.map(j => [j.name, weight(j)])),
    { checks: 2, 'build-darwin-x64': 1, 'build-darwin-arm64': 1, 'services-darwin-arm64': 1, install: 2 });
  let most = 0;
  for (let set = 1; set < 1 << mac.length; set++) {
    const chosen = mac.filter((_, i) => set & (1 << i));
    const independent = chosen.every(a => chosen.every(b => a === b || !ancestorsOf(a.name).has(b.name)));
    if (independent) most = Math.max(most, chosen.reduce((n, j) => n + weight(j), 0));
  }
  assert.ok(most <= 4, `${most} macOS jobs can run at once`);
});

// A job skipped by a condition still lets its workflow succeed: the verdict job must wait for
// every job, fail unless each succeeded, and "CI passed" must require it.
test('"CI passed" requires every validation job to succeed, none skipped', () => {
  const validate = workflows['validate.yml'];
  const all = jobs(validate);
  const verdict = all.find(j => j.name === 'verdict');
  assert.ok(verdict, 'validate.yml has a verdict job');
  assert.deepEqual(needs(verdict).sort(), all.filter(j => j !== verdict).map(j => j.name).sort(), 'the verdict waits for every job');
  const runsAfter = (failed, cancelled) => truthy(interpolate(verdict.text.match(/^    if: (.*)$/m)[1], { $status: { failed, cancelled } }));
  assert.equal(runsAfter(true, false), true, 'the verdict runs after a failure');
  assert.equal(runsAfter(false, true), false, 'a cancelled run reports nothing');
  const [step, ...more] = stepList(steps(validate, verdict));
  assert.equal(more.length, 0);
  assert.equal(step.env.NEEDS, '${{ toJSON(needs) }}');
  assert.match(steps(validate, verdict), /^          jq -e 'length > 0 and all\(\.\[\]; \.result == "success"\)' <<<"\$NEEDS" >\/dev\/null\n          echo verdict=passed >> "\$GITHUB_OUTPUT"$/m);
  assert.equal(mapping(validate, verdict, 'outputs').verdict, `\${{ steps.${step.id}.outputs.verdict }}`);
  assert.match(validate, /^on:\n  workflow_call:\n    outputs:\n      verdict:\n(?:        description: .*\n)?        value: \$\{\{ jobs\.verdict\.outputs\.verdict \}\}$/m);

  // Jobs may be conditional only on the results of those they need, never on the event.
  const conditional = Object.fromEntries(all.filter(j => /^    if:/m.test(j.text)).map(j => [j.name, j.text.match(/^    if: (.*)$/m)[1]]));
  assert.deepEqual(conditional, {
    install: "${{ !cancelled() && needs.package.result == 'success' }}",
    verdict: '${{ !cancelled() }}',
  });
  for (const [, condition] of validate.matchAll(/^\s+(?:- )?if: (.*)$/gm)) {
    assert.doesNotMatch(condition, /\b(?:github|inputs|vars|env|secrets)\./, `a condition on the event or its inputs: ${condition}`);
  }

  const required = jobs(workflows['ci.yml']).find(j => j.name === 'required');
  assert.match(required.text, /^    name: CI passed$/m);
  assert.deepEqual(needs(required), ['validate']);
  assert.match(required.text, /^    if: \$\{\{ always\(\) && !cancelled\(\) \}\}$/m);
  const [gate] = stepList(steps(workflows['ci.yml'], required));
  assert.deepEqual(gate.env, { RESULT: '${{ needs.validate.result }}', VERDICT: '${{ needs.validate.outputs.verdict }}' });
  assert.match(required.text, /^          test "\$RESULT" = success\n          test "\$VERDICT" = passed$/m);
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

// GitHub's expression truthiness.
const truthy = v => !(v === false || v === null || v === 0 || v === '' || Number.isNaN(v));

// GitHub's expression syntax, the subset the workflows' tested expressions use: string, number
// and boolean literals, context paths, ! == != && ||, parentheses, format(), startsWith() and the
// status functions. Strings compare and startsWith() matches ignoring case, as GitHub's do;
// anything else throws.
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
    // Job status, from context.$status: { failed, cancelled }.
    always: () => true,
    cancelled: () => Boolean(context.$status?.cancelled),
    failure: () => Boolean(context.$status?.failed),
    success: () => !context.$status?.failed && !context.$status?.cancelled,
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
  // Every job of the workflow lives in validate.yml, which the verdict covers.
  assert.deepEqual(jobs(ci).map(j => j.name), ['validate', 'required']);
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
