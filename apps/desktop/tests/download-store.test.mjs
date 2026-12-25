import test from 'node:test';
import assert from 'node:assert/strict';

const stored = new Map();
let writes = 0;
globalThis.localStorage = {
  getItem: key => stored.get(key) ?? null,
  setItem: (key, value) => { writes += 1; stored.set(key, value); },
  removeItem: key => stored.delete(key),
};

let serial = 0;
async function fixture(rows = []) {
  const module = await import(`../src/stores/downloads.ts?case=${serial++}`);
  const store = module.useDownloadStore;
  store.setState({ downloads: new Map(rows.map(row => [row.id, row])) });
  return { ...module, store, get: id => store.getState().downloads.get(id) };
}
function row(id, fields = {}) {
  return {
    id, url: `https://example.com/${id}`, filename: id, destination: 'D:/x', size: 1000, downloaded: 0,
    status: 'downloading', segments: [], queue_id: 'q', category_id: null, error: null, speed_limit: null,
    created_at: '2026-01-01T00:00:00Z', completed_at: null, retry_count: 0, ...fields,
  };
}
function deferred() {
  let resolve, reject;
  const promise = new Promise((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}

test('a burst of progress events becomes one store update and no storage write', async () => {
  const segments = [{ index: 0, start: 0, end: 999, downloaded: 0, complete: false }];
  const { store, get } = await fixture([row('a', { segments }), row('b')]);
  const untouched = get('b');
  let updates = 0;
  store.subscribe(() => { updates += 1; });
  writes = 0;
  for (let step = 1; step <= 100; step++) {
    store.getState().updateProgress('a', step, 1000, 50, 9);
    store.getState().updateSegmentProgress('a', 0, step);
  }
  assert.equal(updates, 0);
  await new Promise(resolve => setTimeout(resolve, 400));
  assert.equal(updates, 1);
  assert.equal(writes, 0);
  assert.equal(get('a').downloaded, 100);
  assert.equal(get('a').speed, 50);
  assert.equal(get('a').segments[0].downloaded, 100);
  assert.equal(get('b'), untouched, 'other rows keep their identity, so they do not render');
});

test('a status change applies at once, after the progress reported before it', async () => {
  const { store, get } = await fixture([row('a')]);
  store.getState().updateProgress('a', 400, 1000, 50, 9);
  store.getState().updateStatus('a', 'paused', null);
  assert.equal(get('a').status, 'paused');
  assert.equal(get('a').downloaded, 400);
  assert.equal(get('a').speed, 0);
  store.getState().flushProgress();
  assert.equal(get('a').speed, 0);
});

test('late progress does not undo a finished download or show a speed after a pause', async () => {
  const { store, get } = await fixture([row('done', { status: 'completed', downloaded: 1000 }), row('idle', { status: 'paused' })]);
  store.getState().updateProgress('done', 700, 1000, 50, 9);
  store.getState().updateProgress('idle', 300, 1000, 50, 9);
  store.getState().flushProgress();
  assert.equal(get('done').downloaded, 1000);
  assert.equal(get('idle').downloaded, 300);
  assert.equal(get('idle').speed, undefined);
});

test('progress of a removed download does not bring it back', async () => {
  const { store, get } = await fixture([row('a')]);
  store.getState().setSelected(['a']);
  store.getState().updateProgress('a', 400, 1000, 50, 9);
  store.getState().removeDownload('a');
  store.getState().flushProgress();
  assert.equal(get('a'), undefined);
  assert.equal(store.getState().selectedIds.size, 0);
});

test('only the view options are stored, and an old stored list is dropped', async () => {
  stored.set('dlman-downloads', JSON.stringify({
    state: { downloads: [['old', row('old', { cookies: 'session=secret' })]], filter: 'failed', sortBy: 'name', sortOrder: 'asc' },
    version: 0,
  }));
  const module = await import(`../src/stores/downloads.ts?case=${serial++}`);
  const state = module.useDownloadStore.getState();
  assert.equal(state.downloads.size, 0);
  assert.deepEqual([state.filter, state.sortBy, state.sortOrder], ['failed', 'name', 'asc']);
  assert.ok(!stored.get('dlman-downloads').includes('secret'));
  state.addDownload(row('new', { cookies: 'session=secret' }));
  state.setFilter('all');
  const saved = JSON.parse(stored.get('dlman-downloads'));
  assert.deepEqual(saved.state, { filter: 'all', sortBy: 'name', sortOrder: 'asc' });
  stored.clear();
});

test('a full browser storage does not break store updates', async t => {
  const { store } = await fixture();
  t.mock.method(console, 'warn', () => {});
  t.mock.method(globalThis.localStorage, 'setItem', () => { throw new Error('QuotaExceededError'); });
  store.getState().setFilter('paused');
  assert.equal(store.getState().filter, 'paused');
});

test('the backend list replaces stale rows but keeps live figures and rows still being added', async () => {
  const { store, get } = await fixture([
    row('running', { downloaded: 600, speed: 70, eta: 5 }),
    row('interrupted', { speed: 12_000_000, eta: 180 }),
    row('gone'),
    row('adding', { status: 'pending', retry_count: undefined }),
  ]);
  store.getState().setSelected(['gone', 'running']);
  await store.getState().reconcile(async () => [
    row('running', { downloaded: 500 }),
    row('interrupted', { status: 'paused' }),
  ]);
  assert.equal(get('running').downloaded, 600);
  assert.equal(get('running').speed, 70);
  assert.equal(get('interrupted').status, 'paused');
  assert.equal(get('interrupted').speed, undefined);
  assert.equal(get('gone'), undefined);
  assert.ok(get('adding'));
  assert.deepEqual([...store.getState().selectedIds], ['running']);
  assert.equal(store.getState().loaded, true);
});

test('changes during the read win over its older result', async () => {
  const { store, get } = await fixture([row('a'), row('b')]);
  const read = deferred();
  const syncing = store.getState().reconcile(() => read.promise);
  store.getState().updateProgress('a', 1000, 1000, 50, 0);
  store.getState().updateStatus('a', 'completed', null);
  store.getState().removeDownload('b');
  store.getState().addDownload(row('c', { status: 'queued' }));
  read.resolve([row('a'), row('b')]);
  await syncing;
  assert.equal(get('a').status, 'completed');
  assert.equal(get('a').downloaded, 1000);
  assert.equal(get('b'), undefined);
  assert.equal(get('c').status, 'queued');
});

test('a failed read leaves the list alone', async () => {
  const { store, get } = await fixture([row('a')]);
  await assert.rejects(store.getState().reconcile(async () => { throw new Error('database locked'); }), /locked/);
  assert.ok(get('a'));
});

test('visible rows respect the filter, search, queue and category, newest first', async () => {
  const { store, selectVisibleDownloads } = await fixture([
    row('old', { status: 'completed', created_at: '2026-01-01T00:00:00Z' }),
    row('new', { status: 'completed', created_at: '2026-02-01T00:00:00Z' }),
    row('elsewhere', { status: 'completed', queue_id: 'other' }),
    row('running'),
  ]);
  store.setState({ filter: 'completed' });
  const ids = (queue, category) => selectVisibleDownloads(store.getState(), queue, category).map(d => d.id);
  assert.deepEqual(ids('q', null), ['new', 'old']);
  assert.equal(ids(null, null).length, 3);
  assert.deepEqual(ids(null, 'videos'), []);
  store.setState({ searchQuery: 'OLD' });
  assert.deepEqual(ids(null, null), ['old']);
});

test('moving a download clears its own speed limit', async () => {
  const { store, get } = await fixture([row('a', { speed_limit: 1024 })]);
  store.getState().moveToQueue(['a', 'missing'], 'night');
  assert.equal(get('a').queue_id, 'night');
  assert.equal(get('a').speed_limit, null);
});
