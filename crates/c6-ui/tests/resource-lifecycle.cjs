#!/usr/bin/env node
'use strict';

// Exercise production caller-owned resources; all traffic stays on the private
// loopback fixture. No live head, resource replacement or cancellation shim.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { serve, fixture, settle, within, launchBrowser } = require('./motion.cjs');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const output = process.env.EVIDENCE || process.env.SCREENSHOTS || '/tmp/resource-lifecycle';
const choose = (name, values, fallback = values) => {
  const selected = process.env[name] ? process.env[name].split(',') : fallback;
  assert(selected.length && selected.every(value => values.includes(value)), `Invalid ${name}: ${selected}`);
  return selected;
};
const engines = choose('ENGINE', ['chromium', 'webkit', 'both'], ['both']).flatMap(e => e === 'both' ? ['chromium', 'webkit'] : [e]);
const themes = choose('THEME', ['light', 'dark']);
const cases = choose('RESOURCE_CASE', ['chat', 'stale', 'work', 'projects', 'contract', 'principles', 'authority', 'command-start', 'report-delivery', 'observer', 'obligations']);
const viewport = process.env.RESOURCE_VIEWPORT || 'desktop';
assert(['desktop', 'phone'].includes(viewport), 'Invalid RESOURCE_VIEWPORT');
const layout = view => ({ tiles: [{ key: 2, columns: [{ key: 3, view }], cursor: 0,
  active: 3, used: 3, back: [], forward: [], stack: 0, minimized: false }], focus: 0, next: 4, full: false });
const savedMessage = text => ({ id: 'saved-one', text, created_at: 1,
  meta: { workspace: 'fixture-workspace', channel: 'fixture-channel', channel_name: 'resource-fixture',
    ts: '1.0', user: 'fixture-user', user_name: 'Fixture User' } });
const rpcResponse = (page, method, done) => page.waitForResponse(response => {
  const request = response.request();
  if (new URL(response.url()).pathname !== '/api/v1/memex/rpc' || request.method() !== 'POST') return false;
  const body = request.postDataJSON();
  return body.method === method && (done === undefined || body.params.done === done);
});
async function clickRpc(page, label, method, done) {
  const response = rpcResponse(page, method, done);
  await page.getByRole('button', { name: label, exact: true }).click();
  await (await response).finished();
  await settle(page);
}

const holdNext = state => new Promise(resolve => { state.onHeld = resolve; state.hold = true; });

async function chat(f, state, stale) {
  const { page } = f;
  const step = name => { f.phase = name; console.log(`  ${name}`); };
  if (stale) {
    step('held false -> Completed: observe baseline serial fetch policy');
    // The baseline framework serializes fetches within this owner: the true
    // request starts only after false finishes. Preserve that behavior rather
    // than claiming stronger cancellation/concurrent stale-result guarantees.
    // Wait for the route itself to hold the request: a request event can
    // reach the test before its route handler has run.
    const requested = holdNext(state);
    await page.getByRole('button', { name: 'Saved', exact: true }).click();
    await requested;
    assert(state.held, 'old false response is held by the private route');
    await page.getByRole('button', { name: 'Completed', exact: true }).click();
    await settle(page);
    assert.equal(state.calls.filter(call => call.method === 'memex.chat.saved' && call.params.done).length, 0,
      'baseline serial policy: new dependency is queued behind the pending fetch');
    const oldResponse = rpcResponse(page, 'memex.chat.saved', false);
    const completed = rpcResponse(page, 'memex.chat.saved', true);
    await state.held.fulfill({ status: 500, json: { error: 'STALE response must not replace Completed' } });
    state.held = null;
    await (await oldResponse).finished();
    await (await completed).finished();
    await settle(page);
    assert.equal(await page.getByText('STALE response must not replace Completed', { exact: true }).count(), 0,
      'queued dependency recovers to Completed after the old error; no stronger transient/cancellation claim');
    await page.getByText('Nothing completed yet.', { exact: true }).waitFor();
    step('hold old owner false request across unmount/remount');
    const nextFalse = holdNext(state);
    await page.getByRole('button', { name: 'In progress', exact: true }).click();
    await nextFalse;
    assert(state.held, 'old owner has another held false query');
  } else {
    step('Saved false, action tick refetch, true, error and recovery');
    await clickRpc(page, 'Saved', 'memex.chat.saved', false);
    await page.getByText('Initial saved resource', { exact: true }).waitFor();
    await page.getByRole('button', { name: 'In progress', exact: true }).evaluate(el => { window.__savedTab = el; });
    const refreshed = rpcResponse(page, 'memex.chat.saved', false);
    await clickRpc(page, 'Mark complete', 'memex.chat.save');
    await (await refreshed).finished();
    await page.getByText('Tick-refetched saved resource', { exact: true }).waitFor();
    assert.deepEqual(state.saves, [{ id: 'saved-one', done: true }]);
    assert(await page.evaluate(() => window.__savedTab.isConnected), 'tick refetch does not remount Saved');
    await clickRpc(page, 'Completed', 'memex.chat.saved', true);
    await page.getByText('Nothing completed yet.', { exact: true }).waitFor();
    state.reject = true;
    await clickRpc(page, 'In progress', 'memex.chat.saved', false);
    await page.getByText('Resource lifecycle fixture error', { exact: true }).waitFor();
    await clickRpc(page, 'Completed', 'memex.chat.saved', true);
    await page.getByText('Nothing completed yet.', { exact: true }).waitFor();
    assert.equal(await page.getByText('Resource lifecycle fixture error', { exact: true }).count(), 0);
    await clickRpc(page, 'In progress', 'memex.chat.saved', false);
    await page.getByText('Tick-refetched saved resource', { exact: true }).waitFor();
  }
  // A different pane disposes the Saved owner. A new Saved starts at false,
  // fetches fresh data, and cannot reuse the previous owner's result/error.
  step('remount fetches fresh false independently');
  await page.getByRole('button', { name: 'In progress', exact: true }).evaluate(el => { window.__oldSavedTab = el; });
  await clickRpc(page, 'Unreads', 'memex.chat.unreads');
  await page.getByText("You're all caught up.", { exact: true }).waitFor();
  assert(await page.evaluate(() => !window.__oldSavedTab.isConnected), 'old Saved owner DOM detached');
  state.remount = true;
  const before = state.calls.filter(call => call.method === 'memex.chat.saved').length;
  await clickRpc(page, 'Saved', 'memex.chat.saved', false);
  await page.getByText('Fresh remounted saved resource', { exact: true }).waitFor();
  assert.equal(state.calls.filter(call => call.method === 'memex.chat.saved').length, before + 1);
  if (stale) {
    step('release disposed owner response after fresh owner rendered');
    const disposed = rpcResponse(page, 'memex.chat.saved', false);
    await state.held.fulfill({ status: 500, json: { error: 'Disposed owner must not replace fresh Saved' } });
    state.held = null;
    await (await disposed).finished();
    await settle(page);
    assert.equal(await page.getByText('Disposed owner must not replace fresh Saved', { exact: true }).count(), 0);
    await page.getByText('Fresh remounted saved resource', { exact: true }).waitFor();
  }
  for (const method of ['channels', 'people', 'sections', 'threads'])
    assert(state.calls.some(call => call.method === `memex.chat.${method}`), `startup ${method} was mocked`);
  const saved = state.calls.filter(call => call.method === 'memex.chat.saved');
  assert(saved.some(call => call.params.done === false) && saved.some(call => call.params.done === true));
  for (const call of saved) assert.deepEqual(Object.keys(call.params), ['done']);
}

