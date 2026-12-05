#!/usr/bin/env node
'use strict';

const assert = require('node:assert/strict');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const { serve, fixture, settle, within, launchBrowser } = require('./motion.cjs');

const DOC = 'markdown-example';
const ARCHIVED = 'markdown-archived';
const DECK = 'markdown-deck';
const NEW = 'markdown-created';
const PROJECT = 'markdown-project';
const TAB = 'main';
const PREF = 'c6:doc-markdown';
const RAW = 'textarea[aria-label="Document Markdown"]';
const INITIAL = 'Original formatted paragraph.';
const REMOTE = 'A newer edit from another browser.';
const DRAFT = 'Unsaved local Markdown to keep.';
const PASTE = '# Pasted heading\n\nA paragraph after the heading.';
const motion = { choice: 'off', effective: 'off', os: 'no-preference' };
const layout = view => ({ tiles: [{ key: 2, columns: [{ key: 3, view }], cursor: 0,
  active: 3, used: 3, back: [], forward: [], stack: 0, minimized: false }], focus: 0, next: 4, full: false });
const button = (page, name) => page.getByRole('button', { name, exact: true });
const raw = page => page.locator(`${RAW}:visible`);
const text = (page, body) => page.locator('[data-doc-reading]').getByText(body, { exact: true });
const preference = page => page.evaluate(key => localStorage.getItem(key), PREF);
const waitValue = (page, value, readonly = false) => page.waitForFunction(({ selector, value, readonly }) => {
  const input = document.querySelector(selector);
  return input?.value === value && input.readOnly === readonly;
}, { selector: RAW, value, readonly });
const isSave = (response, id, status) => new URL(response.url()).pathname === `/api/v1/docs/${id}/markdown` &&
  response.request().method() === 'POST' && response.status() === status;

