import test from 'node:test';
import assert from 'node:assert/strict';
import './dom-harness.mjs';
import { useSources } from './source-hooks.mjs';

const apiClient = `
export const resetDlmanClient = () => {};
export const getDlmanClient = (options) => globalThis.fixture.getClient(options);
export class DlmanClient {
  constructor(options) { this.options = options; }
  handoffStatus(id) { return globalThis.fixture.handoffStatus(id, this.options.port); }
  withdrawHandoff(id) { return globalThis.fixture.withdraw(id); }
}`;
useSources({
  'wxt/sandbox': 'export const defineBackground = start => start;',
  '@/lib/automatic-media': 'export const handleAutomaticMedia=()=>{}, forgetAutomaticMediaTab=()=>{}, resetAutomaticMedia=()=>{};',
  '@/lib/youtube-verification': 'export const handleYoutubeVerificationMessage=()=>{};',
  '@/lib/web-media-capture': 'export const handleWebMediaCaptureMessage=()=>{}, setupWebMediaCapture=()=>{};',
  '@/lib/storage': 'export const settingsStorage={get:()=>globalThis.fixture.settings}, disabledSitesStorage={isDisabled:async h=>h==="disabled.test"};',
  '@/lib/api-client': apiClient, './api-client': apiClient,
});
let workers = 0;

const settle = async () => { for (let turn = 0; turn < 80; turn++) await Promise.resolve(); };

