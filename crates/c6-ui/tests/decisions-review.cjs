#!/usr/bin/env node
'use strict';

const assert = require('node:assert/strict');
const { serve, fixture, launchBrowser } = require('./motion.cjs');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');

const options = ['Use the sample', 'Keep the original'].map(label => ({ label, does: `Action: ${label}` }));
const presentation = question => ({ question, situation: 'A synthetic sample is ready.',
  impact: 'The next step needs a choice.', options: options.map(o => ({ ...o, pros: ['Easy to inspect'],
    cons: ['Takes time to review'], reversible: 'yes', cost: 'No additional cost' })),
  recommendation: { option: options[0].label, why: 'It is easy to inspect.', confidence: 'high' },
  default_if_unanswered: 'Keep the original until you answer.', details: 'Synthetic **evidence**.', rewritten: true });
const base = { realm: 'home', kind: 'choose', title: 'Legacy title', document: 'Original technical wording.',
  state: 'open', source: 'session:parent', priority: 'normal', options, created_at: 1, updated_at: 1, context: {} };
const watcher = (id, question, context) => ({ ...base, id, kind: 'approve', group: 'Watchers', context, presentation: presentation(question) });
const initialCards = [watcher(201, 'Save the sample note?', { decision_class: 'housekeeping', watcher_session: 'parent' }),
  watcher(202, 'Save the sample standard?', { watcher_session: 'parent' }),
  watcher(203, 'Save the sample label?', { decision_class: 'housekeeping' }),
  { ...base, id: 101, created_at: 2, waiting: true, presentation: presentation('Use the synthetic sample?'),
    context: { session: 'parent', session_event_seq: 42, decision_class: 'blocking', source_session_status: 'running',
      supersede_candidates: [{ id: 100, title: 'Unstructured legacy request', reason: 'The newer request explicitly mentions decision #100.' }] } },
  { ...base, id: 103, waiting: true, title: 'Old request', context: { stale_reason: 'The raising session ended.' } },
  { ...base, id: 100, title: 'Unstructured legacy request', document: 'Read this **legacy case**.',
    context: { session: 'parent' },
    options: [{ label: 'Original legacy answer', does: 'An unstructured option.' }] }];
const layout = { tiles: [{ key: 2, columns: [{ key: 3, view: { view: 'decisions' } }], active: 3, cursor: 0,
  used: 3, back: [], forward: [], stack: 0, minimized: false }], focus: 0, next: 4, full: false };