async function closed(f, state, kind) {
  const { page } = f;
  const label = kind === 'work' ? 'Show closed work' : 'Show done and dropped projects';
  const toggle = page.getByRole('switch', { name: label, exact: true });
  assert.equal(await toggle.getAttribute('aria-checked'), 'false');
  assert.equal(state.closed, 0, 'closed=false does not fetch the closed list');
  const turnOn = async () => {
    const response = page.waitForResponse(response => {
      const url = new URL(response.url());
      return url.pathname === `/api/v1/${kind}` && url.searchParams.get('closed') === 'true';
    });
    await toggle.click();
    await (await response).finished();
    await settle(page);
    assert.equal(await toggle.getAttribute('aria-checked'), 'true');
  };
  await turnOn();
  assert.equal(state.closed, 1);
  await toggle.click();
  await settle(page);
  assert.equal(await toggle.getAttribute('aria-checked'), 'false');
  assert.equal(state.closed, 1, 'turning off clears locally without another closed query');
  await turnOn();
  assert.equal(state.closed, 2, 'turning on again reruns the tracked resource');
  f.phase = 'closed-list cold reload';
  await f.reload({ waitUntil: 'domcontentloaded' });
  await toggle.waitFor();
  await settle(page);
  assert.equal(await toggle.getAttribute('aria-checked'), 'false', 'fresh owner starts closed=false');
  assert.equal(state.closed, 2, 'fresh disabled owner does not fetch closed data');
}

async function contract(f, state) {
  const { page } = f;
  const heading = version => page.locator('summary').filter({ hasText: new RegExp(`^Project contract \\(v${version}\\)$`) });
  await heading(1).click();
  const editor = page.getByRole('textbox', { name: 'Project contract JSON', exact: true });
  const save = page.getByRole('button', { name: 'Save contract', exact: true });
  assert.equal(JSON.parse(await editor.inputValue()).architecture_rules[0].value, 'Keep widget checks local.');
  await editor.fill('{');
  await save.click();
  await page.getByText(/^Invalid contract:/).waitFor();
  assert.equal(state.contractWrites.length, 0, 'invalid JSON never reaches the server');

  const content = { architecture_rules: [{ value: 'Validate widget changes before integration.' }] };
  await editor.fill(JSON.stringify(content));
  const starter = page.getByRole('button', { name: 'Copy starter line into draft', exact: true });
  await starter.click();
  await starter.click();
  const draft = JSON.parse(await editor.inputValue());
  assert.equal(draft.lines.length, 1, 'copying the starter twice does not duplicate it');
  assert.deepEqual(draft.lines[0].value.stages.map(stage => stage.name),
    ['design', 'implement', 'integrate', 'review', 'validate', 'release']);
  assert.equal(state.contractWrites.length, 0, 'copying a starter only edits the draft');
  const response = () => page.waitForResponse(r => new URL(r.url()).pathname === '/api/v1/projects/widget/contract');
  state.rejectContract = true;
  let saved = response();
  await save.click();
  await (await saved).finished();
  await page.getByText('Contract fixture refused the save.', { exact: true }).waitFor();
  await heading(1).waitFor();
  assert.equal(state.project.contract_history.length, 1, 'a failed save creates no local revision');

  saved = response();
  await save.click();
  await (await saved).finished();
  await heading(2).waitFor();
  assert.equal(state.contractWrites.length, 2);
  for (const change of state.contractWrites) {
    assert.equal(change.expected_version, 1);
    assert.equal(change.contract.architecture_rules[0].value, content.architecture_rules[0].value);
  }
  await page.getByText('Contract fixture refused the save.', { exact: true }).waitFor({ state: 'hidden' });
  await page.locator('summary').filter({ hasText: /^Change history$/ }).click();
  await page.locator('summary').filter({ hasText: /^v2 · you · 2$/ }).waitFor();
  await page.locator('summary').filter({ hasText: /^v1 · you · 1$/ }).waitFor();

  f.phase = 'contract revision cold reload';
  await f.reload({ waitUntil: 'domcontentloaded' });
  await heading(2).click();
  assert.equal(JSON.parse(await editor.inputValue()).architecture_rules[0].value, content.architecture_rules[0].value);
  assert.equal(state.contractWrites.length, 2, 'loading a revision does not save it again');

  f.phase = 'line enrollment and owner handoff';
  const panel = page.getByRole('region', { name: 'Project lines', exact: true });
  await panel.getByRole('heading', { name: 'starter · design', exact: true }).waitFor();
  assert.equal(await panel.locator('[data-line-card]').count(), 0);
  await panel.getByText('Put work on a line / assign owner', { exact: true }).click();
  await panel.getByRole('textbox', { name: 'Work item ID', exact: true }).fill('work-widget');
  await panel.getByRole('textbox', { name: 'Adopted line name', exact: true }).fill('starter');
  await panel.getByRole('textbox', { name: 'Owner session ID', exact: true }).fill('session-one');
  await panel.getByRole('spinbutton', { name: 'Queue priority', exact: true }).fill('7');
  state.rejectLine = true;
  await panel.getByRole('button', { name: 'Put on line', exact: true }).click();
  await panel.getByText('Line fixture refused enrollment.', { exact: true }).waitFor();
  assert.equal(await panel.locator('[data-line-card]').count(), 0, 'failed enrollment invents no card');
  await panel.getByRole('button', { name: 'Put on line', exact: true }).click();
  const card = panel.locator('[data-line-card]');
  await card.getByText('Owner: session-one', { exact: true }).waitFor();
  assert.equal(await card.count(), 1);
  assert.deepEqual(state.lineWrites.slice(0, 2), [0, 1].map(() =>
    ({ work: 'work-widget', line: 'starter', owner_session: 'session-one', priority: 7 })));
  await panel.getByText('Line fixture refused enrollment.', { exact: true }).waitFor({ state: 'hidden' });
  await panel.getByRole('textbox', { name: 'Owner session ID', exact: true }).fill('session-two');
  await panel.getByRole('button', { name: 'Assign owner', exact: true }).click();
  await card.getByText('Owner: session-two', { exact: true }).waitFor();
  assert.deepEqual(state.lineWrites[2], { work: 'work-widget', owner_session: 'session-two' });
  assert.equal(await card.count(), 1, 'handoff replaces the current owner rather than duplicating a card');
}

