#!/usr/bin/env node
'use strict';

// Production WASM, a private head fixture, and a controlled browser clock.
// Works with the runner's Linux browsers and native WebKit.
const assert = require('node:assert/strict');
const { serve, fixture, launchBrowser } = require('./motion.cjs');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const endpoint = '/api/v1/sessions/parent/tasks/build';
const title = 'Build inspection fixture';
const fileA = `/work/${'deeply-nested-directory-'.repeat(5)}/output #1 & logs.txt`;
const fileB = '/work/notes.txt';
const stream = text => ({ text, dropped_bytes: 0, note: '' });

// Playwright's fake timer IDs are larger than web-sys's real i32 handles.
// Preserve the browser contract so clearInterval actually exercises cleanup.
function useBrowserTimerHandles() {
  let next = 1_000_000;
  for (const type of ['Timeout', 'Interval']) {
    const set = window[`set${type}`], clear = window[`clear${type}`];
    const handles = new Map();
    window[`set${type}`] = (callback, delay, ...args) => {
      const id = next++;
      handles.set(id, set(() => {
        if (type === 'Timeout') handles.delete(id);
        callback(...args);
      }, delay));
      return id;
    };
    window[`clear${type}`] = id => {
      const actual = handles.get(id) ?? id;
      handles.delete(id);
      clear(actual);
    };
  }
}

