// Policies the workflows must keep, read from their structure: what actionlint and zizmor do not
// enforce on their own, or what only this repository requires.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import path from 'node:path';

// A strict reader for the YAML the workflows use: block mappings and sequences (sequences
// indented under their key), plain and single-quoted scalars, `|`/`|-`/`>`/`>-` block scalars,
// one-line flow sequences and mappings of scalars, comments, and anchors and aliases to an
// anchor defined earlier. Anything else throws (tabs, merge keys, tags, double quotes, complex
// keys, multi-line plain scalars, documents, duplicate keys), so a spelling it does not
// understand fails instead of being read wrongly.
function readYaml(source, file = 'input') {
  const fail = (n, why) => {
    throw new Error(`${file}:${n + 1}: ${why}\n(readYaml reads only the YAML the workflows use: to use more, extend it and its fixtures in tests/ci.test.mjs first.)`);
  };
  const lines = source.split('\n').map((raw, n) => {
    if (raw.includes('\t')) fail(n, 'tab');
    if (raw.includes('\r')) fail(n, 'a carriage return (CRLF line endings)');
    return { n, raw, indent: raw.match(/^ */)[0].length, text: raw.trim() };
  });
  const anchors = new Map();
  const meaningful = l => l.text !== '' && !l.text.startsWith('#');
  const next = i => { while (i < lines.length && !meaningful(lines[i])) i++; return i; };

  // A value without its trailing ` #` comment: quotes count only in quoted and flow values.
  const uncomment = (s, n) => {
    const quotes = /^['\[{]/.test(s);
    let q = false;
    for (let i = 0; i < s.length; i++) {
      if (quotes && s[i] === "'") q = !q;
      else if (!q && s[i] === '#' && (i === 0 || s[i - 1] === ' ')) return s.slice(0, i).trimEnd();
    }
    if (q) fail(n, 'unterminated quote');
    return s;
  };
  const plain = (s, n) => {
    if (/^[!%@`"?|>&*\[\]{},]/.test(s) || /^- /.test(s) || s === '-') fail(n, `unsupported scalar: ${s}`);
    if (/: |:$/.test(s)) fail(n, `a colon in a plain scalar: ${s}`);
    if (/^(?:yes|no|on|off|y|n|true|false|null)$/i.test(s) && !/^(?:true|false|null)$/.test(s)) fail(n, `ambiguous scalar: ${s}`);
    if (s === 'true') return true;
    if (s === 'false') return false;
    if (s === 'null' || s === '~') return null;
    if (/^-?(?:0|[1-9]\d*)$/.test(s)) return Number(s);
    if (/^[-+]?0[\doxb]|^\+\d|^[-+]?\.(?:inf|nan)$/i.test(s)) fail(n, `unsupported number: ${s}`);
    if (/^[-+.\d]/.test(s) && /^[-+]?(?:\d+\.?\d*|\.\d+)(?:e[-+]?\d+)?$/i.test(s)) fail(n, `unsupported number: ${s}`);
    return s;
  };
  const quoted = (s, n) => {
    const m = s.match(/^'((?:[^']|'')*)'$/);
    if (!m) fail(n, `unsupported quoting: ${s}`);
    return m[1].replace(/''/g, "'");
  };
  const scalar = (s, n) => s.startsWith("'") ? quoted(s, n) : plain(s, n);
  // `[a, b]` or `{ k: v, k: v }` on one line, of scalars only.
  const flow = (s, n) => {
    const open = s[0];
    const close = open === '[' ? ']' : '}';
    if (s.at(-1) !== close) fail(n, `unterminated flow collection: ${s}`);
    const body = s.slice(1, -1).trim();
    const items = [];
    let item = '';
    let q = false;
    for (const c of body) {
      if (c === "'") q = !q;
      if (!q && '[]{}'.includes(c)) fail(n, `nested flow collection: ${s}`);
      if (!q && c === ',') { items.push(item.trim()); item = ''; } else item += c;
    }
    if (body !== '') items.push(item.trim());
    if (items.some(i => i === '')) fail(n, `empty flow item: ${s}`);
    if (open === '[') return items.map(i => scalar(i, n));
    const map = {};
    for (const i of items) {
      const m = i.match(/^([A-Za-z0-9_][\w.-]*): (.+)$/);
      if (!m) fail(n, `unsupported flow mapping entry: ${i}`);
      if (m[1] === '__proto__') fail(n, 'the key __proto__');
      if (Object.hasOwn(map, m[1])) fail(n, `duplicate key ${m[1]}`);
      map[m[1]] = scalar(m[2], n);
    }
    return map;
  };
  // A block scalar's lines after line i, more indented than parent.
  const blockScalar = (header, i, parent) => {
    const m = header.match(/^([|>])(-?)$/);
    if (!m) fail(i, `unsupported block scalar header: ${header}`);
    const body = [];
    let j = i + 1;
    while (j < lines.length && (lines[j].text === '' || lines[j].indent > parent)) body.push(lines[j++]);
    while (body.length && body.at(-1).text === '') { body.pop(); j--; }
    if (!body.length) fail(i, 'empty block scalar');
    if (body[0].text === '') fail(i, 'a block scalar starting with a blank line');
    const indent = body[0].indent;
    const content = body.map(l => {
      if (l.text !== '' && l.indent < indent) fail(l.n, 'block scalar line less indented than its first');
      return l.text === '' ? '' : l.raw.slice(indent);
    });
    let value;
    if (m[1] === '|') value = content.join('\n');
    else {
      if (content.some(c => c.startsWith(' '))) fail(i, 'more-indented lines in a folded scalar');
      value = content.reduce((out, c, k) => k === 0 ? c : out + (c === '' ? '\n' : content[k - 1] === '' ? c : ` ${c}`), '');
    }
    return { value: m[2] === '-' ? value : `${value}\n`, end: j };
  };
  // The value after `key:` or `- ` on line i (rest), whose block children are deeper than parent.
  const value = (rest, i, parent) => {
    let anchor = null;
    const a = rest.match(/^&([\w-]+)(?: +(.*))?$/);
    if (a) { anchor = a[1]; rest = a[2] ?? ''; if (anchors.has(anchor)) fail(i, `anchor ${anchor} defined twice`); }
    let result;
    if (rest === '') {
      const j = next(i + 1);
      if (j < lines.length && lines[j].indent > parent) result = block(j, lines[j].indent);
      else { if (anchor) fail(i, 'anchor on an empty value'); result = { value: null, end: i + 1 }; }
    } else if (rest.startsWith('*')) {
      const m = rest.match(/^\*([\w-]+)$/);
      if (!m || !anchors.has(m[1])) fail(i, `alias to an unknown anchor: ${rest}`);
      if (anchor) fail(i, 'anchor on an alias');
      result = { value: anchors.get(m[1]), end: i + 1 };
    } else if (/^[|>]/.test(rest)) result = blockScalar(rest, i, parent);
    else if (/^[\[{]/.test(rest)) result = { value: flow(rest, i), end: i + 1 };
    else result = { value: scalar(rest, i), end: i + 1 };
    if (anchor) anchors.set(anchor, result.value);
    const j = next(result.end);
    if (j < lines.length && lines[j].indent > parent && result.end === i + 1 && rest !== '') fail(j, 'unexpected indentation (a multi-line plain scalar?)');
    return result;
  };
  const block = (i, indent) => (/^-( |$)/.test(lines[i].text) ? sequence : mapping)(i, indent);
  const mapping = (i, indent) => {
    const map = {};
    while (i < lines.length) {
      const l = lines[i];
      if (l.indent < indent) break;
      if (l.indent > indent) fail(l.n, 'unexpected indentation');
      if (/^-( |$)/.test(l.text)) fail(l.n, 'a sequence item where a mapping key was expected (sequences must be indented under their key)');
      const m = l.text.match(/^([A-Za-z0-9_$][^\s:'"{}\[\],#&*!|>]*):(?: +(.*))?$/);
      if (!m) fail(l.n, `unsupported mapping entry: ${l.text}`);
      if (m[1] === '<<') fail(l.n, 'merge key');
      if (m[1] === '__proto__') fail(l.n, 'the key __proto__');
      if (Object.hasOwn(map, m[1])) fail(l.n, `duplicate key ${m[1]}`);
      const r = value(uncomment(m[2] ?? '', l.n), i, indent);
      map[m[1]] = r.value;
      i = next(r.end);
    }
    return { value: map, end: i };
  };
  const sequence = (i, indent) => {
    const seq = [];
    while (i < lines.length) {
      const l = lines[i];
      if (l.indent < indent) break;
      if (l.indent > indent) fail(l.n, 'unexpected indentation');
      if (!/^-( |$)/.test(l.text)) fail(l.n, 'a mapping key where a sequence item was expected');
      const rest = uncomment(l.text.slice(1).trim(), l.n);
      let r;
      if (/^[A-Za-z0-9_$][^\s:'"{}\[\],#&*!|>]*:( |$)/.test(rest)) {
        // A mapping that starts on the item's line: read it as if `- ` were indentation.
        lines[i] = { ...l, indent: indent + 2, text: rest };
        r = mapping(i, indent + 2);
      } else r = value(rest, i, indent);
      seq.push(r.value);
      i = next(r.end);
    }
    return { value: seq, end: i };
  };

  for (const l of lines) if (/^(?:---|\.\.\.|%)/.test(l.text) && l.indent === 0) fail(l.n, 'document markers and directives');
  const start = next(0);
  if (start >= lines.length) fail(0, 'empty document');
  if (lines[start].indent !== 0) fail(start, 'the document must start at column 0');
  const doc = block(start, 0);
  if (next(doc.end) < lines.length) fail(next(doc.end), 'content after the document');
  return doc.value;
}

const dir = '.github/workflows';
const texts = Object.fromEntries(readdirSync(dir).filter(f => /\.ya?ml$/.test(f))
  .map(f => [f, readFileSync(`${dir}/${f}`, 'utf8')]));
// Every assertion below on a workflow's structure reads it through readYaml: anchors and aliases
// resolved, block scalars folded. Only the pinned actions' version comments are read as text.
const workflows = Object.fromEntries(Object.entries(texts).map(([f, text]) => [f, readYaml(text, f)]));
const validate = workflows['validate.yml'];

// GitHub's expression truthiness, and its conversion of a value to a string.
const truthy = v => !(v === false || v === null || v === undefined || v === 0 || v === '' || Number.isNaN(v));
const text = v => v === null || v === undefined ? '' : String(v);

function tokenize(expression) {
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
  return tokens;
}

// GitHub's expression syntax, the subset the workflows' tested expressions use: string, number
// and boolean literals, context paths, ! == != && ||, parentheses, format(), startsWith() and the
// status functions. Strings compare and startsWith() matches ignoring case, as GitHub's do;
// anything else throws.
function evaluate(expression, context) {
  const tokens = tokenize(expression);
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

// The `${{ }}` expressions of a workflow value, in order, with the literal text around them. An
// expression ends at the first `}}` outside a string literal.
function segments(template) {
  const parts = [];
  let i = 0;
  while (i < template.length) {
    const start = template.indexOf('${{', i);
    if (start < 0) { parts.push({ text: template.slice(i) }); break; }
    parts.push({ text: template.slice(i, start) });
    let j = start + 3;
    let quoted = false;
    for (; j < template.length; j++) {
      if (template[j] === "'") quoted = !quoted;
      else if (!quoted && template.startsWith('}}', j)) break;
    }
    assert.ok(j < template.length, `unterminated expression in ${template}`);
    parts.push({ expression: template.slice(start + 3, j) });
    i = j + 2;
  }
  return parts.filter(p => p.expression !== undefined || p.text !== '');
}

// A workflow value: one expression alone gives its value, otherwise a string; non-strings as is.
function interpolate(template, context) {
  if (typeof template !== 'string') return template;
  const parts = segments(template);
  if (parts.length === 1 && parts[0].expression !== undefined) return evaluate(parts[0].expression, context);
  return parts.map(p => p.expression !== undefined ? text(evaluate(p.expression, context)) : p.text).join('');
}

// An `if:` (with or without `${{ }}`), evaluated; no `if:` means success().
function condition(value, context) {
  if (value === undefined) return !context.$status?.failed && !context.$status?.cancelled;
  assert.equal(typeof value, 'string', `a condition that is not an expression: ${JSON.stringify(value)}`);
  return truthy(segments(value).some(p => p.expression !== undefined) ? interpolate(value, context) : evaluate(value, context));
}

// The context paths an `if:` reads, and the functions it calls.
function references(value) {
  const parts = segments(value);
  const expressions = parts.some(p => p.expression !== undefined) ? parts.map(p => p.expression ?? '') : [value];
  const tokens = expressions.flatMap(tokenize);
  return {
    paths: tokens.filter((t, i) => t.name && tokens[i + 1]?.op !== '(').map(t => t.name),
    functions: tokens.filter((t, i) => t.name && tokens[i + 1]?.op === '(').map(t => t.name),
  };
}

// A job's `needs`, as a list.
const needsOf = job => job.needs === undefined ? [] : Array.isArray(job.needs) ? job.needs : [job.needs];

// A job's matrix legs: the product of its axes, or its `include:` rows; one leg with no matrix.
// Forms the workflows do not use (exclude, both axes and include, an expression for a matrix,
// an empty axis, other strategy keys) throw, so none slips past the checks below.
function legs(name, job) {
  if (job.strategy === undefined) return [{}];
  const strategy = job.strategy;
  assert.ok(strategy && typeof strategy === 'object', `${name}: strategy`);
  for (const key of Object.keys(strategy)) assert.ok(['fail-fast', 'matrix'].includes(key), `${name}: unsupported strategy key ${key}`);
  const matrix = strategy.matrix;
  assert.ok(matrix && typeof matrix === 'object' && !Array.isArray(matrix), `${name}: matrix must be a mapping`);
  const scalar = v => ['string', 'number', 'boolean'].includes(typeof v);
  const axes = Object.entries(matrix).filter(([key]) => key !== 'include');
  for (const [key, values] of axes) {
    assert.notEqual(key, 'exclude', `${name}: unsupported matrix exclude`);
    assert.ok(Array.isArray(values) && values.length > 0 && values.every(scalar), `${name}: matrix axis ${key} must be a non-empty list of scalars`);
  }
  if (matrix.include !== undefined) {
    assert.equal(axes.length, 0, `${name}: a matrix with both axes and include rows`);
    assert.ok(Array.isArray(matrix.include) && matrix.include.length > 0, `${name}: include must be a non-empty list`);
    for (const row of matrix.include) assert.ok(row && typeof row === 'object' && Object.values(row).every(scalar), `${name}: include rows are mappings of scalars`);
    return matrix.include;
  }
  assert.ok(axes.length > 0, `${name}: an empty matrix`);
  return axes.reduce((all, [key, values]) => all.flatMap(leg => values.map(v => ({ ...leg, [key]: v }))), [{}]);
}

// The runner a leg of a job takes, and its OS.
function runner(name, job, leg) {
  assert.equal(typeof job['runs-on'], 'string', `${name}: runs-on`);
  const value = interpolate(job['runs-on'], { matrix: leg });
  assert.equal(typeof value, 'string', `${name}: runs-on`);
  return value;
}
function osOf(runnerName) {
  if (runnerName.startsWith('ubuntu-')) return 'Linux';
  if (runnerName.startsWith('macos-')) return 'macOS';
  assert.fail(`unknown runner ${runnerName}`);
}

// A step named by its action, its one-line command, or the name (or id) of a multi-line one.
function stepId(step) {
  if (step.uses !== undefined) return step.uses.replace(/@.*/, '');
  assert.equal(typeof step.run, 'string', `a step with neither uses nor run: ${JSON.stringify(step)}`);
  if (!step.run.trimEnd().includes('\n')) return step.run.trimEnd();
  const id = step.name ?? step.id;
  assert.equal(typeof id, 'string', `a multi-line step needs a name or id: ${step.run.slice(0, 60)}`);
  return id;
}

// The steps a leg of a job runs, their `if:` evaluated against its runner OS and matrix.
function ran(name, job, leg) {
  const os = osOf(runner(name, job, leg));
  assert.ok(Array.isArray(job.steps), `${name}: steps`);
  return job.steps.filter(step => condition(step.if, { runner: { os }, matrix: leg })).map(stepId);
}

const platforms = ['linux-x64', 'linux-arm64', 'darwin-x64', 'darwin-arm64'];
// Each platform's runner and release target.
const native = {
  'linux-x64': { runner: 'ubuntu-24.04', target: 'x86_64-unknown-linux-musl' },
  'linux-arm64': { runner: 'ubuntu-24.04-arm', target: 'aarch64-unknown-linux-musl' },
  'darwin-x64': { runner: 'macos-15-intel', target: 'x86_64-apple-darwin' },
  'darwin-arm64': { runner: 'macos-15', target: 'aarch64-apple-darwin' },
};
const linux = platform => platform.startsWith('linux-');

// Every validation job's steps, in order and in full: each step's command (`run`, its whole
// script), `env`, action inputs (`with`) and condition, and any other key a step sets, except
// its display name, `id` and `timeout-minutes`. Steps are compared by content, never by name, so
// a deleted line, a changed input or an added key fails. A maintainer changing a step copies the
// new text here: the test's diff then shows the same change as the workflow's.
const script = (...lines) => `${lines.join('\n')}\n`;
const CHECKOUT = { uses: 'actions/checkout', with: { 'persist-credentials': false } };
const SETUP_NODE = { uses: 'actions/setup-node', with: { 'node-version': '24.16.0', 'package-manager-cache': false } };
const RUST = { run: 'rustup toolchain install 1.93.1 --profile minimal' };
const RUST_FOR_TARGET = { run: 'rustup toolchain install 1.93.1 --profile minimal --component clippy --target "$TARGET"' };
const MUSL = { if: "runner.os == 'Linux'", run: script(
  'fetch() { sudo timeout -k 10 90 apt-get -qq "$@"; }',
  'fetched=false',
  'for attempt in 1 2 3; do',
  '  if fetch update && fetch install -y --download-only musl-tools; then',
  '    fetched=true',
  '    break',
  '  fi',
  '  echo "::warning::musl-tools download attempt $attempt failed or timed out"',
  '  if [ "$attempt" -lt 3 ]; then sleep 10; fi',
  'done',
  '[ "$fetched" = true ]',
  'sudo timeout -k 10 90 apt-get -qq install -y --no-download musl-tools',
  'command -v musl-gcc',
) };
const STEPS = {
  checks: [
    CHECKOUT,
    SETUP_NODE,
    RUST_FOR_TARGET,
    MUSL,
    { run: 'node --test tests/*.test.mjs' },
    { run: 'cargo +1.93.1 clippy --locked --all-targets -- -D warnings' },
    { if: "runner.os == 'Linux'", run: 'cargo +1.93.1 clippy --locked --all-targets --target "$TARGET" -- -D warnings' },
    { run: 'cargo +1.93.1 test --locked --all-targets' },
  ],
  build: [
    CHECKOUT,
    SETUP_NODE,
    RUST_FOR_TARGET,
    MUSL,
    { env: { MACOSX_DEPLOYMENT_TARGET: '13.0' }, run: 'cargo +1.93.1 build --locked --release --target "$TARGET"' },
    { run: 'node scripts/artifact.mjs "$PLATFORM" "target/$TARGET/release/stack"' },
    { uses: 'actions/upload-artifact', with: { name: 'native-${{ matrix.platform }}', path: 'artifacts/${{ matrix.platform }}/', 'if-no-files-found': 'error', 'retention-days': 7 } },
  ],
  services: [
    CHECKOUT,
    { uses: 'actions/download-artifact', with: { name: 'native-${{ matrix.platform }}', path: 'dist-bin' } },
    { env: { PLATFORM: '${{ matrix.platform }}' }, run: script(
      'chmod +x dist-bin/stack',
      'info=dist-bin/build-info.json',
      'test "$(jq -r .platform "$info")" = "$PLATFORM"',
      'test "$(jq -r .commit "$info")" = "$(git rev-parse HEAD)"',
      'if command -v sha256sum >/dev/null; then',
      "  sum=$(sha256sum dist-bin/stack | cut -d' ' -f1)",
      'else',
      "  sum=$(shasum -a 256 dist-bin/stack | cut -d' ' -f1)",
      'fi',
      "test \"$sum\" = \"$(jq -r .sha256 \"$info\")\" || { echo \"dist-bin/stack has SHA-256 $sum, not build-info.json's\" >&2; exit 1; }",
      "if [ \"$RUNNER_OS\" = Linux ]; then file -b dist-bin/stack | grep -Eq 'statically linked|static-pie linked'; fi",
      'dist-bin/stack --version',
      'mkdir -p "$RUNNER_TEMP/evidence/smoke" "$RUNNER_TEMP/evidence/scenarios"',
    ) }, // Verify the packaged binary is the one built from this commit
    { env: { STACK_SMOKE_EVIDENCE: '${{ runner.temp }}/evidence/smoke', STACK_SMOKE_SECONDS: '660' }, run: 'bash tests/e2e/clean-machine.sh dist-bin/stack' }, // Clean-machine smoke (setup, doctor, compile --locked, up, exec and run, down)
    { env: { MISE_PLATFORM: '${{ matrix.mise }}', MISE_SHA256: '${{ matrix.mise_sha256 }}' }, run: script(
      "version=$(sed -n 's/^pub const MISE_VERSION: &str = \"\\(.*\\)\";$/\\1/p' src/setup.rs)",
      'test -n "$version"',
      'scripts/ci/fetch-verified.sh "https://github.com/jdx/mise/releases/download/v$version/mise-v$version-$MISE_PLATFORM.tar.gz" "$MISE_SHA256" "$RUNNER_TEMP/mise.tgz"',
      'tar -xzf "$RUNNER_TEMP/mise.tgz" -C "$RUNNER_TEMP"',
      "if [ \"$RUNNER_OS\" = Linux ]; then file -b \"$RUNNER_TEMP/mise/bin/mise\" | grep -Eq 'statically linked|static-pie linked'; fi",
      '"$RUNNER_TEMP/mise/bin/mise" --version',
      'echo "$RUNNER_TEMP/mise/bin" >> "$GITHUB_PATH"',
    ) }, // Install pinned mise
    SETUP_NODE,
    { run: 'STACK_TEST_MISE="$(command -v mise)" STACK_TEST_BINARY="$PWD/dist-bin/stack" node --test tests/provider-boundary.test.mjs' }, // Verify real mise configuration isolation
    { if: 'matrix.registry', run: script(
      'docker run -d --name stack-e2e-registry -p 127.0.0.1:5000:5000 registry:2.8.3',
      'ready=false',
      'for _ in $(seq 1 30); do',
      '  if curl --connect-timeout 2 --max-time 3 -fsS http://127.0.0.1:5000/v2/; then',
      '    ready=true',
      '    break',
      '  fi',
      '  sleep 1',
      'done',
      'if [ "$ready" != true ]; then',
      '  docker logs stack-e2e-registry',
      '  exit 1',
      'fi',
      'echo "STACK_E2E_REGISTRY=localhost:5000" >> "$GITHUB_ENV"',
    ) }, // Start a local OCI registry
    { env: { STACK_E2E_RESULTS: '${{ runner.temp }}/evidence/e2e-results.jsonl', STACK_E2E_EVIDENCE: '${{ runner.temp }}/evidence/scenarios' }, run: 'bash tests/e2e/native.sh dist-bin/stack' },
    { if: 'always()', run: 'cat "$RUNNER_TEMP/evidence/e2e-results.jsonl" || true' },
    { env: { MISE_YES: '1' }, run: script(
      'rustup toolchain install 1.93.1 --profile minimal',
      'mise install postgres@17 redis@8',
      'cargo +1.93.1 test --locked --no-run --lib --test worktree_isolation --test pg_template_preset --test data_lifecycle --test linux_namespaces',
    ) }, // Install Rust, Postgres 17 and Redis 8 for the packaged-binary tests
    { env: { STACK_TEST_BINARY: '${{ github.workspace }}/dist-bin/stack', STACK_REQUIRE_WORKTREE_ISOLATION: '1' }, run: 'cargo +1.93.1 test --locked --test worktree_isolation -- --nocapture' }, // Real multi-worktree isolation against the packaged binary
    { env: { STACK_TEST_BINARY: '${{ github.workspace }}/dist-bin/stack', STACK_REQUIRE_PGTEMPLATE: '1', STACK_PGTEMPLATE_CLONE: '${{ matrix.clone }}' }, run: 'cargo +1.93.1 test --locked --test pg_template_preset -- --nocapture' }, // Postgres template clone on the runner's filesystem (${{ matrix.clone }})
    { env: { STACK_TEST_BINARY: '${{ github.workspace }}/dist-bin/stack', STACK_SNAPSHOT_CLONE: '${{ matrix.clone }}' }, run: script(
      'if [ "$RUNNER_OS" = Linux ]; then',
      '  fs=$(findmnt -no FSTYPE -T "${TMPDIR:-/tmp}")',
      '  echo "fixture filesystem: $fs"',
      '  [ "$fs" = ext4 ]',
      'fi',
      'cargo +1.93.1 test --locked --test data_lifecycle -- snapshot_copies_say_how_they_were_made_and_warn_of_a_full_copy --exact --nocapture 2>&1 | tee "$RUNNER_TEMP/snapshot-copy.log"',
      "grep -q 'test result: ok. 1 passed' \"$RUNNER_TEMP/snapshot-copy.log\"",
    ) }, // Snapshot copy on the runner's filesystem (${{ matrix.clone }})
    { if: "runner.os == 'Linux'", env: { STACK_TEST_BINARY: '${{ github.workspace }}/dist-bin/stack', STACK_REQUIRE_PGTEMPLATE: '1', STACK_PGTEMPLATE_CLONE: 'reflink' }, run: script(
      'if ! command -v mkfs.xfs >/dev/null; then',
      '  sudo apt-get update -qq && sudo apt-get install -yqq xfsprogs',
      'fi',
      'image="$RUNNER_TEMP/reflink.img" mnt="$RUNNER_TEMP/reflink"',
      'mounted=false',
      'cleanup() {',
      '  local status=$?',
      '  if [ "$mounted" = true ]; then',
      '    sudo umount "$mnt" || sudo umount -l "$mnt" || exit 1',
      '  fi',
      '  rm -f "$image" || exit 1',
      '  exit "$status"',
      '}',
      'trap cleanup EXIT',
      'truncate -s 1G "$image"',
      'mkfs.xfs -q -f -m reflink=1 "$image"',
      'mkdir -p "$mnt"',
      'sudo mount -o loop "$image" "$mnt"',
      'mounted=true',
      'sudo chown "$(id -u):$(id -g)" "$mnt"',
      'findmnt -no FSTYPE,OPTIONS "$mnt"',
      "sudo xfs_info \"$mnt\" | grep -o 'reflink=1'",
      'STACK_PGTEMPLATE_DIR="$mnt" cargo +1.93.1 test --locked --test pg_template_preset -- --nocapture',
      'STACK_SNAPSHOT_TEST_DIR="$mnt" STACK_SNAPSHOT_CLONE=reflink \\',
      '  cargo +1.93.1 test --locked --test data_lifecycle -- snapshot_copies_say_how_they_were_made_and_warn_of_a_full_copy --exact --nocapture 2>&1 | tee "$RUNNER_TEMP/snapshot-reflink.log"',
      "grep -q 'test result: ok. 1 passed' \"$RUNNER_TEMP/snapshot-reflink.log\"",
    ) }, // Postgres template clone and snapshot on XFS with reflink (FICLONE)
    { if: "runner.os == 'Linux'", env: { STACK_REQUIRE_LINUX_NAMESPACES: '1' }, run: script(
      'restricted=$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || echo absent)',
      'echo "kernel $(uname -r); apparmor_restrict_unprivileged_userns=$restricted"',
      'if [ "$restricted" = 1 ]; then sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0; fi',
      'cargo +1.93.1 test --locked --test linux_namespaces -- --nocapture',
      'cargo +1.93.1 test --locked --lib -- process::tests::linux_pid1_deferred_shutdown_exits_128_plus_signal_with_single_warning --exact --nocapture',
    ) }, // Real bind mounts and PID namespace visibility (Linux namespaces)
    { if: 'always()', uses: 'actions/upload-artifact', with: { name: 'services-evidence-${{ matrix.platform }}', path: '${{ runner.temp }}/evidence/', 'if-no-files-found': 'warn', 'retention-days': 7 } },
  ],
  lint: [
    CHECKOUT,
    { run: 'scripts/ci/lint.sh' },
  ],
  dependencies: [
    CHECKOUT,
    RUST,
    { env: { CARGO: 'cargo +1.93.1' }, run: 'scripts/ci/dependency-policy.sh pinned' },
  ],
  oci: [
    CHECKOUT,
    RUST,
    { run: 'cargo +1.93.1 build --locked' },
    { run: 'bash tests/e2e/ci-oci.sh target/debug/stack' },
  ],
  formal: [
    CHECKOUT,
    RUST,
    { run: script(
      'test -x "$JAVA_HOME_17_X64/bin/java" || { echo "no Java 17 at JAVA_HOME_17_X64=$JAVA_HOME_17_X64" >&2; exit 1; }',
      'echo "$JAVA_HOME_17_X64/bin" >> "$GITHUB_PATH"',
      '"$JAVA_HOME_17_X64/bin/java" -version',
      'if ! command -v psql >/dev/null; then',
      '  sudo apt-get update -qq && sudo apt-get install -yqq postgresql-client',
      'fi',
      'psql --version',
    ) },
    { run: 'verification/check.sh "$SKILL"' },
    { if: 'always()', uses: 'actions/upload-artifact', with: { name: 'verification-${{ matrix.skill }}', path: script(
      'target/verification/${{ matrix.skill }}.*/',
      '!target/verification/**/*.states',
      '!target/verification/**/*.states/**',
    ), 'if-no-files-found': 'warn', 'retention-days': 14 } },
  ],
  package: [
    CHECKOUT,
    SETUP_NODE,
    { uses: 'actions/download-artifact', with: { pattern: 'native-*', path: 'downloads' } },
    { env: { RELEASE_TAG: "${{ startsWith(github.ref, 'refs/tags/') && github.ref_name || '' }}" }, run: script(
      'mkdir artifacts',
      'for platform in linux-x64 linux-arm64 darwin-x64 darwin-arm64; do',
      '  mv "downloads/native-$platform" "artifacts/$platform"',
      'done',
      'node scripts/package.mjs',
      'mkdir dist',
      'npm pack ./npm --pack-destination dist --ignore-scripts',
    ) },
    { uses: 'actions/upload-artifact', with: { name: 'npm-package', path: 'dist/*.tgz', 'if-no-files-found': 'error', 'retention-days': 30 } },
  ],
  install: [
    CHECKOUT,
    SETUP_NODE,
    { uses: 'actions/download-artifact', with: { name: 'npm-package', path: 'dist' } },
    { run: 'node scripts/smoke-install.mjs dist/*.tgz' },
  ],
  verdict: [
    { env: { NEEDS: '${{ toJSON(needs) }}' }, run: script(
      'jq -r \'to_entries[] | "\\(.key): \\(.value.result)"\' <<<"$NEEDS"',
      'if ! jq -e -s \'length == 1 and (.[0] | type == "object" and length > 0 and all(.[]; .result == "success"))\' <<<"$NEEDS" >/dev/null; then exit 1; fi',
      'echo verdict=passed >> "$GITHUB_OUTPUT"',
    ) },
  ],
};
// The table each validation job's steps must match.
const stepsFor = name => STEPS[name.replace(/^(build|services)-.*$/, '$1')];
// A step as the table holds it.
const content = step => {
  const { name, id, 'timeout-minutes': timeout, ...rest } = step;
  return rest.uses === undefined ? rest : { ...rest, uses: rest.uses.replace(/@.*/, '') };
};

// Each validation job's environment for a matrix leg, evaluated: no job has one but these.
const JOB_ENV = {
  checks: leg => ({ TARGET: native[leg.platform].target, PLATFORM: leg.platform }),
  build: leg => ({ TARGET: native[leg.platform].target, PLATFORM: leg.platform }),
  formal: leg => ({ SKILL: leg.skill, CARGO: 'cargo +1.93.1', CARGO_BUILD_JOBS: '4', STACK_REQUIRE_PSQL: '1' }),
};

// Every job of every workflow, with its steps, for the policies that hold everywhere.
const allJobs = Object.entries(workflows).flatMap(([file, w]) => Object.entries(w.jobs).map(([name, job]) => ({ file, name, job })));

test('the reader refuses YAML it does not understand', () => {
  const refuses = [
    ['a tab', 'a:\n\tb: 1\n'],
    ['a merge key', 'a: &x\n  b: 1\nc:\n  <<: *x\n'],
    ['an alias to an unknown anchor', 'a: *x\n'],
    ['an alias before its anchor', 'a: *x\nb: &x 1\n'],
    ['a duplicate key', 'a: 1\na: 2\n'],
    ['a double-quoted scalar', 'a: "b"\n'],
    ['a multi-line plain scalar', 'a: b\n  c\n'],
    ['a sequence at its key\'s indent', 'a:\n- b\n'],
    ['a nested flow collection', 'a: [b, [c]]\n'],
    ['a tag', 'a: !!str b\n'],
    ['a YAML 1.1 boolean', 'a: yes\n'],
    ['a float', 'a: 1.5\n'],
    ['a document marker', '---\na: 1\n'],
    ['a complex key', '? a\n: b\n'],
    ['a colon in a plain scalar', 'a: b: c\n'],
    ['a block scalar keep indicator', 'a: |+\n  b\n'],
    ['more-indented folded lines', 'a: >-\n  b\n    c\n'],
    ['the key __proto__', 'jobs:\n  a: 1\n  __proto__:\n    b: 1\n'],
    ['__proto__ in a flow mapping', 'a: { __proto__: 1 }\n'],
    ['CRLF line endings', 'a: 1\r\nb: 2\r\n'],
    ['a literal starting with a blank line', 'a: |\n\n  b\n'],
    ['an octal number', 'a: 0o77\n'],
    ['a hexadecimal number', 'a: 0x1F\n'],
    ['a leading-zero number', 'a: 0777\n'],
  ];
  // Keys Object.prototype has are ordinary keys.
  assert.deepEqual(Object.keys(readYaml('jobs:\n  constructor: 1\n  toString: 2\n  hasOwnProperty: 3\n  lint: 4\n', 'keys').jobs), ['constructor', 'toString', 'hasOwnProperty', 'lint']);
  assert.deepEqual(Object.keys(readYaml('a: { constructor: 1, toString: 2 }\n', 'flow keys').a), ['constructor', 'toString']);
  for (const [why, source] of refuses) assert.throws(() => readYaml(source, why), Error, why);
  assert.deepEqual(readYaml("a: &x\n  b: 'c''d' # note\n  e: [f, 'g, h']\ni: *x\nj: >-\n  k\n  l\n\n  m\nn: |\n  o\n  p\nq:\n  - &y\n    r: 1\n  - *y\n  - { s: true, t: null }\n", 'fixture'),
    { a: { b: "c'd", e: ['f', 'g, h'] }, i: { b: "c'd", e: ['f', 'g, h'] }, j: 'k l\nm', n: 'o\np\n', q: [{ r: 1 }, { r: 1 }, { s: true, t: null }] });
});

test('the expression evaluator reads `}}` inside a string as text', () => {
  assert.equal(evaluate("format('{{{0}}}', 'x')", {}), '{x}');
  assert.equal(interpolate("${{ format('{{{0}}}', 'x') }}", {}), '{x}');
  assert.equal(interpolate("a-${{ format('}}{0}', 'x') }}-b", {}), 'a-}x-b');
  assert.throws(() => evaluate("format('{0}-{1}', 'x')", {}), /\{1\} but 1 argument/);
  assert.throws(() => evaluate("format('{x}', 'x')", {}), /unsupported brace/);
});

test('every workflow starts with no permissions, and every job asks for its own', () => {
  for (const [file, w] of Object.entries(workflows)) {
    assert.deepEqual(w.permissions, {}, `${file}: no top-level permissions: {}`);
    for (const [name, job] of Object.entries(w.jobs)) {
      assert.ok(job.permissions && typeof job.permissions === 'object' && !Array.isArray(job.permissions), `${file}: job ${name} declares no permissions mapping`);
    }
  }
});

test('only the release jobs that need them may write or mint tokens', () => {
  const allowed = { 'release.yml': { 'id-token': ['publish'], contents: ['github-release'] } };
  for (const { file, name, job } of allJobs) {
    for (const [scope, level] of Object.entries(job.permissions)) {
      assert.ok(['read', 'write', 'none'].includes(level), `${file}: job ${name}: ${scope}: ${level}`);
      if (level === 'write') assert.ok(allowed[file]?.[scope]?.includes(name), `${file}: job ${name} is granted ${scope}: write`);
    }
  }
});

test('every action is pinned by a full commit SHA, or is this repository at the running commit', () => {
  for (const { file, name, job } of allJobs) {
    for (const ref of [job.uses, ...(job.steps ?? []).map(s => s.uses)].filter(r => r !== undefined)) {
      assert.ok(/^\$\//.test(ref) || /^[\w.-]+\/[\w./-]+@[0-9a-f]{40}$/.test(ref), `${file}: ${name}: uses ${ref}`);
    }
  }
  // The version a SHA stands for is a comment, so only the text shows it.
  for (const [file, source] of Object.entries(texts)) {
    for (const [line, ref] of source.matchAll(/^\s*(?:- )?uses:\s*([^\s$][^\s#]*@[0-9a-f]{40})(.*)$/gm)) {
      assert.match(line, /# v\d+(\.\d+)*$/, `${file}: ${ref} names no version tag in a comment`);
    }
  }
});

test('no run script interpolates an expression; values reach scripts through env', () => {
  for (const { file, name, job } of allJobs) {
    for (const step of job.steps ?? []) {
      if (step.run !== undefined) assert.ok(!String(step.run).includes('${{'), `${file}: ${name}: expression in a run script: ${step.run}`);
    }
  }
});

test('every runner job and step has a timeout, runs a command, and none continues on error or changes the shell', () => {
  for (const [file, w] of Object.entries(workflows)) assert.equal(w.defaults?.run?.shell, undefined, `${file}: a default shell`);
  for (const { file, name, job } of allJobs) {
    // Every run step uses the runner's default shell (bash -e on Linux and macOS): a `shell:`
    // without -e would let a failing command pass. None is allowed.
    assert.equal(job.defaults?.run?.shell, undefined, `${file}: job ${name} sets a default shell`);
    // A job may fail its run only by failing: none, and no step, may continue on error.
    assert.ok(!('continue-on-error' in job), `${file}: job ${name} sets continue-on-error`);
    if (job.uses !== undefined) continue;
    assert.ok(Number.isInteger(job['timeout-minutes']) && job['timeout-minutes'] > 0, `${file}: job ${name} has no timeout`);
    assert.ok(Array.isArray(job.steps) && job.steps.some(step => typeof step.run === 'string'), `${file}: job ${name} runs no command`);
    for (const step of job.steps) {
      assert.ok(!('continue-on-error' in step), `${file}: ${name}: step ${stepId(step)} sets continue-on-error`);
      assert.ok(!('shell' in step), `${file}: ${name}: step ${stepId(step)} sets shell: ${step.shell}`);
      assert.ok(Number.isInteger(step['timeout-minutes']) && step['timeout-minutes'] > 0, `${file}: ${name}: step ${stepId(step)} has no timeout`);
    }
  }
});

test('a matrix with several legs runs them all to the end', () => {
  for (const { file, name, job } of allJobs) {
    if (job.strategy === undefined) continue;
    if (legs(name, job).length > 1) assert.equal(job.strategy['fail-fast'], false, `${file}: ${name}: fail-fast: false`);
  }
});

test('the services jobs install the mise builds stack setup installs, by the same checksums, and run every scenario', () => {
  const setup = readFileSync('src/setup.rs', 'utf8');
  const assets = Object.fromEntries([...setup.matchAll(/\("(linux|macos)", "(\w+)"\) => Some\(\("([\w-]+)", "([0-9a-f]{64})"\)\)/g)]
    .map(([, os, arch, asset, sha]) => [`${os === 'macos' ? 'darwin' : 'linux'}-${arch === 'x86_64' ? 'x64' : 'arm64'}`, { asset, sha }]));
  assert.equal(Object.keys(assets).length, 4, 'src/setup.rs names four mise builds');
  const services = Object.keys(validate.jobs).filter(name => name.startsWith('services'));
  assert.deepEqual(services.sort(), ['services-darwin-arm64', 'services-linux-arm64', 'services-linux-x64']);
  for (const name of services) {
    const job = validate.jobs[name];
    const platform = name.slice('services-'.length);
    const [leg, ...more] = legs(name, job);
    assert.equal(more.length, 0, `${name}: one leg`);
    assert.equal(leg.platform, platform);
    assert.equal(runner(name, job, leg), native[platform].runner, `${name}: runner`);
    assert.deepEqual(needsOf(job), [`build-${platform}`], `${name} waits for its own build`);
    assert.equal(leg.mise, assets[platform].asset, `${platform}: CI installs ${leg.mise}, stack setup ${assets[platform].asset}`);
    assert.equal(leg.mise_sha256, assets[platform].sha, `${platform}: checksum differs from stack setup's`);
    if (linux(platform)) assert.match(leg.mise, /-musl$/, `${platform}: the static build`);
    assert.equal(leg.registry, linux(platform), `${name}: a registry where Docker provides one`);
    assert.equal(leg.clone, linux(platform) ? 'copy' : 'clonefile', `${name}: clone path`);
    assert.deepEqual(ran(name, job, leg), [
      'actions/checkout',
      'actions/download-artifact',
      'Verify the packaged binary is the one built from this commit',
      'bash tests/e2e/clean-machine.sh dist-bin/stack',
      'Install pinned mise',
      'actions/setup-node',
      'STACK_TEST_MISE="$(command -v mise)" STACK_TEST_BINARY="$PWD/dist-bin/stack" node --test tests/provider-boundary.test.mjs',
      ...(linux(platform) ? ['Start a local OCI registry'] : []),
      'bash tests/e2e/native.sh dist-bin/stack',
      'cat "$RUNNER_TEMP/evidence/e2e-results.jsonl" || true',
      'Install Rust, Postgres 17 and Redis 8 for the packaged-binary tests',
      'cargo +1.93.1 test --locked --test worktree_isolation -- --nocapture',
      'cargo +1.93.1 test --locked --test pg_template_preset -- --nocapture',
      "Snapshot copy on the runner's filesystem (${{ matrix.clone }})",
      ...(linux(platform) ? ['Postgres template clone and snapshot on XFS with reflink (FICLONE)', 'Real bind mounts and PID namespace visibility (Linux namespaces)'] : []),
      'actions/upload-artifact',
    ], `${name}: the steps that run`);
    const setupNode = job.steps.find(step => step.uses?.startsWith('actions/setup-node@'));
    assert.equal(setupNode.with['node-version'], '24.16.0');
  }
});

