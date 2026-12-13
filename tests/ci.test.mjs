// Policies the workflows must keep, read from their structure: what actionlint and zizmor do not
// enforce on their own, or what only this repository requires.
//
// ci.yml and validate.yml are pinned deny-by-default (PINNED, below): every key at workflow, job
// and step level must be one the test names, with exactly the value it names, as readYaml reads
// it; any other key fails. readYaml accepts a strict subset of YAML (see its comment) and refuses
// the rest naming file and line. That GitHub reads the two files the same way is not checked
// here: at this writing they parse to the same documents under @actions/workflow-parser 0.3.62.
// Expressions (`${{ }}`) are compared as raw text; where a test also evaluates one (per matrix
// leg, or per event for concurrency), that is an additional check, never a substitute for the pin.
// The only things left unpinned are step display names (`name`) and step ids (`id`), within these
// limits: a name may interpolate only `${{ matrix.<key> }}` for a key every leg defines; an id is
// a string matching [A-Za-z_][A-Za-z0-9_-]*, not starting with __, of at most 99 characters, and
// unique in its job ignoring case; and every steps.<id> read by an expression in a pinned field
// must exist, compared ignoring case (validate.yml's verdict reads its one step's id). Within
// those limits, renaming a step, or adding or changing an id nothing reads, fails nothing; any
// other change fails until the same change is made here.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import path from 'node:path';