async function check(browser, origin, viewport) {
  const cards = new Map(initialCards.map(d => [d.id, d])), writes = [];
  const rewriteWrites = [], settingsWrites = [];
  let config = { enabled: true, batch_size: 10, model_call_cap: 50, stale_days: 7 };
  let routeAvailable = false, allowCompletion = false, backfillReads = 0;
  const backfill = { pending_rewrite: 1, model_calls: 0, running: false };
  const finish = (id, changes) => {
    const d = { ...cards.get(id), ...changes, updated_at: 2 };
    cards.set(id, d);
    return d;
  };
  let f;
  try {
    f = await fixture(browser, origin, viewport, 'light', { choice: 'off', effective: 'off', os: 'reduce' }, () => {}, {}, {
      layout, path: '/decisions', ready: '#decision-101', setup: ({ context }) => context.route('**/api/**', route => {
        const request = route.request(), url = new URL(request.url());
        if (url.pathname.endsWith('/system/activity')) return route.fulfill({ json: { decision_backfill: [
          { realm: 'home', progress: { running: false, cards: 1, started_at: 1, ended_at: 2 } },
        ] } });
        if (url.pathname.endsWith('/settings/decision-clarity')) return route.fulfill({ json: true });
        if (url.pathname.endsWith('/settings/decision-backfill')) {
          if (request.method() === 'PUT') {
            config = request.postDataJSON();
            settingsWrites.push(config);
            return route.fulfill({ status: 204 });
          }
          return route.fulfill({ json: config });
        }
        const match = url.pathname.match(/\/decisions(?:\/(.*))?$/);
        if (!match) return route.fallback();
        const tail = match[1] || '';
        if (!tail) return route.fulfill({ json: [...cards.values()].filter(d => d.state === (url.searchParams.get('state') || 'open')) });
        if (tail === 'count') {
          const open = [...cards.values()].filter(d => d.state === 'open');
          const review = d => d.context.decision_class === 'housekeeping' || d.context.watcher_session || d.group === 'Watchers';
          return route.fulfill({ json: { open: open.filter(d => !review(d)).length, review: open.filter(review).length } });
        }
        if (tail === 'stats') return route.fulfill({ json: { blocking: 3, housekeeping: 3, answered_individually: 4,
          answered_in_review: 2, closed_stale: 1, superseded: 1, withdrawn: 0, rewritten: 1, reversed: 0, median_resolution_ms: 60_000 } });
        if (tail === 'backfill') {
          if (request.method() === 'POST') {
            rewriteWrites.push({ method: request.method(), realm: url.searchParams.get('realm') });
            backfill.running = true;
          } else {
            backfillReads++;
            if (backfill.running && allowCompletion) {
              const old = cards.get(100);
              finish(100, { presentation: { ...presentation('Which legacy option should we use?'),
                options: [{ ...presentation('').options[0], ...old.options[0] }], recommendation: undefined } });
              Object.assign(backfill, { pending_rewrite: 0, model_calls: 1, running: false });
            }
          }
          return route.fulfill({ json: { ...backfill, enabled: config.enabled, route_available: routeAvailable,
            batch_size: config.batch_size, model_call_cap: config.model_call_cap } });
        }
        if (tail === 'review-recommended' || tail === 'close-stale') {
          const { ids, expected_updated_at } = request.postDataJSON();
          writes.push(expected_updated_at ? { tail, ids, expected_updated_at } : { tail, ids });
          return route.fulfill({ json: ids.map(id => tail === 'close-stale'
            ? finish(id, { state: 'closed', context: { closed_without_answer: cards.get(id).context.stale_reason } })
            : finish(id, { state: 'answered', answer: { option: options[0].label }, answered_via: 'review' })) });
        }
        const [idText, action] = tail.split('/'), id = Number(idText);
        if (action === 'discussion' && request.method() === 'GET') {
          return route.fulfill({ json: { messages: [], revisions: [], closed: cards.get(id).state !== 'open', can_ask_session: false } });
        }
        if (action === 'answer') {
          const body = request.postDataJSON();
          writes.push({ tail, option: body.option });
          return route.fulfill({ json: finish(id, { state: 'answered', answer: body, answered_via: 'carbon6' }) });
        }
        if (cards.has(id) && !action) return route.fulfill({ json: cards.get(id) });
        return route.fallback();
      }),
    });
    const { page } = f;
    const card = id => page.locator(`#decision-${id}`);
    const button = (scope, name) => scope.getByRole('button', { name, exact: true });
    const main = page.locator('main').filter({ has: page.getByRole('heading', { name: 'Decisions', exact: true, level: 1 }) });
    const review = main.getByRole('region', { name: 'Review' });
    const row = id => review.locator(`[data-review-row="${id}"]`);
    await review.waitFor();
    assert.equal(await page.locator('[data-header-destination="decisions"] [data-header-count]').first().textContent(), '3');
    assert.equal(await page.locator('[data-header-destination="decisions"] [data-review-count]').first().textContent(), 'Review 3');
    assert(await card(101).evaluate(el => Boolean(el.compareDocumentPosition(document.querySelector('[aria-label="Review"]')) & Node.DOCUMENT_POSITION_FOLLOWING)));
    await row(202).waitFor(); // Old watcher metadata falls back to its context/group.
    const reviewDetails = button(row(202), 'Save the sample standard?');
    assert.equal(await reviewDetails.getAttribute('aria-expanded'), 'false');
    assert.equal(await card(202).isVisible(), false);
    await reviewDetails.click();
    await card(202).locator('[data-decision-presentation]').waitFor();
    await reviewDetails.click();
    await card(202).waitFor({ state: 'hidden' });
    assert.deepEqual(await card(101).locator('[data-decision-presentation] h3').allTextContents(),
      ['Situation', 'Impact', 'Options', 'Recommendation', 'Default if unanswered']);
    assert.match(await card(101).getByRole('link', { name: /Where it was asked/ }).getAttribute('href'), /\/sessions\/parent\?.*at=42#parent-e42$/);
    assert.match(await card(101).textContent(), /Session status: running/);
    assert.match(await card(101).textContent(), /Rewritten for clarity/);
    assert.equal(await card(101).getByText('Original technical wording.').isVisible(), false);
    await card(101).getByText('Details', { exact: true }).click();
    await card(101).getByText('Original technical wording.').waitFor();
    await card(100).getByText('legacy case').waitFor();
    await button(card(100), 'Discuss').waitFor();
    assert.equal(await card(100).locator('[data-decision-presentation]').count(), 0);

    await page.waitForFunction(() => !document.querySelector('[aria-label="Rewrite open cards"]'));
    assert(backfillReads > 0, 'the page checks backfill status without starting a rewrite');
    assert.deepEqual(rewriteWrites, []);
    routeAvailable = true;
    await page.reload({ waitUntil: 'domcontentloaded' });
    const rewrite = button(main, 'Rewrite 1 open card');
    await rewrite.waitFor();
    assert.deepEqual(rewriteWrites, [], 'a route alone must not start any rewrite');
    const replacements = review.locator('details').filter({ hasText: 'Possible replacements (1)' });
    await replacements.locator('summary').click();
    assert.match(await replacements.getByRole('link', { name: 'Unstructured legacy request' }).getAttribute('href'), /\/decisions\/100$/);
    assert.match(await replacements.getByRole('link', { name: 'Use the synthetic sample?' }).getAttribute('href'), /\/decisions\/101$/);
    await replacements.getByText('The newer request explicitly mentions decision #100.').waitFor();
    assert.equal(await replacements.getByRole('button').count(), 0, 'the candidate pair offers no privileged action');
    assert.deepEqual(writes, []);
    await rewrite.click();
    await main.getByRole('status').filter({ hasText: 'Rewriting open cards' }).waitFor();
    allowCompletion = true;
    await card(100).getByText('Which legacy option should we use?', { exact: true }).waitFor();
    await card(100).getByText('Original legacy answer', { exact: true }).first().waitFor();
    await rewrite.waitFor({ state: 'detached' });
    assert.deepEqual(rewriteWrites, [{ method: 'POST', realm: 'home' }]);
    assert.deepEqual(writes, [], 'backfill does not answer or close either card');

    await main.getByText('Decision statistics', { exact: true }).click();
    await main.getByText('Answered from Review', { exact: true }).waitFor();
    const panel = await card(101).boundingBox();
    assert(panel.x >= 0 && panel.x + panel.width <= viewport.width + 1, 'structured card fits the viewport');

    const ask = button(card(101), 'Ask a question');
    await ask.click();
    assert.equal(await ask.getAttribute('aria-expanded'), 'true');
    assert.deepEqual(writes, [], 'Discussion is not authorization');
    await button(card(101), 'Do what you recommend').click();
    await card(101).waitFor({ state: 'detached' });
    const override = row(201).getByRole('combobox', { name: 'Answer: Save the sample note?', exact: true });
    assert.equal(await override.inputValue(), options[0].label, 'the recommendation is selected by default');
    assert.match(await override.locator('option:checked').textContent(), /\(recommended\)/);
    await override.selectOption(options[1].label);
    assert.equal(await override.inputValue(), options[1].label);
    assert.equal(writes.length, 1, 'choosing a different option does not apply it');
    await review.getByText('Recommended actions (2)', { exact: true }).click();
    await button(review, 'Apply all recommended').click();
    await row(202).waitFor({ state: 'detached' });
    assert.equal(await override.inputValue(), options[1].label, 'batch leaves the overridden row untouched');
    await button(row(201), 'Apply').click();
    await row(201).waitFor({ state: 'detached' });
    await review.getByText('Stale requests (1)', { exact: true }).click();
    await button(review, 'Close stale without answering').click();
    await card(103).waitFor({ state: 'detached' });
    assert.deepEqual(writes, [{ tail: '101/answer', option: options[0].label },
      { tail: 'review-recommended', ids: [202, 203], expected_updated_at: { 202: 1, 203: 1 } },
      { tail: '201/answer', option: options[1].label }, { tail: 'close-stale', ids: [103] }]);

    await page.getByRole('combobox', { name: 'Decision status' }).selectOption('closed');
    await card(103).getByText('Closed without an answer: The raising session ended.').waitFor();
    assert.equal(await card(103).getByText(/^Answered:/).count(), 0);
    await page.goto(`${origin}/r/home/decisions/103`, { waitUntil: 'domcontentloaded' });
    await page.getByRole('link', { name: 'All decisions', exact: true }).waitFor();
    await card(103).getByText('Closed without an answer: The raising session ended.').waitFor();
    await page.goto(`${origin}/r/home/settings/decision-clarity`, { waitUntil: 'domcontentloaded' });
    const batchSize = page.getByRole('spinbutton', { name: 'Cards per batch' });
    const cap = page.getByRole('spinbutton', { name: 'Backfill model-call limit' });
    const staleDays = page.getByRole('spinbutton', { name: 'Days without activity before suggesting stale closure' });
    const enabled = page.getByRole('checkbox', { name: 'Allow upgrade backfill and on-demand retries' });
    await batchSize.waitFor();
    assert.deepEqual([await batchSize.inputValue(), await cap.inputValue(), await staleDays.inputValue(), await enabled.isChecked()], ['10', '50', '7', true]);
    await enabled.uncheck();
    await batchSize.fill('4');
    await cap.fill('12');
    await staleDays.fill('14');
    await page.getByRole('button', { name: 'Save backfill and stale settings' }).click();
    await page.getByText('Settings saved.', { exact: true }).waitFor();
    assert.deepEqual(settingsWrites, [{ enabled: false, batch_size: 4, model_call_cap: 12, stale_days: 14 }]);
    await page.goto(`${origin}/r/home/activity`, { waitUntil: 'domcontentloaded' });
    await page.getByRole('region', { name: 'Decision backfill' }).getByText(/home · Finished · 1 card checked/).waitFor();
    cards.set(401, { ...base, id: 401, title: 'Review worker disk pressure',
      document: 'Disk space is low. The scan has not identified a consumer. No files will be deleted.',
      source: '', context: {}, options: [{ label: 'Keep folders', does: 'Leave every folder unchanged.' }] });
    await page.goto(`${origin}/r/home/decisions/401`, { waitUntil: 'domcontentloaded' });
    await card(401).getByText(/scan has not identified a consumer/).waitFor();
    await button(card(401), 'Keep folders').waitFor();
    assert.equal(await card(401).getByRole('button', { name: /Remove/ }).count(), 0,
      'unattributed-pressure fallback offers no deleting action');
    assert.equal(await card(401).getByRole('textbox', { name: /folder numbers/i }).count(), 0,
      'fallback does not request folder numbers (the ordinary answer comment remains available)');
    const placementPending = 'The place change is approved and will be tried when this turn ends.';
    cards.set(402, { ...base, id: 402, title: 'Move the synthetic session?', state: 'answered',
      answer: { option: 'Allow' }, options: [{ label: 'Allow', does: 'Move the session at an idle boundary.' }],
      context: { op: 'sessions.place.change', placement_until: 1800000, placement_result: placementPending } });
    await page.goto(`${origin}/r/home/decisions/402`, { waitUntil: 'domcontentloaded' });
    await card(402).getByText(placementPending, { exact: true }).waitFor();
    const placementCompleted = 'Placement completed for the synthetic session.';
    finish(402, { context: { op: 'sessions.place.change', placement_result: placementCompleted } });
    await page.reload({ waitUntil: 'domcontentloaded' });
    await card(402).getByText(placementCompleted, { exact: true }).waitFor();
    assert.equal(await card(402).getByText(placementPending, { exact: true }).count(), 0);
    assert.deepEqual(f.errors, []);
    console.log(`PASS decisions Review ${browser.browserType().name()} ${viewport.width}px`);
  } finally { await f?.context.close(); }
}

(async () => {
  const { server, origin } = await serve();
  try {
    for (const engine of (process.env.ENGINE || process.env.ENGINES || 'chromium').split(',')) {
      const browser = await launchBrowser(playwright, engine);
      try {
        for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }]) await check(browser, origin, viewport);
      } finally { await browser.close(); }
    }
  } finally { await new Promise(resolve => server.close(resolve)); }
})().catch(error => { console.error(error); process.exitCode = 1; });
