#!/usr/bin/env node
'use strict';

// Exercise production caller-owned resources; all traffic stays on the private
// loopback fixture. No live head, resource replacement or cancellation shim.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { serve, fixture, settle, within, launchBrowser } = require('./motion.cjs');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const output = process.env.EVIDENCE || process.env.SCREENSHOTS || '/tmp/resource-lifecycle';
const choose = (name, values, fallback = values) => {
  const selected = process.env[name] ? process.env[name].split(',') : fallback;
  assert(selected.length && selected.every(value => values.includes(value)), `Invalid ${name}: ${selected}`);
  return selected;
};
const engines = choose('ENGINE', ['chromium', 'webkit', 'both'], ['both']).flatMap(e => e === 'both' ? ['chromium', 'webkit'] : [e]);
const themes = choose('THEME', ['light', 'dark']);
const cases = choose('RESOURCE_CASE', ['chat', 'stale', 'work', 'projects', 'browser', 'skills']);
const viewport = process.env.RESOURCE_VIEWPORT || 'desktop';
assert(['desktop', 'phone'].includes(viewport), 'Invalid RESOURCE_VIEWPORT');
const layout = view => ({ tiles: [{ key: 2, columns: [{ key: 3, view }], cursor: 0,
  active: 3, used: 3, back: [], forward: [], stack: 0, minimized: false }], focus: 0, next: 4, full: false });
const savedMessage = text => ({ id: 'saved-one', text, created_at: 1,
  meta: { workspace: 'fixture-workspace', channel: 'fixture-channel', channel_name: 'resource-fixture',
    ts: '1.0', user: 'fixture-user', user_name: 'Fixture User' } });
const rpcResponse = (page, method, done) => page.waitForResponse(response => {
  const request = response.request();
  if (new URL(response.url()).pathname !== '/api/v1/memex/rpc' || request.method() !== 'POST') return false;
  const body = request.postDataJSON();
  return body.method === method && (done === undefined || body.params.done === done);
});
async function clickRpc(page, label, method, done) {
  const response = rpcResponse(page, method, done);
  await page.getByRole('button', { name: label, exact: true }).click();
  await (await response).finished();
  await settle(page);
}

const holdNext = state => new Promise(resolve => { state.onHeld = resolve; state.hold = true; });

