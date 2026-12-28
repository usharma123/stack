import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import path from 'node:path';

function readYaml(source, file = 'input') {
  const fail = (n, why) => {
    throw new Error(`${file}:${n + 1}: ${why}\n(readYaml reads only the YAML the workflows use: to use more, extend it and its fixtures in tests/ci.test.mjs first.)`);
  };
  const strip = s => s.replace(/^ +| +$/g, '');
  const lines = source.split('\n').map((raw, n) => {
    if (raw.includes('\t')) fail(n, 'tab');
    if (raw.includes('\r')) fail(n, 'a carriage return (CRLF line endings)');
    if (raw.endsWith(' ')) fail(n, raw.trim() === '' ? 'a whitespace-only line (a blank line must be empty)' : 'trailing spaces');
    return { n, raw, indent: raw.match(/^ */)[0].length, text: strip(raw) };
  });
  const blockKeys = { run: '|', path: '|', group: '>-', 'cancel-in-progress': '>-' };
  const anchors = new Map();
  const reserved = Symbol('an anchor being read');
  const meaningful = l => l.text !== '' && !l.text.startsWith('#');
  const next = i => { while (i < lines.length && !meaningful(lines[i])) i++; return i; };

  const uncomment = (s, n) => {
    const quotes = /^(?:&[\w-]+ )?['\[{]/.test(s);
    let q = false;
    for (let i = 0; i < s.length; i++) {
      if (quotes && s[i] === "'") q = !q;
      else if (!q && s[i] === '#' && (i === 0 || s[i - 1] === ' ')) {
        if (i > 1 && s[i - 2] === ' ') fail(n, 'more than one space before a comment');
        return s.slice(0, Math.max(i - 1, 0));
      }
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
  const flow = (s, n) => {
    const open = s[0];
    const close = open === '[' ? ']' : '}';
    if (s.at(-1) !== close) fail(n, `unterminated flow collection: ${s}`);
    let body = s.slice(1, -1);
    if (open === '{' && body !== '') {
      if (!/^ [^ ](?:.*[^ ])? $/.test(body)) fail(n, `a flow mapping must be spelled { k: v, k: v }: ${s}`);
      body = body.slice(1, -1);
    }
    const items = [];
    let item = '';
    let q = false;
    for (let k = 0; k < body.length; k++) {
      const c = body[k];
      if (q) {
        item += c;
        if (c === "'") { if (body[k + 1] === "'") { item += "'"; k++; } else q = false; }
        continue;
      }
      if (c === "'" || c === '"') {
        const opens = c === "'" && (strip(item) === '' || (open === '{' && /^ ?[A-Za-z_][A-Za-z0-9_-]*: $/.test(item)));
        if (!opens) fail(n, `a quote inside a flow item (only a whole item or value may be single-quoted): ${s}`);
        q = true;
        item += c;
        continue;
      }
      if ('[]{}'.includes(c)) fail(n, `nested flow collection: ${s}`);
      if (c === ',') { items.push(strip(item)); item = ''; } else item += c;
    }
    if (q) fail(n, `unterminated quote: ${s}`);
    if (body !== '') items.push(strip(item));
    if (items.some(i => i === '')) fail(n, `empty flow item: ${s}`);
    if (items.join(', ') !== body) fail(n, `flow items must be separated by exactly ', ': ${s}`);
    if (open === '[') return items.map(i => scalar(i, n));
    const map = {};
    for (const i of items) {
      const m = i.match(/^([A-Za-z_][A-Za-z0-9_-]*): ([^ ].*)$/);
      if (!m) fail(n, `unsupported flow mapping entry: ${i}`);
      if (m[1] === '__proto__') fail(n, 'the key __proto__');
      if (Object.hasOwn(map, m[1])) fail(n, `duplicate key ${m[1]}`);
      map[m[1]] = scalar(m[2], n);
    }
    return map;
  };
  const blockScalar = (header, i, parent) => {
    if (header !== '|' && header !== '>-') fail(i, `unsupported block scalar header (only | and >- are read): ${header}`);
    const body = [];
    let j = i + 1;
    while (j < lines.length && (lines[j].text === '' || lines[j].indent > parent)) body.push(lines[j++]);
    while (body.length && body.at(-1).text === '') { body.pop(); j--; }
    if (!body.length) fail(i, 'empty block scalar');
    if (body[0].text === '') fail(i, 'a block scalar starting with a blank line');
    const indent = body[0].indent;
    if (indent !== parent + 2) fail(body[0].n, `block scalar content must be indented exactly two spaces deeper than its key (${parent + 2}), not ${indent}`);
    const content = body.map(l => {
      if (l.text !== '' && l.indent < indent) fail(l.n, 'block scalar line less indented than its first');
      return l.text === '' ? '' : l.raw.slice(indent);
    });
    let value;
    if (header === '|') value = content.join('\n');
    else {
      if (content.some(c => c.startsWith(' '))) fail(i, 'more-indented lines in a folded scalar');
      value = content.reduce((out, c, k) => k === 0 ? c : out + (c === '' ? '\n' : content[k - 1] === '' ? c : ` ${c}`), '');
    }
    return { value: header === '>-' ? value : `${value}\n`, end: j };
  };
  const value = (rest, i, parent, key) => {
    let anchor = null;
    const a = rest.match(/^&([\w-]+)(?: ([^ ].*))?$/);
    if (rest.startsWith('&') && !a) fail(i, `unsupported anchor spelling: ${rest}`);
    if (a) {
      anchor = a[1];
      rest = a[2] ?? '';
      if (anchors.has(anchor)) fail(i, `anchor ${anchor} defined twice`);
      anchors.set(anchor, reserved);
    }
    let result;
    if (rest === '') {
      const j = next(i + 1);
      if (j < lines.length && lines[j].indent > parent) {
        if (lines[j].indent !== parent + 2) fail(j, `indented ${lines[j].indent - parent} spaces deeper than its parent, not 2`);
        result = block(j, lines[j].indent);
      }
      else { if (anchor) fail(i, 'anchor on an empty value'); result = { value: null, end: i + 1 }; }
    } else if (rest.startsWith('*')) {
      const m = rest.match(/^\*([\w-]+)$/);
      if (!m || !anchors.has(m[1])) fail(i, `alias to an unknown anchor: ${rest}`);
      if (anchors.get(m[1]) === reserved) fail(i, `alias to ${m[1]} inside its own anchor`);
      if (anchor) fail(i, 'anchor on an alias');
      result = { value: anchors.get(m[1]), end: i + 1 };
    } else if (/^[|>]/.test(rest)) {
      if (!Object.hasOwn(blockKeys, key ?? '') || blockKeys[key] !== rest) fail(i, `a block scalar (${rest}) ${key === undefined ? 'as a sequence item' : `for ${key}`}: only ${Object.entries(blockKeys).map(([k, h]) => `${k}: ${h}`).join(', ')} are read`);
      result = blockScalar(rest, i, parent);
    }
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
      const m = l.text.match(/^([A-Za-z_][A-Za-z0-9_-]*):(?: ([^ ].*))?$/);
      if (!m) fail(l.n, /^[^\s:]+: {2}/.test(l.text) ? `more than one space after a key's colon: ${l.text}` : `unsupported mapping entry (keys match [A-Za-z_][A-Za-z0-9_-]*): ${l.text}`);
      if (m[1] === '__proto__') fail(l.n, 'the key __proto__');
      if (Object.hasOwn(map, m[1])) fail(l.n, `duplicate key ${m[1]}`);
      const r = value(uncomment(m[2] ?? '', l.n), i, indent, m[1]);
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
      if (!/^-(?: [^ ]|$)/.test(l.text)) fail(l.n, 'more than one space after `-`');
      const rest = l.text.slice(2);
      let r;
      if (/^[^\s:'"{}\[\],#&*!|>]+:( |$)/.test(rest)) {
        lines[i] = { ...l, indent: indent + 2, text: rest };
        r = mapping(i, indent + 2);
      } else r = value(uncomment(rest, l.n), i, indent);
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
const workflows = Object.fromEntries(Object.entries(texts).map(([f, text]) => [f, readYaml(text, f)]));
const validate = workflows['validate.yml'];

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

function evaluate(expression, context) {
  const tokens = tokenize(expression);
  const number = v => v === null ? 0 : typeof v === 'boolean' ? Number(v) : typeof v === 'string' ? (v.trim() === '' ? 0 : Number(v)) : v;
  const equal = (a, b) => typeof a === 'string' && typeof b === 'string' ? a.toLowerCase() === b.toLowerCase()
    : typeof a === typeof b ? a === b : number(a) === number(b);
  const functions = {
    format: (pattern, ...args) => text(pattern).replace(/\{\{|\}\}|\{(\d+)\}|[{}]/g, (token, i) => {
      if (token === '{{') return '{';
      if (token === '}}') return '}';
      assert.ok(i !== undefined, `format(): unsupported brace in ${pattern}`);
      assert.ok(Number(i) < args.length, `format(): {${i}} but ${args.length} argument(s) in ${pattern}`);
      return text(args[Number(i)]);
    }),
    startsWith: (a, b) => text(a).toLowerCase().startsWith(text(b).toLowerCase()),
    fromJSON: value => JSON.parse(text(value)),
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

function interpolate(template, context) {
  if (typeof template !== 'string') return template;
  const parts = segments(template);
  if (parts.length === 1 && parts[0].expression !== undefined) return evaluate(parts[0].expression, context);
  return parts.map(p => p.expression !== undefined ? text(evaluate(p.expression, context)) : p.text).join('');
}

function condition(value, context) {
  if (value === undefined) return !context.$status?.failed && !context.$status?.cancelled;
  assert.equal(typeof value, 'string', `a condition that is not an expression: ${JSON.stringify(value)}`);
  return truthy(segments(value).some(p => p.expression !== undefined) ? interpolate(value, context) : evaluate(value, context));
}

function references(value) {
  const parts = segments(value);
  const expressions = parts.some(p => p.expression !== undefined) ? parts.map(p => p.expression ?? '') : [value];
  const tokens = expressions.flatMap(tokenize);
  return {
    paths: tokens.filter((t, i) => t.name && tokens[i + 1]?.op !== '(').map(t => t.name),
    functions: tokens.filter((t, i) => t.name && tokens[i + 1]?.op === '(').map(t => t.name),
  };
}

const needsOf = job => job.needs === undefined ? [] : Array.isArray(job.needs) ? job.needs : [job.needs];

const skills = readdirSync('.cursor/skills')
  .filter(name => name.startsWith('verify-stack-') && existsSync(`.cursor/skills/${name}/check.sh`))
  .map(name => name.slice('verify-stack-'.length)).sort();
const lintFound = models => ({ outputs: { models: JSON.stringify(models) } });

function legs(name, job) {
  if (job.strategy === undefined) return [{}];
  const strategy = job.strategy;
  assert.ok(strategy && typeof strategy === 'object', `${name}: strategy`);
  for (const key of Object.keys(strategy)) assert.ok(['fail-fast', 'matrix'].includes(key), `${name}: unsupported strategy key ${key}`);
  const matrix = strategy.matrix;
  assert.ok(matrix && typeof matrix === 'object' && !Array.isArray(matrix), `${name}: matrix must be a mapping`);
  const scalar = v => ['string', 'number', 'boolean'].includes(typeof v);
  const axes = Object.entries(matrix).filter(([key]) => key !== 'include').map(([key, values]) => [key, interpolate(values, { needs: { lint: lintFound(skills) } })]);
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

const label = step => step.name ?? step.id ?? step.uses ?? String(step.run).split('\n')[0];

function ran(name, job, leg, event = 'pull_request') {
  const os = osOf(runner(name, job, leg));
  assert.ok(Array.isArray(job.steps), `${name}: steps`);
  return job.steps.filter(step => condition(step.if, { runner: { os }, matrix: leg, github: { event_name: event } })).map(step => content(step));
}

const statuses = ['always', 'cancelled', 'failure', 'success'];

/** The result of each job of validate.yml but the verdict, in a run for `event`, when the jobs in `broken` fail and lint finds the models of `changed` to check. */
function simulate(event, broken = [], changed = skills) {
  const done = {};
  const result = name => done[name] ??= (() => {
    const job = validate.jobs[name];
    const needs = Object.fromEntries(needsOf(job).map(need => [need, { result: result(need), ...need === 'lint' && lintFound(changed) }]));
    const failed = Object.values(needs).some(need => need.result !== 'success');
    const waits = job.if === undefined || !references(job.if).functions.some(f => statuses.includes(f));
    if (waits && failed || !condition(job.if, { github: { event_name: event }, needs, $status: { failed, cancelled: false } })) return 'skipped';
    return broken.includes(name) ? 'failure' : 'success';
  })();
  for (const name of Object.keys(validate.jobs).filter(name => name !== 'verdict')) result(name);
  return done;
}

const platforms = ['linux-x64', 'linux-arm64', 'darwin-x64', 'darwin-arm64'];
const native = {
  'linux-x64': { runner: 'ubuntu-24.04', target: 'x86_64-unknown-linux-musl' },
  'linux-arm64': { runner: 'ubuntu-24.04-arm', target: 'aarch64-unknown-linux-musl' },
  'darwin-x64': { runner: 'macos-15-intel', target: 'x86_64-apple-darwin' },
  'darwin-arm64': { runner: 'macos-15', target: 'aarch64-apple-darwin' },
};

const RUST = 'rustup toolchain install 1.93.1 ';
const cacheAction = step => step.uses?.startsWith('Swatinem/rust-cache@') ?? false;
const content = step => {
  const { name, id, ...rest } = step;
  return rest;
};

const checkLegs = ['checks', 'checks-remaining'].flatMap(name => legs(name, validate.jobs[name]).map(leg => ({ name, job: validate.jobs[name], leg })));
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
    ['a block scalar keep indicator', 'run: |+\n  b\n'],
    ['more-indented folded lines', 'group: >-\n  b\n    c\n'],
    ['the key __proto__', 'jobs:\n  a: 1\n  __proto__:\n    b: 1\n'],
    ['__proto__ in a flow mapping', 'a: { __proto__: 1 }\n'],
    ['CRLF line endings', 'a: 1\r\nb: 2\r\n'],
    ['a literal starting with a blank line', 'run: |\n\n  b\n'],
    ['an octal number', 'a: 0o77\n'],
    ['a hexadecimal number', 'a: 0x1F\n'],
    ['a leading-zero number', 'a: 0777\n'],
    ['trailing spaces', 'a: b \n'],
    ['a whitespace-only line', 'a: b\n  \nc: d\n'],
    ['a whitespace-only line deeper inside a folded scalar', 'group: >-\n  main\n    \n'],
    ['a whitespace-only line inside a literal', 'run: |\n  b\n    \n'],
    ['a block scalar as a sequence item', 'a:\n  - >-\n    main\n'],
    ['a block scalar for uses', 'uses: >-\n  actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n'],
    ['a literal where the workflows fold', 'group: |\n  a\n'],
    ['two spaces after a dash', 'a:\n  -  b: 1\n'],
    ['two spaces after a colon', 'a:  b\n'],
    ['two spaces after a flow mapping colon', 'a: { b:  c }\n'],
    ['two spaces after a flow mapping colon before true', 'a: { b:  true }\n'],
    ['a flow mapping without inner spaces', 'a: {b: c}\n'],
    ['a flow sequence with inner spaces', 'a: [ b ]\n'],
    ['flow items without a space', 'a: [b,c]\n'],
    ['flow items with two spaces', 'a: [b,  c]\n'],
    ['two spaces before a comment', 'a: b  # c\n'],
    ['a child indented four spaces', 'a:\n    b: 1\n'],
    ['block scalar content indented four spaces', 'run: |\n    b\n'],
    ['a block scalar header the workflows do not use (|-)', 'run: |-\n  b\n'],
    ['a block scalar header the workflows do not use (>)', 'group: >\n  b\n'],
    ['the same anchor nested inside itself', 'a: &x\n  b: &x 1\n'],
    ['an alias inside its own anchor', 'a: &x\n  b: *x\n'],
    ['an apostrophe inside a flow mapping item', "a: { title: owners' note, editors' }\n"],
    ['an apostrophe inside a flow sequence item', "a: [pre'one, two'end]\n"],
    ['a double quote inside a flow item', 'a: [b"c]\n'],
    ['text after a quoted flow item', "a: ['b'c, d]\n"],
    ['an unterminated quoted flow item', "a: ['b, c]\n"],
    ['a key that reads as a number', '01: a\n'],
    ['a key with a dot', 'a.b: c\n'],
    ['a flow mapping key that reads as a number', 'a: { 01: b }\n'],
  ];
  assert.deepEqual(Object.keys(readYaml('jobs:\n  constructor: 1\n  toString: 2\n  hasOwnProperty: 3\n  lint: 4\n', 'keys').jobs), ['constructor', 'toString', 'hasOwnProperty', 'lint']);
  assert.deepEqual(Object.keys(readYaml('a: { constructor: 1, toString: 2 }\n', 'flow keys').a), ['constructor', 'toString']);
  for (const [why, source] of refuses) assert.throws(() => readYaml(source, why), Error, why);
  assert.deepEqual(readYaml('a: [main\u00a0, b]\nc: d\u00a0\ne: f # g\n', 'no-break space'), { a: ['main\u00a0', 'b'], c: 'd\u00a0', e: 'f' });
  assert.deepEqual(readYaml("a:\n  - b: 'c #1' # d\n    e: 'f #2'\n  - 'g #3'\n  - &h 'i #4'\n", 'quoted #'), { a: [{ b: 'c #1', e: 'f #2' }, 'g #3', 'i #4'] });
  assert.deepEqual(readYaml("a: ['b, c', 'd''e', f]\ng: { h: 'i, j', k: l }\n", 'quoted flow'), { a: ['b, c', "d'e", 'f'], g: { h: 'i, j', k: 'l' } });
  assert.deepEqual(readYaml("a: &x\n  b: 'c''d' # note\n  e: [f, 'g, h']\ni: *x\ngroup: >-\n  k\n  l\n\n  m\nrun: |\n  o\n  p\nq:\n  - &y\n    r: 1\n  - *y\n  - { s: true, t: null }\n", 'fixture'),
    { a: { b: "c'd", e: ['f', 'g, h'] }, i: { b: "c'd", e: ['f', 'g, h'] }, group: 'k l\nm', run: 'o\np\n', q: [{ r: 1 }, { r: 1 }, { s: true, t: null }] });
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
  for (const [file, source] of Object.entries(texts)) {
    source.split('\n').forEach((line, n) => {
      if (!line.includes('uses:') || /^ *#/.test(line)) return;
      assert.match(line, /^ *(?:- )?uses: (?:\$\/[\w./-]+|[\w.-]+\/[\w./-]+@[0-9a-f]{40} # v\d+(?:\.\d+)*)$/,
        `${file}:${n + 1}: a uses: line must read \`uses: <owner>/<repo>@<sha> # vN\` (or a $/ workflow): ${line.trim()}`);
    });
  }
});

test('no checkout leaves its token on disk', () => {
  for (const { file, name, job } of allJobs) {
    for (const step of (job.steps ?? []).filter(step => step.uses?.startsWith('actions/checkout@'))) {
      assert.equal(step.with?.['persist-credentials'], false, `${file}: ${name}`);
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
    assert.equal(job.defaults?.run?.shell, undefined, `${file}: job ${name} sets a default shell`);
    assert.ok(!('continue-on-error' in job), `${file}: job ${name} sets continue-on-error`);
    if (job.uses !== undefined) continue;
    assert.ok(Number.isInteger(job['timeout-minutes']) && job['timeout-minutes'] > 0, `${file}: job ${name} has no timeout`);
    assert.ok(Array.isArray(job.steps) && job.steps.some(step => typeof step.run === 'string'), `${file}: job ${name} runs no command`);
    for (const step of job.steps) {
      assert.ok(!('continue-on-error' in step), `${file}: ${name}: step ${label(step)} sets continue-on-error`);
      assert.ok(!('shell' in step), `${file}: ${name}: step ${label(step)} sets shell: ${step.shell}`);
      assert.ok(Number.isInteger(step['timeout-minutes']) && step['timeout-minutes'] > 0, `${file}: ${name}: step ${label(step)} has no timeout`);
    }
  }
});

test('a matrix with several legs runs them all to the end', () => {
  for (const { file, name, job } of allJobs) {
    if (job.strategy === undefined) continue;
    if (legs(name, job).length > 1) assert.equal(job.strategy['fail-fast'], false, `${file}: ${name}: fail-fast: false`);
  }
});

test('CI runs each required command on every platform it must hold on', () => {
  const on = {};
  for (const [name, job] of Object.entries(validate.jobs).filter(([, job]) => job.steps)) {
    for (const leg of legs(name, job)) {
      const platform = platforms.find(p => native[p].runner === runner(name, job, leg));
      for (const line of ran(name, job, leg).flatMap(step => (step.run ?? '').split('\n'))) (on[line.trim()] ??= new Set()).add(platform);
    }
  }
  const linux = ['linux-x64', 'linux-arm64'];
  const packaged = [...linux, 'darwin-arm64'];
  for (const [command, where] of [
    ['cargo +1.93.1 nextest run --locked --all-targets --profile ci --no-tests=fail', platforms],
    ['node --test tests/*.test.mjs || result=$?', platforms],
    ['node scripts/artifact.mjs "$PLATFORM" "target/$TARGET/release/stack"', platforms],
    ['node scripts/smoke-install.mjs dist/*.tgz', platforms],
    ['bash tests/e2e/clean-machine.sh dist-bin/stack', packaged],
    ['tests/e2e/no-mise-tripwire/run.sh --network dist-bin/stack', packaged],
    ['bash tests/e2e/native-shards.sh dist-bin/stack', packaged],
    ['cargo +1.93.1 test --locked --test worktree_isolation -- --nocapture', packaged],
    ['cargo +1.93.1 test --locked --test pg_template_preset -- --nocapture', packaged],
    ['STACK_PGTEMPLATE_DIR="$mnt" cargo +1.93.1 test --locked --test pg_template_preset -- --nocapture', linux],
    ['cargo +1.93.1 test --locked --test linux_namespaces -- --nocapture', linux],
    ['cargo +1.93.1 test --locked --lib -- process::tests::linux_pid1_deferred_shutdown_exits_128_plus_signal_with_single_warning --exact --nocapture', linux],
    [`grep -Fq 'pgtemplate: PostgreSQL 17 clone and restart verified' "$RUNNER_TEMP/lib-tests.log"`, packaged],
    [`grep -Fq 'pgtemplate: PostgreSQL 18 clone and restart verified' "$RUNNER_TEMP/lib-pg18.log"`, linux],
    ['bash tests/e2e/ci-oci.sh target/debug/stack', ['linux-x64']],
    ['scripts/ci/lint.sh', ['linux-x64']],
    ['scripts/ci/dependency-policy.sh pinned', ['linux-x64']],
    ['verification/no-mise/gate.sh --enforce', ['linux-x64']],
    ['node scripts/package.mjs', ['linux-x64']],
  ]) assert.deepEqual([...on[command] ?? []].sort(), where.toSorted(), command);
});

test('every step runs on some leg of some job', () => {
  const jobs = Object.entries(validate.jobs).filter(([, job]) => job.steps);
  const reached = new Set(jobs.flatMap(([name, job]) => legs(name, job).flatMap(leg => ['pull_request', 'push'].flatMap(event => ran(name, job, leg, event).map(step => JSON.stringify(step))))));
  for (const [name, job] of jobs) {
    for (const step of job.steps) assert.ok(reached.has(JSON.stringify(content(step))), `${name}: ${label(step)} never runs`);
  }
});

test('each Services leg compiles exactly the test targets its later steps run', () => {
  const targets = command => [...command.matchAll(/(?:^| )--(lib|test (\S+))(?= |$)/g)].map(([, kind, test]) => test ?? kind);
  const cargoTests = run => String(run).split('\n').filter(line => /cargo \+1\.93\.1 test /.test(line));
  for (const [name, job] of Object.entries(validate.jobs).filter(([name]) => name.startsWith('services-'))) {
    for (const leg of legs(name, job)) {
      const commands = ran(name, job, leg).flatMap(step => cargoTests(step.run ?? ''));
      const compiled = commands.filter(c => c.includes(' --no-run ')).flatMap(targets);
      const tested = commands.filter(c => !c.includes(' --no-run ')).flatMap(targets);
      assert.ok(tested.length > 0, `${name}: runs no cargo test`);
      assert.equal(new Set(compiled).size, compiled.length, `${name}: a target compiled twice: ${compiled}`);
      assert.deepEqual(compiled.toSorted(), [...new Set(tested)].sort(), `${name} (${osOf(runner(name, job, leg))}): compiled ${compiled}, ran ${tested}`);
      const cache = job.steps.findIndex(cacheAction);
      assert.ok(cache > job.steps.findIndex(step => step.run?.includes(RUST)), `${name}: the cache is restored after the toolchain is installed`);
      assert.ok(cache < job.steps.findIndex(step => String(step.run).includes(' --no-run ')), `${name}: and before anything compiles`);
    }
  }
});

test('every job that restores rust-cache builds its tests and debug binaries with line tables only', () => {
  const builds = /cargo \+1\.93\.1 (?:test|build|nextest) /;
  const cached = Object.entries(validate.jobs).filter(([name, job]) => !name.startsWith('build-') && job.steps?.some(cacheAction));
  assert.deepEqual(cached.map(([name]) => name).toSorted(),
    ['checks', 'checks-remaining', 'services-darwin-arm64', 'services-linux-arm64', 'services-linux-x64']);
  for (const [name, job] of cached) {
    const using = job.steps.filter(step => cacheAction(step) || builds.test(String(step.run ?? '')));
    const [cache] = using;
    assert.ok(cacheAction(cache), `${name}: restore before compiling`);
    assert.equal(cache.with['shared-key'], 'checks', `${name}: reuse the platform's checks cache`);
    assert.equal(cache.with['save-if'] ?? true, name.startsWith('checks'), `${name}: only checks saves debug dependencies`);
    const env = { ...job.env, ...cache.env };
    assert.deepEqual(Object.keys(env).filter(key => key.startsWith('CARGO')), ['CARGO_PROFILE_DEV_DEBUG'], `${name}: same Cargo cache key inputs`);
    assert.ok(using.length > 1, `${name}: builds nothing after the cache`);
    for (const step of using) {
      assert.equal({ ...job.env, ...step.env }.CARGO_PROFILE_DEV_DEBUG, 'line-tables-only', `${name}: ${label(step)}`);
    }
  }
});

test('each services job proves the packaged binary works before installing Rust', () => {
  for (const platform of ['linux-x64', 'linux-arm64', 'darwin-arm64']) {
    const job = validate.jobs[`services-${platform}`];
    const runs = job.steps.map(s => s.run ?? '');
    const index = text => {
      const step = runs.findIndex(run => run.includes(text));
      assert.ok(step >= 0, `${platform} missing ${text}`);
      return step;
    };
    const rust = index(RUST);
    assert.ok(index('tests/e2e/clean-machine.sh') < rust);
    assert.ok(index('tests/e2e/no-mise-tripwire/run.sh --network dist-bin/stack') < rust);
    const installed = index('scripts/ci/service-releases.sh dist-bin/stack');
    assert.ok(installed < index('STACK_TEST_PG_BIN='));
    assert.ok(installed < index('--test worktree_isolation -- --nocapture'));
  }
});

test('Services runs every library test that uses a real server, ignores none and verifies a clone on the requested PostgreSQL major', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-pg-ci-'));
  try {
    for (const binary of ['postgres/17.1/bin/postgres', 'valkey/8.1.1/bin/redis-server']) {
      mkdirSync(path.dirname(path.join(dir, binary)), { recursive: true });
      writeFileSync(path.join(dir, binary), '#!/bin/sh\nexit 1\n', { mode: 0o755 });
    }
    const steps = validate.jobs['services-linux-x64'].steps;
    const proof = major => `pgtemplate: PostgreSQL ${major} clone and restart verified`;
    const real = readdirSync('src', { recursive: true }).filter(f => f.endsWith('.rs'))
      .flatMap(f => [...readFileSync(path.join('src', f), 'utf8').matchAll(/fn (real_server_\w+)\(/g)].map(([, name]) => `${f.slice(0, -3).split(path.sep).join('::')}::${name}`));
    for (const major of [17, 18]) {
      const step = steps.find(s => s.run?.includes(proof(major)));
      const args = path.join(dir, 'args');
      const run = (output, code = 0) => {
        const result = spawnSync('/bin/bash', ['-ec', `
          cargo() { printf '%s\\n' "$@" >"$ARGS"; echo "$OUTPUT"; return "$CODE"; }
          ${step.run}
        `], {
          env: { ...step.env, PATH: '/usr/bin:/bin', RUNNER_TEMP: dir, STACK_TEST_RELEASES: dir, ARGS: args, OUTPUT: output, CODE: String(code) },
          timeout: 10000, killSignal: 'SIGKILL', encoding: 'utf8',
        });
        assert.ifError(result.error);
        return result.status;
      };
      const summary = (passed, ignored) => `test result: ok. ${passed} passed; 0 failed; ${ignored} ignored; 0 measured; 1180 filtered out`;
      assert.equal(step.env.STACK_REQUIRE_PGTEMPLATE, '1');
      assert.equal(run(`${proof(major)}\n${summary(14, 0)}`), 0);
      const [toolchain, command, locked, target, filter, ...rest] = readFileSync(args, 'utf8').trimEnd().split('\n');
      assert.deepEqual([toolchain, command, locked, target, ...rest], ['+1.93.1', 'test', '--locked', '--lib', '--', '--nocapture']);
      const wanted = real.filter(name => major === 17 || name.startsWith('pgtemplate::'));
      assert.ok(wanted.length > 0 && real.some(name => name.startsWith('wire::')));
      assert.deepEqual(real.filter(name => name.includes(filter)), wanted, `PostgreSQL ${major}: the tests ${filter} selects`);
      assert.notEqual(run(summary(14, 0)), 0);
      assert.notEqual(run(`${proof(major === 17 ? 18 : 17)}\n${summary(14, 0)}`), 0);
      assert.notEqual(run(`${proof(major)}\n${summary(14, 0)}`, 101), 0, 'tee must preserve Cargo failure');
      assert.notEqual(run(`${proof(major)}\n${summary(0, 0)}`), 0, 'a run of no test fails the step');
      assert.notEqual(run(`${proof(major)}\n${summary(1, 0)}\n${summary(14, 1)}`), 0, 'an ignored test fails the step, whatever a child run printed');
      assert.equal(run(`${proof(major)}\n${summary(0, 1)}\n${summary(14, 0)}`), 0, 'only the last summary counts');
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('packaged M1 is required after service installation on both Linux musl legs and macOS arm64', () => {
  for (const platform of ['linux-x64', 'linux-arm64', 'darwin-arm64']) {
    const steps = validate.jobs[`services-${platform}`].steps;
    const installed = steps.findIndex(s => s.run?.includes('scripts/ci/service-releases.sh dist-bin/stack'));
    const m1 = steps.findIndex(s => s.run?.includes('--test security_m1 --'));
    assert.ok(installed >= 0 && installed < m1, platform);
    const gate = steps[m1];
    assert.equal(gate.if, undefined);
    assert.equal(gate['continue-on-error'], undefined);
    assert.equal(gate.env.STACK_TEST_BINARY, '${{ github.workspace }}/dist-bin/stack');
    assert.equal(gate.env.STACK_REQUIRE_M1, '1');
    assert.match(gate.run, /^scripts\/ci\/prepare-m1\.sh$/m);
    assert.match(gate.run, /grep -Fx 'M1 verified with packaged Stack, PostgreSQL 17 and Valkey 8'/);
  }
});

test('every platform runs every check, and builds its release binary once for package', () => {
  assert.deepEqual(checkLegs.map(({ leg }) => leg.platform).toSorted(), platforms.toSorted(), 'checks platforms');
  for (const { name, job, leg } of checkLegs) {
    assert.equal(runner(name, job, leg), native[leg.platform].runner, `${name} (${leg.platform}): runner`);
    assert.equal(interpolate(job.env.TARGET, { matrix: leg }), native[leg.platform].target, `${name} (${leg.platform}): target`);
    assert.deepEqual(job.steps, validate.jobs.checks.steps, `${name}: steps`);
  }

  const builds = Object.keys(validate.jobs).filter(name => name.startsWith('build'));
  assert.deepEqual(builds.toSorted(), platforms.map(p => `build-${p}`).toSorted());
  for (const name of builds) {
    const job = validate.jobs[name];
    const platform = name.slice('build-'.length);
    const [leg, ...more] = legs(name, job);
    assert.equal(more.length, 0, `${name}: one leg`);
    assert.equal(leg.platform, platform, `${name}: its platform`);
    assert.equal(runner(name, job, leg), native[platform].runner, `${name}: runner`);
    assert.equal(interpolate(job.env.TARGET, { matrix: leg }), native[platform].target, `${name}: target`);
    const build = job.steps.find(step => step.run === 'cargo +1.93.1 build --locked --release --target "$TARGET"');
    assert.deepEqual(build.env, { MACOSX_DEPLOYMENT_TARGET: '13.0' }, `${name}: build environment`);
    const upload = job.steps.find(step => step.uses?.startsWith('actions/upload-artifact@'));
    assert.equal(interpolate(upload.with.name, { matrix: leg }), `native-${platform}`);
    assert.equal(interpolate(upload.with.path, { matrix: leg }), `artifacts/${platform}/`);
    assert.equal(upload.with['if-no-files-found'], 'error');
    const clean = ran(name, job, leg, 'workflow_dispatch');
    assert.doesNotMatch(JSON.stringify(clean), /actions\/cache|rust-cache|nextest|CARGO_PROFILE/, `${name}: clean dispatch`);
    assert.deepEqual(clean.at(-1), content(upload), `${name}: dispatch ends at upload`);
    const [seeded, restored] = ['push', 'pull_request'].map(event => ran(name, job, leg, event));
    assert.deepEqual(seeded.slice(0, -1), clean, `${name}: seed only after upload on main`);
    assert.ok(cacheAction(seeded.at(-1)) && seeded.at(-1).with['lookup-only'] === true, `${name}: the seed restores nothing`);
    const index = clean.findIndex(step => step.run === build.run);
    assert.ok(index > 0, `${name}: release build`);
    assert.ok(cacheAction(restored[index]), `${name}: restore just before a PR build`);
    assert.match(restored[index + 1].run, /^printf '\[profile\.release\.package\.stack\]\\ncodegen-units = 16\\nstrip = true\\n' >> /, `${name}: only a PR build compiles Stack in parallel`);
    assert.deepEqual(restored.toSpliced(index, 2), clean, `${name}: and change nothing else`);
  }
  assert.deepEqual(needsOf(validate.jobs.package).toSorted(), builds.toSorted(), 'package waits for every build and nothing else');
});

test('checks run the whole Rust suite once under nextest\'s ci profile, which retries nothing and whose overrides name tests that exist', () => {
  const settings = readFileSync('.config/nextest.toml', 'utf8');
  assert.deepEqual(settings.match(/^.*\bretries\b.*$/gm), ['retries = 0']);
  const names = [...settings.matchAll(/^filter = 'test\(\/\(\^\|::\)\(([a-z0-9_|]+)\)\$\/\)'$/gm)].flatMap(([, list]) => list.split('|'));
  assert.ok(names.length > 0);
  const code = ['src', 'tests'].flatMap(dir => readdirSync(dir, { recursive: true }).filter(f => f.endsWith('.rs')).map(f => readFileSync(path.join(dir, f), 'utf8'))).join('\n');
  for (const name of new Set(names)) {
    const defined = code.match(new RegExp(`#\\[test\\]\\s*(?:#\\[[^\\]]*\\]\\s*)*fn ${name}\\(`, 'g')) ?? [];
    assert.equal(defined.length, 1, `${name}: one #[test] of that name`);
  }
  const run = validate.jobs.checks.steps.filter(step => /^cargo \S+ (test|nextest)\b/m.test(step.run ?? ''));
  assert.deepEqual(run.map(step => step.run), ['cargo +1.93.1 nextest run --locked --all-targets --profile ci --no-tests=fail']);
});

test('the OCI check uses the debug binary Nextest has just built', () => {
  for (const { name, job, leg } of checkLegs) {
    const steps = ran(name, job, leg).map(step => step.run ?? '');
    const oci = steps.indexOf('bash tests/e2e/ci-oci.sh target/debug/stack');
    assert.equal(oci >= 0, leg.platform === 'linux-x64', leg.platform);
    if (oci >= 0) assert.match(steps[oci - 1], /^cargo \S+ nextest run --locked --all-targets /);
  }
});

test('both Linux Checks require psql before Nextest runs and check its report afterwards', () => {
  for (const { name, job, leg } of checkLegs.filter(({ leg }) => leg.platform.startsWith('linux-'))) {
    const steps = ran(name, job, leg).map(step => step.run ?? '');
    const order = [/^psql --version\necho STACK_REQUIRE_PSQL=1 >> "\$GITHUB_ENV"$/m, /^cargo \S+ nextest run /, /^verification\/rust-ran\.sh target\/nextest\/ci\/junit\.xml$/].map(run => steps.findIndex(step => run.test(step)));
    assert.ok(order[0] >= 0 && order[0] < order[1] && order[1] < order[2], `${leg.platform}: ${order}`);
  }
});

test('only Intel Macs finish installing Rust before Node tests, and either failure fails the step', () => {
  const step = validate.jobs.checks.steps.find(step => step.run?.includes('node --test'));
  const files = readdirSync('tests').filter(f => f.endsWith('.test.mjs')).sort().map(f => `tests/${f}`);
  const run = (platform, rust, node) => {
    const target = native[platform].target;
    const result = spawnSync('/bin/bash', ['-ec', `
      rustup() { echo "rustup $*"; installed=yes; return ${rust}; }
      node() {
        if [ "$PLATFORM" = darwin-x64 ]; then
          [ "$installed" = yes ] || exit 98
        else
          [ -n "$!" ] || exit 99
        fi
        echo "node $*"
        return ${node}
      }
      ${step.run}
    `], { env: { PATH: '/nonexistent', LC_ALL: 'C', PLATFORM: platform, TARGET: target }, encoding: 'utf8' });
    assert.equal(result.status, platform === 'darwin-x64' ? node || rust : rust || node, result.stderr);
    const clippy = platform === 'darwin-x64' ? '' : ' --component clippy';
    assert.deepEqual(result.stdout.trim().split('\n').sort(), [
      `node --test ${files.join(' ')}`,
      `rustup toolchain install 1.93.1 --profile minimal --target ${target}${clippy}`,
    ]);
  };
  for (const platform of platforms) {
    run(platform, 0, 0);
    run(platform, 7, 0);
    run(platform, 0, 9);
    run(platform, 7, 9);
  }
});

test('clippy lints six targets once each: each Linux host and its musl release target, and both macOS targets', () => {
  const host = { 'linux-x64': 'x86_64-unknown-linux-gnu', 'linux-arm64': 'aarch64-unknown-linux-gnu', 'darwin-x64': 'x86_64-apple-darwin', 'darwin-arm64': 'aarch64-apple-darwin' };
  const lints = checkLegs.flatMap(({ name, job, leg }) => ran(name, job, leg)
    .flatMap(step => String(step.run ?? '').split('\n').filter(line => line.startsWith('cargo +1.93.1 clippy ')))
    .map(line => ({ leg, line, target: line.match(/ --target (\S+)/)?.[1] })));
  for (const { leg, line, target } of lints) {
    assert.equal(line.replace(` --target ${target}`, ''), 'cargo +1.93.1 clippy --locked --all-targets -- -D warnings', `checks (${leg.platform}): ${line}`);
  }
  const linted = lints.map(({ leg, target }) => target === undefined ? host[leg.platform] : target === '"$TARGET"' ? native[leg.platform].target : target);
  assert.deepEqual(linted.toSorted(), [
    'aarch64-apple-darwin', 'aarch64-unknown-linux-gnu', 'aarch64-unknown-linux-musl',
    'x86_64-apple-darwin', 'x86_64-unknown-linux-gnu', 'x86_64-unknown-linux-musl',
  ]);
});

test('every workflow is printable ASCII: no look-alike or invisible character', () => {
  for (const [file, source] of Object.entries(texts)) {
    source.split('\n').forEach((line, n) => assert.doesNotMatch(line, /[^\x20-\x7e]/, `${file}:${n + 1}`));
  }
});

test('every install waits only for package (darwin-arm64 also for darwin-x64), on every platform', () => {
  const installs = Object.keys(validate.jobs).filter(name => name.startsWith('install'));
  assert.deepEqual(installs.toSorted(), ['install-darwin-arm64', 'install-darwin-x64', 'install-linux']);
  const job = name => validate.jobs[name];
  assert.deepEqual(needsOf(job('install-linux')), ['package']);
  assert.deepEqual(needsOf(job('install-darwin-x64')), ['package']);
  assert.deepEqual(needsOf(job('install-darwin-arm64')), ['package', 'install-darwin-x64']);
  for (const name of ['install-linux', 'install-darwin-x64']) assert.ok(!('if' in job(name)), `${name} runs once package succeeds`);
  const arm = job('install-darwin-arm64');
  const runs = (pkg, x64, cancelled = false) => condition(arm.if,
    { needs: { package: { result: pkg }, 'install-darwin-x64': { result: x64 } }, $status: { cancelled, failed: pkg !== 'success' || x64 !== 'success' } });
  assert.equal(runs('success', 'success'), true);
  assert.equal(runs('success', 'failure'), true, 'darwin-arm64 installs when darwin-x64 fails');
  assert.equal(runs('failure', 'skipped'), false);
  assert.equal(runs('skipped', 'skipped'), false);
  assert.equal(runs('success', 'success', true), false, 'a cancelled run stops');
  const runners = installs.flatMap(name => legs(name, job(name)).map(leg => runner(name, job(name), leg)));
  assert.deepEqual(runners.toSorted(), platforms.map(p => native[p].runner).toSorted(), 'install once on every platform');
  for (const name of installs) assert.deepEqual(job(name).steps, job('install-linux').steps, `${name}: steps`);
});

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
  let most = 0;
  for (let set = 1; set < 1 << mac.length; set++) {
    const chosen = mac.filter((_, i) => set & (1 << i));
    const independent = chosen.every(a => chosen.every(b => a === b || !ancestorsOf(a).has(b)));
    if (independent) most = Math.max(most, chosen.reduce((n, name) => n + weight(name), 0));
  }
  assert.ok(most > 0 && most <= 4, `${most} macOS jobs can run at once`);
});

test('a pull request checks one Linux and one macOS platform, and every other run does everything', () => {
  for (const event of ['push', 'workflow_dispatch']) {
    assert.ok(Object.values(simulate(event)).every(result => result === 'success'), `${event}: no job is skipped`);
  }
  const jobs = simulate('pull_request');
  const ran = Object.keys(jobs).filter(name => jobs[name] === 'success');
  assert.deepEqual(Object.keys(jobs).filter(name => simulate('pull_request', [], [])[name] !== jobs[name]), ['formal'], 'only the models wait for a change');
  assert.deepEqual(ran.toSorted(), ['build-darwin-arm64', 'build-linux-x64', 'checks', 'dependencies', 'formal', 'lint', 'services-darwin-arm64', 'services-linux-x64']);
  assert.deepEqual(legs('checks', validate.jobs.checks).map(leg => leg.platform), ['linux-x64', 'darwin-arm64']);
});

test('"CI passed" requires every validation job of the run to succeed', () => {
  const { verdict } = validate.jobs;
  assert.deepEqual(Object.keys(validate.jobs).toSorted(), [
    'build-darwin-arm64', 'build-darwin-x64', 'build-linux-arm64', 'build-linux-x64', 'checks', 'checks-remaining', 'dependencies', 'formal',
    'install-darwin-arm64', 'install-darwin-x64', 'install-linux', 'lint', 'package',
    'services-darwin-arm64', 'services-linux-arm64', 'services-linux-x64', 'verdict',
  ]);
  assert.deepEqual(needsOf(verdict).toSorted(), Object.keys(validate.jobs).filter(name => name !== 'verdict').sort(), 'the verdict waits for every job');
  assert.equal(condition(verdict.if, { $status: { failed: true } }), true, 'the verdict runs after a failure');
  assert.equal(condition(verdict.if, { $status: { cancelled: true } }), false, 'a cancelled run reports nothing');
  assert.equal(verdict.steps.length, 1);
  const [step] = verdict.steps;
  assert.ok(!('if' in step) && !('shell' in step), 'the verdict step always runs, in the default shell');
  assert.deepEqual(step.env, { NEEDS: '${{ toJSON(needs) }}', EVENT: '${{ github.event_name }}', MODELS: '${{ needs.lint.outputs.models }}' });
  assert.deepEqual(verdict.outputs, { verdict: `\${{ steps.${step.id}.outputs.verdict }}` });
  assert.equal(validate.on.workflow_call.outputs.verdict.value, '${{ jobs.verdict.outputs.verdict }}');

  const conditional = Object.fromEntries(Object.entries(validate.jobs).filter(([, job]) => 'if' in job).map(([name, job]) => [name, job.if]));
  assert.deepEqual(conditional, {
    formal: "needs.lint.outputs.models != '[]'",
    'checks-remaining': "github.event_name != 'pull_request'",
    'build-linux-arm64': "github.event_name != 'pull_request'",
    'build-darwin-x64': "github.event_name != 'pull_request'",
    'install-darwin-arm64': "${{ !cancelled() && needs.package.result == 'success' }}",
    verdict: '${{ !cancelled() }}',
  });
  const allowed = (value, roots, where, exact = []) => {
    assert.equal(typeof value, 'string', `${where}: a condition that is not an expression: ${JSON.stringify(value)}`);
    const { paths, functions } = references(value);
    assert.ok(paths.length + functions.length > 0, `${where}: a condition that reads nothing: ${value}`);
    for (const p of paths) {
      assert.ok(exact.includes(p) || roots.some(root => p.startsWith(`${root}.`)),
        p.startsWith('runner.') ? `${where}: a condition on ${p}, which the test does not model: add it to ran() and allow it here first` : `${where}: a condition on ${p}: ${value}`);
    }
    for (const f of functions) assert.ok(statuses.includes(f), `${where}: a condition calling ${f}(): ${value}`);
  };
  for (const [name, job] of Object.entries(validate.jobs)) {
    if ('if' in job) allowed(job.if, ['needs'], name, ['github.event_name']);
    for (const step of job.steps) {
      if (!('if' in step)) continue;
      const byEvent = name.startsWith('build-') && (cacheAction(step) || step.run?.includes('codegen-units'));
      allowed(step.if, ['matrix'], `${name}: ${label(step)}`, byEvent ? ['runner.os', 'github.event_name'] : ['runner.os']);
    }
  }

  const ci = workflows['ci.yml'];
  assert.deepEqual(ci.on, { push: { branches: ['main'] }, pull_request: null, workflow_dispatch: null });
  assert.deepEqual(Object.keys(ci.jobs).toSorted(), ['required', 'validate'], 'every job of the run lives in validate.yml, which the verdict covers');
  assert.equal(ci.jobs.validate.uses, '$/.github/workflows/validate.yml');
  const required = ci.jobs.required;
  assert.equal(required.name, 'CI passed');
  assert.deepEqual(needsOf(required), ['validate']);
  assert.equal(required.if, '${{ always() && !cancelled() }}');
  assert.equal(required.steps.length, 1);
  const [gate] = required.steps;
  assert.ok(!('if' in gate), `the gate step is conditional: ${gate.if}`);
  assert.ok(!('shell' in gate), `the gate step sets shell: ${gate.shell}`);
  assert.deepEqual(gate.env, { RESULT: '${{ needs.validate.result }}', VERDICT: '${{ needs.validate.outputs.verdict }}' });
  assert.equal(gate.run, 'echo "validate: $RESULT, verdict: ${VERDICT:-none}"\ntest "$RESULT" = success\ntest "$VERDICT" = passed\n');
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

test('the verdict step passes only when every job of the run succeeded and only the ones it leaves out were skipped', t => {
  if (spawnSync('jq', ['--version'], { timeout: 10000 }).status !== 0) {
    t.skip('jq is not installed here (the runner images list it on all four platforms; the verdict runs on Ubuntu)');
    return;
  }
  const [step] = validate.jobs.verdict.steps;
  const results = names => JSON.stringify(Object.fromEntries(Object.entries(names).map(([job, result]) => [job, { result, outputs: {} }])));
  const jobs = Object.keys(simulate('push'));
  const cases = [
    ...['push', 'workflow_dispatch', 'pull_request'].flatMap(event => [
      [`${event}: all succeeded`, results(simulate(event)), true, event],
      ...jobs.filter(job => simulate(event)[job] === 'success').flatMap(job => [
        [`${event}: ${job} failed`, results(simulate(event, [job])), false, event],
        [`${event}: ${job} skipped`, results({ ...simulate(event), [job]: 'skipped' }), false, event],
      ]),
    ]),
    ['pull_request: no model changed', results(simulate('pull_request', [], [])), true, 'pull_request', '[]'],
    ['pull_request: no model changed, checks failed', results(simulate('pull_request', ['checks'], [])), false, 'pull_request', '[]'],
    ['pull_request: a model changed but was not checked', results(simulate('pull_request', [], [])), false, 'pull_request', '["store"]'],
    ['push: no model checked', results(simulate('push', [], [])), false, 'push', '[]'],
    ['a push with the jobs of a pull request', results(simulate('pull_request')), false],
    ['no event with the jobs of a pull request', results(simulate('pull_request')), false, ''],
    ['a pull request with the jobs of a push', results(simulate('push')), false, 'pull_request'],
    ['all succeeded', results({ lint: 'success', checks: 'success', 'install-linux': 'success' }), true],
    ['one skipped', results({ lint: 'success', checks: 'skipped', 'install-linux': 'success' }), false],
    ['one failed', results({ lint: 'success', checks: 'failure', 'install-linux': 'success' }), false],
    ['one cancelled', results({ lint: 'success', checks: 'cancelled', 'install-linux': 'success' }), false],
    ['malformed JSON', '{"lint": {"result": "success"', false],
    ['an empty object', '{}', false],
    ['empty input', '', false],
    ['an array of success records', JSON.stringify([{ result: 'success' }]), false],
    ['a failed object, then a successful one', `${results({ lint: 'failure' })}\n${results({ lint: 'success' })}`, false],
  ];
  for (const flags of [['-e'], []]) {
    for (const [why, needs, passes, event = 'push', models = JSON.stringify(skills)] of cases) {
      const dir = mkdtempSync(path.join(tmpdir(), 'stack-verdict-'));
      try {
        const output = path.join(dir, 'output');
        const r = spawnSync('bash', [...flags, '-c', step.run], { cwd: dir, timeout: 10000, killSignal: 'SIGKILL', env: { PATH: process.env.PATH, NEEDS: needs, EVENT: event, MODELS: models, GITHUB_OUTPUT: output }, encoding: 'utf8' });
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
  const pr = (number, head, base, run, { fork = false, payload = true, attempt = 1 } = {}) => ({ github: {
    event_name: 'pull_request', ref: `refs/pull/${number}/merge`, ref_name: `${number}/merge`, head_ref: head, base_ref: base,
    sha: `merge${run}`, run_id: String(run), run_attempt: String(attempt), repository,
    event: payload ? { pull_request: { number, head: { ref: head, repo: { full_name: fork ? 'someone/stack' : repository } }, base: { ref: base } } } : {},
  } });
  const dispatch = (ref, sha, run, attempt = 1) => ({ github: {
    event_name: 'workflow_dispatch', ref, ref_name: ref.replace(/^refs\/(heads|tags)\//, ''), head_ref: '', base_ref: '',
    sha, run_id: String(run), run_attempt: String(attempt), repository, event: {},
  } });
  const push = (sha, run, attempt = 1) => ({ github: {
    event_name: 'push', ref: 'refs/heads/main', ref_name: 'main', head_ref: '', base_ref: '', sha, run_id: String(run), run_attempt: String(attempt), repository, event: {},
  } });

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
    return { name, cls, g: g.toLowerCase() };
  });
  for (const a of evaluated) for (const b of evaluated) {
    assert.equal(a.g === b.g, a.cls === b.cls, `${a.name} (${a.g}) and ${b.name} (${b.g}) ${a.cls === b.cls ? 'must' : 'must not'} share a group`);
  }
});

test('the formal verification jobs run every skill the verifier knows, and only a pull request may leave out an unchanged model', () => {
  const known = readFileSync('verification/check.sh', 'utf8').match(/\|\| skills=\(([^)]+)\)$/m)[1].split(/\s+/).filter(Boolean);
  assert.deepEqual(known.sort(), skills);
  const { formal, lint } = validate.jobs;
  assert.equal(formal.strategy.matrix.skill, '${{ fromJSON(needs.lint.outputs.models) }}');
  const checks = ran('formal', formal, { skill: 'store' }).filter(step => /verification\//.test(step.run ?? ''));
  assert.deepEqual(checks.map(step => step.run), ['verification/check.sh "$SKILL"']);
  assert.equal(interpolate(formal.env.SKILL, { matrix: { skill: 'store' } }), 'store');
  assert.equal(formal.env.VERIFY_SKIP_RUST, '1');
  const find = lint.steps.find(step => step.id === 'models');
  assert.equal(lint.outputs.models, '${{ steps.models.outputs.models }}');
  const base = event => interpolate(find.env.BASE, { github: { event } }) ?? '';
  assert.equal(base({ pull_request: { base: { sha: 'a' } } }), 'a');
  for (const event of [{ before: 'b' }, {}]) assert.equal(base(event), '', 'a push to main or a dispatch, which can be released, checks every model');
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-models-'));
  try {
    const output = path.join(dir, 'output');
    const found = spawnSync('bash', ['-ec', find.run], { env: { PATH: process.env.PATH, BASE: '', GITHUB_OUTPUT: output }, encoding: 'utf8', timeout: 30000 });
    assert.equal(found.status, 0, found.stderr);
    assert.equal(readFileSync(output, 'utf8'), `models=${JSON.stringify(skills)}\n`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
  for (const skill of skills) {
    const list = readFileSync(`.cursor/skills/verify-stack-${skill}/rust-tests.txt`, 'utf8').split('\n').filter(l => l && !l.startsWith('#'));
    assert.ok(list.length > 0, `${skill}: its Rust list names no test`);
  }
});
