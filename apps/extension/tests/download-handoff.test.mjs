import test from 'node:test';
import assert from 'node:assert/strict';
import { handoffBrowserDownload, isTransferableUrl } from '../src/lib/download-handoff.ts';

function harness({ records = [active, active, cancelled], result = { success: true }, cancelError = false, eraseError = false } = {}) {
  const calls = [];
  const downloads = {
    search: async ({ id }) => {
      assert.equal(id, 17);
      calls.push('inspect');
      const record = records.shift();
      if (record instanceof Error) throw record;
      return record ? [record] : [];
    },
    cancel: async (id) => { assert.equal(id, 17); calls.push('cancel'); if (cancelError) throw new Error('cannot cancel'); },
    erase: async ({ id }) => { assert.equal(id, 17); calls.push('erase'); if (eraseError) throw new Error('history unavailable'); },
  };
  return { calls, run: () => handoffBrowserDownload(17, downloads, async () => {
    calls.push('submit');
    if (result instanceof Error) throw result;
    return result;
  }) };
}
const active = { state: 'in_progress', paused: false };
const complete = { state: 'complete' };
const cancelled = { state: 'interrupted', error: 'USER_CANCELED' };

test('only HTTP(S) links can leave the browser; object URLs and local files cannot be replayed', () => {
  for (const url of ['blob:https://example.com/x', 'data:application/pdf,x', 'file:///x.pdf', 'not a URL']) {
    assert.equal(isTransferableUrl(url), false, url);
  }
  assert.equal(isTransferableUrl('https://example.com/x.zip?sig=a'), true);
  assert.equal(isTransferableUrl('http://example.com/x.zip'), true);
});

test('only a positive desktop acknowledgement allows cancellation and cleanup', async () => {
  const h = harness();
  assert.equal((await h.run()).status, 'redirected');
  assert.deepEqual(h.calls, ['inspect', 'submit', 'inspect', 'cancel', 'inspect', 'erase']);
});

test('rejected, malformed or timed-out desktop replies never touch the original', async () => {
  for (const result of [{ success: false, error: 'unavailable' }, {}, null, new Error('timed out')]) {
    const h = harness({ result });
    assert.equal((await h.run()).status, 'failed');
    assert.deepEqual(h.calls, ['inspect', 'submit']);
  }
});

test('completed, paused, interrupted, removed or unreadable originals are not submitted', async () => {
  for (const record of [complete, { ...active, paused: true }, cancelled, null, new Error('unavailable')]) {
    const h = harness({ records: [record] });
    assert.equal((await h.run()).status, 'browser');
    assert.deepEqual(h.calls, ['inspect']);
  }
});

test('a transfer that completes or the user pauses during handoff keeps its history', async () => {
  for (const record of [complete, { ...active, paused: true }, cancelled, null, new Error('unavailable')]) {
    const h = harness({ records: [active, record] });
    assert.equal((await h.run()).status, 'retained');
    assert.deepEqual(h.calls, ['inspect', 'submit', 'inspect']);
  }
});

test('cancellation failure or no-op never erases history or signals a redirect', async () => {
  const failed = harness({ cancelError: true });
  assert.equal((await failed.run()).status, 'retained');
  assert.equal(failed.calls.includes('erase'), false);
  for (const record of [active, complete, { state: 'interrupted', error: 'NETWORK_FAILED' }, null, new Error('unavailable')]) {
    const h = harness({ records: [active, active, record] });
    assert.equal((await h.run()).status, 'retained');
    assert.equal(h.calls.includes('erase'), false);
  }
});

test('a history cleanup error does not undo or retry a confirmed handoff', async () => {
  const h = harness({ eraseError: true });
  assert.equal((await h.run()).status, 'redirected');
  assert.equal(h.calls.filter(x => x === 'submit').length, 1);
});