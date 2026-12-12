import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, copyFileSync, rmSync, readFileSync, symlinkSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';

const script = path.resolve('scripts/package.mjs');
const dir = mkdtempSync(path.join(tmpdir(), 'stack-package-test-'));
const platforms = ['linux-x64', 'linux-arm64', 'darwin-x64', 'darwin-arm64'];
const fixture = { cwd: dir, env: { HOME: dir, PATH: process.env.PATH }, encoding: 'utf8' };
const git = (...args) => execFileSync('git', args, fixture);
const run = env => spawnSync(process.execPath, [script], { ...fixture, env: { ...fixture.env, ...env } });
try {
  mkdirSync(path.join(dir, 'npm'));
  copyFileSync('npm/package.json', path.join(dir, 'npm/package.json'));
  copyFileSync('Cargo.toml', path.join(dir, 'Cargo.toml'));
  copyFileSync('README.md', path.join(dir, 'README.md'));
  git('init', '-q');
  git('-c', 'user.name=Test', '-c', 'user.email=test@example.com', 'commit', '--allow-empty', '-qm', 'fixture');
  const commit = git('rev-parse', 'HEAD').trim();
  const version = JSON.parse(readFileSync('npm/package.json')).version;
  for (const platform of platforms) {
    const target = path.join(dir, 'artifacts', platform);
    mkdirSync(target, { recursive: true });
    const bytes = Buffer.from(`test fixture for ${platform}`);
    writeFileSync(path.join(target, 'stack'), bytes);
    writeFileSync(path.join(target, 'build-info.json'), JSON.stringify({ platform, commit, version, sha256: createHash('sha256').update(bytes).digest('hex') }));
  }
  await test('assembly rejects release tags with a different version', () => {
    const result = run({ RELEASE_TAG: 'v99.0.0' });
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /must match/);
  });
  await test('assembly requires all four native artifacts', () => {
    const info = path.join(dir, 'artifacts', 'linux-x64', 'build-info.json');
    const original = readFileSync(info);
    rmSync(info);
    assert.notEqual(run({ RELEASE_TAG: '' }).status, 0);
    writeFileSync(info, original);
  });
  await test('assembly rejects mixed-commit artifacts', () => {
    const info = path.join(dir, 'artifacts', 'linux-x64', 'build-info.json');
    const original = readFileSync(info);
    writeFileSync(info, JSON.stringify({ ...JSON.parse(original), commit: 'wrong' }));
    assert.match(run({ RELEASE_TAG: '' }).stderr, /identity mismatch/);
    writeFileSync(info, original);
  });
  await test('assembly rejects corrupted binaries', () => {
    const binary = path.join(dir, 'artifacts', 'darwin-arm64', 'stack');
    const original = readFileSync(binary);
    writeFileSync(binary, 'corrupted');
    assert.match(run({ RELEASE_TAG: '' }).stderr, /checksum mismatch/);
    writeFileSync(binary, original);
  });
  await test('assembly includes the complete checked platform set', () => {
    const result = run({ RELEASE_TAG: `v${version}` });
    assert.equal(result.status, 0, result.stderr);
    const info = JSON.parse(readFileSync(path.join(dir, 'npm', 'build-info.json')));
    assert.deepEqual(Object.keys(info.hashes), platforms);
    assert.equal(info.commit, commit);
  });
  const platform = `${process.platform}-${process.arch}`;
  const binary = path.join(dir, 'npm/binaries', platform, 'stack');
  const bin = path.join(dir, 'npm/bin');
  mkdirSync(bin);
  const install = path.join(bin, 'install-native.cjs');
  copyFileSync('npm/bin/install-native.cjs', install);
  await test('direct installation verifies the packaged bytes and never overwrites a destination', () => {
    const dest = path.join(dir, 'local bin', 'stack');
    const run = () => spawnSync(process.execPath, [install, dest], fixture);
    const bytes = readFileSync(binary);
    writeFileSync(binary, 'corrupt');
    assert.match(run().stderr, /checksum mismatch/);
    assert.equal(existsSync(dest), false);
    writeFileSync(binary, bytes);
    assert.equal(run().status, 0);
    assert.deepEqual(readFileSync(dest), bytes);
    writeFileSync(dest, 'keep');
    assert.match(run().stderr, /already exists/);
    assert.equal(readFileSync(dest, 'utf8'), 'keep');
    rmSync(dest);
    const missing = path.join(dir, 'missing');
    symlinkSync(missing, dest);
    assert.match(run().stderr, /already exists/);
    assert.equal(existsSync(missing), false);
  });
  await test('the npm launcher execs the native process through symlinks without Node on PATH', () => {
    copyFileSync('npm/bin/stack', path.join(bin, 'stack'));
    const link = path.join(dir, 'stack with spaces');
    symlinkSync('npm/bin/stack', link);
    const alias = path.join(dir, 'another link');
    symlinkSync(link, alias);
    const launch = (...args) => spawnSync(alias, args, { ...fixture, env: { PATH: dir } });
    writeFileSync(binary, '#!/bin/sh\nprintf "%s\\n" "$$" "$@"\nexit 19\n');
    const args = ['--', 'two words', '', '*', '$(false)'];
    const result = launch(...args);
    assert.equal(result.status, 19, result.stderr);
    assert.deepEqual(result.stdout.split('\n'), [String(result.pid), ...args, '']);
    writeFileSync(binary, '#!/bin/sh\nkill -TERM "$$"\n');
    assert.equal(launch().signal, 'SIGTERM');
    rmSync(binary);
    assert.match(launch().stderr, /missing executable/);
  });
} finally { rmSync(dir, { recursive: true, force: true }); }
