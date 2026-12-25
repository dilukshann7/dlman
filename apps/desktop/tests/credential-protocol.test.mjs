import test from 'node:test';
import assert from 'node:assert/strict';
import { appliesTo, protocolOf } from '../src/lib/credential-protocol.ts';

test('a login is saved for the protocol of the site that asked', () => {
  assert.equal(protocolOf('http://nas.local/file'), 'http');
  assert.equal(protocolOf('HTTP://nas.local/file'), 'http');
  assert.equal(protocolOf('https://example.com/file'), 'https');
});

test('only a login the site has rejected is replaced', () => {
  assert.equal(appliesTo({ protocol: 'https' }, 'https://example.com/file'), true);
  assert.equal(appliesTo({ protocol: 'any' }, 'https://example.com/file'), true);
  assert.equal(appliesTo({ protocol: 'http' }, 'http://nas.local/file'), true);
  // These were not sent there.
  assert.equal(appliesTo({ protocol: 'https' }, 'http://nas.local/file'), false);
  assert.equal(appliesTo({ protocol: 'any' }, 'http://nas.local/file'), false);
  assert.equal(appliesTo({ protocol: 'http' }, 'https://example.com/file'), false);
});
