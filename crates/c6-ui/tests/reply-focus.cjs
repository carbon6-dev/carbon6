'use strict';
// A mouse click in a session tile moves typing to that session's reply
// box: away from another session's box, and kept through its tile bar
// (Focus). Selecting text in a transcript does not take it there.
const assert = require('node:assert/strict');
const { serve, fixture, session, settle, launchBrowser } = require('./motion.cjs');
const ids = ['parent', 'second'];
const tiles = ids.map((id, i) => ({ key: i + 10, columns: [{ key: i + 20, view: { view: 'session', id } }],
  cursor: 0, active: i + 20, used: i + 20, back: [], forward: [], stack: i, minimized: false }));
const events = Array.from({ length: 40 }, (_, i) => ({ seq: i + 66, ts: 1700000000000 + i * 10000, type: 'assistant', turn: i,
  stop_reason: 'end_turn', blocks: [{ type: 'text', text: `Step ${i}: checking the results of the previous operation carefully.` }] }));
const LAST = 66 + events.length - 1;

async function check(browser, origin, engine) {
  const f = await fixture(browser, origin, { width: 1440, height: 900 }, 'light',
    { choice: 'full', effective: 'full', os: 'no-preference' }, () => {}, {}, {
      layout: { tiles, focus: 0, next: 40, full: false }, events, instrumentation: false,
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
  const tile = i => page.locator(`[data-tile-motion="${10 + i}"]`);
  const reply = i => tile(i).locator('textarea[data-reply-box]:visible').first();
  const typingIn = i => reply(i).evaluate(el => el === document.activeElement);
  try {
    await page.waitForFunction(([ids, last]) => ids.every(id => document.getElementById(`${id}-e${last}`)), [ids, LAST]);
    await settle(page);
    await reply(0).click();
    await page.keyboard.type('a');

    // A click on the other session's transcript (not on its text).
    const row = tile(1).locator(`[id="second-e${LAST - 2}"]`);
    const box = await row.boundingBox();
    await page.mouse.click(box.x + box.width - 4, box.y + box.height / 2);
    await reply(1).evaluate(el => new Promise(resolve => {
      const done = () => el === document.activeElement && resolve();
      done(); el.addEventListener('focus', done);
    }));
    await page.keyboard.type('b');
    assert.equal(await reply(0).inputValue(), 'a', `${engine}: the first session keeps only what was typed there`);
    assert.equal(await reply(1).inputValue(), 'b', `${engine}: the clicked session receives the next keys`);

    // Its tile bar (Focus) keeps typing in it.
    await tile(1).locator('[aria-label=Focus]:visible').click();
    await settle(page);
    assert(await typingIn(1), `${engine}: Focus keeps typing in the reply box`);
    await page.keyboard.type('c');
    assert.equal(await reply(1).inputValue(), 'bc');
    await tile(1).locator('[aria-label=Defocus]:visible').click();
    await settle(page);
    assert(await typingIn(1), `${engine}: Defocus keeps typing in the reply box`);

    // A control that opens a menu keeps the menu, not the reply box.
    await tile(1).getByRole('button', { name: 'Actions', exact: true }).click();
    const menu = page.getByRole('button', { name: /^Find in session/ });
    await menu.waitFor();
    await settle(page);
    assert(await menu.isVisible(), `${engine}: the Actions menu stays open`);
    assert(!(await typingIn(1)), `${engine}: opening a menu does not move typing to the reply box`);
    await page.keyboard.press('Escape');
    await menu.waitFor({ state: 'hidden' });

    // Selecting words in the first transcript leaves the selection alone.
    const text = tile(0).locator(`[id="parent-e${LAST - 2}"] p`).first();
    const at = await text.boundingBox();
    await page.mouse.move(at.x + 2, at.y + at.height / 2);
    await page.mouse.down();
    await page.mouse.move(at.x + Math.min(at.width - 2, 160), at.y + at.height / 2, { steps: 4 });
    await page.mouse.up();
    await settle(page);
    assert(await page.evaluate(() => !document.getSelection().isCollapsed), `${engine}: the words stay selected`);
    assert(!(await typingIn(0)), `${engine}: selecting text does not move typing to the reply box`);
    assert.deepEqual(f.errors, []);
    console.log(engine, 'reply focus follows the clicked session');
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
