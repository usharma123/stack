#!/usr/bin/env node
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const { createHash } = require('node:crypto');

function install(destination) {
  const platform = `${process.platform}-${process.arch}`;
  const info = require('../build-info.json');
  if (info.version !== require('../package.json').version || !info.hashes[platform]) {
    throw new Error(`missing or incompatible build information for ${platform}`);
  }
  const bytes = fs.readFileSync(path.join(__dirname, '..', 'binaries', platform, 'stack'));
  if (createHash('sha256').update(bytes).digest('hex') !== info.hashes[platform]) {
    throw new Error(`binary checksum mismatch for ${platform}`);
  }
  // Publish the checked bytes atomically. Never replace another install or follow a link.
  const dir = path.dirname(destination);
  fs.mkdirSync(dir, { recursive: true });
  const stage = fs.mkdtempSync(path.join(dir, '.stack-'));
  try {
    const file = path.join(stage, 'stack');
    fs.writeFileSync(file, bytes, { flag: 'wx', mode: 0o755 });
    fs.linkSync(file, destination);
  } finally {
    fs.rmSync(stage, { recursive: true, force: true });
  }
  console.log(`Installed stack ${info.version} (${platform}) at ${destination}`);
}

try {
  if (process.argv.length !== 3 || !process.argv[2] || process.argv[2].startsWith('-')) {
    throw new Error('usage: stack-install-native <destination-file>');
  }
  install(path.resolve(process.argv[2]));
} catch (error) {
  console.error(`stack-install-native: ${error.code === 'EEXIST' ? 'destination already exists' : error.message}`);
  process.exitCode = 1;
}
