import test from 'node:test';
import assert from 'node:assert/strict';
import { forEachLink } from '../src/lib/link-probing.ts';

const tick = () => new Promise(resolve => setImmediate(resolve));

test('links are checked in parallel with a limit per server', async () => {
  const urls = Array.from({ length: 20 }, (_, i) => `https://a.example/${i}`)
    .concat(Array.from({ length: 10 }, (_, i) => `https://b.example/${i}`));
  const active = new Map();
  const visited = [];
  let peak = 0;
  let peakPerHost = 0;
  await forEachLink(urls, async url => {
    const { host } = new URL(url);
    active.set(host, (active.get(host) ?? 0) + 1);
    peakPerHost = Math.max(peakPerHost, active.get(host));
    peak = Math.max(peak, [...active.values()].reduce((sum, n) => sum + n, 0));
    await tick();
    active.set(host, active.get(host) - 1);
    visited.push(url);
  }, () => false);
  assert.deepEqual([...visited].sort(), [...urls].sort());
  assert.equal(peakPerHost, 3);
  assert.equal(peak, 6);
});

test('a server that never answers does not hold up the others', async () => {
  const urls = ['https://dead.example/1', 'https://dead.example/2', 'https://dead.example/3', 'https://dead.example/4',
    'https://ok.example/1', 'https://ok.example/2'];
  const done = [];
  void forEachLink(urls, url => url.includes('dead') ? new Promise(() => {}) : tick().then(() => { done.push(url); }), () => false);
  for (let i = 0; i < 10; i++) await tick();
  assert.equal(done.length, 2);
});

test('closing the dialog stops further checks', async () => {
  let stopped = false;
  let visits = 0;
  await forEachLink(Array.from({ length: 50 }, (_, i) => `https://h${i}.example/`), async () => {
    visits += 1;
    await tick();
    stopped = true;
  }, () => stopped);
  assert.equal(visits, 6);
});