async function chat(f, state, stale) {
  const { page } = f;
  const step = name => { f.phase = name; console.log(`  ${name}`); };
  if (stale) {
    step('held false -> Completed: observe baseline serial fetch policy');
    // The baseline framework serializes fetches within this owner: the true
    // request starts only after false finishes. Preserve that behavior rather
    // than claiming stronger cancellation/concurrent stale-result guarantees.
    // Wait for the route itself to hold the request: a request event can
    // reach the test before its route handler has run.
    const requested = holdNext(state);
    await page.getByRole('button', { name: 'Saved', exact: true }).click();
    await requested;
    assert(state.held, 'old false response is held by the private route');
    await page.getByRole('button', { name: 'Completed', exact: true }).click();
    await settle(page);
    assert.equal(state.calls.filter(call => call.method === 'memex.chat.saved' && call.params.done).length, 0,
      'baseline serial policy: new dependency is queued behind the pending fetch');
    const oldResponse = rpcResponse(page, 'memex.chat.saved', false);
    const completed = rpcResponse(page, 'memex.chat.saved', true);
    await state.held.fulfill({ status: 500, json: { error: 'STALE response must not replace Completed' } });
    state.held = null;
    await (await oldResponse).finished();
    await (await completed).finished();
    await settle(page);
    assert.equal(await page.getByText('STALE response must not replace Completed', { exact: true }).count(), 0,
      'queued dependency recovers to Completed after the old error; no stronger transient/cancellation claim');
    await page.getByText('Nothing completed yet.', { exact: true }).waitFor();
    step('hold old owner false request across unmount/remount');
    const nextFalse = holdNext(state);
    await page.getByRole('button', { name: 'In progress', exact: true }).click();
    await nextFalse;
    assert(state.held, 'old owner has another held false query');
  } else {
    step('Saved false, action tick refetch, true, error and recovery');
    await clickRpc(page, 'Saved', 'memex.chat.saved', false);
    await page.getByText('Initial saved resource', { exact: true }).waitFor();
    await page.getByRole('button', { name: 'In progress', exact: true }).evaluate(el => { window.__savedTab = el; });
    const refreshed = rpcResponse(page, 'memex.chat.saved', false);
    await clickRpc(page, 'Mark complete', 'memex.chat.save');
    await (await refreshed).finished();
    await page.getByText('Tick-refetched saved resource', { exact: true }).waitFor();
    assert.deepEqual(state.saves, [{ id: 'saved-one', done: true }]);
    assert(await page.evaluate(() => window.__savedTab.isConnected), 'tick refetch does not remount Saved');
    await clickRpc(page, 'Completed', 'memex.chat.saved', true);
    await page.getByText('Nothing completed yet.', { exact: true }).waitFor();
    state.reject = true;
    await clickRpc(page, 'In progress', 'memex.chat.saved', false);
    await page.getByText('Resource lifecycle fixture error', { exact: true }).waitFor();
    await clickRpc(page, 'Completed', 'memex.chat.saved', true);
    await page.getByText('Nothing completed yet.', { exact: true }).waitFor();
    assert.equal(await page.getByText('Resource lifecycle fixture error', { exact: true }).count(), 0);
    await clickRpc(page, 'In progress', 'memex.chat.saved', false);
    await page.getByText('Tick-refetched saved resource', { exact: true }).waitFor();
  }
  // A different pane disposes the Saved owner. A new Saved starts at false,
  // fetches fresh data, and cannot reuse the previous owner's result/error.
  step('remount fetches fresh false independently');
  await page.getByRole('button', { name: 'In progress', exact: true }).evaluate(el => { window.__oldSavedTab = el; });
  await clickRpc(page, 'Unreads', 'memex.chat.unreads');
  await page.getByText("You're all caught up.", { exact: true }).waitFor();
  assert(await page.evaluate(() => !window.__oldSavedTab.isConnected), 'old Saved owner DOM detached');
  state.remount = true;
  const before = state.calls.filter(call => call.method === 'memex.chat.saved').length;
  await clickRpc(page, 'Saved', 'memex.chat.saved', false);
  await page.getByText('Fresh remounted saved resource', { exact: true }).waitFor();
  assert.equal(state.calls.filter(call => call.method === 'memex.chat.saved').length, before + 1);
  if (stale) {
    step('release disposed owner response after fresh owner rendered');
    const disposed = rpcResponse(page, 'memex.chat.saved', false);
    await state.held.fulfill({ status: 500, json: { error: 'Disposed owner must not replace fresh Saved' } });
    state.held = null;
    await (await disposed).finished();
    await settle(page);
    assert.equal(await page.getByText('Disposed owner must not replace fresh Saved', { exact: true }).count(), 0);
    await page.getByText('Fresh remounted saved resource', { exact: true }).waitFor();
  }
  for (const method of ['channels', 'people', 'sections', 'threads'])
    assert(state.calls.some(call => call.method === `memex.chat.${method}`), `startup ${method} was mocked`);
  const saved = state.calls.filter(call => call.method === 'memex.chat.saved');
  assert(saved.some(call => call.params.done === false) && saved.some(call => call.params.done === true));
  for (const call of saved) assert.deepEqual(Object.keys(call.params), ['done']);
}

async function closed(f, state, kind) {
  const { page } = f;
  const label = kind === 'work' ? 'Show closed work' : 'Show done and dropped projects';
  const toggle = page.getByRole('switch', { name: label, exact: true });
  assert.equal(await toggle.getAttribute('aria-checked'), 'false');
  assert.equal(state.closed, 0, 'closed=false does not fetch the closed list');
  const turnOn = async () => {
    const response = page.waitForResponse(response => {
      const url = new URL(response.url());
      return url.pathname === `/api/v1/${kind}` && url.searchParams.get('closed') === 'true';
    });
    await toggle.click();
    await (await response).finished();
    await settle(page);
    assert.equal(await toggle.getAttribute('aria-checked'), 'true');
  };
  await turnOn();
  assert.equal(state.closed, 1);
  await toggle.click();
  await settle(page);
  assert.equal(await toggle.getAttribute('aria-checked'), 'false');
  assert.equal(state.closed, 1, 'turning off clears locally without another closed query');
  await turnOn();
  assert.equal(state.closed, 2, 'turning on again reruns the tracked resource');
  f.phase = 'closed-list cold reload';
  await f.reload({ waitUntil: 'domcontentloaded' });
  await toggle.waitFor();
  await settle(page);
  assert.equal(await toggle.getAttribute('aria-checked'), 'false', 'fresh owner starts closed=false');
  assert.equal(state.closed, 2, 'fresh disabled owner does not fetch closed data');
}

async function browserPolicy(f, state) {
  const { page } = f;
  f.phase = 'realm browser policy survives saves without authority controls';
  await page.getByRole('checkbox', { name: 'Enable browser access', exact: true }).check();
  await page.getByLabel('Blocked', { exact: true }).fill('*.private.test');
  await page.getByLabel('Read only', { exact: true }).fill('example.org');
  await page.getByRole('checkbox', { name: 'Allow JavaScript evaluation', exact: true }).check();
  await page.getByRole('button', { name: 'Save browser policy', exact: true }).click();
  await page.getByRole('status').filter({ hasText: 'Browser policy saved' }).waitFor();
  assert.deepEqual(state.browserPolicy, { enabled: true, deny: ['*.private.test'], readOnly: ['example.org'], eval: true });
  await page.reload();
  await page.getByRole('checkbox', { name: 'Enable browser access', exact: true }).waitFor();
  assert.equal(await page.getByLabel('Blocked', { exact: true }).inputValue(), '*.private.test');
  assert.equal(await page.getByRole('checkbox', { name: 'Enable browser access', exact: true }).isChecked(), true);
  await page.screenshot({ path: path.join(output, `${f.theme}-browser-policy-${viewport}.png`), fullPage: true });
  assert(!f.requests.some(r => r.includes('/authority/')), 'retired authority routes are not used');
}

