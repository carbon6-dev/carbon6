#!/usr/bin/env node
'use strict';

const assert = require('node:assert/strict');
const { serve, fixture, launchBrowser, session } = require('./motion.cjs');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');

const rootTitle = 'Synthetic root session';
const source = { ...session('grandchild'), title: 'Synthetic inventory worker', parent_id: 'child', parent_call_id: 'delegate-2' };
const child = { ...session('child'), parent_id: 'parent', parent_call_id: 'delegate-1' };
const root = { ...session('parent'), title: rootTitle };
const option = { label: 'Use draft', does: 'Keep the synthetic draft.' };
const direct = { id: 401, realm: 'home', kind: 'choose', title: 'Root choice?', state: 'open', priority: 'normal',
  source: 'session:parent', context: { session: 'parent' }, options: [option], waiting: true, created_at: 1, updated_at: 2 };
const delegated = { ...direct, id: 402, title: 'Use the inventory draft?', source: `session:${source.id}`,
  context: { session: source.id, session_event_seq: 42, source_session_title: source.title, root_session: root.id, root_session_title: rootTitle },
  presentation: { question: 'Use the inventory draft?', situation: 'The synthetic inventory is ready.', impact: 'The draft is used next.',
    options: [{ ...option, pros: [], cons: [], reversible: 'yes' }], default_if_unanswered: 'Keep the old draft.' } };
const waiting = { key: 'decision:402', kind: 'decision', title: delegated.title, detail: rootTitle, at: 2,
  realm: 'home', session_id: root.id, decision_id: delegated.id };

async function check(browser, origin, viewport) {
  let f, answered = false;
  const writes = [];
  const cards = () => answered ? [direct] : [direct, delegated];
  try {
    f = await fixture(browser, origin, viewport, 'light', { choice: 'off', effective: 'off', os: 'reduce' }, () => {}, {}, {
      sessions: [child, source], path: '/sessions/parent#decision-402', ready: '#decision-402',
      setup: ({ context }) => context.route('**/api/**', route => {
        const request = route.request(), url = new URL(request.url()), p = url.pathname;
        if (p.endsWith('/sessions/parent')) return route.fulfill({ json: { session: root, worker_name: 'Fixture', worker_online: true, queued: [] } });
        if (p.endsWith('/sessions/parent/decisions') || p === '/api/v1/decisions') return route.fulfill({ json: cards() });
        if (p.endsWith('/sessions/parent/waiting')) return route.fulfill({ json: answered ? [] : [waiting] });
        if (p.endsWith('/attention')) return route.fulfill({ json: { waiting: answered ? [] : [waiting], worth: [], elsewhere: [] } });
        if (p.endsWith('/decisions/count')) return route.fulfill({ json: { open: cards().length, review: 0 } });
        if (p.endsWith('/decisions/402/answer') && request.method() === 'POST') {
          const answer = request.postDataJSON();
          writes.push(answer);
          answered = true;
          return route.fulfill({ json: { ...delegated, state: 'answered', answer, updated_at: 3 } });
        }
        return route.fallback();
      }),
    });
    const { page } = f;
    const region = page.getByRole('region', { name: 'Subagent decisions', exact: true });
    const pinned = region.locator('#decision-402');
    await pinned.locator('[data-decision-presentation]').waitFor();
    await page.locator('#decision-401').waitFor();
    assert.equal(await region.locator('#decision-401').count(), 0, 'direct decisions stay in the transcript');
    assert.equal(await page.locator('#decision-402').count(), 1, 'one card, with no open subagent thread needed');
    assert(await region.evaluate(el => {
      const r = el.getBoundingClientRect();
      return r.top >= 0 && r.bottom <= innerHeight + 1 && r.width <= innerWidth;
    }), 'pinned waiting section fits within the viewport');
    const sourceLink = card => card.getByRole('link', { name: `from subagent ${source.title}` });
    assert.match(await sourceLink(pinned).getAttribute('href'), /\/sessions\/grandchild\?.*at=42#grandchild-e42$/);

    await page.goto(`${origin}/r/home/decisions`, { waitUntil: 'domcontentloaded' });
    const rootLink = page.getByRole('heading', { name: `${rootTitle} (2)` }).getByRole('link', { name: rootTitle });
    assert.match(await rootLink.getAttribute('href'), /\/sessions\/parent$/);
    assert.match(await sourceLink(page.locator('#decision-402')).getAttribute('href'), /\/sessions\/grandchild\?.*at=42#grandchild-e42$/);

    if (viewport.width === 390) {
      await page.getByRole('button', { name: /^Switch sessions and pages,/ }).click();
    }
    await page.getByRole('button', { name: /^What needs you: 1 waiting/ }).first().click();
    const row = page.getByRole('dialog', { name: 'What needs you' }).getByRole('link', { name: /Use the inventory draft/ });
    assert.match(await row.getAttribute('href'), /\/sessions\/parent(?:\?q=)?#decision-402$/);
    assert.match(await row.textContent(), /Synthetic root session/);

    await page.goto(`${origin}/r/home/sessions/parent#decision-402`, { waitUntil: 'domcontentloaded' });
    await pinned.getByRole('button', { name: option.label, exact: true }).click();
    await region.waitFor({ state: 'hidden' });
    assert.deepEqual(writes.map(w => [w.option, w.expected_updated_at]), [[option.label, delegated.updated_at]]);
    assert.deepEqual(f.errors, []);
    console.log(`PASS subagent decisions ${browser.browserType().name()} ${viewport.width}px`);
  } finally { await f?.context.close(); }
}

(async () => {
  const { server, origin } = await serve();
  try {
    for (const engine of (process.env.ENGINE || process.env.ENGINES || 'chromium').split(',')) {
      const browser = await launchBrowser(playwright, engine);
      try {
        for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }]) await check(browser, origin, viewport);
      } finally { await browser.close(); }
    }
  } finally { await new Promise(resolve => server.close(resolve)); }
})().catch(error => { console.error(error); process.exitCode = 1; });