/** Start the background as a cold worker, with one download in the browser. */
async function launch(t, {
  online = true, reply = { success: true, handoff_id: 'h1' }, statuses = ['accepted'], settings = {},
  native = {}, stored = {}, cookies = () => [], frames = {}, runtime = {}, settingsReady = true,
} = {}) {
  t.mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 1_000_000 });
  const old = { browser: globalThis.browser, fixture: globalThis.fixture };
  t.after(() => { Object.assign(globalThis, old); });
  const calls = [], sent = [], notices = [], cookieQueries = [], toasts = [], started = [], listeners = {};
  const log = (name, payload) => { calls.push(name); if (payload) sent.push(payload); };
  const item = { id: 12, state: 'in_progress', paused: false, startTime: 'then', url: 'https://files.test/app.zip',
    referrer: 'https://source.test/', mime: '', filename: '', totalBytes: -1, bytesReceived: 0, ...native };
  const client = {
    ping: async () => { log('ping'); return online; },
    showDialog: async (request) => { log('dialog', request); return reply; },
    showBatchDialog: async (request) => { log('batch', request); return reply; },
    downloadMedia: async (request) => { log('media', request); return reply; },
    downloadWebMedia: async (request) => { log('webpage', request); return reply; },
    withdrawHandoff: async (id) => log('withdraw ' + id),
  };
  let loadSettings;
  const loaded = { enabled: true, autoIntercept: true, fallbackToBrowser: true, showNotifications: true,
    interceptPatterns: ['*.zip', '*.m3u8'], port: 8431, ...settings };
  globalThis.fixture = {
    settings: settingsReady ? Promise.resolve(loaded) : new Promise((resolve) => { loadSettings = () => resolve(loaded); }),
    getClient: (options) => {
      assert.equal(options?.port, 8431, 'cold startup must use the configured desktop port');
      assert.equal(typeof options.onConnect, 'function');
      return client;
    },
    handoffStatus: async (id, port) => {
      assert.equal(port, 8431);
      log('status ' + id);
      return statuses.length > 1 ? statuses.shift() : statuses[0];
    },
    withdraw: async (id) => log('withdraw ' + id),
  };
  const event = (name) => ({ addListener: (listener) => { listeners[name] = listener; } });
  const area = {
    get: async (key) => key === null ? { ...stored } : { [key]: stored[key] },
    set: async (values) => { Object.assign(stored, structuredClone(values)); },
    remove: async (key) => { delete stored[key]; },
  };
  globalThis.browser = {
    runtime: { id: 'this-extension', onMessage: event('message'), ...runtime },
    // Block ordinary initialization so these events exercise a cold worker.
    contextMenus: { onClicked: event('menu'), removeAll: () => new Promise(() => {}) },
    alarms: { onAlarm: event('alarm'), create() {} },
    webRequest: { onBeforeRequest: event('request'), onHeadersReceived: event('headers') },
    downloads: {
      onCreated: event('download'),
      search: async ({ id }) => { assert.equal(id, item.id); return item.removed ? [] : [{ ...item }]; },
      pause: async () => { log('pause'); if (item.unpausable) throw new Error('cannot pause'); item.paused = true; },
      resume: async () => { log('resume'); item.paused = false; },
      cancel: async () => { log('cancel'); Object.assign(item, { state: 'interrupted', error: 'USER_CANCELED' }); },
      erase: async () => { log('erase'); item.removed = true; },
      download: async ({ url }) => { started.push(url); return 99; },
    },
    tabs: {
      onRemoved: event('tabRemoved'), onUpdated: event('tabUpdated'),
      query: async () => [{ id: 8, title: 'Source' }],
      sendMessage: async (tabId, message, options) => {
        if (message.type === 'show-toast') { toasts.push([message.count, options?.frameId]); log('toast'); return; }
        const answer = frames[message.type];
        if (!answer) throw new Error('No content script');
        return answer(message, options);
      },
    },
    notifications: { create: async (options) => { notices.push(options.message); log('notify'); } },
    cookies: { getAll: async (query) => { cookieQueries.push(query); return cookies(query); } },
    storage: { session: area, local: area },
  };
  const { default: startBackground } = await import('../src/entrypoints/background.ts?worker=' + ++workers);
  startBackground();
  for (const name of ['download', 'request', 'headers', 'alarm', 'tabUpdated']) {
    assert.equal(typeof listeners[name], 'function', name + ' listener must be present before async initialization');
  }
  const wait = async (milliseconds = 0) => { await settle(); t.mock.timers.tick(milliseconds); await settle(); };
  return {
    calls, sent, notices, cookieQueries, toasts, started, item, stored, wait, listeners, loadSettings,
    fire: async (overrides = {}) => {
      Object.assign(item, overrides);
      void listeners.download({ ...item });
      await wait(); await wait(200);
    },
    menu: async (info, tab = { id: 8, url: 'https://source.test/page' }) => {
      const done = listeners.menu(info, tab);
      await wait();
      await done;
    },
    message: (message, sender = { tab: { id: 8, url: 'https://source.test/page' }, url: 'https://source.test/page' }) =>
      new Promise((resolve) => { listeners.message(message, sender, resolve); }),
  };
}

test('cold worker sends one desktop request; a rejected dialog never replaces the native download or shows a success toast', async t => {
  const h = await launch(t, { reply: { success: false } });
  await h.fire();
  assert.deepEqual(h.calls, ['ping', 'dialog', 'notify']);
  assert.deepEqual(h.stored, {});
});

for (const [name, url, method] of [
  ['file', 'https://files.test/app.zip', 'dialog'], ['stream', 'https://files.test/playlist.m3u8', 'media'],
]) test(name + ': the native download waits until the desktop has taken it over', async t => {
  const h = await launch(t, { statuses: ['pending', 'pending', 'accepted'] });
  await h.fire({ url });
  assert.deepEqual(h.calls, ['ping', method, 'toast', 'pause', 'status h1']);
  assert.equal(h.item.paused, true);
  await h.wait(1000);
  assert.equal(h.calls.includes('cancel'), false);
  await h.wait(1000);
  assert.deepEqual(h.calls.slice(5), ['status h1', 'status h1', 'cancel', 'erase']);
  assert.deepEqual(h.stored, {});
  await h.wait(5000);
  assert.equal(h.calls.length, 9);
});