async function check(browser, origin, viewport) {
  let f, onHeld;
  const phone = viewport.width === 390;
  const queries = [];
  const task = { type: 'background_task', task_id: 'build', kind: 'shell', description: title,
    state: 'started', exit_code: 0, elapsed_ms: 0, notify: true, native_type: '', foreground: false };
  try {
    f = await fixture(browser, origin, viewport, 'light',
      { choice: 'off', effective: 'off', os: 'reduce' }, progress => { f = progress; }, {}, {
        instrumentation: false,
        events: [{ ...task, seq: 66, ts: Date.now() - 1000 }],
        setup: async ({ context, page }) => {
          await page.addInitScript(({ endpoint }) => {
            const fetch = window.fetch;
            window.__abortLog = [];
            window.fetch = (input, init) => {
              const url = new URL(input instanceof Request ? input.url : input, location.href);
              if (url.pathname === endpoint) {
                const signal = init?.signal || (input instanceof Request ? input.signal : null);
                signal?.addEventListener('abort', () => __abortLog.push(url.searchParams.get('tail_path')), { once: true });
              }
              return fetch.call(window, input, init);
            };
          }, { endpoint });
          await context.route(url => url.pathname === endpoint, route => {
            const query = Object.fromEntries(new URL(route.request().url()).searchParams);
            queries.push(query);
            if (onHeld) {
              onHeld(query);
              return; // Keep this actual fetch pending until the inspector aborts it.
            }
            const n = queries.length;
            return route.fulfill({ json: {
              task_id: 'build', kind: 'shell', command: 'runner build', running: true, exit_code: null,
              elapsed_ms: n * 3000, stdin: stream(''), stdout: stream(`stdout ${n}`), stderr: stream(''),
              introspection: {
                processes: [{ pid: 101, ppid: 1, command: 'runner build', elapsed_ms: 9000, cpu_percent: 1.5, rss_bytes: 1024,
                  children: [{ pid: 102, ppid: 101, command: 'compiler --flag', elapsed_ms: 4000, cpu_percent: 21.5,
                    rss_bytes: 1048576, children: [] }] }],
                files: [{ path: fileA, size: n * 1024, modified_ms: Date.now(), source: 'open_now' },
                  { path: fileB, size: 200, modified_ms: null, source: 'named' }],
                tail: query.tail_path ? { path: query.tail_path,
                  text: `tail ${query.tail_path === fileA ? 'A' : 'B'} ${n}`, truncated: true } : null,
              },
            } });
          });
        },
      });
    const { page } = f;
    const sheet = phone ? page.getByRole('dialog', { name: 'Session', exact: true }) : page.locator('[data-session-sheet="wide"]:visible');
    const inspector = sheet.locator('[data-task-inspector]');
    const tail = inspector.getByRole('region', { name: 'Selected file tail' });
    const click = locator => locator.evaluate(el => el.click());
    const isTask = request => new URL(request.url()).pathname === endpoint;
    const base = { processes: 'true', files: 'true' };
    const withTail = path => ({ ...base, tail_path: path, tail_lines: '100' });
    const openJob = () => click(sheet.getByRole('button', { name: title, exact: true }));
    const next = async (action, advance) => {
      const requested = page.waitForRequest(isTask);
      await action?.();
      await page.clock.runFor(advance);
      await requested;
    };

    await page.clock.install();
    await page.clock.pauseAt(new Date(Date.now() + 1000));
    await page.evaluate(useBrowserTimerHandles);
    await page.clock.runFor(6100);
    assert.deepEqual(queries, [], 'no task snapshot before opening Inspect');
    if (phone) {
      await click(page.getByRole('button', { name: /Open session sheet/ }));
      await page.clock.runFor(6100);
    }
    assert.deepEqual(queries, [], 'neither the transcript nor the job list fetches introspection');

    await next(openJob, 32);
    await inspector.getByText('stdout 1', { exact: true }).waitFor();
    assert.deepEqual(queries, [base]);
    await inspector.getByRole('heading', { name: 'Running', exact: true }).waitFor();
    await inspector.getByRole('heading', { name: 'Writing', exact: true }).waitFor();
    assert.equal(await inspector.locator('[data-task-pid="101"] [data-task-pid="102"]').count(), 1, 'worker child is nested under its parent');
    await inspector.locator('[data-task-pid="102"]').getByText('Leaf stage', { exact: true }).waitFor();
    await inspector.getByText('PID 102 · 4s · 21.5% avg CPU · 1.0 MiB RSS', { exact: true }).waitFor();
    await inspector.getByText(/1\.0 KiB · modified \d+s ago · open now/).waitFor();
    await inspector.getByText('200 B · modification time unknown · named by task', { exact: true }).waitFor();
    assert(await inspector.evaluate(el => el.scrollWidth <= el.clientWidth), `long path fits at ${viewport.width}px`);

    await click(inspector.getByRole('button', { name: `Tail ${fileA}`, exact: true }));
    await page.clock.runFor(2950);
    assert.deepEqual(queries, [base], 'selecting a file does not bypass the bounded refresh');
    await next(null, 80);
    await tail.getByText('tail A 2', { exact: true }).waitFor();
    await tail.getByText(/Truncated:/).waitFor();
    assert.deepEqual(queries, [base, withTail(fileA)]);
    await inspector.getByText(/2\.0 KiB · modified \d+s ago/).waitFor();

    await next(null, 3000);
    await tail.getByText('tail A 3', { exact: true }).waitFor();
    await next(() => click(inspector.getByRole('button', { name: `Tail ${fileB}`, exact: true })), 3000);
    await tail.getByText('tail B 4', { exact: true }).waitFor();
    assert.deepEqual(queries, [base, withTail(fileA), withTail(fileA), withTail(fileB)]);
    assert.equal(await tail.getByText('tail A 3', { exact: true }).count(), 0);

    await next(() => click(inspector.getByRole('button', { name: `Close tail for ${fileB}`, exact: true })), 3000);
    await inspector.getByText('stdout 5', { exact: true }).waitFor();
    assert.equal(await tail.count(), 0);
    assert.deepEqual(queries.at(-1), base, 'closing the tail leaves only base inspection');

    const held = new Promise(resolve => { onHeld = resolve; });
    await click(inspector.getByRole('button', { name: `Tail ${fileB}`, exact: true }));
    await page.clock.runFor(3000);
    assert.deepEqual(await held, withTail(fileB));
    await page.clock.runFor(6000);
    assert.equal(queries.length, 6, 'slow requests never overlap with another refresh');
    await click(sheet.getByRole('button', { name: phone ? 'Close Session' : 'Back', exact: true }));
    await page.clock.runFor(9000);
    assert.deepEqual(await page.evaluate(() => __abortLog), [fileB], 'closing the sheet aborts the actual in-flight tail fetch');
    assert.equal(queries.length, 6, 'closing the sheet stops all future refreshes');
    assert.deepEqual(f.errors, []);
    console.log(`PASS task inspection (${viewport.width}px)`);
  } finally {
    await f?.context.close();
  }
}

(async () => {
  const { server, origin } = await serve();
  try {
    const engine = process.env.ENGINE || 'chromium';
    const browser = await launchBrowser(playwright, engine);
    try {
      for (const viewport of [{ width: 1600, height: 1000 }, { width: 390, height: 844 }]) await check(browser, origin, viewport);
    } finally { await browser.close(); }
  } finally { await new Promise(resolve => server.close(resolve)); }
})().catch(error => { console.error(error); process.exitCode = 1; });
