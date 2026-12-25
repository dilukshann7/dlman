import test from 'node:test';
import assert from 'node:assert/strict';
import { useSources } from './source-hooks.mjs';

useSources();
const { getCookiesForUrl } = await import('../src/lib/session-cookies.ts');

function jar(t, getAll) {
  const old = globalThis.browser;
  t.after(() => { globalThis.browser = old; });
  const queries = [];
  globalThis.browser = { cookies: { getAll: async (query) => { queries.push(query); return getAll(query); } } };
  return queries;
}
const cookie = (name, value, more = {}) => ({ name, value, domain: 'files.test', path: '/', ...more });

test('cookies partitioned for the linking site accompany the ordinary ones', async t => {
  const partitionKey = { topLevelSite: 'https://example.co.uk' };
  const queries = jar(t, (query) => query.partitionKey?.topLevelSite === partitionKey.topLevelSite
    ? [cookie('session', 'here', { partitionKey }), cookie('plain', '1')]
    : query.partitionKey ? [] : [cookie('plain', '1'), cookie('session', 'elsewhere')]);
  // The browser would send both cookies of that name, but none twice.
  assert.equal(await getCookiesForUrl('https://files.test/a.zip', { referrer: 'https://www.example.co.uk/page' }),
    'plain=1; session=elsewhere; session=here');
  assert.deepEqual(queries.map((query) => query.partitionKey?.topLevelSite),
    [undefined, 'https://files.test', 'https://www.example.co.uk', 'https://example.co.uk', 'https://co.uk']);
  // Never every partition at once: those belong to other sites.
  assert.ok(queries.every((query) => !query.partitionKey || query.partitionKey.topLevelSite));
});

test('an address opened on its own has the cookies partitioned for its own site', async t => {
  // Bot checks set their clearance as a partitioned cookie. A typed address and
  // a link without a referrer need it, too.
  const partitionKey = { topLevelSite: 'https://files.test' };
  jar(t, (query) => query.partitionKey?.topLevelSite === partitionKey.topLevelSite
    ? [cookie('clearance', 'passed', { partitionKey }), cookie('plain', '1')] : query.partitionKey ? [] : [cookie('plain', '1')]);
  for (const referrer of [undefined, '', 'https://search.test/']) {
    assert.equal(await getCookiesForUrl('https://dl.files.test/a.zip', { referrer }), 'plain=1; clearance=passed');
  }
});

test('browsers without partitioned cookies keep the ordinary ones', async t => {
  jar(t, (query) => { if (query.partitionKey) throw new Error('Unexpected property'); return [cookie('a', '1')]; });
  assert.equal(await getCookiesForUrl('https://files.test/a.zip', { referrer: 'https://source.test/' }), 'a=1');
  assert.equal(await getCookiesForUrl('https://files.test/a.zip'), 'a=1');
});

test('container, private and YouTube sessions are not confused with the default one', async t => {
  const queries = jar(t, () => [cookie('a', '1')]);
  await getCookiesForUrl('https://files.test/a.zip', { storeId: 'firefox-container-1', referrer: 'http://192.168.1.5/list' });
  assert.deepEqual(queries, [
    { url: 'https://files.test/a.zip', storeId: 'firefox-container-1' },
    { url: 'https://files.test/a.zip', storeId: 'firefox-container-1', partitionKey: { topLevelSite: 'https://files.test' } },
    { url: 'https://files.test/a.zip', storeId: 'firefox-container-1', partitionKey: { topLevelSite: 'http://192.168.1.5' } },
  ]);
  queries.length = 0;
  assert.equal(await getCookiesForUrl('https://files.test/a.zip', { incognito: true }), undefined);
  assert.equal(await getCookiesForUrl('https://www.youtube.com/watch?v=dQw4w9WgXcQ'), undefined);
  assert.deepEqual(queries, []);
});

test('an unreadable cookie store does not stop the download', async t => {
  jar(t, () => { throw new Error('denied'); });
  assert.equal(await getCookiesForUrl('https://files.test/a.zip', { referrer: 'https://source.test/' }), undefined);
});