async function principles(f, state) {
  f.phase = 'project principles opt-in and proposal';
  const page = f.page, panel = page.locator('[data-project-principles]');
  await panel.locator('summary').first().click();
  await panel.getByText('Correction drafts: off (shadow counts only; no cards or notifications).', { exact: true }).waitFor();
  assert.equal(state.principleWrites.length, 0, 'opening the panel changes no policy');
  await panel.locator('[data-principle-scan-place] > summary').click();
  const placement = { project: 'widget', worker: 'fixture-worker', cwd: '/fixture/scan', connection: 'fixture', model: 'fixture' };
  const editor = panel.getByRole('textbox', { name: 'Principle scan placement JSON' });
  await editor.fill(JSON.stringify(placement));
  await panel.getByRole('button', { name: 'Enable correction drafts for this project', exact: true }).click();
  await panel.getByText('Correction drafts: on for this project.', { exact: true }).waitFor();
  assert.deepEqual(state.principleSettings.enabled_projects, ['other-project', 'widget']);
  assert.equal(state.principleSettings.fallback, false);
  await panel.getByRole('button', { name: 'Turn correction drafts off', exact: true }).click();
  await panel.getByText('Correction drafts: off (shadow counts only; no cards or notifications).', { exact: true }).waitFor();
  assert.deepEqual(state.principleSettings.enabled_projects, ['other-project']);
  assert.deepEqual(JSON.parse(await editor.inputValue()), placement, 'placement draft survives unrelated settings refetches');
  const scan = panel.locator('[data-principle-scan]');
  await scan.getByText('Existing-work scan: skipped · 0 findings · attempt 1', { exact: true }).waitFor();
  await scan.locator('summary').click();
  await scan.getByText('work:fixture @ 7: skipped — no configured dedicated scan place', { exact: true }).waitFor();
  assert.equal(state.scanRetries, 0, 'viewing incomplete coverage does not dispatch a scan');
  state.rejectScanPlace = true;
  await panel.getByRole('button', { name: 'Save dedicated scan placement', exact: true }).click();
  await panel.getByText('Fixture scan placement rejected', { exact: true }).waitFor();
  assert.deepEqual(JSON.parse(await editor.inputValue()), placement, 'rejected placement save preserves the draft');
  assert.deepEqual(state.principleSettings.scan_places, [{ project: 'other-project', worker: 'other' }]);
  await panel.getByRole('button', { name: 'Save dedicated scan placement', exact: true }).click();
  await page.waitForFunction(() => !document.querySelector('[data-principle-scan-place] button').disabled);
  assert.deepEqual(state.principleSettings.scan_places, [{ project: 'other-project', worker: 'other' }, placement]);
  assert.equal(state.principleSettings.fallback, false);
  await scan.getByRole('button', { name: 'Retry failed or skipped pins', exact: true }).click();
  await panel.getByText('Existing-work scan: queued · 0 findings · attempt 2', { exact: true }).waitFor();
  assert.equal(state.scanRetries, 1, 'only explicit retry dispatches a bounded retry');
  await panel.getByRole('textbox', { name: 'Proposed project principle' }).fill('Document public interfaces.');
  await panel.getByRole('button', { name: 'Propose principle', exact: true }).click();
  await panel.getByRole('link', { name: 'Review proposed principle', exact: true }).waitFor();
  assert.equal(state.principleWrites.length, 1);
  assert.equal(state.principleWrites[0].expected_contract_version, 1);
  assert.equal(state.principleWrites[0].scope_ref, 'widget');
  await panel.getByText('Document public interfaces.', { exact: true }).waitFor();
  await panel.getByText('proposed · v1', { exact: true }).waitFor();
  await panel.getByText('Recall: 2 pending · 1 acknowledged · 1 unsupported · 1 offline · 1 obsolete · 1 conflicts', { exact: true }).waitFor();
  assert.equal(state.contractWrites.length, 0, 'proposing a rule never accepts it or edits the contract');
  f.phase = 'author checks and frozen review inputs';
  const reviews = page.locator('[data-principle-reviews]');
  await reviews.locator('summary').first().click();
  await reviews.getByText('Missing author check — not checked', { exact: true }).waitFor();
  await reviews.getByText('Stale author check — artifact, policy or scope changed; check again', { exact: true }).waitFor();
  await reviews.getByText('Current author check — no bends declared (not independent review)', { exact: true }).waitFor();
  await reviews.getByText('Current author check — bends need review; no exceptions granted', { exact: true }).waitFor();
  await reviews.getByText('keep-boundaries v3: Migration · mitigation: Keep old path while moving · exception needed: true', { exact: true }).waitFor();
  assert.equal(await reviews.getByRole('link', { name: 'Inspect immutable full snapshot (JSON)', exact: true }).getAttribute('href'), '/api/v1/principles/reviews/frozen-1');
  await reviews.getByText('Bounded view: more evidence or documents exist. This is not complete coverage.', { exact: true }).waitFor();
  state.rejectReview = true;
  await reviews.getByRole('button', { name: 'Refresh review evidence', exact: true }).click();
  await reviews.getByText('Fixture review read rejected', { exact: true }).waitFor();
  await reviews.getByRole('button', { name: 'Refresh review evidence', exact: true }).click();
  await reviews.getByText('Current author check — no bends declared (not independent review)', { exact: true }).waitFor();
  assert.equal(state.contractWrites.length, 0, 'reading checks or frozen inputs never edits policy');
  await page.screenshot({ path: path.join(output, `${f.theme}-principles.png`), fullPage: true });
  await reviews.getByRole('link', { name: 'Inspect immutable full snapshot (JSON)', exact: true }).scrollIntoViewIfNeeded();
  await page.screenshot({ path: path.join(output, `${f.theme}-principle-review-baseline.png`), fullPage: true });
}