test('every platform runs every check, and builds its release binary once for package', () => {
  const rust = 'rustup toolchain install 1.93.1 --profile minimal --component clippy --target "$TARGET"';
  const setup = platform => ['actions/checkout', 'actions/setup-node', rust, ...(linux(platform) ? ['Install musl toolchain'] : [])];
  // The platform's environment, evaluated for a leg: exactly its target and platform.
  const environment = (name, job, leg, platform) => {
    assert.ok(job.env && typeof job.env === 'object', `${name}: env`);
    const env = Object.fromEntries(Object.entries(job.env).map(([k, v]) => [k, interpolate(v, { matrix: leg })]));
    assert.deepEqual(env, { TARGET: native[platform].target, PLATFORM: platform }, `${name} (${platform}): environment`);
  };

  const checks = validate.jobs.checks;
  assert.deepEqual(legs('checks', checks).map(leg => leg.platform), platforms, 'checks platforms');
  for (const leg of legs('checks', checks)) {
    assert.equal(runner('checks', checks, leg), native[leg.platform].runner, `checks (${leg.platform}): runner`);
    environment('checks', checks, leg, leg.platform);
    assert.deepEqual(ran('checks', checks, leg), [
      ...setup(leg.platform),
      'node --test tests/*.test.mjs',
      'cargo +1.93.1 clippy --locked --all-targets -- -D warnings',
      ...(linux(leg.platform) ? ['cargo +1.93.1 clippy --locked --all-targets --target "$TARGET" -- -D warnings'] : []),
      'cargo +1.93.1 test --locked --all-targets',
    ], `checks (${leg.platform}): the steps that run`);
  }
  const musl = checks.steps.find(step => step.name === 'Install musl toolchain');
  assert.match(musl.run, /^sudo timeout -k 10 90 apt-get -qq install -y --no-download musl-tools$/m);

  const builds = Object.keys(validate.jobs).filter(name => name.startsWith('build'));
  assert.deepEqual(builds, platforms.map(p => `build-${p}`));
  for (const name of builds) {
    const job = validate.jobs[name];
    const platform = name.slice('build-'.length);
    const [leg, ...more] = legs(name, job);
    assert.equal(more.length, 0, `${name}: one leg`);
    assert.equal(leg.platform, platform, `${name}: its platform`);
    assert.equal(runner(name, job, leg), native[platform].runner, `${name}: runner`);
    environment(name, job, leg, platform);
    assert.deepEqual(ran(name, job, leg), [
      ...setup(platform),
      'cargo +1.93.1 build --locked --release --target "$TARGET"',
      'node scripts/artifact.mjs "$PLATFORM" "target/$TARGET/release/stack"',
      'actions/upload-artifact',
    ], `${name}: the steps that run`);
    const build = job.steps.find(step => step.run === 'cargo +1.93.1 build --locked --release --target "$TARGET"');
    assert.deepEqual(build.env, { MACOSX_DEPLOYMENT_TARGET: '13.0' }, `${name}: build environment`);
    const upload = job.steps.find(step => step.uses?.startsWith('actions/upload-artifact@'));
    assert.equal(interpolate(upload.with.name, { matrix: leg }), `native-${platform}`);
    assert.equal(interpolate(upload.with.path, { matrix: leg }), `artifacts/${platform}/`);
    assert.equal(upload.with['if-no-files-found'], 'error');
    assert.doesNotMatch(JSON.stringify(job.steps), /actions\/cache|nextest|CARGO_PROFILE/, `${name}: built as the release always was`);
  }
  assert.deepEqual(needsOf(validate.jobs.package).sort(), builds.slice().sort(), 'package waits for every build and nothing else');
});

