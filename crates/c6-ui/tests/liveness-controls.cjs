#!/usr/bin/env node
'use strict';

const assert = require('node:assert/strict');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const { serve, fixture, within, launchBrowser, session } = require('./motion.cjs');
const motion = { choice: 'off', effective: 'off', os: 'no-preference' };

async function childStrip(browser, origin, width) {
  const f = await fixture(browser, origin, { width, height: 1000 }, 'light', motion, () => {}, {}, {
    ready: 'textarea', instrumentation: false,
    setup: async ({ context }) => {
      await context.route('**/api/v1/sessions/parent', route => route.fulfill({ json: {
        session: { ...session(), parent_id: 'synthetic-lead', parent_call_id: 'synthetic-call' },
        worker_name: 'Fixture', worker_online: true, queued: [],
      } }));
    },
  });
  try {
    assert.equal(await f.page.locator('[data-session-updates]').count(), 0, 'subagents do not offer scheduled updates');
    assert.deepEqual(f.errors, []);
  } finally { await f.context.close(); }
}

async function updates(browser, origin, width) {
  const writes = [];
  const goal = { text: 'Finish the synthetic task', state: 'active', turns: 2, max_turns: 10,
    deadline: 2000000000000, why: '', left: 'Run the remaining checks', created_at: 1, updated_at: 1 };
  let schedule = { every_minutes: 30, next_due_at: 1900000000000, last_update_at: null };
  let arrived, release, reject = false;
  const pending = () => new Promise(resolve => { arrived = resolve; });
  const f = await fixture(browser, origin, { width, height: 1000 }, 'light', motion, () => {}, {}, {
    ready: 'textarea', instrumentation: false,
    setup: async ({ context }) => {
      await context.route('**/api/v1/sessions/parent', route => route.fulfill({ json: {
        session: { ...session(), goal, updates: schedule }, worker_name: 'Fixture', worker_online: true, queued: [],
      } }));
      await context.route('**/api/v1/sessions/parent/updates', async route => {
        const method = route.request().method();
        if (method === 'GET') return route.fulfill({ json: schedule });
        const body = method === 'PUT' ? route.request().postDataJSON() : null;
        writes.push({ method, body });
        if (reject) return route.fulfill({ status: 400, json: { error: 'Fixture updates rejected' } });
        await new Promise(resolve => { release = resolve; arrived(); });
        schedule = method === 'DELETE' ? null : { ...schedule, every_minutes: body.every_minutes };
        return route.fulfill(method === 'DELETE' ? { status: 204 } : { json: schedule });
      });
    },
  });
  try {
    const page = f.page, area = page.locator('textarea').first();
    // The strip reads the live session list, not the detail endpoint.
    await f.setState('idle', { goal, updates: schedule });
    const strip = page.locator('[data-session-updates]');
    await strip.getByRole('status').filter({ hasText: 'updates every 30 min' }).waitFor();
    await page.locator('[data-goal]').getByText(goal.text, { exact: true }).waitFor();
    const bounds = await strip.boundingBox();
    assert(bounds.x >= 0 && bounds.x + bounds.width <= width + 1, 'updates and goal fit the viewport');
    await area.fill('/updates 4');
    await page.getByRole('button', { name: /^Send(?: \(Enter\))?$/ }).click();
    await page.getByText('Use /updates with 5–720 minutes', { exact: false }).waitFor();
    assert.equal(await area.inputValue(), '/updates 4');
    assert.equal(writes.length, 0);
    let request = pending();
    await area.fill('/updates 15');
    await page.getByRole('button', { name: /^Send(?: \(Enter\))?$/ }).click();
    await request;
    assert.equal(await strip.getByRole('button', { name: 'Turn off periodic updates' }).isDisabled(), true);
    // An in-flight settings response cannot erase newer composer input.
    await area.fill('Keep this unsent text');
    release();
    await f.setState('idle', { goal, updates: { ...schedule, every_minutes: 15 } });
    await strip.getByText('updates every 15 min', { exact: false }).waitFor();
    assert.equal(await area.inputValue(), 'Keep this unsent text');
    reject = true;
    await strip.getByRole('button', { name: 'Turn off periodic updates' }).click();
    await page.getByText('Fixture updates rejected', { exact: false }).waitFor();
    assert.equal(await strip.getByRole('button', { name: 'Turn off periodic updates' }).isEnabled(), true);
    reject = false;
    request = pending();
    await strip.getByRole('button', { name: 'Turn off periodic updates' }).click();
    await request;
    release();
    await f.setState('idle', { goal, updates: null });
    await strip.waitFor({ state: 'detached' });
    await page.locator('[data-goal]').getByText(goal.text, { exact: true }).waitFor();
    assert.equal(await area.inputValue(), 'Keep this unsent text');
    assert.deepEqual(writes, [{ method: 'PUT', body: { every_minutes: 15 } },
      { method: 'DELETE', body: null }, { method: 'DELETE', body: null }]);
    assert(!f.requests.some(request => /^POST .*\/(messages|interrupt)$/.test(request)), 'updates do not inject ordinary input or interrupt');
    assert(!f.consoleMessages.some(message => /bad live event/.test(message.text)), 'live goal/update rows must decode');
    assert.deepEqual(f.errors, []);
  } finally { if (release) release(); await f.context.close(); }
}