async function skills(f, state) {
  const { page } = f;
  f.phase = 'versioned skill edit, rejected proposal, usage refresh and historical restore';
  const row = page.locator('article').filter({ has: page.getByRole('heading', { name: 'Fixture skill', exact: true }) });
  await row.getByRole('button', { name: 'Edit or view history', exact: true }).click();
  const instructions = row.getByPlaceholder('1. …', { exact: true });
  await instructions.fill('Edited synthetic instructions');
  await instructions.evaluate(el => { window.__skillDraft = el; });
  state.skillUses++;
  await page.getByRole('button', { name: 'Refresh', exact: true }).click();
  await row.getByText('4 uses in 30 days', { exact: false }).waitFor();
  assert(await instructions.evaluate(el => el === window.__skillDraft), 'usage refresh must retain the open editor');
  assert.equal(await instructions.inputValue(), 'Edited synthetic instructions');
  await row.getByRole('button', { name: 'Propose change', exact: true }).click();
  await row.getByText('Enter a reason for the change.', { exact: true }).waitFor();
  await row.getByLabel('Reason for change or restore', { exact: true }).fill('Synthetic versioned change');
  await row.getByRole('button', { name: 'Propose change', exact: true }).click();
  await row.getByText('Fixture stale skill version', { exact: true }).waitFor();
  assert.equal(await instructions.inputValue(), 'Edited synthetic instructions', 'rejected proposal retains draft');
  await row.getByRole('button', { name: 'Propose change', exact: true }).click();
  await page.getByRole('status').filter({ hasText: 'Change submitted' }).waitFor();
  assert.equal(state.skillWrites[1].body.expected_version, 2);
  assert.equal(state.skillWrites[1].body.skill.body, 'Edited synthetic instructions');
  assert.equal(state.skillWrites[1].body.previous.body, state.skill.body, 'proposal does not mutate the saved version');
  await row.getByRole('button', { name: 'Edit or view history', exact: true }).click();
  await row.locator('summary').filter({ hasText: 'v1' }).click();
  await row.getByLabel('Reason for change or restore', { exact: true }).fill('Restore synthetic history');
  await row.getByRole('button', { name: 'Restore v1', exact: true }).click();
  await row.getByRole('button', { name: 'Edit or view history', exact: true }).waitFor();
  assert.deepEqual(state.skillWrites[2], { action: 'restore', body: { version: 1, expected_version: 2, reason: 'Restore synthetic history' } });
  await page.screenshot({ path: path.join(output, `${f.theme}-skills-${viewport}.png`), fullPage: true });
}

