import test from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { useSources } from './source-hooks.mjs';

useSources();
const { DlmanClient, getDlmanClient, resetDlmanClient } = await import('../src/lib/api-client.ts');
const { matchesPatterns, isDownloadableUrl } = await import('../src/lib/utils.ts');

test('the first caller does not decide about the port and callbacks of everyone else', t => {
  t.after(resetDlmanClient);
  const early = getDlmanClient();
  assert.equal(early.options.port, 7899);
  let closed = 0;
  early.disconnect = () => { closed++; };

  const onConnect = () => {};
  const configured = getDlmanClient({ port: 8431, onConnect });
  assert.notEqual(configured, early);
  assert.equal(configured.options.port, 8431);
  assert.equal(closed, 1, 'the connection to the wrong port must not stay open');

  // Without a port, or with the same one, the connected client stays in use.
  assert.equal(getDlmanClient(), configured);
  assert.equal(getDlmanClient({ port: 8431 }), configured);
  assert.equal(getDlmanClient({ port: undefined }), configured);
  assert.equal(configured.options.onConnect, onConnect);
  assert.equal(configured.options.port, 8431);

  // Callbacks are kept when the port changes, and added to an existing client.
  const onDisconnect = () => {};
  assert.equal(getDlmanClient({ port: 8431, onDisconnect }), configured);
  const moved = getDlmanClient({ port: 9000 });
  assert.equal(moved.options.onConnect, onConnect);
  assert.equal(moved.options.onDisconnect, onDisconnect);
});

test('a handoff is undecided only while the app cannot answer', async t => {
  const requests = [];
  const server = createServer((request, response) => {
    requests.push(`${request.method} ${request.url}`);
    response.setHeader('content-type', 'application/json');
    if (request.url.includes('unknown')) { response.statusCode = 404; response.end(); return; }
    if (request.url.includes('broken')) { response.statusCode = 500; response.end(); return; }
    response.end(request.method === 'GET' ? '{"status":"accepted"}' : '{"success":true}');
  });
  await new Promise((resolve) => server.listen(0, 'localhost', resolve));
  const client = new DlmanClient({ port: server.address().port });
  assert.equal(await client.handoffStatus('h1'), 'accepted');
  assert.equal(await client.handoffStatus('unknown'), 'rejected');
  assert.equal(await client.handoffStatus('broken'), undefined);
  await client.withdrawHandoff('h1');
  assert.deepEqual(requests, ['GET /api/handoffs/h1', 'GET /api/handoffs/unknown', 'GET /api/handoffs/broken', 'POST /api/handoffs/h1/withdraw']);
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
  assert.equal(await client.handoffStatus('h1'), undefined);
  await client.withdrawHandoff('h1');
});

test('patterns match whole endings and may contain any character', () => {
  assert.equal(isDownloadableUrl('https://files.test/a.ZIP?x=1#y', ['*.zip']), true);
  assert.equal(isDownloadableUrl('https://files.test/a.zip/view', ['*.zip']), false);
  assert.equal(isDownloadableUrl('https://files.test/azip', ['*.zip']), false);
  assert.equal(matchesPatterns('report.c++', ['*.c++']), true);
  assert.equal(matchesPatterns('part1.rar', ['part?.rar']), true);
  assert.equal(matchesPatterns('', ['*.zip']), false);
});
