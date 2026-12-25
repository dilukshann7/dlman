import test, { beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { memoryStorage, mockModules } from './helpers.mjs';

globalThis.window = { __TAURI_INTERNALS__: {} };
globalThis.localStorage = memoryStorage();
const native = globalThis.__dlmanActions = { calls: [], toasts: [], syncs: 0, invoke: async () => {} };
mockModules({
  '@tauri-apps/api/core': `export const invoke = (command, args) => {
    globalThis.__dlmanActions.calls.push([command, args]);
    return globalThis.__dlmanActions.invoke(command, args);
  };`,
  '@/lib/backend-sync': `export const requestSync = () => { globalThis.__dlmanActions.syncs += 1; };
    export const syncFromBackend = async () => { globalThis.__dlmanActions.syncs += 1; await globalThis.__dlmanActions.onSync?.(); };`,
  '@/lib/toast': `const push = kind => text => globalThis.__dlmanActions.toasts.push([kind, text]);
    export const toast = { success: push('success'), error: push('error'), info: push('info') };`,
  '@/i18n': 'export default { t: (key, values) => values ? `${key} ${JSON.stringify(values)}` : key };',
});
const actions = await import('../src/lib/download-actions.ts');
const { useDownloadStore } = await import('../src/stores/downloads.ts');
const { useQueueStore, DEFAULT_QUEUE_ID } = await import('../src/stores/queues.ts');

const get = id => useDownloadStore.getState().downloads.get(id);
const row = (id, fields = {}) => ({ id, status: 'downloading', queue_id: 'night', segments: [], size: 10, downloaded: 1, speed_limit: 5, ...fields });
beforeEach(t => {
  Object.assign(native, { calls: [], toasts: [], syncs: 0, onSync: null, invoke: async () => {} });
  useDownloadStore.setState({ downloads: new Map(['a', 'b', 'c'].map(id => [id, row(id)])), selectedIds: new Set() });
  useQueueStore.setState({
    queues: new Map([DEFAULT_QUEUE_ID, 'night', 'day'].map(id => [id, { id, name: id }])),
    selectedQueueId: 'night',
  });
  t.mock?.method(console, 'error', () => {});
});

test('a download stays listed when the backend could not delete it', async () => {
  native.invoke = async () => { throw 'database is locked'; };
  await actions.deleteDownloadWithToast('a', true);
  assert.deepEqual(native.calls, [['delete_download', { id: 'a', delete_file: true }]]);
  assert.ok(get('a'));
  assert.deepEqual(native.toasts, [['error', 'toasts.removeFailed']]);
});

test('a row the backend does not know can be removed', async () => {
  native.invoke = async () => { throw 'Download not found: a'; };
  await actions.deleteDownloadWithToast('a', false);
  assert.equal(get('a'), undefined);
  assert.deepEqual(native.toasts, [['success', 'toasts.downloadRemoved']]);
});

test('bulk delete counts what was removed and reports what was not', async () => {
  native.invoke = async (_, { id }) => { if (id === 'b') throw 'busy'; };
  const result = await actions.deleteDownloads(['a', 'b', 'c'], id => id === 'c');
  assert.deepEqual(result, { removed: 2, files: 1, failed: 1 });
  assert.deepEqual([...useDownloadStore.getState().downloads.keys()], ['b']);
  assert.deepEqual(native.toasts, [['error', 'toasts.removeFailedN {"n":1}']]);
});

test('a failed cancel leaves the status alone, a successful one waits for the backend event', async () => {
  native.invoke = async () => { throw 'database is locked'; };
  await assert.rejects(actions.cancelDownload('a'));
  assert.equal(get('a').status, 'downloading');
  native.invoke = async () => {};
  await actions.cancelDownload('a');
  assert.equal(get('a').status, 'downloading');
});

test('deleting a queue moves its rows to the default queue once the backend did', async () => {
  let finish;
  native.invoke = () => new Promise(resolve => { finish = resolve; });
  const deleting = actions.deleteQueue('night');
  assert.ok(useQueueStore.getState().queues.has('night'));
  finish();
  assert.equal(await deleting, true);
  assert.deepEqual(native.calls, [['delete_queue', { id: 'night' }]]);
  assert.equal(useQueueStore.getState().queues.has('night'), false);
  assert.equal(useQueueStore.getState().selectedQueueId, null);
  assert.equal(get('a').queue_id, DEFAULT_QUEUE_ID);
});

test('a queue the backend could not delete stays, and the lists are read again', async () => {
  native.invoke = async () => { throw 'address refresh is open'; };
  assert.equal(await actions.deleteQueue('night'), false);
  assert.ok(useQueueStore.getState().queues.has('night'));
  assert.equal(get('a').queue_id, 'night');
  assert.equal(native.syncs, 1);
  assert.equal(native.toasts[0][0], 'error');
  assert.equal(await actions.deleteQueue(DEFAULT_QUEUE_ID), false);
  assert.equal(native.calls.length, 1);
});

test('moving asks the backend first and then follows it', async () => {
  let finish;
  native.invoke = () => new Promise(resolve => { finish = resolve; });
  const moving = actions.moveDownloadsToQueue(['a', 'b'], 'day');
  assert.equal(get('a').queue_id, 'night');
  finish();
  await moving;
  assert.deepEqual(native.calls, [['move_downloads', { ids: ['a', 'b'], queue_id: 'day' }]]);
  assert.equal(get('a').queue_id, 'day');
  assert.equal(get('a').speed_limit, null);
  assert.deepEqual(native.toasts, [['success', 'toasts.movedToQueueN {"n":2}']]);
  await actions.moveDownloadsToQueue(['a'], 'day');
  assert.equal(native.calls.length, 1, 'already there');
});

test('a move that partly failed shows where the downloads really are', async () => {
  native.invoke = async () => { throw 'address refresh is open'; };
  native.onSync = () => useDownloadStore.getState().updateDownload('a', { queue_id: 'day' });
  await actions.moveDownloadsToQueue(['a', 'b', 'c'], 'day');
  assert.deepEqual(['a', 'b', 'c'].map(id => get(id).queue_id), ['day', 'night', 'night']);
  assert.deepEqual(native.toasts, [['error', 'toasts.moveToQueueFailedN {"n":2}']]);
});

test('several downloads are resumed in one request that respects the limits', async () => {
  await actions.resumeDownloads(['a', 'b']);
  assert.deepEqual(native.calls, [['resume_downloads', { ids: ['a', 'b'] }]]);
  assert.equal(native.toasts[0][0], 'success');
  native.invoke = async () => { throw 'no'; };
  await actions.resumeDownloads(['a']);
  assert.equal(native.toasts[1][0], 'error');
});