test('every validation job\'s steps are pinned in full, by content', () => {
  for (const [name, job] of Object.entries(validate.jobs)) {
    const expected = stepsFor(name);
    assert.ok(expected, `${name}: no pinned steps; add them to STEPS`);
    assert.equal(job.steps.length, expected.length, `${name}: step count`);
    job.steps.forEach((step, i) => assert.deepEqual(content(step), expected[i], `${name}: step ${i + 1} (${step.name ?? stepId(step)})`));
  }
  // ci.yml passes validate.yml nothing that could change what it tests.
  assert.deepEqual(Object.keys(workflows['ci.yml'].jobs.validate).sort(), ['permissions', 'uses']);
});

test('every validation job\'s environment, evaluated per matrix leg', () => {
  for (const [name, job] of Object.entries(validate.jobs)) {
    const expected = JOB_ENV[name.replace(/^build-.*$/, 'build')];
    for (const leg of legs(name, job)) {
      if (!expected) { assert.equal(job.env, undefined, `${name}: an environment`); continue; }
      assert.ok(job.env && typeof job.env === 'object', `${name}: env`);
      const env = Object.fromEntries(Object.entries(job.env).map(([k, v]) => [k, interpolate(v, { matrix: leg })]));
      assert.deepEqual(env, expected(leg), `${name} (${JSON.stringify(leg)}): environment`);
    }
  }
});

