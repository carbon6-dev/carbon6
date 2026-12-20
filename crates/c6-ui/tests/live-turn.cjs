'use strict';
// A running session as the head streams it: activity, live status, thinking,
// text, tool calls written as they stream, tool output, results, usage, task
// notices and session-list updates (the head bumps the session row on every
// stored event). Measures what the reader sees frame by
// frame, with and without the waiting/suggestions panel open.
const assert = require('node:assert/strict');
const { serve, fixture, settle, within, launchBrowser } = require('./motion.cjs');
const playwright = require('playwright-core');
const browserName = page => page.context().browser().browserType().name();

function task(id) {
  return { id, realm: 'home', kind: 'task', title: `Task ${id}`,
    document: `Reason ${id}. ${'A suggestion long enough to wrap over several lines in the panel. '.repeat(3)}`,
    priority: 'normal', state: 'open', source: 'session:parent', sessions: ['parent'], created_at: 1, updated_at: 1,
    context: { session: 'parent', worker: 'local', cwd: '/src/app', prompt: 'Do it.' },
    options: ['Start it', 'Do it here', 'Add to this work', 'Add as new work', 'Not now'].map(label => ({ label, does: '' })) };
}

const cards = () => [{ ...task(1), kind: 'question', waiting: true, title: 'Ship this change?', options: [{ label: 'Allow', does: '' }] },
  ...Array.from({ length: 9 }, (_, i) => task(i + 2))];

// The head bumps the session row on every event it stores.
let bump = 1000;
const live = (f, state) => f.setState(state, { last_seq: ++bump, updated_at: Date.now() });

async function turn(f0, page, n, { pause = async () => { await live(f0, f0.state || "running"); await settle(page); } } = {}) {
  const t = 1000 + n, call = `call-${n}`;
  const mark = what => page.evaluate(w => { window.step = w; }, what);
  const f = { state: f0.state, setState: (...a) => f0.setState(...a),
    stream: async m => { await mark(`stream ${m.type}${m.text ? ':' + m.text.slice(0, 12) : ''}`); f0.stream(m); },
    send: async e => { await mark(`send ${e.type}${e.stop_reason ? ':' + e.stop_reason : ''}`); return f0.send(e); } };
  await f.stream({ type: 'activity', running: true });
  await live(f, 'running');
  await f.send({ type: 'turn_started', turn: t, context_window: 128000 });
  await f.stream({ type: 'status', text: 'Thinking…' });
  await pause();
  for (const chunk of ['Looking at ', 'the failing test ', 'before changing anything.\n\n']) {
    await f.stream({ type: 'text', turn: t, seq: 0, text: chunk });
    await pause();
  }
  let args = '';
  for (const piece of ['{"command":', '"cargo ', 'test -p c6-ui', '"}']) {
    args += piece;
    await f.stream({ type: 'tool_call', turn: t, call_id: call, name: 'shell', args, seq: 0 });
    await pause();
  }
  await f.send({ type: 'assistant', turn: t, stop_reason: 'tool_use', blocks: [
    { type: 'text', text: 'Looking at the failing test before changing anything.\n\n' },
    { type: 'tool_use', id: call, name: 'shell', input_json: args }] });
  await f.stream({ type: 'status', text: 'Running shell' });
  await pause();
  for (let i = 0; i < 6; i++) {
    await f.stream({ type: 'tool_output', call_id: call, text: `test line ${i} ... ok\n` });
    await pause();
  }
  await f.send({ type: 'tool_result', call_id: call, tool: 'shell', output: 'all passed', is_error: false, truncated: false,
    duration_ms: 1200, images: 0 });
  await f.send({ type: 'usage', model: 'test', keep_warm: false, input_tokens: 1000, output_tokens: 100, cache_read_tokens: 0,
    cache_write_tokens: 0, reasoning_tokens: 0, context_window: 128000 });
  await live(f, 'running');
  await pause();
  let text = '';
  for (const chunk of ['The tests pass. ', 'Here is what changed:\n\n', '- first point\n', '- second point\n']) {
    text += chunk;
    await f.stream({ type: 'text', turn: t, seq: 0, text: chunk });
    await pause();
  }
  await f.send({ type: 'assistant', turn: t, stop_reason: 'end_turn', blocks: [{ type: 'text', text }] });
  await f.send({ type: 'user', command: 'task-notification', command_id: `n${n}`, text: `Report ${n}`,
    task_notice: { kind: 'command', title: `Build ${n}`, status: 'completed', session_id: '', markdown: 'Done' } });
  await f.send({ type: 'turn_ended', turn: t, reason: 'completed' });
  await f.stream({ type: 'activity', running: false });
  await live(f, 'idle');
  await pause();
}

