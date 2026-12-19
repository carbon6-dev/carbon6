'use strict';
const assert = require('node:assert/strict');
const { serve, fixture, settle, within, launchBrowser } = require('./motion.cjs');
const playwright = require('playwright-core');

async function check(browser, origin, reading) {
  const f = await fixture(browser, origin, { width: 1280, height: 960 }, 'light',
    { choice: 'full', os: 'no-preference', effective: 'full' }, () => {}, {}, {
      setup: async ({ page }) => {
        await page.route('**/api/v1/sessions/parent/decisions', route => route.fulfill({ json: [{
          id: 41, realm: 'home', kind: 'question', title: 'Pending fixture decision', source: 'session:parent',
          priority: 'normal', state: 'open', created_at: 1, updated_at: 1,
        }] }));
        await page.route('**/api/v1/sessions/parent/messages/*/draft', route => route.fulfill({ json: [] }));
      },
    });
  const { page } = f;
  try {
    await page.locator('[data-suggestion-chip]').filter({ hasText: '1 waiting' }).waitFor();
    assert.equal(await page.locator('[data-follow-content] #decision-41').count(), 0);
    await page.evaluate(() => {
      let el = document.querySelector('[data-waiting-messages]');
      while (el && !(el.scrollHeight > el.clientHeight + 300 && getComputedStyle(el).overflowY === 'auto')) el = el.parentElement;
      window.scroller = el;
      el.focus();
    });
    if (reading) await page.keyboard.press('PageUp');
    const stable = async () => {
      await settle(page);
      await page.waitForFunction(reading => {
        const gap = scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop;
        const y = document.querySelector('[data-waiting-messages]').getBoundingClientRect().top;
        window.still = window.lastY === y ? window.still + 1 : 0;
        window.lastY = y;
        return window.still >= 3 && (reading ? gap > 100 : Math.abs(gap) < 2);
      }, reading);
    };
    await stable();
    await page.evaluate(() => {
      const box = scroller.getBoundingClientRect();
      const refs = [...scroller.querySelectorAll('.c6-transcript-row')].filter(el => {
        const r = el.getBoundingClientRect();
        return r.height && r.top >= box.top && r.top < box.bottom;
      });
      window.framesSeen = [];
      window.sample = () => {
        const md = [...scroller.querySelectorAll('.md')].find(el => el.textContent.startsWith('Steady start'));
        const rect = el => { const r = el.getBoundingClientRect(); return [r.top, r.height]; };
        const blocks = md ? [...md.querySelectorAll('p,.fv,ul,table')].map(rect) : [];
        framesSeen.push({ refs: refs.map(rect), queue: rect(document.querySelector('[data-waiting-messages]')), blocks });
      };
      (function tick() { sample(); requestAnimationFrame(tick); })();
    });
    let text = '';
    for (const [delta, marker] of [
      ['Steady start ' + 'long readable sentence. '.repeat(30) + '\n\n', 'Steady start'],
      ['```text\nfirst line\n', 'first line'], ['second line\n', 'second line'],
      ['```\n\n- item one\n', 'item one'], ['- item two\n\n', 'item two'],
      ['| Key | Value |\n| --- | --- |\n| first | alpha |\n', 'alpha'], ['| second | omega |\n', 'omega'],
    ]) {
      text += delta;
      f.stream({ type: 'text', turn: 100, seq: 100, text: delta });
      await page.locator('.md').filter({ hasText: marker }).first().waitFor();
      await settle(page);
    }
    await stable();
    const swap = await page.evaluate(() => { sample(); return framesSeen.length - 1; });
    f.send({ type: 'assistant', turn: 100, ts: 66, blocks: [{ type: 'text', text }], stop_reason: 'end_turn' });
    await page.locator('#parent-e100 table').waitFor();
    await stable();
    const end = await page.evaluate(() => framesSeen.length);
    for (let i = 0; i < 25; i++) f.send({ type: 'user', command: 'task-notification', command_id: `n${i}`, text: `Report ${i}`,
      task_notice: { kind: 'command', title: `Task ${i}`, status: 'completed', session_id: '', markdown: 'Done' } });
    await page.locator('.c6-task-notice').nth(24).waitFor();
    const q = { command_id: 'waiting', text: 'Waiting input', created_at: 1, rejected: null, with_agent: false };
    const other = { ...q, command_id: 'other', text: 'Still here' };
    f.stream({ type: 'queue', queued: [q, other] });
    const row = page.locator('[data-queued-command="other"]');
    await row.waitFor();
    await row.evaluate(el => { window.kept = el; });
    f.send({ type: 'user', command_id: q.command_id, text: q.text, command: 'prompt' });
    f.stream({ type: 'queue', queued: [{ ...other, with_agent: true }] });
    await page.locator('#parent-e126').waitFor();
    await page.locator('[data-queued-command="waiting"]').waitFor({ state: 'detached' });
    await row.getByTitle('Send now').waitFor();
    await stable();
    const frames = await page.evaluate(() => framesSeen);
    assert(frames[0].refs.length && frames[swap].blocks.length === 4);
    for (const [i, frame] of frames.entries()) {
      if (reading) assert.deepEqual(frame.refs, frames[0].refs, `reader frame ${i}`);
      assert.deepEqual(frame.refs.map(r => r[1]), frames[0].refs.map(r => r[1]));
      if (i >= end) continue;
      for (const [j, [top, height]] of frame.blocks.entries()) {
        assert(top < frame.queue[0], `reply below queue at frame ${i}`);
        if (j + 1 < frame.blocks.length) assert.equal(height, frames[swap].blocks[j][1]);
      }
      if (i >= swap) assert.deepEqual(frame, frames[swap], `swap frame ${i}`);
    }
    assert(await row.evaluate(el => el === window.kept), 'delivery preserves sibling row');
    assert.deepEqual(f.errors, []);
  } finally { await f.context.close(); }
}

async function main() {
  const { server, origin } = await serve();
  try {
    for (const engine of (process.env.ENGINE || 'chromium,webkit').split(',')) {
      const browser = await launchBrowser(playwright, engine);
      try {
        for (const reading of [false, true]) await within(`${engine}-steady-${reading ? 'reading' : 'following'}`, () => check(browser, origin, reading));
      } finally { await browser.close(); }
    }
  } finally { server.close(); }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
