import test, { beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { mockModules } from './helpers.mjs';

globalThis.window = { __TAURI_INTERNALS__: {} };
const state = globalThis.__dlmanFeedback = { settings: {}, shown: [], sent: [] };
mockModules({
  sonner: `const show = kind => text => globalThis.__dlmanFeedback.shown.push([kind, text]);
    export const toast = { success: show('success'), error: show('error'), info: show('info'), warning: show('warning') };`,
  '@/stores/settings': 'export const useSettingsStore = { getState: () => ({ settings: globalThis.__dlmanFeedback.settings }) };',
  '@/i18n': 'export default { t: key => key };',
  '@tauri-apps/plugin-notification': `export const isPermissionGranted = async () => true;
    export const requestPermission = async () => 'granted';
    export const sendNotification = options => { globalThis.__dlmanFeedback.sent.push(options); };`,
});
const { toast } = await import('../src/lib/toast.ts');
const notifications = await import('../src/lib/notifications.ts');
const onWindows = { userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Edg/130' };
beforeEach(() => {
  state.settings = { notify_on_complete: true, notify_on_error: true, notify_sound: true };
  state.shown = [];
  state.sent = [];
  Object.defineProperty(globalThis, 'navigator', { value: onWindows, configurable: true });
});

test('in-app messages follow their switches', () => {
  state.settings = { toast_show_success: false, toast_show_info: false, toast_show_error: true };
  toast.success('done');
  toast.info('note');
  toast.error('failed');
  assert.deepEqual(state.shown, [['error', 'failed']]);
});

test('the notification sound follows its switch', async () => {
  await notifications.notifyDownloadComplete('a.zip');
  // Windows shows a silent notification unless it gets one of its own sound names.
  assert.equal(state.sent[0].sound, 'Default');
  state.settings.notify_sound = false;
  await notifications.notifyDownloadComplete('b.zip');
  await notifications.notifyQueueStarted('night');
  assert.equal('sound' in state.sent[1], false);
  assert.equal('sound' in state.sent[2], false);
});