// Model the API's revision guard and refreshable document state, not the real
// Markdown parser. This narrow projection only handles the sample blocks below.
function sample(id, title, markdown = '') {
  return { id, title, markdown, rev: 1 };
}
function documentOf({ id, title, rev, markdown, archived_at, kind = 'doc' }) {
  const blocks = markdown.trim().split(/\n\n+/).filter(Boolean).map((source, i) => {
    const heading = source.startsWith('# ');
    return { id: `${id}-block-${i}`, kind: heading ? 'heading' : 'paragraph', text: heading ? source.slice(2) : source,
      attrs: heading ? { level: 1 } : {}, hash: `hash-${rev}-${i}`, by: 'you', rev, children: [] };
  });
  const content = kind === 'deck' ? [{ id: `${id}-slide`, kind: 'slide', text: '', attrs: { layout: 'body' },
    hash: 'hash-slide', by: 'you', rev, children: blocks }] : blocks;
  return { id, realm: 'home', kind, title, rev, labels: [], created_by: 'you', updated_by: 'you',
    created_at: 1, updated_at: rev, archived_at, tabs: [{ id: TAB, title: 'Main', blocks: content },
      ...(kind === 'deck' ? [{ id: 'other', title: 'Other', blocks: [] }] : [])] };
}
function docsFixture(origin) {
  const original = sample(DOC, 'Markdown example', INITIAL);
  const archived = { ...sample(ARCHIVED, 'Archived Markdown example', INITIAL), archived_at: 2 };
  const deck = { ...sample(DECK, 'A slide deck', INITIAL), kind: 'deck' };
  const docs = new Map([[DOC, original], [ARCHIVED, archived], [DECK, deck]]);
  const posts = [], reads = [], creates = [], attachments = [], ops = [];
  let project = { id: PROJECT, realm: 'home', title: 'Sample Markdown project', version: 1,
    state: 'quiet', labels: [], created_at: 1, updated_at: 1 };
  async function setup({ context }) {
    await context.route('**/api/v1/**', async route => {
      const request = route.request(), url = new URL(request.url()), method = request.method();
      if (url.origin !== origin) return route.fallback();
      const p = url.pathname;
      if (p === '/api/v1/docs' && method === 'GET') {
        return route.fulfill({ json: [...docs.values()].filter(doc => !doc.archived_at).map(doc => {
          const { tabs, ...summary } = documentOf(doc);
          return summary;
        }) });
      }
      if (p === '/api/v1/docs' && method === 'POST') {
        const body = request.postDataJSON();
        creates.push(body);
        const doc = sample(NEW, body.title, body.markdown);
        docs.set(NEW, doc);
        return route.fulfill({ json: { ...documentOf(doc), applied: { id: NEW, rev: 1 } } });
      }
      if (p === `/api/v1/projects/${PROJECT}` && method === 'GET') return route.fulfill({ json: project });
      if (p === `/api/v1/projects/${PROJECT}/docs` && method === 'POST') {
        const body = request.postDataJSON();
        attachments.push(body);
        project = { ...project, version: project.version + 1,
          docs: [{ doc: body.doc, title: docs.get(body.doc).title, kind: 'doc', role: body.role, updated_at: 1 }] };
        return route.fulfill({ json: project });
      }
      const match = p.match(/^\/api\/v1\/docs\/([^/]+)(?:\/(.*))?$/);
      const doc = match && docs.get(match[1]);
      if (!doc) return route.fallback();
      const part = match[2];
      if (method === 'GET' && !part) return route.fulfill({ json: documentOf(doc) });
      if (method === 'GET' && part === 'threads') return route.fulfill({ json: [] });
      if (method === 'GET' && part === 'read' && url.searchParams.get('view') === 'markdown') {
        const tab = url.searchParams.get('tab');
        reads.push({ id: doc.id, tab });
        return route.fulfill({ json: { rev: doc.rev, kind: 'doc', title: doc.title, blocks: {},
          tabs: tab === null || tab === TAB ? [{ id: TAB, title: 'Main', markdown: doc.markdown }] : [] } });
      }
      if (method === 'POST' && part === 'markdown') {
        const body = request.postDataJSON();
        posts.push(body);
        if (doc.archived_at) return route.fulfill({ status: 409, json: { error: 'Unarchive first' } });
        if (body.if_rev !== doc.rev) return route.fulfill({ status: 409,
          json: { error: `guard_mismatch: document is now at version ${doc.rev}; reload the Markdown before saving` } });
        doc.markdown = body.markdown;
        doc.rev++;
        return route.fulfill({ json: { id: doc.id, rev: doc.rev, ids: [], keys: {}, hashes: {} } });
      }
      if (method === 'POST' && part === 'ops') {
        const batch = request.postDataJSON().ops;
        ops.push(...batch);
        const [op] = batch;
        const block = documentOf(doc).tabs[0].blocks[0];
        if (batch.length !== 1 || op.op !== 'replace' || typeof op.markdown !== 'string' ||
            op.id !== block?.id || op.ifRev !== doc.rev || op.ifHash !== block.hash) {
          return route.fulfill({ status: 409, json: { error: 'guard_mismatch: expected one guarded paragraph replacement' } });
        }
        doc.markdown = op.markdown;
        doc.rev++;
        return route.fulfill({ json: { id: doc.id, rev: doc.rev, hashes: { [op.id]: `hash-${doc.rev}-0` } } });
      }
      return route.fallback();
    });
  }
  return { setup, posts, reads, creates, attachments, ops, original };
}

async function runCase(browser, origin, viewport, path, view, ready, check) {
  const api = docsFixture(origin);
  let f;
  try {
    await fixture(browser, origin, viewport, 'light', motion, progress => { f = progress; }, {}, {
      path, layout: layout(view), ready, instrumentation: false, setup: async args => {
        if (view.id === DECK) await args.context.addInitScript(key => localStorage.setItem(key, 'true'), PREF);
        await api.setup(args);
      },
    });
    await Promise.race([check(f, api), f.crash]);
    assert.deepEqual(f.errors, [], 'no browser crashes');
  } catch (error) {
    console.error(`FAIL ${path} at ${viewport.width}px during ${f?.phase}`, f?.errors, f?.consoleMessages);
    throw error;
  } finally {
    await f?.context.close();
  }
}