test('a dismissed dialog or a failed start lets the browser continue', async t => {
  const h = await launch(t, { statuses: ['pending', 'rejected'] });
  await h.fire(); await h.wait(1000);
  assert.deepEqual(h.calls.slice(3), ['pause', 'status h1', 'status h1', 'resume', 'notify']);
  assert.equal(h.item.state, 'in_progress');
  assert.equal(h.item.paused, false);
  assert.match(h.notices[0], /browser continues/);
});

test('a desktop that is closed meanwhile gives the download back', async t => {
  const h = await launch(t, { statuses: ['pending', undefined] });
  await h.fire();
  for (let second = 0; second < 5; second++) await h.wait(1000);
  assert.equal(h.item.paused, true, 'a short interruption is tolerated');
  await h.wait(1000);
  assert.equal(h.item.paused, false);
  assert.deepEqual(h.stored, {});
});

test('a waiting download survives a stopped worker', async t => {
  const stored = {};
  const first = await launch(t, { statuses: ['pending'], stored });
  await first.fire();
  const [key] = Object.keys(stored);
  assert.deepEqual(stored[key], { id: 12, startTime: 'then', handoff: 'h1', port: 8431, offered: 1_000_200, paused: true });
  t.mock.timers.reset();

  const second = await launch(t, { statuses: ['accepted'], stored, native: { paused: true } });
  await second.wait();
  assert.deepEqual(second.calls, ['status h1', 'cancel', 'erase']);
  assert.deepEqual(stored, {});
});

test('Firefox continues until the desktop has data, because pausing may lose the download there', async t => {
  const h = await launch(t, { statuses: ['pending', 'accepted'], runtime: { getBrowserInfo() {} } });
  await h.fire(); await h.wait(1000);
  assert.deepEqual(h.calls, ['ping', 'dialog', 'toast', 'status h1', 'status h1', 'cancel', 'erase']);
});

test('a file that the browser finishes first withdraws the dialog', async t => {
  const early = await launch(t);
  globalThis.browser.cookies.getAll = async () => { early.item.state = 'complete'; return []; };
  await early.fire();
  assert.deepEqual(early.calls, ['ping', 'dialog', 'withdraw h1']);
  t.mock.timers.reset();

  const later = await launch(t, { statuses: ['pending'], native: { unpausable: true } });
  await later.fire();
  later.item.state = 'complete';
  await later.wait(1000);
  assert.deepEqual(later.calls.slice(3), ['pause', 'status h1', 'withdraw h1']);
});

test('an older desktop still takes downloads over, and they remain in the browser list', async t => {
  const h = await launch(t, { reply: { success: true } });
  await h.fire();
  assert.deepEqual(h.calls, ['ping', 'dialog', 'cancel', 'toast']);
  assert.equal(h.item.removed, undefined);
});

test('disabled sites, nonmatches, private windows, browser-only URLs and extension fallback requests never submit', async t => {
  const h = await launch(t);
  for (const overrides of [{ referrer: 'https://disabled.test/' }, { referrer: '', url: 'https://files.test/index.html' },
    { url: 'blob:https://files.test/token', mime: 'video/mp4' },
    { url: 'https://files.test/app.zip', incognito: true }, { incognito: false, byExtensionId: 'this-extension' }]) await h.fire(overrides);
  assert.deepEqual(h.calls, []);
  assert.deepEqual(h.cookieQueries, []);
});

test('offline desktop leaves browser untouched, without cookies, a replay, or a success toast', async t => {
  const h = await launch(t, { online: false });
  await h.fire();
  assert.deepEqual(h.calls, ['ping']);
  assert.deepEqual(h.cookieQueries, []);
});

test('the desktop gets the settled name, size, identity and resolved address with its own cookies', async t => {
  const h = await launch(t, {
    cookies: ({ url, partitionKey }) => partitionKey ? [] : [{ name: 'at', value: new URL(url).hostname, domain: 'd', path: '/' }],
  });
  void h.listeners.download({ ...h.item, url: 'https://files.test/get?id=1', finalUrl: 'https://cdn.test/key?sig=1', mime: 'application/pdf' });
  // The browser determines the name after the event, and reports a full path.
  Object.assign(h.item, { filename: 'C:\\Users\\me\\Downloads\\Report 1.pdf', totalBytes: 512, finalUrl: 'https://cdn.test/key?sig=1' });
  await h.wait();
  assert.deepEqual(h.sent[0], {
    url: 'https://files.test/get?id=1', cookies: 'at=files.test', final_url: 'https://cdn.test/key?sig=1', final_cookies: 'at=cdn.test',
    referrer: 'https://source.test/', user_agent: navigator.userAgent, filename: 'Report 1.pdf', size: 512, is_file: true,
  });
});