test('every other validation job runs exactly its steps, and every job is pinned step by step', () => {
  const checkout = 'actions/checkout';
  const rust = 'rustup toolchain install 1.93.1 --profile minimal';
  const expected = {
    lint: [checkout, 'scripts/ci/lint.sh'],
    dependencies: [checkout, rust, 'scripts/ci/dependency-policy.sh pinned'],
    oci: [checkout, rust, 'cargo +1.93.1 build --locked', 'bash tests/e2e/ci-oci.sh target/debug/stack'],
    formal: [checkout, rust, 'Require Java 17 and psql', 'verification/check.sh "$SKILL"', 'actions/upload-artifact'],
    package: [checkout, 'actions/setup-node', 'actions/download-artifact', 'Assemble checked binaries', 'actions/upload-artifact'],
    install: [checkout, 'actions/setup-node', 'actions/download-artifact', 'node scripts/smoke-install.mjs dist/*.tgz'],
    verdict: ['verdict'],
  };
  for (const [name, steps] of Object.entries(expected)) {
    const job = validate.jobs[name];
    assert.ok(job, `no job ${name}`);
    for (const leg of legs(name, job)) assert.deepEqual(ran(name, job, leg), steps, `${name}: the steps that run`);
  }
  // A job added to validate.yml must be pinned here or in the tests above.
  const pinned = ['checks', ...platforms.map(p => `build-${p}`), 'services-linux-x64', 'services-linux-arm64', 'services-darwin-arm64', ...Object.keys(expected)];
  assert.deepEqual(Object.keys(validate.jobs).sort(), pinned.sort(), 'every validation job has its steps pinned');

  // package assembles the four checked binaries into the npm-package artifact releases promote.
  const pkg = validate.jobs.package.steps;
  assert.equal(pkg.find(step => step.uses?.startsWith('actions/download-artifact@')).with.pattern, 'native-*');
  const assemble = pkg.find(step => step.name === 'Assemble checked binaries').run.split('\n');
  for (const line of [
    'for platform in linux-x64 linux-arm64 darwin-x64 darwin-arm64; do',
    '  mv "downloads/native-$platform" "artifacts/$platform"',
    'node scripts/package.mjs',
    'npm pack ./npm --pack-destination dist --ignore-scripts',
  ]) assert.ok(assemble.includes(line), `package: ${line}`);
  const upload = pkg.find(step => step.uses?.startsWith('actions/upload-artifact@')).with;
  assert.deepEqual([upload.name, upload.path, upload['if-no-files-found']], ['npm-package', 'dist/*.tgz', 'error']);
  assert.equal(validate.jobs.install.steps.find(step => step.uses?.startsWith('actions/download-artifact@')).with.name, 'npm-package');
});