async function editing(f, api, phone) {
  const { page } = f;
  const toggleMarkdown = async () => {
    const markdown = button(page, 'Markdown');
    if (phone && !await markdown.isVisible()) {
      await button(page, 'Actions').click();
      await page.getByRole('menuitem', { name: 'Markdown', exact: true }).click();
    } else await markdown.click();
  };
  f.phase = 'formatted by default';
  await text(page, INITIAL).waitFor();
  assert.equal(await raw(page).count(), 0);
  await toggleMarkdown();
  await raw(page).waitFor();
  await waitValue(page, INITIAL);
  if (phone) await text(page, INITIAL).waitFor({ state: 'hidden' });
  else await text(page, INITIAL).waitFor(); // Desktop shows both panes together.
  assert.deepEqual(api.reads.at(-1), { id: DOC, tab: TAB }, 'read the selected tab as Markdown');
  assert.equal(await preference(page), 'true');

  f.phase = 'remember raw view after reloading';
  await f.reload({ waitUntil: 'domcontentloaded' });
  await raw(page).waitFor();
  await waitValue(page, INITIAL);
  if (phone) await text(page, INITIAL).waitFor({ state: 'hidden' });

  f.phase = 'debounced typing updates the formatted document';
  const updated = `${INITIAL} Typed in Markdown.`;
  const saved = page.waitForResponse(response => isSave(response, DOC, 200));
  await raw(page).focus();
  await raw(page).evaluate(input => input.setSelectionRange(input.value.length, input.value.length));
  await page.keyboard.insertText(' Typed in Markdown.');
  await saved; // No blur: this must be the autosave.
  assert.deepEqual(api.posts, [{ markdown: updated, tab: TAB, if_rev: 1 }]);
  if (phone) {
    await button(page, 'Formatted').click();
    await raw(page).waitFor({ state: 'hidden' });
    await text(page, updated).waitFor();
    await button(page, 'Raw').click();
    await raw(page).waitFor();
    await waitValue(page, updated);
    await text(page, updated).waitFor({ state: 'hidden' });
  } else {
    await text(page, updated).waitFor();
  }
  await toggleMarkdown();
  await raw(page).waitFor({ state: 'hidden' });
  await text(page, updated).waitFor();
  assert.equal(await preference(page), 'false');

  f.phase = 'remember formatted view after reloading';
  await f.reload({ waitUntil: 'domcontentloaded' });
  await text(page, updated).waitFor();
  assert.equal(await raw(page).count(), 0);

  if (!phone) {
    f.phase = 'formatted block edit refreshes the open raw editor';
    await toggleMarkdown();
    await waitValue(page, updated);
    const replaced = 'Edited from the formatted document.';
    await text(page, updated).dblclick();
    await page.locator('[data-doc-reading] textarea:visible').fill(replaced);
    await page.locator('[data-doc-reading]').getByRole('button', { name: 'Done', exact: true }).click();
    await waitValue(page, replaced);
    assert.equal(api.ops.length, 1);
    assert.equal(api.ops[0].markdown, replaced);

    f.phase = 'stale save retains the local draft';
    // Simulate a write after this client read, before it received any live event.
    api.original.markdown = REMOTE;
    api.original.rev++;
    const conflict = page.waitForResponse(response => isSave(response, DOC, 409));
    await raw(page).fill(DRAFT);
    await raw(page).blur();
    await conflict;
    await page.getByRole('status').filter({ hasText: 'Changed elsewhere. Reload?' }).waitFor();
    const reload = button(page, 'Reload');
    await reload.waitFor();
    assert.equal(await raw(page).inputValue(), DRAFT, 'a remote edit must not silently replace the draft');
    assert.deepEqual(api.posts.at(-1), { markdown: DRAFT, tab: TAB, if_rev: 3 });
    assert.equal(api.original.markdown, REMOTE, 'the stale draft did not overwrite the saved revision');
    f.phase = 'unsaved draft survives reopening the document';
    await f.reload({ waitUntil: 'domcontentloaded' });
    await raw(page).waitFor();
    await waitValue(page, DRAFT);
    await page.getByRole('status').filter({ hasText: 'Changed elsewhere. Reload?' }).waitFor();
    await reload.click();
    await waitValue(page, REMOTE);
  }
}

async function archived(f, api) {
  const { page } = f;
  f.phase = 'archived Markdown is readable but not editable';
  await text(page, INITIAL).waitFor();
  await button(page, 'Markdown').click();
  await raw(page).waitFor();
  await waitValue(page, INITIAL, true);
  await raw(page).focus();
  await page.keyboard.insertText('This must not change the archived document.');
  await raw(page).blur();
  assert.equal(await raw(page).inputValue(), INITIAL);
  assert.deepEqual(api.posts, []);
}

