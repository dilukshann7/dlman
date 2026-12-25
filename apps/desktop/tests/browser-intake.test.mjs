import test from 'node:test';
import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';

// Mock the native bridge and the side effects; run the real event handling,
// dialog queue, UI store and handoff reports.
const boundaryKey = '__dlmanIntakeTest';
const boundary = `globalThis.${boundaryKey}`;
const mocks = {
  '@tauri-apps/api/event': `export const listen = (name, handler) => ${boundary}.listen(name, handler);
    export const emit = (name, payload) => ${boundary}.emit(name, payload);`,
  '@tauri-apps/api/core': `export const invoke = (...args) => ${boundary}.invoke(...args);`,
  '@tauri-apps/api/window': 'export const getCurrentWindow = () => ({ setBadgeCount: async () => {} });',
  '@/i18n': 'export default { t: key => key };',
  '@/stores/download-refresh': `export const useDownloadRefresh = ${boundary}.refresh;`,
  '@/stores/downloads': `export const useDownloadStore = ${boundary}.downloads;`,
  '@/stores/queues': `export const useQueueStore = ${boundary}.queues;`,
  '@/stores/credentials': 'export const useCredentialsStore = { getState: () => ({}) };',
  './system-tray': 'export const showMainWindow = async () => {};',
  './toast': `export const toast = { info: text => ${boundary}.toasts.push(text), success() {}, error() {} };`,
  './notifications': `export const notifyDownloadComplete = () => {}, notifyDownloadFailed = () => {},
    notifyQueueComplete = () => {}, notifyQueueStarted = () => {};`,
};
registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier]) return { url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`, shortCircuit: true };
    if (specifier === './browser-handoff') return { url: new URL('./browser-handoff.ts', context.parentURL).href, shortCircuit: true };
    if (specifier === '@/stores/ui') return { url: new URL('../src/stores/ui.ts', import.meta.url).href, shortCircuit: true };
    return next(specifier, context);
  },
});

function store(initial) {
  let state = initial;
  const listeners = new Set();
  return {
    getState: () => state,
    setState(change) { const previous = state; state = { ...state, ...change }; for (const listener of listeners) listener(state, previous); },
    subscribe(listener) { listeners.add(listener); return () => listeners.delete(listener); },
  };
}

const handlers = new Map();
const world = {
  reports: [], calls: [], toasts: [],
  listen(name, handler) { handlers.set(name, handler); return Promise.resolve(() => handlers.delete(name)); },
  emit(name, payload) { assert.equal(name, 'browser-handoff'); world.reports.push(payload); return Promise.resolve(); },
  invoke(command, args) { world.calls.push([command, args]); return Promise.resolve(); },
  refresh: store({ session: null, download: null, busy: false }),
  downloads: store({ downloads: new Map(), updateStatus(id, status) {
    const { downloads } = world.downloads.getState();
    world.downloads.setState({ downloads: new Map(downloads).set(id, { ...downloads.get(id), status }) });
  } }),
  queues: store({ queues: new Map() }),
};
globalThis[boundaryKey] = world;
globalThis.window = { __TAURI_INTERNALS__: {} };
globalThis.document = { hidden: false };

const events = await import('../src/lib/events.ts');
const handoff = await import('../src/lib/browser-handoff.ts');
const { useUIStore } = await import('../src/stores/ui.ts');
const ui = useUIStore.getState;
const receive = (name, payload) => handlers.get(name)({ payload });
const offer = (id, extra = {}) => receive('show-new-download-dialog', { url: `https://files.test/${id}.zip`, handoff_id: id, ...extra });
const nextTurn = () => new Promise((resolve) => setTimeout(resolve, 5));

let stop;
test.beforeEach(() => {
  world.reports = []; world.calls = []; world.toasts = [];
  world.refresh.setState({ session: null, download: null, busy: false });
  ui().setShowNewDownloadDialog(false); ui().setShowBatchImportDialog(false);
  stop = events.setupEventListeners();
});
test.afterEach(() => { stop(); handoff.takeHandoff(); });

test('a window that starts forgets earlier offers before it listens for new ones', () => {
  assert.deepEqual(world.reports, [{ status: 'reset' }]);
});

test('browser context reaches the dialog and is not kept for links the user enters', () => {
  offer('one', { cookies: 'sid=1', referrer: '', user_agent: 'Browser/1', final_url: 'https://cdn.test/one.zip',
    is_file: true, filename: 'Real name.zip', size: 5 });
  assert.equal(ui().showNewDownloadDialog, true);
  assert.deepEqual(events.getPendingClipboardUrls(), ['https://files.test/one.zip']);
  assert.equal(events.getPendingCookies(), 'sid=1');
  assert.equal(events.getPendingSourcePage(), undefined);
  assert.deepEqual(events.getPendingIntake(), { finalUrl: 'https://cdn.test/one.zip', userAgent: 'Browser/1',
    isFile: true, filename: 'Real name.zip', size: 5 });

  ui().setShowNewDownloadDialog(false);
  receive('show-new-download-dialog', { url: 'https://files.test/page', filename: 'Page title', cookies: 'sid=1' });
  events.setPendingDropUrls(['https://other.test/file']);
  assert.equal(events.getPendingCookies(), undefined);
  assert.equal(events.getPendingIntake(), undefined);
});

test('downloads from the browser wait for the open dialog instead of replacing its link', async () => {
  offer('one'); offer('two');
  receive('show-batch-download-dialog', { handoff_id: 'many', user_agent: 'Browser/1', items: [
    { url: 'https://files.test/a', cookies: 'a=1' }, { url: 'https://files.test/b' },
  ] });
  offer('three');
  assert.deepEqual(world.reports.slice(1).map((report) => [report.status, report.id]),
    [['received', 'one'], ['received', 'two'], ['received', 'many'], ['received', 'three']]);
  assert.deepEqual(events.getPendingClipboardUrls(), ['https://files.test/one.zip']);
  assert.equal(world.toasts.length, 3);

  assert.equal(handoff.takeHandoff(), 'one');
  ui().setShowNewDownloadDialog(false);
  await nextTurn();
  assert.deepEqual(events.getPendingClipboardUrls(), ['https://files.test/two.zip']);

  ui().setShowNewDownloadDialog(false);
  await nextTurn();
  assert.deepEqual(world.reports.at(-1), { status: 'rejected', id: 'two' });
  assert.equal(ui().showBatchImportDialog, true);
  assert.deepEqual(events.getPendingDropUrls(), ['https://files.test/a', 'https://files.test/b']);
  assert.deepEqual(events.getPendingBatch(), { userAgent: 'Browser/1', links: [
    { url: 'https://files.test/a', cookies: 'a=1' }, { url: 'https://files.test/b' },
  ] });

  // A batch import must release what arrived while it was open, too.
  ui().setShowBatchImportDialog(false);
  await nextTurn();
  assert.equal(ui().showNewDownloadDialog, true);
  assert.deepEqual(events.getPendingClipboardUrls(), ['https://files.test/three.zip']);
});

test('a link dropped into the open dialog returns the replaced download to the browser', () => {
  offer('one');
  events.setPendingDropUrls(['https://other.test/file']);
  ui().routeUrlIntake(1);
  assert.deepEqual(world.reports.at(-1), { status: 'rejected', id: 'one' });
  assert.equal(ui().showNewDownloadDialog, true);
});

test('a withdrawn download closes only an untouched dialog and leaves the queue', async () => {
  offer('one'); offer('two'); offer('three');
  receive('browser-handoff-withdraw', { id: 'two' });
  assert.equal(ui().showNewDownloadDialog, true);
  receive('browser-handoff-withdraw', { id: 'one' });
  assert.equal(ui().showNewDownloadDialog, false);
  await nextTurn(); await nextTurn();
  assert.equal(ui().showNewDownloadDialog, true);
  assert.deepEqual(events.getPendingClipboardUrls(), ['https://files.test/three.zip']);

  handoff.touchHandoff();
  receive('browser-handoff-withdraw', { id: 'three' });
  assert.equal(ui().showNewDownloadDialog, true);
  assert.equal(handoff.takeHandoff(), undefined);
  assert.ok(!world.reports.some((report) => report.status === 'rejected'));
});

const candidate = { session_id: 's', download_id: 'job', expires_at: 0, handoff_id: 'fresh',
  browser: { final_url: 'https://cdn.test/a.zip', filename: 'Real name.zip', user_agent: 'Browser/1', size: 5, is_file: true },
  candidate: { candidate_id: 'c', display_url: 'https://files.test/a.zip', filename: null } };
const refreshing = () => {
  const { handoff_id: _, ...session } = candidate;
  world.refresh.setState({ session, download: { id: 'job' }, busy: false,
    offer: (session) => world.refresh.setState({ session }) });
  receive('download-refresh-candidate', candidate);
};

test('a replacement address counts only for the dialog that uses it', async (context) => {
  world.refresh.setState({ offer: () => {} });
  receive('download-refresh-candidate', candidate);
  // Without an earlier "received", so that the backend offers an ordinary dialog.
  assert.deepEqual(world.reports, [{ status: 'reset' }, { status: 'rejected', id: 'fresh' }]);

  refreshing();
  world.refresh.setState({ session: null, download: null });
  assert.deepEqual(world.reports.slice(-2), [{ status: 'received', id: 'fresh' }, { status: 'rejected', id: 'fresh' }]);

  context.mock.timers.enable({ apis: ['setTimeout'] });
  refreshing();
  world.refresh.setState({ busy: true });
  world.refresh.setState({ session: null, download: null, busy: false });
  context.mock.timers.tick(1000);
  assert.deepEqual(world.reports.at(-1), { status: 'added', id: 'fresh', download_id: 'job', queued: false });
});

test('a replacement address released as a new download stays the same offer', () => {
  refreshing();
  world.refresh.setState({ busy: true });
  receive('show-new-download-dialog', { url: 'https://files.test/a.zip?token=1', referrer: null, filename: 'Real name.zip', cookies: 'sid=1' });
  world.refresh.setState({ session: null, download: null, busy: false });
  assert.equal(handoff.takeHandoff(), 'fresh');
  assert.equal(events.getPendingCookies(), 'sid=1');
  assert.deepEqual(events.getPendingIntake(), { finalUrl: 'https://cdn.test/a.zip', userAgent: 'Browser/1',
    isFile: true, filename: 'Real name.zip', size: 5 });
});

test('links from before the page listened are opened once', async () => {
  await nextTurn();
  stop();
  ui().setShowNewDownloadDialog(false);
  const { invoke } = world;
  world.invoke = async (command, args) => {
    if (command !== 'take_pending_dialogs') return invoke(command, args);
    // Kept by the backend, although the page had just begun to listen.
    receive('show-new-download-dialog', 'https://files.test/both.zip');
    return ['https://files.test/start.zip', 'https://files.test/both.zip'];
  };
  try {
    stop = events.setupEventListeners();
    await nextTurn();
    const opened = [];
    while (ui().showNewDownloadDialog) {
      opened.push(...events.getPendingClipboardUrls());
      ui().setShowNewDownloadDialog(false);
      await nextTurn();
    }
    assert.deepEqual(opened, ['https://files.test/both.zip', 'https://files.test/start.zip']);
  } finally {
    world.invoke = invoke;
  }
});

test('the queue action runs after the last item, also if one failed or was cancelled', async () => {
  const rows = (statuses) => new Map(statuses.map((status, index) => [`d${index}`, { id: `d${index}`, queue_id: 'q', status }]));
  world.queues.setState({ queues: new Map([['q', { id: 'q', name: 'Queue', post_action: 'shutdown' }]]) });
  const finish = async (statuses, id, status, error = null) => {
    world.calls = [];
    world.downloads.setState({ downloads: rows(statuses) });
    receive('download-status', { type: 'DownloadStatusChanged', payload: { id, status, error } });
    await nextTurn();
    return world.calls.filter(([command]) => command === 'execute_post_action').length;
  };
  assert.equal(await finish(['completed', 'downloading'], 'd1', 'completed'), 1);
  assert.equal(await finish(['completed', 'downloading'], 'd1', 'failed'), 1);
  assert.equal(await finish(['cancelled', 'downloading'], 'd1', 'completed'), 1);
  assert.equal(await finish(['paused', 'downloading'], 'd1', 'completed'), 0);
  // The user's own click must not shut down the computer.
  assert.equal(await finish(['completed', 'downloading'], 'd1', 'cancelled'), 0);
});