test('install waits for macOS Services but runs whatever its result, once package succeeds', () => {
  const install = validate.jobs.install;
  assert.deepEqual(needsOf(install), ['package', 'services-darwin-arm64']);
  const runs = (pkg, services, cancelled = false) => condition(install.if,
    { needs: { package: { result: pkg }, 'services-darwin-arm64': { result: services } }, $status: { cancelled, failed: pkg !== 'success' || services !== 'success' } });
  assert.equal(runs('success', 'success'), true);
  assert.equal(runs('success', 'failure'), true, 'install runs when Services fails');
  assert.equal(runs('success', 'skipped'), true);
  assert.equal(runs('failure', 'success'), false);
  assert.equal(runs('skipped', 'success'), false);
  assert.equal(runs('success', 'success', true), false, 'a cancelled run stops');
  assert.deepEqual(legs('install', install).map(leg => runner('install', install, leg)), platforms.map(p => native[p].runner), 'install on every platform');
});

// Weighted by its macOS matrix legs, the largest set of validate jobs none of which waits on
// another (directly or not): the most macOS jobs one run can have in progress at once.
test('no run has more than four macOS jobs in progress at once', () => {
  const jobs = validate.jobs;
  const weight = name => legs(name, jobs[name]).filter(leg => osOf(runner(name, jobs[name], leg)) === 'macOS').length;
  const ancestors = new Map();
  const ancestorsOf = name => {
    if (!ancestors.has(name)) {
      assert.ok(jobs[name], `no job ${name}`);
      ancestors.set(name, new Set(needsOf(jobs[name]).flatMap(n => [n, ...ancestorsOf(n)])));
    }
    return ancestors.get(name);
  };
  const mac = Object.keys(jobs).filter(name => weight(name) > 0);
  assert.deepEqual(Object.fromEntries(mac.map(name => [name, weight(name)])),
    { checks: 2, 'build-darwin-x64': 1, 'build-darwin-arm64': 1, 'services-darwin-arm64': 1, install: 2 });
  let most = 0;
  for (let set = 1; set < 1 << mac.length; set++) {
    const chosen = mac.filter((_, i) => set & (1 << i));
    const independent = chosen.every(a => chosen.every(b => a === b || !ancestorsOf(a).has(b)));
    if (independent) most = Math.max(most, chosen.reduce((n, name) => n + weight(name), 0));
  }
  assert.ok(most <= 4, `${most} macOS jobs can run at once`);
});

