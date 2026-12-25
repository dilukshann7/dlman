import test, { beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { memoryStorage, mockModules } from './helpers.mjs';

globalThis.window = { __TAURI_INTERNALS__: {} };
globalThis.localStorage = memoryStorage();
const native = globalThis.__dlmanSync = {};
mockModules({
  '@tauri-apps/api/core': 'export const invoke = command => globalThis.__dlmanSync.invoke(command);',
  '@tauri-apps/api/event': 'export const listen = (...args) => globalThis.__dlmanSync.listen(...args);',
});
const sync = await import('../src/lib/backend-sync.ts');
const { useDownloadStore } = await import('../src/stores/downloads.ts');
const { useQueueStore, DEFAULT_QUEUE_ID } = await import('../src/stores/queues.ts');

const queue = (id, created_at) => ({ id, name: id, created_at });
const row = (id, status) => ({ id, status, segments: [], retry_count: 0, created_at: '2026-01-01T00:00:00Z' });
const settle = async () => { for (let i = 0; i < 20; i++) await new Promise(resolve => setImmediate(resolve)); };

beforeEach(t => {
  t.mock?.method(console, 'error', () => {});
  t.mock?.method(console, 'warn', () => {});
  const calls = [];
  Object.assign(native, {
    calls,
    queues: [queue('night', '2026-02-01T00:00:00Z'), queue('day', '2026-01-01T00:00:00Z'), queue(DEFAULT_QUEUE_ID, '2026-03-01T00:00:00Z')],
    downloads: [row('saved', 'paused')],
    invoke: async command => {
      calls.push(command);
      return command === 'get_queues' ? native.queues : native.downloads;
    },
    listen: async (event, handler) => {
      calls.push('listen');
      native.lost = handler;
      return () => { native.lost = null; };
    },
  });
  useDownloadStore.setState({ downloads: new Map([['stale', row('stale', 'downloading')]]), loaded: false });
  useQueueStore.setState({
    queues: new Map([[DEFAULT_QUEUE_ID, queue(DEFAULT_QUEUE_ID, '')], ['deleted', queue('deleted', '')]]),
    selectedQueueId: 'deleted',
  });
});

test('startup replaces the lists with those of the backend, listening first', async () => {
  const stop = sync.startBackendSync();
  await settle();
  assert.deepEqual(native.calls, ['listen', 'get_queues', 'get_downloads']);
  assert.deepEqual([...useDownloadStore.getState().downloads.keys()], ['saved']);
  assert.equal(useDownloadStore.getState().loaded, true);
  assert.deepEqual([...useQueueStore.getState().queues.keys()], [DEFAULT_QUEUE_ID, 'day', 'night']);
  assert.equal(useQueueStore.getState().selectedQueueId, null);
  stop();
  assert.equal(native.lost, null);
});

test('lost events cause one more read, however many are reported', async t => {
  const stop = sync.startBackendSync();
  await settle();
  t.mock.timers.enable({ apis: ['setTimeout'] });
  native.calls.length = 0;
  native.downloads = [row('saved', 'completed')];
  for (let i = 0; i < 5; i++) native.lost();
  t.mock.timers.tick(500);
  t.mock.timers.reset();
  await settle();
  assert.deepEqual(native.calls, ['get_queues', 'get_downloads']);
  assert.equal(useDownloadStore.getState().downloads.get('saved').status, 'completed');
  stop();
});

test('a failed first read is tried again and keeps the list until then', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const invoke = native.invoke;
  let failures = 1;
  native.invoke = async command => {
    if (failures > 0) { failures -= 1; throw 'not ready'; }
    return invoke(command);
  };
  const stop = sync.startBackendSync();
  await settle();
  assert.ok(useDownloadStore.getState().downloads.has('stale'));
  t.mock.timers.tick(1000);
  await settle();
  assert.deepEqual([...useDownloadStore.getState().downloads.keys()], ['saved']);
  stop();
});

test('a queue created during the read is not lost', async () => {
  const invoke = native.invoke;
  let first = true;
  native.invoke = async command => {
    const result = await invoke(command);
    if (command === 'get_queues' && first) {
      first = false;
      useQueueStore.getState().addQueue(queue('new', '2026-04-01T00:00:00Z'));
      const answer = [...result];
      native.queues = [...native.queues, queue('new', '2026-04-01T00:00:00Z')];
      return answer;
    }
    return result;
  };
  await sync.syncFromBackend();
  assert.ok(useQueueStore.getState().queues.has('new'));
});
