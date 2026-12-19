#!/usr/bin/env node
'use strict';

// Production settings UI, private loopback fixtures only; no provider calls.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { serve, fixture, settle, within, launchBrowser } = require('./motion.cjs');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const output = process.env.EVIDENCE || '/tmp/memory-settings';
const engines = (process.env.ENGINE || 'chromium,webkit').split(',');
assert(engines.every(engine => ['chromium', 'webkit'].includes(engine)));

async function check(browser, origin, engine) {
  let f, note = { id: 'fixture-note', text: 'Use a disposable fixture.', scope: 'repo:notes',
    name: 'Fixture convention', description: 'How to test locally', type: 'reference', version: 1,
    pinned: false, updated_at: 1 };
  const writes = [], reviews = [];
  let reject = true;
  const directory = path.join(output, engine);
  fs.mkdirSync(directory, { recursive: true });
  try {
    await within(`${engine} memory settings`, async () => {
      f = await fixture(browser, origin, { width: 1440, height: 1000 }, 'light',
        { choice: 'off', effective: 'off', os: 'no-preference' }, progress => { f = progress; }, {}, {
          path: '/settings/memory', ready: 'input[placeholder="Name"]', instrumentation: false,
          layout: { tiles: [{ key: 2, columns: [{ key: 3, view: { view: 'settings', section: 'memory' } }],
            cursor: 0, active: 3, used: 3, back: [], forward: [], stack: 0, minimized: false }], focus: 0, next: 4, full: false },
          setup: async ({ context }) => context.route('**/api/v1/memories**', async route => {
            const request = route.request(), url = new URL(request.url());
            assert.equal(url.origin, origin);
            if (url.pathname === '/api/v1/memories/proposals' && request.method() === 'GET') {
              return route.fulfill({ json: [] });
            }
            if (url.pathname === '/api/v1/memories' && request.method() === 'GET') {
              const archived = url.searchParams.get('archived') === 'true';
              return route.fulfill({ json: Boolean(note.archived_at) === archived ? [note] : [] });
            }
            if (url.pathname === '/api/v1/memories/cleanup') {
              if (request.method() === 'GET') return route.fulfill({ json: reviews });
              assert.deepEqual(request.postDataJSON(), { use_model: false });
              writes.push({ action: 'propose' });
              reviews.push(['fixture-batch', 'fixture-doc', 'pending', 27]);
              return route.fulfill({ json: { batch: 'fixture-batch', decision: 27 } });
            }
            assert(url.pathname.startsWith('/api/v1/memories/fixture-note'));
            const body = request.postDataJSON();
            assert.equal(body.version, note.version, 'mutations carry the displayed version');
            writes.push({ action: request.method() === 'PUT' ? 'edit' : url.pathname.split('/').at(-1), body });
            if (request.method() === 'PUT' && reject) {
              reject = false;
              return route.fulfill({ status: 409, json: { error: 'Fixture stale version; reload and retry.' } });
            }
            if (request.method() === 'PUT') note = { ...note, ...body, version: note.version + 1 };
            else if (url.pathname.endsWith('/verify')) {
              assert.equal(body.evidence, 'Checked the synthetic fixture');
              note = { ...note, version: note.version + 1, last_verified_at: 2, evidence: body.evidence };
            } else if (url.pathname.endsWith('/archive')) note = { ...note, version: note.version + 1, archived_at: 3 };
            else if (url.pathname.endsWith('/undo')) note = { ...note, version: note.version + 1, archived_at: null };
            else throw new Error(`Unexpected memory mutation ${url.pathname}`);
            return route.fulfill({ json: note });
          }),
        });
      const page = f.page;
      await page.getByText('Fixture convention', { exact: true }).waitFor();
      await page.getByRole('button', { name: 'Edit', exact: true }).click();
      await page.getByPlaceholder('Name', { exact: true }).fill('Local fixture convention');
      await page.getByPlaceholder('When to use this note', { exact: true }).fill('Before writing an integration test');
      await page.getByRole('checkbox', { name: 'Pin in session index', exact: true }).check();
      await page.getByRole('button', { name: 'Save note', exact: true }).click();
      await page.getByText('Fixture stale version; reload and retry.', { exact: true }).waitFor();
      assert.equal(await page.getByPlaceholder('Name', { exact: true }).inputValue(), 'Local fixture convention');
      await page.getByRole('button', { name: 'Save note', exact: true }).click();
      await page.getByText('Local fixture convention', { exact: true }).waitFor();
      assert.equal(note.pinned, true);
      assert.equal(note.description, 'Before writing an integration test');
      await page.getByRole('button', { name: 'Edit', exact: true }).click();
      await page.getByPlaceholder('Evidence for saved version').fill('Checked the synthetic fixture');
      await page.getByRole('button', { name: 'Verify saved version', exact: true }).click();
      await page.getByText('Verified.', { exact: true }).waitFor();
      await page.getByRole('button', { name: 'Cancel', exact: true }).click();
      await page.getByRole('button', { name: 'Archive', exact: true }).click();
      await page.getByText('No notes yet.', { exact: true }).waitFor();
      await page.getByRole('checkbox', { name: 'Show archived notes', exact: true }).check();
      await page.getByRole('button', { name: 'Restore', exact: true }).click();
      await page.getByText('No notes yet.', { exact: true }).waitFor();
      await page.getByRole('checkbox', { name: 'Show archived notes', exact: true }).uncheck();
      await page.getByText('Local fixture convention', { exact: true }).waitFor();
      const before = JSON.stringify(note);
      await page.getByText('Review existing notes', { exact: true }).click();
      await page.getByRole('button', { name: 'Prepare proposal', exact: true }).click();
      // The row also contains its Review document link; match its text
      // without requiring the entire row to contain only the status string.
      await page.getByText('Decision #27 · pending').waitFor();
      assert.equal(JSON.stringify(note), before, 'preparing cleanup must not mutate notes');
      assert.deepEqual(writes.map(write => write.action), ['edit', 'edit', 'verify', 'archive', 'undo', 'propose']);
      await settle(page);
      assert.deepEqual(f.errors, []);
      await page.screenshot({ path: path.join(directory, 'memory-settings.png') });
    });
    console.log(`PASS ${engine} memory settings`);
  } catch (error) {
    await f?.page.screenshot({ path: path.join(directory, 'failure.png') }).catch(() => {});
    throw error;
  } finally {
    fs.writeFileSync(path.join(directory, 'evidence.json'), JSON.stringify({ writes, reviews, errors: f?.errors, requests: f?.requests }, null, 2));
    await f?.context.close();
  }
}

(async () => {
  const { server, origin } = await serve();
  try {
    for (const engine of engines) {
      const browser = await launchBrowser(playwright, engine);
      try { await check(browser, origin, engine); } finally { await browser.close(); }
    }
  } finally { server.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
