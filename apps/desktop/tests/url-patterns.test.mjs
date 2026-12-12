import test from 'node:test';
import assert from 'node:assert/strict';
import { expandPattern, expandUrlPatterns, MAX_PATTERN_LINKS } from '../src/lib/url-patterns.ts';

test('numeric ranges expand inclusively', () => {
  assert.deepEqual(expandPattern('https://x.test/img[1-3].jpg'), [
    'https://x.test/img1.jpg', 'https://x.test/img2.jpg', 'https://x.test/img3.jpg',
  ]);
});

test('zero padding follows the first number', () => {
  const links = expandPattern('https://x.test/f[008-011].bin');
  assert.deepEqual(links, ['https://x.test/f008.bin', 'https://x.test/f009.bin', 'https://x.test/f010.bin', 'https://x.test/f011.bin']);
});

test('steps and letters expand, and several ranges combine', () => {
  assert.deepEqual(expandPattern('https://x.test/p[0-20:10]'), ['https://x.test/p0', 'https://x.test/p10', 'https://x.test/p20']);
  assert.deepEqual(expandPattern('https://x.test/[a-b]/[1-2]'), [
    'https://x.test/a/1', 'https://x.test/a/2', 'https://x.test/b/1', 'https://x.test/b/2',
  ]);
});

test('non-range brackets and invalid ranges stay unchanged', () => {
  assert.deepEqual(expandPattern('http://[::1]:8080/file.zip'), ['http://[::1]:8080/file.zip']);
  assert.deepEqual(expandPattern('https://x.test/[9-1].bin'), ['https://x.test/[9-1].bin']);
  assert.deepEqual(expandPattern('https://x.test/[a-Z].bin'), ['https://x.test/[a-Z].bin']);
});

test('expansion is bounded', () => {
  assert.equal(expandPattern('https://x.test/[0-999999]').length, MAX_PATTERN_LINKS);
  assert.equal(expandPattern('https://x.test/[0-999]/[0-999]').length, MAX_PATTERN_LINKS);
});

test('free text keeps non-link words and expands each link', () => {
  assert.equal(
    expandUrlPatterns('see https://x.test/[1-2].zip and https://y.test/a.zip'),
    'see https://x.test/1.zip\nhttps://x.test/2.zip and https://y.test/a.zip',
  );
});
