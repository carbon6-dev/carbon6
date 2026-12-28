'use strict';
const assert = require('node:assert/strict');
const { serve, fixture, session, settle, launchBrowser } = require('./motion.cjs');

async function check(browser, origin) {
  const ids = ['parent', 's1', 's2', 's3', 's4', 's5'];
  const tiles = ids.map((id, i) => ({ key: 10 + i, columns: [{ key: 20 + i, view: { view: 'session', id } }],
    cursor: 0, active: 20 + i, used: 30 - i, back: [], forward: [], stack: 0, minimized: false }));
  const f = await fixture(browser, origin, { width: 1440, height: 1080 }, 'light',
    { choice: 'full', effective: 'full', os: 'no-preference' }, () => {}, {}, {
      layout: { tiles, focus: 0, next: 40, full: false }, instrumentation: false,
      sessions: ids.slice(1).map(id => session(id)),
      setup: async ({ context }) => {
        for (const id of ids.slice(1)) {
          await context.route(`**/api/v1/sessions/${id}`, route => route.fulfill({ json: { session: session(id),
            worker_name: 'Motion fixture', worker_online: true, queued: [] } }));
          await context.route(`**/sessions/${id}/view`, route => route.fulfill({ json: { catchup: true, fold: false } }));
        }
      },
    });
  const { page } = f;
  const tab = key => page.locator(`[data-column-tab="${key}"]`);
  async function expectColumn(shown, tabs) {
    await settle(page);
    assert.deepEqual(await page.locator('[data-tile-motion]:visible').evaluateAll(els => els.map(el => +el.dataset.tileMotion)), shown);
    assert.equal(await page.locator('[data-column-tabs]').count(), tabs.length ? 1 : 0);
    assert.deepEqual(await page.locator('[data-column-tab]:visible').evaluateAll(els => els.map(el => +el.dataset.columnTab)), tabs);
  }
  try {
    await expectColumn([10, 11, 12], [13, 14, 15]);
    const reply = page.locator('[data-tile-motion="10"] textarea:visible').first();
    await reply.fill('Unsent draft');
    const original = await reply.elementHandle();
    await tab(13).getByRole('button').first().click();
    await expectColumn([10, 11, 13], [12, 14, 15]);
    await tab(14).getByRole('button').first().click();
    await tab(15).getByRole('button').first().click();
    await expectColumn([13, 14, 15], [10, 11, 12]);
    assert(await original.evaluate(el => el.isConnected && !el.getClientRects().length));
    await tab(10).getByRole('button').first().click();
    await expectColumn([10, 14, 15], [11, 12, 13]);
    assert.equal(await reply.inputValue(), 'Unsent draft');
    await tab(11).click({ button: 'middle' });
    for (const key of [12, 13]) await tab(key).getByRole('button', { name: 'Close tile' }).click();
    await expectColumn([10, 14, 15], []);
    assert.deepEqual(f.errors, []);
  } finally { await f.context.close(); }
}

async function main() {
  const { server, origin } = await serve();
  try {
    for (const engine of (process.env.ENGINE || 'chromium,webkit').split(',')) {
      const browser = await launchBrowser(require('playwright-core'), engine);
      try { await check(browser, origin); } finally { await browser.close(); }
    }
  } finally { server.close(); }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
