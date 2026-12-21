'use strict';
const assert = require('node:assert/strict');
const { serve, fixture, session, settle, launchBrowser } = require('./motion.cjs');
const ids = ['parent', 'second', 'third', 'fourth'];
const tiles = ids.map((id, i) => ({ key: i + 10, columns: [{ key: i + 20, view: { view: 'session', id } }],
  cursor: 0, active: i + 20, used: i + 20, back: [], forward: [], stack: i % 2, minimized: false }));
const events = Array.from({ length: 440 }, (_, i) => {
  const row = { seq: i + 66, ts: 1700000000000 + i * 10000 };
  switch (i % 10) {
    case 0: return { ...row, type: 'user', command_id: `u${i}`, text: `Message ${i}`, command: 'prompt' };
    case 1: return { ...row, type: 'assistant', turn: i, stop_reason: 'tool_use', blocks: [
      { type: 'tool_use', id: `c${i}`, name: 'shell', input_json: '{"command":"true"}' }] };
    case 2: return { ...row, type: 'tool_result', call_id: `c${i-1}`, tool: 'shell', output: 'ok',
      is_error: false, truncated: false, duration_ms: 1, images: 0 };
    case 3: return { ...row, type: 'notice', title: 'Progress', message: `Step ${i}`, priority: 'normal' };
    default: return { ...row, type: 'assistant', turn: i, stop_reason: 'end_turn',
      blocks: [{ type: 'text', text: `Step **${i}**. Checking the results of the previous operation.` }] };
  }
});

async function check(browser, origin, engine) {
  const f = await fixture(browser, origin, { width: 1680, height: 1080 }, 'light',
    { choice: 'full', effective: 'full', os: 'no-preference' }, () => {}, {}, {
      layout: { tiles, focus: 0, next: 40, full: false }, events, instrumentation: false,
      sessions: ids.slice(1).map(id => session(id)),
      setup: async ({ context }) => {
        await context.route('**/api/v1/settings/transcript', route => route.fulfill({ json: { times: 'all', show_thinking: true } }));
        for (const id of ids.slice(1)) {
          await context.route(`**/api/v1/sessions/${id}`, route => route.fulfill({ json: { session: session(id),
            worker_name: 'Motion fixture', worker_online: true, queued: [] } }));
          await context.route(`**/sessions/${id}/view`, route => route.fulfill({ json: { catchup: true, fold: false } }));
        }
      },
    });
  const { page } = f;
  const tile = i => page.locator(`[data-tile-motion="${10+i}"]`);
  try {
    await page.waitForFunction(ids => ids.every(id => document.getElementById(`${id}-e505`)), ids);
    await settle(page);
    const count = await page.evaluate(() => {
      window.rows = [...document.querySelectorAll('.c6-transcript-row[id]')];
      window.addressWrites = [];
      window.navigation?.addEventListener('currententrychange', () => addressWrites.push(location.href));
      return rows.length;
    });
    console.log(engine, count, 'rows');
    assert(count >= 1900);
    async function measure(name, locator) {
      await page.evaluate(reply => {
        window.elapsed = new Promise(resolve => {
          let start;
          window.addEventListener('pointerdown', () => { start = performance.now(); }, { capture: true, once: true });
          window.addEventListener('click', () => requestAnimationFrame(() => {
            document.body.getBoundingClientRect(); // include layout for the frame
            const el = document.activeElement;
            const caret = el instanceof HTMLTextAreaElement && el.selectionStart === el.selectionEnd &&
              !el.disabled && !el.readOnly && el.getClientRects().length > 0 && getComputedStyle(el).caretColor !== 'transparent';
            resolve({ ms: performance.now() - start, ready: !reply || caret });
          }), { capture: true, once: true });
        });
      }, name === 'reply');
      await locator.click();
      const { ms, ready } = await page.evaluate(() => elapsed);
      assert(ready, 'reply box has a visible insertion point on the click frame');
      await settle(page);
      const lost = await page.evaluate(() => rows.filter(row => !row.isConnected).length);
      console.log(engine, name, ms.toFixed(1), 'ms, detached:', lost);
      if (!process.env.BEFORE) {
        assert.equal(lost, 0);
        // Shared browser workers compete for frames. Keep the latency guard
        // generous; node identity and navigation counts are deterministic.
        assert(ms < (engine === 'webkit' ? 800 : 500), `${engine} ${name}: ${ms}ms`);
      }
    }
    await measure('focus', tile(0).locator('[aria-label=Focus]:visible'));
    assert.equal(await page.locator('[data-tile-motion]:visible').count(), 1);
    await measure('defocus', tile(0).locator('[aria-label=Defocus]:visible'));
    assert.equal(await page.locator('[data-tile-motion]:visible').count(), 4);
    const writes = await page.evaluate(() => addressWrites);
    if (!process.env.BEFORE) assert.deepEqual(writes, [], 'unchanged session must not replace its history entry');
    const reply = tile(1).locator('textarea:visible').first();
    await measure('reply', reply);
    assert(await reply.evaluate(el => el === document.activeElement && el.selectionStart === el.selectionEnd));
    await measure('switch', tile(2).locator('.c6-transcript-row[id]').last());
    await page.waitForURL('**/sessions/third');
    for (const [width, key, id] of [[1680, 12, 'third'], [390, 10, 'parent']]) {
      if (width === 390) {
        await page.setViewportSize({ width, height: 844 });
        await tile(0).locator('textarea').waitFor({ state: 'hidden' });
        const modifier = await page.evaluate(() => navigator.platform.startsWith('Mac') ? 'Meta' : 'Control');
        await page.keyboard.press(`${modifier}+1`);
        await page.waitForURL('**/sessions/parent');
      }
      await page.reload({ waitUntil: 'domcontentloaded' });
      await page.locator(`[data-tile-motion="${key}"] #${id}-e505`).waitFor({ state: 'attached' });
      await tile(key - 10).locator('textarea').first().waitFor();
      assert.equal(await page.evaluate(() => {
        const layout = JSON.parse(localStorage.getItem('c6.home.workspace.v2'));
        return layout.tiles[layout.focus].key;
      }), key);
      assert.equal(new URL(page.url()).pathname, `/r/home/sessions/${id}`);
    }
    assert.deepEqual(f.errors, []);
  } finally { await f.context.close(); }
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