async function authority(f, state) {
  const { page } = f;
  f.phase = 'authority settings and grant/revoke controls';
  await page.getByText('Authority backfill: granted 1, skipped 2 (unknown origin: 2)', { exact: true }).waitFor();
  const enabled = page.getByRole('checkbox', { name: 'Grant authority to future signed-in starts', exact: true });
  await enabled.uncheck();
  await page.getByRole('button', { name: 'Save settings', exact: true }).click();
  await page.getByRole('button', { name: 'Save settings', exact: true }).waitFor({ state: 'visible' });
  await page.waitForFunction(() => document.querySelector('fieldset') && !document.querySelector('fieldset').disabled);
  assert.equal(state.authoritySettings.enabled, false);
  await enabled.check();
  await page.getByRole('button', { name: 'Save settings', exact: true }).click();
  await page.waitForFunction(() => document.querySelector('fieldset') && !document.querySelector('fieldset').disabled);
  await page.getByLabel('Session to inspect or grant authority').selectOption('parent');
  await page.getByText('Using grant #1', { exact: true }).waitFor();
  f.phase = 'browser policy and additive per-session browser grants';
  await page.getByLabel('Blocked', { exact: true }).fill('*.private.test');
  await page.getByLabel('Read only', { exact: true }).fill('example.org');
  await page.getByRole('checkbox', { name: 'Allow JavaScript evaluation', exact: true }).check();
  const savedPolicy = page.waitForResponse(response => response.url().includes('/api/v1/settings/browser') && response.request().method() === 'PUT');
  await page.getByRole('button', { name: 'Save browser policy', exact: true }).click();
  await (await savedPolicy).finished();
  assert.deepEqual(state.browserPolicy, { deny: ['*.private.test'], readOnly: ['example.org'], eval: true });
  await page.getByRole('button', { name: 'Grant browser access', exact: true }).click();
  await page.getByRole('button', { name: 'Revoke browser access', exact: true }).waitFor({ state: 'visible' });
  await page.waitForFunction(() => [...document.querySelectorAll('button')].some(b => b.textContent === 'Revoke browser access' && !b.disabled));
  assert.equal(state.authorityGrant, 1, 'browser grant preserves existing authority');
  await page.getByRole('button', { name: 'Revoke browser access', exact: true }).click();
  await page.waitForFunction(() => [...document.querySelectorAll('button')].some(b => b.textContent === 'Grant browser access' && !b.disabled));
  assert.equal(state.authorityGrant, 1, 'browser revoke preserves existing authority');
  assert.equal(state.browserAccess, false);
  await page.getByRole('spinbutton').fill('23');
  await page.getByRole('button', { name: 'Revoke all authority', exact: true }).click();
  await page.getByText('No effective grant', { exact: true }).waitFor();
  state.rejectAuthority = true;
  await page.getByRole('button', { name: 'Grant authority', exact: true }).click();
  await page.getByText('Authority fixture rejected', { exact: true }).waitFor();
  await page.getByRole('button', { name: 'Grant authority', exact: true }).click();
  await page.getByText('Using grant #2', { exact: true }).waitFor();
  assert.equal(await page.getByRole('spinbutton').inputValue(), '23', 'grant refetch preserves the unsaved settings draft');
  await page.screenshot({ path: path.join(output, `${f.theme}-authority.png`), fullPage: true });
  f.phase = 'review delegated answer and reopen without replay';
  await page.getByRole('link', { name: 'Review decision', exact: true }).click();
  await page.getByRole('button', { name: 'Reopen delegated decision', exact: true }).click();
  await page.getByRole('button', { name: 'Reopen delegated decision', exact: true }).waitFor({ state: 'hidden' });
  assert.equal(state.reopens, 1);
  assert.equal(state.authorityAnswers, 0, 'reopening must not replay an external action');
  await page.screenshot({ path: path.join(output, `${f.theme}-authority-reopened.png`), fullPage: true });
  f.phase = 'session-menu authority control reads and rechecks the current grant';
  await page.goto(new URL('/r/home/sessions/parent', page.url()).href);
  await page.getByRole('button', { name: 'Actions', exact: true }).click();
  const toggle = page.getByRole('checkbox', { name: 'Acts with your authority', exact: true });
  await toggle.waitFor();
  await page.waitForFunction(() => {
    const control = [...document.querySelectorAll('input[type=checkbox]')].find(el => el.closest('label')?.textContent.includes('Acts with your authority'));
    return control && !control.disabled;
  });
  assert(await toggle.isChecked());
  await toggle.uncheck();
  await page.waitForFunction(() => {
    const control = [...document.querySelectorAll('input[type=checkbox]')].find(el => el.closest('label')?.textContent.includes('Acts with your authority'));
    return control && !control.disabled && !control.checked;
  });
  assert.equal(state.authorityGrant, null);
  await page.screenshot({ path: path.join(output, `${f.theme}-authority-session-menu.png`), fullPage: true });
}

