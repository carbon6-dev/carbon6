'use strict';
// A long autonomous turn (no message from you) must not grow the transcript
// without bound while you follow it: the page keeps about the last 300
// events, as it does when your messages give it a place to cut.
const assert = require('node:assert/strict');
const { serve, fixture, settle, within, launchBrowser } = require('./motion.cjs');
const playwright = require('playwright-core');

const TAIL = 300;

async function check(browser, origin, withUser) {
  const f = await fixture(browser, origin, { width: 1280, height: 960 }, 'light',
    { choice: 'off', effective: 'off', os: 'reduce' }, () => {}, {}, {});
  const { page } = f;
  const rows = () => page.evaluate(() => document.querySelectorAll('.c6-transcript-row[id]').length);
  const seen = [];
  try {
    f.stream({ type: 'activity', running: true });
    f.send({ type: 'turn_started', turn: 500, context_window: 128000 });
    let seq;
    for (let j = 0; j < 1600; j++) {
      if (withUser && j % 40 === 0) seq = f.send({ type: 'user', command_id: `u${j}`, text: `Message ${j}`, command: 'prompt' });
      else if (j % 2 === 0) seq = f.send({ type: 'assistant', turn: 500, stop_reason: 'tool_use',
        blocks: [{ type: 'text', text: `Step ${j}.` }, { type: 'tool_use', id: `c${j}`, name: 'shell', input_json: '{"command":"true"}' }] });
      else seq = f.send({ type: 'tool_result', call_id: `c${j - 1}`, tool: 'shell', output: 'ok', is_error: false,
        truncated: false, duration_ms: 1, images: 0 });
      if (j % 200 === 199) {
        await page.waitForFunction(s => !!document.getElementById(`parent-e${s}`), seq);
        await settle(page);
        seen.push(await rows());
      }
    }
    for (const [i, n] of seen.entries()) assert(n <= 2 * TAIL + 80, `${withUser ? 'with' : 'without'} messages, after ${(i + 1) * 200} events: ${n} rows kept`);
    assert.deepEqual(f.errors, []);
  } finally { await f.context.close(); }
  return seen;
}

async function main() {
  const { server, origin } = await serve();
  try {
    for (const engine of (process.env.ENGINE || 'chromium,webkit').split(',')) {
      const browser = await launchBrowser(playwright, engine);
      try {
        for (const withUser of [false, true]) {
          const seen = await within(`${engine}-long-turn-${withUser}`, () => check(browser, origin, withUser));
          console.log(engine, withUser ? 'with messages' : 'one long turn', 'rows kept every 200 events:', seen.join(' '));
        }
      } finally { await browser.close(); }
    }
  } finally { server.close(); }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