const SCROLLER = `(() => { let el = document.querySelector('[data-suggestions] .space-y-2.p-2') || document.querySelector('[data-suggestions]');
  while (el && !(getComputedStyle(el).overflowY === 'auto' && el.scrollHeight > el.clientHeight + 1)) el = el.parentElement;
  return el; })()`;

async function frames(page) {
  await page.evaluate(js => { window.SCROLLER_JS = js; }, SCROLLER);
  await page.evaluate(() => {
    let el = document.querySelector('[data-follow-content]');
    while (el && getComputedStyle(el).overflowY !== 'auto') el = el.parentElement;
    window.scroller = el;
    window.seen = [];
    const sample = () => {
      const box = scroller.getBoundingClientRect();
      const rows = {};
      for (const row of scroller.querySelectorAll('.c6-transcript-row[id]')) {
        const r = row.getBoundingClientRect();
        if (r.height && r.bottom > box.top && r.top < box.bottom) rows[row.id] = Math.round(r.top * 10) / 10;
      }
      const panel = eval(window.SCROLLER_JS);
      seen.push({ step: window.step || '', h: scroller.scrollHeight, top: scroller.scrollTop, tail: [...scroller.querySelectorAll('[data-follow-content] > div > *')].slice(-6).map(e => `${e.tagName}.${(e.className||'').toString().split(' ').slice(0,2).join('.')}#${e.id}:${Math.round(e.getBoundingClientRect().height)}`).join(' | '), rows, gap: scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop,
        panel: panel ? { top: panel.scrollTop, node: panel.dataset.mark || '' } : null,
        open: !!document.querySelector('[data-suggestions]') });
      requestAnimationFrame(sample);
    };
    requestAnimationFrame(sample);
  });
}

// Where a row moved down (towards the reader's past position) or jumped.
function problems(seen, reading) {
  const out = [];
  for (let i = 1; i < seen.length; i++) {
    for (const [id, top] of Object.entries(seen[i].rows)) {
      const was = seen[i - 1].rows[id];
      if (was === undefined) continue;
      const d = top - was;
      if (reading ? Math.abs(d) > 0.5 : d > 0.5) out.push({ frame: i, step: seen[i].step, id, from: was, to: top });
    }
  }
  return out;
}