async function commandStart(f) {
  const { page } = f;
  f.phase = 'exact command start: queued, eligible, stalled, and proven start';
  const panel = page.getByTestId('command-start-evidence');
  const pending = { count: 2, command_id: 'fixture-accepted-command-with-a-long-immutable-identity', since: 1, due: null, stuck: false };
  await f.setState('idle', { pending_start: pending });
  await panel.getByText('Accepted work awaiting execution', { exact: true }).waitFor();
  await panel.getByText('Queued behind current work or held. No start deadline is running.', { exact: true }).waitFor();
  await panel.scrollIntoViewIfNeeded();
  await page.screenshot({ path: path.join(output, `${f.theme}-command-start-queued.png`), fullPage: true });
  await f.setState('idle', { pending_start: { ...pending, due: 30_000 } });
  await panel.getByText('Waiting for a command-correlated work-start marker. An actor receipt is not a start.', { exact: true }).waitFor();
  await f.setState('idle', { pending_start: { ...pending, due: 30_000, stuck: true } });
  await panel.getByText('Accepted work has not started', { exact: true }).waitFor();
  await panel.scrollIntoViewIfNeeded();
  assert.equal(await panel.getByRole('button').count(), 0, 'evidence read cannot retry or abandon work');
  await page.screenshot({ path: path.join(output, `${f.theme}-command-start-stalled.png`), fullPage: true });
  await f.setState('working', { pending_start: null });
  await panel.waitFor({ state: 'detached' });
  assert(!f.requests.some(r => /^POST .*\/(messages|interrupt|restart|abandon)$/.test(r)), 'status display performs no lifecycle writes');
}

async function reportDelivery(f) {
  const { page } = f;
  f.phase = 'durable report: awaiting, retry, blocked, delivery without consumption, and exact receipt';
  const panel = page.getByTestId('report-delivery-evidence');
  const pending = { count: 2, report_id: 'fixture-report-with-a-long-immutable-continuation-identity', state: 'pending', attempts: 0, due: 30_000, stuck: false, blocker: null };
  await f.setState('idle', { pending_report: pending });
  await panel.getByText('Report awaiting receipt', { exact: true }).waitFor();
  await panel.getByText("Queued or sent is not delivery proof. Waiting for the destination's durable journal receipt.", { exact: true }).waitFor();
  await f.setState('idle', { pending_report: { ...pending, state: 'retry', attempts: 1, blocker: 'pre_append_transient' } });
  await panel.getByText('Known pre-append failure. Waiting for backoff and fresh healthy journal evidence; the report identity is unchanged.', { exact: true }).waitFor();
  await f.setState('idle', { pending_report: { ...pending, state: 'blocked', attempts: 2, stuck: true, blocker: 'blocked_reconcile_or_repair' } });
  await panel.getByText('Report delivery is blocked', { exact: true }).waitFor();
  await panel.scrollIntoViewIfNeeded();
  assert.equal(await panel.getByRole('button').count(), 0, 'status cannot retry an ambiguous effect');
  assert.equal(await page.getByText(/invalid length .*SessionIdle/).count(), 0, 'keep-going fixture must satisfy its DTO');
  await page.screenshot({ path: path.join(output, `${f.theme}-report-delivery-blocked.png`), fullPage: true });
  await f.setState('idle', { pending_report: { ...pending, state: 'delivered', attempts: 2 } });
  await panel.getByText('Destination delivery is recorded. A bound consumption receipt is still missing; delivery does not prove the model read it.', { exact: true }).waitFor();
  await f.setState('idle', { pending_report: null });
  await panel.waitFor({ state: 'detached' });
  assert(!f.requests.some(r => /^POST .*\/(messages|interrupt|restart|abandon)$/.test(r)), 'status performs no lifecycle writes');
}

async function observer(f) {
  const { page } = f;
  f.phase = 'typed observer attachment, wait-only outcomes, pending consumption, and receipt';
  const panel = page.getByTestId('observer-evidence');
  const pending = { count: 2, registration_id: 'fixture-observer-with-a-long-immutable-registration-identity',
    target: 'capability:fixture-run-pinned-to-its-original-reference', condition: 'progress', state: 'started', outcome: null, expires_at: 30_000 };
  await f.setState('idle', { pending_observer: pending });
  await panel.getByText('Observer attached', { exact: true }).waitFor();
  await panel.getByText('The worker owns this one-shot observer and its expiry. No polling or second head-side timeout is running.', { exact: true }).waitFor();
  for (const outcome of ['matched', 'expired', 'superseded', 'observer_unavailable']) {
    await f.setState('idle', { pending_observer: { ...pending, state: 'finished', outcome } });
    await panel.getByText('Observer result awaiting consumption', { exact: true }).waitFor();
    await panel.getByText(`Wait outcome: ${outcome}. This settles only the registration, not the observed task. A queued notice is not consumption proof.`, { exact: true }).waitFor();
  }
  assert.equal(await panel.getByRole('button').count(), 0, 'evidence cannot poll, retry or abandon');
  assert.equal(await page.getByText(/invalid length .*SessionIdle/).count(), 0);
  await panel.scrollIntoViewIfNeeded();
  await page.screenshot({ path: path.join(output, `${f.theme}-observer-unavailable.png`), fullPage: true });
  await f.setState('idle', { pending_observer: null });
  await panel.waitFor({ state: 'detached' });
  assert(!f.requests.some(r => /^POST .*\/(messages|interrupt|restart|abandon)$/.test(r)), 'read-only evidence has no lifecycle effects');
}

