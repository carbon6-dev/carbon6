'use strict';
// The same dock brings back both kinds of parked tile. Only automatic
// parking should give way to a session that needs you.
const assert = require('node:assert/strict');
const { serve, fixture, session, settle, launchBrowser } = require('./motion.cjs');

async function check(browser, origin, engine) {
  const second = session('second');
  const tiles = ['parent', 'second'].map((id, i) => ({ key: i + 10, columns: [{ key: i + 20, view: { view: 'session', id } }],
    cursor: 0, active: i + 20, used: i + 20, back: [], forward: [], stack: i, minimized: false }));
  const f = await fixture(browser, origin, { width: 1440, height: 900 }, 'light',
    { choice: 'full', effective: 'full', os: 'no-preference' }, () => {}, {}, {
      layout: { tiles, focus: 0, next: 40, full: false }, sessions: [second], instrumentation: false,
      setup: async ({ context }) => {
        await context.addInitScript(() => localStorage.setItem('c6.home.looked', JSON.stringify({ second: 1 })));
        await context.route('**/api/v1/sessions/second', route => route.fulfill({ json: { session: second,
          worker_name: 'Motion fixture', worker_online: true, queued: [] } }));
        await context.route('**/sessions/second/view', route => route.fulfill({ json: { catchup: true, fold: false } }));
      },
    });
  const { page } = f;
  const parent = page.locator('[data-tile-motion="10"]');
  const stale = page.locator('[data-tile-motion="11"]');
  const parked = page.locator('button[title^="Bring it back with one click"]');
  const park = parent.getByRole('button', { name: 'Park', exact: true });
  try {
    await parked.filter({ hasText: 'Motion fixture second' }).waitFor();
    assert(await stale.isHidden(), 'stale session parked on load');
    assert(await park.isHidden(), 'cannot park the last visible tile');

    second.awaiting_approval = true;
    await f.setState('idle');
    await stale.waitFor();
    await parked.waitFor({ state: 'hidden' });
    await settle(page);

    await park.click();
    await parent.waitFor({ state: 'hidden' });
    await page.getByText('Parked', { exact: true }).waitFor();
    await parked.filter({ hasText: 'Motion fixture parent' }).waitFor();
    await f.setState('waiting');
    // Wait for evidence the snapshot arrived before checking non-return.
    await parked.filter({ hasText: 'needs you' }).waitFor();
    await settle(page);
    assert(await parent.isHidden(), 'hand-parked tile stays parked');
    await parked.click();
    await parent.waitFor();
    await parked.waitFor({ state: 'hidden' });
    assert.deepEqual(f.errors, []);
    console.log(engine, 'park, automatic return and one-click restore');
  } finally { await f.context.close().catch(() => {}); }
}

async function main() {
  const { server, origin } = await serve();
  try {
    for (const engine of (process.env.ENGINE || 'chromium,webkit').split(',')) {
      const browser = await launchBrowser(require('playwright-core'), engine);
      try { await check(browser, origin, engine); } finally { await browser.close(); }
    }
  } finally { server.close(); }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