async function settings(browser, origin, width) {
  const saved = {
    liveness_tree_silence_seconds: 83,
    liveness_process_sample_seconds: 37, liveness_process_stall_seconds: 617, liveness_escalate_seconds: 923,
    claude_code_trim_at: 123456 };
  const writes = [];
  const f = await fixture(browser, origin, { width, height: 1000 }, 'light', motion, () => {}, {}, {
    path: '/settings/agents', ready: 'label:has-text("Tree silence before reporting pending work (seconds)") input', instrumentation: false,
    layout: { tiles: [{ key: 2, columns: [{ key: 3, view: { view: 'settings', section: 'agents' } }],
      cursor: 0, active: 3, used: 3, back: [], forward: [], stack: 0, minimized: false }], focus: 0, next: 4, full: false },
    setup: async ({ context }) => {
      await context.route('**/api/v1/settings/subagent-limits**', route => {
        if (route.request().method() !== 'PUT') return route.fulfill({ json: saved });
        writes.push({ body: route.request().postDataJSON(), realm: new URL(route.request().url()).searchParams.get('realm') });
        return route.fulfill({ status: 204 });
      });
    },
  });
  try {
    const limits = f.page.getByRole('heading', { name: 'Limits', exact: true }).locator('xpath=../..');
    const silence = limits.getByLabel('Tree silence before reporting pending work (seconds)', { exact: true });
    await f.page.waitForFunction(el => el.value === '83', await silence.elementHandle());
    await silence.fill('97');
    await limits.getByRole('button', { name: 'Save', exact: true }).click();
    await limits.getByText('Saved. Running sessions take up the new agent limits and context-economy settings.', { exact: true }).waitFor();
    assert.equal(writes.length, 1);
    assert.equal(writes[0].realm, 'home');
    assert.deepEqual(Object.fromEntries(Object.keys(saved).map(key => [key, writes[0].body[key]])),
      { ...saved, liveness_tree_silence_seconds: 97 });
    assert.deepEqual(f.errors, []);
  } finally { await f.context.close(); }
}

(async () => {
  const { server, origin } = await serve();
  try {
    const engine = process.env.ENGINE || 'chromium';
    const browser = await launchBrowser(playwright, engine);
    try {
      for (const width of [1440, 390]) {
        await within(`${engine} subagent controls ${width}`, () => childStrip(browser, origin, width));
        await within(`${engine} periodic updates and goal ${width}`, () => updates(browser, origin, width));
        await within(`${engine} liveness settings ${width}`, () => settings(browser, origin, width));
      }
    } finally { await browser.close(); }
  } finally { await new Promise(resolve => server.close(resolve)); }
})().catch(error => { console.error(error); process.exitCode = 1; });