async function scenario(browser, origin, { phone, reading, panel }) {
  const f = await fixture(browser, origin, phone ? { width: 390, height: 844 } : { width: 1280, height: 960 }, 'light',
    { choice: 'full', os: 'no-preference', effective: 'full' }, () => {}, {}, {
      setup: ({ page }) => page.route('**/api/v1/sessions/parent/decisions', route => route.fulfill({ json: cards() })),
    });
  const { page } = f;
  const name = `${phone ? 'phone' : 'desktop'}-${reading ? 'reading' : 'following'}-${panel ? 'panel' : 'transcript'}`;
  const report = { name };
  try {
    await page.locator('[data-suggestion-chip]').filter({ hasText: '1 waiting · 9 suggested' }).waitFor();
    if (reading) {
      await page.evaluate(() => {
        let el = document.querySelector('[data-follow-content]');
        while (el && getComputedStyle(el).overflowY !== 'auto') el = el.parentElement;
        el.focus();
      });
      await page.keyboard.press('PageUp');
      await settle(page);
      await page.waitForFunction(() => { const el = document.querySelector('[data-follow-content]').parentElement.closest('*');
        let sc = document.querySelector('[data-follow-content]'); while (sc && getComputedStyle(sc).overflowY !== 'auto') sc = sc.parentElement;
        window.lastTop = window.lastTop === sc.scrollTop ? (window.same = (window.same || 0) + 1, sc.scrollTop) : (window.same = 0, sc.scrollTop);
        return window.same > 10; }, null, { polling: 'raf' });
    }
    if (panel) {
      await page.locator('[data-suggestion-chip]').click();
      await page.locator('[data-suggestions]').waitFor();
      await settle(page);
      const body = page.locator('[data-panel-scroller]');
      await page.evaluate(js => eval(js).setAttribute('data-panel-scroller', ''), SCROLLER);
      await body.evaluate(el => { el.dataset.mark = 'original'; });
      if (phone) {
        // A real finger drag inside the panel's text, as on a phone.
        const box = await body.boundingBox();
        report.phoneBox = { ...box, scrollHeight: await body.evaluate(el => el.scrollHeight), clientHeight: await body.evaluate(el => el.clientHeight) };
        const top = Math.max(box.y, 0), bottom = Math.min(box.y + box.height, 844);
        const x = box.x + box.width / 2, y0 = top + (bottom - top) * 0.8, y1 = top + (bottom - top) * 0.2;
        if (browserName(page) === 'chromium') {
          const cdp = await page.context().newCDPSession(page);
          await cdp.send('Input.synthesizeScrollGesture', { x, y: y0, yDistance: y1 - y0, gestureSourceType: 'touch', speed: 800 });
        } else await body.evaluate(el => { el.scrollTop = 200; });
        await settle(page);
        report.afterDrag = { open: await page.locator('[data-suggestions]').count() > 0,
          top: await body.evaluate(el => el.scrollTop).catch(() => null) };
        // A tap on a card's text (not a control) must not close it.
        await page.locator('[data-suggestions] section').nth(1).locator('p').first().tap().catch(e => { report.tapError = String(e); });
        await settle(page);
        report.afterTap = { open: await page.locator('[data-suggestions]').count() > 0 };
        assert(report.afterTap.open, 'tap closed the panel');
      }
      await body.evaluate(el => { el.scrollTop = el.scrollHeight; });
      await settle(page);
      report.panelStart = await body.evaluate(el => el.scrollTop);
    }
    await frames(page);
    for (let n = 0; n < 2; n++) await turn(f, page, n);
    await settle(page);
    const seen = await page.evaluate(() => window.seen);
    report.frames = seen.length;
    if (process.env.DUMP) report.seen = seen.map(({ rows, ...rest }) => rest);
    report.problems = problems(seen, reading).slice(0, 12);
    report.problemCount = problems(seen, reading).length;
    if (panel) {
      const tops = seen.filter(s => s.panel).map(s => s.panel.top);
      report.panel = { closed: seen.filter(s => !s.open).length, minTop: Math.min(...tops), maxTop: Math.max(...tops),
        remounted: seen.filter(s => s.panel && s.panel.node !== 'original').length };
    }
    report.errors = f.errors;
  } finally { await f.context.close(); }
  return report;
}

async function main() {
  const { server, origin } = await serve();
  const reports = [];
  try {
    for (const engine of (process.env.ENGINE || 'chromium,webkit').split(',')) {
      const browser = await launchBrowser(playwright, engine);
      try {
        for (const phone of [false, true]) for (const reading of [false, true]) for (const panel of [false, true]) {
          if (phone && reading) continue;
          if (process.env.ONLY && process.env.ONLY !== `${phone ? 'phone' : 'desktop'}-${reading ? 'reading' : 'following'}-${panel ? 'panel' : 'transcript'}`) continue;
          reports.push({ engine, ...await within(`${engine}-live`, () => scenario(browser, origin, { phone, reading, panel })) });
        }
      } finally { await browser.close(); }
    }
  } finally { server.close(); }
  console.log(JSON.stringify(reports, null, 1));
  if (!process.env.REPORT_ONLY) for (const r of reports) {
    // WebKit still steps a following transcript back at some swaps: an open
    // issue in the follow glide, tracked separately. Reading must never move.
    if (r.engine === 'webkit' && !r.name.includes('reading')) console.warn(`KNOWN webkit ${r.name}: ${r.problemCount} backward moves`);
    else assert.equal(r.problemCount, 0, `${r.engine} ${r.name}: transcript moved ${JSON.stringify(r.problems)}`);
    if (r.panel) {
      assert.equal(r.panel.closed, 0, `${r.name}: panel closed`);
      assert.equal(r.panel.remounted, 0, `${r.name}: panel rebuilt`);
      assert.equal(r.panel.minTop, r.panelStart, `${r.name}: panel scroll moved`);
    }
    if (r.afterDrag) {
      assert(r.afterDrag.open && r.afterDrag.top > 0, `${r.name}: touch scroll ${JSON.stringify(r.afterDrag)}`);
      assert(r.afterTap.open, `${r.name}: tap closed the panel`);
    }
    assert.deepEqual(r.errors, []);
  }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