test('an unknown name, size or redirect is not invented', async t => {
  const h = await launch(t);
  await h.fire({ mime: 'application/zip', url: 'https://files.test/download?id=5', finalUrl: 'https://files.test/download?id=5', referrer: '' });
  assert.deepEqual(JSON.parse(JSON.stringify(h.sent[0])), {
    url: 'https://files.test/download?id=5', user_agent: navigator.userAgent, is_file: true,
  });
});

test('types, final addresses and file names decide about interception; no patterns means everything', async t => {
  const h = await launch(t, { statuses: ['pending'] });
  let expected = 0;
  const check = async (overrides, intercepted, label = JSON.stringify(overrides)) => {
    Object.assign(h.item, { url: 'https://files.test/latest?os=win', finalUrl: undefined, filename: '', mime: '', paused: false, id: h.item.id + 1 });
    await h.fire(overrides);
    if (intercepted) expected++;
    assert.equal(h.sent.length, expected, label);
  };
  for (const mime of ['binary/octet-stream', 'application/x-zip-compressed', 'application/vnd.rar', 'Application/X-XZ; charset=binary',
    'application/vnd.android.package-archive', 'application/force-download']) await check({ mime }, true);
  await check({ finalUrl: 'https://cdn.test/files/app-setup.ZIP?sig=1' }, true);
  await check({ filename: '/home/me/Downloads/report.zip' }, true);
  await check({ mime: 'text/plain' }, false);
  await check({ filename: '/home/me/report.zip.txt' }, false);

  (await globalThis.fixture.settings).interceptPatterns = [];
  await check({ mime: 'text/plain' }, true);
  await check({ mime: '' }, true);
  await check({ mime: 'text/html; charset=utf-8' }, false);
});

test('a name that is settled only after the event is still matched', async t => {
  const h = await launch(t);
  void h.listeners.download({ ...h.item, url: 'https://files.test/get', mime: 'application/unusual' });
  await h.wait();
  h.item.filename = '/home/me/app.zip';
  await h.wait(200);
  assert.equal(h.sent[0]?.filename, 'app.zip');
});

test('form submissions stay in the browser, unless they lead to an ordinary address', async t => {
  const h = await launch(t);
  const request = (requestId, method, url) => h.listeners.request({ requestId, method, url });
  // The answer keeps the method: only the browser can repeat it.
  request('1', 'POST', 'https://files.test/export');
  await h.fire({ url: 'https://files.test/export', mime: 'application/zip' });
  request('2', 'POST', 'https://files.test/start');
  request('2', 'POST', 'https://files.test/kept'); // 307
  await h.fire({ url: 'https://files.test/start', finalUrl: 'https://files.test/kept' });
  await h.fire({ url: 'https://files.test/kept', finalUrl: undefined }); // Firefox reports the last address only
  assert.deepEqual(h.calls, []);

  request('3', 'POST', 'https://files.test/form');
  request('3', 'GET', 'https://files.test/result?id=3'); // 303
  await h.fire({ url: 'https://files.test/form', finalUrl: 'https://files.test/result?id=3' });
  assert.equal(h.sent[0].url, 'https://files.test/result?id=3');
  assert.equal(h.sent[0].final_url, undefined);
});