// A job skipped by a condition still lets its workflow succeed: the verdict job must wait for
// every job, fail unless each succeeded, and "CI passed" must require it.
test('"CI passed" requires every validation job to succeed, none skipped', () => {
  const { verdict } = validate.jobs;
  assert.ok(verdict, 'validate.yml has a verdict job');
  assert.deepEqual(needsOf(verdict).slice().sort(), Object.keys(validate.jobs).filter(name => name !== 'verdict').sort(), 'the verdict waits for every job');
  assert.equal(condition(verdict.if, { $status: { failed: true } }), true, 'the verdict runs after a failure');
  assert.equal(condition(verdict.if, { $status: { cancelled: true } }), false, 'a cancelled run reports nothing');
  assert.equal(verdict.steps.length, 1);
  const [step] = verdict.steps;
  assert.ok(!('if' in step) && !('shell' in step), 'the verdict step always runs, in the default shell');
  assert.deepEqual(step.env, { NEEDS: '${{ toJSON(needs) }}' });
  assert.deepEqual(verdict.outputs, { verdict: `\${{ steps.${step.id}.outputs.verdict }}` });
  assert.equal(validate.on.workflow_call.outputs.verdict.value, '${{ jobs.verdict.outputs.verdict }}');

  // Jobs may be conditional only on the results of those they need, never on the event; steps
  // only on the runner and the matrix (the real differences between platforms) or on status.
  const conditional = Object.fromEntries(Object.entries(validate.jobs).filter(([, job]) => 'if' in job).map(([name, job]) => [name, job.if]));
  assert.deepEqual(conditional, {
    install: "${{ !cancelled() && needs.package.result == 'success' }}",
    verdict: '${{ !cancelled() }}',
  });
  const status = ['always', 'cancelled', 'failure', 'success'];
  // `exact` are the single paths allowed outside `roots`: of the runner, only runner.os, the one
  // property ran() models. Model another in ran() before allowing it here.
  const allowed = (value, roots, where, exact = []) => {
    assert.equal(typeof value, 'string', `${where}: a condition that is not an expression: ${JSON.stringify(value)}`);
    const { paths, functions } = references(value);
    assert.ok(paths.length + functions.length > 0, `${where}: a condition that reads nothing: ${value}`);
    for (const p of paths) {
      assert.ok(exact.includes(p) || roots.some(root => p.startsWith(`${root}.`)),
        p.startsWith('runner.') ? `${where}: a condition on ${p}, which the test does not model: add it to ran() and allow it here first` : `${where}: a condition on ${p}: ${value}`);
    }
    for (const f of functions) assert.ok(status.includes(f), `${where}: a condition calling ${f}(): ${value}`);
  };
  for (const [name, job] of Object.entries(validate.jobs)) {
    if ('if' in job) allowed(job.if, ['needs'], name);
    for (const step of job.steps) if ('if' in step) allowed(step.if, ['matrix'], `${name}: ${stepId(step)}`, ['runner.os']);
  }

  const ci = workflows['ci.yml'];
  // Every pull request, every main push and any dispatch: no filter may drop a run.
  assert.deepEqual(ci.on, { push: { branches: ['main'] }, pull_request: null, workflow_dispatch: null });
  assert.deepEqual(Object.keys(ci.jobs), ['validate', 'required'], 'every job of the run lives in validate.yml, which the verdict covers');
  assert.equal(ci.jobs.validate.uses, '$/.github/workflows/validate.yml');
  const required = ci.jobs.required;
  assert.equal(required.name, 'CI passed');
  assert.deepEqual(needsOf(required), ['validate']);
  assert.equal(required.if, '${{ always() && !cancelled() }}');
  assert.equal(required.steps.length, 1);
  const [gate] = required.steps;
  // The gate's one assertion must run whenever the job does, in the default shell (bash -e).
  assert.ok(!('if' in gate), `the gate step is conditional: ${gate.if}`);
  assert.ok(!('shell' in gate), `the gate step sets shell: ${gate.shell}`);
  assert.deepEqual(gate.env, { RESULT: '${{ needs.validate.result }}', VERDICT: '${{ needs.validate.outputs.verdict }}' });
  assert.equal(gate.run, 'echo "validate: $RESULT, verdict: ${VERDICT:-none}"\ntest "$RESULT" = success\ntest "$VERDICT" = passed\n');
  // A failed validation: the gate job still runs; its only step, with no if:, follows no failed
  // step and so runs; and it fails.
  assert.equal(condition(required.if, { needs: { validate: { result: 'failure' } }, $status: { failed: true } }), true, 'the gate runs after a failed validation');
  const gateExit = (result, verdictOutput) => {
    const dir = mkdtempSync(path.join(tmpdir(), 'stack-gate-'));
    try {
      const r = spawnSync('bash', ['-e', '-c', gate.run], { cwd: dir, timeout: 10000, killSignal: 'SIGKILL', env: { PATH: process.env.PATH, RESULT: result, VERDICT: verdictOutput }, encoding: 'utf8' });
      assert.equal(r.error, undefined, `the gate script: ${r.error}`);
      return r.status;
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  };
  assert.equal(gateExit('success', 'passed'), 0);
  assert.notEqual(gateExit('failure', ''), 0, 'a failed validation fails the gate');
  assert.notEqual(gateExit('success', ''), 0, 'no verdict fails the gate');
  assert.notEqual(gateExit('failure', 'passed'), 0);
});

// The verdict step's script from validate.yml, run under bash with and without -e (the runner's
// default shell is bash -e; the script must not depend on it): only all-success passes.
test('the verdict step passes only when every job succeeded', t => {
  if (spawnSync('jq', ['--version'], { timeout: 10000 }).status !== 0) {
    t.skip('jq is not installed here (the runner images list it on all four platforms; the verdict runs on Ubuntu)');
    return;
  }
  const [step] = validate.jobs.verdict.steps;
  const results = names => JSON.stringify(Object.fromEntries(Object.entries(names).map(([job, result]) => [job, { result, outputs: {} }])));
  const cases = [
    ['all succeeded', results({ lint: 'success', checks: 'success', install: 'success' }), true],
    ['one skipped', results({ lint: 'success', checks: 'skipped', install: 'success' }), false],
    ['one failed', results({ lint: 'success', checks: 'failure', install: 'success' }), false],
    ['one cancelled', results({ lint: 'success', checks: 'cancelled', install: 'success' }), false],
    ['malformed JSON', '{"lint": {"result": "success"', false],
    ['an empty object', '{}', false],
    ['empty input', '', false],
    // Neither can come from toJSON(needs); the check still refuses them.
    ['an array of success records', JSON.stringify([{ result: 'success' }]), false],
    ['a failed object, then a successful one', `${results({ lint: 'failure' })}\n${results({ lint: 'success' })}`, false],
  ];
  for (const flags of [['-e'], []]) {
    for (const [why, needs, passes] of cases) {
      const dir = mkdtempSync(path.join(tmpdir(), 'stack-verdict-'));
      try {
        const output = path.join(dir, 'output');
        const r = spawnSync('bash', [...flags, '-c', step.run], { cwd: dir, timeout: 10000, killSignal: 'SIGKILL', env: { PATH: process.env.PATH, NEEDS: needs, GITHUB_OUTPUT: output }, encoding: 'utf8' });
        assert.equal(r.error, undefined, `${why}: ${r.error}`);
        const written = existsSync(output) ? readFileSync(output, 'utf8') : '';
        const shell = flags.length ? 'bash -e' : 'bash';
        if (passes) {
          assert.equal(r.status, 0, `${shell}, ${why}: exit ${r.status}: ${r.stderr}`);
          assert.equal(written, 'verdict=passed\n', `${shell}, ${why}: output`);
        } else {
          assert.notEqual(r.status, 0, `${shell}, ${why}: exits 0`);
          assert.equal(written, '', `${shell}, ${why}: writes ${JSON.stringify(written)}`);
        }
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    }
  }
});

test('the release keeps one ordered queue and promotes only the tested main artifact', () => {
  const release = workflows['release.yml'];
  assert.deepEqual(release.concurrency, { group: 'npm-release', queue: 'max', 'cancel-in-progress': false });
  const runs = Object.values(release.jobs).flatMap(job => job.steps.map(step => text(step.run)));
  const all = runs.join('\n');
  assert.match(all, /git merge-base --is-ancestor HEAD origin\/main/, 'the ancestry gate');
  assert.match(all, /node scripts\/promote\.mjs select/);
  assert.equal(runs.filter(run => /node scripts\/promote\.mjs verify dist\/\*\.tgz/.test(run)).length, 2, 'both jobs verify the package');
  const downloads = Object.values(release.jobs).flatMap(job => job.steps).filter(step => step.uses?.startsWith('actions/download-artifact@'));
  assert.equal(downloads.length, 2);
  for (const download of downloads) assert.equal(download.with['digest-mismatch'], 'error', 'both downloads refuse a digest mismatch');
  assert.doesNotMatch(all, /cargo (build|test)|npm pack \.\/npm/, 'the release never rebuilds');
});

test('concurrency: a pull request replaces only its own runs, and no main or tag run is ever replaced', () => {
  const { concurrency } = workflows['ci.yml'];
  assert.deepEqual(Object.keys(concurrency), ['group', 'cancel-in-progress']);
  const { group, 'cancel-in-progress': cancel } = concurrency;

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

test('the formal verification jobs run every skill the verifier knows', () => {
  const known = readFileSync('verification/check.sh', 'utf8').match(/\|\| skills=\(([^)]+)\)$/m)[1].split(/\s+/).filter(Boolean);
  const skillRoot = '.cursor/skills';
  const onDisk = readdirSync(skillRoot)
    .filter(name => name.startsWith('verify-stack-') && existsSync(`${skillRoot}/${name}/check.sh`))
    .map(name => name.slice('verify-stack-'.length));
  assert.deepEqual(known.sort(), onDisk.sort());
  const { formal } = validate.jobs;
  assert.deepEqual(legs('formal', formal).map(leg => leg.skill).sort(), onDisk);
  assert.equal(formal.env.STACK_REQUIRE_PSQL, '1');
});
