import test from 'node:test';
import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import './dom-harness.mjs';

const stubs = {
  'wxt/sandbox': 'export const defineBackground = start => start;',
  '@/lib/automatic-media': 'export const handleAutomaticMedia=()=>{}, forgetAutomaticMediaTab=()=>{}, resetAutomaticMedia=()=>{};',
  '@/lib/youtube-verification': 'export const handleYoutubeVerificationMessage=()=>{};',
  '@/lib/web-media-capture': 'export const handleWebMediaCaptureMessage=()=>{}, setupWebMediaCapture=()=>{};',
  '@/lib/storage': 'export const settingsStorage={get:()=>globalThis.fixture.settings}, disabledSitesStorage={isDisabled:async h=>h==="disabled.test"};',
  '@/lib/api-client': 'export const resetDlmanClient=()=>{}, getDlmanClient=opts=>globalThis.fixture.getClient(opts);',
};
registerHooks({ resolve(specifier, context, next) {
  if (specifier in stubs) return { url: 'data:text/javascript,' + encodeURIComponent(stubs[specifier]), shortCircuit: true };
  if (specifier.startsWith('@/lib/')) return { url: new URL('../src/lib/' + specifier.slice(6) + '.ts', import.meta.url).href, shortCircuit: true };
  return next(specifier, context);
} });
const { default: startBackground } = await import('../src/entrypoints/background.ts');

function launch(t, { online = true, success = true } = {}) {
  const old = { browser: globalThis.browser, fixture: globalThis.fixture };
  t.after(() => { Object.assign(globalThis, old); });
  const calls = [];
  let emit, cancelled = false;
  const client = {
    ping: async () => { calls.push('ping'); return online; },
    showDialog: async () => { calls.push('dialog'); return { success }; },
    downloadMedia: async () => { calls.push('media'); return { success }; },
  };
  globalThis.fixture = {
    settings: Promise.resolve({ enabled: true, autoIntercept: true, fallbackToBrowser: true,
      interceptPatterns: ['*.zip', '*.m3u8'], port: 8431 }),
    getClient: (opts) => {
      assert.equal(opts.port, 8431, 'cold startup must use the configured desktop port');
      assert.equal(typeof opts.onConnect, 'function');
      return client;
    },
  };
  const idle = { addListener() {} };
  globalThis.browser = {
    runtime: { id: 'this-extension', onMessage: idle },
    // Block ordinary initialization so this event exercises a cold worker.
    contextMenus: { onClicked: idle, removeAll: () => new Promise(() => {}) },
    downloads: {
      onCreated: { addListener: fn => { emit = fn; } },
      search: async () => [cancelled ? { state: 'interrupted', error: 'USER_CANCELED' } : { state: 'in_progress' }],
      cancel: async () => { calls.push('cancel'); cancelled = true; },
      erase: async () => { calls.push('erase'); },
    },
    tabs: { query: async () => [{ id: 8 }], sendMessage: async () => { calls.push('toast'); } },
    notifications: { create: async () => { calls.push('notify'); } },
    cookies: { getAll: async () => { calls.push('cookies'); return []; } },
  };
  startBackground();
  assert.equal(typeof emit, 'function', 'download listener must be present before async initialization');
  return { calls, fire: async (overrides = {}) => {
    await emit({ id: 12, url: 'https://files.test/app.zip', referrer: 'https://source.test/', mime: '', ...overrides });
    await Promise.resolve();
  } };
}

test('cold worker sends one desktop request; a rejected dialog never replaces the native download or shows a success toast', async t => {
  const h = launch(t, { success: false });
  await h.fire();
  assert.deepEqual(h.calls, ['ping', 'cookies', 'dialog', 'notify']);
});

for (const [name, url, method] of [
  ['file', 'https://files.test/app.zip', 'dialog'], ['stream', 'https://files.test/playlist.m3u8', 'media'],
]) test(name + ': desktop accepts before native cancellation and success feedback', async t => {
  const h = launch(t);
  await h.fire({ url });
  assert.deepEqual(h.calls, ['ping', 'cookies', method, 'cancel', 'erase', 'toast']);
});

test('disabled sites, nonmatches, browser-only URLs and extension fallback requests never submit', async t => {
  const h = launch(t);
  for (const overrides of [{ referrer: 'https://disabled.test/' }, { url: 'https://files.test/index.html' },
    { url: 'blob:https://files.test/token', mime: 'video/mp4' }, { byExtensionId: 'this-extension' }]) await h.fire(overrides);
  assert.deepEqual(h.calls, []);
});

test('offline desktop leaves browser untouched, without cookies, a replay, or a success toast', async t => {
  const h = launch(t, { online: false });
  await h.fire();
  assert.deepEqual(h.calls, ['ping']);
});
