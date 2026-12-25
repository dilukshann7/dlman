import test from 'node:test';
import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';

const key = '__dlmanTrayBoundary';
const mocks = {
  '@tauri-apps/api/tray': `export const TrayIcon = { getById: (...args) => globalThis.${key}.getById(...args), new: (...args) => globalThis.${key}.create(...args) };`,
  '@tauri-apps/api/menu': `const menuItem = { setAsAppMenu: async () => { globalThis.${key}.appMenus++; }, setAsWindowsMenuForNSApp: async () => {}, setAsHelpMenuForNSApp: async () => {} };
    const factory = { new: async options => { globalThis.${key}.menus++; if (options?.id) globalThis.${key}.items.set(options.id, options); return menuItem; } }; export { factory as Menu, factory as MenuItem, factory as Submenu, factory as PredefinedMenuItem };`,
  '@tauri-apps/api/window': `export const getCurrentWindow = () => globalThis.${key}.window;`,
  '@tauri-apps/api/app': 'export const defaultWindowIcon = async () => ({});',
  '@tauri-apps/plugin-process': `export const exit = (...args) => globalThis.${key}.exit(...args);`,
  '@/stores/ui': 'export const useUIStore = { getState: () => ({}) };',
  '@/stores/queues': `export const useQueueStore = { getState: () => globalThis.${key}, subscribe: listener => { globalThis.${key}.queuesChanged = listener; } };
    export const selectQueuesArray = state => state.queues;`,
  '@/stores/settings': `export const useSettingsStore = { getState: () => globalThis.${key}.settings };`,
  '@/lib/data-transfer': `export const exportDownloads = async () => { globalThis.${key}.actions.push('export'); };
    export const importDownloads = async () => { globalThis.${key}.actions.push('import'); };`,
  '@/lib/download-actions': `export const startQueue = async (id, name) => { globalThis.${key}.actions.push(['start', id, name]); };`,
  '@/lib/version': 'export const getAppVersion = async () => ({ current: "1.13.1" });',
  '@/i18n': 'export default { t: key => key, on: () => {} };',
};
registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier]) return { url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`, shortCircuit: true };
    return next(specifier, context);
  },
});

let serial = 0;
async function fixture() {
  const state = {
    lookups: 0, creates: 0, menus: 0, attached: 0, tooltip: null, available: true,
    appMenus: 0, items: new Map(), actions: [], queues: [], exits: [], hidden: 0,
    settings: { loaded: true, settings: { minimize_to_tray: true } },
    async exit(code) { state.exits.push(code); },
    window: {
      async hide() { state.hidden++; },
      async onCloseRequested(handler) { state.close = handler; },
    },
  };
  const nativeTray = {
    async setMenu() { state.attached++; },
    async setTooltip(value) { state.tooltip = value; },
  };
  Object.assign(state, {
    async getById(id) {
      state.lookups++;
      assert.equal(id, 'dlman-tray');
      await new Promise(resolve => setImmediate(resolve));
      return state.available ? nativeTray : null;
    },
    async create() { state.creates++; return nativeTray; },
  });
  globalThis[key] = state;
  const tray = await import(`../src/lib/system-tray.ts?case=${serial++}`);
  return { state, tray };
}

test('concurrent startup binds the one native tray once', async () => {
  const { state, tray } = await fixture();
  await Promise.all([tray.initSystemTray(), tray.initSystemTray(), tray.initSystemTray()]);
  assert.equal(state.lookups, 1);
  assert.equal(state.creates, 0);
  assert.equal(state.menus, 1);
  assert.equal(state.attached, 1);
  assert.equal(state.tooltip, 'tray.tooltip');
  await tray.initSystemTray();
  assert.equal(state.lookups, 1);
});

test('a missing backend tray rejects and can retry without creating another icon', async () => {
  const { state, tray } = await fixture();
  state.available = false;
  await assert.rejects(tray.initSystemTray(), /native tray/i);
  assert.equal(state.creates, 0);
  state.available = true;
  await tray.initSystemTray();
  assert.equal(state.attached, 1);
  assert.equal(state.creates, 0);
});

async function requestClose(state) {
  let prevented = false;
  await state.close({ preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
}

test('closing the window hides it, or quits when the user turned the tray off', async t => {
  const { state, tray } = await fixture();
  t.mock.method(console, 'error', () => {});
  await tray.setupCloseHandler();
  await requestClose(state);
  assert.deepEqual([state.hidden, state.exits], [1, []]);

  state.settings.settings.minimize_to_tray = false;
  await requestClose(state);
  assert.deepEqual([state.hidden, state.exits], [1, [0]]);

  state.settings.loaded = false;
  await requestClose(state);
  assert.deepEqual([state.hidden, state.exits], [2, [0]]);

  state.settings.loaded = true;
  state.exit = async () => { throw new Error('denied'); };
  await requestClose(state);
  assert.equal(state.hidden, 3);
});

test('native menu entries act, and the queue list follows the queues', async () => {
  const { state, tray } = await fixture();
  state.queues = [{ id: 'q1', name: 'Night' }];
  await tray.initSystemIntegrations();
  assert.equal(state.appMenus, 1);
  state.items.get('export-downloads').action();
  state.items.get('import-downloads').action();
  state.items.get('queue-q1').action();
  assert.deepEqual(state.actions, ['export', 'import', ['start', 'q1', 'Night']]);

  state.queues = [{ id: 'q1', name: 'Night', speed_limit: 5 }];
  state.queuesChanged();
  await tray.initAppMenu();
  assert.equal(state.appMenus, 2, 'only the explicit build ran');

  state.queues = [{ id: 'q1', name: 'Night' }, { id: 'q2', name: 'Day' }];
  state.queuesChanged();
  await tray.initAppMenu();
  assert.equal(state.appMenus, 3, 'a waiting build is shared');
  assert.ok(state.items.has('queue-q2'));
});