async function obligations(f, state) {
  const { page } = f;
  f.phase = 'authorized obligation snapshot, paging, history and explicit user abandonment';
  const panel = page.getByTestId('obligation-evidence');
  await panel.locator('> summary').click();
  await panel.getByTestId('obligation-snapshot').waitFor();
  await panel.getByRole('link', { name: 'session parent', exact: true }).waitFor();
  assert.equal(state.abandons.length, 0, 'opening evidence cannot mutate work');
  await panel.getByRole('button', { name: 'Next obligations', exact: true }).click();
  await panel.locator('[data-obligation="fixture-second-obligation"]').waitFor();
  await panel.getByRole('button', { name: 'First page', exact: true }).click();
  await panel.locator('[data-obligation="fixture-long-obligation-identity-for-wrap-and-readability"]').waitFor();
  await panel.getByLabel('Include history').check();
  await panel.locator('[data-obligation="fixture-history"]').waitFor();
  await panel.getByLabel('Include history').uncheck();
  await panel.locator('[data-obligation="fixture-history"]').waitFor({ state: 'detached' });
  await panel.getByText('Abandon this obligation…', { exact: true }).click();
  const abandon = panel.getByRole('button', { name: 'Abandon obligation', exact: true });
  assert(await abandon.isDisabled(), 'reason is mandatory');
  await panel.getByRole('textbox', { name: 'Abandonment reason' }).fill('Synthetic fixture is no longer needed');
  await page.screenshot({ path: path.join(output, `${f.theme}-obligations-evidence.png`), fullPage: true });
  await abandon.click();
  await panel.locator('> summary').filter({ hasText: 'Obligations: 0 stuck · 0 pending' }).waitFor();
  assert.deepEqual(state.abandons, [{ expected_revision: 7, reason: 'Synthetic fixture is no longer needed' }]);
  assert(!f.requests.some(r => /^POST .*\/(messages|interrupt|restart)$/.test(r)), 'abandonment never cancels or retries work');
}

