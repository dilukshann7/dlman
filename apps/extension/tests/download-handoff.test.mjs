import test from 'node:test';
import assert from 'node:assert/strict';
import { handoffBrowserDownload, HANDOFF_PATIENCE, isTransferableUrl, reviewHandoff } from '../src/lib/download-handoff.ts';

// Without a handoff id, the desktop is an older version that reports nothing.
function harness({ records = [active, active, cancelled], result = { success: true }, cancelError = false } = {}) {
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
    erase: async () => { calls.push('erase'); },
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

test('an opened dialog leaves the original alone until the desktop decides', async () => {
  const h = harness({ records: [active, { ...active, startTime: 'then' }], result: { success: true, handoff_id: 'h1' } });
  assert.deepEqual(await h.run(), { status: 'offered', handoff: 'h1', startTime: 'then' });
  assert.deepEqual(h.calls, ['inspect', 'submit', 'inspect']);
});

test('an older desktop replaces the original, which stays in the list to be retried', async () => {
  const h = harness();
  assert.equal((await h.run()).status, 'redirected');
  assert.deepEqual(h.calls, ['inspect', 'submit', 'inspect', 'cancel', 'inspect']);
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

test('a download the user pauses or ends during the handoff is left to the browser', async () => {
  for (const record of [{ ...active, paused: true }, cancelled, null, new Error('unavailable')]) {
    const h = harness({ records: [active, record], result: { success: true, handoff_id: 'h1' } });
    assert.equal((await h.run()).status, 'retained');
    assert.deepEqual(h.calls, ['inspect', 'submit', 'inspect']);
  }
});

test('a file the browser finished during the handoff takes the offer back', async () => {
  for (const record of [complete, { ...active, bytesReceived: 9, totalBytes: 9 }]) {
    const h = harness({ records: [active, record], result: { success: true, handoff_id: 'h1' } });
    assert.deepEqual(await h.run(), { status: 'finished', handoff: 'h1' });
    assert.deepEqual(h.calls, ['inspect', 'submit', 'inspect']);
  }
  const empty = harness({ records: [active, { ...active, bytesReceived: 0, totalBytes: 0 }], result: { success: true, handoff_id: 'h1' } });
  assert.equal((await empty.run()).status, 'offered');
});

test('cancellation failure or no-op never signals a redirect', async () => {
  const failed = harness({ cancelError: true });
  assert.equal((await failed.run()).status, 'retained');
  for (const record of [active, complete, { state: 'interrupted', error: 'NETWORK_FAILED' }, null, new Error('unavailable')]) {
    const h = harness({ records: [active, active, record] });
    assert.equal((await h.run()).status, 'retained');
    assert.equal(h.calls.includes('erase'), false);
  }
});

// ---------------------------------------------------------------------------
// Waiting for the desktop's decision
// ---------------------------------------------------------------------------

const held = { ...active, paused: true, startTime: 'then' };
const record = { id: 17, startTime: 'then', handoff: 'h1', port: 1, offered: 1000, paused: true };

/** A browser with one download, and a desktop that answers with `status`. */
function review(item, status, { change = {}, options = { now: 2000 }, resumeError = false, cancelError = false, eraseError = false } = {}) {
  const calls = [];
  const downloads = {
    search: async () => { if (item instanceof Error) throw item; return item ? [item] : []; },
    resume: async (id) => { calls.push('resume ' + id); if (resumeError) throw new Error('cannot resume'); },
    cancel: async (id) => { calls.push('cancel ' + id); if (cancelError) throw new Error('cannot cancel'); item = { ...item, ...cancelled }; },
    erase: async ({ id }) => { calls.push('erase ' + id); if (eraseError) throw new Error('history unavailable'); },
  };
  const desktop = {
    status: async () => { calls.push('status'); return status; },
    withdraw: async () => { calls.push('withdraw'); },
  };
  return reviewHandoff({ ...record, ...change }, downloads, desktop, options).then((outcome) => ({ outcome, calls }));
}

test('the original is removed only after the desktop really took over', async () => {
  assert.deepEqual(await review(held, 'accepted'), { outcome: 'accepted', calls: ['status', 'cancel 17', 'erase 17'] });
  // A history cleanup error does not undo or repeat it.
  assert.equal((await review(held, 'accepted', { eraseError: true })).outcome, 'accepted');
  // The connection may have ended while paused. That entry is not ours to erase.
  const lost = await review({ ...held, state: 'interrupted', error: 'NETWORK_FAILED' }, 'accepted');
  assert.deepEqual(lost, { outcome: 'accepted', calls: ['status'] });
  assert.deepEqual((await review(held, 'accepted', { cancelError: true })).calls, ['status', 'cancel 17']);
});

test('an undecided or briefly unreachable desktop changes nothing', async () => {
  for (const status of ['pending', undefined]) {
    assert.deepEqual(await review(held, status), { outcome: undefined, calls: ['status'] });
  }
  assert.deepEqual(await review(new Error('unavailable'), 'accepted'), { outcome: undefined, calls: [] });
});

test('the browser continues with a download that the desktop does not take', async () => {
  assert.deepEqual(await review(held, 'rejected'), { outcome: 'returned', calls: ['status', 'resume 17'] });
  assert.deepEqual(await review(held, undefined, { options: { now: 2000, unreachable: true } }), { outcome: 'returned', calls: ['status', 'resume 17'] });
  assert.deepEqual(await review(held, 'pending', { options: { now: 1000 + HANDOFF_PATIENCE } }),
    { outcome: 'returned', calls: ['status', 'withdraw', 'resume 17'] });
  // Never paused, so there is nothing to continue.
  assert.deepEqual(await review({ ...held, paused: false }, 'rejected', { change: { paused: false } }), { outcome: 'returned', calls: ['status'] });
  // Its connection ended meanwhile.
  const lost = { ...held, state: 'interrupted', paused: false, error: 'NETWORK_FAILED' };
  assert.equal((await review(lost, 'rejected')).outcome, 'returned');
  assert.equal((await review(lost, 'rejected', { resumeError: true })).outcome, 'stopped');
});

test('whatever the user does with the original in the browser is respected', async () => {
  for (const [item, change] of [
    [{ ...held, paused: false }],                            // continued
    [held, { paused: false }],                               // paused by the user
    [{ ...held, ...cancelled }], [{ ...held, ...cancelled, paused: false }],
    [undefined],                                             // removed from the list
    [{ ...held, startTime: 'later' }],                       // another download with this id
  ]) assert.deepEqual(await review(item, 'accepted', { change }), { outcome: 'kept', calls: [] });
});

test('a file completed in the browser takes the offer back', async () => {
  assert.deepEqual(await review({ ...complete, startTime: 'then' }, 'pending', { change: { paused: false } }), { outcome: 'finished', calls: ['withdraw'] });
  // The browser saves a completely received file only when it may continue.
  assert.deepEqual(await review({ ...held, bytesReceived: 5, totalBytes: 5 }, 'pending'), { outcome: 'finished', calls: ['withdraw', 'resume 17'] });
});
