import test, { beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { memoryStorage, mockModules } from './helpers.mjs';

globalThis.window = { __TAURI_INTERNALS__: {} };
globalThis.localStorage = memoryStorage();
const native = globalThis.__dlmanTransfer = {};
mockModules({
  '@tauri-apps/api/core': 'export const invoke = (...args) => globalThis.__dlmanTransfer.invoke(...args);',
  '@tauri-apps/plugin-dialog': 'export const open = async () => "in.json"; export const save = async () => "out.json";',
  '@tauri-apps/plugin-fs': `export const readTextFile = async () => globalThis.__dlmanTransfer.file;
    export const writeTextFile = async (_, text) => { globalThis.__dlmanTransfer.file = text; };`,
  '@/lib/toast': `const push = kind => text => globalThis.__dlmanTransfer.toasts.push([kind, text]);
    export const toast = { success: push('success'), error: push('error') };`,
  '@/i18n': 'export default { t: (key, values) => values ? `${key} ${JSON.stringify(values)}` : key };',
});
const { exportDownloads, importDownloads } = await import('../src/lib/data-transfer.ts');
const { useDownloadStore } = await import('../src/stores/downloads.ts');
const { DEFAULT_QUEUE_ID } = await import('../src/stores/queues.ts');
beforeEach(t => {
  t.mock?.method(console, 'error', () => {});
  Object.assign(native, { calls: [], toasts: [], file: null, invoke: async (...args) => { native.calls.push(args); } });
});

test('an export contains every download, whatever the list shows', async () => {
  useDownloadStore.setState({
    filter: 'active',
    searchQuery: 'nothing',
    downloads: new Map(['a', 'b'].map(id => [id, { id, url: `https://example.com/${id}`, filename: id, status: 'paused', cookies: 'secret' }])),
  });
  await exportDownloads();
  const exported = JSON.parse(native.file);
  assert.deepEqual(exported.downloads.map(d => d.filename), ['a', 'b']);
  assert.ok(!native.file.includes('secret'));
  assert.deepEqual(native.toasts, [['success', 'toasts.dataExported']]);
});

test('an import keeps file names, but does not trust sizes or unknown queues', async () => {
  native.file = JSON.stringify({ version: '1.0', downloads: [
    { url: 'https://example.com/1', filename: 'Report.pdf', destination: 'D:/x', status: 'paused', size: 5, queue_id: 'unknown' },
    { url: 'https://example.com/2', status: 'completed' },
    { url: 7 },
  ] });
  await importDownloads();
  assert.deepEqual(native.calls, [['add_download', {
    url: 'https://example.com/1', destination: 'D:/x', queue_id: DEFAULT_QUEUE_ID,
    probed_info: { filename: 'Report.pdf' }, start_later: true,
  }]]);
  assert.deepEqual(native.toasts, [['success', 'toasts.importedSummary {"n":1,"skipped":2}']]);
});