async function check(browser, origin, engine, theme, kind) {
  let f;
  const state = { calls: [], saves: [], closed: 0, reject: false, hold: false, held: null, remount: false,
    project: { id: 'widget', realm: 'home', version: 1, title: 'Widget project', status: 'active', state: 'quiet',
      labels: [], created_at: 1, updated_at: 1,
    } };
  const label = `${engine}-${theme}-${kind}${viewport === 'phone' ? '-phone' : ''}`;
  const directory = path.join(output, label);
  fs.mkdirSync(directory, { recursive: true });
  const isChat = kind === 'chat' || kind === 'stale';
  const isSettings = kind === 'browser' || kind === 'skills';
  console.log(`START ${label}`);
  try {
    await within(label, async () => {
      f = await fixture(browser, origin, viewport === 'phone' ? { width: 390, height: 844 } : { width: 1440, height: 1000 }, theme,
        { choice: 'off', effective: 'off', os: 'no-preference' }, progress => { f = progress; }, {}, {
          path: isChat ? '/chat' : isSettings ? `/settings/${kind}` : `/${kind}`, instrumentation: false,
          ready: isChat ? 'input[placeholder="Filter conversations"]' : kind === 'browser' ? 'textarea' : kind === 'skills' ? 'article h3' : '[role="switch"]',
          layout: layout(isChat ? { view: 'chat' } : isSettings ? { view: 'settings', section: kind } : { view: kind, id: '' }),
          setup: async ({ context }) => {
            if (kind === 'skills') {
              state.skill = { name: 'Fixture skill', description: 'Use on synthetic fixtures', body: 'Saved synthetic instructions', applies_to: [], enabled: true };
              state.skillUses = 3;
              state.skillWrites = [];
              await context.route('**/api/v1/skills**', async route => {
                const request = route.request(), url = new URL(request.url());
                assert.equal(url.origin, origin);
                if (request.method() === 'GET') return route.fulfill({ json: { pending: [], skills: [{ skill: state.skill,
                  version: 2, uses_30d: state.skillUses, last_used: null,
                  history: [{ version: 1, skill: { ...state.skill, body: 'Historical synthetic instructions' }, session: null, reason: 'Initial fixture', at: 1 }] }] } });
                const action = url.pathname.split('/').at(-1), body = request.postDataJSON();
                state.skillWrites.push({ action, body });
                if (state.skillWrites.length === 1) return route.fulfill({ status: 409, json: { error: 'Fixture stale skill version' } });
                await route.fulfill({ json: { submitted: true } });
              });
            }
            if (kind === 'browser') {
              state.browserPolicy = { enabled: false, deny: [], readOnly: [], eval: false };
              await context.route('**/api/v1/settings/browser**', async route => {
                if (route.request().method() === 'PUT') state.browserPolicy = route.request().postDataJSON();
                await route.fulfill({ json: state.browserPolicy });
              });
            }
            await context.route('**/api/v1/memex/rpc**', async route => {
              const request = route.request();
              if (new URL(request.url()).origin !== origin) return route.fallback();
              assert.equal(request.method(), 'POST');
              const body = request.postDataJSON();
              if (!body.method.startsWith('memex.chat.')) return route.fallback();
              state.calls.push(body);
              let json = [];
              switch (body.method) {
                case 'memex.chat.channels': case 'memex.chat.people': case 'memex.chat.threads':
                case 'memex.chat.unreads': break;
                case 'memex.chat.sections': json = {}; break;
                case 'memex.chat.save': state.saves.push(body.params); json = {}; break;
                case 'memex.chat.saved':
                  assert.equal(typeof body.params.done, 'boolean');
                  if (state.hold && !body.params.done) { state.hold = false; state.held = route; state.onHeld(); return; }
                  if (state.reject) { state.reject = false; return route.fulfill({ status: 500,
                    json: { error: 'Resource lifecycle fixture error' } }); }
                  json = body.params.done ? [] : [savedMessage(state.remount ? 'Fresh remounted saved resource' :
                    state.saves.length ? 'Tick-refetched saved resource' : 'Initial saved resource')];
                  break;
                default: throw new Error(`Unmocked chat RPC: ${body.method}`);
              }
              await route.fulfill({ json });
            });
          if (!isChat && !isSettings) await context.route(`**/api/v1/${kind}**`, async route => {
              const request = route.request(), url = new URL(request.url());
              if (url.origin !== origin || url.pathname !== `/api/v1/${kind}`) return route.fallback();
              assert.equal(request.method(), 'GET');
              if (url.searchParams.get('closed') === 'true') state.closed++;
              state.calls.push({ method: 'GET', url: url.pathname + url.search });
              await route.fulfill({ json: [] });
            });
          },
        });
      if (isChat) await chat(f, state, kind === 'stale');
      else if (kind === 'browser') await browserPolicy(f, state);
      else if (kind === 'skills') await skills(f, state);
      else await closed(f, state, kind);
      assert.deepEqual(f.errors, [], 'no external traffic, UI crashes or runtime errors');
    });
    console.log(`PASS ${label}`);
    return true;
  } catch (error) {
    console.error(`FAIL ${label}: ${error.stack || error}`);
    if (f?.page) await f.page.screenshot({ path: path.join(directory, 'failure.png') }).catch(() => {});
    return false;
  } finally {
    fs.writeFileSync(path.join(directory, 'evidence.json'), JSON.stringify({ calls: state.calls,
      saves: state.saves, skillWrites: state.skillWrites, closed: state.closed, phase: f?.phase,
      errors: f?.errors, console: f?.consoleMessages, requests: f?.requests,
      navigation: f?.navigation?.ledger, rawPageErrors: f?.navigation?.rawPageErrors }, null, 2));
    await f?.context.close();
  }
}

(async () => {
  const { server, origin } = await serve();
  let passed = 0, failed = 0;
  try {
    for (const engine of engines) {
      const browser = await launchBrowser(playwright, engine);
      try {
        for (const theme of themes) for (const kind of cases) {
          if (await check(browser, origin, engine, theme, kind)) passed++; else failed++;
        }
      } finally { await browser.close(); }
    }
  } finally { server.close(); }
  console.log(`COHORT resource-lifecycle passed=${passed} failed=${failed} total=${passed + failed}; no retries`);
  if (failed) process.exitCode = 1;
})().catch(error => { console.error(error); process.exitCode = 1; });
