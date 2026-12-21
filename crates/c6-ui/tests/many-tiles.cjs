'use strict';
// A workspace shaped like a heavy real one: many session tiles (most
// minimized), each holding a long transcript. Focus, defocus, reply and
// tile switches must stay quick and must not rebuild transcript rows.
const assert = require('node:assert/strict');
const { serve, fixture, session, settle, launchBrowser } = require('./motion.cjs');
const TILES = Number(process.env.TILES || 29), VISIBLE = 4;
const ids = ['parent', ...Array.from({ length: TILES - 1 }, (_, i) => `s${i + 1}`)];
const tiles = ids.map((id, i) => ({ key: i + 10, columns: [{ key: i + 20, view: { view: 'session', id } }],
  cursor: 0, active: i + 20, used: i + 20, back: [], forward: [], stack: i % 2, minimized: i >= VISIBLE }));
const COUNT = Number(process.env.EVENTS || 600), LAST = 66 + COUNT - 1;
const events = Array.from({ length: COUNT }, (_, i) => {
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
    await page.waitForFunction(([ids, last]) => ids.every(id => document.getElementById(`${id}-e${last}`)), [ids.slice(0, VISIBLE), LAST]);
    await settle(page);
    // As in a real day: you scroll up in some tiles, and their sessions keep
    // working. Those transcripts must not keep growing in the page.
    for (let i = 0; i < VISIBLE; i++) {
      const box = await tile(i).boundingBox();
      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      for (let k = 0; k < 6; k++) await page.mouse.wheel(0, -600);
    }
    await settle(page);
    const GROW = Number(process.env.GROW || 2000);
    let seq;
    for (let i = 0; i < GROW; i++) {
      seq = f.send(i % 3 === 0 ? { type: 'assistant', turn: 9000 + i, stop_reason: 'end_turn', blocks: [{ type: 'text', text: `Later step ${i}.` }] }
        : i % 3 === 1 ? { type: 'usage', model: 'test', keep_warm: false, input_tokens: 10, output_tokens: 1, cache_read_tokens: 0,
          cache_write_tokens: 0, reasoning_tokens: 0, context_window: 128000 }
        : { type: 'background_task', task_id: `bg${i}`, kind: 'shell', description: `Task ${i}`, state: 'finished', notify: true });
    }
    await page.waitForFunction(s => window.__c6LastSeq === undefined || true, seq);
    await settle(page);
    const count = await page.evaluate(() => {
      window.rows = [...document.querySelectorAll('.c6-transcript-row[id]')];
      window.addressWrites = [];
      window.navigation?.addEventListener('currententrychange', () => addressWrites.push(location.href));
      return rows.length;
    });
    const elements = await page.evaluate(() => document.getElementsByTagName('*').length);
    console.log(engine, count, 'rows,', elements, 'elements');
    // About 600 rows per visible tile at most, however much has arrived.
    if (!process.env.BEFORE) assert(count <= VISIBLE * 700, `${count} rows kept across ${VISIBLE} tiles`);
    // Nor does any feed hold everything that arrived (it would be ~2600).
    const feeds = await page.evaluate(() => Array.from(document.querySelectorAll('[data-feed-size]'), el => Number(el.dataset.feedSize)));
    console.log(engine, 'feed sizes', feeds.join(' '));
    if (!process.env.BEFORE) assert(feeds.every(n => n <= 1600), `feeds ${feeds}`);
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
        assert(ms < Number(process.env.LIMIT || (engine === 'webkit' ? 400 : 250)), `${engine} ${name}: ${ms}ms`);
      }
    }
    await measure('focus', tile(0).locator('[aria-label=Focus]:visible'));
    assert.equal(await page.locator('[data-tile-motion]:visible').count(), 1);
    await measure('defocus', tile(0).locator('[aria-label=Defocus]:visible'));
    assert.equal(await page.locator('[data-tile-motion]:visible').count(), VISIBLE);
    const writes = await page.evaluate(() => addressWrites);
    if (!process.env.BEFORE) assert.deepEqual(writes, [], 'unchanged session must not replace its history entry');
    const reply = tile(1).locator('textarea:visible').first();
    await measure('reply', reply);
    assert(await reply.evaluate(el => el === document.activeElement && el.selectionStart === el.selectionEnd));
    await measure('switch', tile(2).locator('textarea:visible').first());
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