async function check(browser, origin, engine, theme, kind) {
  let f;
  const state = { calls: [], saves: [], closed: 0, reject: false, hold: false, held: null, remount: false, abandons: [],
    authoritySettings: { enabled: true, realm_enabled: true, timeout_minutes: 15 },
    authorityGrant: 1, reopens: 0, authorityAnswers: 0, rejectAuthority: false,
    authorityGrants: [{ id: 1, session_id: 'parent', scopes: 'all', includes_descendants: true,
      origin: 'default', granted_at: 1, expires_at: null, revoked_at: null }],
    authorityDecision: { id: 71, realm: 'home', kind: 'question', title: 'Delegated fixture question',
      source: 'session:parent', priority: 'normal', state: 'answered', created_at: 1, updated_at: 2,
      answered_via: 'delegated:parent', answer: { text: 'Use the fixture', answered_by_session: 'parent', grant_id: 1 } },
    scanRetries: 0, principleWrites: [], principleRows: [{ id: 'accepted-rule', version: 1, state: 'active', card: 41,
      rule: { statement: 'Keep public interfaces stable.' },
      scans: [{ id: 'fixture-scan', state: 'skipped', attempt: 0, findings: 0,
        coverage: [{ ref: 'work:fixture', revision: '7', status: 'skipped', reason: 'no configured dedicated scan place' }] }],
      recalls: { pending: 2, acknowledged: 1, unsupported: 1, offline: 1, obsolete: 1, conflicts: 1 } }],
    principleSettings: { enabled_projects: ['other-project'], fallback: false, scan_places: [{ project: 'other-project', worker: 'other' }] },
    contractWrites: [], rejectContract: false, lineWrites: [], lineView: { columns: [], ledger: [] }, rejectLine: false,
    project: { id: 'widget', realm: 'home', version: 1, title: 'Widget project', status: 'active', state: 'quiet',
      labels: [], created_at: 1, updated_at: 1,
      contract_history: [{ version: 1, provenance: { by: 'you', at: 1 },
        content: { architecture_rules: [{ value: 'Keep widget checks local.', provenance: { by: 'you', at: 1 } }] } }] } };
  const label = `${engine}-${theme}-${kind}${viewport === 'phone' ? '-phone' : ''}`;
  const directory = path.join(output, label);
  fs.mkdirSync(directory, { recursive: true });
  const isChat = kind === 'chat' || kind === 'stale';
  const isPrinciples = kind === 'principles';
  const isAuthority = kind === 'authority';
  const isStart = kind === 'command-start' || kind === 'report-delivery' || kind === 'observer' || kind === 'obligations';
  const isContract = kind === 'contract' || isPrinciples;
  console.log(`START ${label}`);
  try {
    await within(label, async () => {
      f = await fixture(browser, origin, viewport === 'phone' ? { width: 390, height: 844 } : { width: 1440, height: 1000 }, theme,
        { choice: 'off', effective: 'off', os: 'no-preference' }, progress => { f = progress; }, {}, {
          path: isChat ? '/chat' : isContract ? '/projects/widget' : isStart ? '/sessions/parent' : `/${kind}`, instrumentation: false,
          ready: isChat ? 'input[placeholder="Filter conversations"]' : isContract ? 'details:has([aria-label="Project contract JSON"]) > summary' : isAuthority ? 'button:has-text("Save settings")' : isStart ? 'textarea' : '[role="switch"]',
          layout: layout(isChat ? { view: 'chat' } : isContract ? { view: 'projects', id: 'widget' } : isStart ? { view: 'session', id: 'parent' } : { view: kind, id: '' }),
          setup: async ({ context }) => {
            if (isStart) {
              await context.route('**/api/v1/sessions/parent/obligations**', async route => {
                assert.equal(route.request().method(), 'GET');
                const url = new URL(route.request().url());
                const counts = { pending: 0, stuck: 0, needs_user: 0, escalations: 0, retries: 0, abandoned: state.abandons.length,
                  started_samples: 0, start_latency_ms: 0, receipt_samples: 0, receipt_latency_ms: 0 };
                const json = { observed_at: 50000, counts, items: [], next_cursor: null, latest_snapshot: null };
                if (kind === 'obligations' && !state.abandons.length) {
                  Object.assign(counts, { pending: 0, stuck: 1, needs_user: 1, escalations: 3, retries: 2 });
                  const item = { id: 'fixture-long-obligation-identity-for-wrap-and-readability', kind: 'handoff', owner: 'parent',
                    owner_role: 'lead', waiter_type: 'user', waiter: 'user', stage: 'delivered', outcome: 'completed',
                    state_since: 1000, age_ms: 49000, due_at: 2000, stuck: true, needs_user: true,
                    blocker: 'consumption_evidence_missing', episode: 3, revision: 7, refs: [{ kind: 'session', id: 'parent', version: null }] };
                  json.items = [{ ...item, id: url.searchParams.has('cursor') ? 'fixture-second-obligation' : item.id }];
                  json.next_cursor = url.searchParams.has('cursor') ? null : 'fixture-stable-cursor';
                  json.latest_snapshot = 'Obligation snapshot at 50000 (head evidence): 1 stuck; 0 pending; 0 unknown; 0 finished; 1 need user.\nQueued is not started; delivered is not consumed.';
                  if (url.searchParams.get('history') === 'true') json.items.push({ ...item, id: 'fixture-history', stage: 'acknowledged' });
                }
                await route.fulfill({ json });
              });
              await context.route('**/api/v1/obligations/*/abandon', async route => {
                assert.equal(route.request().method(), 'POST');
                state.abandons.push(route.request().postDataJSON());
                await route.fulfill({ json: { abandoned: true, underlying_work_cancelled: false } });
              });
              await context.route('**/api/v1/sessions/parent/keep-going', async route => {
                assert.equal(route.request().method(), 'GET');
                await route.fulfill({ json: { enabled: false, state: '', why: '', left: '' } });
              });
            }
            if (isAuthority) {
              state.browserAccess = false;
              state.browserPolicy = { deny: ['*.private.test'], readOnly: [], eval: false };
              await context.route('**/api/v1/settings/browser**', async route => {
                if (route.request().method() === 'PUT') state.browserPolicy = route.request().postDataJSON();
                await route.fulfill({ json: state.browserPolicy });
              });
              await context.route('**/api/v1/settings/authority**', async route => {
                if (route.request().method() === 'PUT') state.authoritySettings = route.request().postDataJSON();
                await route.fulfill({ json: state.authoritySettings });
              });
              await context.route('**/api/v1/authority/**', async route => {
                const request = route.request(), action = new URL(request.url()).pathname.split('/').pop();
                state.calls.push({ method: request.method(), action });
                if (action === 'audit') return route.fulfill({ json: { actions: [{ grant_id: 1, session_id: 'parent',
                  op: 'decisions.answer', target: '71', at: 2 }] } });
                if (action === 'grants' && request.method() === 'GET')
                  return route.fulfill({ json: { grants: state.authorityGrants, effective_grant_id: state.authorityGrant,
                    browser_access: state.browserAccess,
                    backfill: 'Authority backfill: granted 1, skipped 2 (unknown origin: 2)' } });
                if (action === 'reopen') {
                  assert.deepEqual(request.postDataJSON(), { id: 71 });
                  state.reopens++;
                  Object.assign(state.authorityDecision, { state: 'open', answer: null, answered_via: '', updated_at: 3 });
                } else {
                  const body = request.postDataJSON();
                  if (body.scopes) {
                    assert.deepEqual(body, { session_id: 'parent', scopes: ['browser'] });
                    state.browserAccess = action === 'grants';
                    return route.fulfill({ json: {} });
                  }
                  assert.deepEqual(request.postDataJSON(), { session_id: 'parent' });
                  if (state.rejectAuthority) {
                    state.rejectAuthority = false;
                    return route.fulfill({ status: 403, json: { error: 'Authority fixture rejected' } });
                  }
                  if (action === 'revoke') {
                    state.authorityGrant = null;
                    state.authorityGrants[0].revoked_at = 2;
                  } else {
                    assert.equal(action, 'grants');
                    state.authorityGrant = 2;
                    state.authorityGrants = [{ ...state.authorityGrants[0], id: 2, revoked_at: null, origin: 'explicit' }];
                  }
                }
                await route.fulfill({ json: {} });
              });
              await context.route('**/api/v1/decisions/71**', async route => {
                const request = route.request(), pathname = new URL(request.url()).pathname;
                if (pathname.endsWith('/discussion')) return route.fulfill({ json: { messages: [] } });
                if (request.method() !== 'GET') state.authorityAnswers++;
                await route.fulfill({ json: state.authorityDecision });
              });
            }
            if (isPrinciples) {
              await context.route('**/api/v1/principles/scans/fixture-scan/retry', async route => {
                assert.equal(route.request().method(), 'POST');
                state.scanRetries++;
                Object.assign(state.principleRows[0].scans[0], { state: 'queued', attempt: 1 });
                await route.fulfill({ json: { id: 'fixture-scan', retrying: 1 } });
              });
              await context.route('**/api/v1/settings/principles**', async route => {
                assert.equal(new URL(route.request().url()).searchParams.get('realm'), 'home');
                if (route.request().method() === 'PUT' && state.rejectScanPlace) {
                  state.rejectScanPlace = false;
                  return route.fulfill({ status: 400, json: { error: 'Fixture scan placement rejected' } });
                }
                if (route.request().method() === 'PUT') state.principleSettings = route.request().postDataJSON();
                await route.fulfill({ json: state.principleSettings });
              });
              await context.route('**/api/v1/principles/propose', async route => {
                assert.equal(route.request().method(), 'POST');
                const rule = route.request().postDataJSON();
                state.principleWrites.push(rule);
                state.principleRows.push({ id: 'synthetic-rule', version: 1, state: 'proposed', card: 42, rule,
                  recalls: { pending: 0, acknowledged: 0, unsupported: 0, offline: 0, obsolete: 0, conflicts: 0 } });
                await route.fulfill({ json: { id: 42, realm: 'home', kind: 'principle_proposal', title: 'Review principle',
                  source: 'you', priority: 'normal', state: 'open', created_at: 1, updated_at: 1 } });
              });
            }
            if (isContract) await context.route('**/api/v1/projects/widget**', async route => {
              const request = route.request(), url = new URL(request.url());
              if (url.origin !== origin) return route.fallback();
              if (url.pathname === '/api/v1/projects/widget' && request.method() === 'GET')
                return route.fulfill({ json: state.project });
              if (url.pathname === '/api/v1/projects/widget/lines' && request.method() === 'GET')
                return route.fulfill({ json: state.lineView });
              if (url.pathname === '/api/v1/projects/widget/principles' && request.method() === 'GET')
                return route.fulfill({ json: state.principleRows });
              if (url.pathname === '/api/v1/projects/widget/principles/reviews' && request.method() === 'GET') {
                if (state.rejectReview) {
                  state.rejectReview = false;
                  return route.fulfill({ status: 403, json: { error: 'Fixture review read rejected' } });
                }
                return route.fulfill({ json: { checks: [], truncated: true, integration_gate: false,
                  presentations: [
                    { artifact_ref: 'doc:missing', role: 'plan', status: 'missing', self_check: null },
                    { artifact_ref: 'doc:stale', role: 'spec', status: 'stale', self_check: { bends: [] } },
                    { artifact_ref: 'doc:current', role: 'plan', status: 'current_no_bends', self_check: { bends: [] } },
                    { artifact_ref: 'doc:bent', role: 'spec', status: 'current_with_bends', self_check: { bends: [
                      { principle_id: 'keep-boundaries', version: 3, reason: 'Migration', evidence_refs: ['doc:bent@2'],
                        alternative_or_mitigation: 'Keep old path while moving', exception_needed: true } ] } } ],
                  baselines: [{ id: 'frozen-1', contract_version: 4, rule_count: 60, request: { policy_revision: 7,
                    candidate_ref: 'a'.repeat(40), base_commit: 'b'.repeat(40), author_session: 'author', review_obligation: 'review-1' } }] } });
              }
              if (['/api/v1/projects/widget/lines', '/api/v1/projects/widget/lines/owner'].includes(url.pathname)) {
                assert.equal(request.method(), 'POST');
                const input = request.postDataJSON();
                state.lineWrites.push(input);
                if (state.rejectLine) {
                  state.rejectLine = false;
                  return route.fulfill({ status: 500, json: { error: 'Line fixture refused enrollment.' } });
                }
                state.lineView.columns[0].cards = [{ work: input.work, title: 'Widget work', run: 'run-widget',
                  owner_session: input.owner_session, stage_ms: 1000, last_outcome: 'running' }];
                return route.fulfill({ json: state.lineView });
              }
              if (url.pathname !== '/api/v1/projects/widget/contract') return route.fallback();
              assert.equal(request.method(), 'PUT');
              const change = request.postDataJSON();
              state.contractWrites.push(change);
              if (state.rejectContract) {
                state.rejectContract = false;
                return route.fulfill({ status: 500, json: { error: 'Contract fixture refused the save.' } });
              }
              const revision = { version: 2, provenance: { by: 'you', at: 2 }, content: change.contract };
              state.project.contract_history.push(revision);
              state.lineView.columns = change.contract.lines.flatMap(line => line.value.stages.map(stage =>
                ({ line: line.value.name, stage: stage.name, cards: [] })));
              return route.fulfill({ json: revision });
            });
            await context.route('**/api/v1/memex/rpc**', async route => {
              const request = route.request();
              if (new URL(request.url()).origin !== origin) return route.fallback();
              assert.equal(request.method(), 'POST');
              const body = request.postDataJSON();
              if (!body.method.startsWith('memex.chat.')) return route.fallback();
              state.calls.push(body);
              let json = [];
              switch (body.method) {
                case 'memex.chat.channels': case 'memex.chat.people': case 'memex.chat.threads':
                case 'memex.chat.unreads': break;
                case 'memex.chat.sections': json = {}; break;
                case 'memex.chat.save': state.saves.push(body.params); json = {}; break;
                case 'memex.chat.saved':
                  assert.equal(typeof body.params.done, 'boolean');
                  if (state.hold && !body.params.done) { state.hold = false; state.held = route; state.onHeld(); return; }
                  if (state.reject) { state.reject = false; return route.fulfill({ status: 500,
                    json: { error: 'Resource lifecycle fixture error' } }); }
                  json = body.params.done ? [] : [savedMessage(state.remount ? 'Fresh remounted saved resource' :
                    state.saves.length ? 'Tick-refetched saved resource' : 'Initial saved resource')];
                  break;
                default: throw new Error(`Unmocked chat RPC: ${body.method}`);
              }
              await route.fulfill({ json });
            });
          if (!isChat && !isContract && !isAuthority && !isStart) await context.route(`**/api/v1/${kind}**`, async route => {
              const request = route.request(), url = new URL(request.url());
              if (url.origin !== origin || url.pathname !== `/api/v1/${kind}`) return route.fallback();
              assert.equal(request.method(), 'GET');
              if (url.searchParams.get('closed') === 'true') state.closed++;
              state.calls.push({ method: 'GET', url: url.pathname + url.search });
              await route.fulfill({ json: [] });
            });
          },
        });
      if (isChat) await chat(f, state, kind === 'stale');
      else if (isPrinciples) await principles(f, state);
      else if (isContract) await contract(f, state);
      else if (isAuthority) await authority(f, state);
      else if (kind === 'report-delivery') await reportDelivery(f);
      else if (kind === 'observer') await observer(f);
      else if (kind === 'obligations') await obligations(f, state);
      else if (isStart) {
        await commandStart(f);
        assert.equal(await f.page.getByText(/invalid length .*SessionIdle/).count(), 0, 'no rendered keep-going decode error');
      }
      else await closed(f, state, kind);
      assert.deepEqual(f.errors, [], 'no external traffic, UI crashes or runtime errors');
    });
    console.log(`PASS ${label}`);
    return true;
  } catch (error) {
    console.error(`FAIL ${label}: ${error.stack || error}`);
    if (f?.page) await f.page.screenshot({ path: path.join(directory, 'failure.png') }).catch(() => {});
    return false;
  } finally {
    fs.writeFileSync(path.join(directory, 'evidence.json'), JSON.stringify({ calls: state.calls,
      saves: state.saves, closed: state.closed, contractWrites: state.contractWrites, principleWrites: state.principleWrites, phase: f?.phase,
      errors: f?.errors, console: f?.consoleMessages, requests: f?.requests,
      navigation: f?.navigation?.ledger, rawPageErrors: f?.navigation?.rawPageErrors }, null, 2));
    await f?.context.close();
  }
}

(async () => {
  const { server, origin } = await serve();
  let passed = 0, failed = 0;
  try {
    for (const engine of engines) {
      const browser = await launchBrowser(playwright, engine);
      try {
        for (const theme of themes) for (const kind of cases) {
          if (await check(browser, origin, engine, theme, kind)) passed++; else failed++;
        }
      } finally { await browser.close(); }
    }
  } finally { server.close(); }
  console.log(`COHORT resource-lifecycle passed=${passed} failed=${failed} total=${passed + failed}; no retries`);
  if (failed) process.exitCode = 1;
})().catch(error => { console.error(error); process.exitCode = 1; });