test('an earlier form submission does not affect a later ordinary download of the address', async t => {
  const h = await launch(t);
  h.listeners.request({ requestId: '1', method: 'POST', url: 'https://files.test/app.zip' });
  h.listeners.request({ requestId: '2', method: 'GET', url: 'https://files.test/app.zip' });
  await h.fire();
  assert.equal(h.sent.length, 1);
  t.mock.timers.reset();

  const expired = await launch(t);
  expired.listeners.request({ requestId: '1', method: 'POST', url: 'https://files.test/old.zip' });
  await expired.wait(11 * 60_000);
  await expired.fire({ url: 'https://files.test/old.zip' });
  assert.equal(expired.sent.length, 1);
});

test('a form submission is remembered when the worker is stopped before its download starts', async t => {
  const stored = {};
  const first = await launch(t, { stored });
  first.listeners.request({ requestId: '1', method: 'POST', url: 'https://files.test/report' });
  await first.wait();
  t.mock.timers.reset();
  const second = await launch(t, { stored });
  await second.fire({ url: 'https://files.test/report', mime: 'application/pdf' });
  assert.deepEqual(second.calls, []);
});

test('container downloads use the cookies of their container', async t => {
  const h = await launch(t, { statuses: ['pending'] });
  await h.fire({ cookieStoreId: 'firefox-container-2' });
  assert.ok(h.cookieQueries.length > 0);
  assert.ok(h.cookieQueries.every(({ storeId }) => storeId === 'firefox-container-2'));
});

test('a stream response that wakes the worker is reported once the settings are loaded', async t => {
  const detected = [];
  const h = await launch(t, { settingsReady: false, frames: { 'stream-detected': (message, options) => detected.push([message.url, options.frameId]) } });
  h.listeners.headers({ tabId: 8, frameId: 3, statusCode: 200, url: 'https://media.test/v/master.m3u8',
    responseHeaders: [{ name: 'Content-Type', value: 'application/vnd.apple.mpegurl' }] });
  await h.wait();
  assert.deepEqual(detected, []);
  h.loadSettings();
  await h.wait();
  assert.deepEqual(detected, [['https://media.test/v/master.m3u8', 3]]);
});

// ---------------------------------------------------------------------------
// Context menu and page messages
// ---------------------------------------------------------------------------

const link = { menuItemId: 'download-with-dlman', linkUrl: 'https://files.test/app.zip' };

test('only a download that DLMan received is announced as sent', async t => {
  const sent = await launch(t);
  await sent.menu(link);
  assert.deepEqual(sent.toasts, [[1, 0]], 'only the top frame shows it');
  t.mock.timers.reset();

  const refused = await launch(t, { reply: { success: false, error: 'not ready' } });
  await refused.menu(link);
  assert.deepEqual(refused.calls, ['ping', 'dialog', 'notify']);
  t.mock.timers.reset();

  const offline = await launch(t, { online: false });
  await offline.menu(link);
  assert.deepEqual(offline.started, ['https://files.test/app.zip']);
  assert.deepEqual(offline.calls, ['ping']);
  t.mock.timers.reset();

  const strict = await launch(t, { online: false, settings: { fallbackToBrowser: false } });
  await strict.menu(link);
  assert.deepEqual(strict.started, []);
  assert.deepEqual(strict.calls, ['ping', 'notify']);
});

test('a private window shares the address the user chose, but no cookies', async t => {
  const h = await launch(t);
  await h.menu(link, { id: 8, url: 'https://source.test/', incognito: true });
  assert.equal(h.sent[0].url, link.linkUrl);
  assert.equal(h.sent[0].cookies, undefined);
  assert.deepEqual(h.cookieQueries, []);
});

const media = (change = {}) => ({ id: 'm', page_url: 'https://source.test/page', master_url: 'https://media.test/v.mp4', protocol: 'direct',
  variants: [{ label: '720p', url: 'https://cdn.test/720.mp4' }], cookies: 'from=page', ...change });