// A strict reader for the YAML the workflows use. It accepts only spellings it cannot misread,
// in one line grammar: block mappings and sequences, each level indented exactly two spaces
// deeper than its parent (sequences under their key); keys that are identifiers
// ([A-Za-z_][A-Za-z0-9_-]*); exactly one space after `key:`, after `- ` and before a trailing
// ` # comment`; plain and single-quoted scalars; block scalars only where the workflows use them
// (`run: |`, `path: |`, `group: >-`, `cancel-in-progress: >-`), their first content line exactly
// two spaces deeper than their key; one-line flow collections of scalars spelled `[a, b]` and
// `{ k: v, k: v }`, an item or value single-quoted only as a whole and holding no other quote;
// and anchors and aliases to an anchor defined earlier and not enclosing the alias. Anything
// else throws, naming file and line: tabs, trailing spaces, whitespace-only lines, merge keys,
// tags, double quotes, complex keys, multi-line plain scalars, documents, duplicate keys or
// anchors.
function readYaml(source, file = 'input') {
  const fail = (n, why) => {
    throw new Error(`${file}:${n + 1}: ${why}\n(readYaml reads only the YAML the workflows use: to use more, extend it and its fixtures in tests/ci.test.mjs first.)`);
  };
  // Only spaces are trimmed (tabs are refused): any other whitespace, a no-break space say, stays
  // part of the value, so a pin sees it.
  const strip = s => s.replace(/^ +| +$/g, '');
  const lines = source.split('\n').map((raw, n) => {
    if (raw.includes('\t')) fail(n, 'tab');
    if (raw.includes('\r')) fail(n, 'a carriage return (CRLF line endings)');
    // Inside a block scalar a whitespace-only or space-ended line is content YAML keeps; refused
    // everywhere, so the reader never has to decide whether it is.
    if (raw.endsWith(' ')) fail(n, raw.trim() === '' ? 'a whitespace-only line (a blank line must be empty)' : 'trailing spaces');
    return { n, raw, indent: raw.match(/^ */)[0].length, text: strip(raw) };
  });
  // The block scalar header each key may take: none other may take one.
  const blockKeys = { run: '|', path: '|', group: '>-', 'cancel-in-progress': '>-' };
  const anchors = new Map();
  const reserved = Symbol('an anchor being read');
  const meaningful = l => l.text !== '' && !l.text.startsWith('#');
  const next = i => { while (i < lines.length && !meaningful(lines[i])) i++; return i; };

  // A value without its trailing ` #` comment: quotes count only in quoted and flow values (after
  // any anchor: `&a 'b #c'` is quoted).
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
  // `[a, b]` or `{ k: v, k: v }` on one line, of scalars only.
  const flow = (s, n) => {
    const open = s[0];
    const close = open === '[' ? ']' : '}';
    if (s.at(-1) !== close) fail(n, `unterminated flow collection: ${s}`);
    let body = s.slice(1, -1);
    // `{ k: v, k: v }` and `[a, b]` exactly: one space inside a mapping's braces, none inside
    // brackets, `, ` between items.
    if (open === '{' && body !== '') {
      if (!/^ [^ ](?:.*[^ ])? $/.test(body)) fail(n, `a flow mapping must be spelled { k: v, k: v }: ${s}`);
      body = body.slice(1, -1);
    }
    // A quote opens only at the start of an item (or of a mapping entry's value): elsewhere YAML
    // reads an apostrophe as text, so `[a'b, c'd]` is two items. Any other quote is refused, so
    // no item can be read as more or fewer items than YAML reads.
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
  // A block scalar's lines after line i, more indented than parent.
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
  // The value after `key:` (or `- `, with no key) on line i (rest), whose block children are
  // deeper than parent.
  const value = (rest, i, parent, key) => {
    let anchor = null;
    const a = rest.match(/^&([\w-]+)(?: ([^ ].*))?$/);
    if (rest.startsWith('&') && !a) fail(i, `unsupported anchor spelling: ${rest}`);
    if (a) {
      anchor = a[1];
      rest = a[2] ?? '';
      if (anchors.has(anchor)) fail(i, `anchor ${anchor} defined twice`);
      // Reserved while its own value is read: an anchor of the same name inside it is a duplicate,
      // and an alias to it there a cycle.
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
      // Keys are identifiers: none can be read as a number, a boolean or null.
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
        // A mapping that starts on the item's line: read it as if `- ` were indentation. It
        // strips its values' trailing comments itself (a `#` inside a quoted value is not one).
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

// A step's label in failure messages: its name, id, action or first line. It never fails, so a
// step without a display name (they are optional) is still reported.
const label = step => step.name ?? step.id ?? step.uses ?? String(step.run).split('\n')[0];

// The steps a leg of a job runs, their `if:` evaluated against its runner OS and matrix, by
// content (as STEPS holds them). `event` is the run's trigger: a pull request's unless given.
function ran(name, job, leg, event = 'pull_request') {
  const os = osOf(runner(name, job, leg));
  assert.ok(Array.isArray(job.steps), `${name}: steps`);
  return job.steps.filter(step => condition(step.if, { runner: { os }, matrix: leg, github: { event_name: event } })).map(step => content(step));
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

// ci.yml and validate.yml, pinned in full (see the comment at the top of this file). Each step
// below is a workflow step without its display name and id: its command (`run`, the whole
// script), `env`, action (`uses`, with its commit SHA) and inputs (`with`), condition,
// `timeout-minutes` and any other key. A maintainer changing a workflow copies the change here,
// so the test's diff shows the same change as the workflow's.
const script = (...lines) => `${lines.join('\n')}\n`;
const CHECKOUT_ACTION = 'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1';
const SETUP_NODE_ACTION = 'actions/setup-node@8fccf151e3ba8038c300f83b40c8fd1e94f9c5ce';
const UPLOAD_ACTION = 'actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9';
const DOWNLOAD_ACTION = 'actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333';
// Test and debug builds keep line tables only; never set for the release builds.
const TEST_DEBUG = { CARGO_PROFILE_DEV_DEBUG: 'line-tables-only' };
const CACHE_ACTION = { uses: 'Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0', 'timeout-minutes': 5 };
// Checks writes the debug dependencies for each OS and CPU. Other test jobs only read them.
const RUST_CACHE = { ...CACHE_ACTION, with: { 'shared-key': 'checks', 'save-if': false } };
const CHECKOUT = { uses: CHECKOUT_ACTION, 'timeout-minutes': 5, with: { 'persist-credentials': false } };
const SETUP_NODE = { uses: SETUP_NODE_ACTION, 'timeout-minutes': 5, with: { 'node-version': '24.16.0', 'package-manager-cache': false } };
const RUST = { 'timeout-minutes': 5, run: 'rustup toolchain install 1.93.1 --profile minimal' };
const RUST_FOR_TARGET = { 'timeout-minutes': 5, run: 'rustup toolchain install 1.93.1 --profile minimal --target "$TARGET"' };
const PREPARE_CHECKS = { 'timeout-minutes': 5, run: script(
  'set -- toolchain install 1.93.1 --profile minimal --target "$TARGET"',
  'result=0 installer=',
  'if [ "$PLATFORM" = darwin-x64 ]; then',
  '  rustup "$@" || result=$?',
  'else',
  '  rustup "$@" --component clippy &',
  '  installer=$!',
  'fi',
  'node --test tests/*.test.mjs || result=$?',
  'if [ -n "$installer" ]; then wait "$installer" || result=$?; fi',
  'exit "$result"',
) };
const MUSL = { 'timeout-minutes': 13, if: "runner.os == 'Linux'", run: script(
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
const CLIPPY_MUSL = { if: "runner.os == 'Linux'", run: 'cargo +1.93.1 clippy --locked --all-targets --target "$TARGET" -- -D warnings', 'timeout-minutes': 15 };
const REGISTRY = { 'timeout-minutes': 5, if: 'matrix.registry', run: script(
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
) }; // Start a local OCI registry
const XFS = { if: "runner.os == 'Linux'", 'timeout-minutes': 10, env: { STACK_TEST_BINARY: '${{ github.workspace }}/dist-bin/stack', STACK_REQUIRE_PGTEMPLATE: '1', STACK_PGTEMPLATE_CLONE: 'reflink', CARGO_PROFILE_DEV_DEBUG: 'line-tables-only' }, run: script(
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
) }; // Postgres template clone and snapshot on XFS with reflink (FICLONE)
const NAMESPACES = { if: "runner.os == 'Linux'", 'timeout-minutes': 10, env: { STACK_REQUIRE_LINUX_NAMESPACES: '1', CARGO_PROFILE_DEV_DEBUG: 'line-tables-only' }, run: script(
  'restricted=$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || echo absent)',
  'echo "kernel $(uname -r); apparmor_restrict_unprivileged_userns=$restricted"',
  'if [ "$restricted" = 1 ]; then sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0; fi',
  'cargo +1.93.1 test --locked --test linux_namespaces -- --nocapture',
  'cargo +1.93.1 test --locked --lib -- process::tests::linux_pid1_deferred_shutdown_exits_128_plus_signal_with_single_warning --exact --nocapture',
) }; // Real bind mounts and PID namespace visibility (Linux namespaces)
// The steps only Linux legs run; every leg runs every other step of its job.
const COMPILE_NAMESPACES = { if: "runner.os == 'Linux'", 'timeout-minutes': 10, env: TEST_DEBUG, run: 'cargo +1.93.1 test --locked --no-run --test linux_namespaces' };
const PREPARE_PG18 = { if: "runner.os == 'Linux'", 'timeout-minutes': 5, run: script(
  'case "$(uname -m)" in',
  '  x86_64) arch=x86_64 sha=53ca01952cb581145e4fb16b6b3b675da345a82879f350707b9f65863a0642f4 ;;',
  '  aarch64) arch=aarch64 sha=6fcf45163aa044fe58597885b0e27c4b1614c53ad088d4d0ebbbfdf5df510eaf ;;',
  '  *) exit 1 ;;',
  'esac',
  'scripts/ci/fetch-verified.sh "https://github.com/theseus-rs/postgresql-binaries/releases/download/18.7.0/postgresql-18.7.0-$arch-unknown-linux-gnu.tar.gz" "$sha" "$RUNNER_TEMP/pg18.tgz"',
  'mkdir "$RUNNER_TEMP/pg18"',
  'tar -xzf "$RUNNER_TEMP/pg18.tgz" --strip-components=1 -C "$RUNNER_TEMP/pg18"',
) };
const TEST_PG18 = { if: "runner.os == 'Linux'", 'timeout-minutes': 10, env: { STACK_REQUIRE_PGTEMPLATE: '1', STACK_TEST_PG_BIN: '${{ runner.temp }}/pg18/bin', ...TEST_DEBUG }, run: script(
  'set -o pipefail',
  'cargo +1.93.1 test --locked --lib pgtemplate:: -- --nocapture 2>&1 | tee "$RUNNER_TEMP/lib-pg18.log"',
  `grep -Fq 'pgtemplate: PostgreSQL 18 clone and restart verified' "$RUNNER_TEMP/lib-pg18.log"`,
) };
const LINUX_ONLY = [MUSL, CLIPPY_MUSL, REGISTRY, XFS, NAMESPACES, COMPILE_NAMESPACES, PREPARE_PG18, TEST_PG18];
// darwin-x64's clippy runs on the darwin-arm64 leg, cross-checking, instead of on the Intel runner.
const CLIPPY = { if: "matrix.platform != 'darwin-x64'", run: 'cargo +1.93.1 clippy --locked --all-targets -- -D warnings', 'timeout-minutes': 15 };
const CLIPPY_DARWIN_X64 = { if: "${{ !cancelled() && matrix.platform == 'darwin-arm64' }}", 'timeout-minutes': 15, run: script(
  'rustup target add --toolchain 1.93.1 x86_64-apple-darwin',
  'cargo +1.93.1 clippy --locked --all-targets --target x86_64-apple-darwin -- -D warnings',
) };
const BUILD_CACHE = { ...CACHE_ACTION, if: "${{ github.event_name == 'pull_request' }}" };
const SEED_CACHE = { ...CACHE_ACTION, if: "${{ github.event_name == 'push' }}", with: { 'lookup-only': true } };
// The steps only some platforms' legs run, and those platforms (beside the Linux-only ones).
const PLATFORM_ONLY = new Map([
  [CLIPPY, platforms.filter(p => p !== 'darwin-x64')],
  [CLIPPY_DARWIN_X64, ['darwin-arm64']],
]);
const [gate, tripwire] = ['verification/no-mise', 'tests/e2e/no-mise-tripwire'];
const STEPS = {
  checks: [
    CHECKOUT,
    SETUP_NODE,
    PREPARE_CHECKS,
    { ...CACHE_ACTION, with: { 'shared-key': 'checks' }, env: TEST_DEBUG },
    MUSL,
    CLIPPY,
    CLIPPY_MUSL,
    { 'timeout-minutes': 5, run: script(
      'case "$PLATFORM" in',
      '  linux-x64) asset=x86_64-unknown-linux-musl sha=521c5f790ed07ee69d0a88403d9d86a8c8ab27977f12fc73f22aa4e7e14a0f71 ;;',
      '  linux-arm64) asset=aarch64-unknown-linux-musl sha=f168dbfe9c9c3a4b247cf10d9c260f3dac90a1373f5c4b1bfd3b0b8ac8d77095 ;;',
      '  darwin-*) asset=universal-apple-darwin sha=2fadf57df4243e691f088ee3bff4f4ab9af16da0c95a1db84b5cb1685e098a76 ;;',
      'esac',
      'scripts/ci/fetch-verified.sh "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-$asset.tar.gz" "$sha" "$RUNNER_TEMP/nextest.tgz"',
      'mkdir -p "$RUNNER_TEMP/nextest"',
      'tar -xzf "$RUNNER_TEMP/nextest.tgz" -C "$RUNNER_TEMP/nextest"',
      'echo "$RUNNER_TEMP/nextest" >> "$GITHUB_PATH"',
    ) }, // Install nextest
    { run: 'cargo +1.93.1 nextest run --locked --all-targets --profile ci --no-tests=fail', 'timeout-minutes': 15, env: TEST_DEBUG },
    CLIPPY_DARWIN_X64,
  ],
  build: [
    CHECKOUT,
    SETUP_NODE,
    RUST_FOR_TARGET,
    MUSL,
    BUILD_CACHE,
    { 'timeout-minutes': 15, env: { MACOSX_DEPLOYMENT_TARGET: '13.0' }, run: 'cargo +1.93.1 build --locked --release --target "$TARGET"' },
    { 'timeout-minutes': 5, run: 'node scripts/artifact.mjs "$PLATFORM" "target/$TARGET/release/stack"' },
    { uses: UPLOAD_ACTION, 'timeout-minutes': 5, with: { name: 'native-${{ matrix.platform }}', path: 'artifacts/${{ matrix.platform }}/', 'if-no-files-found': 'error', 'retention-days': 7 } },
    SEED_CACHE,
  ],
  services: [
    CHECKOUT,
    { uses: DOWNLOAD_ACTION, 'timeout-minutes': 5, with: { name: 'native-${{ matrix.platform }}', path: 'dist-bin' } },
    { 'timeout-minutes': 1, env: { PLATFORM: '${{ matrix.platform }}' }, run: script(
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
    { 'timeout-minutes': 25, env: { STACK_SMOKE_EVIDENCE: '${{ runner.temp }}/evidence/smoke', STACK_SMOKE_SECONDS: '660' }, run: 'bash tests/e2e/clean-machine.sh dist-bin/stack' }, // Clean-machine smoke (setup, doctor, compile --locked, up, exec and run, down)
    { 'timeout-minutes': 40, env: { TRIPWIRE_RESULTS: '${{ runner.temp }}/evidence/tripwire-results.jsonl' }, run: `${tripwire}/run.sh --network dist-bin/stack` },
    REGISTRY,
    { 'timeout-minutes': 25, env: { STACK_E2E_RESULTS: '${{ runner.temp }}/evidence/e2e-results.jsonl', STACK_E2E_EVIDENCE: '${{ runner.temp }}/evidence/scenarios' }, run: 'bash tests/e2e/native-shards.sh dist-bin/stack' },
    { if: 'always()', 'timeout-minutes': 1, run: 'cat "$RUNNER_TEMP/evidence/e2e-results.jsonl" || true' },
    RUST, // Install Rust for the packaged-binary tests
    { ...RUST_CACHE, env: TEST_DEBUG },
    { 'timeout-minutes': 15, env: TEST_DEBUG, run: script(
      'scripts/ci/service-releases.sh dist-bin/stack "$RUNNER_TEMP/service-releases"',
      'echo "STACK_TEST_RELEASES=$RUNNER_TEMP/service-releases/releases" >> "$GITHUB_ENV"',
      'cargo +1.93.1 test --locked --no-run --lib --test worktree_isolation --test pg_template_preset --test data_lifecycle',
    ) },
    { 'timeout-minutes': 15, env: { STACK_TEST_BINARY: '${{ github.workspace }}/dist-bin/stack', STACK_REQUIRE_M1: '1', CARGO_PROFILE_DEV_DEBUG: 'line-tables-only' }, run: script(
      'set -o pipefail',
      'scripts/ci/prepare-m1.sh',
      'cargo +1.93.1 test --locked --no-run --test security_m1',
      'cargo +1.93.1 test --locked --test security_m1 -- --nocapture --test-threads=2 2>&1 | tee "$RUNNER_TEMP/security-m1.log"',
      "grep -Fx 'M1 verified with packaged Stack, PostgreSQL 17 and Valkey 8' \"$RUNNER_TEMP/security-m1.log\"",
    ) },
    COMPILE_NAMESPACES,
    PREPARE_PG18,
    { 'timeout-minutes': 15, env: { STACK_REQUIRE_PGTEMPLATE: '1', ...TEST_DEBUG }, run: script(
      'pg_bin=$(echo "$STACK_TEST_RELEASES"/postgres/17.*/bin)',
      'valkey_bin=$(echo "$STACK_TEST_RELEASES"/valkey/8.*/bin)',
      'test -x "$pg_bin/postgres"',
      'test -x "$valkey_bin/redis-server"',
      'set -o pipefail',
      'STACK_TEST_PG_BIN="$pg_bin" PATH="$pg_bin:$valkey_bin:$PATH" cargo +1.93.1 test --locked --lib -- --nocapture 2>&1 | tee "$RUNNER_TEMP/lib-tests.log"',
      `if grep -Ei 'skipping: no (postgres|redis-server)' "$RUNNER_TEMP/lib-tests.log"; then exit 1; fi`,
      `grep -Fq 'pgtemplate: PostgreSQL 17 clone and restart verified' "$RUNNER_TEMP/lib-tests.log"`,
    ) },
    TEST_PG18,
    { 'timeout-minutes': 15, env: { STACK_REQUIRE_WORKTREE_ISOLATION: '1', ...TEST_DEBUG }, run: 'cargo +1.93.1 test --locked --test worktree_isolation -- --nocapture' },
    { 'timeout-minutes': 10, env: { STACK_TEST_BINARY: '${{ github.workspace }}/dist-bin/stack', STACK_REQUIRE_PGTEMPLATE: '1', STACK_PGTEMPLATE_CLONE: '${{ matrix.clone }}', CARGO_PROFILE_DEV_DEBUG: 'line-tables-only' }, run: 'cargo +1.93.1 test --locked --test pg_template_preset -- --nocapture' }, // Postgres template clone on the runner's filesystem (${{ matrix.clone }})
    { 'timeout-minutes': 10, env: { STACK_SNAPSHOT_CLONE: '${{ matrix.clone }}', CARGO_PROFILE_DEV_DEBUG: 'line-tables-only' }, run: script(
      'if [ "$RUNNER_OS" = Linux ]; then',
      '  fs=$(findmnt -no FSTYPE -T "${TMPDIR:-/tmp}")',
      '  echo "fixture filesystem: $fs"',
      '  [ "$fs" = ext4 ]',
      'fi',
      'cargo +1.93.1 test --locked --test data_lifecycle -- snapshot_copies_say_how_they_were_made_and_warn_of_a_full_copy --exact --nocapture 2>&1 | tee "$RUNNER_TEMP/snapshot-copy.log"',
      "grep -q 'test result: ok. 1 passed' \"$RUNNER_TEMP/snapshot-copy.log\"",
    ) }, // Snapshot copy on the runner's filesystem (${{ matrix.clone }})
    XFS,
    NAMESPACES,
    { if: 'always()', uses: UPLOAD_ACTION, 'timeout-minutes': 5, with: { name: 'services-evidence-${{ matrix.platform }}', path: '${{ runner.temp }}/evidence/', 'if-no-files-found': 'warn', 'retention-days': 7 } },
  ],
  lint: [
    CHECKOUT,
    { run: 'scripts/ci/lint.sh', 'timeout-minutes': 8 },
    { run: `${gate}/self-test.sh`, 'timeout-minutes': 5 },
    { run: `${tripwire}/self-test.sh`, 'timeout-minutes': 5 },
    { run: `${gate}/gate.sh --enforce`, 'timeout-minutes': 2 },
  ],
  dependencies: [
    CHECKOUT,
    RUST,
    { run: 'scripts/ci/dependency-policy.sh pinned', 'timeout-minutes': 8, env: { CARGO: 'cargo +1.93.1' } },
  ],
  oci: [
    CHECKOUT,
    RUST,
    { ...RUST_CACHE, env: TEST_DEBUG },
    { run: 'cargo +1.93.1 build --locked', 'timeout-minutes': 15, env: TEST_DEBUG },
    { run: 'bash tests/e2e/ci-oci.sh target/debug/stack', 'timeout-minutes': 10 },
  ],
  formal: [
    CHECKOUT,
    { 'timeout-minutes': 5, run: script(
      'test -x "$JAVA_HOME_17_X64/bin/java" || { echo "no Java 17 at JAVA_HOME_17_X64=$JAVA_HOME_17_X64" >&2; exit 1; }',
      'echo "$JAVA_HOME_17_X64/bin" >> "$GITHUB_PATH"',
      '"$JAVA_HOME_17_X64/bin/java" -version',
    ) }, // Require Java 17
    { run: 'verification/check.sh "$SKILL"', 'timeout-minutes': 40 },
    { if: 'always()', uses: UPLOAD_ACTION, 'timeout-minutes': 5, with: { name: 'verification-${{ matrix.skill }}', path: script(
      'target/verification/${{ matrix.skill }}.*/',
      '!target/verification/**/*.states',
      '!target/verification/**/*.states/**',
    ), 'if-no-files-found': 'warn', 'retention-days': 14 } },
  ],
  'formal-rust': [
    CHECKOUT,
    RUST,
    RUST_CACHE,
    { 'timeout-minutes': 5, run: script(
      'if ! command -v psql >/dev/null; then',
      '  sudo apt-get update -qq && sudo apt-get install -yqq postgresql-client',
      'fi',
      'psql --version',
    ) }, // Require psql
    { run: 'verification/check.sh', 'timeout-minutes': 30, env: { CARGO: 'cargo +1.93.1' } },
    { if: 'always()', uses: UPLOAD_ACTION, 'timeout-minutes': 5, with: { name: 'verification-rust', path: 'target/verification/*.*/', 'if-no-files-found': 'warn', 'retention-days': 14 } },
  ],
  package: [
    CHECKOUT,
    SETUP_NODE,
    { uses: DOWNLOAD_ACTION, 'timeout-minutes': 5, with: { pattern: 'native-*', path: 'downloads' } },
    { 'timeout-minutes': 5, env: { RELEASE_TAG: "${{ startsWith(github.ref, 'refs/tags/') && github.ref_name || '' }}" }, run: script(
      'mkdir artifacts',
      'for platform in linux-x64 linux-arm64 darwin-x64 darwin-arm64; do',
      '  mv "downloads/native-$platform" "artifacts/$platform"',
      'done',
      'node scripts/package.mjs',
      'mkdir dist',
      'npm pack ./npm --pack-destination dist --ignore-scripts',
    ) }, // Assemble checked binaries
    { uses: UPLOAD_ACTION, 'timeout-minutes': 5, with: { name: 'npm-package', path: 'dist/*.tgz', 'if-no-files-found': 'error', 'retention-days': 30 } },
  ],
  install: [
    CHECKOUT,
    SETUP_NODE,
    { uses: DOWNLOAD_ACTION, 'timeout-minutes': 5, with: { name: 'npm-package', path: 'dist' } },
    { run: 'node scripts/smoke-install.mjs dist/*.tgz', 'timeout-minutes': 5 },
  ],
  verdict: [
    // Its id, verdict, is the one the job's outputs read (checked below).
    { 'timeout-minutes': 1, env: { NEEDS: '${{ toJSON(needs) }}' }, run: script(
      'jq -r \'to_entries[] | "\\(.key): \\(.value.result)"\' <<<"$NEEDS"',
      'if ! jq -e -s \'length == 1 and (.[0] | type == "object" and length > 0 and all(.[]; .result == "success"))\' <<<"$NEEDS" >/dev/null; then exit 1; fi',
      'echo verdict=passed >> "$GITHUB_OUTPUT"',
    ) },
  ],
  // ci.yml's "CI passed".
  required: [
    { 'timeout-minutes': 5, run: script(
      'echo "validate: $RESULT, verdict: ${VERDICT:-none}"',
      'test "$RESULT" = success',
      'test "$VERDICT" = passed',
    ), env: { RESULT: '${{ needs.validate.result }}', VERDICT: '${{ needs.validate.outputs.verdict }}' } },
  ],
};
// A step as the table holds it: everything but its display name and id.
const content = step => {
  const { name, id, ...rest } = step;
  return rest;
};

const READ = { contents: 'read' };
// The Rust regressions' job's environment.
const FORMAL_RUST_ENV = {
  CARGO_PROFILE_DEV_DEBUG: 'line-tables-only', STACK_REQUIRE_PSQL: '1', VERIFY_SKIP_MODELS: '1',
  VERIFY_TARGET_DIR: '${{ github.workspace }}/target',
};
const NATIVE_ENV = { TARGET: '${{ matrix.target }}', PLATFORM: '${{ matrix.platform }}' };
const nativeRow = platform => ({ runner: native[platform].runner, platform, target: native[platform].target });
const SERVICES = {
  'linux-x64': { registry: true, clone: 'copy' },
  'linux-arm64': { registry: true, clone: 'copy' },
  'darwin-arm64': { registry: false, clone: 'clonefile' },
};
const buildJob = platform => ({
  permissions: READ, name: 'Build (${{ matrix.platform }})', strategy: { matrix: { include: [nativeRow(platform)] } },
  'runs-on': '${{ matrix.runner }}', 'timeout-minutes': 25, env: NATIVE_ENV, steps: STEPS.build,
});
const servicesJob = platform => ({
  permissions: READ, needs: `build-${platform}`, name: 'Services (${{ matrix.platform }})',
  strategy: { matrix: { include: [{ runner: native[platform].runner, platform, ...SERVICES[platform] }] } },
  'runs-on': '${{ matrix.runner }}', 'timeout-minutes': 110, steps: STEPS.services,
});
// Each workflow in full, every key at every level: nothing else may be set. Folded scalars are
// pinned as the reader folds them, their lines joined by spaces.
const PINNED = {
  'ci.yml': {
    name: 'CI',
    on: { push: { branches: ['main'] }, pull_request: null, workflow_dispatch: null },
    permissions: {},
    concurrency: {
      group: [
        'ci-${{',
        "github.event_name == 'pull_request' && format('pr-{0}', github.ref)",
        "|| github.event_name == 'workflow_dispatch' && startsWith(github.ref, 'refs/heads/') && github.ref != 'refs/heads/main' && format('dispatch-{0}', github.ref)",
        "|| format('run-{0}', github.run_id)",
        '}}',
      ].join(' '),
      'cancel-in-progress': [
        '${{',
        "github.event_name == 'pull_request'",
        "|| github.event_name == 'workflow_dispatch' && startsWith(github.ref, 'refs/heads/') && github.ref != 'refs/heads/main'",
        '}}',
      ].join(' '),
    },
    jobs: {
      validate: { permissions: READ, uses: '$/.github/workflows/validate.yml' },
      required: {
        name: 'CI passed', permissions: {}, if: '${{ always() && !cancelled() }}', needs: 'validate',
        'runs-on': 'ubuntu-24.04', 'timeout-minutes': 5, steps: STEPS.required,
      },
    },
  },
  'validate.yml': {
    name: 'Validate and package',
    on: { workflow_call: { outputs: { verdict: { description: '`passed` when every job in this workflow succeeded (job verdict)', value: '${{ jobs.verdict.outputs.verdict }}' } } } },
    permissions: {},
    jobs: {
      lint: { name: 'Workflow and script lint', permissions: READ, 'runs-on': 'ubuntu-24.04', 'timeout-minutes': 10, steps: STEPS.lint },
      dependencies: { name: 'Dependency policy', permissions: READ, 'runs-on': 'ubuntu-24.04', 'timeout-minutes': 10, steps: STEPS.dependencies },
      checks: {
        permissions: READ, name: 'Checks (${{ matrix.platform }})',
        strategy: { 'fail-fast': false, matrix: { include: platforms.map(nativeRow) } },
        'runs-on': '${{ matrix.runner }}', 'timeout-minutes': 35, env: NATIVE_ENV, steps: STEPS.checks,
      },
      'build-linux-x64': buildJob('linux-x64'),
      'build-linux-arm64': buildJob('linux-arm64'),
      'build-darwin-x64': buildJob('darwin-x64'),
      'build-darwin-arm64': buildJob('darwin-arm64'),
      oci: { permissions: READ, 'runs-on': 'ubuntu-24.04', 'timeout-minutes': 15, steps: STEPS.oci },
      formal: {
        permissions: READ, name: 'Formal verification (${{ matrix.skill }})',
        strategy: { 'fail-fast': false, matrix: { skill: ['pgtemplate', 'session', 'snapshot', 'endpoints', 'bundles', 'ports-mcp', 'store'] } },
        'runs-on': 'ubuntu-24.04', 'timeout-minutes': 50,
        env: { SKILL: '${{ matrix.skill }}', VERIFY_SKIP_RUST: '1', VERIFY_TLC_JOBS: '4' },
        steps: STEPS.formal,
      },
      'formal-rust': {
        permissions: READ, name: 'Formal verification (Rust regressions)', 'runs-on': 'ubuntu-24.04', 'timeout-minutes': 40,
        env: FORMAL_RUST_ENV, steps: STEPS['formal-rust'],
      },
      'services-linux-x64': servicesJob('linux-x64'),
      'services-linux-arm64': servicesJob('linux-arm64'),
      'services-darwin-arm64': servicesJob('darwin-arm64'),
      package: {
        permissions: READ, needs: ['build-linux-x64', 'build-linux-arm64', 'build-darwin-x64', 'build-darwin-arm64'],
        'runs-on': 'ubuntu-24.04', 'timeout-minutes': 10, steps: STEPS.package,
      },
      'install-linux': {
        permissions: READ, needs: 'package',
        strategy: { 'fail-fast': false, matrix: { runner: ['ubuntu-24.04', 'ubuntu-24.04-arm'] } },
        'runs-on': '${{ matrix.runner }}', 'timeout-minutes': 10, steps: STEPS.install,
      },
      'install-darwin-x64': { permissions: READ, needs: 'package', 'runs-on': 'macos-15-intel', 'timeout-minutes': 10, steps: STEPS.install },
      'install-darwin-arm64': {
        permissions: READ, needs: ['package', 'install-darwin-x64'], if: "${{ !cancelled() && needs.package.result == 'success' }}",
        'runs-on': 'macos-15', 'timeout-minutes': 10, steps: STEPS.install,
      },
      verdict: {
        name: 'Every validation job passed', permissions: {}, if: '${{ !cancelled() }}',
        needs: ['lint', 'dependencies', 'checks', 'build-linux-x64', 'build-linux-arm64', 'build-darwin-x64', 'build-darwin-arm64', 'oci', 'formal', 'formal-rust', 'services-linux-x64', 'services-linux-arm64', 'services-darwin-arm64', 'package', 'install-linux', 'install-darwin-x64', 'install-darwin-arm64'],
        'runs-on': 'ubuntu-24.04', 'timeout-minutes': 5, outputs: { verdict: '${{ steps.verdict.outputs.verdict }}' }, steps: STEPS.verdict,
      },
    },
  },
};

// actual equals expected exactly: the same keys at every level (none missing, none extra), the
// same array lengths, and the same scalars (===, so 5 is not '5'). Fails naming where.
function pin(actual, expected, where) {
  if (expected === null || typeof expected !== 'object') {
    assert.equal(actual, expected, where);
    return;
  }
  assert.ok(actual !== null && typeof actual === 'object' && Array.isArray(actual) === Array.isArray(expected),
    `${where}: ${JSON.stringify(actual)}, expected ${JSON.stringify(expected)}`);
  if (Array.isArray(expected)) {
    assert.equal(actual.length, expected.length, `${where}: ${JSON.stringify(actual)}, expected ${JSON.stringify(expected)}`);
    expected.forEach((e, i) => pin(actual[i], e, `${where}[${i}]`));
    return;
  }
  assert.deepEqual(Object.keys(actual).sort(), Object.keys(expected).sort(), `${where}: its keys`);
  for (const key of Object.keys(expected)) pin(actual[key], expected[key], `${where}.${key}`);
}

// Each validation job's environment for a matrix leg, evaluated: an additional check on the raw
// text pinned above.
// The checkout's path, github.workspace, where an environment reads it.
const WORKSPACE = '/home/runner/work/stack/stack';
const JOB_ENV = {
  checks: leg => ({ TARGET: native[leg.platform].target, PLATFORM: leg.platform }),
  build: leg => ({ TARGET: native[leg.platform].target, PLATFORM: leg.platform }),
  formal: leg => ({ SKILL: leg.skill, VERIFY_SKIP_RUST: '1', VERIFY_TLC_JOBS: '4' }),
  'formal-rust': () => ({ ...FORMAL_RUST_ENV, VERIFY_TARGET_DIR: `${WORKSPACE}/target` }),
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
  // Keys Object.prototype has are ordinary keys.
  assert.deepEqual(Object.keys(readYaml('jobs:\n  constructor: 1\n  toString: 2\n  hasOwnProperty: 3\n  lint: 4\n', 'keys').jobs), ['constructor', 'toString', 'hasOwnProperty', 'lint']);
  assert.deepEqual(Object.keys(readYaml('a: { constructor: 1, toString: 2 }\n', 'flow keys').a), ['constructor', 'toString']);
  for (const [why, source] of refuses) assert.throws(() => readYaml(source, why), Error, why);
  // Only spaces are trimmed: a no-break space stays in the value.
  assert.deepEqual(readYaml('a: [main\u00a0, b]\nc: d\u00a0\ne: f # g\n', 'no-break space'), { a: ['main\u00a0', 'b'], c: 'd\u00a0', e: 'f' });
  // A `#` inside a quoted value, on an item's first key or any other, is not a comment.
  assert.deepEqual(readYaml("a:\n  - b: 'c #1' # d\n    e: 'f #2'\n  - 'g #3'\n  - &h 'i #4'\n", 'quoted #'), { a: [{ b: 'c #1', e: 'f #2' }, 'g #3', 'i #4'] });
  // A whole flow item or value may be single-quoted, with '' for an apostrophe.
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
  // The version a SHA stands for is a comment, so only the text shows it. Every line that
  // mentions `uses:` (outside comments) is one occurrence of it, spelled `uses: <ref> # vN` (or a
  // local `$/` workflow, which has no version): so each occurrence carries its own version, and
  // none can take its ref from an alias, an anchor, a flow mapping or a block scalar.
  for (const [file, source] of Object.entries(texts)) {
    source.split('\n').forEach((line, n) => {
      if (!line.includes('uses:') || /^ *#/.test(line)) return;
      assert.match(line, /^ *(?:- )?uses: (?:\$\/[\w./-]+|[\w.-]+\/[\w./-]+@[0-9a-f]{40} # v\d+(?:\.\d+)*)$/,
        `${file}:${n + 1}: a uses: line must read \`uses: <owner>/<repo>@<sha> # vN\` (or a $/ workflow): ${line.trim()}`);
    });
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

// What a Services leg compiles before its tests is what they run on its OS: a target compiled
// and never run wastes the leg's time, and one run but not compiled first compiles inside its
// test step's timeout.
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
      const cache = job.steps.findIndex(step => step.uses?.startsWith('Swatinem/rust-cache@'));
      assert.ok(cache > job.steps.findIndex(step => step.run === RUST.run), `${name}: the cache is restored after the toolchain is installed`);
      assert.ok(cache < job.steps.findIndex(step => String(step.run).includes(' --no-run ')), `${name}: and before anything compiles`);
    }
  }
});

// rust-cache keys on the CARGO* variables its step sees: the step and every build after it that
// uses what it restored (tests, a debug build, the verifier's) must see the same debug setting, or
// the cache is keyed for a build nothing runs and each build compiles with settings the others
// did not. Clippy emits no debug info, so it is not one of them.
test('every job that restores rust-cache builds its tests and debug binaries with line tables only', () => {
  const builds = /cargo \+1\.93\.1 (?:test|build|nextest) |^verification\/check\.sh/m;
  // The release builds use separate caches of release objects (see the build test).
  const cached = Object.entries(validate.jobs).filter(([name, job]) => !name.startsWith('build-') && job.steps?.some(step => step.uses?.startsWith('Swatinem/rust-cache@')));
  assert.deepEqual(cached.map(([name]) => name).toSorted(),
    ['checks', 'formal-rust', 'oci', 'services-darwin-arm64', 'services-linux-arm64', 'services-linux-x64']);
  for (const [name, job] of cached) {
    const using = job.steps.filter(step => step.uses?.startsWith('Swatinem/rust-cache@') || builds.test(String(step.run ?? '')));
    const [cache] = using;
    assert.equal(cache.uses, CACHE_ACTION.uses, `${name}: restore before compiling`);
    assert.equal(cache.with['shared-key'], 'checks', `${name}: reuse the platform's checks cache`);
    assert.equal(cache.with['save-if'] ?? true, name === 'checks', `${name}: only checks saves debug dependencies`);
    const env = { ...job.env, ...cache.env };
    assert.deepEqual(Object.keys(env).filter(key => key.startsWith('CARGO')), ['CARGO_PROFILE_DEV_DEBUG'], `${name}: same Cargo cache key inputs`);
    assert.ok(using.length > 1, `${name}: builds nothing after the cache`);
    for (const step of using) {
      assert.equal({ ...job.env, ...step.env }.CARGO_PROFILE_DEV_DEBUG, 'line-tables-only', `${name}: ${label(step)}`);
    }
  }
});

test('each services job proves the packaged binary works before installing Rust', () => {
  for (const platform of Object.keys(SERVICES)) {
    const job = validate.jobs[`services-${platform}`];
    const runs = job.steps.map(s => s.run ?? '');
    const index = text => {
      const step = runs.findIndex(run => run.includes(text));
      assert.ok(step >= 0, `${platform} missing ${text}`);
      return step;
    };
    const rust = index(RUST.run);
    assert.ok(index('tests/e2e/clean-machine.sh') < rust);
    assert.ok(index(`${tripwire}/run.sh --network dist-bin/stack`) < rust);
    const installed = index('scripts/ci/service-releases.sh dist-bin/stack');
    assert.ok(installed < index('STACK_TEST_PG_BIN='));
    assert.ok(installed < index('--test worktree_isolation -- --nocapture'));
  }
});

test('Services needs a successful library run and a verified clone on the requested PostgreSQL major', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'stack-pg-ci-'));
  try {
    for (const binary of ['postgres/17.1/bin/postgres', 'valkey/8.1.1/bin/redis-server']) {
      mkdirSync(path.dirname(path.join(dir, binary)), { recursive: true });
      writeFileSync(path.join(dir, binary), '#!/bin/sh\nexit 1\n', { mode: 0o755 });
    }
    const steps = validate.jobs['services-linux-x64'].steps;
    const proof = major => `pgtemplate: PostgreSQL ${major} clone and restart verified`;
    for (const major of [17, 18]) {
      const step = steps.find(s => s.run?.includes(proof(major)));
      const run = (output, code = 0) => {
        const result = spawnSync('/bin/bash', ['-ec', `
          cargo() { echo "$OUTPUT"; return "$CODE"; }
          ${step.run}
        `], {
          env: { ...step.env, PATH: '/usr/bin:/bin', RUNNER_TEMP: dir, STACK_TEST_RELEASES: dir, OUTPUT: output, CODE: String(code) },
          timeout: 10000, killSignal: 'SIGKILL', encoding: 'utf8',
        });
        assert.ifError(result.error);
        return result.status;
      };
      assert.equal(run(proof(major)), 0);
      assert.notEqual(run('test result: ok. 0 passed'), 0);
      assert.notEqual(run(proof(major === 17 ? 18 : 17)), 0);
      assert.notEqual(run(proof(major), 101), 0, 'tee must preserve Cargo failure');
      if (major === 17) assert.notEqual(run(`${proof(major)}\nskipping: no redis-server`), 0);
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
  const checks = validate.jobs.checks;
  assert.deepEqual(legs('checks', checks).map(leg => leg.platform), platforms, 'checks platforms');
  for (const leg of legs('checks', checks)) {
    assert.equal(runner('checks', checks, leg), native[leg.platform].runner, `checks (${leg.platform}): runner`);
  }
  assert.match(MUSL.run, /^sudo timeout -k 10 90 apt-get -qq install -y --no-download musl-tools$/m);

  const builds = Object.keys(validate.jobs).filter(name => name.startsWith('build'));
  assert.deepEqual(builds.toSorted(), platforms.map(p => `build-${p}`).toSorted());
  for (const name of builds) {
    const job = validate.jobs[name];
    const platform = name.slice('build-'.length);
    const [leg, ...more] = legs(name, job);
    assert.equal(more.length, 0, `${name}: one leg`);
    assert.equal(leg.platform, platform, `${name}: its platform`);
    assert.equal(runner(name, job, leg), native[platform].runner, `${name}: runner`);
    const build = job.steps.find(step => step.run === 'cargo +1.93.1 build --locked --release --target "$TARGET"');
    assert.deepEqual(build.env, { MACOSX_DEPLOYMENT_TARGET: '13.0' }, `${name}: build environment`);
    const upload = job.steps.find(step => step.uses?.startsWith('actions/upload-artifact@'));
    assert.equal(interpolate(upload.with.name, { matrix: leg }), `native-${platform}`);
    assert.equal(interpolate(upload.with.path, { matrix: leg }), `artifacts/${platform}/`);
    assert.equal(upload.with['if-no-files-found'], 'error');
    // Dispatches and pushes to main can supply a release. Neither may restore a cache.
    const clean = ran(name, job, leg, 'workflow_dispatch');
    assert.doesNotMatch(JSON.stringify(clean), /actions\/cache|rust-cache|nextest|CARGO_PROFILE/, `${name}: clean dispatch`);
    assert.deepEqual(clean.at(-1), content(upload), `${name}: dispatch ends at upload`);
    assert.deepEqual(ran(name, job, leg, 'push'), [...clean, SEED_CACHE], `${name}: seed only after upload on main`);
    const index = clean.findIndex(step => step.run === build.run);
    assert.ok(index > 0, `${name}: release build`);
    assert.deepEqual(ran(name, job, leg), clean.toSpliced(index, 0, BUILD_CACHE), `${name}: restore only before a PR build`);
  }
  assert.deepEqual(needsOf(validate.jobs.package).toSorted(), builds.toSorted(), 'package waits for every build and nothing else');
});

// The checks job's test run: nextest's ci profile, pinned line by line (comments aside). No
// retries, so a flaky test fails the run; a hung test is terminated well inside the step timeout.
// Tests with a tight deadline run in a limited group, each matched by its name with any module
// prefix, and every name must still be exactly one test, so a rename cannot drop it silently.
test('checks run the tests under nextest\'s ci profile: every failure reported, none retried, a hung test terminated', () => {
  const settings = readFileSync('.config/nextest.toml', 'utf8').split('\n').map(l => l.trim()).filter(l => l && !l.startsWith('#'));
  const early = ['supervisor_failure_preserves_ownership_instead_of_confirming_cleanup',
    'watch_mode_reclaims_an_expired_lease_without_another_up_but_not_a_renewed_one'];
  const overrides = settings.slice(11);
  assert.deepEqual(settings.slice(0, 11), [
    '[profile.ci]',
    'test-threads = 8',
    'fail-fast = false',
    'retries = 0',
    'slow-timeout = { period = "60s", terminate-after = 4 }',
    '[test-groups]',
    'tight-deadline = { max-threads = 4 }',
    '[[profile.ci.overrides]]',
    `filter = 'test(/(^|::)(${early.join('|')})$/)'`,
    'priority = 1',
    '[[profile.ci.overrides]]',
  ]);
  const blocks = ['[[profile.ci.overrides]]', ...overrides].join('\n').split('[[profile.ci.overrides]]\n').slice(1);
  assert.equal(blocks.length, 4);
  const grouped = ["test-group = 'tight-deadline'", 'threads-required = 2'];
  const names = blocks.flatMap(block => {
    const lines = block.trimEnd().split('\n');
    const filter = /^filter = 'test\(\/\(\^\|::\)\(([a-z0-9_|]+)\)\$\/\)'$/.exec(lines[0]);
    assert.ok(filter, `a filter matching whole test names with any module prefix: ${lines[0]}`);
    assert.deepEqual(lines.slice(1), grouped, block);
    return filter[1].split('|');
  });
  assert.equal(new Set(names).size, names.length, 'each test in one override');
  const sources = (dir) => readdirSync(dir, { recursive: true }).filter(f => f.endsWith('.rs')).map(f => readFileSync(path.join(dir, f), 'utf8'));
  const code = [...sources('src'), ...sources('tests')].join('\n');
  // Priority and thread limits are independent. The lease test still needs both.
  assert.ok(names.includes(early[1]), 'the prioritized lease test keeps its thread limit');
  for (const name of new Set([...names, ...early])) {
    const defined = code.match(new RegExp(`#\\[test\\]\\s*(?:#\\[[^\\]]*\\]\\s*)*fn ${name}\\(`, 'g')) ?? [];
    assert.equal(defined.length, 1, `${name}: one #[test] of that name`);
  }
  const run = validate.jobs.checks.steps.filter(step => /^cargo \S+ (test|nextest)\b/m.test(step.run ?? ''));
  assert.deepEqual(run.map(step => step.run), ['cargo +1.93.1 nextest run --locked --all-targets --profile ci --no-tests=fail'], 'one test run, under the ci profile, failing when it runs no test');
  assert.equal(run[0]['timeout-minutes'], 15);
});

test('only Intel Macs finish installing Rust before Node tests, and either failure fails the step', () => {
  const step = validate.jobs.checks.steps.find(step => step.run?.includes('node --test'));
  assert.deepEqual(content(step), PREPARE_CHECKS);
  const files = readdirSync('tests').filter(f => f.endsWith('.test.mjs')).sort().map(f => `tests/${f}`);
  const run = (platform, rust, node) => {
    const target = native[platform].target;
    // Neither stub can call a real installer or start a nested test suite.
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

// Evaluated per leg, so moving a lint between legs cannot drop a target.
test('clippy lints six targets once each: each Linux host and its musl release target, and both macOS targets', () => {
  const host = { 'linux-x64': 'x86_64-unknown-linux-gnu', 'linux-arm64': 'aarch64-unknown-linux-gnu', 'darwin-x64': 'x86_64-apple-darwin', 'darwin-arm64': 'aarch64-apple-darwin' };
  const checks = validate.jobs.checks;
  const lints = legs('checks', checks).flatMap(leg => ran('checks', checks, leg)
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

test('ci.yml and validate.yml are printable ASCII: no look-alike or invisible character in a pinned value', () => {
  for (const file of Object.keys(PINNED)) {
    texts[file].split('\n').forEach((line, n) => {
      const other = line.match(/[^\x20-\x7e]/);
      assert.equal(other, null, `${file}:${n + 1}: U+${other?.[0].codePointAt(0).toString(16).toUpperCase().padStart(4, '0')}, not printable ASCII`);
    });
  }
});

test('ci.yml and validate.yml are pinned in full: every key at workflow, job and step level, and its value', () => {
  assert.deepEqual(Object.keys(PINNED).sort(), ['ci.yml', 'validate.yml']);
  for (const [file, expected] of Object.entries(PINNED)) {
    const { jobs, ...workflow } = workflows[file];
    const { jobs: expectedJobs, ...expectedWorkflow } = expected;
    // At workflow level: no env, defaults, run-name or anything else the table does not name.
    pin(workflow, expectedWorkflow, `${file}: the workflow`);
    assert.deepEqual(Object.keys(jobs).sort(), Object.keys(expectedJobs).sort(), `${file}: its jobs`);
    for (const [name, job] of Object.entries(jobs)) {
      const { steps, ...fields } = job;
      const { steps: expectedSteps, ...expectedFields } = expectedJobs[name];
      // Every job-level key: runs-on, needs, timeout-minutes, strategy, env, defaults,
      // permissions, if, continue-on-error, concurrency, outputs, uses, name, and any other.
      pin(fields, expectedFields, `${file}: job ${name}`);
      if (expectedSteps === undefined) { assert.equal(steps, undefined, `${file}: job ${name}: steps`); continue; }
      assert.ok(Array.isArray(steps), `${file}: job ${name}: steps`);
      assert.equal(steps.length, expectedSteps.length, `${file}: job ${name}: ${steps.length} steps, expected ${expectedSteps.length}: ${steps.map(label).join(', ')}`);
      steps.forEach((step, i) => pin(content(step), expectedSteps[i], `${file}: job ${name}: step ${i + 1} (${label(step)})`));
    }
  }
});

// Step names and ids are the only things left unpinned, so the test constrains what they can do.
test('step ids are well formed and unique, step names read only the matrix, and every steps.<id> an expression reads exists', () => {
  // The expressions of a value, recursively: the `${{ }}` parts of strings, and an `if:` written
  // without `${{ }}` as a whole.
  const expressions = (value, key) => {
    if (typeof value === 'string') {
      const parts = segments(value).filter(p => p.expression !== undefined).map(p => p.expression);
      return parts.length || key !== 'if' ? parts : [value];
    }
    if (value && typeof value === 'object') return Object.entries(value).flatMap(([k, v]) => expressions(v, Array.isArray(value) ? key : k));
    return [];
  };
  for (const file of Object.keys(PINNED)) {
    for (const [name, job] of Object.entries(workflows[file].jobs)) {
      const steps = job.steps ?? [];
      const ids = steps.filter(step => 'id' in step).map(step => step.id);
      for (const id of ids) {
        assert.equal(typeof id, 'string', `${file}: job ${name}: step id ${JSON.stringify(id)} is not a string`);
        assert.ok(/^[A-Za-z_][A-Za-z0-9_-]*$/.test(id) && !id.startsWith('__') && id.length <= 99,
          `${file}: job ${name}: step id ${JSON.stringify(id)} (an id matches [A-Za-z_][A-Za-z0-9_-]*, does not start with __ and has at most 99 characters)`);
      }
      const folded = ids.map(id => id.toLowerCase());
      assert.equal(new Set(folded).size, folded.length, `${file}: job ${name}: step ids ${ids.join(', ')} are not unique ignoring case`);
      // A display name may interpolate only a key every matrix leg of its job defines.
      for (const step of steps.filter(step => 'name' in step)) {
        assert.equal(typeof step.name, 'string', `${file}: job ${name}: step name ${JSON.stringify(step.name)}`);
        for (const { expression } of segments(step.name).filter(p => p.expression !== undefined)) {
          const key = expression.match(/^ matrix\.([A-Za-z_][\w-]*) $/)?.[1];
          assert.ok(key !== undefined && legs(name, job).every(leg => Object.hasOwn(leg, key)),
            `${file}: job ${name}: step name ${step.name} interpolates \${{${expression}}}; a step name may read only \${{ matrix.<key> }} for a key of every leg`);
        }
      }
      // steps.<id> references, read only from expressions in pinned fields (never names or ids).
      const { steps: _, ...fields } = job;
      // Context names and ids compare ignoring case, as GitHub's do; bracket access is not read.
      const all = [...expressions(fields), ...steps.flatMap(step => expressions(content(step)))];
      for (const e of all) assert.doesNotMatch(e, /\bsteps\s*\[/i, `${file}: job ${name}: bracket access in \${{${e}}} is not supported: write steps.<id>`);
      const read = all.flatMap(tokenize).filter(t => /^steps\./i.test(t.name ?? '')).map(t => t.name.split('.')[1]);
      for (const id of read) assert.ok(folded.includes(id.toLowerCase()), `${file}: job ${name}: reads steps.${id}, but no step has id ${id}`);
    }
  }
  assert.deepEqual(validate.jobs.verdict.steps.map(step => step.id), ['verdict'], 'the verdict job\'s outputs read its step verdict');
});

test('every validation job\'s environment, evaluated per matrix leg (beside its pinned raw text)', () => {
  for (const [name, job] of Object.entries(validate.jobs)) {
    const expected = JOB_ENV[name.replace(/^build-.*$/, 'build')];
    for (const leg of legs(name, job)) {
      if (!expected) { assert.equal(job.env, undefined, `${name}: an environment`); continue; }
      assert.ok(job.env && typeof job.env === 'object', `${name}: env`);
      const env = Object.fromEntries(Object.entries(job.env).map(([k, v]) => [k, interpolate(v, { matrix: leg, github: { workspace: WORKSPACE } })]));
      assert.deepEqual(env, expected(leg), `${name} (${JSON.stringify(leg)}): environment`);
    }
  }
});

// Compared by content, so renaming a step fails nothing here either.
test('every matrix leg runs exactly its job\'s steps: on macOS, all but the Linux-only ones; platform-only ones on their platforms', () => {
  for (const file of Object.keys(PINNED)) {
    for (const [name, job] of Object.entries(workflows[file].jobs)) {
      if (job.uses !== undefined) continue;
      const steps = PINNED[file].jobs[name]?.steps;
      assert.ok(steps, `${file}: job ${name} is not pinned`);
      for (const leg of legs(name, job)) {
        const os = osOf(runner(name, job, leg));
        assert.deepEqual(ran(name, job, leg), steps.filter(step => step !== SEED_CACHE && (os === 'Linux' || !LINUX_ONLY.includes(step)) && (PLATFORM_ONLY.get(step)?.includes(leg.platform) ?? true)),
          `${file}: job ${name} (${JSON.stringify(leg)}, ${os}): the steps that run`);
      }
    }
  }
});

// No install waits for Services. The macOS installs run one after the other, so that they keep
// the macOS bound below without it: darwin-arm64's runs whatever darwin-x64's result.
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
  // Each runs the same steps: package's tarball, installed and smoked.
  for (const name of installs) assert.deepEqual(job(name).steps.map(content), STEPS.install, `${name}: steps`);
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
    { checks: 2, 'build-darwin-x64': 1, 'build-darwin-arm64': 1, 'services-darwin-arm64': 1, 'install-darwin-x64': 1, 'install-darwin-arm64': 1 });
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
  assert.deepEqual(needsOf(verdict).toSorted(), Object.keys(validate.jobs).filter(name => name !== 'verdict').sort(), 'the verdict waits for every job');
  assert.equal(condition(verdict.if, { $status: { failed: true } }), true, 'the verdict runs after a failure');
  assert.equal(condition(verdict.if, { $status: { cancelled: true } }), false, 'a cancelled run reports nothing');
  assert.equal(verdict.steps.length, 1);
  const [step] = verdict.steps;
  assert.ok(!('if' in step) && !('shell' in step), 'the verdict step always runs, in the default shell');
  assert.deepEqual(step.env, { NEEDS: '${{ toJSON(needs) }}' });
  assert.deepEqual(verdict.outputs, { verdict: `\${{ steps.${step.id}.outputs.verdict }}` });
  assert.equal(validate.on.workflow_call.outputs.verdict.value, '${{ jobs.verdict.outputs.verdict }}');

  // Jobs may be conditional only on the results of those they need, never on the event; steps
  // only on the runner and the matrix (the real differences between platforms) or on status,
  // with the one exception below.
  const conditional = Object.fromEntries(Object.entries(validate.jobs).filter(([, job]) => 'if' in job).map(([name, job]) => [name, job.if]));
  assert.deepEqual(conditional, {
    'install-darwin-arm64': "${{ !cancelled() && needs.package.result == 'success' }}",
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
    // Only the two cache steps in each release build read the event, as modeled by ran().
    for (const step of job.steps) {
      if (!('if' in step)) continue;
      const cache = name.startsWith('build-') && step.uses === CACHE_ACTION.uses && [BUILD_CACHE.if, SEED_CACHE.if].includes(step.if);
      allowed(step.if, ['matrix'], `${name}: ${label(step)}`, cache ? ['runner.os', 'github.event_name'] : ['runner.os']);
    }
  }

  const ci = workflows['ci.yml'];
  // Every pull request, every main push and any dispatch: no filter may drop a run.
  assert.deepEqual(ci.on, { push: { branches: ['main'] }, pull_request: null, workflow_dispatch: null });
  assert.deepEqual(Object.keys(ci.jobs).toSorted(), ['required', 'validate'], 'every job of the run lives in validate.yml, which the verdict covers');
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
    ['all succeeded', results({ lint: 'success', checks: 'success', 'install-linux': 'success' }), true],
    ['one skipped', results({ lint: 'success', checks: 'skipped', 'install-linux': 'success' }), false],
    ['one failed', results({ lint: 'success', checks: 'failure', 'install-linux': 'success' }), false],
    ['one cancelled', results({ lint: 'success', checks: 'cancelled', 'install-linux': 'success' }), false],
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
  const { formal, 'formal-rust': rust } = validate.jobs;
  // The models: one leg per skill, checking no Rust test.
  assert.deepEqual(legs('formal', formal).map(leg => leg.skill).sort(), onDisk);
  assert.equal(formal.env.VERIFY_SKIP_RUST, '1');
  assert.ok(!('VERIFY_SKIP_MODELS' in formal.env), 'the model legs check their models');
  assert.deepEqual(formal.steps.filter(step => /verification\/check\.sh/.test(step.run ?? '')).map(step => step.run), ['verification/check.sh "$SKILL"']);
  // The Rust regressions: every skill the verifier knows (check.sh with no skill runs its list,
  // `known`, and fails unless each runs its own), with psql required, in one job.
  assert.equal(rust.strategy, undefined, 'one job, one build');
  assert.deepEqual(rust.steps.filter(step => /verification\/check\.sh/.test(step.run ?? '')).map(step => step.run), ['verification/check.sh']);
  assert.equal(rust.env.VERIFY_SKIP_MODELS, '1');
  assert.ok(!('VERIFY_SKIP_RUST' in rust.env), 'the Rust job runs the Rust tests');
  assert.equal(rust.env.STACK_REQUIRE_PSQL, '1');
  for (const skill of onDisk) {
    const list = readFileSync(`${skillRoot}/verify-stack-${skill}/rust-tests.txt`, 'utf8').split('\n').filter(l => l && !l.startsWith('#'));
    assert.ok(list.length > 0, `${skill}: its Rust list names no test`);
  }
  // The build lands where rust-cache restores to (target/, the workspace default).
  assert.equal(interpolate(rust.env.VERIFY_TARGET_DIR, { github: { workspace: '/w' } }), '/w/target');
});
