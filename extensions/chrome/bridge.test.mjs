import test from 'node:test';
import assert from 'node:assert/strict';
import { Bridge, frames } from './bridge.mjs';

test('large replies round-trip through bounded UTF-8 frames', () => {
  const reply = { id: 8, result: '🌍'.repeat(300000) };
  const chunks = [...frames(reply)];
  assert.ok(chunks.length > 1 && chunks.every(c => Buffer.byteLength(JSON.stringify(c)) < 1048576));
  assert.deepEqual(JSON.parse(chunks.map(c => c.chunk).join('')), reply);
});

function fake() {
  const tab = { id: 8, windowId: 1, groupId: -1, url: 'https://example.org/', status: 'complete' };
  const calls = [];
  const api = {
    windows: { getLastFocused: async () => ({ id: 1 }) },
    tabs: {
      get: async () => tab,
      create: async ({ url }) => Object.assign(tab, { url }),
      group: async () => (tab.groupId = 12)
    },
    tabGroups: { update: async () => {} },
    scripting: { executeScript: async () => [{ result: { text: 'hello' } }] },
    debugger: {
      attach: async (_, version) => calls.push(version),
      detach: async () => calls.push('detach'),
      sendCommand: async (_, command, args) => {
        calls.push(command);
        if (command === 'Page.captureScreenshot') return { data: args.format };
        if (command === 'Accessibility.getFullAXTree') return { nodes: [
          { nodeId: '1', backendDOMNodeId: 42, role: { value: 'textbox' },
            name: { value: 'Password' }, value: { value: 'secret' }, childIds: ['2'] },
          { nodeId: '2', role: { value: 'StaticText' }, name: { value: 'secret' } }
        ] };
        return {};
      }
    }
  };
  const bridge = new Bridge(api);
  const rpc = (method, params = {}, policy = {}, session = 'a') => bridge.reply({
    id: 1, worker: 'dev', session, method, params: { tabId: tab.id, ...params }, policy
  });
  const open = () => rpc('browser_tabs', { action: 'open', url: tab.url });
  return { bridge, rpc, open, calls, tab };
}

test('only granted tabs are visible; handover, detach and incognito', async () => {
  const { rpc, bridge, tab } = fake();
  assert.deepEqual((await rpc('browser_tabs')).result.tabs, []);
  assert.match((await rpc('browser_attach')).error, /No lease/);
  tab.incognito = true;
  await assert.rejects(bridge.give(tab.id, 'a'));
  tab.incognito = false;
  await bridge.give(tab.id, 'a');
  assert.equal((await rpc('browser_read')).result.text, 'hello');
  assert.match((await rpc('browser_read', {}, {}, 'b')).error, /No lease/);
  assert.equal((await rpc('browser_detach')).error, null);
  assert.match((await rpc('browser_read')).error, /No lease/);
});

test('leaving the group or releasing the session revokes access', async () => {
  const { rpc, open, tab, calls } = fake();
  await open();
  await rpc('browser_attach');
  assert.deepEqual(calls, ['1.3', 'Network.enable']);
  tab.groupId = -1;
  assert.match((await rpc('browser_snapshot')).error, /group/);
  assert.equal(calls.at(-1), 'detach');
  await open();
  await rpc('release');
  assert.match((await rpc('browser_read')).error, /No lease/);
});

test('policy follows current and pending URLs and explicit destinations', async () => {
  const { rpc, tab, open, calls } = fake();
  const policy = { deny: ['*.private.test'], readOnly: ['example.org'] };
  await open();
  assert.match((await rpc('browser_eval')).error, /disabled/);
  assert.match((await rpc('browser_act', { action: 'press', key: 'Enter' }, policy)).error, /Read-only/);
  assert.equal((await rpc('browser_read', {}, policy)).origin, 'https://example.org');
  tab.url = 'https://public.test/';
  tab.pendingUrl = 'https://bank.private.test./';
  assert.match((await rpc('browser_read', {}, policy)).error, /denied/);
  const url = tab.pendingUrl;
  delete tab.pendingUrl;
  assert.match((await rpc('browser_act', { action: 'navigate', url }, policy)).error, /denied/);
  assert.deepEqual(calls, []);
});

test('AX refs omit editable content, persist for a node and expire on navigation', async () => {
  const { rpc, open, calls } = fake();
  await open();
  const snapshot = await rpc('browser_snapshot');
  assert.ok(!JSON.stringify(snapshot).includes('secret'));
  const params = { action: 'type', ref: snapshot.result.nodes[0].ref, text: 'hello' };
  assert.equal((await rpc('browser_act', params)).error, null);
  assert.deepEqual(calls.slice(-2), ['DOM.focus', 'Input.insertText']);
  assert.equal((await rpc('browser_snapshot')).result.nodes[0].ref, params.ref);
  await rpc('browser_act', { action: 'navigate', url: 'https://example.org/next' });
  assert.match((await rpc('browser_act', params)).error, /Unknown ref/);
  assert.deepEqual((await rpc('browser_screenshot')).result, { base64: 'jpeg' });
});
