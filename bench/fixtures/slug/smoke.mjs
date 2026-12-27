import assert from 'node:assert/strict';
import { slug } from './slug.mjs';
assert.equal(slug('hello world'), 'hello-world');
console.log('smoke ok');