test('detected media is sent with the browser session of the address that is requested first', async t => {
  const h = await launch(t, { cookies: ({ url }) => [{ name: 'at', value: new URL(url).hostname, domain: 'd', path: '/' }] });
  for (const [request, expected] of [
    [{ media: media() }, 'at=media.test'], [{ media: media(), variant_index: 0 }, 'at=cdn.test'],
    [{ media: media({ protocol: 'hls' }), variant_index: 0 }, 'at=media.test'],
    [{ media: media({ protocol: 'youtube', master_url: 'https://www.youtube.com/watch?v=dQw4w9WgXcQ' }) }, undefined],
  ]) {
    const answer = h.message({ type: 'media-download', request });
    await h.wait();
    assert.deepEqual(await answer, { success: true, sent: true, error: undefined });
    assert.equal(h.sent.at(-1).media.cookies, expected);
    assert.equal(h.sent.at(-1).user_agent, navigator.userAgent);
  }
});

test('a stream cannot be sent while DLMan is closed, and the menu says so', async t => {
  const h = await launch(t, { online: false, frames: { 'get-video-at-point': () => ({ request: { media: media({ protocol: 'hls' }) } }) } });
  await h.menu({ menuItemId: 'download-video-dlman', frameId: 2 });
  assert.deepEqual(h.calls, ['ping', 'notify']);
  assert.match(h.notices[0], /not running/);

  const answer = h.message({ type: 'media-download', request: { media: media() } });
  await h.wait();
  assert.deepEqual(await answer, { success: true, sent: false, error: undefined });
  assert.deepEqual(h.started, ['https://media.test/v.mp4']);
});

test('selected links come from the clicked frame, with their own cookies', async t => {
  const asked = [];
  const h = await launch(t, {
    frames: { 'get-selected-links': (_message, options) => { asked.push(options.frameId); return { links: ['https://a.test/1.zip', 'https://b.test/2.zip'] }; } },
    cookies: ({ url, partitionKey }) => partitionKey ? [] : [{ name: 'at', value: new URL(url).hostname, domain: 'd', path: '/' }],
  });
  await h.menu({ menuItemId: 'download-selected-links', frameId: 4, frameUrl: 'https://embed.test/list' });
  assert.deepEqual(asked, [4]);
  assert.deepEqual(h.sent, [{
    urls: ['https://a.test/1.zip', 'https://b.test/2.zip'], referrer: 'https://source.test/page', user_agent: navigator.userAgent,
    items: [{ url: 'https://a.test/1.zip', referrer: 'https://embed.test/list', cookies: 'at=a.test' },
      { url: 'https://b.test/2.zip', referrer: 'https://embed.test/list', cookies: 'at=b.test' }],
  }]);
  assert.deepEqual(h.toasts, [[2, 0]]);
});

test('the links of all frames are offered in one dialog', async t => {
  const h = await launch(t, { frames: { 'get-all-links': () => ({ count: 0 }) } });
  await h.menu({ menuItemId: 'download-all-links' });
  const frame = (url, links) => h.message({ type: 'all-links', links }, { tab: { id: 8, url: 'https://source.test/page' }, url });
  await frame('https://source.test/page', ['https://a.test/1.zip', 'https://a.test/2.zip']);
  await h.wait(100);
  await frame('https://ads.test/', []);
  await frame('https://embed.test/', ['https://a.test/2.zip', 'https://b.test/3.zip']);
  await h.wait(400);
  assert.equal(h.sent.length, 1);
  assert.deepEqual(h.sent[0].urls, ['https://a.test/1.zip', 'https://a.test/2.zip', 'https://b.test/3.zip']);
  assert.deepEqual(h.toasts, [[3, 0]]);

  await h.menu({ menuItemId: 'download-all-links' });
  await h.wait(400);
  assert.equal(h.sent.length, 1);
  assert.match(h.notices.at(-1), /No downloadable links/);
});

test('early messages of the popup wait for the configured port', async t => {
  const h = await launch(t, { settingsReady: false });
  const status = h.message({ type: 'get-status' });
  await h.wait();
  assert.deepEqual(h.calls, []);
  h.loadSettings();
  await h.wait();
  assert.deepEqual(await status, { enabled: true, connected: true, connectionStatus: 'connected' });
});