async function create(f, api, fromProject, phone) {
  const { page } = f;
  f.phase = 'create and focus an empty raw document';
  assert.notEqual(await preference(page), 'true', 'this case starts in a fresh browser context');
  await button(page, 'New doc from Markdown').click();
  if (!fromProject) {
    await page.getByPlaceholder("The doc's title").fill('A Markdown paste');
    await button(page, 'Make it').click();
  }
  await raw(page).waitFor();
  await waitValue(page, '');
  await page.waitForFunction(selector => document.activeElement?.matches(selector), RAW);
  assert.equal(await raw(page).inputValue(), '');
  assert.equal(api.creates.length, 1);
  assert.equal(api.creates[0].kind, 'doc');
  assert.equal(api.creates[0].markdown ?? '', '');
  if (fromProject) assert.deepEqual(api.attachments.map(a => a.doc), [NEW]);

  f.phase = 'insert multiline Markdown into the empty tab';
  const saved = page.waitForResponse(response => isSave(response, NEW, 200));
  // A single native text insertion models a paste without engine-specific
  // clipboard permissions. The focused textarea receives a real input event.
  await page.keyboard.insertText(PASTE);
  await raw(page).blur();
  await saved;
  assert.deepEqual(api.posts, [{ markdown: PASTE, tab: TAB, if_rev: 1 }]);
  // Opening the new document changes the tile width. Wait for its observer
  // and layout to settle before choosing narrow-pane or side-by-side controls.
  await settle(page);
  const formatted = button(page, 'Formatted');
  if (phone || await formatted.isVisible()) await formatted.click();
  await text(page, 'Pasted heading').waitFor();
  await text(page, 'A paragraph after the heading.').waitFor();
}

async function main() {
  const { server, origin } = await serve();
  try {
    for (const engine of process.env.ENGINE === 'both' ? ['chromium', 'webkit'] : [process.env.ENGINE || 'chromium']) {
      const browser = await launchBrowser(playwright, engine);
      try {
        const desktop = { width: 1600, height: 1000 };
        const phone = { width: 390, height: 844 };
        for (const [name, viewport, path, view, ready, check] of [
          ['desktop', desktop, `/docs/${DOC}`, { view: 'docs', id: DOC }, '[data-doc-reading]', (f, api) => editing(f, api, false)],
          ['phone-390', phone, `/docs/${DOC}`, { view: 'docs', id: DOC }, '[data-doc-reading]', (f, api) => editing(f, api, true)],
          ['archived', desktop, `/docs/${ARCHIVED}`, { view: 'docs', id: ARCHIVED }, '[data-doc-reading]', archived],
          ['phone-deck', { width: 320, height: 568 }, `/docs/${DECK}`, { view: 'docs', id: DECK }, '[data-doc-reading]', async ({ page }, api) => {
            const tabs = page.getByRole('navigation', { name: 'Document tabs', exact: true });
            await tabs.waitFor();
            assert.equal(await tabs.count(), 1, 'a remembered raw preference must not duplicate deck tabs');
            assert.equal(await page.locator(RAW).count(), 0, 'decks have no raw Markdown editor');
            assert.deepEqual(api.reads, []);
          }],
          ...[[desktop, false], [phone, true]].flatMap(([viewport, isPhone]) => [
            [`new-from-docs-${viewport.width}`, viewport, '/docs', { view: 'docs' }, 'button:has-text("New doc from Markdown")', (f, api) => create(f, api, false, isPhone)],
            [`new-from-project-${viewport.width}`, viewport, `/projects/${PROJECT}`, { view: 'projects', id: PROJECT }, 'button:has-text("New doc from Markdown")', (f, api) => create(f, api, true, isPhone)],
          ]),
        ]) {
          await within(`${engine} doc-markdown ${name}`, () => runCase(browser, origin, viewport, path, view, ready, check));
          console.log(`PASS ${engine} doc-markdown ${name}`);
        }
      } finally { await browser.close(); }
    }
  } finally { await new Promise(resolve => server.close(resolve)); }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
